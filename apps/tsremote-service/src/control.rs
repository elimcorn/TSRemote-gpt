//! The control pipe: requests from the GUI and the CLI.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Semaphore, mpsc};
use tsremote_ipc::IpcError;
use tsremote_ipc::codec::{CodecError, MessageReader, MessageWriter};
use tsremote_ipc::control::{
    ClientMessage, DeviceView, Event, PairingStarted, PingResult, Request, Response, ServerMessage,
};
use tsremote_platform::pipe::PeerIdentity;
use tsremote_platform::session::active_console_session;
use tsremote_protocol::Permissions;
use tsremote_protocol::message::{SessionPurpose, VideoRequest};
use tsremote_protocol::types::CloseReason;
use tsremote_security::{PairingCode, TrustedDevice};
use tsremote_session::{ConnectRequest, Direction};
use tsremote_tailscale::TailscaleProvider;

use crate::daemon::RunMode;
use crate::state::{Shared, lock};
use crate::targets;

/// Requests one connection may have in flight at the same time.
const MAX_CONCURRENT_REQUESTS: usize = 8;

/// Messages queued for a client before events are dropped.  Video packets are
/// large, and the forwarding path deliberately drops when this queue is full,
/// so keeping hundreds of packets here only increases memory use and latency.
const OUTBOX: usize = 32;
// Video has its own small queue, so a large picture cannot put RPC replies
// behind thirty-two stale frames. Each client owns at most one active view.
const VIDEO_OUTBOX: usize = 2;

/// Heartbeat interval of `ping` probes.
const PING_INTERVAL: Duration = Duration::from_millis(200);

/// Answer to a piece of a file that belongs to no transfer.
const NO_TRANSFER: &str = "no file transfer was started on this connection";

/// Who may change state through the control pipe.
///
/// * console mode: the pipe only admits the user running the instance;
/// * service mode: elevated administrators, LocalSystem, and the user logged
///   on at the physical console. Everybody else who can open the pipe (other
///   interactive users, for example over Remote Desktop) may only read.
fn may_modify(mode: RunMode, peer: &PeerIdentity, console_session: Option<u32>) -> bool {
    match mode {
        RunMode::Console => true,
        RunMode::Service => {
            peer.elevated
                || peer.user_sid == tsremote_platform::security::SID_LOCAL_SYSTEM
                || console_session == Some(peer.session_id)
        }
    }
}

pub(crate) async fn handle_client(shared: Arc<Shared>, pipe: NamedPipeServer, peer: PeerIdentity) {
    tracing::debug!(
        pid = peer.process_id,
        session = peer.session_id,
        "control client connected"
    );
    let (read, write) = tokio::io::split(pipe);
    let mut reader = MessageReader::new(read);
    let (out_tx, mut out_rx) = mpsc::channel::<ServerMessage>(OUTBOX);
    let (video_tx, mut video_rx) = mpsc::channel::<ServerMessage>(VIDEO_OUTBOX);

    let writer_task = tokio::spawn(async move {
        let mut writer = MessageWriter::new(write);
        loop {
            let message = tokio::select! {
                biased;
                message = out_rx.recv() => match message { Some(message) => message, None => break },
                Some(message) = video_rx.recv() => message,
            };
            if writer.write(&message).await.is_err() {
                break;
            }
        }
    });

    let limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    let mut subscription: Option<tokio::task::JoinHandle<()>> = None;
    // A file this client is sending to another device.
    let mut file: Option<tsremote_session::FileSender> = None;
    // Sessions whose remote screen this client views.
    let mut videos: HashMap<u64, tokio::task::JoinHandle<()>> = HashMap::new();
    // A muted window must not stop sound requested by another window.
    let mut listening = HashSet::new();
    let mut shutdown = shared.shutdown.subscribe();

    loop {
        let message = tokio::select! {
            message = reader.read::<ClientMessage>() => message,
            _ = shutdown.changed() => break,
        };
        let ClientMessage { id, request } = match message {
            Ok(message) => message,
            Err(CodecError::Closed) => break,
            Err(e) => {
                let _ = out_tx
                    .send(ServerMessage::reply(
                        0,
                        Err(IpcError::invalid(e.to_string())),
                    ))
                    .await;
                break;
            }
        };

        if !request.is_read_only() && !may_modify(shared.mode, &peer, active_console_session()) {
            tracing::warn!(
                pid = peer.process_id,
                request = request.name(),
                "request denied"
            );
            let denied = IpcError::access_denied(
                "only an administrator or the user at this computer's console may change \
                 TS Remote; run the command from an elevated prompt",
            );
            let _ = out_tx.send(ServerMessage::reply(id, Err(denied))).await;
            continue;
        }

        if let Request::InstallVirtualDisplay { local_id } = &request
            && !videos.contains_key(local_id)
        {
            // Session video_active is shared by all local windows. A stale
            // or unrelated client must not borrow another window's view to
            // install a driver on its controlled computer.
            let denied = IpcError::access_denied(
                "this control client has no active remote view; open the remote picture before installing its virtual display driver",
            );
            let _ = out_tx.send(ServerMessage::reply(id, Err(denied))).await;
            continue;
        }

        match &request {
            Request::StartVideo {
                local_id,
                display,
                max_width,
                fps,
                bitrate_kbps,
            } => {
                let local_id = *local_id;
                let video = VideoRequest {
                    display: *display,
                    max_width: *max_width,
                    fps: *fps,
                    bitrate_kbps: *bitrate_kbps,
                    keyframe: true,
                };
                // Subscribe before asking, so that the first picture is not missed.
                // Keep start/stop ordered across independent viewer windows.
                let mut owners = shared.video_viewers.lock().await;
                let result = match shared.manager.subscribe_video(local_id) {
                    None => Err(IpcError::invalid(format!("there is no session {local_id}"))),
                    Some(pictures) => match shared.manager.request_video(local_id, video).await {
                        Ok(()) => {
                            if !videos.contains_key(&local_id) {
                                owners.acquire(local_id);
                            }
                            let task = tokio::spawn(forward_video(
                                shared.clone(),
                                local_id,
                                video,
                                pictures,
                                out_tx.clone(),
                                video_tx.clone(),
                            ));
                            if let Some(old) = videos.insert(local_id, task) {
                                old.abort();
                            }
                            Ok(Response::Ok)
                        }
                        Err(e) => Err(e.into()),
                    },
                };
                drop(owners);
                let _ = out_tx.send(ServerMessage::reply(id, result)).await;
                continue;
            }
            // A file: this connection carries it piece by piece. Waiting
            // for the network here is intended - it slows the sender down.
            Request::FileBegin {
                local_id,
                name,
                size,
            } => {
                let result = match shared
                    .manager
                    .send_file(*local_id, name.clone(), *size)
                    .await
                {
                    Ok(sender) => {
                        file = Some(sender);
                        Ok(Response::Ok)
                    }
                    Err(e) => Err(e.into()),
                };
                let _ = out_tx.send(ServerMessage::reply(id, result)).await;
                continue;
            }
            Request::FileData { data } => {
                let result = match file.take() {
                    None => Err(IpcError::invalid(NO_TRANSFER)),
                    Some(mut sender) => match sender.send(data.clone()).await {
                        Ok(()) => {
                            file = Some(sender);
                            Ok(Response::Ok)
                        }
                        Err(e) => Err(e.into()),
                    },
                };
                let _ = out_tx.send(ServerMessage::reply(id, result)).await;
                continue;
            }
            Request::FileEnd => {
                let result = match file.take() {
                    None => Err(IpcError::invalid(NO_TRANSFER)),
                    Some(sender) => sender
                        .finish()
                        .await
                        .map(|message| Response::FileSaved { message })
                        .map_err(Into::into),
                };
                let _ = out_tx.send(ServerMessage::reply(id, result)).await;
                continue;
            }
            Request::SetAudio { local_id, enabled } => {
                let mut owners = shared.video_viewers.lock().await;
                let result = if !videos.contains_key(local_id) {
                    if *enabled {
                        Err(IpcError::invalid(
                            "this control client has no active remote view",
                        ))
                    } else {
                        Ok(Response::Ok)
                    }
                } else {
                    let previous = listening.contains(local_id);
                    let shared_enabled = owners.set_audio(*local_id, previous, *enabled);
                    match shared
                        .manager
                        .request_audio(*local_id, shared_enabled)
                        .await
                    {
                        Ok(()) => {
                            if *enabled {
                                listening.insert(*local_id);
                            } else {
                                listening.remove(local_id);
                            }
                            Ok(Response::Ok)
                        }
                        Err(error) => {
                            owners.set_audio(*local_id, *enabled, previous);
                            Err(IpcError::from(error))
                        }
                    }
                };
                drop(owners);
                let _ = out_tx.send(ServerMessage::reply(id, result)).await;
                continue;
            }
            Request::StopVideo { local_id } => {
                let task = videos.remove(local_id);
                let owned = task.is_some();
                if let Some(task) = task {
                    task.abort();
                }
                let mut owners = shared.video_viewers.lock().await;
                let previous_audio = owners.audio_enabled(*local_id);
                let audio_enabled = owners.set_audio(*local_id, listening.remove(local_id), false);
                let last_viewer = owners.release(*local_id, owned);
                if last_viewer || previous_audio != audio_enabled {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        shared
                            .manager
                            .request_audio(*local_id, audio_enabled && !last_viewer),
                    )
                    .await;
                }
                let result = if last_viewer {
                    shared
                        .manager
                        .stop_video(*local_id)
                        .await
                        .map(|()| Response::Ok)
                        .map_err(IpcError::from)
                } else {
                    Ok(Response::Ok)
                };
                drop(owners);
                let _ = out_tx.send(ServerMessage::reply(id, result)).await;
                continue;
            }
            _ => {}
        }

        if matches!(
            request,
            Request::Subscribe | Request::SubscribeVersioned { .. }
        ) {
            if !matches!(request, Request::SubscribeVersioned { ipc_version } if ipc_version == tsremote_ipc::IPC_VERSION)
            {
                let error = IpcError::new(
                    "incompatible_version",
                    format!(
                        "后台事件需要 IPC 版本 {}，请更新程序后重新连接。",
                        tsremote_ipc::IPC_VERSION,
                    ),
                );
                let _ = out_tx.send(ServerMessage::reply(id, Err(error))).await;
                continue;
            }
            if subscription.is_none() {
                let (mut events, out) = (shared.events.subscribe(), out_tx.clone());
                subscription = Some(tokio::spawn(async move {
                    loop {
                        match events.recv().await {
                            // A client that cannot keep up misses events
                            // instead of blocking the service.
                            Ok(event) => {
                                let message = ServerMessage::Event {
                                    event: Box::new(event),
                                };
                                if out.try_send(message).is_err() && out.is_closed() {
                                    break;
                                }
                            }
                            Err(RecvError::Lagged(_)) => {}
                            Err(RecvError::Closed) => break,
                        }
                    }
                }));
            }
            let _ = out_tx
                .send(ServerMessage::reply(id, Ok(Response::Ok)))
                .await;
            continue;
        }

        let Ok(permit) = limiter.clone().try_acquire_owned() else {
            let busy = IpcError::new(
                "busy",
                "too many requests are in progress on this connection",
            );
            let _ = out_tx.send(ServerMessage::reply(id, Err(busy))).await;
            continue;
        };
        let (shared, out) = (shared.clone(), out_tx.clone());
        tokio::spawn(async move {
            let name = request.name();
            let result = handle_request(&shared, request).await;
            if let Err(e) = &result {
                tracing::debug!(request = name, kind = %e.kind, "request failed: {}", e.message);
            }
            let _ = out.send(ServerMessage::reply(id, result)).await;
            drop(permit);
        });
    }

    if let Some(task) = subscription {
        task.abort();
    }
    // The viewer is gone: stop the remote device from capturing for it.
    for (local_id, task) in videos {
        task.abort();
        let mut owners = shared.video_viewers.lock().await;
        let previous_audio = owners.audio_enabled(local_id);
        let audio_enabled = owners.set_audio(local_id, listening.remove(&local_id), false);
        let last_viewer = owners.release(local_id, true);
        if last_viewer || previous_audio != audio_enabled {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                shared
                    .manager
                    .request_audio(local_id, audio_enabled && !last_viewer),
            )
            .await;
        }
        if last_viewer {
            let _ = shared.manager.stop_video(local_id).await;
        }
    }
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
}

/// Forwards the pictures of a session to one control client, together with
/// text copied on the remote device. After a gap (the client was too slow)
/// pictures are skipped until the next key frame, which is requested from the
/// remote device.
async fn forward_video(
    shared: Arc<Shared>,
    local_id: u64,
    request: VideoRequest,
    mut pictures: tokio::sync::broadcast::Receiver<Arc<tsremote_protocol::message::VideoPacket>>,
    out: mpsc::Sender<ServerMessage>,
    video: mpsc::Sender<ServerMessage>,
) {
    let mut clipboard = shared.clipboard_in.subscribe();
    let mut sound = shared.manager.subscribe_audio(local_id);
    let mut need_keyframe = true;
    loop {
        tokio::select! {
            picture = pictures.recv() => match picture {
                Ok(packet) => {
                    if need_keyframe && !packet.keyframe {
                        continue;
                    }
                    need_keyframe = false;
                    let message = ServerMessage::Video {
                        local_id,
                        frame: (&*packet).into(),
                    };
                    // Never wait behind old pictures in the per-client
                    // outbox.  Waiting here lets hundreds of stale,
                    // megabyte-sized frames accumulate and makes the
                    // control window appear frozen even though input still
                    // travels on its own channel.
                    match video.try_send(message) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            need_keyframe = true;
                            let again = VideoRequest {
                                keyframe: true,
                                ..request
                            };
                            if shared
                                .manager
                                .request_video(local_id, again)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => break,
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    need_keyframe = true;
                    let again = VideoRequest {
                        keyframe: true,
                        ..request
                    };
                    if shared
                        .manager
                        .request_video(local_id, again)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(RecvError::Closed) => break,
            },
            frame = async {
                match sound.as_mut() {
                    Some(sound) => sound.recv().await,
                    None => std::future::pending().await,
                }
            } => match frame {
                // Sound never waits for a slow client.
                Ok(frame) => {
                    let _ = out.try_send(ServerMessage::Audio {
                        local_id,
                        sequence: frame.sequence,
                        data: frame.data.clone(),
                    });
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => sound = None,
            },
            copied = clipboard.recv() => match copied {
                Ok((of, text)) if of == local_id => {
                    let message = ServerMessage::Clipboard {
                        local_id,
                        text: text.to_string(),
                    };
                    if out.send(message).await.is_err() {
                        break;
                    }
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            },
        }
    }
}

fn find_trusted(shared: &Shared, query: &str) -> Result<TrustedDevice, IpcError> {
    let matches = shared.trust.find(query);
    match matches.len() {
        1 => Ok(matches.into_iter().next().expect("one element")),
        0 => Err(IpcError::new(
            "device_not_found",
            format!("no paired device matches {query:?}; see `tsremote trusted`"),
        )),
        _ => Err(IpcError::invalid(format!(
            "{query:?} matches several paired devices; use the device id instead"
        ))),
    }
}

fn storage_error(e: impl std::fmt::Display) -> IpcError {
    IpcError::new(
        "internal",
        format!("cannot update the list of paired devices: {e}"),
    )
}

/// Looks up the path Tailscale currently uses for a session's peer.
async fn refresh_path(shared: &Shared, local_id: u64, node_id: Option<&str>) {
    let Some(node_id) = node_id else { return };
    if let Ok(snapshot) = shared.tailscale.status_fresh().await
        && let Some(device) = snapshot.peer_by_stable_id(node_id)
    {
        lock(&shared.session_paths).insert(local_id, device.path.clone());
    }
}

async fn list_devices(shared: &Shared, refresh: bool) -> Result<Response, IpcError> {
    let snapshot = if refresh {
        shared.tailscale.status_fresh().await
    } else {
        shared.tailscale.status().await
    }
    .map_err(|e| IpcError::new("tailscale_unavailable", e.to_string()))?;

    let trusted = shared.trust.list();
    let sessions = shared.manager.sessions();
    let views = snapshot
        .self_device
        .iter()
        .chain(snapshot.peers.iter())
        .map(|device| {
            let bound: Vec<&TrustedDevice> = trusted
                .iter()
                .filter(|t| t.tailscale_node_id.as_deref() == Some(device.stable_id.as_str()))
                .collect();
            let session = sessions.iter().find(|s| {
                s.tailscale_node_id.as_deref() == Some(device.stable_id.as_str())
                    || bound.iter().any(|t| t.device_id == s.peer_device_id)
            });
            DeviceView {
                device: device.clone(),
                paired: !bound.is_empty(),
                paired_device_id: bound.first().map(|t| t.device_id),
                incoming_allowed: !device.is_self
                    && shared.trust.tailnet_allowed(&device.stable_id),
                session_local_id: session.map(|s| s.local_id),
                session_state: session.map(|s| s.state.name().to_owned()),
            }
        })
        .collect();
    Ok(Response::Devices(views))
}

async fn connect(
    shared: &Shared,
    target: &str,
    pairing_code: Option<String>,
) -> Result<Response, IpcError> {
    let code = pairing_code
        .as_deref()
        .map(PairingCode::parse)
        .transpose()
        .map_err(|e| IpcError::invalid(e.to_string()))?;
    let resolved = targets::resolve(shared, target).await?;

    // One interactive session per device: a second one would only compete
    // with the first. The device is recognised by its identity when that is
    // known, and by the address being connected to otherwise.
    if code.is_none() {
        let existing = shared.manager.sessions().into_iter().find(|s| {
            !s.state.is_closed()
                && s.direction == Direction::Outgoing
                && s.purpose == SessionPurpose::INTERACTIVE.name()
                && (resolved.expected.is_some_and(|id| id == s.peer_device_id)
                    || s.remote_addr == Some(resolved.remote))
        });
        if let Some(existing) = existing {
            return Err(IpcError::new(
                "already_connected",
                format!(
                    "there is already a session with {} (session {}, {})",
                    resolved.display,
                    existing.local_id,
                    existing.state.name()
                ),
            ));
        }
    }

    let request = ConnectRequest {
        // When pairing, the device behind the node may have a new identity
        // (reinstalled); the pairing code authenticates it instead.
        expected_device: if code.is_some() {
            None
        } else {
            resolved.expected
        },
        pairing_code: code,
        node: resolved.node.clone(),
        resolver: resolved.resolver.clone(),
        ..ConnectRequest::new(resolved.remote, resolved.local_ip)
    };
    tracing::info!(target = %resolved.display, remote = %resolved.remote, "connecting");
    let session = shared.manager.connect(request).await?;
    refresh_path(
        shared,
        session.local_id,
        session.tailscale_node_id.as_deref(),
    )
    .await;
    Ok(Response::Session(Box::new(shared.session_view(session))))
}

async fn ping(shared: &Shared, target: &str, count: u32) -> Result<Response, IpcError> {
    let count = u64::from(count.clamp(1, 20));
    let resolved = targets::resolve(shared, target).await?;
    let request = ConnectRequest {
        expected_device: resolved.expected,
        purpose: SessionPurpose::PROBE,
        auto_reconnect: false,
        heartbeat_interval: Some(PING_INTERVAL),
        node: resolved.node.clone(),
        ..ConnectRequest::new(resolved.remote, resolved.local_ip)
    };
    let session = shared.manager.connect(request).await?;
    let deadline = Instant::now() + PING_INTERVAL * (count as u32) + Duration::from_secs(4);
    let mut last = session.clone();
    // The loop also ends when the probe session disappears (connection lost).
    while let Some(info) = shared.manager.session(session.local_id) {
        let done = info.rtt.samples >= count;
        last = info;
        if done || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    refresh_path(shared, session.local_id, last.tailscale_node_id.as_deref()).await;
    let path = shared.session_view(last.clone()).path;
    let _ = shared.manager.close(session.local_id).await;
    lock(&shared.session_paths).remove(&session.local_id);

    if last.rtt.samples == 0 {
        return Err(IpcError::new(
            "timeout",
            format!(
                "{} accepted the connection but did not answer any heartbeat",
                resolved.display
            ),
        ));
    }
    Ok(Response::Ping(Box::new(PingResult {
        peer_name: last.peer_name,
        peer_device_id: last.peer_device_id,
        remote_addr: last.remote_addr,
        rtt: last.rtt,
        quic_rtt_micros: last.quic_rtt_micros,
        heartbeats_sent: last.heartbeats_sent,
        heartbeats_acked: last.heartbeats_acked,
        probes_sent: last.probes_sent,
        probes_acked: last.probes_acked,
        path,
    })))
}

async fn handle_request(shared: &Shared, request: Request) -> Result<Response, IpcError> {
    match request {
        Request::GetStatus => Ok(Response::Status(Box::new(shared.status().await))),
        Request::ListDevices { refresh } => list_devices(shared, refresh).await,
        Request::ListSessions => Ok(Response::Sessions(
            shared
                .manager
                .sessions()
                .into_iter()
                .map(|s| shared.session_view(s))
                .collect(),
        )),
        Request::ListTrusted => Ok(Response::Trusted(
            shared
                .trust
                .list()
                .iter()
                .map(Shared::trusted_view)
                .collect(),
        )),
        Request::Connect {
            target,
            pairing_code,
        } => connect(shared, &target, pairing_code).await,
        Request::Disconnect { local_id } => {
            shared.manager.close(local_id).await?;
            Ok(Response::Ok)
        }
        Request::SendText { local_id, text } => {
            let seq = shared.manager.send_text(local_id, text).await?;
            Ok(Response::TextSent { seq })
        }
        Request::Ping { target, count } => ping(shared, &target, count).await,
        Request::StartPairing => {
            let security = &shared.config.security;
            let code = shared.pairing.start(
                security.pairing_code_ttl(),
                security.pairing_max_attempts,
                security.pairing_code_digits,
            );
            // The code is returned to the requesting user and never logged.
            tracing::info!(
                ttl_secs = security.pairing_code_ttl_secs,
                "pairing mode enabled"
            );
            shared.emit(Event::PairingChanged { active: true });
            Ok(Response::Pairing(PairingStarted {
                code: code.display_grouped(),
                expires_in_secs: security.pairing_code_ttl_secs,
                max_attempts: security.pairing_max_attempts,
            }))
        }
        Request::CancelPairing => {
            if shared.pairing.cancel() {
                tracing::info!("pairing mode cancelled");
                shared.emit(Event::PairingChanged { active: false });
            }
            Ok(Response::Ok)
        }
        Request::Revoke { device } => {
            let trusted = find_trusted(shared, &device)?;
            shared
                .trust
                .revoke(&trusted.device_id)
                .map_err(storage_error)?;
            let sessions_closed = shared
                .manager
                .disconnect_device(trusted.device_id, CloseReason::REVOKED)
                .await;
            tracing::info!(device = %trusted.device_id, name = %trusted.name, sessions_closed, "pairing revoked");
            shared.emit(Event::TrustChanged);
            Ok(Response::Revoked {
                device_id: trusted.device_id,
                name: trusted.name,
                sessions_closed,
            })
        }
        Request::SetIncomingAllowed { device, allowed } => {
            // A node can be authorized before its first TS Remote connection.
            // Existing device-id/name callers continue to work below.
            let known = shared.trust.list().into_iter().find(|trusted| {
                trusted.device_id.to_hex() == device
                    || trusted.tailscale_node_id.as_deref() == Some(device.as_str())
            });
            let node_id = if let Some(trusted) = known {
                trusted.tailscale_node_id
            } else if !shared.loopback() {
                let snapshot = shared
                    .tailscale
                    .status()
                    .await
                    .map_err(|e| IpcError::new("tailscale_unavailable", e.to_string()))?;
                snapshot
                    .peers
                    .iter()
                    .find(|peer| peer.stable_id == device)
                    .map(|peer| peer.stable_id.clone())
            } else {
                None
            };
            if let Some(node_id) = node_id {
                shared
                    .trust
                    .set_tailnet_allowed(&node_id, allowed)
                    .map_err(storage_error)?;
                for trusted in shared
                    .trust
                    .list()
                    .into_iter()
                    .filter(|trusted| trusted.tailscale_node_id.as_deref() == Some(&node_id))
                {
                    let permissions = if allowed {
                        trusted.permissions.union(Permissions::granted_by_pairing())
                    } else {
                        trusted.permissions.without(Permissions::INCOMING_SESSION)
                    };
                    shared
                        .trust
                        .set_permissions(&trusted.device_id, permissions)
                        .map_err(storage_error)?;
                    if !allowed {
                        shared
                            .manager
                            .disconnect_incoming(trusted.device_id, CloseReason::REVOKED)
                            .await;
                    }
                }
                shared.emit(Event::TrustChanged);
                return Ok(Response::Ok);
            }
            let trusted = find_trusted(shared, &device)?;
            if let Some(node) = trusted.tailscale_node_id.as_deref() {
                shared
                    .trust
                    .set_tailnet_allowed(node, allowed)
                    .map_err(storage_error)?;
            }
            let permissions = if allowed {
                trusted.permissions.union(Permissions::granted_by_pairing())
            } else {
                trusted.permissions.without(Permissions::INCOMING_SESSION)
            };
            shared
                .trust
                .set_permissions(&trusted.device_id, permissions)
                .map_err(storage_error)?;
            if !allowed {
                shared
                    .manager
                    .disconnect_incoming(trusted.device_id, CloseReason::REVOKED)
                    .await;
            }
            tracing::info!(device = %trusted.device_id, allowed, "incoming permission changed");
            shared.emit(Event::TrustChanged);
            Ok(Response::Ok)
        }
        Request::Shutdown => match shared.mode {
            RunMode::Console => {
                tracing::info!("shutdown requested through the control pipe");
                let _ = shared.stop_request.send(true);
                Ok(Response::Ok)
            }
            RunMode::Service => Err(IpcError::invalid(
                "the installed service is stopped through the service manager: \
                 `tsremote service stop`",
            )),
        },
        Request::Input { local_id, events } => {
            shared.manager.send_input(local_id, events).await?;
            Ok(Response::Ok)
        }
        Request::ConfigureDesktop { local_id, request } => {
            shared.manager.configure_desktop(local_id, request).await?;
            Ok(Response::Ok)
        }
        Request::ConfigureSecurity {
            local_id,
            lock_on_end,
        } => {
            shared
                .manager
                .configure_security(
                    local_id,
                    tsremote_protocol::message::SecurityConfigure { lock_on_end },
                )
                .await?;
            Ok(Response::Ok)
        }
        Request::ConfigureHostDevices { local_id, request } => {
            shared
                .manager
                .configure_host_devices(local_id, request)
                .await?;
            Ok(Response::Ok)
        }
        Request::InstallVirtualDisplay { local_id } => {
            shared.manager.install_virtual_display(local_id).await?;
            Ok(Response::Ok)
        }
        Request::ConfigureHostDisplay { local_id, request } => {
            shared
                .manager
                .configure_host_display(local_id, request)
                .await?;
            Ok(Response::Ok)
        }
        Request::Clipboard { local_id, text } => {
            shared.manager.send_clipboard(local_id, text).await?;
            Ok(Response::Ok)
        }
        Request::ConfigureMicrophone { local_id, command } => {
            shared
                .manager
                .configure_microphone(local_id, command)
                .await?;
            Ok(Response::Ok)
        }
        Request::MicrophoneFrame { local_id, data } => {
            if data.is_empty() || data.len() > tsremote_protocol::limits::MAX_DATAGRAM_PAYLOAD {
                return Err(IpcError::new("invalid_argument", "麦克风帧大小无效。"));
            }
            if let Some(sender) = shared.manager.microphone_sender(local_id) {
                let _ = sender.try_send(data);
            }
            Ok(Response::Ok)
        }
        // Handled by the connection loop.
        Request::Subscribe
        | Request::SubscribeVersioned { .. }
        | Request::StartVideo { .. }
        | Request::StopVideo { .. }
        | Request::SetAudio { .. }
        | Request::FileBegin { .. }
        | Request::FileData { .. }
        | Request::FileEnd => Ok(Response::Ok),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(session_id: u32, elevated: bool, sid: &str) -> PeerIdentity {
        PeerIdentity {
            process_id: 1,
            user_sid: sid.into(),
            session_id,
            elevated,
        }
    }

    #[test]
    fn console_mode_admits_its_only_possible_client() {
        assert!(may_modify(
            RunMode::Console,
            &peer(3, false, "S-1-5-21-1-2-3-1001"),
            None
        ));
    }

    #[test]
    fn service_mode_restricts_changes() {
        let user = "S-1-5-21-1-2-3-1001";
        // The user at the console.
        assert!(may_modify(RunMode::Service, &peer(1, false, user), Some(1)));
        // Another interactive user (e.g. Remote Desktop session 2).
        assert!(!may_modify(
            RunMode::Service,
            &peer(2, false, user),
            Some(1)
        ));
        // ... unless elevated.
        assert!(may_modify(RunMode::Service, &peer(2, true, user), Some(1)));
        // Nobody at the console.
        assert!(!may_modify(RunMode::Service, &peer(1, false, user), None));
        // LocalSystem.
        assert!(may_modify(
            RunMode::Service,
            &peer(0, false, "S-1-5-18"),
            Some(1)
        ));
    }
}
