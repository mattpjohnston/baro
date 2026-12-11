// REASON(2026-12-11): Isolated macOS Mach/libproc/sysctl/IOKit/CoreFoundation FFI boundary (no safe std API exists).
#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::{self, MaybeUninit, offset_of};
use std::ptr::{self, NonNull};
use std::time::Instant;

use crate::parsers::{
    MacosProcArgs, MacosTempKind, NetIfaceRaw, classify_macos_temp_sensor, decode_smc_value,
    ioreport_energy_to_watts, is_virtual_iface_name, parse_iokit_user_client_creator,
    parse_kern_procargs2,
};

type CfAllocatorRef = *const c_void;
type CfTypeRef = *const c_void;
type CfStringRef = *const c_void;
type CfDictionaryRef = *const c_void;
type CfMutableDictionaryRef = *mut c_void;
type CfArrayRef = *const c_void;
type CfNumberRef = *const c_void;
type CfDataRef = *const c_void;

type MachPort = libc::mach_port_t;
type KernReturn = libc::kern_return_t;
type IoObjectT = u32;
type IoIteratorT = u32;
type IoConnectT = u32;

const K_CF_ALLOCATOR_DEFAULT: CfAllocatorRef = ptr::null();
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;
const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
const K_IO_MAIN_PORT_DEFAULT: MachPort = 0;

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

// SAFETY: Declares standard libSystem Mach host/task/timebase symbols directly to avoid deprecated `libc` wrappers.
unsafe extern "C" {
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> KernReturn;
    fn mach_host_self() -> MachPort;
    fn mach_port_deallocate(task: MachPort, name: MachPort) -> KernReturn;
    static mach_task_self_: MachPort;
}

// SAFETY: Official public Apple CoreFoundation framework API; all owned pointers are wrapped in `CfRef`.
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRelease(cf: CfTypeRef);
    fn CFGetTypeID(cf: CfTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithBytes(
        alloc: CfAllocatorRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external: u8,
    ) -> CfStringRef;
    fn CFStringGetLength(the_string: CfStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        the_string: CfStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberCreate(
        allocator: CfAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CfNumberRef;
    fn CFNumberGetValue(number: CfNumberRef, the_type: isize, value_ptr: *mut c_void) -> u8;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryCreateMutable(
        allocator: CfAllocatorRef,
        capacity: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CfMutableDictionaryRef;
    fn CFDictionarySetValue(
        the_dict: CfMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    fn CFDictionaryGetValue(the_dict: CfDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(the_array: CfArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(the_array: CfArrayRef, idx: isize) -> *const c_void;
    fn CFDataGetTypeID() -> usize;
    fn CFDataGetLength(the_data: CfDataRef) -> isize;
    fn CFDataGetBytePtr(the_data: CfDataRef) -> *const u8;
}

// SAFETY: Official public Apple IOKit framework API; all ports and iterators are wrapped in RAII guards.
#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CfMutableDictionaryRef;
    fn IOServiceGetMatchingServices(
        main_port: MachPort,
        matching: CfDictionaryRef,
        existing: *mut IoIteratorT,
    ) -> KernReturn;
    fn IOIteratorNext(iterator: IoIteratorT) -> IoObjectT;
    fn IOObjectRelease(object: IoObjectT) -> KernReturn;
    fn IORegistryEntryCreateCFProperties(
        entry: IoObjectT,
        properties: *mut CfMutableDictionaryRef,
        allocator: CfAllocatorRef,
        options: u32,
    ) -> KernReturn;
    fn IORegistryEntryGetChildIterator(
        entry: IoObjectT,
        plane: *const c_char,
        iterator: *mut IoIteratorT,
    ) -> KernReturn;
    fn IORegistryEntryGetRegistryEntryID(entry: IoObjectT, entry_id: *mut u64) -> KernReturn;
    fn IOServiceOpen(
        service: IoObjectT,
        owning_task: MachPort,
        conn_type: u32,
        connect: *mut IoConnectT,
    ) -> KernReturn;
    fn IOServiceClose(connect: IoConnectT) -> KernReturn;
    fn IOConnectCallStructMethod(
        connection: IoConnectT,
        selector: u32,
        input_struct: *const c_void,
        input_struct_cnt: usize,
        output_struct: *mut c_void,
        output_struct_cnt: *mut usize,
    ) -> KernReturn;
}

/// Owned `CoreFoundation` reference released automatically on drop.
struct CfRef(NonNull<c_void>);

impl CfRef {
    fn from_owned(ptr: CfTypeRef) -> Option<Self> {
        NonNull::new(ptr.cast_mut()).map(Self)
    }

    fn as_ptr(&self) -> CfTypeRef {
        self.0.as_ptr().cast_const()
    }

    fn as_mut_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

// SAFETY: Owned CoreFoundation objects are moved exclusively into `MacosCollector` and mutated under `&mut self`.
unsafe impl Send for CfRef {}

impl Drop for CfRef {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an exclusively owned CoreFoundation object created with +1 retain count.
        unsafe {
            CFRelease(self.0.as_ptr().cast_const());
        }
    }
}

/// Owned `IOKit` registry/iterator handle released via `IOObjectRelease`.
struct IoObject(IoObjectT);

impl IoObject {
    fn new(handle: IoObjectT) -> Option<Self> {
        (handle != 0).then_some(Self(handle))
    }
}

impl Drop for IoObject {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid non-zero IOKit object handle obtained from IOKit Create/Next APIs.
        unsafe {
            let _ = IOObjectRelease(self.0);
        }
    }
}

/// Owned `IOKit` service connection closed via `IOServiceClose`.
#[derive(Debug)]
struct IoConnect(IoConnectT);

impl Drop for IoConnect {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened via `IOServiceOpen` and has not yet been closed.
        unsafe {
            let _ = IOServiceClose(self.0);
        }
    }
}

/// Owned Mach host send right deallocated on drop to avoid port leaks.
#[derive(Debug)]
pub(crate) struct MachHostPort(MachPort);

impl MachHostPort {
    pub(crate) fn current() -> Self {
        // SAFETY: `mach_host_self` returns a Mach host port send right owned by the caller.
        let port = unsafe { mach_host_self() };
        Self(port)
    }
}

impl Drop for MachHostPort {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: `mach_task_self_` is our task port and `self.0` was obtained from `mach_host_self`.
            unsafe {
                let _ = mach_port_deallocate(mach_task_self_, self.0);
            }
        }
    }
}

/// Owned dynamic library handle closed via `dlclose`.
struct DylibHandle(NonNull<c_void>);

impl DylibHandle {
    fn open(path: &CStr) -> Option<Self> {
        // SAFETY: `path` is a valid NUL-terminated static C string path.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY) };
        NonNull::new(handle).map(Self)
    }

    fn symbol<T: Copy>(&self, name: &CStr) -> Option<T> {
        // SAFETY: `self.0` is a live `dlopen` handle and `name` is a NUL-terminated symbol name.
        let sym = unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) };
        if sym.is_null() {
            return None;
        }
        // SAFETY: Caller supplies the exact `extern "C" fn` signature matching the symbol size.
        let fun = unsafe { ptr::read((&raw const sym).cast::<T>()) };
        Some(fun)
    }
}

// SAFETY: Shared dyld handles are thread-safe to retain/drop across threads.
unsafe impl Send for DylibHandle {}

impl Drop for DylibHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened via `dlopen` and outlives all borrowed function pointers.
        unsafe {
            let _ = libc::dlclose(self.0.as_ptr());
        }
    }
}

fn cf_str(s: &str) -> Option<CfRef> {
    let len = isize::try_from(s.len()).ok()?;
    // SAFETY: `s.as_ptr()` is valid UTF-8 for `len` bytes.
    let raw = unsafe {
        CFStringCreateWithBytes(
            K_CF_ALLOCATOR_DEFAULT,
            s.as_ptr(),
            len,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    CfRef::from_owned(raw)
}

fn cf_i32(val: i32) -> Option<CfRef> {
    // SAFETY: `val` stays valid on the stack for the duration of `CFNumberCreate`.
    let raw = unsafe {
        CFNumberCreate(
            K_CF_ALLOCATOR_DEFAULT,
            K_CF_NUMBER_SINT32_TYPE,
            (&raw const val).cast(),
        )
    };
    CfRef::from_owned(raw)
}

fn cf_to_string(ptr: CfTypeRef) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Non-null `CFTypeRef` supports `CFGetTypeID` inspection.
    let type_id = unsafe { CFGetTypeID(ptr) };
    // SAFETY: `CFStringGetTypeID` returns a process-constant type tag.
    if type_id == unsafe { CFStringGetTypeID() } {
        // SAFETY: Verified `ptr` is a `CFStringRef`.
        let char_len = unsafe { CFStringGetLength(ptr) };
        if char_len <= 0 {
            return None;
        }
        // SAFETY: Verified `ptr` is a `CFStringRef`.
        let max_bytes =
            unsafe { CFStringGetMaximumSizeForEncoding(char_len, K_CF_STRING_ENCODING_UTF8) };
        let cap = usize::try_from(max_bytes.saturating_add(1)).ok()?.min(8192);
        let buf_len = isize::try_from(cap).ok()?;
        let mut buf: Vec<c_char> = vec![0; cap];
        // SAFETY: `buf` has `buf_len` writable bytes for `CFStringGetCString`.
        let ok = unsafe {
            CFStringGetCString(ptr, buf.as_mut_ptr(), buf_len, K_CF_STRING_ENCODING_UTF8)
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: `CFStringGetCString` writes a NUL-terminated UTF-8 buffer on success.
        let cstr = unsafe { CStr::from_ptr(buf.as_ptr()) };
        let text = cstr.to_string_lossy().trim().to_string();
        return (!text.is_empty()).then_some(text);
    }
    // SAFETY: `CFDataGetTypeID` returns a process-constant type tag.
    if type_id == unsafe { CFDataGetTypeID() } {
        // SAFETY: Verified `ptr` is a `CFDataRef`.
        let raw_len = unsafe { CFDataGetLength(ptr) };
        let len = usize::try_from(raw_len).ok()?.min(1024);
        if len == 0 {
            return None;
        }
        // SAFETY: Verified `ptr` is a `CFDataRef` of at least `len` bytes.
        let data_ptr = unsafe { CFDataGetBytePtr(ptr) };
        if data_ptr.is_null() {
            return None;
        }
        // SAFETY: Slice covers `len` readable bytes owned by `CFDataRef`.
        let slice = unsafe { std::slice::from_raw_parts(data_ptr, len) };
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        let text = String::from_utf8_lossy(slice.get(..end)?)
            .trim()
            .to_string();
        return (!text.is_empty()).then_some(text);
    }
    None
}

fn cf_dict_get(dict: CfDictionaryRef, key: &str) -> Option<CfTypeRef> {
    if dict.is_null() {
        return None;
    }
    let cf_key = cf_str(key)?;
    // SAFETY: Both `dict` and `cf_key` are valid CoreFoundation references.
    let val = unsafe { CFDictionaryGetValue(dict, cf_key.as_ptr()) };
    (!val.is_null()).then_some(val)
}

fn cf_dict_str(dict: CfDictionaryRef, key: &str) -> Option<String> {
    cf_dict_get(dict, key).and_then(cf_to_string)
}

fn cf_dict_u64(dict: CfDictionaryRef, key: &str) -> Option<u64> {
    let val = cf_dict_get(dict, key)?;
    // SAFETY: `val` is a non-null `CFTypeRef` from `dict`.
    if unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
        return None;
    }
    let mut signed = 0_i64;
    // SAFETY: `val` is a verified `CFNumberRef`; `signed` receives `kCFNumberSInt64Type`.
    if unsafe { CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&raw mut signed).cast()) } != 0 {
        return u64::try_from(signed).ok();
    }
    let mut float_val = 0.0_f64;
    // SAFETY: `val` is a verified `CFNumberRef`; `float_val` receives `kCFNumberFloat64Type`.
    if unsafe { CFNumberGetValue(val, K_CF_NUMBER_FLOAT64_TYPE, (&raw mut float_val).cast()) } != 0
        && float_val.is_finite()
        && float_val >= 0.0
    {
        return Some(float_val as u64);
    }
    None
}

fn cf_dict_f32(dict: CfDictionaryRef, key: &str) -> Option<f32> {
    let val = cf_dict_get(dict, key)?;
    // SAFETY: `val` is a non-null `CFTypeRef` from `dict`.
    if unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
        return None;
    }
    let mut float_val = 0.0_f64;
    // SAFETY: `val` is a verified `CFNumberRef`; `float_val` receives `kCFNumberFloat64Type`.
    if unsafe { CFNumberGetValue(val, K_CF_NUMBER_FLOAT64_TYPE, (&raw mut float_val).cast()) } != 0
        && float_val.is_finite()
    {
        return Some(float_val as f32);
    }
    None
}

fn io_entry_properties(entry: IoObjectT) -> Option<CfRef> {
    let mut props: CfMutableDictionaryRef = ptr::null_mut();
    // SAFETY: `entry` is an active IOKit registry entry; `props` receives a +1 CF dictionary.
    let kr = unsafe {
        IORegistryEntryCreateCFProperties(entry, &raw mut props, K_CF_ALLOCATOR_DEFAULT, 0)
    };
    if kr != 0 {
        return None;
    }
    CfRef::from_owned(props.cast_const())
}

fn c_char_slice_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&ch| ch != 0)
        .map(|&ch| ch.cast_unsigned())
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Returns host name reported by POSIX `gethostname`.
pub(crate) fn hostname() -> Option<String> {
    let mut buf: [c_char; 256] = [0; 256];
    // SAFETY: `buf` provides 256 writable bytes for `gethostname`.
    let ret = unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len()) };
    if ret != 0 {
        return None;
    }
    // SAFETY: `gethostname` writes a NUL-terminated string within `buf` on success.
    let text = unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .trim()
        .to_string();
    (!text.is_empty()).then_some(text)
}

/// Reads a string `sysctl` value by NUL-terminated MIB name.
pub(crate) fn sysctl_string(name: &CStr) -> Option<String> {
    let mut size = 0_usize;
    // SAFETY: Querying size of `name` sysctl string safely passes null output buffer.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            ptr::null_mut(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    } != 0
        || size == 0
        || size > 4096
    {
        return None;
    }
    let mut buf = vec![0_u8; size];
    // SAFETY: `buf` holds `size` writable bytes matching the preceding `sysctlbyname` probe.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    } != 0
        || size == 0
    {
        return None;
    }
    let slice = buf.get(..size)?;
    let nul_pos = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    let text = String::from_utf8_lossy(slice.get(..nul_pos)?)
        .trim()
        .to_string();
    (!text.is_empty()).then_some(text)
}

/// Reads a 64-bit unsigned integer `sysctl` value (handling 32-bit or 64-bit kernel integers).
pub(crate) fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut val = 0_u64;
    let mut size = mem::size_of::<u64>();
    // SAFETY: `val` receives up to 8 bytes from `sysctlbyname`.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut val).cast(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    match size {
        4 => Some(u64::from(val as u32)),
        8 => Some(val),
        _ => None,
    }
}

/// Reads a 32-bit signed integer `sysctl` value.
pub(crate) fn sysctl_i32(name: &CStr) -> Option<i32> {
    let mut val = 0_i32;
    let mut size = mem::size_of::<i32>();
    // SAFETY: `val` receives 4 bytes from `sysctlbyname`.
    let ok = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut val).cast(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    };
    (ok == 0 && size == mem::size_of::<i32>()).then_some(val)
}

/// Reads kernel boot timestamp (`KERN_BOOTTIME`) in seconds since Unix epoch.
pub(crate) fn sysctl_boottime_secs() -> Option<u64> {
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let mut tv = MaybeUninit::<libc::timeval>::zeroed();
    let mut size = mem::size_of::<libc::timeval>();
    // SAFETY: `mib` has length 2 and `tv` receives a `libc::timeval`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            tv.as_mut_ptr().cast(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size != mem::size_of::<libc::timeval>() {
        return None;
    }
    // SAFETY: Kernel initialized full `timeval` structure on `sysctl` success.
    let tv = unsafe { tv.assume_init() };
    u64::try_from(tv.tv_sec).ok()
}

/// Reads total and used swap bytes via `VM_SWAPUSAGE`.
pub(crate) fn sysctl_swap_usage() -> Option<(u64, u64)> {
    let mut mib = [libc::CTL_VM, libc::VM_SWAPUSAGE];
    let mut swap = MaybeUninit::<libc::xsw_usage>::zeroed();
    let mut size = mem::size_of::<libc::xsw_usage>();
    // SAFETY: `mib` has length 2 and `swap` receives a `libc::xsw_usage`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            swap.as_mut_ptr().cast(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size != mem::size_of::<libc::xsw_usage>() {
        return None;
    }
    // SAFETY: Kernel initialized full `xsw_usage` structure on `sysctl` success.
    let swap = unsafe { swap.assume_init() };
    Some((swap.xsu_total, swap.xsu_used))
}

/// Returns Mach tick `(numer, denom)` conversion ratio to nanoseconds.
pub(crate) fn mach_timebase() -> (u32, u32) {
    let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
    // SAFETY: `info` points to initialized writable stack storage.
    let kr = unsafe { mach_timebase_info(&raw mut info) };
    if kr == 0 && info.denom > 0 {
        (info.numer, info.denom)
    } else {
        (1, 1)
    }
}

/// Raw per-core cumulative CPU ticks from `host_processor_info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacosCpuTicksRaw {
    pub(crate) user: u32,
    pub(crate) system: u32,
    pub(crate) idle: u32,
    pub(crate) nice: u32,
}

/// Reads per-CPU cumulative tick counters and immediately deallocates Mach VM buffer.
pub(crate) fn read_cpu_ticks(host: &MachHostPort) -> Result<Vec<MacosCpuTicksRaw>, String> {
    let mut cpu_count: libc::natural_t = 0;
    let mut info_ptr: libc::processor_info_array_t = ptr::null_mut();
    let mut info_count: libc::mach_msg_type_number_t = 0;

    // SAFETY: `host.0` is an open host port; kernel allocates VM buffer returned in `info_ptr`/`info_count`.
    let kr = unsafe {
        libc::host_processor_info(
            host.0,
            libc::PROCESSOR_CPU_LOAD_INFO,
            &raw mut cpu_count,
            &raw mut info_ptr,
            &raw mut info_count,
        )
    };
    if kr != 0 {
        return Err(format!("host_processor_info failed ({kr})"));
    }
    if info_ptr.is_null() {
        return Err(String::from("host_processor_info returned null buffer"));
    }

    let count_usize = usize::try_from(info_count).unwrap_or(0);
    let cores_usize = usize::try_from(cpu_count).unwrap_or(0);
    let stride = usize::try_from(libc::CPU_STATE_MAX).unwrap_or(4);
    let expected = cores_usize.saturating_mul(stride);

    let out = if count_usize >= expected && stride >= 4 {
        // SAFETY: Kernel guarantees `info_ptr` spans `count_usize` readable `i32` entries until `vm_deallocate`.
        let raw_slice = unsafe { std::slice::from_raw_parts(info_ptr.cast_const(), count_usize) };
        let mut cores = Vec::with_capacity(cores_usize);
        for core_idx in 0..cores_usize {
            let base = core_idx.saturating_mul(stride);
            let Some(chunk) = raw_slice.get(base..base + 4) else {
                break;
            };
            let [u_raw, s_raw, i_raw, n_raw] = [
                chunk.first().copied().unwrap_or(0),
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
                chunk.get(3).copied().unwrap_or(0),
            ];
            cores.push(MacosCpuTicksRaw {
                user: u_raw.cast_unsigned(),
                system: s_raw.cast_unsigned(),
                idle: i_raw.cast_unsigned(),
                nice: n_raw.cast_unsigned(),
            });
        }
        Ok(cores)
    } else {
        Err(String::from("host_processor_info returned short array"))
    };

    let vm_size = count_usize.saturating_mul(mem::size_of::<libc::integer_t>());
    // SAFETY: Matches the Mach VM region allocated by `host_processor_info`.
    unsafe {
        let _ = libc::vm_deallocate(mach_task_self_, info_ptr.addr(), vm_size);
    }
    out
}

/// Kernel VM page counters copied safely out of packed `vm_statistics64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacosVmStats {
    pub(crate) wire_count: u64,
    pub(crate) pageouts: u64,
    pub(crate) purgeable_count: u64,
    pub(crate) compressor_page_count: u64,
    pub(crate) external_page_count: u64,
    pub(crate) internal_page_count: u64,
}

/// Reads 64-bit Mach VM statistics via `host_statistics64`.
pub(crate) fn read_vm_statistics(host: &MachHostPort) -> Result<MacosVmStats, String> {
    let mut vm = MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `host.0` is an open host port; `vm` receives `HOST_VM_INFO64` words.
    let kr = unsafe {
        libc::host_statistics64(
            host.0,
            libc::HOST_VM_INFO64,
            vm.as_mut_ptr().cast(),
            &raw mut count,
        )
    };
    if kr != 0 {
        return Err(format!("host_statistics64 failed ({kr})"));
    }
    // SAFETY: Kernel populates `vm_statistics64` on `KERN_SUCCESS`; copy packed fields by value.
    let stats = unsafe { vm.assume_init() };
    Ok(MacosVmStats {
        wire_count: u64::from(stats.wire_count),
        pageouts: stats.pageouts,
        purgeable_count: u64::from(stats.purgeable_count),
        compressor_page_count: u64::from(stats.compressor_page_count),
        external_page_count: u64::from(stats.external_page_count),
        internal_page_count: u64::from(stats.internal_page_count),
    })
}

/// Reads 64-bit interface traffic counters from `NET_RT_IFLIST2` skipping loopback and virtual interfaces.
pub(crate) fn read_net_ifaces() -> Vec<NetIfaceRaw> {
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut len = 0_usize;
    // SAFETY: Null output buffer probes routing table size for `NET_RT_IFLIST2`.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            ptr::null_mut(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    } != 0
        || len == 0
    {
        return Vec::new();
    }

    let cap = len.saturating_add(1024).min(4 * 1024 * 1024);
    let mut buf = vec![0_u8; cap];
    let mut actual_len = buf.len();
    // SAFETY: `buf` provides `actual_len` writable bytes for `NET_RT_IFLIST2`.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            buf.as_mut_ptr().cast(),
            &raw mut actual_len,
            ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Vec::new();
    }

    parse_iflist2_bytes(buf.get(..actual_len.min(buf.len())).unwrap_or(&[]))
}

fn parse_iflist2_bytes(buf: &[u8]) -> Vec<NetIfaceRaw> {
    let mut out = Vec::new();
    let hdr_size = mem::size_of::<libc::if_msghdr2>();
    let sdl_name_offset = offset_of!(libc::sockaddr_dl, sdl_data);
    let mut pos = 0_usize;

    while let Some(hdr_slice) = buf.get(pos..pos.saturating_add(hdr_size)) {
        // SAFETY: `hdr_slice` has exact `if_msghdr2` byte length; `read_unaligned` respects packed alignment.
        let hdr = unsafe { ptr::read_unaligned(hdr_slice.as_ptr().cast::<libc::if_msghdr2>()) };
        let msglen = usize::from(hdr.ifm_msglen);
        if msglen < hdr_size || pos.saturating_add(msglen) > buf.len() {
            break;
        }

        if i32::from(hdr.ifm_type) == libc::RTM_IFINFO2
            && (hdr.ifm_flags & libc::IFF_LOOPBACK) == 0
            && let Some(msg_tail) =
                buf.get(pos.saturating_add(hdr_size)..pos.saturating_add(msglen))
            && msg_tail.len() >= sdl_name_offset
        {
            let sdl_family_off = offset_of!(libc::sockaddr_dl, sdl_family);
            let sdl_nlen_off = offset_of!(libc::sockaddr_dl, sdl_nlen);
            let sdl_family = i32::from(msg_tail.get(sdl_family_off).copied().unwrap_or(0));
            let sdl_nlen = usize::from(msg_tail.get(sdl_nlen_off).copied().unwrap_or(0));
            if sdl_family == libc::AF_LINK
                && sdl_nlen > 0
                && let Some(name_bytes) =
                    msg_tail.get(sdl_name_offset..sdl_name_offset.saturating_add(sdl_nlen))
            {
                let name = String::from_utf8_lossy(name_bytes).into_owned();
                if !name.is_empty() && !is_virtual_iface_name(&name) {
                    let data = hdr.ifm_data;
                    out.push(NetIfaceRaw {
                        name,
                        recv_bytes: data.ifi_ibytes,
                        recv_errs: data.ifi_ierrors,
                        recv_drops: data.ifi_iqdrops,
                        send_bytes: data.ifi_obytes,
                        send_errs: data.ifi_oerrors,
                        send_drops: 0,
                    });
                }
            }
        }

        pos = pos.saturating_add(msglen);
    }

    out
}

/// Cumulative I/O counters for one `IOBlockStorageDriver` service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacosBlockDevRaw {
    pub(crate) entry_id: u64,
    pub(crate) read_bytes: u64,
    pub(crate) write_bytes: u64,
    pub(crate) read_ops: u64,
    pub(crate) write_ops: u64,
    pub(crate) total_time_ns: u64,
}

/// Enumerates `IOBlockStorageDriver` entries via `IOKit` without spawning subprocesses.
pub(crate) fn read_storage_drivers() -> Vec<MacosBlockDevRaw> {
    let mut devs = Vec::new();
    // SAFETY: Static C string passed to `IOServiceMatching`; reference ownership passes to `IOServiceGetMatchingServices`.
    let matching = unsafe { IOServiceMatching(c"IOBlockStorageDriver".as_ptr()) };
    if matching.is_null() {
        return devs;
    }

    let mut iter: IoIteratorT = 0;
    // SAFETY: Consumes `matching` reference and writes matching service iterator.
    let kr =
        unsafe { IOServiceGetMatchingServices(K_IO_MAIN_PORT_DEFAULT, matching, &raw mut iter) };
    if kr != 0 {
        return devs;
    }
    let Some(_iter_guard) = IoObject::new(iter) else {
        return devs;
    };

    loop {
        // SAFETY: `iter` is an active IOKit iterator kept alive by `_iter_guard`.
        let next = unsafe { IOIteratorNext(iter) };
        let Some(svc) = IoObject::new(next) else {
            break;
        };
        let mut entry_id = 0_u64;
        // SAFETY: `svc.0` is a valid IOKit registry entry.
        if unsafe { IORegistryEntryGetRegistryEntryID(svc.0, &raw mut entry_id) } != 0 {
            continue;
        }
        let Some(props) = io_entry_properties(svc.0) else {
            continue;
        };
        let Some(stats_ptr) = cf_dict_get(props.as_ptr(), "Statistics") else {
            continue;
        };
        // SAFETY: `stats_ptr` is a non-null `CFTypeRef` from `props`.
        if unsafe { CFGetTypeID(stats_ptr) != CFDictionaryGetTypeID() } {
            continue;
        }
        let read_bytes = cf_dict_u64(stats_ptr, "Bytes (Read)").unwrap_or(0);
        let write_bytes = cf_dict_u64(stats_ptr, "Bytes (Write)").unwrap_or(0);
        let read_ops = cf_dict_u64(stats_ptr, "Operations (Read)").unwrap_or(0);
        let write_ops = cf_dict_u64(stats_ptr, "Operations (Write)").unwrap_or(0);
        let total_time_ns = cf_dict_u64(stats_ptr, "Total Time (Read)")
            .unwrap_or(0)
            .saturating_add(cf_dict_u64(stats_ptr, "Total Time (Write)").unwrap_or(0));

        devs.push(MacosBlockDevRaw {
            entry_id,
            read_bytes,
            write_bytes,
            read_ops,
            write_ops,
            total_time_ns,
        });
    }

    devs
}

/// Raw GPU device telemetry extracted from `IOAccelerator`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MacosGpuRaw {
    pub(crate) name: String,
    pub(crate) busy_pct: f32,
    pub(crate) vram_used: u64,
    pub(crate) vram_total: Option<u64>,
}

/// Queries `IOAccelerator` utilization/VRAM and per-PID Metal client allocations.
pub(crate) fn read_gpu_accelerators() -> (Vec<MacosGpuRaw>, HashMap<u32, u64>) {
    let mut gpus = Vec::new();
    let mut proc_vram = HashMap::new();

    // SAFETY: Static C string passed to `IOServiceMatching`; reference ownership passes to `IOServiceGetMatchingServices`.
    let matching = unsafe { IOServiceMatching(c"IOAccelerator".as_ptr()) };
    if matching.is_null() {
        return (gpus, proc_vram);
    }

    let mut iter: IoIteratorT = 0;
    // SAFETY: Consumes `matching` reference and populates `iter`.
    let kr =
        unsafe { IOServiceGetMatchingServices(K_IO_MAIN_PORT_DEFAULT, matching, &raw mut iter) };
    if kr != 0 {
        return (gpus, proc_vram);
    }
    let Some(_iter_guard) = IoObject::new(iter) else {
        return (gpus, proc_vram);
    };

    loop {
        // SAFETY: `iter` is kept alive by `_iter_guard`.
        let next = unsafe { IOIteratorNext(iter) };
        let Some(svc) = IoObject::new(next) else {
            break;
        };
        let Some(props) = io_entry_properties(svc.0) else {
            continue;
        };
        let pdict = props.as_ptr();
        let name = cf_dict_str(pdict, "model")
            .or_else(|| cf_dict_str(pdict, "IOName"))
            .or_else(|| cf_dict_str(pdict, "IOClass"))
            .unwrap_or_else(|| String::from("Apple GPU"));

        let stats_dict = cf_dict_get(pdict, "PerformanceStatistics").filter(|&ptr| {
            // SAFETY: Non-null `CFTypeRef` check against `CFDictionaryGetTypeID`.
            unsafe { CFGetTypeID(ptr) == CFDictionaryGetTypeID() }
        });

        let (busy_pct, vram_used, vram_total) = if let Some(sdict) = stats_dict {
            let busy = cf_dict_f32(sdict, "Device Utilization %")
                .or_else(|| cf_dict_f32(sdict, "Renderer Utilization %"))
                .or_else(|| cf_dict_f32(sdict, "Tiler Utilization %"))
                .unwrap_or(0.0);
            let used = cf_dict_u64(sdict, "In use system memory")
                .or_else(|| cf_dict_u64(sdict, "In use system memory (driver)"))
                .or_else(|| cf_dict_u64(sdict, "vramUsedBytes"))
                .or_else(|| cf_dict_u64(sdict, "Alloc system memory"))
                .unwrap_or(0);
            let total_mb = cf_dict_u64(sdict, "VRAM,totalMB");
            let total = total_mb.map(|mb| mb.saturating_mul(1024 * 1024));
            (busy, used, total)
        } else {
            (0.0, 0, None)
        };

        gpus.push(MacosGpuRaw {
            name,
            busy_pct,
            vram_used,
            vram_total,
        });
        collect_gpu_client_vram(svc.0, &mut proc_vram);
    }

    (gpus, proc_vram)
}

fn collect_gpu_client_vram(accel_service: IoObjectT, out: &mut HashMap<u32, u64>) {
    let mut child_iter: IoIteratorT = 0;
    // SAFETY: Queries immediate children of `IOAccelerator` on the `IOService` plane.
    if unsafe {
        IORegistryEntryGetChildIterator(accel_service, c"IOService".as_ptr(), &raw mut child_iter)
    } != 0
    {
        return;
    }
    let Some(_child_guard) = IoObject::new(child_iter) else {
        return;
    };

    loop {
        // SAFETY: `child_iter` is kept alive by `_child_guard`.
        let next = unsafe { IOIteratorNext(child_iter) };
        let Some(child) = IoObject::new(next) else {
            break;
        };
        let Some(props) = io_entry_properties(child.0) else {
            continue;
        };
        let cdict = props.as_ptr();
        let Some(creator) = cf_dict_str(cdict, "IOUserClientCreator") else {
            continue;
        };
        let Some(pid) = parse_iokit_user_client_creator(&creator) else {
            continue;
        };
        let vram = cf_dict_u64(cdict, "In use system memory")
            .or_else(|| cf_dict_u64(cdict, "vramUsedBytes"))
            .or_else(|| cf_dict_u64(cdict, "Alloc system memory"))
            .unwrap_or(0);
        let entry = out.entry(pid).or_insert(0);
        *entry = entry.saturating_add(vram);
    }
}

/// Raw process counters gathered from `libproc` without reading `KERN_PROCARGS2` on every tick.
#[derive(Debug, Clone)]
pub(crate) struct MacosProcRaw {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) start_tvsec: u64,
    pub(crate) start_tvusec: u64,
    pub(crate) name: String,
    pub(crate) cpu_time_raw: u64,
    pub(crate) rss_bytes: u64,
    pub(crate) io_bytes_total: Option<u64>,
    pub(crate) runnable_threads: u32,
}

/// Lists all active PIDs on the macOS host via `proc_listallpids`.
pub(crate) fn list_all_pids() -> Vec<i32> {
    // SAFETY: Null buffer queries current number of PIDs.
    let count_est = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    if count_est <= 0 {
        return Vec::new();
    }
    let cap = usize::try_from(count_est)
        .unwrap_or(0)
        .saturating_add(128)
        .min(65_536);
    let mut pids = vec![0_i32; cap];
    let byte_cap = i32::try_from(cap.saturating_mul(mem::size_of::<i32>())).unwrap_or(i32::MAX);
    // SAFETY: `pids` provides `byte_cap` writable bytes for `proc_listallpids`.
    let actual_count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), byte_cap) };
    if actual_count <= 0 {
        return Vec::new();
    }
    let actual_usize = usize::try_from(actual_count).unwrap_or(0).min(pids.len());
    pids.truncate(actual_usize);
    pids.retain(|&p| p > 0);
    pids
}

fn read_proc_bsd_and_task(pid: i32) -> Option<(libc::proc_bsdinfo, Option<libc::proc_taskinfo>)> {
    let mut all_info = MaybeUninit::<libc::proc_taskallinfo>::zeroed();
    let all_size = i32::try_from(mem::size_of::<libc::proc_taskallinfo>()).ok()?;
    // SAFETY: `all_info` receives `PROC_PIDTASKALLINFO` for `pid`.
    let all_ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKALLINFO,
            0,
            all_info.as_mut_ptr().cast(),
            all_size,
        )
    };
    if all_ret == all_size {
        // SAFETY: Kernel initialized full `proc_taskallinfo` structure.
        let info = unsafe { all_info.assume_init() };
        return Some((info.pbsd, Some(info.ptinfo)));
    }

    let mut bsd_info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let bsd_size = i32::try_from(mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: Fallback to `PROC_PIDTBSDINFO` when task info requires elevated privileges.
    let bsd_ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            bsd_info.as_mut_ptr().cast(),
            bsd_size,
        )
    };
    if bsd_ret != bsd_size {
        return None;
    }
    // SAFETY: Kernel initialized full `proc_bsdinfo` structure.
    Some((unsafe { bsd_info.assume_init() }, None))
}

/// Samples basic BSD metadata, Mach CPU ticks, footprint RSS, and cumulative disk IO for one PID.
pub(crate) fn read_proc_sample(pid: i32) -> Option<MacosProcRaw> {
    let (bsd, task_opt) = read_proc_bsd_and_task(pid)?;
    if bsd.pbi_status == libc::SZOMB || bsd.pbi_pid == 0 {
        return None;
    }

    let long_name = c_char_slice_to_string(&bsd.pbi_name);
    let name = if long_name.is_empty() {
        c_char_slice_to_string(&bsd.pbi_comm)
    } else {
        long_name
    };
    let name = if name.is_empty() {
        format!("pid-{}", bsd.pbi_pid)
    } else {
        name
    };

    let runnable_threads = task_opt
        .and_then(|t| u32::try_from(t.pti_numrunning.max(0)).ok())
        .unwrap_or(0);

    let mut rusage = MaybeUninit::<libc::rusage_info_v4>::zeroed();
    // SAFETY: `rusage` receives `RUSAGE_INFO_V4` for `pid`.
    let rusage_ret = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V4,
            rusage.as_mut_ptr().cast::<libc::rusage_info_t>(),
        )
    };

    let (cpu_time_raw, rss_bytes, io_bytes_total) = if rusage_ret == 0 {
        // SAFETY: Kernel initialized full `rusage_info_v4` structure on success.
        let ru = unsafe { rusage.assume_init() };
        (
            ru.ri_user_time.saturating_add(ru.ri_system_time),
            if ru.ri_phys_footprint > 0 {
                ru.ri_phys_footprint
            } else {
                ru.ri_resident_size
            },
            Some(
                ru.ri_diskio_bytesread
                    .saturating_add(ru.ri_diskio_byteswritten),
            ),
        )
    } else if let Some(task) = task_opt {
        (
            task.pti_total_user.saturating_add(task.pti_total_system),
            task.pti_resident_size,
            None,
        )
    } else {
        (0, 0, None)
    };

    Some(MacosProcRaw {
        pid: bsd.pbi_pid,
        ppid: bsd.pbi_ppid,
        start_tvsec: bsd.pbi_start_tvsec,
        start_tvusec: bsd.pbi_start_tvusec,
        name,
        cpu_time_raw,
        rss_bytes,
        io_bytes_total,
        runnable_threads,
    })
}

/// Reads full executable path, argument list, and environment session tag via `KERN_PROCARGS2`.
pub(crate) fn read_proc_args(pid: i32) -> Option<MacosProcArgs> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut buf = vec![0_u8; 16_384];
    let mut len = buf.len();
    // SAFETY: `mib` has length 3 and `buf` provides `len` writable bytes for `KERN_PROCARGS2`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && len > 0 {
        return parse_kern_procargs2(buf.get(..len.min(buf.len()))?);
    }
    let err = std::io::Error::last_os_error().raw_os_error();
    if err == Some(libc::ENOMEM) {
        buf.resize(262_144, 0);
        len = buf.len();
        // SAFETY: Retries `KERN_PROCARGS2` once with capped 256 KiB buffer after `ENOMEM`.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &raw mut len,
                ptr::null_mut(),
                0,
            )
        } == 0
            && len > 0
        {
            return parse_kern_procargs2(buf.get(..len.min(buf.len()))?);
        }
    }
    None
}

/// Reads executable path for `pid` via `proc_pidpath` fallback.
pub(crate) fn read_proc_path(pid: i32) -> Option<String> {
    let max_len = usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?;
    let mut buf = vec![0_u8; max_len];
    let cap_u32 = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` provides `cap_u32` writable bytes for `proc_pidpath`.
    let written = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), cap_u32) };
    let used = usize::try_from(written).ok()?;
    if used == 0 || used > buf.len() {
        return None;
    }
    let text = String::from_utf8_lossy(buf.get(..used)?).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Reads current working directory for `pid` via `PROC_PIDVNODEPATHINFO`.
pub(crate) fn read_proc_cwd(pid: i32) -> Option<String> {
    let mut vnode = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let vnode_size = i32::try_from(mem::size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: `vnode` receives `PROC_PIDVNODEPATHINFO` for `pid`.
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            vnode.as_mut_ptr().cast(),
            vnode_size,
        )
    };
    if ret != vnode_size {
        return None;
    }
    // SAFETY: Kernel initialized full `proc_vnodepathinfo` structure.
    let vnode = unsafe { vnode.assume_init() };
    let mut path_bytes = Vec::with_capacity(1024);
    for chunk in vnode.pvi_cdir.vip_path {
        for ch in chunk {
            if ch == 0 {
                let text = String::from_utf8_lossy(&path_bytes).trim().to_string();
                return (!text.is_empty()).then_some(text);
            }
            path_bytes.push(ch.cast_unsigned());
        }
    }
    let text = String::from_utf8_lossy(&path_bytes).trim().to_string();
    (!text.is_empty()).then_some(text)
}

type FnIoReportCopyChannelsInGroup =
    unsafe extern "C" fn(CfStringRef, CfStringRef, u64, u64, u64) -> CfDictionaryRef;
type FnIoReportCreateSubscription = unsafe extern "C" fn(
    *const c_void,
    CfMutableDictionaryRef,
    *mut CfMutableDictionaryRef,
    u64,
    *const c_void,
) -> *const c_void;
type FnIoReportCreateSamples =
    unsafe extern "C" fn(*const c_void, CfMutableDictionaryRef, *const c_void) -> CfDictionaryRef;
type FnIoReportCreateSamplesDelta =
    unsafe extern "C" fn(CfDictionaryRef, CfDictionaryRef, *const c_void) -> CfDictionaryRef;
type FnIoReportChannelGetChannelName = unsafe extern "C" fn(CfDictionaryRef) -> CfStringRef;
type FnIoReportChannelGetUnitLabel = unsafe extern "C" fn(CfDictionaryRef) -> CfStringRef;
type FnIoReportSimpleGetIntegerValue = unsafe extern "C" fn(CfDictionaryRef, c_int) -> i64;

/// Dynamic `libIOReport.dylib` sampler providing sudoless Apple Silicon CPU and GPU package watts.
pub(crate) struct IoReportSampler {
    prev_sample: Option<(CfRef, Instant)>,
    subbed: CfRef,
    sub: CfRef,
    create_samples: FnIoReportCreateSamples,
    create_delta: FnIoReportCreateSamplesDelta,
    channel_name: FnIoReportChannelGetChannelName,
    channel_unit: FnIoReportChannelGetUnitLabel,
    simple_int: FnIoReportSimpleGetIntegerValue,
    _dylib: DylibHandle,
}

impl std::fmt::Debug for IoReportSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IoReportSampler")
            .field("has_prev_sample", &self.prev_sample.is_some())
            .finish_non_exhaustive()
    }
}

impl IoReportSampler {
    pub(crate) fn try_new() -> Option<Self> {
        let dylib = DylibHandle::open(c"/usr/lib/libIOReport.dylib")?;
        let copy_channels: FnIoReportCopyChannelsInGroup =
            dylib.symbol(c"IOReportCopyChannelsInGroup")?;
        let create_sub: FnIoReportCreateSubscription =
            dylib.symbol(c"IOReportCreateSubscription")?;
        let create_samples: FnIoReportCreateSamples = dylib.symbol(c"IOReportCreateSamples")?;
        let create_delta: FnIoReportCreateSamplesDelta =
            dylib.symbol(c"IOReportCreateSamplesDelta")?;
        let channel_name: FnIoReportChannelGetChannelName =
            dylib.symbol(c"IOReportChannelGetChannelName")?;
        let channel_unit: FnIoReportChannelGetUnitLabel =
            dylib.symbol(c"IOReportChannelGetUnitLabel")?;
        let simple_int: FnIoReportSimpleGetIntegerValue =
            dylib.symbol(c"IOReportSimpleGetIntegerValue")?;

        let group = cf_str("Energy Model")?;
        // SAFETY: Valid `CFStringRef` energy group name returns owned `IOReport` channels dictionary.
        let channels =
            CfRef::from_owned(unsafe { copy_channels(group.as_ptr(), ptr::null(), 0, 0, 0) })?;
        let mut subbed_raw: CfMutableDictionaryRef = ptr::null_mut();
        // SAFETY: Creates `IOReport` subscription against `channels` and receives `subbed_raw`.
        let sub_raw = unsafe {
            create_sub(
                ptr::null(),
                channels.as_mut_ptr(),
                &raw mut subbed_raw,
                0,
                ptr::null(),
            )
        };
        let sub = CfRef::from_owned(sub_raw)?;
        let subbed = CfRef::from_owned(subbed_raw.cast_const())?;

        // SAFETY: Captures baseline sample `t0` so the next tick immediately produces valid deltas.
        let initial = CfRef::from_owned(unsafe {
            create_samples(sub.as_ptr(), subbed.as_mut_ptr(), ptr::null())
        });
        let prev_sample = initial.map(|s| (s, Instant::now()));

        Some(Self {
            prev_sample,
            subbed,
            sub,
            create_samples,
            create_delta,
            channel_name,
            channel_unit,
            simple_int,
            _dylib: dylib,
        })
    }

    pub(crate) fn sample_watts(&mut self, now: Instant) -> (Option<f32>, Option<f32>) {
        if self
            .prev_sample
            .as_ref()
            .is_some_and(|(_, prev_at)| now.duration_since(*prev_at).as_secs_f64() <= 0.005)
        {
            return (None, None);
        }

        // SAFETY: `self.sub` and `self.subbed` remain valid owned CF objects for `self`'s lifetime.
        let cur_raw = unsafe {
            (self.create_samples)(self.sub.as_ptr(), self.subbed.as_mut_ptr(), ptr::null())
        };
        let Some(cur) = CfRef::from_owned(cur_raw) else {
            return (None, None);
        };

        let Some((prev, prev_at)) = self.prev_sample.take() else {
            self.prev_sample = Some((cur, now));
            return (None, None);
        };

        let dt = now.duration_since(prev_at).as_secs_f64();
        // SAFETY: Both `prev` and `cur` are valid `IOReport` sample dictionaries.
        let delta_raw = unsafe { (self.create_delta)(prev.as_ptr(), cur.as_ptr(), ptr::null()) };
        self.prev_sample = Some((cur, now));

        let Some(delta_dict) = CfRef::from_owned(delta_raw) else {
            return (None, None);
        };
        self.extract_watts_from_delta(delta_dict.as_ptr(), dt)
    }

    fn extract_watts_from_delta(
        &self,
        delta_dict: CfDictionaryRef,
        dt_secs: f64,
    ) -> (Option<f32>, Option<f32>) {
        let Some(arr_ptr) = cf_dict_get(delta_dict, "IOReportChannels") else {
            return (None, None);
        };
        // SAFETY: Validates `arr_ptr` is a `CFArrayRef` before indexing.
        if unsafe { CFGetTypeID(arr_ptr) != CFArrayGetTypeID() } {
            return (None, None);
        }
        // SAFETY: Verified `arr_ptr` is a `CFArrayRef`.
        let count = unsafe { CFArrayGetCount(arr_ptr) };
        let mut pkg_cpu_watts = None;
        let mut gfx_watts = None;
        let mut gfx_fallback_watts = None;

        for idx in 0..count {
            // SAFETY: `idx` is within `0..count` for `CFArrayGetValueAtIndex`.
            let chan = unsafe { CFArrayGetValueAtIndex(arr_ptr, idx) };
            if chan.is_null() {
                continue;
            }
            // SAFETY: `chan` is an `IOReport` channel dictionary in the delta array.
            let name_ptr = unsafe { (self.channel_name)(chan) };
            let Some(name) = cf_to_string(name_ptr) else {
                continue;
            };
            // SAFETY: `chan` is an `IOReport` channel dictionary in the delta array.
            let unit_ptr = unsafe { (self.channel_unit)(chan) };
            let Some(unit) = cf_to_string(unit_ptr) else {
                continue;
            };
            // SAFETY: `chan` is an `IOReport` channel dictionary in the delta array.
            let val = unsafe { (self.simple_int)(chan, 0) };
            let Some(watts) = ioreport_energy_to_watts(val, &unit, dt_secs) else {
                continue;
            };

            match name.as_str() {
                "CPU Energy" => pkg_cpu_watts = Some(watts),
                "GPU Energy" => gfx_watts = Some(watts),
                "GPU" | "GPU0" if gfx_fallback_watts.is_none() => gfx_fallback_watts = Some(watts),
                _ => {}
            }
        }

        (pkg_cpu_watts, gfx_watts.or(gfx_fallback_watts))
    }
}

type FnHidClientCreate = unsafe extern "C" fn(CfAllocatorRef) -> *const c_void;
type FnHidClientSetMatching = unsafe extern "C" fn(*const c_void, CfDictionaryRef);
type FnHidClientCopyServices = unsafe extern "C" fn(*const c_void) -> CfArrayRef;
type FnHidServiceCopyProperty = unsafe extern "C" fn(*const c_void, CfStringRef) -> CfTypeRef;
type FnHidServiceCopyEvent = unsafe extern "C" fn(*const c_void, i64, i32, i64) -> *const c_void;
type FnHidEventGetFloatValue = unsafe extern "C" fn(*const c_void, u32) -> f64;

/// CPU and GPU die temperatures in degrees Celsius.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct MacosTempsRaw {
    pub(crate) cpu_celsius: Option<f32>,
    pub(crate) gpu_celsius: Option<f32>,
    pub(crate) gpu_junction: Option<f32>,
}

/// Dynamic `IOHIDEventSystemClient` die-temperature sampler resolved from `IOKit`.
pub(crate) struct HidTempSampler {
    client: CfRef,
    copy_services: FnHidClientCopyServices,
    copy_property: FnHidServiceCopyProperty,
    copy_event: FnHidServiceCopyEvent,
    event_float: FnHidEventGetFloatValue,
    _dylib: DylibHandle,
}

impl std::fmt::Debug for HidTempSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HidTempSampler").finish_non_exhaustive()
    }
}

impl HidTempSampler {
    pub(crate) fn try_new() -> Option<Self> {
        let dylib = DylibHandle::open(c"/System/Library/Frameworks/IOKit.framework/IOKit")?;
        let create_client: FnHidClientCreate = dylib.symbol(c"IOHIDEventSystemClientCreate")?;
        let set_matching: FnHidClientSetMatching =
            dylib.symbol(c"IOHIDEventSystemClientSetMatching")?;
        let copy_services: FnHidClientCopyServices =
            dylib.symbol(c"IOHIDEventSystemClientCopyServices")?;
        let copy_property: FnHidServiceCopyProperty =
            dylib.symbol(c"IOHIDServiceClientCopyProperty")?;
        let copy_event: FnHidServiceCopyEvent = dylib.symbol(c"IOHIDServiceClientCopyEvent")?;
        let event_float: FnHidEventGetFloatValue = dylib.symbol(c"IOHIDEventGetFloatValue")?;

        // SAFETY: Creates owned `IOHIDEventSystemClientRef` handle.
        let client = CfRef::from_owned(unsafe { create_client(K_CF_ALLOCATOR_DEFAULT) })?;
        // SAFETY: Creates mutable CF dictionary using standard CoreFoundation callback tables.
        let match_dict = CfRef::from_owned(unsafe {
            CFDictionaryCreateMutable(
                K_CF_ALLOCATOR_DEFAULT,
                2,
                (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
                (&raw const kCFTypeDictionaryValueCallBacks).cast(),
            )
            .cast_const()
        })?;
        let page_key = cf_str("PrimaryUsagePage")?;
        let page_val = cf_i32(0xff00)?;
        let usage_key = cf_str("PrimaryUsage")?;
        let usage_val = cf_i32(5)?;
        // SAFETY: Populates valid CFString/CFNumber entries inside owned `match_dict`.
        unsafe {
            CFDictionarySetValue(
                match_dict.as_mut_ptr(),
                page_key.as_ptr(),
                page_val.as_ptr(),
            );
            CFDictionarySetValue(
                match_dict.as_mut_ptr(),
                usage_key.as_ptr(),
                usage_val.as_ptr(),
            );
            set_matching(client.as_ptr(), match_dict.as_ptr());
        }

        Some(Self {
            client,
            copy_services,
            copy_property,
            copy_event,
            event_float,
            _dylib: dylib,
        })
    }

    pub(crate) fn sample_temps(&mut self) -> MacosTempsRaw {
        const EVENT_TYPE_TEMPERATURE: i64 = 15;
        const EVENT_FIELD_TEMPERATURE_LEVEL: u32 = 15 << 16;

        let mut out = MacosTempsRaw::default();
        // SAFETY: Returns +1 retained `CFArrayRef` of matching HID thermal services.
        let Some(services) =
            CfRef::from_owned(unsafe { (self.copy_services)(self.client.as_ptr()) })
        else {
            return out;
        };
        // SAFETY: Verifies `services` is a `CFArrayRef`.
        if unsafe { CFGetTypeID(services.as_ptr()) != CFArrayGetTypeID() } {
            return out;
        }
        let Some(prod_key) = cf_str("Product") else {
            return out;
        };

        let mut core_temp_sum = 0.0_f64;
        let mut core_temp_cnt = 0_u32;
        let mut gfx_temp_sum = 0.0_f64;
        let mut gfx_temp_cnt = 0_u32;
        let mut gfx_temp_max = 0.0_f32;

        // SAFETY: Verified `services` is a valid `CFArrayRef`.
        let count = unsafe { CFArrayGetCount(services.as_ptr()) };
        for idx in 0..count {
            // SAFETY: `idx` is within `0..count`.
            let svc = unsafe { CFArrayGetValueAtIndex(services.as_ptr(), idx) };
            if svc.is_null() {
                continue;
            }
            // SAFETY: `copy_property` returns +1 retained `CFTypeRef` for `Product`.
            let Some(name_ref) =
                CfRef::from_owned(unsafe { (self.copy_property)(svc, prod_key.as_ptr()) })
            else {
                continue;
            };
            let Some(name) = cf_to_string(name_ref.as_ptr()) else {
                continue;
            };
            let Some(kind) = classify_macos_temp_sensor(&name) else {
                continue;
            };
            // SAFETY: `copy_event` returns +1 retained temperature HID event when available.
            let Some(event) =
                CfRef::from_owned(unsafe { (self.copy_event)(svc, EVENT_TYPE_TEMPERATURE, 0, 0) })
            else {
                continue;
            };
            // SAFETY: `event` is a verified temperature event returned by `copy_event`.
            let temp = unsafe { (self.event_float)(event.as_ptr(), EVENT_FIELD_TEMPERATURE_LEVEL) };
            if !temp.is_finite() || !(1.0..=130.0).contains(&temp) {
                continue;
            }
            match kind {
                MacosTempKind::Cpu => {
                    core_temp_sum += temp;
                    core_temp_cnt = core_temp_cnt.saturating_add(1);
                }
                MacosTempKind::Gpu => {
                    gfx_temp_sum += temp;
                    gfx_temp_cnt = gfx_temp_cnt.saturating_add(1);
                    let temp_f32 = temp as f32;
                    if temp_f32 > gfx_temp_max {
                        gfx_temp_max = temp_f32;
                    }
                }
            }
        }

        if core_temp_cnt > 0 {
            out.cpu_celsius = Some((core_temp_sum / f64::from(core_temp_cnt)) as f32);
        }
        if gfx_temp_cnt > 0 {
            out.gpu_celsius = Some((gfx_temp_sum / f64::from(gfx_temp_cnt)) as f32);
            out.gpu_junction = Some(gfx_temp_max);
        }
        out
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SmcKeyDataVers {
    _major: u8,
    _minor: u8,
    _build: u8,
    _reserved: u8,
    _release: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SmcKeyDataPLimitData {
    _version: u16,
    _length: u16,
    _cpu_p_limit: u32,
    _gpu_p_limit: u32,
    _mem_p_limit: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SmcKeyDataKeyInfo {
    data_size: u32,
    data_type: u32,
    _data_attributes: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SmcKeyData {
    key: u32,
    _vers: SmcKeyDataVers,
    _p_limit_data: SmcKeyDataPLimitData,
    key_info: SmcKeyDataKeyInfo,
    result: u8,
    _status: u8,
    data8: u8,
    _data32: u32,
    bytes: [u8; 32],
}

const _: () = assert!(mem::size_of::<SmcKeyData>() == 80);
const _: () = assert!(offset_of!(SmcKeyData, bytes) == 48);

/// Optional `AppleSMC` sampler for fan RPM (`F0Ac`) and Intel fallback temperature keys.
#[derive(Debug)]
pub(crate) struct SmcSampler {
    conn: IoConnect,
}

impl SmcSampler {
    pub(crate) fn try_new() -> Option<Self> {
        // SAFETY: `IOServiceMatching` returns retained dictionary consumed by `IOServiceGetMatchingServices`.
        let matching = unsafe { IOServiceMatching(c"AppleSMC".as_ptr()) };
        if matching.is_null() {
            return None;
        }
        let mut iter: IoIteratorT = 0;
        // SAFETY: Consumes `matching` and enumerates `AppleSMC` services.
        if unsafe { IOServiceGetMatchingServices(K_IO_MAIN_PORT_DEFAULT, matching, &raw mut iter) }
            != 0
        {
            return None;
        }
        let _iter_guard = IoObject::new(iter)?;
        // SAFETY: `iter` is a live IOKit iterator.
        let svc = IoObject::new(unsafe { IOIteratorNext(iter) })?;
        let mut conn_id: IoConnectT = 0;
        // SAFETY: Opens user-space IOKit connection to `AppleSMC`.
        let kr = unsafe { IOServiceOpen(svc.0, mach_task_self_, 0, &raw mut conn_id) };
        if kr != 0 || conn_id == 0 {
            return None;
        }
        Some(Self {
            conn: IoConnect(conn_id),
        })
    }

    pub(crate) fn read_fan_rpm(&mut self) -> Option<u32> {
        let rpm = self.read_key(*b"F0Ac")?;
        (rpm.is_finite() && rpm > 0.0).then_some(rpm.round() as u32)
    }

    pub(crate) fn read_temp_c(&mut self, key: [u8; 4]) -> Option<f32> {
        let temp = self.read_key(key)?;
        (temp.is_finite() && (1.0..=130.0).contains(&temp)).then_some(temp)
    }

    fn read_key(&mut self, key: [u8; 4]) -> Option<f32> {
        const KERNEL_INDEX_SMC: u32 = 2;
        const SMC_CMD_READ_BYTES: u8 = 5;
        const SMC_CMD_READ_KEYINFO: u8 = 9;

        // SAFETY: Zero-initialized `#[repr(C)]` POD `SmcKeyData` buffer matches driver expectation.
        let mut input: SmcKeyData = unsafe { mem::zeroed() };
        // SAFETY: Zero-initialized `#[repr(C)]` POD `SmcKeyData` buffer matches driver expectation.
        let mut output: SmcKeyData = unsafe { mem::zeroed() };
        input.key = u32::from_be_bytes(key);
        input.data8 = SMC_CMD_READ_KEYINFO;

        let struct_size = mem::size_of::<SmcKeyData>();
        let mut out_size = struct_size;
        // SAFETY: Passes 80-byte input and output `SmcKeyData` structs to `AppleSMC` selector 2.
        let kr = unsafe {
            IOConnectCallStructMethod(
                self.conn.0,
                KERNEL_INDEX_SMC,
                (&raw const input).cast(),
                struct_size,
                (&raw mut output).cast(),
                &raw mut out_size,
            )
        };
        if kr != 0 || output.result != 0 {
            return None;
        }

        let data_size = output.key_info.data_size;
        let data_type = output.key_info.data_type.to_be_bytes();
        let len = usize::try_from(data_size).ok()?.min(output.bytes.len());
        if len == 0 {
            return None;
        }

        // SAFETY: Re-zeroes `#[repr(C)]` POD `SmcKeyData` structs before `SMC_CMD_READ_BYTES`.
        input = unsafe { mem::zeroed() };
        // SAFETY: Re-zeroes `#[repr(C)]` POD `SmcKeyData` structs before `SMC_CMD_READ_BYTES`.
        output = unsafe { mem::zeroed() };
        input.key = u32::from_be_bytes(key);
        input.key_info.data_size = data_size;
        input.data8 = SMC_CMD_READ_BYTES;

        out_size = struct_size;
        // SAFETY: Passes 80-byte input and output `SmcKeyData` structs to `AppleSMC` selector 2.
        let kr = unsafe {
            IOConnectCallStructMethod(
                self.conn.0,
                KERNEL_INDEX_SMC,
                (&raw const input).cast(),
                struct_size,
                (&raw mut output).cast(),
                &raw mut out_size,
            )
        };
        if kr != 0 || output.result != 0 {
            return None;
        }
        decode_smc_value(data_type, output.bytes.get(..len)?)
    }
}

/// Generates a hardware summary string using cached model identifier, core count, and RAM size.
pub(crate) fn format_hardware_summary(total_mem_bytes: u64, cores: usize) -> String {
    let brand = sysctl_string(c"machdep.cpu.brand_string")
        .or_else(|| sysctl_string(c"hw.model"))
        .unwrap_or_else(|| String::from("Apple Mac"));
    let ram_gib = total_mem_bytes / 1_073_741_824;
    if ram_gib > 0 {
        format!("{brand} · {cores}C · {ram_gib}G")
    } else {
        format!("{brand} · {cores}C")
    }
}

/// Queries OS version string cleanly via `kern.osproductversion`.
pub(crate) fn read_os_name() -> String {
    match sysctl_string(c"kern.osproductversion") {
        Some(ver) => format!("macOS {ver}"),
        None => String::from("macOS"),
    }
}
