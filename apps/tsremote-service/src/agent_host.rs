//! The desktop agent: starting it in the interactive session and talking to
//! it over the agent pipe.
//!
//! A Windows service runs in session 0 and cannot see or control any
//! desktop. The agent is an ordinary process of the logged-on user; the
//! service starts a SYSTEM helper there and accepts exactly that process
//! on the agent pipe.
//!
//! Service and agent are the same file (`tsremote.exe`) started with
//! different sub-commands. They remain two processes in two sessions.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tsremote_core::timeutil::unix_now_secs;
use tsremote_core::version::exe;
use tsremote_ipc::IPC_VERSION;
use tsremote_ipc::agent::{AgentMessage, ServiceMessage};
use tsremote_ipc::codec::{MessageReader, MessageWriter};
use tsremote_ipc::control::{AgentView, Event};
use tsremote_platform::pipe::PeerIdentity;
use tsremote_platform::process::{current_session_id, process_image_path, same_file};
use tsremote_platform::security::current_user_sid;
use tsremote_platform::session::{
    ChildProcess, SessionUserToken, active_console_session, session_user_name, spawn_as_user,
};
use tsremote_protocol::message::VideoRequest;

use crate::daemon::RunMode;
use crate::state::{ExpectedAgent, Shared, lock};

/// Time the agent has to connect after it was started.
const CONNECT_DEADLINE: Duration = Duration::from_secs(20);
/// Interval of liveness pings on the agent pipe.
const PING_INTERVAL: Duration = Duration::from_secs(5);
/// The agent is dropped when it does not answer pings for this long.
const PONG_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a picture may wait for the viewer's network before it is dropped.
///
/// A multi-second wait makes the capture pipeline retain old pictures and the
/// control client then sees a visibly delayed desktop even though input keeps
/// flowing on its own channel.  A short deadline keeps at most a couple of
/// frames queued and asks the agent for a fresh key frame when the path is
/// congested.
const PICTURE_SEND_LIMIT: Duration = Duration::from_millis(50);

#[cfg(test)]
mod picture_forwarding_tests {
    use super::*;

    #[tokio::test]
    async fn a_network_drop_cannot_send_dependants_before_the_recovery_idr() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let frame = |keyframe| tsremote_ipc::VideoFrameMsg {
            width: 128,
            height: 96,
            timestamp_us: 1,
            keyframe,
            data: vec![1],
        };
        let mut forwarder = PictureForwarder::default();
        sender.send(frame(true).into()).await.unwrap();
        assert!(forwarder.forward(7, frame(false), &sender).await);
        receiver.recv().await.unwrap();
        assert!(!forwarder.forward(7, frame(false), &sender).await);
        assert!(receiver.try_recv().is_err());
        assert!(!forwarder.forward(7, frame(true), &sender).await);
        assert!(receiver.recv().await.unwrap().keyframe);
        assert!(!forwarder.forward(7, frame(false), &sender).await);
        assert!(!receiver.recv().await.unwrap().keyframe);
    }
}

#[derive(Default)]
struct PictureForwarder {
    recovering: Option<u64>,
}

impl PictureForwarder {
    /// Return whether capture must produce another IDR. Once a dependent
    /// picture is lost, none of its dependants may reach the decoder.
    async fn forward(
        &mut self,
        local_id: u64,
        frame: tsremote_ipc::VideoFrameMsg,
        sender: &tokio::sync::mpsc::Sender<tsremote_protocol::message::VideoPacket>,
    ) -> bool {
        if self.recovering == Some(local_id) && !frame.keyframe {
            return false;
        }
        let sent = tokio::time::timeout(PICTURE_SEND_LIMIT, sender.send(frame.into())).await;
        if matches!(sent, Ok(Ok(()))) {
            self.recovering = None;
            false
        } else {
            self.recovering = Some(local_id);
            true
        }
    }
}

fn release_changed_desktop(
    capture_target: &std::sync::Mutex<Option<(u64, VideoRequest)>>,
    audio_on: &std::sync::atomic::AtomicBool,
) -> (Option<u64>, bool) {
    let target = lock(capture_target).take().map(|(local_id, _)| local_id);
    let audio_was_on = audio_on.swap(false, Ordering::SeqCst);
    (target, audio_was_on)
}

/// An overflow can hide a stop or a controller change. Keep no retained
/// commands or implicit permission to resume the old desktop after the gap.
fn discard_lagged_commands(
    capture_target: &std::sync::Mutex<Option<(u64, VideoRequest)>>,
    audio_on: &std::sync::atomic::AtomicBool,
    commands: &mut tokio::sync::broadcast::Receiver<ServiceMessage>,
) -> Option<u64> {
    let (local_id, _) = release_changed_desktop(capture_target, audio_on);
    *commands = commands.resubscribe();
    local_id
}

/// `CREATE_NO_WINDOW`.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The executable that hosts the agent: `tsremote.exe` in the directory of
/// the running program. For the product that is the running program itself,
/// started a second time with the `agent` sub-command.
pub(crate) fn default_agent_exe() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join(exe::MAIN))
}

/// Checks that the pipe client is the agent process this service started.
fn validate(
    shared: &Shared,
    peer: &PeerIdentity,
    agent_exe: &Option<PathBuf>,
) -> Result<ExpectedAgent, String> {
    let Some(expected) = lock(&shared.expected_agent).clone() else {
        return Err("no agent is expected at the moment".to_owned());
    };
    if peer.process_id != expected.process_id {
        return Err(format!(
            "process {} is not the agent this service started",
            peer.process_id
        ));
    }
    if peer.session_id != expected.windows_session {
        return Err("the client runs in an unexpected Windows session".to_owned());
    }
    if peer.user_sid != expected.user_sid {
        return Err("the client runs as an unexpected user".to_owned());
    }
    // A process id can be reused, so the executable is checked as well.
    if let Some(agent_exe) = agent_exe {
        match process_image_path(peer.process_id) {
            Ok(image) if same_file(&image, agent_exe) => {}
            Ok(image) => return Err(format!("{} is not the agent executable", image.display())),
            Err(e) => return Err(format!("cannot inspect the client process: {e}")),
        }
    }
    Ok(expected)
}

pub(crate) async fn handle_agent(
    shared: Arc<Shared>,
    agent_exe: Option<PathBuf>,
    pipe: NamedPipeServer,
    peer: PeerIdentity,
) {
    let (read, write) = tokio::io::split(pipe);
    let mut reader = MessageReader::new(read);
    let mut writer = MessageWriter::new(write);

    let expected = match validate(&shared, &peer, &agent_exe) {
        Ok(expected) => expected,
        Err(reason) => {
            tracing::warn!(pid = peer.process_id, %reason, "agent pipe client rejected");
            let _ = writer.write(&ServiceMessage::Rejected { reason }).await;
            return;
        }
    };
    if shared.agent_connected.swap(true, Ordering::SeqCst) {
        let reason = "an agent is already connected".to_owned();
        let _ = writer.write(&ServiceMessage::Rejected { reason }).await;
        return;
    }
    serve_agent(&shared, &mut reader, &mut writer, &peer, &expected).await;
    shared.agent_connected.store(false, Ordering::SeqCst);
    *lock(&shared.host_virtual_displays) = None;
    shared.agent_gone.notify_waiters();
}

async fn serve_agent(
    shared: &Shared,
    reader: &mut MessageReader<tokio::io::ReadHalf<NamedPipeServer>>,
    writer: &mut MessageWriter<tokio::io::WriteHalf<NamedPipeServer>>,
    peer: &PeerIdentity,
    expected: &ExpectedAgent,
) {
    let hello = tokio::time::timeout(Duration::from_secs(10), reader.read::<AgentMessage>()).await;
    let (version, mut desktop) = match hello {
        Ok(Ok(AgentMessage::Hello {
            ipc_version,
            app_version,
            process_id,
            windows_session,
            desktop,
        })) => {
            // What the agent says about itself must match what Windows says.
            let problem = if ipc_version != IPC_VERSION {
                Some(format!(
                    "IPC version {ipc_version} is not supported (expected {IPC_VERSION})"
                ))
            } else if process_id != peer.process_id || windows_session != peer.session_id {
                Some("the agent's self-description does not match its process".to_owned())
            } else {
                None
            };
            if let Some(reason) = problem {
                tracing::warn!(%reason, "agent rejected");
                let _ = writer.write(&ServiceMessage::Rejected { reason }).await;
                return;
            }
            (app_version, desktop)
        }
        _ => {
            tracing::warn!("the agent did not introduce itself");
            return;
        }
    };
    let welcome = ServiceMessage::Welcome {
        ipc_version: IPC_VERSION,
        app_version: tsremote_core::version::VERSION.to_owned(),
        device_name: shared.device_name.clone(),
    };
    if writer.write(&welcome).await.is_err() {
        return;
    }
    let connected_at_unix = unix_now_secs();
    let view = |desktop| AgentView::Connected {
        windows_session: peer.session_id,
        process_id: peer.process_id,
        user: expected.user.clone(),
        version: version.clone(),
        desktop,
        connected_at_unix,
    };
    shared.set_agent(view(desktop));

    let mut agent_commands = shared.agent_cmd.subscribe();
    // Only one agent is served at a time, so this never waits.
    let mut agent_data = shared.agent_data_rx.lock().await;
    // A viewer may have asked before the agent was (re)connected.
    let pending =
        (*lock(&shared.capture_target)).filter(|(id, _)| shared.manager.is_video_active(*id));
    if let Some((_, request)) = pending {
        let start = ServiceMessage::StartCapture {
            request: VideoRequest {
                keyframe: true,
                ..request
            },
        };
        if writer.write(&start).await.is_err() {
            return;
        }
    }
    if pending.is_some()
        && shared.audio_on.load(Ordering::SeqCst)
        && writer.write(&ServiceMessage::StartAudio).await.is_err()
    {
        return;
    }
    let mut activity = shared.activity.subscribe();
    activity.mark_changed();
    let mut shutdown = shared.shutdown.subscribe();
    let mut ticker = tokio::time::interval(PING_INTERVAL);
    let mut last_pong = Instant::now();
    let mut nonce = 0u64;
    let mut pictures = PictureForwarder::default();

    loop {
        tokio::select! {
            message = reader.read::<AgentMessage>() => match message {
                Ok(AgentMessage::Pong { nonce: echoed }) if echoed == nonce => last_pong = Instant::now(),
                Ok(AgentMessage::Pong { .. }) => {}
                Ok(AgentMessage::Video { frame }) => {
                    let target = *lock(&shared.capture_target);
                    let sender = target.and_then(|(id, _)| shared.manager.video_sender(id));
                    match (target, sender) {
                        (Some((local_id, request)), Some(sender)) => {
                            // Waiting here slows the agent down when the
                            // viewer's network cannot keep up.
                            if pictures.forward(local_id, frame, &sender).await {
                                tracing::debug!("a picture was dropped; asking the agent for a key frame");
                                let retry = ServiceMessage::StartCapture {
                                    request: VideoRequest { keyframe: true, ..request },
                                };
                                if writer.write(&retry).await.is_err() {
                                    break;
                                }
                            }
                        }
                        // Nobody is watching (any more).
                        _ => {
                            if writer.write(&ServiceMessage::StopCapture).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                Ok(AgentMessage::CaptureFailed { reason }) => {
                    tracing::warn!(%reason, "the desktop agent cannot capture the screen");
                    let target = lock(&shared.capture_target).take();
                    if let Some((local_id, _)) = target {
                        let _ = shared.manager.stop_video(local_id).await;
                    }
                    let _ = shared.agent_cmd.send(ServiceMessage::StopCapture);
                    if shared.audio_on.swap(false, Ordering::SeqCst) {
                        let _ = shared.agent_cmd.send(ServiceMessage::StopAudio);
                    }
                }
                Ok(AgentMessage::InputStatus { blocked, reason }) => {
                    // Only the currently authorised controller receives the
                    // remote diagnostic. Never broadcast it to other peers.
                    let target = *lock(&shared.capture_target);
                    if let Some((local_id, _)) = target
                        && shared.manager.session(local_id).is_some_and(|session| {
                            session.state.is_active()
                                && session.direction == tsremote_session::Direction::Incoming
                                && session.permissions.contains(tsremote_protocol::Permissions::CONTROL_INPUT)
                        })
                    {
                        let message = if blocked {
                            format!("[input-blocked] {}", reason.clone().unwrap_or_else(|| "Windows rejected remote input on the controlled PC.".into()))
                        } else {
                            "[input-ready] Remote input is accepted again on the controlled PC.".into()
                        };
                        let manager = shared.manager.clone();
                        tokio::spawn(async move { let _ = manager.send_notice(local_id, message).await; });
                    }
                    // This computer's local window also needs the diagnostic.
                    // Input contents never reach control clients.
                    shared.emit(Event::InputStatus { blocked, reason });
                }
                Ok(AgentMessage::Clipboard { text }) => {
                    // Copied on this desktop: for the device that views it.
                    let target = *lock(&shared.capture_target);
                    if let Some((local_id, _)) = target {
                        let manager = shared.manager.clone();
                        tokio::spawn(async move {
                            let _ = manager.send_clipboard(local_id, text).await;
                        });
                    }
                }
                Ok(AgentMessage::ScreenInfo { info }) => {
                    // For the device that views the screen.
                    let target = *lock(&shared.capture_target);
                    if let Some((local_id, _)) = target {
                        let manager = shared.manager.clone();
                        tokio::spawn(async move {
                            let _ = manager.send_screen_info(local_id, info).await;
                        });
                    }
                }
                Ok(AgentMessage::DesktopState { state }) => {
                    let target = *lock(&shared.capture_target);
                    if let Some((local_id, _)) = target {
                        let manager = shared.manager.clone();
                        tokio::spawn(async move { let _ = manager.send_desktop_state(local_id, state).await; });
                    }
                }
                Ok(AgentMessage::SecurityState { state }) => {
                    let target = *lock(&shared.capture_target);
                    if let Some((local_id, _)) = target {
                        let manager = shared.manager.clone();
                        tokio::spawn(async move { let _ = manager.send_security_state(local_id, state).await; });
                    }
                }
                Ok(AgentMessage::DesktopSettingsFailed { reason }) => {
                    let target = *lock(&shared.capture_target);
                    if let Some((local_id, _)) = target {
                        let manager = shared.manager.clone();
                        tokio::spawn(async move { let _ = manager.send_notice(local_id, format!("[desktop-settings] {reason}")).await; });
                    }
                }
                Ok(AgentMessage::HostDevicesState { state }) => {
                    let target = *lock(&shared.capture_target);
                    if let Some((local_id, _)) = target {
                        let manager = shared.manager.clone();
                        tokio::spawn(async move { let _ = manager.send_host_devices_state(local_id, state).await; });
                    }
                }
                Ok(AgentMessage::HostDisplayState { state }) => {
                    let virtual_devices: Vec<String> = state
                        .targets
                        .iter()
                        .filter(|target| target.active && target.is_virtual)
                        .map(|target| target.device.clone())
                        .collect();
                    *lock(&shared.host_virtual_displays) = Some(virtual_devices);
                    let target = *lock(&shared.capture_target);
                    if let Some((local_id, _)) = target {
                        let manager = shared.manager.clone();
                        tokio::spawn(async move { let _ = manager.send_host_display_state(local_id, state).await; });
                    }
                }
                Ok(AgentMessage::MicrophoneState { state }) => {
                    let target = *lock(&shared.capture_target);
                    if let Some((local_id, _)) = target {
                        let _ = shared.manager.send_microphone_state(local_id, state).await;
                    }
                }
                Ok(AgentMessage::Audio { data }) => {
                    let target = *lock(&shared.capture_target);
                    match target.filter(|_| shared.audio_on.load(Ordering::SeqCst)) {
                        // Sound never waits: a frame that cannot go out
                        // now is dropped.
                        Some((local_id, _)) => {
                            if let Some(sender) = shared.manager.audio_sender(local_id) {
                                let _ = sender.try_send(data);
                            }
                        }
                        None => {
                            if writer.write(&ServiceMessage::StopAudio).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                Ok(AgentMessage::FileDone { id, ok, message }) => {
                    if let Some(waiting) = lock(&shared.file_verdicts).remove(&id) {
                        let _ = waiting.send(if ok { Ok(message) } else { Err(message) });
                    }
                }
                Ok(AgentMessage::DesktopChanged { desktop: changed }) => {
                    desktop = changed;
                    shared.set_agent(view(desktop));
                }
                Ok(AgentMessage::Hello { .. }) => {
                    tracing::warn!("unexpected second hello from the agent");
                    break;
                }
                Err(e) => {
                    tracing::info!(reason = %e, "the agent disconnected");
                    break;
                }
            },
            _ = ticker.tick() => {
                if last_pong.elapsed() > PONG_TIMEOUT {
                    tracing::warn!("the agent stopped answering; dropping it");
                    break;
                }
                nonce += 1;
                if writer.write(&ServiceMessage::Ping { nonce }).await.is_err() {
                    break;
                }
            },
            Some(piece) = agent_data.recv() => {
                if writer.write(&piece).await.is_err() {
                    break;
                }
            },
            command = agent_commands.recv() => match command {
                Ok(message) => {
                    if writer.write(&message).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    let _recovery = shared.capture_fence.recover();
                    tracing::warn!(skipped, "commands for the agent were skipped; revoking uncertain desktop control");
                    let local_id = discard_lagged_commands(
                        &shared.capture_target, &shared.audio_on, &mut agent_commands,
                    );
                    // In particular, a lost StopCapture must not leave a
                    // temporary display mode or power request held forever.
                    if writer.write(&ServiceMessage::StopCapture).await.is_err() { break; }
                    if writer.write(&ServiceMessage::StopAudio).await.is_err() { break; }
                    if let Some(local_id) = local_id {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2), shared.manager.stop_video(local_id),
                        ).await;
                    }
                    // Drop requests accepted before/during cleanup before
                    // the fence allows another explicit ownership claim.
                    agent_commands = agent_commands.resubscribe();
                }
                Err(RecvError::Closed) => break,
            },
            changed = activity.changed() => {
                if changed.is_err() {
                    break;
                }
                let state = activity.borrow_and_update().clone();
                let message = ServiceMessage::State {
                    active_sessions: state.active_sessions,
                    peers: state.peers,
                };
                if writer.write(&message).await.is_err() {
                    break;
                }
            },
            _ = shutdown.changed() => {
                let _ = writer.write(&ServiceMessage::Shutdown { reason: "service stopping".into() }).await;
                break;
            }
        }
    }
}

/// A started agent process.
enum Child {
    /// Started in a user session with that user's token (service mode).
    AsUser(ChildProcess),
    /// Started as a child of this process (console mode).
    Local(Box<tokio::process::Child>),
}

impl Child {
    fn exited(&mut self) -> bool {
        match self {
            Child::AsUser(child) => !child.is_running(),
            Child::Local(child) => !matches!(child.try_wait(), Ok(None)),
        }
    }

    fn terminate(&mut self) {
        match self {
            Child::AsUser(child) => {
                let _ = child.terminate();
            }
            Child::Local(child) => {
                let _ = child.start_kill();
            }
        }
    }
}

struct Started {
    child: Child,
    expected: ExpectedAgent,
}

fn agent_arguments(shared: &Shared) -> Vec<String> {
    let mut args = vec!["agent".to_owned()];
    if let Some(instance) = &shared.paths.instance {
        args.extend(["--instance".to_owned(), instance.clone()]);
    }
    args
}

fn start_in_user_session(
    shared: &Shared,
    agent_exe: &Path,
    session: u32,
) -> Result<Started, String> {
    let user = session_user_name(session)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let token = SessionUserToken::system_for_session(session).map_err(|e| e.to_string())?;
    let info = token.info().map_err(|e| e.to_string())?;
    // UAC's secure desktop requires SYSTEM, rather than merely an elevated
    // administrator. Duplicate only the service's own token into this
    // signed-in session; pipe checks still pin PID, SID, session and image.
    tracing::info!(
        session,
        elevated = info.elevated,
        "starting the SYSTEM desktop agent for secure desktop control"
    );
    let mut arguments = agent_arguments(shared);
    arguments.extend([
        "--log-dir".to_owned(),
        shared.paths.log_dir().display().to_string(),
    ]);
    let child = spawn_as_user(&token, agent_exe, &arguments).map_err(|e| e.to_string())?;
    Ok(Started {
        expected: ExpectedAgent {
            process_id: child.process_id(),
            windows_session: session,
            user,
            user_sid: info.user_sid,
        },
        child: Child::AsUser(child),
    })
}

fn start_as_child(shared: &Shared, agent_exe: &Path) -> Result<Started, String> {
    let mut command = tokio::process::Command::new(agent_exe);
    command
        .args(agent_arguments(shared))
        // Console-mode specifics: where to log and which process to trust.
        .arg("--log-dir")
        .arg(shared.paths.log_dir())
        .arg("--server-pid")
        .arg(std::process::id().to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);
    let child = command
        .spawn()
        .map_err(|e| format!("{}: {e}", agent_exe.display()))?;
    let process_id = child.id().ok_or("the agent exited immediately")?;
    Ok(Started {
        expected: ExpectedAgent {
            process_id,
            windows_session: current_session_id().map_err(|e| e.to_string())?,
            user: std::env::var("USERNAME").unwrap_or_default(),
            user_sid: current_user_sid().map_err(|e| e.to_string())?,
        },
        child: Child::Local(Box::new(child)),
    })
}

/// Waits for `duration`, a Windows session change or shutdown.
/// Returns `true` when the service is shutting down.
async fn pause(shared: &Shared, shutdown: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    tokio::select! {
        () = tokio::time::sleep(duration) => {}
        () = shared.session_change.notified() => {}
        _ = shutdown.changed() => {}
    }
    *shutdown.borrow()
}

/// Keeps one agent running in the interactive session.
pub(crate) async fn supervise(
    shared: Arc<Shared>,
    agent_exe: Option<PathBuf>,
    mut shutdown: watch::Receiver<bool>,
) {
    if !shared.config.agent.auto_start {
        shared.set_agent(AgentView::Disabled);
        return;
    }
    let restart_delay = shared.config.agent.restart_delay();
    let mut failures = 0u32;

    while !*shutdown.borrow() {
        let Some(agent_exe) = agent_exe.as_ref().filter(|path| path.is_file()) else {
            shared.set_agent(AgentView::Failed {
                reason: format!(
                    "{} was not found in the directory of the service",
                    exe::MAIN
                ),
            });
            if pause(&shared, &mut shutdown, Duration::from_secs(30)).await {
                break;
            }
            continue;
        };

        // Which session should host the agent?
        let target_session = match shared.mode {
            RunMode::Console => None,
            RunMode::Service => {
                let session = active_console_session()
                    .filter(|s| matches!(session_user_name(*s), Ok(Some(_))));
                match session {
                    Some(session) => Some(session),
                    None => {
                        shared.set_agent(AgentView::NoInteractiveSession);
                        if pause(&shared, &mut shutdown, Duration::from_secs(5)).await {
                            break;
                        }
                        continue;
                    }
                }
            }
        };

        let started = {
            // Both start paths are synchronous. Hold the same mutex validate()
            // reads so a fast child cannot connect before its PID/SID/session
            // have been registered. Never hold this guard across an await.
            let mut expected_agent = lock(&shared.expected_agent);
            let started = match target_session {
                Some(session) => start_in_user_session(&shared, agent_exe, session),
                None => start_as_child(&shared, agent_exe),
            };
            if let Ok(started) = &started {
                // Publish Starting before allowing the child to publish its
                // Connected state, otherwise a quick handshake can be hidden.
                shared.set_agent(AgentView::Starting {
                    windows_session: started.expected.windows_session,
                });
                *expected_agent = Some(started.expected.clone());
            }
            started
        };
        let Started {
            mut child,
            expected,
        } = match started {
            Ok(started) => started,
            Err(reason) => {
                failures += 1;
                tracing::warn!(%reason, "cannot start the desktop agent");
                shared.set_agent(AgentView::Failed { reason });
                if pause(&shared, &mut shutdown, restart_delay * failures.min(10)).await {
                    break;
                }
                continue;
            }
        };
        tracing::info!(
            pid = expected.process_id,
            session = expected.windows_session,
            "desktop agent started"
        );
        // Watch the agent until it exits, its session goes away or we stop.
        let started_at = Instant::now();
        let mut ever_connected = false;
        let outcome = loop {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
                () = shared.session_change.notified() => {}
                () = shared.agent_gone.notified() => {}
                _ = shutdown.changed() => {}
            }
            if *shutdown.borrow() {
                break "shutdown";
            }
            ever_connected |= shared.agent_connected.load(Ordering::SeqCst);
            if child.exited() {
                break "exited";
            }
            if target_session.is_some() && active_console_session() != target_session {
                break "session changed";
            }
            if let Some(session) = target_session
                && !matches!(session_user_name(session), Ok(Some(ref user)) if user == &expected.user)
            {
                break "signed-in user changed or logged off";
            }
            if !ever_connected && started_at.elapsed() > CONNECT_DEADLINE {
                break "did not connect";
            }
            // The agent lost its pipe connection but keeps running.
            if ever_connected && !shared.agent_connected.load(Ordering::SeqCst) {
                break "disconnected";
            }
        };

        *lock(&shared.expected_agent) = None;
        if !child.exited() {
            // Even on pipe loss or a Windows session switch the agent may
            // be restoring a temporary monitor mode. Do not kill it while
            // its Drop handlers are returning the host to the saved mode.
            let _ = shared.agent_cmd.send(ServiceMessage::Shutdown {
                reason: outcome.into(),
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !child.exited() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        if !child.exited() {
            child.terminate();
        }
        if outcome == "shutdown" {
            break;
        }
        if matches!(
            outcome,
            "session changed" | "signed-in user changed or logged off"
        ) {
            // Never resume one user's remote view in another logged-on
            // user's desktop. Require the controller to explicitly request
            // a fresh view after the desktop identity changes.
            let (local_id, audio_was_on) =
                release_changed_desktop(&shared.capture_target, &shared.audio_on);
            if audio_was_on {
                let _ = shared.agent_cmd.send(ServiceMessage::StopAudio);
            }
            if let Some(local_id) = local_id {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    shared.manager.stop_video(local_id),
                )
                .await;
            }
        }
        tracing::info!(pid = expected.process_id, outcome, "desktop agent stopped");
        failures = if ever_connected && started_at.elapsed() > Duration::from_secs(30) {
            0
        } else {
            failures + 1
        };
        match outcome {
            "session changed" => shared.set_agent(AgentView::NoInteractiveSession),
            _ => shared.set_agent(AgentView::Failed {
                reason: format!("the agent {outcome}; restarting"),
            }),
        }
        let delay = if outcome == "session changed" {
            Duration::from_millis(500)
        } else {
            restart_delay * failures.clamp(1, 10)
        };
        if pause(&shared, &mut shutdown, delay).await {
            break;
        }
    }
    shared.set_agent(AgentView::Disabled);
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;
    use tsremote_protocol::input::InputEvent;

    #[tokio::test]
    async fn skipped_agent_commands_revoke_control_and_discard_the_retained_tail() {
        let request = VideoRequest {
            display: 0,
            max_width: 1920,
            fps: 30,
            bitrate_kbps: 8000,
            keyframe: false,
        };
        let capture = std::sync::Mutex::new(Some((17, request)));
        let audio = std::sync::atomic::AtomicBool::new(true);
        let fence = crate::state::CaptureFence::default();
        let (sender, mut commands) = tokio::sync::broadcast::channel(4);
        sender.send(ServiceMessage::StopCapture).unwrap();
        sender
            .send(ServiceMessage::StartCapture { request })
            .unwrap();
        sender
            .send(ServiceMessage::Input {
                events: vec![InputEvent::Key {
                    vk: 0x41,
                    down: true,
                }],
            })
            .unwrap();
        sender
            .send(ServiceMessage::SetClipboard {
                text: "obsolete".into(),
            })
            .unwrap();
        sender.send(ServiceMessage::StartAudio).unwrap();
        assert!(matches!(commands.recv().await, Err(RecvError::Lagged(_))));

        let recovery = fence.recover();
        assert_eq!(
            discard_lagged_commands(&capture, &audio, &mut commands),
            Some(17)
        );
        assert!(
            lock(&capture).is_none(),
            "a surviving active session is not permission to restart capture"
        );
        assert!(!audio.load(Ordering::SeqCst));
        assert!(
            matches!(
                commands.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "retained start/input/clipboard/audio commands must not be replayed"
        );

        // A new request races the asynchronous StopCapture/stop_video
        // cleanup. It must not leave a new owner or a start to replay after
        // the old session has been stopped.
        assert!(!fence.start(&capture, &audio, &sender, 17, request));
        assert!(lock(&capture).is_none());
        assert!(matches!(
            commands.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        let simultaneous_monitor_recovery = fence.recover();
        drop(recovery);
        assert!(!fence.start(&capture, &audio, &sender, 18, request));
        commands = commands.resubscribe();
        drop(simultaneous_monitor_recovery);

        // Only a fresh explicit request after both observers finish can
        // establish another owner and restart capture.
        assert!(fence.start(&capture, &audio, &sender, 18, request));
        assert_eq!(lock(&capture).map(|(id, _)| id), Some(18));
        assert_eq!(
            commands.recv().await.unwrap(),
            ServiceMessage::StartCapture { request }
        );
    }

    #[test]
    fn a_login_session_change_drops_the_old_desktop_and_audio_owner() {
        let capture = std::sync::Mutex::new(Some((
            17,
            VideoRequest {
                display: 0,
                max_width: 1920,
                fps: 30,
                bitrate_kbps: 8000,
                keyframe: false,
            },
        )));
        let audio = std::sync::atomic::AtomicBool::new(true);
        assert_eq!(release_changed_desktop(&capture, &audio), (Some(17), true));
        assert!(lock(&capture).is_none());
        assert!(!audio.load(Ordering::SeqCst));
        assert_eq!(release_changed_desktop(&capture, &audio), (None, false));
    }
}
