//! State shared by the tasks of the daemon.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tsremote_core::config::BindMode;
use tsremote_core::{AppPaths, Config};
use tsremote_ipc::agent::ServiceMessage;

use crate::files::AgentVerdict;
use tsremote_ipc::control::{
    AgentView, Event, ListenerView, PairingView, SessionView, StatusInfo, TailscaleView,
    TrustedView,
};
use tsremote_protocol::Permissions;
use tsremote_protocol::message::VideoRequest;
use tsremote_security::{DeviceIdentity, PairingManager, TrustStore, TrustedDevice};
use tsremote_session::{SessionInfo, SessionManager};
use tsremote_tailscale::{CachingProvider, ConnectionPath, TailscaleProvider};

use crate::daemon::RunMode;

/// The Tailscale back end used by the daemon.
pub(crate) type Tailscale = CachingProvider<Arc<dyn TailscaleProvider>>;

/// The agent process the service started and expects on the agent pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpectedAgent {
    pub process_id: u32,
    pub windows_session: u32,
    pub user: String,
    pub user_sid: String,
}

/// Summary of the sessions, mirrored to the desktop agent.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Activity {
    pub active_sessions: u32,
    pub peers: Vec<String>,
}

/// Serializes the synchronous ownership handoff against asynchronous queue
/// recovery. Both event observers may recover at once; the last one releases
/// the fence only after it has discarded its uncertain command tail.
#[derive(Default)]
pub(crate) struct CaptureFence {
    recoveries: AtomicUsize,
}

pub(crate) struct CaptureRecovery<'a>(&'a CaptureFence);

impl Drop for CaptureRecovery<'_> {
    fn drop(&mut self) {
        self.0.recoveries.fetch_sub(1, Ordering::SeqCst);
    }
}

impl CaptureFence {
    pub fn recover(&self) -> CaptureRecovery<'_> {
        self.recoveries.fetch_add(1, Ordering::SeqCst);
        CaptureRecovery(self)
    }

    /// Check ownership and enqueue its command as one synchronous operation.
    /// Recovery cannot revoke an owner, discard the queue and then receive a
    /// delayed command whose authorization check preceded that revocation.
    pub fn with_owner<R>(
        &self,
        target: &Mutex<Option<(u64, VideoRequest)>>,
        local_id: u64,
        action: impl FnOnce() -> R,
    ) -> Option<R> {
        let target = lock(target);
        if self.recoveries.load(Ordering::SeqCst) != 0
            || !target.is_some_and(|(id, _)| id == local_id)
        {
            return None;
        }
        Some(action())
    }

    pub fn start(
        &self,
        target: &Mutex<Option<(u64, VideoRequest)>>,
        audio_on: &AtomicBool,
        commands: &broadcast::Sender<ServiceMessage>,
        local_id: u64,
        request: VideoRequest,
    ) -> bool {
        let mut target = lock(target);
        if self.recoveries.load(Ordering::SeqCst) != 0 {
            return false;
        }
        let previous = target.replace((local_id, request));
        if previous.is_some_and(|(id, _)| id != local_id) {
            let _ = commands.send(ServiceMessage::StopCapture);
            if audio_on.swap(false, Ordering::SeqCst) {
                let _ = commands.send(ServiceMessage::StopAudio);
            }
        }
        // Keep enqueueing under the same target lock: a recovery that races
        // this claim must clear its owner before discarding the queued start.
        let _ = commands.send(ServiceMessage::StartCapture { request });
        true
    }
}

pub(crate) struct Shared {
    pub mode: RunMode,
    pub paths: AppPaths,
    pub config: Config,
    pub device_name: String,
    pub identity: Arc<DeviceIdentity>,
    pub trust: Arc<TrustStore>,
    pub pairing: Arc<PairingManager>,
    pub manager: SessionManager,
    pub tailscale: Arc<Tailscale>,
    pub events: broadcast::Sender<Event>,
    /// Tells every task of the daemon to stop.
    pub shutdown: watch::Sender<bool>,
    /// Set when a client asks a console-mode daemon to stop.
    pub stop_request: watch::Sender<bool>,
    pub started: Instant,
    pub listener: Mutex<ListenerView>,
    pub agent: Mutex<AgentView>,
    /// Network path last reported by Tailscale for each session.
    pub session_paths: Mutex<HashMap<u64, ConnectionPath>>,
    pub expected_agent: Mutex<Option<ExpectedAgent>>,
    pub agent_connected: AtomicBool,
    /// Signalled when the agent's pipe connection ends.
    pub agent_gone: Notify,
    /// Signalled when Windows reports a logon, logoff or console change.
    pub session_change: Notify,
    pub activity: watch::Sender<Activity>,
    /// The device that views the screen also wants the sound.
    pub audio_on: AtomicBool,
    /// Clipboard text from devices this device controls, with the session
    /// it arrived on. Only clients that view that session receive it.
    pub clipboard_in: broadcast::Sender<(u64, Arc<str>)>,
    /// Serialize video ownership changes and their remote requests so a
    /// closing window cannot stop a stream another window just started.
    pub video_viewers: tokio::sync::Mutex<crate::viewers::Viewers>,
    /// Pieces of files for the desktop agent. Unlike `agent_cmd` nothing
    /// is ever skipped here, and a slow agent slows the sender down.
    pub agent_data: mpsc::Sender<ServiceMessage>,
    pub agent_data_rx: tokio::sync::Mutex<mpsc::Receiver<ServiceMessage>>,
    /// Files handed to the agent that it has not answered yet.
    pub file_verdicts: Mutex<HashMap<u64, oneshot::Sender<AgentVerdict>>>,
    /// Capture and input commands for the desktop agent.
    pub agent_cmd: broadcast::Sender<ServiceMessage>,
    /// The incoming session whose peer views this device's screen, with
    /// the parameters it asked for. One viewer at a time.
    pub capture_target: Mutex<Option<(u64, VideoRequest)>>,
    pub capture_fence: CaptureFence,
    pub virtual_display_installing: AtomicBool,
    /// Number of virtual monitors added during the active remote session(s),
    /// reclaimed automatically once the last viewer disconnects.
    pub session_virtual_monitors: AtomicU32,
    /// Active virtual display device names last reported by the interactive desktop
    /// agent (`None` until reported or after disconnect). Needed because Session 0
    /// `EnumDisplayDevicesW` cannot observe interactive user displays.
    pub host_virtual_displays: Mutex<Option<Vec<String>>>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    pub fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// Loopback (development) mode: connections do not use Tailscale.
    pub fn loopback(&self) -> bool {
        self.config.network.bind == BindMode::Loopback
    }

    pub fn listener_view(&self) -> ListenerView {
        lock(&self.listener).clone()
    }

    pub fn set_listener(&self, view: ListenerView) {
        let changed = {
            let mut guard = lock(&self.listener);
            let changed = *guard != view;
            *guard = view.clone();
            changed
        };
        if changed {
            self.emit(Event::Listener(view));
        }
    }

    pub fn agent_view(&self) -> AgentView {
        lock(&self.agent).clone()
    }

    pub fn set_agent(&self, view: AgentView) {
        let changed = {
            let mut guard = lock(&self.agent);
            let changed = *guard != view;
            *guard = view.clone();
            changed
        };
        if changed {
            tracing::info!(agent = ?view, "desktop agent state changed");
            self.emit(Event::Agent(view));
        }
    }

    pub fn session_view(&self, session: SessionInfo) -> SessionView {
        let path = lock(&self.session_paths)
            .get(&session.local_id)
            .cloned()
            .unwrap_or_default();
        SessionView { session, path }
    }

    pub fn trusted_view(device: &TrustedDevice) -> TrustedView {
        TrustedView {
            device_id: device.device_id,
            fingerprint: device.device_id.fingerprint(),
            name: device.name.clone(),
            paired_at_unix: device.paired_at_unix,
            last_seen_unix: device.last_seen_unix,
            permissions: device.permissions,
            incoming_allowed: device.permissions.contains(Permissions::INCOMING_SESSION),
            tailscale_node_id: device.tailscale_node_id.clone(),
            tailscale_name: device.tailscale_name.clone(),
        }
    }

    /// Recomputes the activity summary sent to the agent.
    pub fn refresh_activity(&self) {
        let sessions = self.manager.sessions();
        let mut peers: Vec<String> = sessions
            .iter()
            .filter(|s| s.state.is_active())
            .map(|s| s.peer_name.clone())
            .collect();
        peers.sort();
        peers.dedup();
        let activity = Activity {
            active_sessions: sessions.iter().filter(|s| s.state.is_active()).count() as u32,
            peers,
        };
        self.activity.send_if_modified(|current| {
            if *current == activity {
                false
            } else {
                *current = activity;
                true
            }
        });
    }

    pub async fn tailscale_view(&self) -> TailscaleView {
        match self.tailscale.status().await {
            Ok(snapshot) => {
                let me = snapshot.self_device.as_ref();
                TailscaleView {
                    available: true,
                    error: None,
                    backend: snapshot.backend.to_string(),
                    hint: snapshot.backend.hint().to_owned(),
                    version: snapshot.version.clone(),
                    tailnet: snapshot.tailnet_name.clone(),
                    self_name: me.map(|d| d.name.clone()),
                    self_address: me
                        .and_then(|d| d.preferred_address())
                        .map(|a| a.to_string()),
                    self_node_id: me.map(|d| d.stable_id.clone()),
                    peers_total: snapshot.peers.len(),
                    peers_online: snapshot.peers.iter().filter(|p| p.online).count(),
                    health: snapshot.health.clone(),
                }
            }
            Err(e) => TailscaleView {
                available: false,
                error: Some(e.to_string()),
                backend: e.kind().to_owned(),
                ..TailscaleView::default()
            },
        }
    }

    pub async fn status(&self) -> StatusInfo {
        StatusInfo {
            ipc_version: tsremote_ipc::IPC_VERSION,
            app_version: tsremote_core::version::VERSION.to_owned(),
            device_id: self.identity.device_id(),
            fingerprint: self.identity.device_id().fingerprint(),
            device_name: self.device_name.clone(),
            mode: self.mode.name().to_owned(),
            instance: self.paths.instance.clone(),
            process_id: std::process::id(),
            uptime_secs: self.started.elapsed().as_secs(),
            data_dir: self.paths.data_dir.display().to_string(),
            port: self.config.network.port,
            bind: if self.loopback() {
                "loopback"
            } else {
                "tailscale"
            }
            .to_owned(),
            require_tailscale_identity: self.require_node(),
            listener: self.listener_view(),
            tailscale: self.tailscale_view().await,
            agent: self.agent_view(),
            pairing: self.pairing.status().map(|s| PairingView {
                expires_in_secs: s.expires_in.as_secs(),
                attempts_left: s.attempts_left,
            }),
            sessions: self.manager.sessions().len(),
            trusted_devices: self.trust.len(),
        }
    }

    /// Whether peers must be verified Tailscale nodes. Loopback connections
    /// do not travel through Tailscale, so the check cannot apply to them.
    pub fn require_node(&self) -> bool {
        self.config.security.require_tailscale_identity && !self.loopback()
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;
    use tsremote_protocol::input::InputEvent;

    #[test]
    fn capture_commands_cannot_outlive_their_ownership_check() {
        let fence = CaptureFence::default();
        let request = VideoRequest {
            display: 0,
            max_width: 1920,
            fps: 30,
            bitrate_kbps: 8000,
            keyframe: false,
        };
        let target = Mutex::new(Some((17, request)));
        let (sender, mut commands) = broadcast::channel(8);
        let queued = fence.with_owner(&target, 17, || {
            assert!(
                target.try_lock().is_err(),
                "ownership must remain locked until its input is enqueued"
            );
            sender
                .send(ServiceMessage::Input {
                    events: vec![InputEvent::Key {
                        vk: 0x41,
                        down: true,
                    }],
                })
                .unwrap();
        });
        assert!(queued.is_some());
        assert!(matches!(
            commands.try_recv(),
            Ok(ServiceMessage::Input { .. })
        ));

        let recovery = fence.recover();
        // Before recovery has even cleared the old target, every owner-
        // dependent command must already be unable to enter the agent queue.
        let pending = [
            ServiceMessage::Input { events: vec![] },
            ServiceMessage::SetClipboard {
                text: "obsolete".into(),
            },
            ServiceMessage::StartAudio,
            ServiceMessage::ConfigureDesktop {
                request: tsremote_protocol::message::DesktopConfigure {
                    display: 0,
                    mode: None,
                    restore_mode: false,
                    prevent_sleep: true,
                },
            },
            ServiceMessage::ConfigureSecurity {
                request: tsremote_protocol::message::SecurityConfigure { lock_on_end: true },
            },
            ServiceMessage::ConfigureMicrophone {
                command: tsremote_protocol::message::MicrophoneCommand::Stop,
            },
            ServiceMessage::MicrophoneFrame {
                sequence: 1,
                data: vec![1],
            },
        ];
        for message in pending {
            assert!(
                fence
                    .with_owner(&target, 17, || sender.send(message))
                    .is_none()
            );
        }
        assert!(matches!(
            commands.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        *lock(&target) = None;
        drop(recovery);
        assert!(
            fence
                .with_owner(&target, 17, || sender.send(ServiceMessage::StartAudio))
                .is_none()
        );
        *lock(&target) = Some((18, request));
        assert!(
            fence
                .with_owner(&target, 17, || sender.send(ServiceMessage::StartAudio))
                .is_none()
        );
        assert!(
            fence
                .with_owner(&target, 18, || sender.send(ServiceMessage::StartAudio))
                .is_some()
        );
        assert!(matches!(
            commands.try_recv(),
            Ok(ServiceMessage::StartAudio)
        ));
    }
}
