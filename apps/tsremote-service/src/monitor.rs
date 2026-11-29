//! Background observers: session events and the network path of sessions.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use std::sync::atomic::Ordering;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

use tsremote_ipc::agent::ServiceMessage;
use tsremote_ipc::control::Event;
use tsremote_session::SessionEvent;
use tsremote_tailscale::{ConnectionPath, TailscaleProvider};

use crate::state::{Shared, lock};

/// How often the path of active sessions is compared with Tailscale's view.
const PATH_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Whether a session may change the controlled computer's displays: it must be
/// an incoming control session that currently owns the screen.
fn display_change_authorized(shared: &Shared, local_id: u64) -> bool {
    shared.manager.session(local_id).is_some_and(|session| {
        session.direction == tsremote_session::Direction::Incoming
            && session.state.is_active()
            && session.permissions.contains(
                tsremote_protocol::Permissions::VIEW_SCREEN
                    | tsremote_protocol::Permissions::CONTROL_INPUT,
            )
    }) && shared.manager.is_video_active(local_id)
        && shared
            .capture_fence
            .with_owner(&shared.capture_target, local_id, || ())
            .is_some()
}

/// A device change of the pinned virtual display driver.
#[derive(Clone, Copy)]
enum VirtualTask {
    Count(bool),
    Mode(u32, u32),
}

fn has_active_virtual_display(shared: &Shared) -> bool {
    if !tsremote_platform::virtual_display::active_display_names().is_empty() {
        return true;
    }
    lock(&shared.host_virtual_displays)
        .as_ref()
        .is_some_and(|devices| !devices.is_empty())
}

async fn reclaim_session_virtual_monitors(shared: Arc<Shared>) {
    let count = shared.session_virtual_monitors.swap(0, Ordering::SeqCst);
    if count == 0 {
        return;
    }
    // Wait briefly for the agent's StopCapture -> DesktopSettings::finish to
    // restore physical displays via SetDisplayConfig before removing virtual ones.
    tokio::time::sleep(Duration::from_millis(700)).await;
    if lock(&shared.capture_target).is_some() {
        shared
            .session_virtual_monitors
            .fetch_add(count, Ordering::SeqCst);
        return;
    }
    if shared
        .virtual_display_installing
        .swap(true, Ordering::SeqCst)
    {
        shared
            .session_virtual_monitors
            .fetch_add(count, Ordering::SeqCst);
        return;
    }
    let result = tokio::task::spawn_blocking(move || {
        for _ in 0..count {
            let active_in_gdi =
                !tsremote_platform::virtual_display::active_display_names().is_empty();
            if !active_in_gdi
                && tsremote_platform::virtual_display::configured_monitor_count() == Some(0)
            {
                break;
            }
            match tsremote_platform::virtual_display::set_monitor_count(false) {
                Ok(message) => {
                    if message.contains("0 个") {
                        break;
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, "failed to reclaim session virtual display");
                    break;
                }
            }
        }
    })
    .await;
    shared
        .virtual_display_installing
        .store(false, Ordering::SeqCst);
    if result.is_ok() {
        let _ = shared.agent_cmd.send(ServiceMessage::ConfigureHostDisplay {
            request: tsremote_protocol::message::HostDisplayConfigure {
                action: tsremote_protocol::message::HostDisplayAction::Refresh,
            },
        });
        let _ = shared.agent_cmd.send(ServiceMessage::ConfigureHostDevices {
            request: tsremote_protocol::message::HostDevicesConfigure {
                mute_speakers: None,
                virtual_display: None,
                disable_virtual_display: false,
            },
        });
    }
}

/// Adds or removes one virtual monitor, or offers one exact mode to the driver.
///
/// The driver reads its settings when the adapter starts, so this runs in the
/// background (LocalSystem) rather than in the desktop agent: the agent is an
/// ordinary user process and cannot restart a display device. The agent is
/// asked to refresh its list twice, because Windows enumerates the new monitor
/// asynchronously. Returns `true` when the driver change succeeded.
async fn configure_virtual_monitors(
    shared: Arc<Shared>,
    local_id: u64,
    task: VirtualTask,
) -> bool {
    use tsremote_protocol::message::{HostDisplayConfigure, VirtualDisplayInstallResult};
    let authorized = display_change_authorized(&shared, local_id);
    let result = if !authorized {
        Err("远控已停止或控制权限已撤销，未修改虚拟屏。".to_owned())
    } else if shared
        .virtual_display_installing
        .swap(true, Ordering::SeqCst)
    {
        Err("被控端已有一个虚拟屏任务，请稍后刷新。".to_owned())
    } else {
        let before = tsremote_platform::virtual_display::active_display_names();
        let gdi_visible_before = !before.is_empty();
        let before_count = before.len();
        let result = tokio::task::spawn_blocking(move || match task {
            VirtualTask::Count(add) => {
                let message = tsremote_platform::virtual_display::set_monitor_count(add)?;
                if !add && gdi_visible_before {
                    // Wait for GDI removal only when this process has user-session visibility.
                    let mut current = tsremote_platform::virtual_display::active_display_names();
                    let removed_all = message.contains("0 个");
                    for _ in 0..8 {
                        if (removed_all && current.is_empty())
                            || (!removed_all && current.len() < before_count)
                        {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(400));
                        current = tsremote_platform::virtual_display::active_display_names();
                    }
                    if removed_all && !current.is_empty() {
                        return Err(format!(
                            "虚拟屏配置文件已更新，但 Windows 仍保留了虚拟显示设备（{}）；请检查设备管理器。",
                            current.join("、")
                        ));
                    }
                }
                Ok(message)
            }
            VirtualTask::Mode(width, height) => {
                tsremote_platform::virtual_display::ensure_mode(width, height)
            }
        })
        .await
        .unwrap_or_else(|error| Err(format!("被控端虚拟屏任务异常：{error}")));
        shared
            .virtual_display_installing
            .store(false, Ordering::SeqCst);
        if result.is_ok() {
            match task {
                VirtualTask::Count(true) => {
                    shared
                        .session_virtual_monitors
                        .fetch_add(1, Ordering::SeqCst);
                }
                VirtualTask::Count(false) => {
                    let _ = shared.session_virtual_monitors.try_update(
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                        |v| Some(v.saturating_sub(1)),
                    );
                }
                VirtualTask::Mode(..) => {}
            }
            let refresh_display = || ServiceMessage::ConfigureHostDisplay {
                request: HostDisplayConfigure {
                    action: tsremote_protocol::message::HostDisplayAction::Refresh,
                },
            };
            let refresh_devices = || ServiceMessage::ConfigureHostDevices {
                request: tsremote_protocol::message::HostDevicesConfigure {
                    mute_speakers: None,
                    virtual_display: None,
                    disable_virtual_display: false,
                },
            };
            let _ = shared.agent_cmd.send(refresh_display());
            let _ = shared.agent_cmd.send(refresh_devices());
            let commands = shared.agent_cmd.clone();
            tokio::spawn(async move {
                for delay in [2u64, 6] {
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                    let _ = commands.send(refresh_display());
                    let _ = commands.send(refresh_devices());
                }
            });
        }
        result
    };
    let ok = result.is_ok();
    let result = match result {
        Ok(reason) => VirtualDisplayInstallResult {
            ok: true,
            reason: tsremote_protocol::message::truncate_reason(reason),
        },
        Err(reason) => VirtualDisplayInstallResult {
            ok: false,
            reason: tsremote_protocol::message::truncate_reason(reason),
        },
    };
    let _ = shared
        .manager
        .send_virtual_display_install_result(local_id, result)
        .await;
    ok
}

async fn install_remote_virtual_display(shared: Arc<Shared>, local_id: u64) {
    use tsremote_protocol::message::{HostDevicesConfigure, VirtualDisplayInstallResult};
    let authorized = display_change_authorized(&shared, local_id);
    let result = if !authorized {
        Err("远控已停止或控制权限已撤销，未安装驱动。".to_owned())
    } else if shared
        .virtual_display_installing
        .swap(true, Ordering::SeqCst)
    {
        Err("被控端已有一个虚拟显示驱动安装任务，请稍后刷新。".to_owned())
    } else {
        let result =
            tokio::task::spawn_blocking(|| tsremote_platform::virtual_display::install(false))
                .await
                .unwrap_or_else(|error| Err(format!("被控端安装任务异常：{error}")));
        shared
            .virtual_display_installing
            .store(false, Ordering::SeqCst);
        if result.is_ok() {
            let _ = shared.agent_cmd.send(ServiceMessage::ConfigureHostDevices {
                request: HostDevicesConfigure {
                    mute_speakers: None,
                    virtual_display: None,
                    disable_virtual_display: false,
                },
            });
            let _ = shared.agent_cmd.send(ServiceMessage::ConfigureHostDisplay {
                request: tsremote_protocol::message::HostDisplayConfigure {
                    action: tsremote_protocol::message::HostDisplayAction::Refresh,
                },
            });
            // Driver arrival is asynchronous. Refresh again after Windows has
            // enumerated the new adapter, without interrupting the session.
            let commands = shared.agent_cmd.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let _ = commands.send(ServiceMessage::ConfigureHostDevices {
                    request: HostDevicesConfigure {
                        mute_speakers: None,
                        virtual_display: None,
                        disable_virtual_display: false,
                    },
                });
            });
        }
        result
    };
    let result = match result {
        Ok(reason) => VirtualDisplayInstallResult {
            ok: true,
            reason: tsremote_protocol::message::truncate_reason(reason),
        },
        Err(reason) => VirtualDisplayInstallResult {
            ok: false,
            reason: tsremote_protocol::message::truncate_reason(reason),
        },
    };
    let _ = shared
        .manager
        .send_virtual_display_install_result(local_id, result)
        .await;
}

/// A skipped stop/ownership event must never leave host input, clipboard,
/// display or power settings attached to an uncertain viewer. StopCapture
/// releases all of those on the agent, including microphone rendering.
fn release_uncertain_capture(
    target: &std::sync::Mutex<Option<(u64, tsremote_protocol::message::VideoRequest)>>,
    audio_on: &std::sync::atomic::AtomicBool,
    commands: &tokio::sync::broadcast::Sender<ServiceMessage>,
) -> Option<u64> {
    let previous = lock(target).take().map(|(id, _)| id);
    let _ = commands.send(ServiceMessage::StopCapture);
    audio_on.store(false, Ordering::SeqCst);
    let _ = commands.send(ServiceMessage::StopAudio);
    previous
}

/// Forwards session events to control clients and keeps derived state fresh.
pub(crate) async fn forward_session_events(
    shared: Arc<Shared>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut events = shared.manager.subscribe();
    loop {
        let event = tokio::select! {
            event = events.recv() => event,
            _ = shutdown.changed() => break,
        };
        match event {
            Ok(event) => {
                // Screen sharing and input are for the desktop agent. Input
                // in particular must never reach the clients of the control
                // pipe: it would reveal what the remote user types.
                let event = match event {
                    SessionEvent::VideoRequested { local_id, request } => {
                        if !shared.manager.session(local_id).is_some_and(|session| {
                            session.direction == tsremote_session::Direction::Incoming
                                && session.state.is_active()
                        }) || !shared.manager.is_video_active(local_id)
                        {
                            continue;
                        }
                        if shared.agent_connected.load(Ordering::SeqCst) {
                            tracing::info!(
                                session = local_id,
                                ?request,
                                "screen sharing requested"
                            );
                            // A request that arrives during overflow cleanup
                            // must not restart capture after its view was stopped.
                            shared.capture_fence.start(
                                &shared.capture_target,
                                &shared.audio_on,
                                &shared.agent_cmd,
                                local_id,
                                request,
                            );
                        } else {
                            tracing::warn!(
                                session = local_id,
                                "screen sharing requested but no desktop agent is connected"
                            );
                            let manager = shared.manager.clone();
                            tokio::spawn(async move {
                                let _ = manager.stop_video(local_id).await;
                            });
                        }
                        continue;
                    }
                    SessionEvent::VideoStopped { local_id } => {
                        let was_target = {
                            let mut target = lock(&shared.capture_target);
                            let matches = target.is_some_and(|(id, _)| id == local_id);
                            if matches {
                                *target = None;
                                let _ = shared.agent_cmd.send(ServiceMessage::StopCapture);
                                if shared.audio_on.swap(false, Ordering::SeqCst) {
                                    let _ = shared.agent_cmd.send(ServiceMessage::StopAudio);
                                }
                            }
                            matches
                        };
                        if was_target {
                            tracing::info!(session = local_id, "screen sharing ended");
                            tokio::spawn(reclaim_session_virtual_monitors(shared.clone()));
                        }
                        SessionEvent::VideoStopped { local_id }
                    }
                    SessionEvent::Input { local_id, events } => {
                        // Only the device that currently sees the screen may
                        // control it.
                        let _ = shared.capture_fence.with_owner(
                            &shared.capture_target,
                            local_id,
                            || {
                                let _ = shared.agent_cmd.send(ServiceMessage::Input { events });
                            },
                        );
                        continue;
                    }
                    SessionEvent::DesktopConfigure { local_id, request } => {
                        let accepted = shared.agent_connected.load(Ordering::SeqCst)
                            && shared
                                .capture_fence
                                .with_owner(&shared.capture_target, local_id, || {
                                    let _ = shared
                                        .agent_cmd
                                        .send(ServiceMessage::ConfigureDesktop { request });
                                })
                                .is_some();
                        if !accepted {
                            let manager = shared.manager.clone();
                            tokio::spawn(async move {
                                let _ = manager
                                    .send_notice(
                                        local_id,
                                        "[desktop-settings] 当前远控画面已停止，未修改显示设置。"
                                            .into(),
                                    )
                                    .await;
                            });
                        }
                        continue;
                    }
                    SessionEvent::SecurityConfigure { local_id, request } => {
                        let accepted = shared.agent_connected.load(Ordering::SeqCst)
                            && shared
                                .capture_fence
                                .with_owner(&shared.capture_target, local_id, || {
                                    let _ = shared
                                        .agent_cmd
                                        .send(ServiceMessage::ConfigureSecurity { request });
                                })
                                .is_some();
                        if !accepted {
                            let manager = shared.manager.clone();
                            tokio::spawn(async move {
                                let _ = manager
                                    .send_notice(
                                        local_id,
                                        "[security-settings] 当前远控画面已停止，未修改安全设置。"
                                            .into(),
                                    )
                                    .await;
                            });
                        }
                        continue;
                    }
                    SessionEvent::HostDevicesConfigure { local_id, request } => {
                        let accepted = shared.agent_connected.load(Ordering::SeqCst)
                            && shared
                                .capture_fence
                                .with_owner(&shared.capture_target, local_id, || {
                                    let _ = shared
                                        .agent_cmd
                                        .send(ServiceMessage::ConfigureHostDevices { request });
                                })
                                .is_some();
                        if !accepted {
                            let manager = shared.manager.clone();
                            tokio::spawn(async move {
                                let _ = manager
                                    .send_notice(
                                        local_id,
                                        "[desktop-settings] 当前远控画面已停止，未修改被控端设备。"
                                            .into(),
                                    )
                                    .await;
                            });
                        }
                        continue;
                    }
                    SessionEvent::HostDisplayConfigure { local_id, request } => {
                        // Creating or removing a monitor is a device change that
                        // needs administrator rights, so the background performs
                        // it instead of the ordinary-user desktop agent.
                        match request.action {
                            tsremote_protocol::message::HostDisplayAction::AddVirtual => {
                                let shared = shared.clone();
                                tokio::spawn(configure_virtual_monitors(
                                    shared,
                                    local_id,
                                    VirtualTask::Count(true),
                                ));
                                continue;
                            }
                            tsremote_protocol::message::HostDisplayAction::RemoveVirtual {
                                ..
                            } => {
                                let shared = shared.clone();
                                tokio::spawn(configure_virtual_monitors(
                                    shared,
                                    local_id,
                                    VirtualTask::Count(false),
                                ));
                                continue;
                            }
                            tsremote_protocol::message::HostDisplayAction::EnsureVirtualMode {
                                width,
                                height,
                            } => {
                                let shared = shared.clone();
                                tokio::spawn(configure_virtual_monitors(
                                    shared,
                                    local_id,
                                    VirtualTask::Mode(u32::from(width), u32::from(height)),
                                ));
                                continue;
                            }
                            tsremote_protocol::message::HostDisplayAction::OnlyVirtual {
                                enabled: true,
                            } if !has_active_virtual_display(&shared) => {
                                let shared = shared.clone();
                                tokio::spawn(async move {
                                    if !configure_virtual_monitors(
                                        shared.clone(),
                                        local_id,
                                        VirtualTask::Count(true),
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                    for _ in 0..10 {
                                        if has_active_virtual_display(&shared) {
                                            break;
                                        }
                                        tokio::time::sleep(Duration::from_millis(400)).await;
                                    }
                                    let _ = shared.capture_fence.with_owner(
                                        &shared.capture_target,
                                        local_id,
                                        || {
                                            let _ = shared.agent_cmd.send(
                                                ServiceMessage::ConfigureHostDisplay { request },
                                            );
                                        },
                                    );
                                });
                                continue;
                            }
                            _ => {}
                        }
                        let accepted = shared.agent_connected.load(Ordering::SeqCst)
                            && shared
                                .capture_fence
                                .with_owner(&shared.capture_target, local_id, || {
                                    let _ = shared
                                        .agent_cmd
                                        .send(ServiceMessage::ConfigureHostDisplay { request });
                                })
                                .is_some();
                        if !accepted {
                            let manager = shared.manager.clone();
                            tokio::spawn(async move {
                                let _ = manager
                                    .send_notice(
                                        local_id,
                                        "[display-settings] 当前远控画面已停止，未修改显示拓扑。"
                                            .into(),
                                    )
                                    .await;
                            });
                        }
                        continue;
                    }
                    SessionEvent::VirtualDisplayInstall { local_id } => {
                        let shared = shared.clone();
                        tokio::spawn(install_remote_virtual_display(shared, local_id));
                        continue;
                    }
                    SessionEvent::AudioRequested { local_id, enabled } => {
                        // Sound accompanies the screen: only its viewer gets it.
                        let _ = shared.capture_fence.with_owner(
                            &shared.capture_target,
                            local_id,
                            || {
                                if shared.audio_on.swap(enabled, Ordering::SeqCst) != enabled {
                                    tracing::info!(session = local_id, enabled, "sound sharing");
                                    let _ = shared.agent_cmd.send(if enabled {
                                        ServiceMessage::StartAudio
                                    } else {
                                        ServiceMessage::StopAudio
                                    });
                                }
                            },
                        );
                        continue;
                    }
                    SessionEvent::MicrophoneConfigure { local_id, command } => {
                        if shared.agent_connected.load(Ordering::SeqCst) {
                            let _ = shared.capture_fence.with_owner(
                                &shared.capture_target,
                                local_id,
                                || {
                                    if matches!(
                                        command,
                                        tsremote_protocol::message::MicrophoneCommand::Start { .. }
                                    ) {
                                        shared.audio_on.store(false, Ordering::SeqCst);
                                        let _ = shared.agent_cmd.send(ServiceMessage::StopAudio);
                                    }
                                    let _ = shared
                                        .agent_cmd
                                        .send(ServiceMessage::ConfigureMicrophone { command });
                                },
                            );
                        }
                        continue;
                    }
                    SessionEvent::MicrophoneFrame {
                        local_id,
                        sequence,
                        data,
                    } => {
                        let _ = shared.capture_fence.with_owner(
                            &shared.capture_target,
                            local_id,
                            || {
                                let _ = shared
                                    .agent_cmd
                                    .send(ServiceMessage::MicrophoneFrame { sequence, data });
                            },
                        );
                        continue;
                    }
                    SessionEvent::Clipboard {
                        local_id,
                        from_controller,
                        text,
                    } => {
                        if from_controller {
                            // Only the device that views the screen may
                            // change the clipboard of this desktop.
                            let _ = shared.capture_fence.with_owner(
                                &shared.capture_target,
                                local_id,
                                || {
                                    let _ = shared
                                        .agent_cmd
                                        .send(ServiceMessage::SetClipboard { text });
                                },
                            );
                        } else {
                            // For the client that views that device.
                            let _ = shared.clipboard_in.send((local_id, text.into()));
                        }
                        continue;
                    }
                    other => other,
                };
                match &event {
                    SessionEvent::Paired { .. } => shared.emit(Event::TrustChanged),
                    SessionEvent::Updated { session } if session.state.is_closed() => {
                        lock(&shared.session_paths).remove(&session.local_id);
                        let was_target = {
                            let mut target = lock(&shared.capture_target);
                            let matches = target.is_some_and(|(id, _)| id == session.local_id);
                            if matches {
                                *target = None;
                                let _ = shared.agent_cmd.send(ServiceMessage::StopCapture);
                                if shared.audio_on.swap(false, Ordering::SeqCst) {
                                    let _ = shared.agent_cmd.send(ServiceMessage::StopAudio);
                                }
                            }
                            matches
                        };
                        if was_target {
                            tracing::info!(
                                session = session.local_id,
                                "session closed; releasing capture and virtual displays"
                            );
                            tokio::spawn(reclaim_session_virtual_monitors(shared.clone()));
                        }
                    }
                    _ => {}
                }
                // Pairing consumes the code, successful or locked out.
                if matches!(
                    event,
                    SessionEvent::Paired { .. } | SessionEvent::Rejected { .. }
                ) && !shared.pairing.is_active()
                {
                    shared.emit(Event::PairingChanged { active: false });
                }
                shared.emit(Event::Session(event));
                shared.refresh_activity();
            }
            Err(RecvError::Lagged(skipped)) => {
                let _recovery = shared.capture_fence.recover();
                tracing::warn!(
                    skipped,
                    "session events were skipped; releasing uncertain remote desktop ownership"
                );
                if let Some(local_id) = release_uncertain_capture(
                    &shared.capture_target,
                    &shared.audio_on,
                    &shared.agent_cmd,
                ) {
                    // Poll stop here so video_active is cleared before any
                    // retained VideoRequested event can be processed again.
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        shared.manager.stop_video(local_id),
                    )
                    .await;
                }
                // The retained tail can still contain an old Start/Input. A
                // new explicit video request re-establishes ownership.
                events = shared.manager.subscribe();
                shared.refresh_activity();
            }
            Err(RecvError::Closed) => break,
        }
    }
}

/// Watches which path Tailscale uses for the peers of active sessions and
/// reports changes (for example DERP → direct).
///
/// The path comes from the fields Tailscale reports for that purpose; it is
/// never derived from the address or from the fact that QUIC works.
pub(crate) async fn watch_paths(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            () = tokio::time::sleep(PATH_POLL_INTERVAL) => {}
            _ = shutdown.changed() => break,
        }
        if shared.loopback() {
            continue;
        }
        let sessions: Vec<_> = shared
            .manager
            .sessions()
            .into_iter()
            .filter(|s| s.state.is_active() && s.tailscale_node_id.is_some())
            .collect();
        if sessions.is_empty() {
            lock(&shared.session_paths).clear();
            continue;
        }
        let snapshot = shared.tailscale.status_for_authorization().await.ok();
        if shared.require_node() {
            for session in &sessions {
                let node_id = session.tailscale_node_id.as_deref().unwrap_or_default();
                let allowed = snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot.backend.is_running()
                        && snapshot.peer_by_stable_id(node_id).is_some_and(|peer| {
                            !peer.key_expired
                                && session
                                    .remote_addr
                                    .is_some_and(|address| peer.addresses.contains(&address.ip()))
                        })
                }) && (session.direction != tsremote_session::Direction::Incoming
                    || shared.trust.tailnet_allowed(node_id));
                if !allowed {
                    shared
                        .manager
                        .disconnect_device(
                            session.peer_device_id,
                            tsremote_protocol::types::CloseReason::REVOKED,
                        )
                        .await;
                }
            }
        }
        let Some(snapshot) = snapshot else { continue };

        let mut current: HashMap<u64, ConnectionPath> = HashMap::new();
        let mut changes = Vec::new();
        {
            let mut known = lock(&shared.session_paths);
            for session in &sessions {
                let node = session.tailscale_node_id.as_deref().unwrap_or_default();
                let path = snapshot
                    .peer_by_stable_id(node)
                    .map(|d| d.path.clone())
                    .unwrap_or_default();
                let previous = known.get(&session.local_id).cloned();
                if previous.as_ref() != Some(&path)
                    && !(previous.is_none() && path == ConnectionPath::Unknown)
                {
                    changes.push((
                        session.local_id,
                        session.peer_name.clone(),
                        previous.unwrap_or_default(),
                        path.clone(),
                    ));
                }
                current.insert(session.local_id, path);
            }
            *known = current;
        }
        for (local_id, peer_name, old, new) in changes {
            tracing::info!(session = local_id, peer = %peer_name, from = %old, to = %new, "network path changed");
            shared.emit(Event::PathChanged {
                local_id,
                peer_name,
                old,
                new,
            });
        }
    }
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;
    use std::sync::{Mutex, atomic::AtomicBool};
    use tsremote_protocol::message::VideoRequest;

    #[test]
    fn skipped_session_events_release_host_capture_and_sound_before_resuming() {
        let target = Mutex::new(Some((
            42,
            VideoRequest {
                display: 0,
                max_width: 1920,
                fps: 30,
                bitrate_kbps: 8000,
                keyframe: false,
            },
        )));
        let audio_on = AtomicBool::new(true);
        let (commands, mut received) = tokio::sync::broadcast::channel(4);
        assert_eq!(
            release_uncertain_capture(&target, &audio_on, &commands),
            Some(42)
        );
        assert!(lock(&target).is_none());
        assert!(!audio_on.load(Ordering::SeqCst));
        assert!(matches!(
            received.try_recv(),
            Ok(ServiceMessage::StopCapture)
        ));
        assert!(matches!(received.try_recv(), Ok(ServiceMessage::StopAudio)));
        assert_eq!(
            release_uncertain_capture(&target, &audio_on, &commands),
            None
        );
    }
}
