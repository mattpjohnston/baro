// REASON(2026-12-17): Isolated Win32/NT/PDH/IPHelper/DXGI/PresentMon FFI boundary for WindowsCollector.
#![allow(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::{self, MaybeUninit};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use baro_core::types::{FrameMetrics, Percent};
use libloading::os::windows::Library;
use windows::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation, SystemProcessorPerformanceInformation,
};
use windows::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
    ProcessWow64Information,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, FILETIME, HANDLE,
    HANDLE_FLAG_INHERIT, HANDLE_FLAGS, NTSTATUS, STATUS_BUFFER_TOO_SMALL,
    STATUS_INFO_LENGTH_MISMATCH, SetHandleInformation, UNICODE_STRING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIFactory1,
};
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Environment::GetCommandLineW;
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT, PDH_FMT_COUNTERVALUE,
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhGetFormattedCounterValue, PdhOpenQueryW, QueryPerformanceCounter, QueryPerformanceFrequency,
};
use windows::Win32::System::ProcessStatus::{
    ENUM_PAGE_FILE_INFORMATION, EnumPageFilesW, GetPerformanceInfo, PERFORMANCE_INFORMATION,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_ROUTINE_FLAGS, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    RegGetValueW,
};
use windows::Win32::System::SystemInformation::{
    ComputerNameDnsHostname, ComputerNameNetBIOS, GetComputerNameExW, GetNativeSystemInfo,
    GetSystemDirectoryW, GetSystemTimeAsFileTime, GetTickCount64, GlobalMemoryStatusEx,
    MEMORYSTATUSEX, OSVERSIONINFOEXW, SYSTEM_INFO,
};
use windows::Win32::System::Threading::{
    ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetActiveProcessorGroupCount,
    GetCurrentProcessId, GetProcessTimes, GetSystemTimes, OpenProcess, PEB,
    PROCESS_BASIC_INFORMATION, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_READ, QueryFullProcessImageNameW,
};
use windows::Win32::System::WindowsProgramming::{
    SYSTEM_PROCESS_INFORMATION, SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION, SYSTEM_THREAD_INFORMATION,
};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{BOOL, GUID, PCWSTR, PWSTR, w};

use crate::parsers::{
    CpuTicks, PdhGpuEngineInstance, WindowsCpuSample, WindowsDxgiAdapterInfo,
    aggregate_windows_disk_busy, aggregate_windows_gpu_engine_busy,
    expand_windows_trusted_service_path, format_windows_os_name, is_virtual_windows_iface,
    normalize_windows_cwd, pack_windows_luid, parse_windows_pdh_gpu_adapter_mem_instance,
    parse_windows_pdh_gpu_engine_instance, parse_windows_pdh_gpu_mem_instance,
    parse_windows_service_image_dir, parse_windows_utf16_environ_session_tag,
    resolve_windows_frame_metrics, select_windows_presentmon_chain, windows_cpu_ticks_from_100ns,
};

const MAX_LOGICAL_CORES: usize = 2048;
const MAX_PDH_ARRAY_BYTES: usize = 8 * 1024 * 1024;
const PDH_MAX_INSTANCE_NAME_WCHARS: usize = 1024;
const MAX_PROC_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
const MAX_CMDLINE_BYTES: usize = 66 * 1024;
const MAX_IMAGE_PATH_WCHARS: usize = 32_768;
const MAX_PEB_ENV_BYTES: usize = 64 * 1024;
const REMOTE_PAGE_BYTES: usize = 4096;
const MAX_CWD_BYTES: usize = 4096;
const MAX_MIB_IFACES: usize = 65_536;
const PDH_MIN_RATE_ELAPSED: Duration = Duration::from_millis(10);
/// `PDH_FMT_DOUBLE | PDH_FMT_NOCAP100` (`0x0000_0200 | 0x0000_8000` from Win32 `pdh.h`).
const PDH_FMT_DOUBLE_NOCAP100: PDH_FMT = PDH_FMT(PDH_FMT_DOUBLE.0 | 0x0000_8000);
const PM_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const PM_INFLIGHT_TIMEOUT: Duration = Duration::from_millis(500);
const PM_SYNC_WAIT_BUDGET: Duration = Duration::from_millis(5);
const PM_RESULT_MAX_AGE: Duration = Duration::from_secs(2);

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle.is_invalid() || handle.0.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    const fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an exclusively owned valid Win32 handle obtained from `OpenProcess`.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct MibTableGuard(*mut MIB_IF_TABLE2);

impl Drop for MibTableGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `GetIfTable2` and must be freed once via `FreeMibTable`.
            unsafe {
                FreeMibTable(self.0.cast());
            }
        }
    }
}

/// NVML handle paired with a pre-pinned DLL loaded with restricted Windows loader search flags.
pub(crate) struct PinnedNvml {
    nvml: nvml_wrapper::Nvml,
    // Keep pre-pinned verified DLL loaded until after `nvml` drops.
    _pinned_lib: Library,
}

impl PinnedNvml {
    pub(crate) const fn get(&self) -> &nvml_wrapper::Nvml {
        &self.nvml
    }
}

impl std::fmt::Debug for PinnedNvml {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedNvml").finish_non_exhaustive()
    }
}

/// Raw memory and pagefile counters (all in bytes) fetched from `GlobalMemoryStatusEx`, `GetPerformanceInfo`, and `EnumPageFilesW`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowsMemRaw {
    pub total_phys: u64,
    pub avail_phys: u64,
    pub commit_total: Option<u64>,
    pub commit_limit: Option<u64>,
    pub pagefile_total: u64,
    pub pagefile_used: u64,
}

/// Raw physical NIC counters keyed by stable Windows `NET_LUID`.
#[derive(Debug, Clone)]
pub(crate) struct WindowsNetIfaceRaw {
    pub luid: u64,
    pub counters: crate::parsers::NetIfaceRaw,
}

/// Snapshot of PDH scalar and WDDM GPU/disk wildcard counters from one `PdhCollectQueryData` pass.
#[derive(Debug)]
pub(crate) struct WindowsPdhSample {
    /// Pre-collection Windows FILETIME (100-ns ticks) for safe PID-reuse filtering of PDH VRAM readings.
    pub collected_ft_100ns: u64,
    /// Host-wide multi-group CPU% fallback (`100 - \Processor Information(_Total)\% Idle Time`).
    pub host_cpu_pct: Option<Percent>,
    pub run_queue_len: u32,
    pub pages_out_per_sec: Option<f64>,
    pub disk_read_bps: u64,
    pub disk_write_bps: u64,
    pub disk_busy_pct: Percent,
    pub disk_await_ms: f32,
    pub gpu_busy_by_luid: HashMap<u64, Percent>,
    pub gpu_adapter_vram_by_luid: HashMap<u64, u64>,
    pub gpu_vram_by_pid_luid: HashMap<(u32, u64), u64>,
}

impl Default for WindowsPdhSample {
    fn default() -> Self {
        Self {
            collected_ft_100ns: 0,
            host_cpu_pct: None,
            run_queue_len: 0,
            pages_out_per_sec: None,
            disk_read_bps: 0,
            disk_write_bps: 0,
            disk_busy_pct: Percent::ZERO,
            disk_await_ms: 0.0,
            gpu_busy_by_luid: HashMap::new(),
            gpu_adapter_vram_by_luid: HashMap::new(),
            gpu_vram_by_pid_luid: HashMap::new(),
        }
    }
}

/// Atomic per-process record parsed from `NtQuerySystemInformation(SystemProcessInformation)`.
#[derive(Debug, Clone)]
pub(crate) struct WindowsProcSnapshotRaw {
    pub pid: u32,
    pub ppid: u32,
    pub creation_100ns: u64,
    pub exe_name: String,
    pub cpu_100ns: u64,
    pub rss_bytes: u64,
    pub io_total_bytes: u64,
}

/// Fidelity rank of a captured process command line so fallbacks never overwrite exact arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CmdlineQuality {
    ExeFallback = 0,
    ImagePath = 1,
    ExactArgs = 2,
}

/// Slow-changing per-process metadata distinguishing confirmed-absent fields from transient read failures.
#[derive(Debug, Clone)]
pub(crate) struct WindowsProcMetaRaw {
    pub cmdline: String,
    pub cmdline_quality: CmdlineQuality,
    pub cwd: Option<String>,
    pub cwd_read_ok: bool,
    pub session_tag: Option<String>,
    pub env_read_ok: bool,
}

/// Outcome of reading remote or self process metadata.
#[derive(Debug, Clone)]
pub(crate) enum WindowsProcMetaOutcome {
    Ok(WindowsProcMetaRaw),
    AccessDenied,
    StaleGeneration,
}

/// Null child stdio alone still lets Windows copy the caller's inheritable pipe or disk-file
/// handles (for example `Start-Process -RedirectStandardOutput` or `cmd.exe > out.txt`), keeping
/// callers waiting for EOF or holding file locks until the detached daemon exits.
///
/// # Errors
/// Returns an OS error if a redirected pipe or disk-file handle cannot be made private.
pub fn prevent_stdio_handle_inheritance() -> std::io::Result<()> {
    for raw in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        let handle = HANDLE(raw);
        // SAFETY: Standard handles belong to the process. Neither call takes ownership. Only
        // `FILE_TYPE_PIPE` and `FILE_TYPE_DISK` are updated so console pseudo-handles
        // (`FILE_TYPE_CHAR`) are left untouched.
        unsafe {
            if !handle.is_invalid()
                && matches!(GetFileType(handle), FILE_TYPE_PIPE | FILE_TYPE_DISK)
            {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))?;
            }
        }
    }
    Ok(())
}

type ConsoleShutdownEntry = (Box<dyn Fn() + Send + Sync>, Arc<AtomicBool>);

static CONSOLE_SHUTDOWN_SLOT: Mutex<Option<ConsoleShutdownEntry>> = Mutex::new(None);

/// Guard that unregisters the Windows console control shutdown handler when dropped.
pub struct ConsoleShutdownGuard {
    shutdown_done: Arc<AtomicBool>,
}

impl std::fmt::Debug for ConsoleShutdownGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleShutdownGuard")
            .field("shutdown_done", &self.shutdown_done.load(Ordering::Relaxed))
            .finish()
    }
}

impl Drop for ConsoleShutdownGuard {
    fn drop(&mut self) {
        self.shutdown_done.store(true, Ordering::Release);
        // SAFETY: Matches the `Some(console_ctrl_handler)` function pointer registered on install.
        let _ = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), false) };
        if let Ok(mut slot) = CONSOLE_SHUTDOWN_SLOT.lock() {
            *slot = None;
        }
    }
}

// SAFETY: `SetConsoleCtrlHandler` invokes this callback on an OS-created control thread; all
// shared state lives behind `CONSOLE_SHUTDOWN_SLOT` (`Mutex`) and `AtomicBool`.
unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    if !matches!(
        ctrl_type,
        CTRL_C_EVENT
            | CTRL_BREAK_EVENT
            | CTRL_CLOSE_EVENT
            | CTRL_LOGOFF_EVENT
            | CTRL_SHUTDOWN_EVENT
    ) {
        return BOOL(0);
    }
    let done = {
        let Ok(slot) = CONSOLE_SHUTDOWN_SLOT.lock() else {
            return BOOL(0);
        };
        let Some((cb, done)) = slot.as_ref() else {
            return BOOL(0);
        };
        cb();
        Arc::clone(done)
    };
    if matches!(
        ctrl_type,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !done.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
    }
    BOOL(1)
}

/// Registers a Windows console control handler (`Ctrl+C`, `Ctrl+Break`, `Close`) that triggers
/// `on_shutdown`. Note: Windows does not deliver `CTRL_LOGOFF_EVENT` or `CTRL_SHUTDOWN_EVENT` to
/// console processes that load `user32.dll`.
///
/// # Errors
/// Returns an `io::Error` if `SetConsoleCtrlHandler` fails or another handler is already installed.
pub fn install_console_shutdown_handler(
    on_shutdown: Box<dyn Fn() + Send + Sync>,
    shutdown_done: Arc<AtomicBool>,
) -> std::io::Result<ConsoleShutdownGuard> {
    {
        let mut slot = CONSOLE_SHUTDOWN_SLOT
            .lock()
            .map_err(|_| std::io::Error::other("console shutdown slot poisoned"))?;
        if slot.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "console shutdown handler already installed",
            ));
        }
        *slot = Some((on_shutdown, Arc::clone(&shutdown_done)));
    }
    // SAFETY: `console_ctrl_handler` matches `PHANDLER_ROUTINE` and only accesses static synchronized state.
    if let Err(err) = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) } {
        if let Ok(mut slot) = CONSOLE_SHUTDOWN_SLOT.lock() {
            *slot = None;
        }
        return Err(std::io::Error::other(err.to_string()));
    }
    Ok(ConsoleShutdownGuard { shutdown_done })
}

/// Returns the current system wall-clock time as Windows 100-ns FILETIME ticks.
pub(crate) fn current_filetime_100ns() -> u64 {
    // SAFETY: `GetSystemTimeAsFileTime` takes no pointer arguments in `windows 0.62` and returns a `FILETIME`.
    let ft = unsafe { GetSystemTimeAsFileTime() };
    filetime_to_u64(ft)
}

/// Reads the host DNS or `NetBIOS` computer name.
pub(crate) fn read_hostname() -> Option<String> {
    for kind in [ComputerNameDnsHostname, ComputerNameNetBIOS] {
        let mut buf = [0_u16; 256];
        let mut len = u32::try_from(buf.len()).unwrap_or(256);
        // SAFETY: `buf` is valid writable UTF-16 storage of length `len`; `GetComputerNameExW` writes at most `len` elements.
        let ok = unsafe { GetComputerNameExW(kind, Some(PWSTR(buf.as_mut_ptr())), &raw mut len) }
            .is_ok();
        if ok && len > 0 {
            let used = usize::try_from(len).unwrap_or(0).min(buf.len());
            if let Some(slice) = buf.get(..used) {
                let name = String::from_utf16_lossy(slice).trim().to_owned();
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// Reads the true Windows version, build number, and Workstation vs Server product type via `ntdll!RtlGetVersion`.
pub(crate) fn read_os_name() -> String {
    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOEXW) -> NTSTATUS;

    let lib = Library::open_already_loaded("ntdll.dll");
    if let Ok(ntdll) = lib {
        // SAFETY: `RtlGetVersion` accepts `PRTL_OSVERSIONINFOEXW` when `dwOSVersionInfoSize` equals `size_of::<OSVERSIONINFOEXW>()`.
        let sym = unsafe { ntdll.get::<RtlGetVersionFn>(b"RtlGetVersion\0") };
        if let Ok(rtl_get_version) = sym {
            let mut info = OSVERSIONINFOEXW {
                dwOSVersionInfoSize: u32::try_from(mem::size_of::<OSVERSIONINFOEXW>()).unwrap_or(0),
                ..Default::default()
            };
            // SAFETY: `info` is initialized with `dwOSVersionInfoSize` set to `size_of::<OSVERSIONINFOEXW>()`.
            let status = unsafe { rtl_get_version(&raw mut info) };
            if status.is_ok() {
                return format_windows_os_name(
                    info.dwMajorVersion,
                    info.dwMinorVersion,
                    info.dwBuildNumber,
                    info.wProductType,
                );
            }
        }
    }
    String::from("Windows")
}

/// Reads the CPU brand string from the Windows hardware registry key.
pub(crate) fn read_cpu_brand() -> Option<String> {
    read_hklm_reg_sz(
        w!(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"),
        w!("ProcessorNameString"),
    )
}

fn read_hklm_reg_sz(subkey: PCWSTR, value: PCWSTR) -> Option<String> {
    read_hklm_reg_string(subkey, value, RRF_RT_REG_SZ)
}

fn read_hklm_reg_raw_sz(subkey: PCWSTR, value: PCWSTR) -> Option<String> {
    read_hklm_reg_string(
        subkey,
        value,
        RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
    )
}

fn read_hklm_reg_string(subkey: PCWSTR, value: PCWSTR, flags: REG_ROUTINE_FLAGS) -> Option<String> {
    let mut buf = [0_u16; 512];
    let mut bytes = u32::try_from(mem::size_of_val(&buf)).unwrap_or(1024);
    // SAFETY: `buf` is valid writable memory of size `bytes`; `RegGetValueW` NUL-terminates string types.
    let err = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey,
            value,
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut bytes),
        )
    };
    if err.is_err() || bytes < 2 {
        return None;
    }
    let words = (usize::try_from(bytes).unwrap_or(0) / 2).min(buf.len());
    let text = utf16_z_to_string(buf.get(..words).unwrap_or(&[]))
        .trim()
        .to_owned();
    (!text.is_empty()).then_some(text)
}

/// Returns total active logical processor count across all Windows processor groups.
pub(crate) fn logical_core_count() -> u32 {
    // SAFETY: `GetActiveProcessorCount(ALL_PROCESSOR_GROUPS)` takes a value argument and returns active logical CPUs across all groups.
    let all_groups = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    if all_groups > 0 {
        return all_groups;
    }
    let mut info = SYSTEM_INFO::default();
    // SAFETY: `info` is valid writable storage for `GetNativeSystemInfo`.
    unsafe {
        GetNativeSystemInfo(&raw mut info);
    }
    info.dwNumberOfProcessors.max(1)
}

/// Returns host uptime in whole seconds via monotonic `GetTickCount64`.
pub(crate) fn uptime_secs() -> u64 {
    // SAFETY: `GetTickCount64` takes no arguments and returns milliseconds since boot.
    unsafe { GetTickCount64() / 1_000 }
}

/// Returns the trusted Windows `System32` directory via `GetSystemDirectoryW`.
fn system32_dir() -> Option<PathBuf> {
    let mut buf = [0_u16; 512];
    // SAFETY: `buf` is valid writable UTF-16 storage for `GetSystemDirectoryW`.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) };
    let used = usize::try_from(len).unwrap_or(0);
    if used == 0 || used >= buf.len() {
        return None;
    }
    let dir = String::from_utf16_lossy(buf.get(..used)?);
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// Resolves an OS-known directory via `SHGetKnownFolderPath` without trusting inherited environment variables.
fn known_folder_dir(folder_id: &GUID) -> Option<PathBuf> {
    // SAFETY: `folder_id` is a static Win32 `FOLDERID_*` GUID; returned PWSTR must be freed via `CoTaskMemFree`.
    let raw = unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None) }.ok()?;
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a NUL-terminated UTF-16 string allocated by `SHGetKnownFolderPath`.
    let text = unsafe { raw.to_string() }.ok();
    // SAFETY: `raw` was allocated by `SHGetKnownFolderPath` and is freed once here.
    unsafe {
        CoTaskMemFree(Some(raw.0.cast()));
    }
    text.filter(|s| !s.trim().is_empty()).map(PathBuf::from)
}

fn canonical_under_roots(candidate: &Path, canon_roots: &[String]) -> Option<PathBuf> {
    if !candidate.is_file() {
        return None;
    }
    let canon = candidate.canonicalize().ok()?;
    let cand_low = canon.to_string_lossy().to_ascii_lowercase();
    let trusted = canon_roots.iter().any(|root_low| {
        cand_low
            .strip_prefix(root_low)
            .is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('/'))
    });
    trusted.then_some(canon)
}

/// Returns canonicalized OS-known installation roots protected against unprivileged writes
/// (`System32`, `ProgramFiles`, `ProgramFilesX86`).
fn trusted_canonical_roots() -> Vec<String> {
    let mut raw_roots = Vec::with_capacity(3);
    if let Some(sys32) = system32_dir() {
        raw_roots.push(sys32);
    }
    if let Some(pf) = known_folder_dir(&FOLDERID_ProgramFiles) {
        raw_roots.push(pf);
    }
    if let Some(pf86) = known_folder_dir(&FOLDERID_ProgramFilesX86) {
        raw_roots.push(pf86);
    }
    raw_roots
        .into_iter()
        .filter_map(|r| r.canonicalize().ok())
        .map(|c| {
            c.to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_ascii_lowercase()
        })
        .collect()
}

/// Loads `nvml.dll` strictly from OS-known system/driver directories, pre-pinning the verified module
/// with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32` before handing the path to `nvml-wrapper`.
pub(crate) fn open_trusted_nvml() -> Option<PinnedNvml> {
    let canon_roots = trusted_canonical_roots();
    let mut raw_candidates = Vec::with_capacity(2);
    if let Some(sys32) = system32_dir() {
        raw_candidates.push(sys32.join("nvml.dll"));
    }
    if let Some(pf) = known_folder_dir(&FOLDERID_ProgramFiles) {
        raw_candidates.push(pf.join("NVIDIA Corporation").join("NVSMI").join("nvml.dll"));
    }

    let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR.0 | LOAD_LIBRARY_SEARCH_SYSTEM32.0;
    for raw in raw_candidates {
        let Some(canon_dll) = canonical_under_roots(&raw, &canon_roots) else {
            continue;
        };
        // SAFETY: `canon_dll` is canonicalized under OS-known `System32` or `ProgramFiles`, and `flags`
        // restricts transitive dependency loading strictly to the DLL directory and `System32`.
        let Ok(pinned_lib) = (unsafe { Library::load_with_flags(&canon_dll, flags) }) else {
            continue;
        };
        // Because `pinned_lib` already loaded `canon_dll` and its dependencies with restricted flags,
        // `nvml-wrapper`'s `LoadLibraryW(&canon_dll)` reuses the already-verified loaded module.
        if let Ok(nvml) = nvml_wrapper::Nvml::builder()
            .lib_path(canon_dll.as_os_str())
            .init()
        {
            return Some(PinnedNvml {
                nvml,
                _pinned_lib: pinned_lib,
            });
        }
    }
    None
}

/// Resolves Intel `PresentMonAPI2.dll` candidates strictly from admin-protected OS-known roots
/// (`System32`, `ProgramFiles`, `ProgramFilesX86`), reading Intel's registry paths with `RRF_NOEXPAND`
/// and expanding only OS-known tokens. Loads `PresentMonAPI2.dll` directly instead of
/// `PresentMonAPI2Loader.dll` so no loader shim can perform an unchecked `LoadLibraryA`.
fn trusted_presentmon_dll_paths() -> Vec<PathBuf> {
    let canon_roots = trusted_canonical_roots();
    let sys32 = system32_dir();
    let pf = known_folder_dir(&FOLDERID_ProgramFiles);
    let pf86 = known_folder_dir(&FOLDERID_ProgramFilesX86);
    let sys_root = sys32
        .as_deref()
        .and_then(Path::parent)
        .map(|p| p.to_string_lossy().into_owned());
    let pf_str = pf.as_ref().map(|p| p.to_string_lossy().into_owned());
    let pf86_str = pf86.as_ref().map(|p| p.to_string_lossy().into_owned());

    let mut raw_dlls: Vec<PathBuf> = Vec::new();
    for reg_val in [w!("sharedMiddlewarePath"), w!("middlewarePath")] {
        if let Some(raw_dll) =
            read_hklm_reg_raw_sz(w!(r"SOFTWARE\INTEL\PresentMon\Service"), reg_val)
            && let Some(expanded) = expand_windows_trusted_service_path(
                &raw_dll,
                pf_str.as_deref(),
                pf86_str.as_deref(),
                sys_root.as_deref(),
            )
        {
            let cleaned = expanded.trim().trim_matches('"');
            let path = PathBuf::from(cleaned);
            if path
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("PresentMonAPI2.dll"))
            {
                raw_dlls.push(path);
            }
        }
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    for svc_key in [
        w!(r"SYSTEM\CurrentControlSet\Services\PresentMonSharedService"),
        w!(r"SYSTEM\CurrentControlSet\Services\IntelPresentMonService"),
    ] {
        if let Some(raw_img) = read_hklm_reg_raw_sz(svc_key, w!("ImagePath"))
            && let Some(expanded) = expand_windows_trusted_service_path(
                &raw_img,
                pf_str.as_deref(),
                pf86_str.as_deref(),
                sys_root.as_deref(),
            )
            && let Some(dir_str) = parse_windows_service_image_dir(&expanded)
        {
            dirs.push(PathBuf::from(dir_str));
        }
    }
    if let Some(pf_dir) = pf {
        let base = pf_dir.join("Intel").join("PresentMon");
        dirs.push(base.join("PresentMonAPI2"));
        dirs.push(base);
    }
    if let Some(sys32_dir) = sys32 {
        dirs.push(sys32_dir);
    }
    for dir in dirs {
        raw_dlls.push(dir.join("PresentMonAPI2.dll"));
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for candidate in raw_dlls {
        if let Some(canon_dll) = canonical_under_roots(&candidate, &canon_roots) {
            let key = canon_dll.to_string_lossy().to_ascii_lowercase();
            if seen.insert(key) {
                out.push(canon_dll);
            }
        }
    }
    out
}

/// Reads per-core and aggregate CPU ticks across all Windows processor groups.
///
/// Falls back to `GetSystemTimes` ONLY on single-group hosts (`group_count == 1`); on multi-group
/// hosts (>64 logical CPUs) returns [`WindowsCpuSample::Unavailable`] so group-0 times are never
/// misreported as host-wide utilization.
pub(crate) fn read_cpu_ticks() -> WindowsCpuSample {
    // SAFETY: `GetActiveProcessorGroupCount` takes no arguments and returns active processor group count.
    let group_count = unsafe { GetActiveProcessorGroupCount() }.max(1);
    let nt_cores = if group_count == 1 {
        // SAFETY: `GetActiveProcessorCount(0)` returns logical processors in group 0.
        let expected = usize::try_from(unsafe { GetActiveProcessorCount(0) }).unwrap_or(1);
        query_single_group_cpu_ticks(expected)
    } else {
        query_multi_group_cpu_ticks(group_count)
    };

    if let Some(per_core) = nt_cores
        && !per_core.is_empty()
    {
        let mut agg_active = 0_u64;
        let mut agg_total = 0_u64;
        for c in &per_core {
            agg_active = agg_active.saturating_add(c.active);
            agg_total = agg_total.saturating_add(c.total);
        }
        return WindowsCpuSample::PerCore {
            aggregate: CpuTicks {
                active: agg_active,
                total: agg_total,
            },
            per_core,
        };
    }

    if group_count > 1 {
        // `GetSystemTimes` only covers the calling thread's single processor group on >64-core hosts;
        // let caller use host-wide PDH `\Processor Information(_Total)\% Idle Time` instead.
        return WindowsCpuSample::Unavailable;
    }

    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: All three out-parameters point to valid stack `FILETIME` structs.
    let ok = unsafe {
        GetSystemTimes(
            Some(&raw mut idle),
            Some(&raw mut kernel),
            Some(&raw mut user),
        )
    }
    .is_ok();
    if !ok {
        return WindowsCpuSample::Unavailable;
    }
    let aggregate = windows_cpu_ticks_from_100ns(
        filetime_to_u64(idle),
        filetime_to_u64(kernel),
        filetime_to_u64(user),
    );
    WindowsCpuSample::AggregateOnly { aggregate }
}

fn query_single_group_cpu_ticks(expected_cores: usize) -> Option<Vec<CpuTicks>> {
    let rec_size = mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
    if expected_cores == 0 || expected_cores > MAX_LOGICAL_CORES || rec_size == 0 {
        return None;
    }
    let mut buf = vec![SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION::default(); expected_cores];
    let mut ret_len = 0_u32;

    for _ in 0..4 {
        let byte_cap = u32::try_from(buf.len().saturating_mul(rec_size)).ok()?;
        // SAFETY: `buf` is valid writable storage of `byte_cap` bytes for `SystemProcessorPerformanceInformation`.
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessorPerformanceInformation,
                buf.as_mut_ptr().cast(),
                byte_cap,
                &raw mut ret_len,
            )
        };
        if status.is_ok() {
            return decode_perf_info_records(&buf, ret_len, expected_cores);
        }
        if status != STATUS_INFO_LENGTH_MISMATCH && status != STATUS_BUFFER_TOO_SMALL {
            return None;
        }
        let needed = usize::try_from(ret_len).unwrap_or(0).div_ceil(rec_size);
        let next = needed.max(buf.len().saturating_add(1));
        if next <= buf.len() || next > MAX_LOGICAL_CORES {
            return None;
        }
        buf.resize(next, SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION::default());
    }
    None
}

fn query_multi_group_cpu_ticks(group_count: u16) -> Option<Vec<CpuTicks>> {
    type NtQuerySystemInformationExFn =
        unsafe extern "system" fn(i32, *const c_void, u32, *mut c_void, u32, *mut u32) -> NTSTATUS;

    let ntdll = Library::open_already_loaded("ntdll.dll").ok()?;
    // SAFETY: `NtQuerySystemInformationEx` matches the documented NT kernel signature since Windows 7.
    let query_ex = unsafe {
        *ntdll
            .get::<NtQuerySystemInformationExFn>(b"NtQuerySystemInformationEx\0")
            .ok()?
    };

    let rec_size = mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
    let mut all_cores = Vec::new();
    for group in 0..group_count {
        // SAFETY: `GetActiveProcessorCount(group)` returns active logical processors in `group`.
        let expected = usize::try_from(unsafe { GetActiveProcessorCount(group) }).unwrap_or(0);
        if expected == 0 {
            continue;
        }
        if all_cores.len().saturating_add(expected) > MAX_LOGICAL_CORES {
            return None;
        }
        let mut buf = vec![SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION::default(); expected];
        let mut ret_len = 0_u32;
        let mut group_ticks = None;
        for _ in 0..4 {
            let byte_cap = u32::try_from(buf.len().saturating_mul(rec_size)).ok()?;
            let group_id = group;
            // SAFETY: `group_id` is a valid 2-byte `USHORT` group selector and `buf` holds `byte_cap` writable bytes.
            let status = unsafe {
                query_ex(
                    SystemProcessorPerformanceInformation.0,
                    (&raw const group_id).cast(),
                    u32::try_from(mem::size_of::<u16>()).unwrap_or(2),
                    buf.as_mut_ptr().cast(),
                    byte_cap,
                    &raw mut ret_len,
                )
            };
            if status.is_ok() {
                group_ticks = decode_perf_info_records(&buf, ret_len, expected);
                break;
            }
            if status != STATUS_INFO_LENGTH_MISMATCH && status != STATUS_BUFFER_TOO_SMALL {
                return None;
            }
            let needed = usize::try_from(ret_len).unwrap_or(0).div_ceil(rec_size);
            let next = needed.max(buf.len().saturating_add(1));
            if next <= buf.len() || next > MAX_LOGICAL_CORES {
                return None;
            }
            buf.resize(next, SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION::default());
        }
        all_cores.extend(group_ticks?);
    }
    (!all_cores.is_empty()).then_some(all_cores)
}

fn decode_perf_info_records(
    buf: &[SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION],
    ret_len: u32,
    expected_cores: usize,
) -> Option<Vec<CpuTicks>> {
    let rec_size = mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
    let bytes = usize::try_from(ret_len).ok()?;
    if bytes == 0 || !bytes.is_multiple_of(rec_size) {
        return None;
    }
    let count = bytes / rec_size;
    if count < expected_cores || count > buf.len() {
        return None;
    }
    let mut out = Vec::with_capacity(expected_cores);
    for info in buf.get(..expected_cores)? {
        let idle = u64::try_from(info.IdleTime).unwrap_or(0);
        let kernel = u64::try_from(info.KernelTime).unwrap_or(0);
        let user = u64::try_from(info.UserTime).unwrap_or(0);
        out.push(windows_cpu_ticks_from_100ns(idle, kernel, user));
    }
    Some(out)
}

/// Reads physical RAM, system commit counters, and real pagefile usage (`EnumPageFilesW`).
pub(crate) fn read_memory_raw() -> Option<WindowsMemRaw> {
    let mut status = MEMORYSTATUSEX {
        dwLength: u32::try_from(mem::size_of::<MEMORYSTATUSEX>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `status.dwLength` is initialized to `size_of::<MEMORYSTATUSEX>()`.
    if unsafe { GlobalMemoryStatusEx(&raw mut status) }.is_err() || status.ullTotalPhys == 0 {
        return None;
    }

    let mut perf = PERFORMANCE_INFORMATION {
        cb: u32::try_from(mem::size_of::<PERFORMANCE_INFORMATION>()).unwrap_or(0),
        ..Default::default()
    };
    let cb = perf.cb;
    // SAFETY: `perf.cb` is set to `size_of::<PERFORMANCE_INFORMATION>()`.
    let perf_ok = unsafe { GetPerformanceInfo(&raw mut perf, cb) }.is_ok();
    let (commit_total, commit_limit, page_size) = if perf_ok && perf.PageSize > 0 {
        let ps = u64::try_from(perf.PageSize).unwrap_or(4096);
        let ct = u64::try_from(perf.CommitTotal)
            .unwrap_or(0)
            .saturating_mul(ps);
        let cl = u64::try_from(perf.CommitLimit)
            .unwrap_or(0)
            .saturating_mul(ps);
        (Some(ct), Some(cl), ps)
    } else {
        (None, None, 4096)
    };

    let (pagefile_total, pagefile_used) = read_pagefile_bytes(page_size);

    Some(WindowsMemRaw {
        total_phys: status.ullTotalPhys,
        avail_phys: status.ullAvailPhys,
        commit_total,
        commit_limit,
        pagefile_total,
        pagefile_used,
    })
}

struct PageFileAccum {
    total_pages: u64,
    in_use_pages: u64,
}

// SAFETY: Synchronous Win32 `PENUM_PAGE_FILE_CALLBACKW` invoked only by `EnumPageFilesW` with a live `PageFileAccum` context.
unsafe extern "system" fn enum_pagefile_cb(
    ctx: *mut c_void,
    info: *mut ENUM_PAGE_FILE_INFORMATION,
    _filename: PCWSTR,
) -> BOOL {
    if ctx.is_null() || info.is_null() {
        return BOOL(1);
    }
    // SAFETY: `ctx` is a live `&mut PageFileAccum` passed by `read_pagefile_bytes` on the same stack frame.
    let accum = unsafe { &mut *ctx.cast::<PageFileAccum>() };
    // SAFETY: `info` is a valid non-null `ENUM_PAGE_FILE_INFORMATION` provided by `EnumPageFilesW`.
    let pf = unsafe { &*info };
    accum.total_pages = accum
        .total_pages
        .saturating_add(u64::try_from(pf.TotalSize).unwrap_or(0));
    accum.in_use_pages = accum
        .in_use_pages
        .saturating_add(u64::try_from(pf.TotalInUse).unwrap_or(0));
    BOOL(1)
}

fn read_pagefile_bytes(page_size_bytes: u64) -> (u64, u64) {
    let mut accum = PageFileAccum {
        total_pages: 0,
        in_use_pages: 0,
    };
    // SAFETY: `enum_pagefile_cb` matches `PENUM_PAGE_FILE_CALLBACKW` and `accum` lives for the entire synchronous callback.
    let ok = unsafe { EnumPageFilesW(Some(enum_pagefile_cb), (&raw mut accum).cast::<c_void>()) }
        .is_ok();
    if !ok {
        return (0, 0);
    }
    (
        accum.total_pages.saturating_mul(page_size_bytes),
        accum.in_use_pages.saturating_mul(page_size_bytes),
    )
}

/// Reads physical, operational Windows network interfaces via `GetIfTable2`.
///
/// Returns `None` on enumeration failure so callers can preserve the previous baseline cleanly.
pub(crate) fn read_net_ifaces() -> Option<Vec<WindowsNetIfaceRaw>> {
    let mut table_ptr: *mut MIB_IF_TABLE2 = ptr::null_mut();
    // SAFETY: `GetIfTable2` allocates an internal MIB table and writes its pointer into `table_ptr`.
    if unsafe { GetIfTable2(&raw mut table_ptr) }.is_err() || table_ptr.is_null() {
        return None;
    }
    let _guard = MibTableGuard(table_ptr);

    // SAFETY: `table_ptr` is non-null and initialized by `GetIfTable2`; reading `NumEntries` avoids creating a 1-row reference.
    let num_entries = unsafe { ptr::addr_of!((*table_ptr).NumEntries).read() };
    let count = usize::try_from(num_entries).ok()?;
    if count == 0 {
        return Some(Vec::new());
    }
    if count > MAX_MIB_IFACES
        || count
            .checked_mul(mem::size_of::<MIB_IF_ROW2>())
            .is_none_or(|b| b > isize::MAX as usize)
    {
        return None;
    }
    // SAFETY: Derive the multi-row base pointer from the original `GetIfTable2` allocation via `offset_of!(MIB_IF_TABLE2, Table)`,
    // preserving full-allocation provenance across all `count` contiguous `MIB_IF_ROW2` entries.
    let rows = unsafe {
        let rows_ptr = table_ptr
            .cast::<u8>()
            .add(mem::offset_of!(MIB_IF_TABLE2, Table))
            .cast::<MIB_IF_ROW2>();
        std::slice::from_raw_parts(rows_ptr, count)
    };

    let mut out = Vec::new();
    for row in rows {
        if row.OperStatus != IfOperStatusUp {
            continue;
        }
        let flags_byte = row.InterfaceAndOperStatusFlags._bitfield;
        let is_hardware = (flags_byte & 0x01) != 0;
        let is_filter = (flags_byte & 0x02) != 0;
        let description = utf16_z_to_string(&row.Description);
        if is_virtual_windows_iface(row.Type, is_hardware, is_filter, &description) {
            continue;
        }
        // SAFETY: `NET_LUID_LH` `Value` is the canonical packed 64-bit LUID union representation.
        let luid = unsafe { row.InterfaceLuid.Value };
        out.push(WindowsNetIfaceRaw {
            luid,
            counters: crate::parsers::NetIfaceRaw {
                name: format!("{} ({luid})", utf16_z_to_string(&row.Alias)),
                kind: match row.Type {
                    6 => baro_core::network::InterfaceKind::Ethernet,
                    71 => baro_core::network::InterfaceKind::Wireless,
                    _ => baro_core::network::InterfaceKind::Physical,
                },
                recv_packets: Some(row.InUcastPkts.saturating_add(row.InNUcastPkts)),
                send_packets: Some(row.OutUcastPkts.saturating_add(row.OutNUcastPkts)),
                recv_bytes: row.InOctets,
                send_bytes: row.OutOctets,
                recv_errs: row.InErrors,
                send_errs: row.OutErrors,
                recv_drops: row.InDiscards,
                send_drops: row.OutDiscards,
            },
        });
    }
    Some(out)
}

/// Enumerates static hardware DXGI adapter identities sorted deterministically by LUID.
///
/// Returns `None` if factory creation, adapter enumeration (other than `DXGI_ERROR_NOT_FOUND`),
/// or any `GetDesc1` call fails so callers never overwrite a complete cache with partial results.
pub(crate) fn read_dxgi_adapters() -> Option<Vec<WindowsDxgiAdapterInfo>> {
    // SAFETY: `CreateDXGIFactory1` creates a local `IDXGIFactory1` dropped before this function returns.
    let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ok()?;
    let mut out = Vec::new();

    let mut idx = 0_u32;
    loop {
        // SAFETY: `EnumAdapters1` returns `DXGI_ERROR_NOT_FOUND` once `idx` reaches the end of hardware adapters.
        let adapter = match unsafe { factory.EnumAdapters1(idx) } {
            Ok(a) => a,
            Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(_) => return None,
        };
        idx = idx.saturating_add(1);

        // SAFETY: `GetDesc1` fills `DXGI_ADAPTER_DESC1` for a valid COM `IDXGIAdapter1`.
        let desc = unsafe { adapter.GetDesc1() }.ok()?;
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0.cast_unsigned()) != 0 {
            continue;
        }
        let name = utf16_z_to_string(&desc.Description).trim().to_owned();
        let luid = pack_windows_luid(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
        let vram_total = u64::try_from(desc.DedicatedVideoMemory).unwrap_or(0);
        out.push(WindowsDxgiAdapterInfo {
            name: if name.is_empty() {
                format!("GPU {idx}")
            } else {
                name
            },
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            subsys_id: desc.SubSysId,
            luid,
            vram_total_bytes: vram_total,
        });
    }
    out.sort_by_key(|a| a.luid);
    Some(out)
}

/// Captures an atomic system-wide process inventory in one `NtQuerySystemInformation(SystemProcessInformation)` call.
pub(crate) fn snapshot_processes(scratch: &mut Vec<u64>) -> Option<Vec<WindowsProcSnapshotRaw>> {
    if scratch.len() < 16_384 {
        scratch.resize(16_384, 0);
    }
    let mut ret_len = 0_u32;
    for _ in 0..8 {
        let cur_bytes = scratch.len().saturating_mul(8);
        let cap_bytes = u32::try_from(cur_bytes).ok()?;
        // SAFETY: `scratch` is 8-byte aligned writable storage of size `cap_bytes` for `SystemProcessInformation`.
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                scratch.as_mut_ptr().cast(),
                cap_bytes,
                &raw mut ret_len,
            )
        };
        if status.is_ok() {
            let valid_bytes = usize::try_from(ret_len).ok()?;
            if valid_bytes > cur_bytes {
                return None;
            }
            return decode_system_process_info(scratch, valid_bytes);
        }
        if status != STATUS_INFO_LENGTH_MISMATCH && status != STATUS_BUFFER_TOO_SMALL {
            return None;
        }
        let required = usize::try_from(ret_len).unwrap_or(0);
        if required > MAX_PROC_SNAPSHOT_BYTES {
            return None;
        }
        // Clamp optional doubling/headroom separately from the kernel-reported required length.
        let grown = cur_bytes
            .saturating_mul(2)
            .saturating_add(64 * 1024)
            .min(MAX_PROC_SNAPSHOT_BYTES);
        let next_bytes = required
            .saturating_add(64 * 1024)
            .min(MAX_PROC_SNAPSHOT_BYTES)
            .max(required)
            .max(grown);
        let next_words = next_bytes.div_ceil(8);
        if next_words <= scratch.len() {
            return None;
        }
        scratch.resize(next_words, 0);
    }
    None
}

fn decode_system_process_info(
    scratch: &[u64],
    valid_bytes: usize,
) -> Option<Vec<WindowsProcSnapshotRaw>> {
    let rec_size = mem::size_of::<SYSTEM_PROCESS_INFORMATION>();
    let thread_size = mem::size_of::<SYSTEM_THREAD_INFORMATION>();
    if valid_bytes < rec_size {
        return None;
    }
    let base_ptr = scratch.as_ptr().cast::<u8>();
    let buf_start = base_ptr as usize;
    let mut out = Vec::with_capacity(256);
    let mut offset = 0_usize;

    loop {
        if offset.saturating_add(rec_size) > valid_bytes {
            return None;
        }
        // SAFETY: `offset + rec_size <= valid_bytes` guarantees the struct bytes lie inside `scratch`; `read_unaligned` avoids alignment assumptions.
        let spi = unsafe {
            ptr::read_unaligned(base_ptr.add(offset).cast::<SYSTEM_PROCESS_INFORMATION>())
        };
        let record_end = if spi.NextEntryOffset == 0 {
            valid_bytes
        } else {
            let step = usize::try_from(spi.NextEntryOffset).ok()?;
            let next = offset.checked_add(step)?;
            if next > valid_bytes {
                return None;
            }
            next
        };
        // Validate fixed header + trailing `NumberOfThreads * SYSTEM_THREAD_INFORMATION` fit inside this record's extent.
        let threads = usize::try_from(spi.NumberOfThreads).ok()?;
        let min_record_bytes = rec_size.checked_add(threads.checked_mul(thread_size)?)?;
        if record_end.saturating_sub(offset) < min_record_bytes {
            return None;
        }
        let name_min_addr = buf_start
            .checked_add(offset)?
            .checked_add(min_record_bytes)?;
        let rec_end_addr = buf_start.checked_add(record_end)?;

        let pid_usize = spi.UniqueProcessId.0 as usize;
        if let Ok(pid) = u32::try_from(pid_usize)
            && pid > 4
        {
            let ppid = u32::try_from(spi.Reserved2 as usize).unwrap_or(0);
            // Documented NT `SYSTEM_PROCESS_INFORMATION` layout inside `Reserved1[48]`:
            // `24..32` = `CreateTime`, `32..40` = `UserTime`, `40..48` = `KernelTime` (all 100-ns `i64`).
            let creation_100ns = read_nonneg_i64_le(&spi.Reserved1, 24);
            let user_100ns = read_nonneg_i64_le(&spi.Reserved1, 32);
            let kernel_100ns = read_nonneg_i64_le(&spi.Reserved1, 40);
            let cpu_100ns = kernel_100ns.saturating_add(user_100ns);
            let rss_bytes = u64::try_from(spi.WorkingSetSize).unwrap_or(0);
            // Documented NT `Reserved7: [i64; 6]`: `[3]` = `ReadTransferCount`, `[4]` = `WriteTransferCount`.
            let read_bytes = u64::try_from(spi.Reserved7.get(3).copied().unwrap_or(0)).unwrap_or(0);
            let write_bytes =
                u64::try_from(spi.Reserved7.get(4).copied().unwrap_or(0)).unwrap_or(0);
            let exe_name = decode_bounded_unicode_string(
                spi.ImageName,
                base_ptr,
                buf_start,
                name_min_addr,
                rec_end_addr,
            )
            .unwrap_or_else(|| format!("pid-{pid}"));
            out.push(WindowsProcSnapshotRaw {
                pid,
                ppid,
                creation_100ns,
                exe_name,
                cpu_100ns,
                rss_bytes,
                io_total_bytes: read_bytes.saturating_add(write_bytes),
            });
        }
        if spi.NextEntryOffset == 0 {
            return Some(out);
        }
        offset = record_end;
    }
}

fn decode_bounded_unicode_string(
    ustr: UNICODE_STRING,
    base_ptr: *const u8,
    buf_start: usize,
    min_addr: usize,
    max_addr: usize,
) -> Option<String> {
    let data_ptr = ustr.Buffer.0 as usize;
    let data_bytes = usize::from(ustr.Length);
    if data_bytes == 0
        || !data_bytes.is_multiple_of(2)
        || min_addr < buf_start
        || data_ptr < min_addr
    {
        return None;
    }
    if data_ptr
        .checked_add(data_bytes)
        .is_none_or(|end| end > max_addr)
    {
        return None;
    }
    let rel = data_ptr.saturating_sub(buf_start);
    // SAFETY: `rel..rel + data_bytes` was bounds-checked against `[min_addr, max_addr]` inside `[buf_start, max_addr]`.
    let raw = unsafe { std::slice::from_raw_parts(base_ptr.add(rel), data_bytes) };
    let utf16 = le_bytes_to_utf16(raw);
    let text = String::from_utf16_lossy(&utf16).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Reads command line, working directory, and workload session tag for `(pid, expected_creation_100ns)`.
pub(crate) fn read_process_meta(
    pid: u32,
    expected_creation_100ns: u64,
    fallback_exe: &str,
) -> WindowsProcMetaOutcome {
    // SAFETY: `GetCurrentProcessId` takes no arguments and returns the caller's Win32 process ID.
    if pid == unsafe { GetCurrentProcessId() } {
        let (cmdline, cmdline_quality) = match read_self_command_line() {
            Some(cmd) => (cmd, CmdlineQuality::ExactArgs),
            None => (fallback_exe.to_owned(), CmdlineQuality::ExeFallback),
        };
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| normalize_windows_cwd(&p.to_string_lossy()));
        let cwd_read_ok = cwd.is_some();
        let session_tag = read_self_session_tag();
        return WindowsProcMetaOutcome::Ok(WindowsProcMetaRaw {
            cmdline,
            cmdline_quality,
            cwd,
            cwd_read_ok,
            session_tag,
            env_read_ok: true,
        });
    }

    // SAFETY: `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` requests minimal read-only metadata access.
    let open_res = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
    let handle = match open_res {
        Ok(raw_h) => match OwnedHandle::new(raw_h) {
            Some(h) => h,
            None => return WindowsProcMetaOutcome::StaleGeneration,
        },
        Err(err) => {
            if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                return WindowsProcMetaOutcome::AccessDenied;
            }
            return WindowsProcMetaOutcome::StaleGeneration;
        }
    };

    if expected_creation_100ns == 0
        || read_handle_creation_100ns(handle.raw()) != Some(expected_creation_100ns)
    {
        return WindowsProcMetaOutcome::StaleGeneration;
    }

    let (cmdline, cmdline_quality) =
        if let Some(cmd) = query_process_cmdline(handle.raw()).filter(|s| !s.is_empty()) {
            (cmd, CmdlineQuality::ExactArgs)
        } else if let Some(img) = query_process_image_path(handle.raw()).filter(|s| !s.is_empty()) {
            (img, CmdlineQuality::ImagePath)
        } else {
            (fallback_exe.to_owned(), CmdlineQuality::ExeFallback)
        };
    let peb = read_remote_peb_cwd_and_session(pid, expected_creation_100ns);

    WindowsProcMetaOutcome::Ok(WindowsProcMetaRaw {
        cmdline,
        cmdline_quality,
        cwd: peb.cwd,
        cwd_read_ok: peb.cwd_read_ok,
        session_tag: peb.session_tag,
        env_read_ok: peb.env_read_ok,
    })
}

fn read_handle_creation_100ns(handle: HANDLE) -> Option<u64> {
    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `handle` is an open process handle and all four out-parameters are valid stack `FILETIME`s.
    let ok = unsafe {
        GetProcessTimes(
            handle,
            &raw mut create,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    }
    .is_ok();
    ok.then(|| filetime_to_u64(create))
}

fn read_self_command_line() -> Option<String> {
    // SAFETY: `GetCommandLineW` returns a process-lifetime NUL-terminated UTF-16 pointer for the current process.
    let ptr = unsafe { GetCommandLineW() };
    if ptr.is_null() {
        return None;
    }
    let mut words = Vec::new();
    for i in 0..MAX_IMAGE_PATH_WCHARS {
        // SAFETY: `ptr` is NUL-terminated; loop terminates on the first `0` code unit or at `MAX_IMAGE_PATH_WCHARS`.
        let ch = unsafe { ptr.0.add(i).read() };
        if ch == 0 {
            break;
        }
        words.push(ch);
    }
    let text = String::from_utf16_lossy(&words).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn read_self_session_tag() -> Option<String> {
    if let Ok(val) = std::env::var("BARO_WORKLOAD") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(format!("baro:{trimmed}"));
        }
    }
    if let Ok(pane) = std::env::var("TMUX_PANE") {
        let trimmed = pane.trim();
        if !trimmed.is_empty() {
            return Some(format!("tmux:{trimmed}"));
        }
    }
    let zellij_session = std::env::var("ZELLIJ_SESSION_NAME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let zellij_pane = std::env::var("ZELLIJ_PANE_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    match (zellij_session, zellij_pane) {
        (Some(sess), Some(pane)) => return Some(format!("zellij:{sess}:{pane}")),
        (Some(sess), None) => return Some(format!("zellij:{sess}")),
        (None, Some(pane)) => return Some(format!("zellij:pane:{pane}")),
        (None, None) => {}
    }
    if let Ok(blk) = std::env::var("REX_BLOCK") {
        let trimmed = blk.trim();
        if !trimmed.is_empty() {
            return Some(format!("rex:{trimmed}"));
        }
    }
    None
}

fn query_process_cmdline(handle: HANDLE) -> Option<String> {
    let mut ret_len = 0_u32;
    // SAFETY: First call queries required buffer size in bytes for `ProcessCommandLineInformation`.
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            ptr::null_mut(),
            0,
            &raw mut ret_len,
        )
    };
    if status != STATUS_INFO_LENGTH_MISMATCH && status != STATUS_BUFFER_TOO_SMALL {
        return None;
    }
    let byte_len = usize::try_from(ret_len).ok()?;
    if byte_len < mem::size_of::<UNICODE_STRING>() || byte_len > MAX_CMDLINE_BYTES {
        return None;
    }
    let mut words = vec![0_u64; byte_len.div_ceil(8)];
    let alloc_bytes = u32::try_from(words.len().saturating_mul(8)).ok()?;
    // SAFETY: `words` is 8-byte aligned writable storage of size `alloc_bytes` for `UNICODE_STRING` + trailing UTF-16 buffer.
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            words.as_mut_ptr().cast(),
            alloc_bytes,
            &raw mut ret_len,
        )
    };
    if status.is_err() {
        return None;
    }
    let valid_bytes = usize::try_from(ret_len).ok()?;
    let cap_bytes = words.len().saturating_mul(8);
    if valid_bytes < mem::size_of::<UNICODE_STRING>() || valid_bytes > cap_bytes {
        return None;
    }
    let base_ptr = words.as_ptr().cast::<u8>();
    let buf_start = base_ptr as usize;
    let min_addr = buf_start.checked_add(mem::size_of::<UNICODE_STRING>())?;
    let buf_end = buf_start.checked_add(valid_bytes)?;
    // SAFETY: `words` starts with a populated `UNICODE_STRING` verified by `valid_bytes >= size_of::<UNICODE_STRING>()`.
    let ustr = unsafe { *words.as_ptr().cast::<UNICODE_STRING>() };
    decode_bounded_unicode_string(ustr, base_ptr, buf_start, min_addr, buf_end)
}

fn query_process_image_path(handle: HANDLE) -> Option<String> {
    let mut buf = vec![0_u16; 1024];
    for _ in 0..6 {
        let mut len = u32::try_from(buf.len()).unwrap_or(1024);
        // SAFETY: `buf` is valid writable UTF-16 storage of length `len`.
        let res = unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &raw mut len,
            )
        };
        match res {
            Ok(()) => {
                let used = usize::try_from(len).unwrap_or(0).min(buf.len());
                if used == 0 {
                    return None;
                }
                let text = String::from_utf16_lossy(buf.get(..used)?).trim().to_owned();
                return (!text.is_empty()).then_some(text);
            }
            Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {
                if buf.len() >= MAX_IMAGE_PATH_WCHARS {
                    return None;
                }
                buf.resize((buf.len().saturating_mul(2)).min(MAX_IMAGE_PATH_WCHARS), 0);
            }
            Err(_) => return None,
        }
    }
    None
}

#[derive(Debug, Default)]
struct PebReadResult {
    cwd: Option<String>,
    cwd_read_ok: bool,
    session_tag: Option<String>,
    env_read_ok: bool,
}

/// Best-effort bounded remote PEB read supporting both native 64-bit (`PEB64`) and 32-bit WOW64 (`PEB32`) processes.
#[cfg(target_pointer_width = "64")]
fn read_remote_peb_cwd_and_session(pid: u32, expected_creation_100ns: u64) -> PebReadResult {
    // SAFETY: Request read-only VM + limited query access; fails cleanly with access denied for elevated/PPL targets.
    let Ok(raw_h) = (unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
            false,
            pid,
        )
    }) else {
        return PebReadResult::default();
    };
    let Some(handle) = OwnedHandle::new(raw_h) else {
        return PebReadResult::default();
    };
    if expected_creation_100ns == 0
        || read_handle_creation_100ns(handle.raw()) != Some(expected_creation_100ns)
    {
        return PebReadResult::default();
    }

    let mut wow64_peb = 0_usize;
    let mut ret_len = 0_u32;
    // SAFETY: `ProcessWow64Information` writes the 32-bit PEB address (`0` for native 64-bit processes) into a `usize`.
    let wow64_ok = unsafe {
        NtQueryInformationProcess(
            handle.raw(),
            ProcessWow64Information,
            (&raw mut wow64_peb).cast(),
            u32::try_from(mem::size_of::<usize>()).unwrap_or(8),
            &raw mut ret_len,
        )
    }
    .is_ok();
    if wow64_ok && wow64_peb != 0 {
        return read_remote_peb32(handle.raw(), wow64_peb);
    }
    read_remote_peb64(handle.raw())
}

#[cfg(target_pointer_width = "64")]
fn read_remote_peb64(handle: HANDLE) -> PebReadResult {
    // Documented x64/ARM64 `RTL_USER_PROCESS_PARAMETERS` offsets:
    // `+0x38` = `CurrentDirectory.DosPath` (`UNICODE_STRING`), `+0x80` = `Environment` (`u64`).
    const PARAMS_CWD_OFF: usize = 0x38;
    const PARAMS_ENV_OFF: usize = 0x80;
    const PARAMS_READ_LEN: usize = 0x90;

    let mut pbi = PROCESS_BASIC_INFORMATION::default();
    let mut ret_len = 0_u32;
    // SAFETY: `pbi` is valid writable storage for `ProcessBasicInformation`.
    if unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessBasicInformation,
            (&raw mut pbi).cast(),
            u32::try_from(mem::size_of::<PROCESS_BASIC_INFORMATION>()).unwrap_or(0),
            &raw mut ret_len,
        )
    }
    .is_err()
        || pbi.PebBaseAddress.is_null()
    {
        return PebReadResult::default();
    }

    let mut peb = MaybeUninit::<PEB>::zeroed();
    let mut read_bytes = 0_usize;
    // SAFETY: Reading `size_of::<PEB>()` from remote `PebBaseAddress` into stack `MaybeUninit<PEB>`.
    let peb_ok = unsafe {
        ReadProcessMemory(
            handle,
            pbi.PebBaseAddress.cast(),
            peb.as_mut_ptr().cast(),
            mem::size_of::<PEB>(),
            Some(&raw mut read_bytes),
        )
    }
    .is_ok();
    if !peb_ok || read_bytes < mem::size_of::<PEB>() {
        return PebReadResult::default();
    }
    // SAFETY: `ReadProcessMemory` populated all `size_of::<PEB>()` bytes.
    let peb = unsafe { peb.assume_init() };
    if peb.ProcessParameters.is_null() {
        return PebReadResult::default();
    }

    let mut params = [0_u8; PARAMS_READ_LEN];
    let mut params_read = 0_usize;
    // SAFETY: Bounded 144-byte read from remote `ProcessParameters`.
    let params_ok = unsafe {
        ReadProcessMemory(
            handle,
            peb.ProcessParameters.cast(),
            params.as_mut_ptr().cast(),
            params.len(),
            Some(&raw mut params_read),
        )
    }
    .is_ok();
    if !params_ok || params_read < PARAMS_READ_LEN {
        return PebReadResult::default();
    }

    let cwd_len = usize::from(read_u16_le(&params, PARAMS_CWD_OFF).unwrap_or(0));
    let cwd_ptr = read_u64_le(&params, PARAMS_CWD_OFF + 8).unwrap_or(0);
    let (cwd, cwd_read_ok) = read_remote_cwd(handle, cwd_ptr, cwd_len);

    let env_ptr = read_u64_le(&params, PARAMS_ENV_OFF).unwrap_or(0);
    let (session_tag, env_read_ok) = read_remote_env_confirmed(handle, env_ptr);

    PebReadResult {
        cwd,
        cwd_read_ok,
        session_tag,
        env_read_ok,
    }
}

#[cfg(target_pointer_width = "64")]
fn read_remote_peb32(handle: HANDLE, peb32_addr: usize) -> PebReadResult {
    // Documented 32-bit WOW64 `PEB32` & `RTL_USER_PROCESS_PARAMETERS32` offsets:
    // `PEB32 + 0x10` = `ProcessParameters` (`u32`), `PARAMS32 + 0x24` = `CurrentDirectory.DosPath`, `PARAMS32 + 0x48` = `Environment` (`u32`).
    const PEB32_PARAMS_OFF: usize = 0x10;
    const PARAMS32_CWD_OFF: usize = 0x24;
    const PARAMS32_ENV_OFF: usize = 0x48;
    const PARAMS32_READ_LEN: usize = 0x54;

    let mut peb32 = [0_u8; 0x20];
    let mut got = 0_usize;
    // SAFETY: Bounded 32-byte read from remote WOW64 `PEB32` address.
    let ok = unsafe {
        ReadProcessMemory(
            handle,
            peb32_addr as *const c_void,
            peb32.as_mut_ptr().cast(),
            peb32.len(),
            Some(&raw mut got),
        )
    }
    .is_ok();
    if !ok || got < peb32.len() {
        return PebReadResult::default();
    }
    let params_ptr = u64::from(read_u32_le(&peb32, PEB32_PARAMS_OFF).unwrap_or(0));
    if params_ptr == 0 {
        return PebReadResult::default();
    }

    let mut params = [0_u8; PARAMS32_READ_LEN];
    let mut params_got = 0_usize;
    // SAFETY: Bounded 84-byte read from remote WOW64 `RTL_USER_PROCESS_PARAMETERS32`.
    let params_ok = unsafe {
        ReadProcessMemory(
            handle,
            params_ptr as *const c_void,
            params.as_mut_ptr().cast(),
            params.len(),
            Some(&raw mut params_got),
        )
    }
    .is_ok();
    if !params_ok || params_got < params.len() {
        return PebReadResult::default();
    }

    let cwd_len = usize::from(read_u16_le(&params, PARAMS32_CWD_OFF).unwrap_or(0));
    let cwd_ptr = u64::from(read_u32_le(&params, PARAMS32_CWD_OFF + 4).unwrap_or(0));
    let (cwd, cwd_read_ok) = read_remote_cwd(handle, cwd_ptr, cwd_len);

    let env_ptr = u64::from(read_u32_le(&params, PARAMS32_ENV_OFF).unwrap_or(0));
    let (session_tag, env_read_ok) = read_remote_env_confirmed(handle, env_ptr);

    PebReadResult {
        cwd,
        cwd_read_ok,
        session_tag,
        env_read_ok,
    }
}

#[cfg(not(target_pointer_width = "64"))]
fn read_remote_peb_cwd_and_session(_pid: u32, _expected_creation_100ns: u64) -> PebReadResult {
    PebReadResult::default()
}

#[cfg(target_pointer_width = "64")]
fn read_remote_cwd(handle: HANDLE, buf_ptr: u64, len_bytes: usize) -> (Option<String>, bool) {
    if len_bytes == 0 {
        return (None, true);
    }
    if buf_ptr == 0 || len_bytes > MAX_CWD_BYTES || !len_bytes.is_multiple_of(2) {
        return (None, false);
    }
    let mut raw = vec![0_u8; len_bytes];
    let mut got = 0_usize;
    // SAFETY: `raw` is valid writable storage of size `len_bytes` for bounded remote memory read.
    let ok = unsafe {
        ReadProcessMemory(
            handle,
            buf_ptr as *const c_void,
            raw.as_mut_ptr().cast(),
            len_bytes,
            Some(&raw mut got),
        )
    }
    .is_ok();
    if !ok || got < len_bytes {
        return (None, false);
    }
    let words = le_bytes_to_utf16(&raw);
    let text = String::from_utf16_lossy(&words);
    (normalize_windows_cwd(&text), true)
}

/// Reads a remote UTF-16LE environment block in page-bounded chunks until the double-NUL terminator,
/// distinguishing a confirmed-complete read from a transient/partial read failure.
#[cfg(target_pointer_width = "64")]
fn read_remote_env_confirmed(handle: HANDLE, env_ptr: u64) -> (Option<String>, bool) {
    if env_ptr == 0 {
        return (None, true);
    }
    let mut words: Vec<u16> = Vec::with_capacity(2048);
    let mut total_read = 0_usize;
    let mut chunk = [0_u8; REMOTE_PAGE_BYTES];
    let mut prev_was_nul = false;

    while total_read < MAX_PEB_ENV_BYTES {
        let cur_addr = env_ptr.saturating_add(u64::try_from(total_read).unwrap_or(u64::MAX));
        let page_rem =
            REMOTE_PAGE_BYTES.saturating_sub(usize::try_from(cur_addr & 0xFFF).unwrap_or(0));
        let to_read = page_rem
            .min(MAX_PEB_ENV_BYTES.saturating_sub(total_read))
            .min(chunk.len());
        if to_read < 2 {
            break;
        }
        let mut got = 0_usize;
        // SAFETY: `chunk` holds `to_read` writable bytes staying within a single 4 KiB remote virtual page.
        let ok = unsafe {
            ReadProcessMemory(
                handle,
                cur_addr as *const c_void,
                chunk.as_mut_ptr().cast(),
                to_read,
                Some(&raw mut got),
            )
        }
        .is_ok();
        let usable = got.min(to_read) & !1;
        if !ok || usable < 2 {
            // Partial read cannot confirm complete env precedence (a higher-priority tag may follow).
            return (parse_windows_utf16_environ_session_tag(&words), false);
        }
        total_read = total_read.saturating_add(usable);
        if let Some(slice) = chunk.get(..usable) {
            for &pair in slice.as_chunks::<2>().0 {
                let w = u16::from_le_bytes(pair);
                words.push(w);
                if w == 0 {
                    if prev_was_nul || words.len() == 1 {
                        return (parse_windows_utf16_environ_session_tag(&words), true);
                    }
                    prev_was_nul = true;
                } else {
                    prev_was_nul = false;
                }
            }
        }
    }
    // Hit the byte cap before the double-NUL terminator: surface any parsed candidate as unconfirmed.
    (parse_windows_utf16_environ_session_tag(&words), false)
}

/// Returns the foreground window's owning `(pid, creation_100ns)` verified against `GetProcessTimes`.
pub(crate) fn foreground_window_pid_and_creation() -> Option<(u32, u64)> {
    // SAFETY: `GetForegroundWindow` takes no arguments and returns null when no window is foreground.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0_u32;
    // SAFETY: `hwnd` is non-null and `pid` is valid stack storage for `GetWindowThreadProcessId`.
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    if pid <= 4 {
        return None;
    }
    // SAFETY: Verify foreground process creation time so a reused PID cannot match a stale inventory entry.
    let raw_h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let handle = OwnedHandle::new(raw_h)?;
    let creation_100ns = read_handle_creation_100ns(handle.raw()).filter(|&ct| ct > 0)?;
    Some((pid, creation_100ns))
}

/// Locale-independent Windows PDH query for run-queue, pageouts, per-disk busy, host CPU fallback, and WDDM GPU telemetry.
pub(crate) struct PdhSampler {
    query: PDH_HQUERY,
    host_cpu_idle: Option<PDH_HCOUNTER>,
    proc_queue: Option<PDH_HCOUNTER>,
    pages_out: Option<PDH_HCOUNTER>,
    disk_read_bps: Option<PDH_HCOUNTER>,
    disk_write_bps: Option<PDH_HCOUNTER>,
    disk_idle_wild: Option<PDH_HCOUNTER>,
    disk_sec_transfer: Option<PDH_HCOUNTER>,
    gpu_engine_wild: Option<PDH_HCOUNTER>,
    gpu_adapter_mem_wild: Option<PDH_HCOUNTER>,
    gpu_proc_mem_wild: Option<PDH_HCOUNTER>,
    last_collect: Option<Instant>,
    last_collect_ft_100ns: u64,
    primed: bool,
    array_scratch: Vec<u64>,
}

// SAFETY: Windows PDH `PDH_HQUERY` and child `PDH_HCOUNTER` handles are process-global heap handles
// without thread-local affinity; Microsoft documents them as safe for cross-thread access when
// calls on a given query handle are externally serialized, which `&mut self` guarantees.
unsafe impl Send for PdhSampler {}

impl std::fmt::Debug for PdhSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PdhSampler")
            .field("primed", &self.primed)
            .finish_non_exhaustive()
    }
}

impl Drop for PdhSampler {
    fn drop(&mut self) {
        if !self.query.is_invalid() {
            // SAFETY: `self.query` is exclusively owned and closed once here (which also frees all child counters).
            unsafe {
                let _ = PdhCloseQuery(self.query);
            }
            self.query = PDH_HQUERY::default();
        }
    }
}

impl PdhSampler {
    /// Opens a PDH query using English counter names and records an initial baseline sample.
    ///
    /// Returns `None` if zero counters could be registered so the caller retries later instead of pinning a dead query.
    pub(crate) fn try_new() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        // SAFETY: `query` is valid out-pointer storage for `PdhOpenQueryW`.
        if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &raw mut query) } != 0 || query.is_invalid() {
            return None;
        }

        let host_cpu_idle =
            add_pdh_counter(query, w!(r"\Processor Information(_Total)\% Idle Time"));
        let proc_queue = add_pdh_counter(query, w!(r"\System\Processor Queue Length"));
        let pages_out = add_pdh_counter(query, w!(r"\Memory\Pages Output/sec"));
        let disk_read_bps =
            add_pdh_counter(query, w!(r"\PhysicalDisk(_Total)\Disk Read Bytes/sec"));
        let disk_write_bps =
            add_pdh_counter(query, w!(r"\PhysicalDisk(_Total)\Disk Write Bytes/sec"));
        let disk_idle_wild = add_pdh_counter(query, w!(r"\PhysicalDisk(*)\% Idle Time"));
        let disk_sec_transfer =
            add_pdh_counter(query, w!(r"\PhysicalDisk(_Total)\Avg. Disk sec/Transfer"));
        let gpu_engine_wild = add_pdh_counter(query, w!(r"\GPU Engine(*)\Utilization Percentage"));
        let gpu_adapter_mem_wild =
            add_pdh_counter(query, w!(r"\GPU Adapter Memory(*)\Dedicated Usage"));
        let gpu_proc_mem_wild =
            add_pdh_counter(query, w!(r"\GPU Process Memory(*)\Dedicated Usage"));

        let any_registered = host_cpu_idle.is_some()
            || proc_queue.is_some()
            || pages_out.is_some()
            || disk_read_bps.is_some()
            || disk_write_bps.is_some()
            || disk_idle_wild.is_some()
            || disk_sec_transfer.is_some()
            || gpu_engine_wild.is_some()
            || gpu_adapter_mem_wild.is_some()
            || gpu_proc_mem_wild.is_some();
        if !any_registered {
            // SAFETY: Close empty query immediately instead of retaining a dead handle.
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            return None;
        }

        let baseline_ft = current_filetime_100ns();
        // SAFETY: Baseline collect primes delta/rate counters; `sample()` waits `>= 10ms` before formatting rates.
        let baseline_ok = unsafe { PdhCollectQueryData(query) } == 0;

        Some(Self {
            query,
            host_cpu_idle,
            proc_queue,
            pages_out,
            disk_read_bps,
            disk_write_bps,
            disk_idle_wild,
            disk_sec_transfer,
            gpu_engine_wild,
            gpu_adapter_mem_wild,
            gpu_proc_mem_wild,
            last_collect: baseline_ok.then(Instant::now),
            last_collect_ft_100ns: if baseline_ok { baseline_ft } else { 0 },
            primed: false,
            array_scratch: Vec::new(),
        })
    }

    fn sample_gpu_vram_maps(&mut self) -> (HashMap<u64, u64>, HashMap<(u32, u64), u64>) {
        let mut gpu_adapter_vram_by_luid: HashMap<u64, u64> = HashMap::new();
        if let Some(counter) = self.gpu_adapter_mem_wild {
            read_pdh_array(counter, &mut self.array_scratch, |name, val| {
                if val.is_finite()
                    && val > 0.0
                    && let Some(luid) = parse_windows_pdh_gpu_adapter_mem_instance(name)
                {
                    let bytes = safe_f64_to_u64(val);
                    let entry = gpu_adapter_vram_by_luid.entry(luid).or_insert(0);
                    *entry = entry.saturating_add(bytes);
                }
            });
        }

        let mut gpu_vram_by_pid_luid: HashMap<(u32, u64), u64> = HashMap::new();
        if let Some(counter) = self.gpu_proc_mem_wild {
            read_pdh_array(counter, &mut self.array_scratch, |name, val| {
                if val.is_finite()
                    && val > 0.0
                    && let Some((pid, luid)) = parse_windows_pdh_gpu_mem_instance(name)
                    && pid > 4
                {
                    let bytes = safe_f64_to_u64(val);
                    let entry = gpu_vram_by_pid_luid.entry((pid, luid)).or_insert(0);
                    *entry = entry.saturating_add(bytes);
                }
            });
        }
        (gpu_adapter_vram_by_luid, gpu_vram_by_pid_luid)
    }

    /// Collects and formats current PDH counters, returning `None` when `PdhCollectQueryData` fails.
    pub(crate) fn sample(&mut self) -> Option<WindowsPdhSample> {
        let now = Instant::now();
        let too_soon_after_baseline = !self.primed
            && self
                .last_collect
                .is_some_and(|prev| now.saturating_duration_since(prev) < PDH_MIN_RATE_ELAPSED);
        if too_soon_after_baseline {
            // Instantaneous gauges belong to the baseline collect timestamp captured before that collect.
            let run_queue_len = self
                .proc_queue
                .and_then(read_pdh_scalar)
                .map_or(0, |v| safe_f64_to_u32(v.round()));
            let (gpu_adapter_vram_by_luid, gpu_vram_by_pid_luid) = self.sample_gpu_vram_maps();
            return Some(WindowsPdhSample {
                collected_ft_100ns: self.last_collect_ft_100ns,
                run_queue_len,
                gpu_adapter_vram_by_luid,
                gpu_vram_by_pid_luid,
                ..WindowsPdhSample::default()
            });
        }

        let pre_collect_ft = current_filetime_100ns();
        // SAFETY: `self.query` is an open, exclusively owned `PDH_HQUERY`.
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return None;
        }
        let had_baseline = self.last_collect.is_some();
        self.last_collect = Some(Instant::now());
        self.last_collect_ft_100ns = pre_collect_ft;
        if had_baseline {
            self.primed = true;
        }

        let run_queue_len = self
            .proc_queue
            .and_then(read_pdh_scalar)
            .map_or(0, |v| safe_f64_to_u32(v.round()));
        let (gpu_adapter_vram_by_luid, gpu_vram_by_pid_luid) = self.sample_gpu_vram_maps();

        if !self.primed {
            return Some(WindowsPdhSample {
                collected_ft_100ns: pre_collect_ft,
                run_queue_len,
                gpu_adapter_vram_by_luid,
                gpu_vram_by_pid_luid,
                ..WindowsPdhSample::default()
            });
        }

        let host_cpu_pct = self
            .host_cpu_idle
            .and_then(read_pdh_scalar)
            .filter(|v| v.is_finite())
            .map(|idle| Percent::new((100.0 - idle).clamp(0.0, 100.0) as f32));
        let pages_out_per_sec = self
            .pages_out
            .and_then(read_pdh_scalar)
            .filter(|v| v.is_finite() && *v >= 0.0);
        let disk_read_bps = self
            .disk_read_bps
            .and_then(read_pdh_scalar)
            .map_or(0, safe_f64_to_u64);
        let disk_write_bps = self
            .disk_write_bps
            .and_then(read_pdh_scalar)
            .map_or(0, safe_f64_to_u64);
        let disk_await_ms = self
            .disk_sec_transfer
            .and_then(read_pdh_scalar)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map_or(0.0, |secs| (secs * 1_000.0).min(60_000.0) as f32);

        let mut disk_idle_samples: Vec<(String, f64)> = Vec::new();
        if let Some(counter) = self.disk_idle_wild {
            read_pdh_array(counter, &mut self.array_scratch, |name, val| {
                disk_idle_samples.push((name.to_owned(), val));
            });
        }
        let disk_idle_refs: Vec<(&str, f64)> = disk_idle_samples
            .iter()
            .map(|(n, v)| (n.as_str(), *v))
            .collect();
        let disk_busy_pct = aggregate_windows_disk_busy(&disk_idle_refs);

        let mut engine_samples: Vec<(PdhGpuEngineInstance, f64)> = Vec::new();
        if let Some(counter) = self.gpu_engine_wild {
            read_pdh_array(counter, &mut self.array_scratch, |name, val| {
                if let Some(inst) = parse_windows_pdh_gpu_engine_instance(name) {
                    engine_samples.push((inst, val));
                }
            });
        }
        let gpu_busy_by_luid = aggregate_windows_gpu_engine_busy(&engine_samples);

        Some(WindowsPdhSample {
            collected_ft_100ns: pre_collect_ft,
            host_cpu_pct,
            run_queue_len,
            pages_out_per_sec,
            disk_read_bps,
            disk_write_bps,
            disk_busy_pct,
            disk_await_ms,
            gpu_busy_by_luid,
            gpu_adapter_vram_by_luid,
            gpu_vram_by_pid_luid,
        })
    }
}

fn add_pdh_counter(query: PDH_HQUERY, path: PCWSTR) -> Option<PDH_HCOUNTER> {
    let mut counter = PDH_HCOUNTER::default();
    // SAFETY: `query` is valid and `path` is a static NUL-terminated UTF-16 English counter path.
    let status = unsafe { PdhAddEnglishCounterW(query, path, 0, &raw mut counter) };
    (status == 0 && !counter.is_invalid()).then_some(counter)
}

fn read_pdh_scalar(counter: PDH_HCOUNTER) -> Option<f64> {
    let mut val = PDH_FMT_COUNTERVALUE::default();
    // SAFETY: `counter` belongs to the active `PDH_HQUERY` and `val` is valid stack storage.
    let status = unsafe {
        PdhGetFormattedCounterValue(counter, PDH_FMT_DOUBLE_NOCAP100, None, &raw mut val)
    };
    if status != 0 {
        return None;
    }
    if val.CStatus != PDH_CSTATUS_VALID_DATA && val.CStatus != PDH_CSTATUS_NEW_DATA {
        return None;
    }
    // SAFETY: `PDH_FMT_DOUBLE` selects the `doubleValue` union variant on success.
    Some(unsafe { val.Anonymous.doubleValue })
}

fn probe_pdh_array_bytes(counter: PDH_HCOUNTER) -> Option<usize> {
    let mut buf_size = 0_u32;
    let mut item_count = 0_u32;
    // SAFETY: Zero-buffer call queries required byte size for the formatted wildcard counter array.
    let status = unsafe {
        PdhGetFormattedCounterArrayW(
            counter,
            PDH_FMT_DOUBLE_NOCAP100,
            &raw mut buf_size,
            &raw mut item_count,
            None,
        )
    };
    if status != PDH_MORE_DATA && status != ERROR_MORE_DATA.0 {
        return None;
    }
    let needed = usize::try_from(buf_size).ok()?;
    (needed > 0 && needed <= MAX_PDH_ARRAY_BYTES).then_some(needed)
}

fn read_pdh_array(
    counter: PDH_HCOUNTER,
    scratch: &mut Vec<u64>,
    mut on_item: impl FnMut(&str, f64),
) {
    let Some(mut needed) = probe_pdh_array_bytes(counter) else {
        return;
    };
    let mut actual_size = 0_u32;
    let mut item_count = 0_u32;
    let mut succeeded = false;

    for _ in 0..3 {
        let words = needed.div_ceil(8);
        if scratch.len() < words {
            scratch.resize(words, 0);
        }
        let alloc_bytes = scratch.len().saturating_mul(8);
        let Ok(cap_u32) = u32::try_from(alloc_bytes) else {
            return;
        };
        actual_size = cap_u32;
        item_count = 0;
        // SAFETY: `scratch` is 8-byte aligned writable storage of size `actual_size` for `PDH_FMT_COUNTERVALUE_ITEM_W` items plus trailing UTF-16 names.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE_NOCAP100,
                &raw mut actual_size,
                &raw mut item_count,
                Some(scratch.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>()),
            )
        };
        if status == 0 {
            succeeded = true;
            break;
        }
        if status != PDH_MORE_DATA && status != ERROR_MORE_DATA.0 {
            return;
        }
        // Re-probe with a zero-sized buffer and clamp optional 4 KiB headroom separately from the cap.
        let Some(reprobed) = probe_pdh_array_bytes(counter) else {
            return;
        };
        let with_headroom = alloc_bytes.saturating_add(4096).min(MAX_PDH_ARRAY_BYTES);
        needed = reprobed.max(with_headroom);
        if needed <= alloc_bytes || needed > MAX_PDH_ARRAY_BYTES {
            return;
        }
    }
    if !succeeded {
        return;
    }

    let alloc_bytes = scratch.len().saturating_mul(8);
    let valid_bytes = usize::try_from(actual_size).unwrap_or(0);
    if valid_bytes == 0 || valid_bytes > alloc_bytes {
        return;
    }
    let item_size = mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    let count = usize::try_from(item_count).unwrap_or(0);
    let Some(items_bytes) = count.checked_mul(item_size) else {
        return;
    };
    if items_bytes > valid_bytes {
        return;
    }
    let base_ptr = scratch.as_ptr().cast::<u8>();
    let buf_start = base_ptr as usize;
    let items_end = buf_start.saturating_add(items_bytes);
    let buf_end = buf_start.saturating_add(valid_bytes);

    // SAFETY: `PdhGetFormattedCounterArrayW` populated `count` valid items occupying `items_bytes <= valid_bytes` at the head of `scratch`.
    let items = unsafe {
        std::slice::from_raw_parts(
            scratch.as_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>(),
            count,
        )
    };
    for item in items {
        let status = item.FmtValue.CStatus;
        if status != PDH_CSTATUS_VALID_DATA && status != PDH_CSTATUS_NEW_DATA {
            continue;
        }
        let Some(name) =
            decode_bounded_pdh_name(item.szName, base_ptr, buf_start, items_end, buf_end)
        else {
            continue;
        };
        // SAFETY: `PDH_FMT_DOUBLE` selects the `doubleValue` union variant.
        let val = unsafe { item.FmtValue.Anonymous.doubleValue };
        on_item(&name, val);
    }
}

fn decode_bounded_pdh_name(
    ptr: PWSTR,
    base_ptr: *const u8,
    buf_start: usize,
    items_end: usize,
    buf_end: usize,
) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let addr = ptr.0 as usize;
    // Instance strings must reside strictly after the item header array and inside `valid_bytes`.
    if addr < items_end || addr >= buf_end {
        return None;
    }
    let rel = addr.saturating_sub(buf_start);
    let max_bytes = buf_end
        .saturating_sub(addr)
        .min(PDH_MAX_INSTANCE_NAME_WCHARS.saturating_mul(2))
        & !1;
    if max_bytes < 2 {
        return None;
    }
    // SAFETY: `rel..rel + max_bytes` lies strictly inside `[items_end, buf_end]`.
    let raw = unsafe { std::slice::from_raw_parts(base_ptr.add(rel), max_bytes) };
    let mut utf16 = Vec::new();
    let mut found_nul = false;
    for &pair in raw.as_chunks::<2>().0 {
        let w = u16::from_le_bytes(pair);
        if w == 0 {
            found_nul = true;
            break;
        }
        utf16.push(w);
    }
    found_nul.then(|| String::from_utf16_lossy(&utf16))
}

fn safe_f64_to_u64(v: f64) -> u64 {
    if !v.is_finite() || v <= 0.0 {
        0
    } else if v >= u64::MAX as f64 {
        u64::MAX
    } else {
        v as u64
    }
}

fn safe_f64_to_u32(v: f64) -> u32 {
    if !v.is_finite() || v <= 0.0 {
        0
    } else if v >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        v as u32
    }
}

// --- Intel PresentMon API v2 non-blocking single-owner worker ---

const PM_STATUS_SUCCESS: u32 = 0;
const PM_STATUS_BAD_HANDLE: u32 = 3;
const PM_STATUS_SERVICE_ERROR: u32 = 4;
const PM_STATUS_ALREADY_TRACKING_PROCESS: u32 = 7;
const PM_STATUS_INSUFFICIENT_BUFFER: u32 = 11;
const PM_STATUS_PIPE_ERROR: u32 = 12;
const PM_STATUS_SESSION_NOT_OPEN: u32 = 13;

const PM_METRIC_CPU_FRAME_TIME: u32 = 8;
const PM_METRIC_DISPLAYED_FPS: u32 = 11;
const PM_METRIC_PRESENTED_FPS: u32 = 12;
const PM_METRIC_GPU_BUSY: u32 = 14;
const PM_METRIC_PRESENT_START_QPC: u32 = 77;
const PM_STAT_NONE: u32 = 0;
const PM_STAT_AVG: u32 = 1;
const PM_STAT_PERCENTILE_99: u32 = 2;
const PM_STAT_PERCENTILE_01: u32 = 5;

const INITIAL_PM_SWAP_CHAINS: usize = 8;
const MAX_PM_SWAP_CHAINS: usize = 32;
const PM_FRAME_DRAIN_BATCH: usize = 512;
const PM_FRAME_DRAIN_MAX_BATCHES: usize = 64;

/// Require `PresentMon` API `3.3+` (`v2.5.0+` / `v2.6.x+`), which introduced real multi-swapchain
/// 16-byte-strided blobs and fixed legacy `v2.3.1–v2.4.1` `ConcreteMiddleware` swap-chain bugs.
const PM_EXPECTED_API_MAJOR: u16 = 3;
const PM_MIN_API_MINOR: u16 = 3;
const PM_QUERY_ELEM_COUNT: usize = 6;

/// Process-wide ownership gate serializing all access to `PresentMonAPI2.dll`'s unsynchronized global `handleMap_`.
static PRESENTMON_DLL_BUSY: AtomicBool = AtomicBool::new(false);

struct PresentMonDllLease;

impl PresentMonDllLease {
    fn try_acquire() -> Option<Self> {
        PRESENTMON_DLL_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for PresentMonDllLease {
    fn drop(&mut self) {
        PRESENTMON_DLL_BUSY.store(false, Ordering::Release);
    }
}

/// 16-byte aligned byte buffer satisfying native `double&` and 16-byte blob array alignment in `PresentMonAPI2.dll`.
struct AlignedBlob {
    words: Vec<u128>,
    byte_len: usize,
}

impl AlignedBlob {
    fn with_bytes(byte_len: usize) -> Self {
        Self {
            words: vec![0_u128; byte_len.div_ceil(mem::size_of::<u128>())],
            byte_len,
        }
    }

    fn resize_bytes(&mut self, byte_len: usize) {
        self.words
            .resize(byte_len.div_ceil(mem::size_of::<u128>()), 0);
        self.byte_len = byte_len;
    }

    fn zero(&mut self) {
        self.words.fill(0);
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.words.as_mut_ptr().cast::<u8>()
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `u128` has no padding bytes, `self.byte_len <= self.words.len() * 16`, and byte slices require alignment 1.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.byte_len) }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PmVersion {
    major: u16,
    minor: u16,
    patch: u16,
    tag: [u8; 22],
    hash: [u8; 8],
    config: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PmQueryElement {
    metric: u32,
    stat: u32,
    device_id: u32,
    array_index: u32,
    data_offset: u64,
    data_size: u64,
}

type PmGetApiVersionFn = unsafe extern "C" fn(*mut PmVersion) -> u32;
type PmOpenSessionFn = unsafe extern "C" fn(*mut *mut c_void) -> u32;
type PmCloseSessionFn = unsafe extern "C" fn(*mut c_void) -> u32;
type PmStartTrackingFn = unsafe extern "C" fn(*mut c_void, u32) -> u32;
type PmStopTrackingFn = unsafe extern "C" fn(*mut c_void, u32) -> u32;
type PmRegisterDynamicQueryFn =
    unsafe extern "C" fn(*mut c_void, *mut *mut c_void, *mut PmQueryElement, u64, f64, f64) -> u32;
type PmFreeDynamicQueryFn = unsafe extern "C" fn(*mut c_void) -> u32;
type PmPollDynamicQueryFn = unsafe extern "C" fn(*mut c_void, u32, *mut u8, *mut u32) -> u32;
type PmRegisterFrameQueryFn =
    unsafe extern "C" fn(*mut c_void, *mut *mut c_void, *mut PmQueryElement, u64, *mut u32) -> u32;
type PmConsumeFramesFn = unsafe extern "C" fn(*mut c_void, u32, *mut u8, *mut u32) -> u32;
type PmFreeFrameQueryFn = unsafe extern "C" fn(*mut c_void) -> u32;

/// Outcome of non-blocking `PresentMon` polling.
#[derive(Debug)]
pub(crate) enum PresentMonPollOutcome {
    Sample(FrameMetrics),
    NoData,
    /// `PresentMon` DLLs are missing or initial session setup failed before ever becoming ready.
    Unavailable(Arc<AtomicBool>),
    /// A previously running session failed or timed out; carries the worker's `exited` flag so retries quarantine stuck threads.
    SessionBroken(Arc<AtomicBool>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PmTarget {
    pid: u32,
    creation_100ns: u64,
    target_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PmPhase {
    Starting,
    Ready,
    Unavailable,
    Broken,
}

struct PmSharedState {
    phase: PmPhase,
    started_at: Instant,
    desired_target: Option<PmTarget>,
    req_seq: u64,
    done_seq: u64,
    inflight_since: Option<Instant>,
    latest_target: Option<(u32, u64)>,
    latest_sample: Option<(Instant, FrameMetrics)>,
    shutdown: bool,
}

struct PresentMonShared {
    state: Mutex<PmSharedState>,
    wake: Condvar,
    exited: Arc<AtomicBool>,
}

/// Non-blocking `Send` handle to a dedicated single-owner thread holding the native `PresentMon` v2 session.
///
/// Neither startup, polling, target clearing, nor `Drop` ever blocks indefinitely on native DLL calls.
pub(crate) struct PresentMonSampler {
    shared: Arc<PresentMonShared>,
}

impl std::fmt::Debug for PresentMonSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresentMonSampler").finish_non_exhaustive()
    }
}

impl Drop for PresentMonSampler {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.shared.state.lock() {
            guard.shutdown = true;
            guard.desired_target = None;
        }
        self.shared.wake.notify_all();
    }
}

impl PresentMonSampler {
    /// Spawns a non-blocking single-owner `PresentMon` worker while holding the process-wide
    /// `PresentMonDllLease`; returns `None` immediately if another worker still owns or is tearing down the DLL.
    pub(crate) fn try_spawn() -> Option<Self> {
        let dll_lease = PresentMonDllLease::try_acquire()?;
        let exited = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(PresentMonShared {
            state: Mutex::new(PmSharedState {
                phase: PmPhase::Starting,
                started_at: Instant::now(),
                desired_target: None,
                req_seq: 0,
                done_seq: 0,
                inflight_since: None,
                latest_target: None,
                latest_sample: None,
                shutdown: false,
            }),
            wake: Condvar::new(),
            exited: Arc::clone(&exited),
        });
        let worker_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name(String::from("baro-presentmon"))
            .spawn(move || presentmon_worker_loop(&worker_shared, dll_lease))
            .ok()?;

        Some(Self { shared })
    }

    /// Signals the worker to stop tracking any previously tracked PID without blocking.
    pub(crate) fn clear_target(&mut self) {
        if let Ok(mut guard) = self.shared.state.lock()
            && guard.desired_target.is_some()
        {
            guard.desired_target = None;
            guard.latest_target = None;
            guard.latest_sample = None;
            guard.req_seq = guard.req_seq.saturating_add(1);
            self.shared.wake.notify_one();
        }
    }

    /// Requests a poll for `(target_pid, creation_100ns)` with a strict short wait budget and hang quarantine.
    pub(crate) fn sample(
        &mut self,
        target_pid: u32,
        creation_100ns: u64,
        target_name: &str,
    ) -> PresentMonPollOutcome {
        let now = Instant::now();
        let Ok(mut guard) = self.shared.state.lock() else {
            return PresentMonPollOutcome::SessionBroken(Arc::clone(&self.shared.exited));
        };

        match guard.phase {
            PmPhase::Unavailable => {
                return PresentMonPollOutcome::Unavailable(Arc::clone(&self.shared.exited));
            }
            PmPhase::Broken => {
                return PresentMonPollOutcome::SessionBroken(Arc::clone(&self.shared.exited));
            }
            PmPhase::Starting => {
                if now.saturating_duration_since(guard.started_at) >= PM_STARTUP_TIMEOUT {
                    guard.shutdown = true;
                    guard.phase = PmPhase::Unavailable;
                    self.shared.wake.notify_all();
                    return PresentMonPollOutcome::Unavailable(Arc::clone(&self.shared.exited));
                }
                guard.desired_target = Some(PmTarget {
                    pid: target_pid,
                    creation_100ns,
                    target_name: target_name.to_owned(),
                });
                return PresentMonPollOutcome::NoData;
            }
            PmPhase::Ready => {}
        }

        if let Some(inflight) = guard.inflight_since
            && now.saturating_duration_since(inflight) >= PM_INFLIGHT_TIMEOUT
        {
            guard.shutdown = true;
            guard.phase = PmPhase::Broken;
            self.shared.wake.notify_all();
            return PresentMonPollOutcome::SessionBroken(Arc::clone(&self.shared.exited));
        }

        let target = PmTarget {
            pid: target_pid,
            creation_100ns,
            target_name: target_name.to_owned(),
        };
        if guard.latest_target != Some((target_pid, creation_100ns)) {
            guard.latest_target = None;
            guard.latest_sample = None;
        }
        guard.desired_target = Some(target);
        guard.req_seq = guard.req_seq.saturating_add(1);
        let want_seq = guard.req_seq;
        self.shared.wake.notify_one();

        let deadline = now + PM_SYNC_WAIT_BUDGET;
        while guard.done_seq < want_seq && guard.phase == PmPhase::Ready {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let Ok((next_guard, wait_res)) = self.shared.wake.wait_timeout(guard, rem) else {
                return PresentMonPollOutcome::SessionBroken(Arc::clone(&self.shared.exited));
            };
            guard = next_guard;
            if wait_res.timed_out() {
                break;
            }
        }

        if guard.phase == PmPhase::Unavailable {
            return PresentMonPollOutcome::Unavailable(Arc::clone(&self.shared.exited));
        }
        if guard.phase == PmPhase::Broken {
            return PresentMonPollOutcome::SessionBroken(Arc::clone(&self.shared.exited));
        }
        if guard.latest_target == Some((target_pid, creation_100ns))
            && let Some((ts, ref fm)) = guard.latest_sample
            && Instant::now().saturating_duration_since(ts) <= PM_RESULT_MAX_AGE
        {
            return PresentMonPollOutcome::Sample(fm.clone());
        }
        PresentMonPollOutcome::NoData
    }
}

fn presentmon_worker_loop(shared: &Arc<PresentMonShared>, dll_lease: PresentMonDllLease) {
    struct ExitMark(Arc<AtomicBool>);
    impl Drop for ExitMark {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    // Strict reverse-drop ordering: `inner` drops first (full native DLL teardown), then `_dll_lease`
    // releases `PRESENTMON_DLL_BUSY`, then `_exit_mark` sets `exited = true`.
    let _exit_mark = ExitMark(Arc::clone(&shared.exited));
    let _dll_lease = dll_lease;

    let candidates = trusted_presentmon_dll_paths();
    let Some(mut inner) = (!candidates.is_empty())
        .then(|| PresentMonInner::try_open_any(&candidates))
        .flatten()
    else {
        if let Ok(mut guard) = shared.state.lock() {
            guard.phase = PmPhase::Unavailable;
        }
        shared.wake.notify_all();
        return;
    };

    // Release the state mutex before dropping `inner` on shutdown so `PresentMonSampler::drop`
    // can never block waiting on native teardown.
    let shutdown_requested = if let Ok(mut guard) = shared.state.lock() {
        if guard.shutdown {
            true
        } else {
            guard.phase = PmPhase::Ready;
            false
        }
    } else {
        true
    };
    if shutdown_requested {
        drop(inner);
        return;
    }
    shared.wake.notify_all();

    let mut handled_seq = 0_u64;
    loop {
        let (target, seq) = {
            let Ok(mut guard) = shared.state.lock() else {
                break;
            };
            while !guard.shutdown && guard.req_seq == handled_seq {
                let Ok(next) = shared.wake.wait(guard) else {
                    return;
                };
                guard = next;
            }
            if guard.shutdown {
                break;
            }
            guard.inflight_since = Some(Instant::now());
            (guard.desired_target.clone(), guard.req_seq)
        };

        let result = if let Some(ref t) = target {
            inner.sample(t.pid, t.creation_100ns, &t.target_name)
        } else {
            inner.clear_target();
            InnerPoll::NoData
        };

        let broken = matches!(result, InnerPoll::SessionBroken);
        {
            let Ok(mut guard) = shared.state.lock() else {
                break;
            };
            guard.inflight_since = None;
            guard.done_seq = seq;
            handled_seq = seq;
            match result {
                InnerPoll::Sample {
                    metrics,
                    observed_at,
                } => {
                    if let Some(t) = target
                        && guard.desired_target.as_ref() == Some(&t)
                    {
                        guard.latest_target = Some((t.pid, t.creation_100ns));
                        guard.latest_sample = Some((observed_at, metrics));
                    }
                }
                InnerPoll::NoData => {
                    guard.latest_target = None;
                    guard.latest_sample = None;
                }
                InnerPoll::SessionBroken => {
                    guard.phase = PmPhase::Broken;
                }
            }
        }
        shared.wake.notify_all();
        if broken {
            break;
        }
    }
    drop(inner);
}

enum InnerPoll {
    Sample {
        metrics: FrameMetrics,
        observed_at: Instant,
    },
    NoData,
    SessionBroken,
}

struct PresentMonApi {
    get_version: PmGetApiVersionFn,
    open: PmOpenSessionFn,
    close: PmCloseSessionFn,
    start: PmStartTrackingFn,
    stop: PmStopTrackingFn,
    reg_dyn: PmRegisterDynamicQueryFn,
    free_dyn: PmFreeDynamicQueryFn,
    poll_dyn: PmPollDynamicQueryFn,
    reg_frame: PmRegisterFrameQueryFn,
    consume_frames: PmConsumeFramesFn,
    free_frame: PmFreeFrameQueryFn,
}

struct PresentMonInner {
    session: *mut c_void,
    query: *mut c_void,
    frame_query: *mut c_void,
    frame_blob_size: usize,
    frame_qpc_offset: usize,
    qpc_freq: u64,
    tracked: Option<(u32, u64)>,
    newest_frame_qpc: Option<u64>,
    /// Earliest QPC timestamp allowed inside the dynamic query's `[now - 2 s, now - 1 s]` window
    /// after a rendering pause so pre-pause frames can never repopulate the query cache.
    min_window_qpc: u64,
    stride: usize,
    offsets: [usize; PM_QUERY_ELEM_COUNT],
    chain_cap: usize,
    blob: AlignedBlob,
    frame_blob: AlignedBlob,
    api: PresentMonApi,
    // Keep DLL loaded until after `Drop` stops tracking, frees queries, and closes session.
    _lib: Library,
}

impl Drop for PresentMonInner {
    fn drop(&mut self) {
        self.clear_target();
        if !self.frame_query.is_null() {
            // SAFETY: `self.frame_query` was registered on `self.session` on this same owner thread.
            unsafe {
                let _ = (self.api.free_frame)(self.frame_query);
            }
            self.frame_query = ptr::null_mut();
        }
        if !self.session.is_null() {
            // SAFETY: `self.session` was opened by `pmOpenSession` on this same thread and is closed before `_lib` drops.
            unsafe {
                let _ = (self.api.close)(self.session);
            }
            self.session = ptr::null_mut();
        }
    }
}

impl PresentMonInner {
    fn try_open_any(candidates: &[PathBuf]) -> Option<Self> {
        for path in candidates {
            if let Some(inner) = Self::try_open_one(path) {
                return Some(inner);
            }
        }
        None
    }

    fn try_open_one(path: &Path) -> Option<Self> {
        let qpc_freq = query_qpc_frequency()?;
        let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR.0 | LOAD_LIBRARY_SEARCH_SYSTEM32.0;
        // SAFETY: `path` is canonicalized beneath an admin-protected OS-known root, and `flags`
        // restricts dependency resolution strictly to the DLL's own directory and `System32`.
        let lib = unsafe { Library::load_with_flags(path, flags) }.ok()?;
        let api = resolve_presentmon_api(&lib)?;

        // Require PresentMon API `3.3+` (v2.5.0+ / v2.6.x+) for proper multi-swapchain blob striding.
        let mut version = PmVersion {
            major: 0,
            minor: 0,
            patch: 0,
            tag: [0; 22],
            hash: [0; 8],
            config: [0; 4],
        };
        // SAFETY: `version` matches Intel `PM_VERSION` in `PresentMonAPI.h` v3.x.
        if unsafe { (api.get_version)(&raw mut version) } != PM_STATUS_SUCCESS
            || version.major != PM_EXPECTED_API_MAJOR
            || version.minor < PM_MIN_API_MINOR
        {
            return None;
        }

        let mut session: *mut c_void = ptr::null_mut();
        // SAFETY: `session` is valid out-pointer storage for `pmOpenSession`.
        if unsafe { (api.open)(&raw mut session) } != PM_STATUS_SUCCESS || session.is_null() {
            return None;
        }

        let Some((frame_query, frame_blob_size, frame_qpc_offset)) =
            register_pm_frame_query(&api, session)
        else {
            // SAFETY: Close opened `session` before returning `None`.
            unsafe {
                let _ = (api.close)(session);
            }
            return None;
        };

        let Ok((query, stride, offsets)) = register_pm_query(&api, session) else {
            // SAFETY: Free `frame_query` and close opened `session` before returning `None`.
            unsafe {
                let _ = (api.free_frame)(frame_query);
                let _ = (api.close)(session);
            }
            return None;
        };

        let chain_cap = INITIAL_PM_SWAP_CHAINS;
        Some(Self {
            session,
            query,
            frame_query,
            frame_blob_size,
            frame_qpc_offset,
            qpc_freq,
            tracked: None,
            newest_frame_qpc: None,
            min_window_qpc: 0,
            stride,
            offsets,
            chain_cap,
            blob: AlignedBlob::with_bytes(stride.saturating_mul(chain_cap)),
            frame_blob: AlignedBlob::with_bytes(
                frame_blob_size.saturating_mul(PM_FRAME_DRAIN_BATCH),
            ),
            api,
            _lib: lib,
        })
    }

    fn free_query(&mut self) {
        if !self.query.is_null() {
            // SAFETY: `self.query` was registered on `self.session` on this same owner thread.
            unsafe {
                let _ = (self.api.free_dyn)(self.query);
            }
            self.query = ptr::null_mut();
        }
    }

    fn clear_target(&mut self) {
        if let Some((prev_pid, _)) = self.tracked.take() {
            // SAFETY: `self.session` is valid on this owner thread and `prev_pid` was tracked via `pmStartTrackingProcess`.
            unsafe {
                let _ = (self.api.stop)(self.session, prev_pid);
            }
        }
        self.newest_frame_qpc = None;
        self.min_window_qpc = 0;
        // Free the dynamic query when clearing/switching targets so PresentMon's internal per-query
        // frame metric cache can never leak the previous window's FPS into a new foreground target.
        self.free_query();
    }

    fn drain_new_frames(&mut self, target_pid: u32) -> Result<(), u32> {
        let batch_cap = u32::try_from(PM_FRAME_DRAIN_BATCH).unwrap_or(512);
        for _ in 0..PM_FRAME_DRAIN_MAX_BATCHES {
            let mut count = batch_cap;
            // SAFETY: `self.frame_blob` is 16-byte aligned and sized for `batch_cap` frame blobs.
            let st = unsafe {
                (self.api.consume_frames)(
                    self.frame_query,
                    target_pid,
                    self.frame_blob.as_mut_ptr(),
                    &raw mut count,
                )
            };
            if is_pm_session_broken(st) {
                return Err(st);
            }
            if st != PM_STATUS_SUCCESS || count == 0 {
                break;
            }
            let n = usize::try_from(count)
                .unwrap_or(0)
                .min(PM_FRAME_DRAIN_BATCH);
            let bytes = self.frame_blob.as_bytes();
            let mut saw_window_gap = false;
            for i in 0..n {
                let off = i
                    .saturating_mul(self.frame_blob_size)
                    .saturating_add(self.frame_qpc_offset);
                if let Some(qpc) = read_u64_ne(bytes, off)
                    && qpc > 0
                {
                    if let Some(prev) = self.newest_frame_qpc {
                        // A gap exceeding the 1.0 s dynamic query window means a pause occurred;
                        // advance `min_window_qpc` to the post-pause resume frame and wipe the
                        // query cache so pre-pause frames can never populate the rebuilt query.
                        if qpc.saturating_sub(prev) > self.qpc_freq {
                            saw_window_gap = true;
                            self.min_window_qpc = self.min_window_qpc.max(qpc);
                        }
                        self.newest_frame_qpc = Some(prev.max(qpc));
                    } else {
                        self.newest_frame_qpc = Some(qpc);
                    }
                }
            }
            if saw_window_gap {
                self.free_query();
            }
            if count < batch_cap {
                break;
            }
        }
        Ok(())
    }

    fn ensure_query(&mut self) -> Result<(), InnerPoll> {
        if !self.query.is_null() {
            return Ok(());
        }
        match register_pm_query(&self.api, self.session) {
            Ok((query, stride, offsets)) => {
                self.query = query;
                self.stride = stride;
                self.offsets = offsets;
                self.blob
                    .resize_bytes(stride.saturating_mul(self.chain_cap));
                Ok(())
            }
            Err(st) if is_pm_session_broken(st) => Err(InnerPoll::SessionBroken),
            Err(_) => Err(InnerPoll::NoData),
        }
    }

    fn ensure_target(&mut self, target_pid: u32, creation_100ns: u64) -> Result<(), InnerPoll> {
        if self.tracked == Some((target_pid, creation_100ns)) {
            return Ok(());
        }
        self.clear_target();
        // SAFETY: `self.session` is live on this owner thread.
        let st = unsafe { (self.api.start)(self.session, target_pid) };
        if is_pm_session_broken(st) {
            return Err(InnerPoll::SessionBroken);
        }
        if st != PM_STATUS_SUCCESS && st != PM_STATUS_ALREADY_TRACKING_PROCESS {
            return Err(InnerPoll::NoData);
        }
        self.tracked = Some((target_pid, creation_100ns));
        Ok(())
    }

    fn poll_dynamic_chains(&mut self, target_pid: u32) -> Result<usize, InnerPoll> {
        for _ in 0..3 {
            // Zero every 16-byte-aligned slot before polling so untouched trailing slots stay empty.
            self.blob.zero();
            let mut num_swap_chains = u32::try_from(self.chain_cap).unwrap_or(8);
            // SAFETY: `self.blob` is 16-byte aligned with exact size `self.stride * self.chain_cap`.
            let status = unsafe {
                (self.api.poll_dyn)(
                    self.query,
                    target_pid,
                    self.blob.as_mut_ptr(),
                    &raw mut num_swap_chains,
                )
            };
            if is_pm_session_broken(status) {
                return Err(InnerPoll::SessionBroken);
            }
            let returned = usize::try_from(num_swap_chains).unwrap_or(0);
            // PresentMon v2.5+ caps returned chains at `maxSwapChains` with `PM_STATUS_SUCCESS`
            // (instead of `PM_STATUS_INSUFFICIENT_BUFFER`); grow whenever capacity is saturated.
            let saturated = status == PM_STATUS_INSUFFICIENT_BUFFER
                || (status == PM_STATUS_SUCCESS && returned >= self.chain_cap);
            if saturated && self.chain_cap < MAX_PM_SWAP_CHAINS {
                let next_cap = returned
                    .max(self.chain_cap.saturating_mul(2))
                    .min(MAX_PM_SWAP_CHAINS);
                if next_cap > self.chain_cap {
                    self.chain_cap = next_cap;
                    self.blob.resize_bytes(self.stride.saturating_mul(next_cap));
                    continue;
                }
            }
            if status != PM_STATUS_SUCCESS || returned == 0 {
                return Err(InnerPoll::NoData);
            }
            return Ok(returned.min(self.chain_cap));
        }
        Err(InnerPoll::NoData)
    }

    fn sample(&mut self, target_pid: u32, creation_100ns: u64, target_name: &str) -> InnerPoll {
        // Reopen and hold a process handle verifying `(target_pid, creation_100ns)` across the
        // PID-only PresentMon calls so the kernel cannot recycle `target_pid` mid-poll.
        let Some(_proc_guard) = open_verified_process_guard(target_pid, creation_100ns) else {
            self.clear_target();
            return InnerPoll::NoData;
        };
        if let Err(early) = self.ensure_target(target_pid, creation_100ns) {
            return early;
        }
        if self.drain_new_frames(target_pid).is_err() {
            return InnerPoll::SessionBroken;
        }

        // Gate freshness strictly on the newest consumed frame's `presentStartQpc` vs current QPC
        // so queued pre-stop frames after a collection pause can never refresh stale cached FPS.
        let Some(newest_qpc) = self.newest_frame_qpc else {
            return InnerPoll::NoData;
        };
        let Some(now_qpc) = query_qpc_counter() else {
            return InnerPoll::NoData;
        };
        let age_secs = (now_qpc.saturating_sub(newest_qpc) as f64) / (self.qpc_freq as f64);
        if !age_secs.is_finite() || age_secs > PM_RESULT_MAX_AGE.as_secs_f64() {
            // Wipe PresentMon's per-query frame metric cache once the target goes idle and advance
            // `min_window_qpc` to `now_qpc` so late-delivered pre-pause ETW frames cannot repopulate
            // a rebuilt query; retain `newest_frame_qpc` for pause-gap detection on resume.
            self.min_window_qpc = self.min_window_qpc.max(now_qpc);
            self.free_query();
            return InnerPoll::NoData;
        }
        // Wait until the entire dynamic query window `[now - 2 s, now - 1 s]` lies at or after
        // `min_window_qpc` so pre-pause frames cannot repopulate a rebuilt query right after resume.
        let window_oldest_qpc = now_qpc.saturating_sub(self.qpc_freq.saturating_mul(2));
        if window_oldest_qpc < self.min_window_qpc {
            return InnerPoll::NoData;
        }
        if let Err(early) = self.ensure_query() {
            return early;
        }
        let observed_at = Instant::now()
            .checked_sub(Duration::from_secs_f64(age_secs.max(0.0)))
            .unwrap_or_else(Instant::now);

        let chains = match self.poll_dynamic_chains(target_pid) {
            Ok(c) => c,
            Err(early) => return early,
        };
        match self.parse_blob_chains(chains, target_name) {
            Some(metrics) => InnerPoll::Sample {
                metrics,
                observed_at,
            },
            None => InnerPoll::NoData,
        }
    }

    fn parse_blob_chains(&self, chains: usize, target_name: &str) -> Option<FrameMetrics> {
        let bytes = self.blob.as_bytes();
        let mut parsed = Vec::with_capacity(chains);
        for chain in 0..chains {
            let base = chain.saturating_mul(self.stride);
            let Some(slice) = bytes.get(base..base.saturating_add(self.stride)) else {
                continue;
            };
            let Some(ft) = read_f64_ne(slice, self.offsets.first().copied().unwrap_or(0)) else {
                continue;
            };
            let Some(gpu_busy) = read_f64_ne(slice, self.offsets.get(1).copied().unwrap_or(0))
            else {
                continue;
            };
            let Some(one_pct) = read_f64_ne(slice, self.offsets.get(2).copied().unwrap_or(0))
            else {
                continue;
            };
            let Some(p99) = read_f64_ne(slice, self.offsets.get(3).copied().unwrap_or(0)) else {
                continue;
            };
            let disp_fps =
                read_f64_ne(slice, self.offsets.get(4).copied().unwrap_or(0)).unwrap_or(0.0);
            if let Some(metrics) =
                resolve_windows_frame_metrics(ft, gpu_busy, one_pct, p99, target_name)
            {
                parsed.push((disp_fps, metrics));
            }
        }
        select_windows_presentmon_chain(&parsed)
    }
}

fn query_qpc_frequency() -> Option<u64> {
    let mut freq = 0_i64;
    // SAFETY: `freq` is valid stack storage for `QueryPerformanceFrequency`.
    let ok = unsafe { QueryPerformanceFrequency(&raw mut freq) }.is_ok();
    ok.then(|| u64::try_from(freq).ok().filter(|&f| f > 0))
        .flatten()
}

fn query_qpc_counter() -> Option<u64> {
    let mut count = 0_i64;
    // SAFETY: `count` is valid stack storage for `QueryPerformanceCounter`.
    let ok = unsafe { QueryPerformanceCounter(&raw mut count) }.is_ok();
    ok.then(|| u64::try_from(count).ok()).flatten()
}

fn register_pm_frame_query(
    api: &PresentMonApi,
    session: *mut c_void,
) -> Option<(*mut c_void, usize, usize)> {
    let mut elements = [PmQueryElement {
        metric: PM_METRIC_PRESENT_START_QPC,
        stat: PM_STAT_NONE,
        device_id: 0,
        array_index: 0,
        data_offset: 0,
        data_size: 0,
    }];
    let mut query: *mut c_void = ptr::null_mut();
    let mut blob_size = 0_u32;
    // SAFETY: `session` is live on this owner thread and `elements` holds one valid frame-event QPC descriptor.
    let status = unsafe {
        (api.reg_frame)(
            session,
            &raw mut query,
            elements.as_mut_ptr(),
            1,
            &raw mut blob_size,
        )
    };
    if status != PM_STATUS_SUCCESS || query.is_null() {
        return None;
    }
    let size = usize::try_from(blob_size).ok()?;
    let el = elements.first()?;
    let off = usize::try_from(el.data_offset).ok()?;
    let el_size = usize::try_from(el.data_size).ok()?;
    if size == 0 || size > 4096 || el_size != 8 || off.saturating_add(el_size) > size {
        // SAFETY: Free `query` when reported frame blob layout is invalid.
        unsafe {
            let _ = (api.free_frame)(query);
        }
        return None;
    }
    Some((query, size, off))
}

fn register_pm_query(
    api: &PresentMonApi,
    session: *mut c_void,
) -> Result<(*mut c_void, usize, [usize; PM_QUERY_ELEM_COUNT]), u32> {
    let mut elements = presentmon_query_elements();
    let mut query: *mut c_void = ptr::null_mut();
    // SAFETY: `session` is live on this owner thread and `elements` holds 6 valid `PM_QUERY_ELEMENT` descriptors.
    let reg_status = unsafe {
        (api.reg_dyn)(
            session,
            &raw mut query,
            elements.as_mut_ptr(),
            u64::try_from(elements.len()).unwrap_or(6),
            1_000.0,
            1_000.0,
        )
    };
    if reg_status != PM_STATUS_SUCCESS || query.is_null() {
        return Err(reg_status);
    }
    let Some((stride, offsets)) = parse_pm_query_layout(&elements) else {
        // SAFETY: Free `query` when reported layout metadata fails alignment/size checks.
        unsafe {
            let _ = (api.free_dyn)(query);
        }
        return Err(PM_STATUS_BAD_HANDLE);
    };
    Ok((query, stride, offsets))
}

fn open_verified_process_guard(pid: u32, expected_creation_100ns: u64) -> Option<OwnedHandle> {
    if expected_creation_100ns == 0 {
        return None;
    }
    // SAFETY: Limited read-only handle prevents PID recycling until dropped and verifies creation timestamp.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let handle = OwnedHandle::new(raw)?;
    (read_handle_creation_100ns(handle.raw()) == Some(expected_creation_100ns)).then_some(handle)
}

const fn is_pm_session_broken(status: u32) -> bool {
    matches!(
        status,
        PM_STATUS_BAD_HANDLE
            | PM_STATUS_SERVICE_ERROR
            | PM_STATUS_PIPE_ERROR
            | PM_STATUS_SESSION_NOT_OPEN
    )
}

fn resolve_presentmon_api(lib: &Library) -> Option<PresentMonApi> {
    // SAFETY: Symbol signatures match Intel's official `PresentMonAPI.h` v3.x C ABI.
    unsafe {
        Some(PresentMonApi {
            get_version: *lib.get::<PmGetApiVersionFn>(b"pmGetApiVersion\0").ok()?,
            open: *lib.get::<PmOpenSessionFn>(b"pmOpenSession\0").ok()?,
            close: *lib.get::<PmCloseSessionFn>(b"pmCloseSession\0").ok()?,
            start: *lib
                .get::<PmStartTrackingFn>(b"pmStartTrackingProcess\0")
                .ok()?,
            stop: *lib
                .get::<PmStopTrackingFn>(b"pmStopTrackingProcess\0")
                .ok()?,
            reg_dyn: *lib
                .get::<PmRegisterDynamicQueryFn>(b"pmRegisterDynamicQuery\0")
                .ok()?,
            free_dyn: *lib
                .get::<PmFreeDynamicQueryFn>(b"pmFreeDynamicQuery\0")
                .ok()?,
            poll_dyn: *lib
                .get::<PmPollDynamicQueryFn>(b"pmPollDynamicQuery\0")
                .ok()?,
            reg_frame: *lib
                .get::<PmRegisterFrameQueryFn>(b"pmRegisterFrameQuery\0")
                .ok()?,
            consume_frames: *lib.get::<PmConsumeFramesFn>(b"pmConsumeFrames\0").ok()?,
            free_frame: *lib.get::<PmFreeFrameQueryFn>(b"pmFreeFrameQuery\0").ok()?,
        })
    }
}

/// Six 8-byte `double` metrics (48 bytes total — an exact multiple of 16 bytes) so both
/// `PresentMon` v2.3–v2.4 (unpadded `GetBlobSize()`) and v2.5–v2.6+ (`PadToAlignment(blobCursor, 16)`)
/// produce the exact same 48-byte per-swapchain stride without buffer overflow.
const fn presentmon_query_elements() -> [PmQueryElement; PM_QUERY_ELEM_COUNT] {
    [
        PmQueryElement {
            metric: PM_METRIC_CPU_FRAME_TIME,
            stat: PM_STAT_AVG,
            device_id: 0,
            array_index: 0,
            data_offset: 0,
            data_size: 0,
        },
        PmQueryElement {
            metric: PM_METRIC_GPU_BUSY,
            stat: PM_STAT_AVG,
            device_id: 0,
            array_index: 0,
            data_offset: 0,
            data_size: 0,
        },
        PmQueryElement {
            metric: PM_METRIC_PRESENTED_FPS,
            stat: PM_STAT_PERCENTILE_01,
            device_id: 0,
            array_index: 0,
            data_offset: 0,
            data_size: 0,
        },
        PmQueryElement {
            metric: PM_METRIC_CPU_FRAME_TIME,
            stat: PM_STAT_PERCENTILE_99,
            device_id: 0,
            array_index: 0,
            data_offset: 0,
            data_size: 0,
        },
        PmQueryElement {
            metric: PM_METRIC_DISPLAYED_FPS,
            stat: PM_STAT_AVG,
            device_id: 0,
            array_index: 0,
            data_offset: 0,
            data_size: 0,
        },
        PmQueryElement {
            metric: PM_METRIC_PRESENTED_FPS,
            stat: PM_STAT_AVG,
            device_id: 0,
            array_index: 0,
            data_offset: 0,
            data_size: 0,
        },
    ]
}

fn parse_pm_query_layout(
    elements: &[PmQueryElement; PM_QUERY_ELEM_COUNT],
) -> Option<(usize, [usize; PM_QUERY_ELEM_COUNT])> {
    let mut raw_end = 0_usize;
    let mut offsets = [0_usize; PM_QUERY_ELEM_COUNT];
    for (i, el) in elements.iter().enumerate() {
        let off = usize::try_from(el.data_offset).ok()?;
        let sz = usize::try_from(el.data_size).ok()?;
        if sz != 8 || !off.is_multiple_of(8) || off.saturating_add(sz) > 4096 {
            return None;
        }
        if let Some(slot) = offsets.get_mut(i) {
            *slot = off;
        }
        raw_end = raw_end.max(off.saturating_add(sz));
    }
    // Require exact 16-byte multiple so unpadded (v2.3–v2.4) and 16-byte-padded (v2.5+) strides match.
    (raw_end > 0 && raw_end.is_multiple_of(16)).then_some((raw_end, offsets))
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn utf16_z_to_string(words: &[u16]) -> String {
    let end = words.iter().position(|&w| w == 0).unwrap_or(words.len());
    String::from_utf16_lossy(words.get(..end).unwrap_or(&[]))
}

fn read_nonneg_i64_le(buf: &[u8], off: usize) -> u64 {
    let Some(raw) = buf
        .get(off..off.saturating_add(8))
        .and_then(|s| <[u8; 8]>::try_from(s).ok())
    else {
        return 0;
    };
    u64::try_from(i64::from_le_bytes(raw)).unwrap_or(0)
}

#[cfg(target_pointer_width = "64")]
fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let raw: [u8; 2] = buf.get(off..off.saturating_add(2))?.try_into().ok()?;
    Some(u16::from_le_bytes(raw))
}

#[cfg(target_pointer_width = "64")]
fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let raw: [u8; 4] = buf.get(off..off.saturating_add(4))?.try_into().ok()?;
    Some(u32::from_le_bytes(raw))
}

#[cfg(target_pointer_width = "64")]
fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    let raw: [u8; 8] = buf.get(off..off.saturating_add(8))?.try_into().ok()?;
    Some(u64::from_le_bytes(raw))
}

fn read_u64_ne(buf: &[u8], off: usize) -> Option<u64> {
    let raw: [u8; 8] = buf.get(off..off.saturating_add(8))?.try_into().ok()?;
    Some(u64::from_ne_bytes(raw))
}

fn read_f64_ne(buf: &[u8], off: usize) -> Option<f64> {
    let raw: [u8; 8] = buf.get(off..off.saturating_add(8))?.try_into().ok()?;
    Some(f64::from_ne_bytes(raw))
}

fn le_bytes_to_utf16(bytes: &[u8]) -> Vec<u16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect()
}
