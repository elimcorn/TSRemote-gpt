//! Temporary, validated monitor modes with restoration after a remote view.
//! Device names come from DXGI (`DisplayInfo::name`), never a second monitor
//! enumeration order. No operation writes the registry's persistent mode.

use std::cmp::Reverse;
use std::path::{Path, PathBuf};

use base64::Engine;
use serde::{Deserialize, Serialize};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_TOPOLOGY_EXTEND,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, FILETIME, POINTL, WIN32_ERROR};
use windows::Win32::Graphics::Gdi::{
    CDS_TEST, CDS_TYPE, ChangeDisplaySettingsExW, DEVMODE_DISPLAY_FIXED_OUTPUT,
    DEVMODE_DISPLAY_ORIENTATION, DEVMODE_FIELD_FLAGS, DEVMODEW, DEVMODEW_0_1,
    DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL, DM_DISPLAYFLAGS, DM_DISPLAYFREQUENCY,
    DM_DISPLAYORIENTATION, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsExW,
};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::PCWSTR;

use crate::util::{OwnedHandle, to_wide};
use crate::{PlatformError, Result, process};

const JOURNAL_VERSION: u32 = 1;
const MAX_JOURNAL_BYTES: u64 = 64 * 1024;

/// Windows monitor mode, distinct from an encoder's picture dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    /// `0` in a request preserves the current rate when supported, otherwise
    /// selects the closest supported rate. Enumerated modes contain a rate.
    pub refresh_hz: u32,
}

fn invalid(message: impl Into<String>) -> PlatformError {
    PlatformError::InvalidArgument(message.into())
}

/// All display-setting members of DEVMODE, including placement, orientation,
/// color depth and refresh rate. Printer-only members have no display meaning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    mode: DisplayMode,
    bits_per_pixel: u32,
    flags: u32,
    fields: u32,
    position_x: i32,
    position_y: i32,
    orientation: u32,
    fixed_output: u32,
    panning_width: u32,
    panning_height: u32,
}

impl Snapshot {
    fn from_native(native: &DEVMODEW) -> Self {
        // SAFETY: EnumDisplaySettingsExW initializes DEVMODE's display union.
        let display = unsafe { native.Anonymous1.Anonymous2 };
        // SAFETY: the same display API initializes dmDisplayFlags, not dmNup.
        let flags = unsafe { native.Anonymous2.dmDisplayFlags };
        Self {
            mode: DisplayMode {
                width: native.dmPelsWidth,
                height: native.dmPelsHeight,
                refresh_hz: native.dmDisplayFrequency,
            },
            bits_per_pixel: native.dmBitsPerPel,
            flags,
            fields: native.dmFields.0,
            position_x: display.dmPosition.x,
            position_y: display.dmPosition.y,
            orientation: display.dmDisplayOrientation.0,
            fixed_output: display.dmDisplayFixedOutput.0,
            panning_width: native.dmPanningWidth,
            panning_height: native.dmPanningHeight,
        }
    }

    fn native(&self) -> Result<DEVMODEW> {
        if self.mode.width == 0
            || self.mode.height == 0
            || self.orientation > 3
            || self.bits_per_pixel == 0
            || self.bits_per_pixel > 128
        {
            return Err(invalid("保存的显示模式无效，未修改屏幕"));
        }
        let mut native = fresh_native();
        native.dmFields = DEVMODE_FIELD_FLAGS(self.fields);
        native.dmPelsWidth = self.mode.width;
        native.dmPelsHeight = self.mode.height;
        native.dmDisplayFrequency = self.mode.refresh_hz;
        native.dmBitsPerPel = self.bits_per_pixel;
        native.Anonymous1.Anonymous2 = DEVMODEW_0_1 {
            dmPosition: POINTL {
                x: self.position_x,
                y: self.position_y,
            },
            dmDisplayOrientation: DEVMODE_DISPLAY_ORIENTATION(self.orientation),
            dmDisplayFixedOutput: DEVMODE_DISPLAY_FIXED_OUTPUT(self.fixed_output),
        };
        native.Anonymous2.dmDisplayFlags = self.flags;
        native.dmPanningWidth = self.panning_width;
        native.dmPanningHeight = self.panning_height;
        Ok(native)
    }

    fn same_active_mode(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.bits_per_pixel == other.bits_per_pixel
            && self.position_x == other.position_x
            && self.position_y == other.position_y
            && self.orientation == other.orientation
            && self.flags == other.flags
            && self.fixed_output == other.fixed_output
    }
}

fn fresh_native() -> DEVMODEW {
    DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..DEVMODEW::default()
    }
}

fn validate_device(device: &str) -> Result<()> {
    let upper = device.to_ascii_uppercase();
    let number = upper.strip_prefix(r"\\.\DISPLAY");
    if !number.is_some_and(|number| {
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    }) || device.len() > 128
    {
        return Err(invalid("显示器名称无效，未修改屏幕"));
    }
    Ok(())
}

fn read_native(device: &str, index: ENUM_DISPLAY_SETTINGS_MODE) -> Result<DEVMODEW> {
    validate_device(device)?;
    let name = to_wide(device)?;
    let mut native = fresh_native();
    // SAFETY: name is terminated, native is correctly sized and writable.
    let success = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(name.as_ptr()),
            index,
            &mut native,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    if !success.as_bool() {
        return Err(invalid(format!("无法读取显示器 {device} 的显示模式")));
    }
    Ok(native)
}

fn all_native(device: &str) -> Result<Vec<DEVMODEW>> {
    validate_device(device)?;
    let name = to_wide(device)?;
    let mut modes = Vec::new();
    for index in 0..16_384 {
        let mut native = fresh_native();
        // SAFETY: name is terminated, native is correctly sized and writable.
        if !unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut native,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool()
        {
            break;
        }
        if native.dmPelsWidth > 0 && native.dmPelsHeight > 0 {
            modes.push(native);
        }
    }
    if modes.is_empty() {
        return Err(invalid(format!("显示器 {device} 未返回可用模式")));
    }
    Ok(modes)
}

pub fn current_mode(device: &str) -> Result<DisplayMode> {
    Ok(Snapshot::from_native(&read_native(device, ENUM_CURRENT_SETTINGS)?).mode)
}

pub fn modes(device: &str) -> Result<Vec<DisplayMode>> {
    let current = Snapshot::from_native(&read_native(device, ENUM_CURRENT_SETTINGS)?);
    let available: Vec<_> = all_native(device)?
        .iter()
        .map(Snapshot::from_native)
        .collect();
    Ok(listed_modes(&available, &current))
}

fn listed_modes(available: &[Snapshot], current: &Snapshot) -> Vec<DisplayMode> {
    // Advertising and applying use the same orientation constraint. A remote
    // resolution change must never rotate the user's physical monitor.
    let mut modes: Vec<_> = available
        .iter()
        .filter(|mode| mode.orientation == current.orientation)
        .map(|mode| mode.mode)
        .collect();
    modes.sort_unstable();
    modes.dedup();
    modes
}

fn choose_mode<'a>(
    available: &'a [Snapshot],
    current: &Snapshot,
    wanted: DisplayMode,
) -> Result<&'a Snapshot> {
    available
        .iter()
        .filter(|mode| {
            mode.mode.width == wanted.width
                && mode.mode.height == wanted.height
                && (wanted.refresh_hz == 0 || mode.mode.refresh_hz == wanted.refresh_hz)
                && mode.orientation == current.orientation
        })
        .min_by_key(|mode| {
            (
                mode.bits_per_pixel != current.bits_per_pixel,
                mode.mode.refresh_hz.abs_diff(current.mode.refresh_hz),
                Reverse(mode.mode.refresh_hz),
            )
        })
        .ok_or_else(|| {
            invalid(format!(
                "显示器不支持 {}×{}{}，原显示模式保持不变",
                wanted.width,
                wanted.height,
                if wanted.refresh_hz == 0 {
                    String::new()
                } else {
                    format!(" @ {} Hz", wanted.refresh_hz)
                }
            ))
        })
}

fn change_native(device: &str, mode: &DEVMODEW, flags: CDS_TYPE) -> Result<()> {
    validate_device(device)?;
    let name = to_wide(device)?;
    // SAFETY: name is terminated and mode lives across this synchronous API.
    // CDS_UPDATEREGISTRY is deliberately never used.
    let result =
        unsafe { ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(mode), None, flags, None) };
    if result != DISP_CHANGE_SUCCESSFUL {
        return Err(invalid(format!(
            "Windows 拒绝显示模式切换（代码 {}）",
            result.0
        )));
    }
    Ok(())
}

fn apply_snapshot(device: &str, snapshot: &Snapshot) -> Result<()> {
    let native = snapshot.native()?;
    change_native(device, &native, CDS_TEST)?;
    change_native(device, &native, CDS_TYPE(0))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Journal {
    version: u32,
    windows_session: u32,
    owner_pid: u32,
    /// A PID alone can be reused by Windows after an agent crashes.
    #[serde(default)]
    owner_started: Option<u64>,
    device: String,
    original: Snapshot,
    /// While an update is pending, both old and requested modes can belong
    /// to us if the process exits between the journal write and Win32 call.
    expected: Vec<Snapshot>,
}

fn process_started(pid: u32) -> Result<u64> {
    // SAFETY: no pointer arguments; the returned query-only handle is owned.
    let process = OwnedHandle(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .map_err(PlatformError::win32("查询显示恢复记录的进程"))?,
    );
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the handle and each output remain valid across this call.
    unsafe {
        GetProcessTimes(
            process.raw(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    }
    .map_err(PlatformError::win32("读取显示恢复记录的进程启动时间"))?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn owner_is_running(journal: &Journal) -> bool {
    if process::process_session_id(journal.owner_pid).ok() != Some(journal.windows_session) {
        return false;
    }
    match (journal.owner_started, process_started(journal.owner_pid)) {
        (Some(expected), Ok(actual)) => expected == actual,
        // An older journal or denied query cannot prove that the owner exited.
        _ => true,
    }
}

impl Journal {
    fn should_restore(&self, current: &Snapshot) -> bool {
        self.expected
            .iter()
            .any(|mode| mode.same_active_mode(current))
            && !self.original.same_active_mode(current)
    }

    fn next(&self, current: Snapshot, next: Snapshot) -> Self {
        let mut updated = self.clone();
        // Only the mode observed just before this call and its new target can
        // be active across this write/apply crash window. Discard unsuccessful
        // older targets so repeated rejected requests cannot grow the journal.
        updated.expected = vec![current];
        if !updated
            .expected
            .iter()
            .any(|mode| mode.same_active_mode(&next))
        {
            updated.expected.push(next);
        }
        updated
    }
}

fn save(path: &Path, journal: &Journal) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("显示恢复记录目录无效"))?;
    std::fs::create_dir_all(parent).map_err(PlatformError::io("创建显示恢复记录目录"))?;
    let temporary = path.with_extension(format!("{}.tmp", process::current_process_id()));
    let bytes = serde_json::to_vec(journal).map_err(|_| invalid("无法编码显示恢复记录"))?;
    {
        use std::io::Write;
        let mut file =
            std::fs::File::create(&temporary).map_err(PlatformError::io("创建显示恢复记录"))?;
        file.write_all(&bytes)
            .map_err(PlatformError::io("写入显示恢复记录"))?;
        file.sync_all()
            .map_err(PlatformError::io("保存显示恢复记录"))?;
    }
    let source = to_wide(&temporary)?;
    let destination = to_wide(path)?;
    // SAFETY: both paths are terminated, owned buffers. Atomic replacement
    // keeps either the old or the new recovery journal across a crash.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(destination.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(PlatformError::win32("替换显示恢复记录"))
}

fn remove_journal(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(PlatformError::io("移除已完成的显示恢复记录")(
            error,
        )),
    }
}

/// One desktop view's temporary display mode. Restores on explicit exit,
/// display switch and Drop. A surviving journal is recovered on the next
/// agent startup in the same Windows session, provided the owner has exited.
pub struct DisplayModeLease {
    path: PathBuf,
    session: u32,
    journal: Option<Journal>,
}

impl DisplayModeLease {
    pub fn new(journal_dir: PathBuf) -> Result<Self> {
        let session = process::current_session_id()?;
        let path = journal_dir.join(format!("display-restore-session-{session}.json"));
        let mut lease = Self {
            path,
            session,
            journal: None,
        };
        if lease.path.exists() {
            let metadata =
                std::fs::metadata(&lease.path).map_err(PlatformError::io("读取显示恢复记录"))?;
            if metadata.len() > MAX_JOURNAL_BYTES {
                return Err(invalid("显示恢复记录过大，未修改屏幕"));
            }
            let bytes =
                std::fs::read(&lease.path).map_err(PlatformError::io("读取显示恢复记录"))?;
            let journal: Journal = serde_json::from_slice(&bytes)
                .map_err(|_| invalid("显示恢复记录损坏，未修改屏幕"))?;
            if journal.version != JOURNAL_VERSION
                || journal.windows_session != session
                || journal.expected.len() > 4
            {
                return Err(invalid("显示恢复记录不属于当前 Windows 会话或版本"));
            }
            validate_device(&journal.device)?;
            journal.original.native()?;
            for snapshot in &journal.expected {
                snapshot.native()?;
            }
            if owner_is_running(&journal) {
                return Err(invalid("另一桌面代理仍持有显示恢复记录，未修改屏幕"));
            }
            lease.journal = Some(journal);
            lease.restore()?;
        }
        Ok(lease)
    }

    pub fn apply(&mut self, device: &str, wanted: DisplayMode) -> Result<DisplayMode> {
        validate_device(device)?;
        let current = Snapshot::from_native(&read_native(device, ENUM_CURRENT_SETTINGS)?);
        let available: Vec<_> = all_native(device)?
            .iter()
            .map(Snapshot::from_native)
            .collect();
        let mut next = choose_mode(&available, &current, wanted)?.clone();
        // A monitor mode change must not relocate/rotate the user's monitor.
        next.position_x = current.position_x;
        next.position_y = current.position_y;
        next.orientation = current.orientation;
        next.fixed_output = current.fixed_output;
        next.fields |= (DM_POSITION
            | DM_DISPLAYORIENTATION
            | DM_PELSWIDTH
            | DM_PELSHEIGHT
            | DM_BITSPERPEL
            | DM_DISPLAYFLAGS
            | DM_DISPLAYFREQUENCY)
            .0;
        if current.same_active_mode(&next) {
            if self
                .journal
                .as_ref()
                .is_some_and(|journal| !journal.device.eq_ignore_ascii_case(device))
            {
                self.restore()?;
            }
            return Ok(current.mode);
        }
        // Test before releasing a different display or altering its journal.
        change_native(device, &next.native()?, CDS_TEST)?;
        if self
            .journal
            .as_ref()
            .is_some_and(|journal| !journal.device.eq_ignore_ascii_case(device))
        {
            self.restore()?;
        }
        if self.journal.as_ref().is_some_and(|journal| {
            !journal
                .expected
                .iter()
                .any(|mode| mode.same_active_mode(&current))
        }) {
            // Local manual changes become the new baseline, never overwritten.
            remove_journal(&self.path)?;
            self.journal = None;
        }
        let journal = match &self.journal {
            Some(journal) => journal.next(current.clone(), next.clone()),
            None => Journal {
                version: JOURNAL_VERSION,
                windows_session: self.session,
                owner_pid: process::current_process_id(),
                owner_started: Some(process_started(process::current_process_id())?),
                device: device.to_owned(),
                original: current,
                expected: vec![next.clone()],
            },
        };
        save(&self.path, &journal)?;
        // Keep the crash record until restoration even if the apply API fails.
        self.journal = Some(journal);
        change_native(device, &next.native()?, CDS_TYPE(0))?;
        let actual = Snapshot::from_native(&read_native(device, ENUM_CURRENT_SETTINGS)?);
        if let Some(journal) = self.journal.as_mut() {
            journal.expected = vec![actual.clone()];
            save(&self.path, journal)?;
        }
        Ok(actual.mode)
    }

    pub fn is_changed(&self) -> bool {
        self.journal.as_ref().is_some_and(|journal| {
            journal
                .expected
                .iter()
                .any(|mode| !journal.original.same_active_mode(mode))
        })
    }

    pub fn restore(&mut self) -> Result<()> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        let current = Snapshot::from_native(&read_native(&journal.device, ENUM_CURRENT_SETTINGS)?);
        if journal.should_restore(&current) {
            apply_snapshot(&journal.device, &journal.original)?;
            let restored =
                Snapshot::from_native(&read_native(&journal.device, ENUM_CURRENT_SETTINGS)?);
            if !journal.original.same_active_mode(&restored) {
                return Err(invalid("Windows 未完整恢复原显示模式，恢复记录已保留"));
            }
        }
        remove_journal(&self.path)?;
        self.journal = None;
        Ok(())
    }
}

impl Drop for DisplayModeLease {
    fn drop(&mut self) {
        // A failed restore retains the crash record for the next startup.
        let _ = self.restore();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TopologyJournal {
    version: u32,
    windows_session: u32,
    owner_pid: u32,
    #[serde(default)]
    owner_started: Option<u64>,
    paths_b64: String,
    modes_b64: String,
}

fn encode_structs<T: Copy>(items: &[T]) -> String {
    let byte_len = std::mem::size_of_val(items);
    // SAFETY: `items` is a contiguous slice of POD Win32 display-config structs.
    let bytes = unsafe { std::slice::from_raw_parts(items.as_ptr().cast::<u8>(), byte_len) };
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn decode_structs<T: Copy + Default>(encoded: &str) -> Result<Vec<T>> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| invalid("显示拓扑恢复记录编码损坏"))?;
    let elem_size = std::mem::size_of::<T>();
    if elem_size == 0 || bytes.is_empty() || !bytes.len().is_multiple_of(elem_size) {
        return Err(invalid("显示拓扑恢复记录长度无效"));
    }
    let count = bytes.len() / elem_size;
    let mut out = vec![T::default(); count];
    // SAFETY: `out` is a freshly allocated, aligned buffer of `count * elem_size` bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.as_mut_ptr().cast::<u8>(), bytes.len());
    }
    Ok(out)
}

fn query_active_topology() -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    for _ in 0..4 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: output counts are valid mutable locals.
        let status = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if status != WIN32_ERROR(0) {
            return Err(invalid(format!(
                "无法查询 Windows 显示拓扑大小（错误 {}）",
                status.0
            )));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: buffers match the queried counts.
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if status != WIN32_ERROR(0) {
            return Err(invalid(format!(
                "无法读取 Windows 显示拓扑（错误 {}）",
                status.0
            )));
        }
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Ok((paths, modes));
    }
    Err(invalid("读取 Windows 显示拓扑重试次数过多"))
}

fn source_gdi_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut info = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        viewGdiDeviceName: [0; 32],
    };
    // SAFETY: `info.header` is initialized with the exact struct size and type.
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut info.header) };
    if status != 0 {
        return None;
    }
    let len = info
        .viewGdiDeviceName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.viewGdiDeviceName.len());
    Some(String::from_utf16_lossy(&info.viewGdiDeviceName[..len]))
}

fn save_topology_journal(path: &Path, journal: &TopologyJournal) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("显示拓扑恢复记录目录无效"))?;
    std::fs::create_dir_all(parent).map_err(PlatformError::io("创建显示拓扑恢复记录目录"))?;
    let temporary = path.with_extension(format!("{}.tmp", process::current_process_id()));
    let bytes = serde_json::to_vec(journal).map_err(|_| invalid("无法编码显示拓扑恢复记录"))?;
    {
        use std::io::Write;
        let mut file =
            std::fs::File::create(&temporary).map_err(PlatformError::io("创建显示拓扑恢复记录"))?;
        file.write_all(&bytes)
            .map_err(PlatformError::io("写入显示拓扑恢复记录"))?;
        file.sync_all()
            .map_err(PlatformError::io("保存显示拓扑恢复记录"))?;
    }
    let source = to_wide(&temporary)?;
    let destination = to_wide(path)?;
    // SAFETY: both paths are NUL-terminated owned buffers.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(destination.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(PlatformError::win32("替换显示拓扑恢复记录"))
}

/// Crash-safe snapshot of Windows' full active display topology for
/// "only virtual display" mode. Physical displays are always restored before
/// any virtual display is disabled or removed.
pub struct DisplayTopologyLease {
    path: PathBuf,
    session: u32,
    journal: Option<TopologyJournal>,
}

impl DisplayTopologyLease {
    pub fn new(journal_dir: PathBuf) -> Result<Self> {
        let session = process::current_session_id()?;
        let path = journal_dir.join(format!("topology-restore-session-{session}.json"));
        let mut lease = Self {
            path,
            session,
            journal: None,
        };
        if lease.path.exists() {
            let parsed = std::fs::metadata(&lease.path).ok().and_then(|meta| {
                (meta.len() <= MAX_JOURNAL_BYTES * 4)
                    .then(|| std::fs::read(&lease.path).ok())
                    .flatten()
                    .and_then(|bytes| serde_json::from_slice::<TopologyJournal>(&bytes).ok())
            });
            if let Some(journal) = parsed {
                let owner_alive = process::process_session_id(journal.owner_pid).ok()
                    == Some(journal.windows_session)
                    && matches!(
                        (journal.owner_started, process_started(journal.owner_pid)),
                        (Some(expected), Ok(actual)) if expected == actual
                    );
                if owner_alive {
                    return Err(invalid("另一桌面代理仍持有显示拓扑恢复记录，未修改屏幕"));
                }
                if journal.version == JOURNAL_VERSION && journal.windows_session == session {
                    lease.journal = Some(journal);
                    if lease.restore().is_err() {
                        // Adapter LUIDs may have changed after a driver reset or unplug;
                        // fall back to extend topology so stale state does not brick future runs.
                        // SAFETY: null slices with SDC_TOPOLOGY_EXTEND use Windows' active
                        // extend database.
                        unsafe {
                            SetDisplayConfig(
                                None,
                                None,
                                SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES,
                            );
                        }
                        lease.journal = None;
                        let _ = remove_journal(&lease.path);
                    }
                } else {
                    let _ = remove_journal(&lease.path);
                }
            } else {
                let _ = remove_journal(&lease.path);
            }
        }
        Ok(lease)
    }

    pub fn is_active(&self) -> bool {
        self.journal.is_some()
    }

    pub fn enter_only_virtual(&mut self, virtual_devices: &[String]) -> Result<()> {
        if self.journal.is_some() {
            return Ok(());
        }
        if virtual_devices.is_empty() {
            return Err(invalid("当前没有活动虚拟屏，无法切换为仅虚拟屏"));
        }
        let (paths, modes) = query_active_topology()?;
        let is_virtual_path = |path: &DISPLAYCONFIG_PATH_INFO| {
            source_gdi_name(path).is_some_and(|name| {
                virtual_devices
                    .iter()
                    .any(|v| v.eq_ignore_ascii_case(&name))
            })
        };
        let virtual_paths: Vec<_> = paths.iter().copied().filter(is_virtual_path).collect();
        if virtual_paths.is_empty() {
            return Err(invalid(
                "Windows 显示拓扑中未找到活动的虚拟屏，未禁用物理屏",
            ));
        }
        if virtual_paths.len() == paths.len() {
            // Only virtual displays are currently active; nothing physical to disable.
            return Ok(());
        }
        let journal = TopologyJournal {
            version: JOURNAL_VERSION,
            windows_session: self.session,
            owner_pid: process::current_process_id(),
            owner_started: Some(process_started(process::current_process_id())?),
            paths_b64: encode_structs(&paths),
            modes_b64: encode_structs(&modes),
        };
        save_topology_journal(&self.path, &journal)?;
        // SAFETY: `virtual_paths` and `modes` come directly from QueryDisplayConfig.
        let status = unsafe {
            SetDisplayConfig(
                Some(&virtual_paths),
                Some(&modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if status != 0 {
            let _ = remove_journal(&self.path);
            return Err(invalid(format!(
                "无法切换到仅虚拟屏模式（SetDisplayConfig 错误 {status}），原物理屏保持不变"
            )));
        }
        self.journal = Some(journal);
        Ok(())
    }

    pub fn restore(&mut self) -> Result<()> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        let paths: Vec<DISPLAYCONFIG_PATH_INFO> = decode_structs(&journal.paths_b64)?;
        let modes: Vec<DISPLAYCONFIG_MODE_INFO> = decode_structs(&journal.modes_b64)?;
        // SAFETY: `paths` and `modes` were captured from QueryDisplayConfig before
        // entering only-virtual mode.
        let status = unsafe {
            SetDisplayConfig(
                Some(&paths),
                Some(&modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if status != 0 {
            return Err(invalid(format!(
                "Windows 恢复原物理屏拓扑失败（错误 {status}），已保留虚拟屏以免黑屏"
            )));
        }
        remove_journal(&self.path)?;
        self.journal = None;
        Ok(())
    }
}

impl Drop for DisplayTopologyLease {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(width: u32, height: u32, refresh_hz: u32) -> Snapshot {
        Snapshot {
            mode: DisplayMode {
                width,
                height,
                refresh_hz,
            },
            bits_per_pixel: 32,
            flags: 0,
            fields: (DM_POSITION
                | DM_DISPLAYORIENTATION
                | DM_PELSWIDTH
                | DM_PELSHEIGHT
                | DM_DISPLAYFREQUENCY
                | DM_BITSPERPEL
                | DM_DISPLAYFLAGS)
                .0,
            position_x: -1920,
            position_y: 0,
            orientation: 0,
            fixed_output: 0,
            panning_width: 0,
            panning_height: 0,
        }
    }

    fn journal(original: Snapshot, applied: Snapshot) -> Journal {
        Journal {
            version: JOURNAL_VERSION,
            windows_session: 1,
            owner_pid: 1,
            owner_started: None,
            device: r"\\.\DISPLAY1".to_owned(),
            original,
            expected: vec![applied],
        }
    }

    #[test]
    fn exact_supported_mode_preserves_rate_or_selects_nearest() {
        let current = mode(3840, 2160, 144);
        let available = vec![
            mode(1920, 1080, 60),
            mode(1920, 1080, 120),
            mode(1920, 1080, 144),
        ];
        assert_eq!(
            choose_mode(
                &available,
                &current,
                DisplayMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 0
                }
            )
            .unwrap()
            .mode
            .refresh_hz,
            144
        );
        assert_eq!(
            choose_mode(
                &available,
                &current,
                DisplayMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60
                }
            )
            .unwrap()
            .mode
            .refresh_hz,
            60
        );
        assert!(
            choose_mode(
                &available,
                &current,
                DisplayMode {
                    width: 1280,
                    height: 720,
                    refresh_hz: 0
                }
            )
            .is_err()
        );
        assert!(
            choose_mode(
                &available,
                &current,
                DisplayMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 75
                }
            )
            .is_err()
        );
    }

    #[test]
    fn advertised_modes_share_the_apply_orientation_constraint() {
        let mut current = mode(1080, 1920, 144);
        current.orientation = 1;
        let mut supported = mode(720, 1280, 60);
        supported.orientation = 1;
        let available = vec![mode(1920, 1080, 60), supported.clone(), supported.clone()];
        let listed = listed_modes(&available, &current);
        assert_eq!(listed, vec![supported.mode]);
        for wanted in listed {
            assert!(choose_mode(&available, &current, wanted).is_ok());
        }
    }

    #[test]
    fn repeated_changes_preserve_original_and_crash_window_covers_both_targets() {
        let original = mode(3840, 2160, 144);
        let first = mode(1920, 1080, 120);
        let second = mode(1280, 720, 60);
        let lease = journal(original.clone(), first.clone()).next(first.clone(), second.clone());
        assert_eq!(lease.original, original);
        assert!(lease.should_restore(&first));
        assert!(lease.should_restore(&second));
        assert!(!lease.should_restore(&original));
        let third = mode(1600, 900, 60);
        let lease = lease.next(second.clone(), third.clone());
        assert_eq!(lease.expected.len(), 2);
        assert!(!lease.should_restore(&first));
        assert!(lease.should_restore(&second));
        assert!(lease.should_restore(&third));
    }

    #[test]
    fn manual_mode_or_monitor_position_changes_are_respected() {
        let original = mode(3840, 2160, 144);
        let temporary = mode(1920, 1080, 60);
        let lease = journal(original, temporary.clone());
        assert!(!lease.should_restore(&mode(2560, 1440, 75)));
        let mut moved = temporary;
        moved.position_x = 0;
        assert!(!lease.should_restore(&moved));
    }

    #[test]
    fn journal_round_trip_preserves_resolution_refresh_and_orientation() {
        let mut original = mode(1080, 1920, 144);
        original.orientation = 1;
        original.position_y = -100;
        let lease = journal(original.clone(), mode(720, 1280, 60));
        let bytes = serde_json::to_vec(&lease).unwrap();
        let recovered: Journal = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            Snapshot::from_native(&recovered.original.native().unwrap()),
            original
        );
    }

    #[test]
    fn display_names_cannot_target_arbitrary_win32_devices() {
        assert!(validate_device(r"\\.\DISPLAY1").is_ok());
        assert!(validate_device("DISPLAY1").is_err());
        assert!(validate_device("\0").is_err());
        assert!(validate_device(r"\\.\DISPLAY").is_err());
        assert!(validate_device(r"\\.\DISPLAY1\Other").is_err());
        assert!(validate_device(r"\\.\DISPLAY1extra").is_err());
    }

    #[test]
    fn recovery_distinguishes_reused_process_ids() {
        let mut lease = journal(mode(1920, 1080, 144), mode(1280, 720, 60));
        lease.owner_pid = process::current_process_id();
        lease.windows_session = process::current_session_id().unwrap();
        let started = process_started(lease.owner_pid).unwrap();
        lease.owner_started = Some(started);
        assert!(owner_is_running(&lease));
        lease.owner_started = Some(started.wrapping_add(1));
        assert!(!owner_is_running(&lease));
    }
}
