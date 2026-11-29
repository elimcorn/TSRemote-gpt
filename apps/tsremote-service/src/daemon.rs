//! Assembling and running the daemon.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;
use tsremote_core::{AppPaths, Config, DataScope, DeviceId};
use tsremote_ipc::control::{AgentView, ListenerView, StatusInfo};
use tsremote_ipc::server::PipeServer;
use tsremote_platform::fs_security::{
    SDDL_ADMIN_ONLY_TREE, apply_protected_dacl, owner_sid, sddl_user_only_tree,
};
use tsremote_platform::instance::InstanceClaim;
use tsremote_platform::pipe::PipeAccess;
use tsremote_platform::security::{current_user_sid, is_admin_controlled_sid};
use tsremote_security::{DeviceIdentity, PairingManager, TrustStore};
use tsremote_session::{
    NoNodeVerification, NodeVerifier, SessionManager, SessionSettings, TailscaleNodeVerifier,
};
use tsremote_tailscale::{CachingProvider, CliProvider, TailscaleProvider};

use crate::state::{Activity, Shared, Tailscale};
use crate::{agent_host, control, files, listener, monitor};

/// Time sessions get to close cleanly when the daemon stops.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[cfg(test)]
mod persistence_tests {
    use super::*;

    #[tokio::test]
    async fn a_missing_identity_never_orphans_existing_pairings() {
        let instance = format!("identity-{}", std::process::id());
        let dir =
            std::env::temp_dir().join(format!("tsremote-identity-guard-{}", std::process::id()));
        let paths = AppPaths::with_data_dir(DataScope::User, &dir, Some(&instance)).unwrap();
        paths.ensure_dirs().unwrap();
        let existing = b"existing paired-device records must remain untouched";
        std::fs::write(paths.trust_store_file(), existing).unwrap();
        let result = Daemon::start(DaemonOptions::new(
            RunMode::Console,
            paths.clone(),
            Config::default(),
        ))
        .await;
        assert!(matches!(result, Err(DaemonError::Untrusted { .. })));
        assert!(!paths.identity_file().exists());
        assert_eq!(std::fs::read(paths.trust_store_file()).unwrap(), existing);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// How the daemon was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// By the Windows service control manager, as LocalSystem.
    Service,
    /// As an ordinary process of the current user.
    Console,
}

impl RunMode {
    pub fn name(self) -> &'static str {
        match self {
            RunMode::Service => "service",
            RunMode::Console => "console",
        }
    }
}

/// Everything needed to start a daemon.
pub struct DaemonOptions {
    pub mode: RunMode,
    pub paths: AppPaths,
    pub config: Config,
    /// Replaces the Tailscale CLI back end. Used by tests that need a
    /// deterministic tailnet; the product never sets it.
    pub tailscale: Option<Arc<dyn TailscaleProvider>>,
    /// Executable started with the `agent` sub-command as the desktop agent;
    /// defaults to `tsremote.exe` in the directory of this program.
    pub agent_exe: Option<PathBuf>,
}

impl DaemonOptions {
    pub fn new(mode: RunMode, paths: AppPaths, config: Config) -> Self {
        Self {
            mode,
            paths,
            config,
            tailscale: None,
            agent_exe: None,
        }
    }
}

/// Why the daemon could not start.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error(transparent)]
    Core(#[from] tsremote_core::Error),
    #[error(transparent)]
    Security(#[from] tsremote_security::SecurityError),
    #[error(transparent)]
    Platform(#[from] tsremote_platform::PlatformError),
    /// A file or directory could have been planted by an unprivileged user.
    #[error("refusing to use {path}: {reason}")]
    Untrusted { path: String, reason: String },
    /// Another instance already serves the control pipe.
    #[error("another TS Remote service instance is already running ({0})")]
    AlreadyRunning(String),
}

fn untrusted(path: &std::path::Path, owner: &str) -> DaemonError {
    DaemonError::Untrusted {
        path: path.display().to_string(),
        reason: format!(
            "it is owned by {owner}, not by an administrator or the system. Inspect it and \
             delete it from an elevated prompt, then start the service again"
        ),
    }
}

/// Prepares the machine-wide data directory for a service running as
/// LocalSystem.
///
/// `%ProgramData%` lets every user create sub-directories, so an
/// unprivileged user could have created the directory (and files in it)
/// before the service was installed. The directory and the files the service
/// reads must therefore be owned by an administrator-controlled account, and
/// access is restricted to LocalSystem and Administrators.
pub fn prepare_machine_data_dir(paths: &AppPaths) -> Result<(), DaemonError> {
    std::fs::create_dir_all(&paths.data_dir)
        .map_err(|e| tsremote_core::Error::io(&paths.data_dir, e))?;
    let owner = owner_sid(&paths.data_dir)?;
    if !is_admin_controlled_sid(&owner) {
        return Err(untrusted(&paths.data_dir, &owner));
    }
    apply_protected_dacl(&paths.data_dir, SDDL_ADMIN_ONLY_TREE)?;
    paths.ensure_dirs()?;
    for file in [
        paths.config_file(),
        paths.identity_file(),
        paths.trust_store_file(),
    ] {
        if file.exists() {
            let owner = owner_sid(&file)?;
            if !is_admin_controlled_sid(&owner) {
                return Err(untrusted(&file, &owner));
            }
        }
    }
    Ok(())
}

/// A running daemon.
pub struct Daemon {
    shared: Arc<Shared>,
    tasks: Vec<JoinHandle<()>>,
    _instance: InstanceClaim,
}

#[cfg(test)]
mod viewer_tests;

impl Daemon {
    /// Starts the daemon. Must be called inside a Tokio runtime.
    pub async fn start(options: DaemonOptions) -> Result<Self, DaemonError> {
        let DaemonOptions {
            mode,
            paths,
            config,
            tailscale,
            agent_exe,
        } = options;
        config.validate()?;

        let user_sid = current_user_sid()?;
        let (control_access, agent_access) = match mode {
            RunMode::Console => (
                PipeAccess::User(user_sid.clone()),
                PipeAccess::User(user_sid.clone()),
            ),
            // Privileged desktop agents are SYSTEM; still verify their
            // exact process, interactive session and image after connecting.
            RunMode::Service => (
                PipeAccess::InteractiveUsers,
                PipeAccess::User(tsremote_platform::security::SID_LOCAL_SYSTEM.to_owned()),
            ),
        };
        // A lifetime claim survives control-client churn and also serializes
        // processes before either can mutate identity or pairing files. Pipe
        // names are case-insensitive, so the kernel claim uses the same key.
        let instance_name = format!(
            r"Global\tsremote-daemon-{}",
            paths.instance.as_deref().unwrap_or("").to_ascii_lowercase()
        );
        let claim_access = match mode {
            RunMode::Console => format!("D:P(A;;GA;;;SY)(A;;0x00100000;;;{user_sid})"),
            RunMode::Service => {
                "D:P(A;;GA;;;SY)(A;;0x00100000;;;BA)(A;;0x00100000;;;IU)".to_owned()
            }
        };
        let instance = InstanceClaim::try_acquire(&instance_name, &claim_access)
            .map_err(|error| {
                if error.is_access_denied() {
                    DaemonError::AlreadyRunning(paths.control_pipe_name())
                } else {
                    error.into()
                }
            })?
            .ok_or_else(|| DaemonError::AlreadyRunning(paths.control_pipe_name()))?;
        // Keep the first-pipe check as compatibility protection against older
        // running builds which do not hold a kernel instance claim.
        let control_pipe = PipeServer::bind(&paths.control_pipe_name(), &control_access, 16)
            .map_err(|e| match e {
                tsremote_platform::PlatformError::Io { .. } => {
                    DaemonError::AlreadyRunning(paths.control_pipe_name())
                }
                other => other.into(),
            })?;
        let agent_pipe = PipeServer::bind(&paths.agent_pipe_name(), &agent_access, 4)?;
        match (mode, paths.scope) {
            (RunMode::Service, DataScope::Machine) => prepare_machine_data_dir(&paths)?,
            _ => {
                paths.ensure_dirs()?;
                // Per-user data: nobody but the user and the system.
                apply_protected_dacl(&paths.secure_dir(), &sddl_user_only_tree(&user_sid)?)?;
            }
        }

        if !paths.identity_file().is_file() && paths.trust_store_file().is_file() {
            return Err(DaemonError::Untrusted {
                path: paths.identity_file().display().to_string(),
                reason: "the device identity is missing while paired-device records still exist; restore the matching identity backup or select the original data source instead of generating a replacement".to_owned(),
            });
        }
        let (identity, created) = DeviceIdentity::load_or_create(&paths.identity_file())?;
        let identity = Arc::new(identity);
        if created {
            tracing::info!(device = %identity.device_id(), "created a new device identity");
        }
        let trust = Arc::new(TrustStore::load(&paths.trust_store_file())?);
        let pairing = Arc::new(PairingManager::new());

        let backend: Arc<dyn TailscaleProvider> =
            tailscale.unwrap_or_else(|| Arc::new(CliProvider::new(&config.tailscale)));
        let tailscale: Arc<Tailscale> = Arc::new(CachingProvider::new(
            backend,
            config.tailscale.status_cache(),
        ));

        let loopback = config.network.bind == tsremote_core::config::BindMode::Loopback;
        let require_node = config.security.require_tailscale_identity && !loopback;
        let verifier: Arc<dyn NodeVerifier> = if loopback {
            Arc::new(NoNodeVerification)
        } else {
            Arc::new(TailscaleNodeVerifier::new(tailscale.clone()))
        };
        let device_name = config.effective_device_name();
        let manager = SessionManager::new(
            identity.clone(),
            trust.clone(),
            pairing.clone(),
            verifier,
            SessionSettings {
                device_name: device_name.clone(),
                network: config.network.clone(),
                session: config.session.clone(),
                require_tailscale_identity: require_node,
            },
        );

        let (events, _) = broadcast::channel(512);
        let (shutdown, _) = watch::channel(false);
        let (stop_request, _) = watch::channel(false);
        let (activity, _) = watch::channel(Activity::default());
        let (agent_data, agent_data_rx) = tokio::sync::mpsc::channel(4);
        let shared = Arc::new(Shared {
            mode,
            paths,
            config,
            device_name,
            identity,
            trust,
            pairing,
            manager,
            tailscale,
            events,
            shutdown,
            stop_request,
            started: Instant::now(),
            listener: Mutex::new(ListenerView::Starting),
            agent: Mutex::new(AgentView::Disabled),
            session_paths: Mutex::new(HashMap::new()),
            expected_agent: Mutex::new(None),
            agent_connected: AtomicBool::new(false),
            agent_gone: Notify::new(),
            session_change: Notify::new(),
            activity,
            audio_on: AtomicBool::new(false),
            clipboard_in: broadcast::channel(16).0,
            video_viewers: tokio::sync::Mutex::new(crate::viewers::Viewers::default()),
            agent_data,
            agent_data_rx: tokio::sync::Mutex::new(agent_data_rx),
            file_verdicts: Mutex::new(HashMap::new()),
            agent_cmd: broadcast::channel(256).0,
            capture_target: Mutex::new(None),
            capture_fence: crate::state::CaptureFence::default(),
            virtual_display_installing: AtomicBool::new(false),
            session_virtual_monitors: std::sync::atomic::AtomicU32::new(0),
            host_virtual_displays: Mutex::new(None),
        });
        tracing::info!(
            version = tsremote_core::version::VERSION,
            mode = mode.name(),
            device = %shared.identity.device_id(),
            name = %shared.device_name,
            data_dir = %shared.paths.data_dir.display(),
            trusted_devices = shared.trust.len(),
            "TS Remote service started"
        );

        let agent_exe = agent_exe.or_else(agent_host::default_agent_exe);
        let mut tasks = Vec::new();
        {
            let (shared, stop) = (shared.clone(), shared.shutdown.subscribe());
            tasks.push(tokio::spawn(async move {
                control_pipe
                    .run(stop, move |pipe, peer| {
                        control::handle_client(shared.clone(), pipe, peer)
                    })
                    .await;
            }));
        }
        {
            let (shared, stop, exe) = (
                shared.clone(),
                shared.shutdown.subscribe(),
                agent_exe.clone(),
            );
            tasks.push(tokio::spawn(async move {
                agent_pipe
                    .run(stop, move |pipe, peer| {
                        agent_host::handle_agent(shared.clone(), exe.clone(), pipe, peer)
                    })
                    .await;
            }));
        }
        tasks.push(tokio::spawn(listener::run(
            shared.clone(),
            shared.shutdown.subscribe(),
        )));
        tasks.push(tokio::spawn(monitor::forward_session_events(
            shared.clone(),
            shared.shutdown.subscribe(),
        )));
        tasks.push(tokio::spawn(files::receive(
            shared.clone(),
            shared.shutdown.subscribe(),
        )));
        tasks.push(tokio::spawn(monitor::watch_paths(
            shared.clone(),
            shared.shutdown.subscribe(),
        )));
        tasks.push(tokio::spawn(agent_host::supervise(
            shared.clone(),
            agent_exe,
            shared.shutdown.subscribe(),
        )));

        Ok(Self {
            shared,
            tasks,
            _instance: instance,
        })
    }

    pub fn device_id(&self) -> DeviceId {
        self.shared.identity.device_id()
    }

    pub fn control_pipe_name(&self) -> String {
        self.shared.paths.control_pipe_name()
    }

    /// Address of the QUIC listener, once it is listening.
    pub fn listener_addr(&self) -> Option<SocketAddr> {
        match self.shared.listener_view() {
            ListenerView::Listening { addr } => Some(addr),
            _ => None,
        }
    }

    pub async fn status(&self) -> StatusInfo {
        self.shared.status().await
    }

    /// Tells the daemon that Windows reported a logon, logoff or console
    /// change, so that the desktop agent is re-evaluated immediately.
    pub fn notify_session_change(&self) {
        self.shared.session_change.notify_waiters();
    }

    /// Resolves when a client asked the daemon to stop (console mode).
    pub async fn stop_requested(&self) {
        let mut requests = self.shared.stop_request.subscribe();
        while !*requests.borrow() {
            if requests.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Stops the daemon: sessions are closed first so that peers are told
    /// why, then every task is stopped.
    pub async fn shutdown(self) {
        tracing::info!("TS Remote service stopping");
        self.shared.manager.shutdown(SHUTDOWN_GRACE).await;
        let _ = self.shared.shutdown.send(true);
        for task in self.tasks {
            if tokio::time::timeout(Duration::from_secs(6), task)
                .await
                .is_err()
            {
                tracing::warn!("a service task did not stop in time");
            }
        }
        tracing::info!("TS Remote service stopped");
    }
}
