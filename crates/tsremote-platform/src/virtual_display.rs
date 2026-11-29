//! Optional signed virtual display driver, embedded so service installs are offline.
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
use windows::core::PCWSTR;

const SCRIPT: &str = include_str!("../../../installer/scripts/install-virtual-display.ps1");
const MONITORS_SCRIPT: &str =
    include_str!("../../../installer/scripts/virtual-display-monitors.ps1");
const DRIVER: &[u8] = include_bytes!("../../../installer/vendor/VirtualDisplayDriver-25.7.23.zip");
static INSTALL: Mutex<()> = Mutex::new(());

/// The driver creates at most this many virtual monitors. It matches
/// `HostDisplayState::virtual_limit` reported to the controlling device.
pub const MAX_VIRTUAL_MONITORS: u32 = 4;

fn ps_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn install_source(zip: &str, result: &str) -> String {
    // The script itself travels as an immutable command-line argument. Only the
    // signed, hash-pinned ZIP is read from writable staging; no script-file race.
    format!(
        "& {{\n{SCRIPT}\n}} -SourceZip {} -ResultPath {}",
        ps_literal(zip),
        ps_literal(result)
    )
}

fn monitors_source(action: &str, result: &str) -> String {
    format!(
        "& {{\n{MONITORS_SCRIPT}\n}} -Action {} -MaxMonitors {MAX_VIRTUAL_MONITORS} -ResultPath {}",
        ps_literal(action),
        ps_literal(result)
    )
}

fn mode_source(width: u32, height: u32, result: &str) -> String {
    format!(
        "& {{\n{MONITORS_SCRIPT}\n}} -Action {} -Width {width} -Height {height} -MaxMonitors {MAX_VIRTUAL_MONITORS} -ResultPath {}",
        ps_literal("mode"),
        ps_literal(result)
    )
}

fn powershell_exe() -> PathBuf {
    std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

fn encoded_command(source: &str) -> Vec<String> {
    let bytes: Vec<u8> = source.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-ExecutionPolicy".into(),
        "Bypass".into(),
        "-EncodedCommand".into(),
        encoded,
    ]
}

/// Runs one embedded script on THIS computer. `Ok(false)` means the script
/// reported a failure in its result file; `Err` means it could not run at all.
fn run_script(
    source: &str,
    allow_elevation: bool,
    timeout: Duration,
    timeout_message: &str,
) -> std::result::Result<bool, String> {
    let elevated = crate::security::is_elevated();
    if !elevated && !allow_elevation {
        return Err("被控端后台没有管理员权限。请在被控端首页的“本机状态与后台管理”完成操作，或安装并启动新版 Windows 服务后重试。".into());
    }
    let args = encoded_command(source);
    let powershell = powershell_exe();
    if elevated {
        let mut child = Command::new(&powershell)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .spawn()
            .map_err(|e| format!("无法启动被控端显示设置任务：{e}"))?;
        let started = Instant::now();
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                return Ok(status.success());
            }
            if started.elapsed() >= timeout {
                return Err(timeout_message.to_owned());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let outcome = crate::elevate::run_elevated(&powershell, &args, timeout);
    if matches!(&outcome, Err(crate::PlatformError::Timeout(_))) {
        return Err(timeout_message.to_owned());
    }
    match outcome.map_err(|e| e.to_string())? {
        crate::elevate::ElevatedOutcome::Exited(code) => Ok(code == 0),
        crate::elevate::ElevatedOutcome::Declined => {
            Err("已取消管理员授权，未修改被控端显示设置。".into())
        }
    }
}

/// Add or remove one configured virtual monitor on THIS computer.
///
/// The driver keeps its monitor count in `vdd_settings.xml` and reads it when
/// the adapter starts, so the script rewrites the count and restarts the
/// device. Every other setting is preserved and the device is never removed.
pub fn set_monitor_count(add: bool) -> std::result::Result<String, String> {
    let detail =
        edit_monitors(move |report| monitors_source(if add { "add" } else { "remove" }, report))?;
    let count = detail
        .strip_prefix("count=")
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0);
    Ok(if count == 0 {
        "已移除全部虚拟屏（0 个）；可用“＋ 虚拟屏”重新添加。".to_owned()
    } else if add {
        format!("已新增虚拟屏，驱动现在提供 {count} 个虚拟屏；正在刷新被控端显示屏列表。")
    } else {
        format!("已删除一个虚拟屏，驱动现在提供 {count} 个虚拟屏；正在刷新被控端显示屏列表。")
    })
}

/// Offers one exact mode on the virtual display driver of THIS computer.
///
/// The driver only knows the resolutions in its settings file, so a controller
/// resolution it was never installed with could not be selected at all. The
/// script appends the entry, keeps every existing one and restarts the adapter.
pub fn ensure_mode(width: u32, height: u32) -> std::result::Result<String, String> {
    if !(320..=16384).contains(&width) || !(200..=16384).contains(&height) {
        return Err("虚拟屏不支持该分辨率尺寸。".into());
    }
    edit_monitors(|report| mode_source(width, height, report))?;
    Ok(format!(
        "已为被控端虚拟屏添加 {width}×{height} 分辨率；正在刷新显示屏列表。"
    ))
}

/// Runs the monitor-count script and returns its result line (`count=N`).
fn edit_monitors(source: impl FnOnce(&str) -> String) -> std::result::Result<String, String> {
    let _guard = INSTALL
        .try_lock()
        .map_err(|_| "该电脑正在安装或调整虚拟屏，请稍候。".to_owned())?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("tsremote-vdd-count-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&directory).map_err(|e| format!("无法准备虚拟屏设置：{e}"))?;
    let result = (|| {
        let report = directory.join("result.txt");
        let source = source(&report.to_string_lossy());
        let success = run_script(
            &source,
            false,
            Duration::from_secs(90),
            "调整虚拟屏超过 90 秒，Windows 可能仍在重启显示设备；请稍后刷新显示屏列表。",
        )?;
        let detail = std::fs::read_to_string(&report).unwrap_or_default();
        let detail = detail.trim().to_owned();
        if !success {
            return Err(format!(
                "虚拟屏设置失败：{}",
                if detail.is_empty() {
                    "Windows 未提供结果，请在被控端设备管理器中检查虚拟显示设备。"
                } else {
                    &detail
                }
            ));
        }
        Ok(detail)
    })();
    let _ = std::fs::remove_dir_all(directory);
    result
}

/// Install on THIS computer. Remote services pass false, so a non-elevated
/// background returns an actionable error rather than showing UAC in session 0.
pub fn install(allow_elevation: bool) -> std::result::Result<String, String> {
    let _guard = INSTALL
        .try_lock()
        .map_err(|_| "该电脑正在安装虚拟屏，请稍候。".to_owned())?;
    let elevated = crate::security::is_elevated();
    if !elevated && !allow_elevation {
        return Err("被控端后台没有管理员权限。请在被控端首页的“本机状态与后台管理”安装虚拟屏，或安装并启动新版 Windows 服务后重试。".into());
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("tsremote-vdd-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&directory).map_err(|e| format!("无法准备虚拟屏安装：{e}"))?;
    let mut installer_may_be_running = false;
    let result = (|| {
        let zip = directory.join("driver.zip");
        let report = directory.join("result.txt");
        std::fs::write(&zip, DRIVER).map_err(|e| format!("无法读取内置虚拟屏安装包：{e}"))?;
        let source = install_source(&zip.to_string_lossy(), &report.to_string_lossy());
        let success = match run_script(
            &source,
            allow_elevation,
            Duration::from_secs(180),
            "虚拟屏安装超过 180 秒，安装进程可能仍在运行；已保留其安装文件。请稍后刷新，或在被控端检查设备管理器后重试。",
        ) {
            Ok(success) => success,
            Err(reason) => {
                // A timed-out or declined installer may still be running and
                // owns its staging directory.
                installer_may_be_running = reason.contains("仍在运行");
                return Err(reason);
            }
        };
        let detail = std::fs::read_to_string(report).unwrap_or_default();
        if success {
            Ok(format!(
                "虚拟显示驱动已安装并创建设备；正在刷新显示屏列表。{}",
                if detail.contains("reboot") {
                    "Windows 要求重启后使用。"
                } else {
                    "可在“被控端显示设置”选择虚拟屏和分辨率。"
                }
            ))
        } else {
            Err(format!(
                "虚拟显示驱动安装失败：{}",
                if detail.trim().is_empty() {
                    "安装进程未提供结果，请查看 Windows 设备管理器。"
                } else {
                    detail.trim()
                }
            ))
        }
    })();
    if !installer_may_be_running {
        let _ = std::fs::remove_dir_all(directory);
    }
    result
}

/// Active virtual adapters in this interactive session. EnumDisplayDevices
/// includes indirect display adapters even when DXGI's default GPU does not.
pub fn active_display_names() -> Vec<String> {
    let mut names = Vec::new();
    for index in 0..128 {
        let mut device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: output structure is initialized with its size; no input pointer.
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }.as_bool() {
            break;
        }
        let text = |v: &[u16]| {
            String::from_utf16_lossy(&v[..v.iter().position(|&c| c == 0).unwrap_or(v.len())])
        };
        let description = text(&device.DeviceString).to_ascii_lowercase();
        let id = text(&device.DeviceID).to_ascii_lowercase();
        if device.StateFlags.0 & 1 != 0
            && (id.contains("mttvdd")
                || description.contains("virtual display driver")
                || description.contains("ts remote virtual"))
        {
            names.push(text(&device.DeviceName));
        }
    }
    names
}

fn parse_monitor_count_xml(xml: &str) -> Option<u32> {
    let monitors = xml
        .split_once("<monitors>")
        .and_then(|(_, rest)| rest.split_once("</monitors>"))
        .map(|(inner, _)| inner)?;
    let count = monitors
        .split_once("<count>")
        .and_then(|(_, rest)| rest.split_once("</count>"))
        .map(|(inner, _)| inner.trim())?;
    count.parse().ok()
}

/// Reads the configured virtual monitor count from `vdd_settings.xml` on disk.
/// Used as a Session-0 fallback when GDI display enumeration cannot see user desktops.
pub fn configured_monitor_count() -> Option<u32> {
    let mut candidates = Vec::new();
    if let Ok(program_data) = std::env::var("ProgramData") {
        candidates.push(
            PathBuf::from(program_data)
                .join("TSRemote")
                .join("VirtualDisplayDriver")
                .join("vdd_settings.xml"),
        );
    }
    if let Ok(system_drive) = std::env::var("SystemDrive") {
        candidates.push(
            PathBuf::from(format!("{system_drive}\\"))
                .join("VirtualDisplayDriver")
                .join("vdd_settings.xml"),
        );
    }
    for path in candidates {
        if let Ok(xml) = std::fs::read_to_string(&path)
            && let Some(count) = parse_monitor_count_xml(&xml)
        {
            return Some(count);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_installer_is_offline_pinned_and_registers_the_root_device() {
        assert!(DRIVER.starts_with(b"PK"));
        assert_eq!(DRIVER.len(), 132118);
        assert!(SCRIPT.contains("SetupDiCallClassInstaller(0x19"));
        assert!(SCRIPT.contains("UpdateDriverForPlugAndPlayDevicesW"));
        assert!(
            SCRIPT.contains("E24210692B442B39AF763536330CE78B423F19342B7A7792C26DE3944E418B3A")
        );
        let source = install_source("C:\\tmp\\O'Neil.zip", "C:\\tmp\\result.txt");
        assert!(source.contains("'C:\\tmp\\O''Neil.zip'"));
        assert!(source.contains("-ResultPath"));
        // CreateProcess permits at most 32767 UTF-16 characters; include base64 expansion.
        assert!(source.encode_utf16().count() * 8 / 3 + 200 < 32767);
    }

    #[test]
    fn monitor_count_changes_keep_the_driver_installed_and_bounded() {
        // The embedded script edits only the count and restarts the adapter.
        assert!(MONITORS_SCRIPT.contains("/vdd_settings/monitors/count"));
        assert!(MONITORS_SCRIPT.contains("Root\\MttVDD"));
        assert!(!MONITORS_SCRIPT.contains("remove-device"));
        assert!(!MONITORS_SCRIPT.contains("pnputil.exe\" /delete-driver"));
        let source = monitors_source("add", "C:\\tmp\\O'Neil.txt");
        assert!(source.contains("-Action 'add'"));
        assert!(source.contains(&format!("-MaxMonitors {MAX_VIRTUAL_MONITORS}")));
        assert!(source.contains("'C:\\tmp\\O''Neil.txt'"));
        assert!(source.encode_utf16().count() * 8 / 3 + 200 < 32767);
        // The user-facing text stays in Rust; the script itself is ASCII so
        // Windows PowerShell reads it the same on every code page.
        assert!(MONITORS_SCRIPT.is_ascii());
        assert_eq!(MAX_VIRTUAL_MONITORS, 4);
    }

    #[test]
    fn parses_configured_monitor_count_from_vdd_settings_xml() {
        let xml = "<vdd_settings><monitors><count> 2 </count></monitors></vdd_settings>";
        assert_eq!(parse_monitor_count_xml(xml), Some(2));
        assert_eq!(
            parse_monitor_count_xml("<vdd_settings><monitors/></vdd_settings>"),
            None
        );
    }
}
