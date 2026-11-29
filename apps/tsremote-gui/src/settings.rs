//! Per-user window preferences. These never alter tailnet membership or pairing.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tsremote_core::error::{Error, Result};
use tsremote_core::paths::write_atomic;
use tsremote_core::{AppPaths, DataScope};
use tsremote_protocol::message::VideoRequest;

use crate::backend::Quality;

/// Defaults for the next remote view and preferences for this window.
///
/// The stored source settings are independent of local picture scaling. A
/// hidden device is only omitted from this window's list; its tailnet node,
/// permissions and TS Remote pairing are never changed here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    /// Index into [`Quality::PRESETS`]; `PRESETS.len()` means custom.
    /// Source values remain authoritative.
    pub quality_preset: usize,
    /// Maximum source width; zero keeps the remote display's original size.
    pub max_width: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
    /// Zero means fit; 100 means one source pixel per physical local pixel.
    pub scale_percent: u16,
    pub default_control: bool,
    pub default_sound: bool,
    /// Playback level on this computer; the controlled device is not changed.
    pub volume: f32,
    pub capture_system_shortcuts: bool,
    /// Synchronize text only while this viewer is in the foreground.
    pub clipboard_sync: bool,
    /// Allowed local shortcut exceptions: Tab, F4 and Escape virtual keys.
    pub local_shortcuts: Vec<u16>,
    pub show_notifications: bool,
    pub auto_recover: bool,
    pub hidden_devices: Vec<String>,
    pub overlay_opacity: f32,
    /// RGBA color of the remote-view floating control button.
    /// Stored as four 8-bit channels so the setting remains portable in TOML.
    pub overlay_color: [u8; 4],
    pub close_to_tray: bool,
    /// Quitting the program stops the installed background, so this computer
    /// is not controllable until the program is started again.
    pub stop_background_on_exit: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        let quality = Quality::PRESETS[Quality::DEFAULT_PRESET].1;
        Self {
            quality_preset: Quality::DEFAULT_PRESET,
            max_width: quality.max_width,
            fps: quality.fps,
            bitrate_kbps: quality.bitrate_kbps,
            scale_percent: 0,
            default_control: true,
            default_sound: true,
            volume: 1.0,
            capture_system_shortcuts: true,
            clipboard_sync: true,
            local_shortcuts: Vec::new(),
            show_notifications: false,
            auto_recover: true,
            hidden_devices: Vec::new(),
            overlay_opacity: 0.18,
            overlay_color: [0, 0, 0, 255],
            close_to_tray: true,
            stop_background_on_exit: false,
        }
    }
}

impl Preferences {
    /// The GUI's own settings file, separate from service configuration.
    pub fn path(instance: Option<&str>) -> Result<PathBuf> {
        Ok(AppPaths::resolve(DataScope::User, instance)?
            .data_dir
            .join("gui.toml"))
    }

    /// Loads this user's preferences. A first run starts with the defaults.
    ///
    /// I/O and parse errors are returned so that callers can show an error
    /// without silently replacing an existing file.
    pub fn load(instance: Option<&str>) -> Result<Self> {
        Self::load_from(&Self::path(instance)?)
    }

    /// Merges this window's changed fields into the latest persisted settings.
    /// Several native remote tabs share one preferences file.
    pub fn save_merged(&self, previous: &Self, instance: Option<&str>) -> Result<Self> {
        let path = Self::path(instance)?;
        let mut latest = Self::load_from(&path)?;
        Self::merge_changed(previous, self, &mut latest);
        latest = latest.normalized();
        latest.save_to(&path)?;
        Ok(latest)
    }

    fn merge_changed(previous: &Self, updated: &Self, latest: &mut Self) {
        macro_rules! merge_field {
            ($($field:ident),+ $(,)?) => { $(
                if updated.$field != previous.$field { latest.$field = updated.$field.clone(); }
            )+ };
        }
        merge_field!(
            quality_preset,
            max_width,
            fps,
            bitrate_kbps,
            scale_percent,
            default_control,
            default_sound,
            volume,
            capture_system_shortcuts,
            clipboard_sync,
            local_shortcuts,
            show_notifications,
            auto_recover,
            hidden_devices,
            overlay_opacity,
            overlay_color,
            close_to_tray
        );
    }

    fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str::<Self>(&text)
                .map(Self::normalized)
                .map_err(|error| Error::Config(format!("{}: {error}", path.display()))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(Error::io(path, error)),
        }
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        let preferences = self.clone().normalized();
        let text = toml::to_string_pretty(&preferences)
            .map_err(|error| Error::Config(error.to_string()))?;
        write_atomic(path, text.as_bytes())
    }

    /// Clamps persisted or edited values to the ranges the protocol supports.
    pub fn normalize(&mut self) {
        self.quality_preset = self.quality_preset.min(Quality::PRESETS.len());
        if self.max_width != 0 {
            self.max_width = self.max_width.max(320);
        }
        self.fps = self.fps.clamp(1, VideoRequest::MAX_FPS);
        self.volume = crate::remote::normalized_volume(self.volume);
        let mut shortcuts = Vec::new();
        for key in &self.local_shortcuts {
            if matches!(*key, 0x09 | 0x73 | 0x1b) && !shortcuts.contains(key) {
                shortcuts.push(*key);
            }
        }
        self.local_shortcuts = shortcuts;
        self.bitrate_kbps = self.bitrate_kbps.clamp(
            VideoRequest::MIN_BITRATE_KBPS,
            VideoRequest::MAX_BITRATE_KBPS,
        );
        if self.scale_percent != 0 {
            self.scale_percent = self.scale_percent.clamp(25, 400);
        }
        self.overlay_opacity = if self.overlay_opacity.is_finite() {
            self.overlay_opacity.clamp(0.08, 1.0)
        } else {
            Self::default().overlay_opacity
        };
        if self.overlay_color[3] == 0 {
            self.overlay_color[3] = 255;
        }
        let mut hidden = Vec::new();
        for id in &self.hidden_devices {
            let id = id.trim();
            if !id.is_empty() && !hidden.iter().any(|known| known == id) {
                hidden.push(id.to_owned());
            }
        }
        self.hidden_devices = hidden;
    }

    pub fn normalized(mut self) -> Self {
        self.normalize();
        self
    }

    /// Source settings to request for a remote view.
    pub fn quality(&self) -> Quality {
        let preferences = self.clone().normalized();
        Quality {
            max_width: preferences.max_width,
            fps: preferences.fps,
            bitrate_kbps: preferences.bitrate_kbps,
        }
    }

    /// Hides a stable Tailscale node id locally until the user scans again.
    /// Returns whether it was newly hidden.
    pub fn hide_device(&mut self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() || self.is_device_hidden(id) {
            return false;
        }
        self.hidden_devices.push(id.to_owned());
        true
    }

    pub fn is_device_hidden(&self, id: &str) -> bool {
        self.hidden_devices.iter().any(|hidden| hidden == id.trim())
    }

    /// Allows the next explicit device scan to show every detected node.
    /// Returns the number of locally hidden entries restored.
    pub fn rediscover(&mut self) -> usize {
        let count = self.hidden_devices.len();
        self.hidden_devices.clear();
        count
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn test_file() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir()
            .join(format!(
                "tsremote-gui-preferences-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
            .join("gui.toml")
    }

    #[test]
    fn defaults_start_with_a_compact_fit_view_and_remote_shortcuts() {
        let preferences = Preferences::default();
        assert_eq!(
            preferences.quality(),
            Quality::PRESETS[Quality::DEFAULT_PRESET].1
        );
        assert_eq!(preferences.scale_percent, 0);
        assert!(preferences.default_control);
        assert!(preferences.capture_system_shortcuts);
        assert!(preferences.auto_recover);
        assert!(!preferences.show_notifications);
        assert_eq!(preferences.overlay_opacity, 0.18);
        assert_eq!(preferences.overlay_color, [0, 0, 0, 255]);
        assert_eq!(preferences.volume, 1.0);
    }

    #[test]
    fn missing_file_and_new_fields_use_defaults() {
        let path = test_file();
        assert_eq!(
            Preferences::load_from(&path).unwrap(),
            Preferences::default()
        );
        let preferences: Preferences = toml::from_str("fps = 15\n").unwrap();
        assert_eq!(preferences.fps, 15);
        assert_eq!(preferences.max_width, Preferences::default().max_width);
        assert!(preferences.capture_system_shortcuts);
    }

    #[test]
    fn settings_round_trip_and_replace_the_previous_file_atomically() {
        let path = test_file();
        let mut preferences = Preferences::default();
        preferences.save_to(&path).unwrap();
        assert!(preferences.hide_device("node-one"));
        preferences.max_width = 0;
        preferences.fps = 60;
        preferences.volume = 0.35;
        preferences.local_shortcuts = vec![0x09, 0x73];
        preferences.bitrate_kbps = 25_000;
        preferences.scale_percent = 150;
        preferences.save_to(&path).unwrap();
        assert_eq!(Preferences::load_from(&path).unwrap(), preferences);
        assert!(!path.with_extension("toml.tmp").exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn concurrent_windows_merge_unrelated_settings_fields() {
        let baseline = Preferences::default();
        let mut quality_window = baseline.clone();
        quality_window.bitrate_kbps = 20_000;
        quality_window.fps = 90;
        let mut latest = baseline.clone();
        Preferences::merge_changed(&baseline, &quality_window, &mut latest);
        let mut main_window = baseline.clone();
        main_window.volume = 0.35;
        Preferences::merge_changed(&baseline, &main_window, &mut latest);
        assert_eq!(latest.bitrate_kbps, 20_000);
        assert_eq!(latest.fps, 90);
        assert_eq!(latest.volume, 0.35);
    }

    #[test]
    fn invalid_numeric_values_are_clamped_and_original_size_is_preserved() {
        let mut preferences = Preferences {
            quality_preset: usize::MAX,
            max_width: 12,
            fps: 255,
            bitrate_kbps: u32::MAX,
            scale_percent: 1,
            overlay_opacity: f32::NAN,
            hidden_devices: vec!["node-a".into(), " node-a ".into(), String::new()],
            ..Preferences::default()
        };
        preferences.normalize();
        assert_eq!(preferences.quality_preset, Quality::PRESETS.len());
        assert_eq!(preferences.max_width, 320);
        assert_eq!(preferences.fps, 144);
        assert_eq!(preferences.bitrate_kbps, VideoRequest::MAX_BITRATE_KBPS);
        assert_eq!(preferences.scale_percent, 25);
        assert_eq!(preferences.overlay_opacity, 0.18);
        assert_eq!(preferences.overlay_color, [0, 0, 0, 255]);
        assert_eq!(preferences.hidden_devices, ["node-a"]);
        preferences.max_width = 0;
        preferences.fps = 0;
        preferences.bitrate_kbps = 0;
        preferences.scale_percent = 500;
        preferences.overlay_opacity = 1.5;
        preferences.normalize();
        assert_eq!(preferences.quality().max_width, 0);
        assert_eq!(preferences.fps, 1);
        assert_eq!(preferences.bitrate_kbps, 200);
        assert_eq!(preferences.scale_percent, 400);
        assert_eq!(preferences.overlay_opacity, 1.0);
    }

    #[test]
    fn playback_volume_and_local_shortcuts_are_normalized() {
        let mut preferences = Preferences {
            volume: f32::NAN,
            local_shortcuts: vec![0x09, 0xff, 0x73, 0x09, 0x1b, 0x00],
            ..Preferences::default()
        };
        preferences.normalize();
        assert_eq!(preferences.volume, 1.0);
        assert_eq!(preferences.local_shortcuts, [0x09, 0x73, 0x1b]);
        preferences.volume = -0.5;
        preferences.normalize();
        assert_eq!(preferences.volume, 0.0);
        preferences.volume = 1.5;
        preferences.normalize();
        assert_eq!(preferences.volume, 1.0);
        for fps in [30, 60, 90, 144] {
            preferences.fps = fps;
            preferences.normalize();
            assert_eq!(preferences.quality().fps, fps);
        }
    }

    #[test]
    fn hidden_devices_can_be_detected_again_without_revoking_anything() {
        let mut preferences = Preferences::default();
        assert!(preferences.hide_device(" node-a "));
        assert!(!preferences.hide_device("node-a"));
        assert!(!preferences.hide_device(""));
        assert!(preferences.is_device_hidden("node-a"));
        assert_eq!(preferences.rediscover(), 1);
        assert_eq!(preferences.rediscover(), 0);
        assert!(!preferences.is_device_hidden("node-a"));
    }

    #[test]
    fn malformed_file_is_reported_without_replacing_it() {
        let path = test_file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "fps = 'not a number'\n").unwrap();
        assert!(Preferences::load_from(&path).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fps = 'not a number'\n"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
