// REASON(2026-12-11): Isolated macOS Mach/libproc/sysctl/IOKit/CoreFoundation FFI boundary (no safe std API exists).
#![allow(unsafe_code)]

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::{self, MaybeUninit, offset_of};
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

use crate::parsers::{
    MacosCpuEnergyState, MacosEnergyChannel, MacosProcArgs, MacosSmcPowerDomain, MacosTempKind,
    NetIfaceRaw, classify_macos_energy_channel, classify_macos_temp_sensor, decode_smc_value,
    ioreport_energy_to_watts, is_supported_smc_data_type, macos_iflist2_abi, parse_kern_procargs2,
    parse_macos_iflist2,
};

type CfAllocatorRef = *const c_void;
type CfTypeRef = *const c_void;
type CfStringRef = *const c_void;
type CfDictionaryRef = *const c_void;
type CfMutableDictionaryRef = *mut c_void;
type CfArrayRef = *const c_void;
type CfMutableArrayRef = *mut c_void;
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
    fn host_page_size(host: MachPort, out_page_size: *mut libc::vm_size_t) -> KernReturn;
    fn mach_port_deallocate(task: MachPort, name: MachPort) -> KernReturn;
    static mut mach_task_self_: MachPort;
}

fn current_mach_task() -> MachPort {
    // SAFETY: `mach_task_self_` is maintained by `libSystem`; volatile read avoids mutable static references.
    unsafe { ptr::read_volatile(&raw const mach_task_self_) }
}

// SAFETY: Official public Apple `CoreFoundation` framework API; owned pointers are wrapped in `CfRef`.
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFTypeArrayCallBacks: c_void;

    fn CFRetain(cf: CfTypeRef) -> CfTypeRef;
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
    fn CFDictionaryCreateMutableCopy(
        allocator: CfAllocatorRef,
        capacity: isize,
        the_dict: CfDictionaryRef,
    ) -> CfMutableDictionaryRef;
    fn CFDictionarySetValue(
        the_dict: CfMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    fn CFDictionaryGetValue(the_dict: CfDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayCreateMutable(
        allocator: CfAllocatorRef,
        capacity: isize,
        call_backs: *const c_void,
    ) -> CfMutableArrayRef;
    fn CFArrayAppendValue(the_array: CfMutableArrayRef, value: *const c_void);
    fn CFArrayGetCount(the_array: CfArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(the_array: CfArrayRef, idx: isize) -> *const c_void;
    fn CFDataGetTypeID() -> usize;
    fn CFDataGetLength(the_data: CfDataRef) -> isize;
    fn CFDataGetBytePtr(the_data: CfDataRef) -> *const u8;
}

// SAFETY: Official public Apple `IOKit` framework API; ports and iterators are wrapped in RAII guards.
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
    fn IOObjectConformsTo(object: IoObjectT, class_name: *const c_char) -> u32;
    fn IORegistryEntryCreateCFProperties(
        entry: IoObjectT,
        properties: *mut CfMutableDictionaryRef,
        allocator: CfAllocatorRef,
        options: u32,
    ) -> KernReturn;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObjectT,
        key: CfStringRef,
        allocator: CfAllocatorRef,
        options: u32,
    ) -> CfTypeRef;
    fn IORegistryEntryGetParentEntry(
        entry: IoObjectT,
        plane: *const c_char,
        parent: *mut IoObjectT,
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

    fn retain_from(ptr: CfTypeRef) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a non-null CoreFoundation object whose extra retain is owned by `Self`.
        let retained = unsafe { CFRetain(ptr) };
        Self::from_owned(retained)
    }

    fn as_ptr(&self) -> CfTypeRef {
        self.0.as_ptr().cast_const()
    }

    fn as_mut_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an exclusively owned `CoreFoundation` object with a +1 retain count.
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
        // SAFETY: `self.0` is a valid non-zero `IOKit` object handle obtained from `IOKit` Create/Next APIs.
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
            let task = current_mach_task();
            // SAFETY: `task` is our task port and `self.0` was obtained from `mach_host_self`.
            unsafe {
                let _ = mach_port_deallocate(task, self.0);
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

    // SAFETY: Caller must provide the exact C `extern "C" fn` signature `T` and ensure no returned pointer outlives `self`.
    unsafe fn symbol<T: Copy>(&self, name: &CStr) -> Option<T> {
        const {
            assert!(mem::size_of::<T>() == mem::size_of::<*mut c_void>());
            assert!(mem::align_of::<T>() <= mem::align_of::<*mut c_void>());
        }
        // SAFETY: `self.0` is a live `dlopen` handle and `name` is a NUL-terminated symbol name.
        let sym = unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) };
        if sym.is_null() {
            return None;
        }
        // SAFETY: `T` matches pointer size/alignment and caller guarantees its C ABI signature.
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
        let enc = K_CF_STRING_ENCODING_UTF8;
        // SAFETY: Verified `ptr` is a `CFStringRef`.
        let max_bytes = unsafe { CFStringGetMaximumSizeForEncoding(char_len, enc) };
        let cap = usize::try_from(max_bytes.saturating_add(1)).ok()?.min(8192);
        let buf_len = isize::try_from(cap).ok()?;
        let mut buf: Vec<c_char> = vec![0; cap];
        // SAFETY: `buf` has `buf_len` writable bytes for `CFStringGetCString`.
        let ok = unsafe { CFStringGetCString(ptr, buf.as_mut_ptr(), buf_len, enc) };
        if ok == 0 {
            return None;
        }
        let byte_slice: Vec<u8> = buf
            .iter()
            .take_while(|&&ch| ch != 0)
            .map(|&ch| ch.cast_unsigned())
            .collect();
        let text = String::from_utf8_lossy(&byte_slice).trim().to_string();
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

fn cf_dict_get_key(dict: CfDictionaryRef, key: &CfRef) -> Option<CfTypeRef> {
    if dict.is_null() {
        return None;
    }
    // SAFETY: Both `dict` and `key` are valid `CoreFoundation` references.
    let val = unsafe { CFDictionaryGetValue(dict, key.as_ptr()) };
    (!val.is_null()).then_some(val)
}

fn cf_dict_get(dict: CfDictionaryRef, key: &str) -> Option<CfTypeRef> {
    let cf_key = cf_str(key)?;
    cf_dict_get_key(dict, &cf_key)
}

fn cf_dict_str(dict: CfDictionaryRef, key: &str) -> Option<String> {
    cf_dict_get(dict, key).and_then(cf_to_string)
}

fn cf_number_to_u64(val: CfTypeRef) -> Option<u64> {
    if val.is_null() {
        return None;
    }
    // SAFETY: `val` is a non-null `CFTypeRef`.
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

fn cf_dict_u64_key(dict: CfDictionaryRef, key: &CfRef) -> Option<u64> {
    cf_dict_get_key(dict, key).and_then(cf_number_to_u64)
}

fn cf_val_u64_or_le_data(val: CfTypeRef) -> Option<u64> {
    if val.is_null() {
        return None;
    }
    // SAFETY: `val` is a non-null `CFTypeRef`.
    let type_id = unsafe { CFGetTypeID(val) };
    // SAFETY: `CFNumberGetTypeID` returns a process-constant type tag.
    if type_id == unsafe { CFNumberGetTypeID() } {
        return cf_number_to_u64(val);
    }
    // SAFETY: `CFDataGetTypeID` returns a process-constant type tag.
    if type_id != unsafe { CFDataGetTypeID() } {
        return None;
    }
    // SAFETY: Verified `val` is a `CFDataRef`.
    let raw_len = unsafe { CFDataGetLength(val) };
    let len = usize::try_from(raw_len).ok()?;
    if len != 4 && len != 8 {
        return None;
    }
    // SAFETY: Verified `val` is a `CFDataRef` with length `4` or `8`.
    let data_ptr = unsafe { CFDataGetBytePtr(val) };
    if data_ptr.is_null() {
        return None;
    }
    // SAFETY: `data_ptr` points to `len` readable bytes owned by `CFDataRef`.
    let bytes = unsafe { std::slice::from_raw_parts(data_ptr, len) };
    if let Ok(raw32) = <[u8; 4]>::try_from(bytes) {
        Some(u64::from(u32::from_le_bytes(raw32)))
    } else if let Ok(raw64) = <[u8; 8]>::try_from(bytes) {
        Some(u64::from_le_bytes(raw64))
    } else {
        None
    }
}

fn cf_dict_u64_or_le_data_key(dict: CfDictionaryRef, key: &CfRef) -> Option<u64> {
    cf_dict_get_key(dict, key).and_then(cf_val_u64_or_le_data)
}

fn cf_dict_vram_bytes_keys(
    dict: CfDictionaryRef,
    total_mb: &CfRef,
    total_size: &CfRef,
) -> Option<u64> {
    cf_dict_u64_or_le_data_key(dict, total_mb)
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .filter(|&bytes| bytes > 0)
        .or_else(|| cf_dict_u64_or_le_data_key(dict, total_size).filter(|&bytes| bytes > 0))
}

fn cf_dict_f32_key(dict: CfDictionaryRef, key: &CfRef) -> Option<f32> {
    let val = cf_dict_get_key(dict, key)?;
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

fn io_entry_properties(entry: &IoObject) -> Option<CfRef> {
    let mut props: CfMutableDictionaryRef = ptr::null_mut();
    // SAFETY: `entry.0` is an active owned `IOKit` registry entry; `props` receives a +1 CF dictionary.
    let kr = unsafe {
        IORegistryEntryCreateCFProperties(entry.0, &raw mut props, K_CF_ALLOCATOR_DEFAULT, 0)
    };
    if kr != 0 {
        return None;
    }
    CfRef::from_owned(props.cast_const())
}

fn io_entry_property_key(entry: &IoObject, key: &CfRef) -> Option<CfRef> {
    // SAFETY: `entry.0` is an active owned `IOKit` registry entry and `key` is a valid `CFStringRef`.
    let raw = unsafe {
        IORegistryEntryCreateCFProperty(entry.0, key.as_ptr(), K_CF_ALLOCATOR_DEFAULT, 0)
    };
    CfRef::from_owned(raw)
}

fn io_entry_property(entry: &IoObject, key: &str) -> Option<CfRef> {
    let cf_key = cf_str(key)?;
    io_entry_property_key(entry, &cf_key)
}

fn io_entry_str(entry: &IoObject, key: &str) -> Option<String> {
    io_entry_property(entry, key).and_then(|prop| cf_to_string(prop.as_ptr()))
}

fn io_entry_vram_bytes_keys(entry: &IoObject, total_mb: &CfRef, total_size: &CfRef) -> Option<u64> {
    io_entry_property_key(entry, total_mb)
        .and_then(|prop| cf_val_u64_or_le_data(prop.as_ptr()))
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .filter(|&bytes| bytes > 0)
        .or_else(|| {
            io_entry_property_key(entry, total_size)
                .and_then(|prop| cf_val_u64_or_le_data(prop.as_ptr()))
                .filter(|&bytes| bytes > 0)
        })
}

fn copy_c_char_into_stack(buf: &[c_char], out: &mut [u8; 32]) -> u8 {
    let mut len = 0_usize;
    for &ch in buf {
        if ch == 0 || len >= out.len() {
            break;
        }
        if let Some(slot) = out.get_mut(len) {
            *slot = ch.cast_unsigned();
        }
        len += 1;
    }
    len as u8
}

fn copy_proc_name(pbi_name: &[c_char], pbi_comm: &[c_char]) -> ([u8; 32], u8) {
    let mut name_buf = [0_u8; 32];
    let mut name_len = copy_c_char_into_stack(pbi_name, &mut name_buf);
    if name_len == 0 {
        name_len = copy_c_char_into_stack(pbi_comm, &mut name_buf);
    }
    (name_buf, name_len)
}

/// Returns current effective user ID cleanly without heap allocation.
pub(crate) fn current_euid() -> u32 {
    // SAFETY: `geteuid` is an infallible POSIX getter.
    unsafe { libc::geteuid() }
}

/// Returns host name reported by POSIX `gethostname` without requiring NUL termination guarantees.
pub(crate) fn hostname() -> Option<String> {
    let mut buf: [c_char; 256] = [0; 256];
    // SAFETY: `buf` provides 256 writable bytes for `gethostname`.
    let ret = unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len()) };
    if ret != 0 {
        return None;
    }
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&ch| ch != 0)
        .map(|&ch| ch.cast_unsigned())
        .collect();
    let text = String::from_utf8_lossy(&bytes).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Reads a string `sysctl` value by NUL-terminated MIB name.
pub(crate) fn sysctl_string(name: &CStr) -> Option<String> {
    let mut size = 0_usize;
    // SAFETY: Querying size of `name` sysctl string safely passes null output buffer.
    let probe = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            ptr::null_mut(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    };
    if probe != 0 || size == 0 || size > 4096 {
        return None;
    }
    let mut buf = vec![0_u8; size];
    // SAFETY: `buf` holds `size` writable bytes matching the preceding `sysctlbyname` probe.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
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
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut val).cast(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    match size {
        4 => Some(u64::from(val as u32)),
        8 => Some(val),
        _ => None,
    }
}

/// Pre-resolved numeric `sysctl` MIB avoiding repeated name-to-MIB kernel lookups on warm ticks.
#[derive(Debug, Clone)]
pub(crate) struct SysctlMib {
    mib: [c_int; 8],
    len: usize,
}

impl SysctlMib {
    pub(crate) fn resolve(name: &CStr) -> Option<Self> {
        let mut mib = [0_i32; 8];
        let mut len = mib.len();
        // SAFETY: `name` is NUL-terminated and `mib` holds `len` writable `c_int` slots.
        let rc = unsafe { libc::sysctlnametomib(name.as_ptr(), mib.as_mut_ptr(), &raw mut len) };
        (rc == 0 && len > 0 && len <= mib.len()).then_some(Self { mib, len })
    }

    pub(crate) fn read_i32(&self) -> Option<i32> {
        let mut mib = self.mib;
        let namelen = u32::try_from(self.len).ok()?;
        let mut val = 0_i32;
        let mut size = mem::size_of::<i32>();
        // SAFETY: `mib` contains `namelen` initialized elements resolved from `sysctlnametomib`.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                namelen,
                (&raw mut val).cast(),
                &raw mut size,
                ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && size == mem::size_of::<i32>()).then_some(val)
    }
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

/// Queries the kernel VM page size matching `host_statistics64` (even under Rosetta 2 translation).
pub(crate) fn host_page_size_bytes(host: &MachHostPort) -> Option<u64> {
    let mut page_sz: libc::vm_size_t = 0;
    // SAFETY: `host.0` is an active host port and `page_sz` is writable stack storage.
    let kr = unsafe { host_page_size(host.0, &raw mut page_sz) };
    if kr != 0 {
        return None;
    }
    u64::try_from(page_sz).ok().filter(|&p| p > 0)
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
    let task = current_mach_task();
    // SAFETY: Matches the Mach VM region allocated by `host_processor_info`.
    unsafe {
        let _ = libc::vm_deallocate(task, info_ptr.addr(), vm_size);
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
    let min_bytes = offset_of!(libc::vm_statistics64, internal_page_count)
        .saturating_add(mem::size_of::<libc::natural_t>());
    let returned_bytes = usize::try_from(count)
        .unwrap_or(0)
        .saturating_mul(mem::size_of::<libc::integer_t>());
    if returned_bytes < min_bytes {
        return Err(String::from(
            "host_statistics64 returned truncated vm_statistics64",
        ));
    }
    // SAFETY: Kernel populated at least `min_bytes` of `vm_statistics64`; copy packed fields by value.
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

const _: () = {
    assert!(mem::size_of::<libc::if_msghdr2>() == macos_iflist2_abi::IF_MSGHDR2_SIZE);
    assert!(libc::RTM_IFINFO2 == macos_iflist2_abi::RTM_IFINFO2 as c_int);
    assert!(libc::IFF_LOOPBACK == macos_iflist2_abi::IFF_LOOPBACK);
    assert!(libc::AF_LINK == macos_iflist2_abi::AF_LINK as c_int);
    assert!(offset_of!(libc::if_msghdr2, ifm_type) == macos_iflist2_abi::IFM_TYPE_OFF);
    assert!(offset_of!(libc::if_msghdr2, ifm_flags) == macos_iflist2_abi::IFM_FLAGS_OFF);
    assert!(offset_of!(libc::if_msghdr2, ifm_snd_drops) == macos_iflist2_abi::IFM_SND_DROPS_OFF);
    assert!(offset_of!(libc::if_msghdr2, ifm_data) == macos_iflist2_abi::IFM_DATA_OFF);
    assert!(
        macos_iflist2_abi::IFM_DATA_OFF + offset_of!(libc::if_data64, ifi_ierrors)
            == macos_iflist2_abi::IFI_IERRORS_OFF
    );
    assert!(
        macos_iflist2_abi::IFM_DATA_OFF + offset_of!(libc::if_data64, ifi_oerrors)
            == macos_iflist2_abi::IFI_OERRORS_OFF
    );
    assert!(
        macos_iflist2_abi::IFM_DATA_OFF + offset_of!(libc::if_data64, ifi_ibytes)
            == macos_iflist2_abi::IFI_IBYTES_OFF
    );
    assert!(
        macos_iflist2_abi::IFM_DATA_OFF + offset_of!(libc::if_data64, ifi_obytes)
            == macos_iflist2_abi::IFI_OBYTES_OFF
    );
    assert!(
        macos_iflist2_abi::IFM_DATA_OFF + offset_of!(libc::if_data64, ifi_iqdrops)
            == macos_iflist2_abi::IFI_IQDROPS_OFF
    );
    assert!(offset_of!(libc::sockaddr_dl, sdl_family) == macos_iflist2_abi::SDL_FAMILY_OFF);
    assert!(offset_of!(libc::sockaddr_dl, sdl_nlen) == macos_iflist2_abi::SDL_NLEN_OFF);
    assert!(offset_of!(libc::sockaddr_dl, sdl_data) == macos_iflist2_abi::SDL_DATA_OFF);
};

/// Reads 64-bit interface traffic counters from `NET_RT_IFLIST2` skipping loopback and virtual interfaces.
///
/// Reuses `scratch` to avoid per-tick allocation and issues a single `sysctl` call once warm.
pub(crate) fn read_net_ifaces_with_scratch(scratch: &mut Vec<u8>) -> Vec<NetIfaceRaw> {
    const MIN_WARM_CAP: usize = 8_192;
    const MAX_CAP: usize = 4 * 1024 * 1024;

    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    if scratch.len() >= MIN_WARM_CAP {
        let mut actual_len = scratch.len();
        // SAFETY: `scratch` provides `actual_len` writable bytes for `NET_RT_IFLIST2`.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                6,
                scratch.as_mut_ptr().cast(),
                &raw mut actual_len,
                ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            return parse_macos_iflist2(
                scratch.get(..actual_len.min(scratch.len())).unwrap_or(&[]),
            );
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOMEM) {
            return Vec::new();
        }
    }

    let mut len = 0_usize;
    // SAFETY: Null output buffer probes routing table size for `NET_RT_IFLIST2`.
    let probe = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            ptr::null_mut(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if probe != 0 || len == 0 {
        return Vec::new();
    }

    let cap = len.saturating_add(1024).clamp(MIN_WARM_CAP, MAX_CAP);
    scratch.resize(cap, 0);
    let mut actual_len = scratch.len();
    // SAFETY: `scratch` provides `actual_len` writable bytes for `NET_RT_IFLIST2`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            scratch.as_mut_ptr().cast(),
            &raw mut actual_len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Vec::new();
    }

    parse_macos_iflist2(scratch.get(..actual_len.min(scratch.len())).unwrap_or(&[]))
}

const IOKIT_TOPOLOGY_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// Cumulative I/O counters for one physical `IOBlockStorageDriver` service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacosBlockDevRaw {
    pub(crate) entry_id: u64,
    pub(crate) read_bytes: u64,
    pub(crate) write_bytes: u64,
    pub(crate) read_ops: u64,
    pub(crate) write_ops: u64,
    pub(crate) total_time_ns: u64,
}

fn is_virtual_block_driver(driver_entry: &IoObject) -> bool {
    let mut parent_raw: IoObjectT = 0;
    // SAFETY: Queries parent entry on the `IOService` plane; non-zero return means no parent.
    let kr = unsafe {
        IORegistryEntryGetParentEntry(driver_entry.0, c"IOService".as_ptr(), &raw mut parent_raw)
    };
    let Some(parent) = (kr == 0).then(|| IoObject::new(parent_raw)).flatten() else {
        return false;
    };
    // SAFETY: `parent.0` is an open `IOKit` object checked for disk-image superclass conformance.
    let is_dmg_out = unsafe {
        IOObjectConformsTo(parent.0, c"IODiskImageBlockStorageDeviceOutKernel".as_ptr()) != 0
    };
    // SAFETY: `parent.0` is an open `IOKit` object checked for HDIX disk-image driver conformance.
    let is_hdix = unsafe { IOObjectConformsTo(parent.0, c"IOHDIXHDDrive".as_ptr()) != 0 };
    if is_dmg_out || is_hdix {
        return true;
    }
    let Some(props) = io_entry_properties(&parent) else {
        return false;
    };
    let Some(proto) = cf_dict_get(props.as_ptr(), "Protocol Characteristics") else {
        return false;
    };
    // SAFETY: Validates `proto` is a `CFDictionaryRef` before reading keys.
    if unsafe { CFGetTypeID(proto) != CFDictionaryGetTypeID() } {
        return false;
    }
    cf_dict_str(proto, "Physical Interconnect Location")
        .is_some_and(|loc| matches!(loc.as_str(), "File" | "Virtual"))
}

struct StorageCfKeys {
    statistics: CfRef,
    bytes_read: CfRef,
    bytes_write: CfRef,
    ops_read: CfRef,
    ops_write: CfRef,
    time_read: CfRef,
    time_write: CfRef,
}

impl StorageCfKeys {
    fn new() -> Option<Self> {
        Some(Self {
            statistics: cf_str("Statistics")?,
            bytes_read: cf_str("Bytes (Read)")?,
            bytes_write: cf_str("Bytes (Write)")?,
            ops_read: cf_str("Operations (Read)")?,
            ops_write: cf_str("Operations (Write)")?,
            time_read: cf_str("Total Time (Read)")?,
            time_write: cf_str("Total Time (Write)")?,
        })
    }
}

struct CachedBlockDriver {
    entry_id: u64,
    svc: IoObject,
}

/// Caches physical `IOBlockStorageDriver` `IoObject` handles and pre-created CF keys so warm
/// ticks call only `IORegistryEntryCreateCFProperty("Statistics")` without re-matching `IOKit`.
#[derive(Default)]
pub(crate) struct StorageDriverCache {
    drivers: Vec<CachedBlockDriver>,
    keys: Option<StorageCfKeys>,
    last_discovery: Option<Instant>,
}

// SAFETY: `StorageDriverCache` exclusively owns its Mach `IOKit` handles and immutable `CFStringRef`
// keys and only mutates them under `&mut self` on the collector thread.
unsafe impl Send for StorageDriverCache {}

impl std::fmt::Debug for StorageDriverCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageDriverCache")
            .field("driver_count", &self.drivers.len())
            .field("has_keys", &self.keys.is_some())
            .finish_non_exhaustive()
    }
}

impl StorageDriverCache {
    fn refresh(&mut self, now: Instant) {
        if self.keys.is_none() {
            self.keys = StorageCfKeys::new();
        }
        let Some(keys) = self.keys.as_ref() else {
            return;
        };
        let stats_key = &keys.statistics;
        // SAFETY: Static C string passed to `IOServiceMatching`; reference ownership passes to `IOServiceGetMatchingServices`.
        let matching = unsafe { IOServiceMatching(c"IOBlockStorageDriver".as_ptr()) };
        if matching.is_null() {
            return;
        }
        let mut iter: IoIteratorT = 0;
        let port = K_IO_MAIN_PORT_DEFAULT;
        // SAFETY: Consumes `matching` reference and populates `iter`.
        if unsafe { IOServiceGetMatchingServices(port, matching, &raw mut iter) } != 0 {
            return;
        }
        let Some(_iter_guard) = IoObject::new(iter) else {
            return;
        };
        let mut next = Vec::new();
        loop {
            // SAFETY: `iter` is an active `IOKit` iterator kept alive by `_iter_guard`.
            let handle = unsafe { IOIteratorNext(iter) };
            let Some(svc) = IoObject::new(handle) else {
                break;
            };
            if is_virtual_block_driver(&svc) {
                continue;
            }
            let mut entry_id = 0_u64;
            // SAFETY: `svc.0` is a valid `IOKit` registry entry.
            if unsafe { IORegistryEntryGetRegistryEntryID(svc.0, &raw mut entry_id) } != 0 {
                continue;
            }
            let has_stats = io_entry_property_key(&svc, stats_key).is_some_and(|prop| {
                // SAFETY: `prop` is a non-null owned `CFTypeRef`.
                unsafe { CFGetTypeID(prop.as_ptr()) == CFDictionaryGetTypeID() }
            });
            if has_stats {
                next.push(CachedBlockDriver { entry_id, svc });
            }
        }
        self.drivers = next;
        self.last_discovery = Some(now);
    }

    pub(crate) fn read(&mut self, now: Instant) -> Vec<MacosBlockDevRaw> {
        let mut refreshed = false;
        if self
            .last_discovery
            .is_none_or(|at| now.duration_since(at) >= IOKIT_TOPOLOGY_REFRESH_INTERVAL)
        {
            self.refresh(now);
            refreshed = true;
        }
        if self.keys.is_none() {
            self.keys = StorageCfKeys::new();
        }
        let Some(keys) = self.keys.as_ref() else {
            return Vec::new();
        };
        let (devs, stale) = read_cached_block_drivers(&self.drivers, keys);
        if stale && !refreshed {
            self.refresh(now);
            let Some(keys) = self.keys.as_ref() else {
                return Vec::new();
            };
            return read_cached_block_drivers(&self.drivers, keys).0;
        }
        devs
    }
}

fn read_cached_block_drivers(
    drivers: &[CachedBlockDriver],
    keys: &StorageCfKeys,
) -> (Vec<MacosBlockDevRaw>, bool) {
    let mut devs = Vec::with_capacity(drivers.len());
    let mut stale = false;
    for drv in drivers {
        let Some(stats_ref) = io_entry_property_key(&drv.svc, &keys.statistics) else {
            stale = true;
            continue;
        };
        let stats_ptr = stats_ref.as_ptr();
        // SAFETY: `stats_ptr` is a non-null `CFTypeRef` owned by `stats_ref`.
        if unsafe { CFGetTypeID(stats_ptr) != CFDictionaryGetTypeID() } {
            stale = true;
            continue;
        }
        devs.push(MacosBlockDevRaw {
            entry_id: drv.entry_id,
            read_bytes: cf_dict_u64_key(stats_ptr, &keys.bytes_read).unwrap_or(0),
            write_bytes: cf_dict_u64_key(stats_ptr, &keys.bytes_write).unwrap_or(0),
            read_ops: cf_dict_u64_key(stats_ptr, &keys.ops_read).unwrap_or(0),
            write_ops: cf_dict_u64_key(stats_ptr, &keys.ops_write).unwrap_or(0),
            total_time_ns: cf_dict_u64_key(stats_ptr, &keys.time_read)
                .unwrap_or(0)
                .saturating_add(cf_dict_u64_key(stats_ptr, &keys.time_write).unwrap_or(0)),
        });
    }
    (devs, stale)
}

/// Raw GPU device telemetry extracted from `IOAccelerator`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MacosGpuRaw {
    pub(crate) name: String,
    pub(crate) busy_pct: f32,
    pub(crate) vram_used: u64,
    pub(crate) vram_total: Option<u64>,
}

struct GpuCfKeys {
    perf_stats: CfRef,
    dev_util: CfRef,
    renderer_util: CfRef,
    tiler_util: CfRef,
    in_use_sys: CfRef,
    in_use_sys_drv: CfRef,
    vram_used_bytes: CfRef,
    alloc_sys: CfRef,
    vram_total_mb: CfRef,
    vram_total_size: CfRef,
}

impl GpuCfKeys {
    fn new() -> Option<Self> {
        Some(Self {
            perf_stats: cf_str("PerformanceStatistics")?,
            dev_util: cf_str("Device Utilization %")?,
            renderer_util: cf_str("Renderer Utilization %")?,
            tiler_util: cf_str("Tiler Utilization %")?,
            in_use_sys: cf_str("In use system memory")?,
            in_use_sys_drv: cf_str("In use system memory (driver)")?,
            vram_used_bytes: cf_str("vramUsedBytes")?,
            alloc_sys: cf_str("Alloc system memory")?,
            vram_total_mb: cf_str("VRAM,totalMB")?,
            vram_total_size: cf_str("VRAM,totalsize")?,
        })
    }
}

struct CachedGpuAccelerator {
    svc: IoObject,
    name: String,
    static_vram_total: Option<u64>,
    has_perf_stats: bool,
}

/// Caches `IOAccelerator` `IoObject` handles and static GPU metadata (`model`, static VRAM size)
/// so warm ticks query only `PerformanceStatistics`.
#[derive(Default)]
pub(crate) struct GpuAcceleratorCache {
    accelerators: Vec<CachedGpuAccelerator>,
    keys: Option<GpuCfKeys>,
    last_discovery: Option<Instant>,
}

// SAFETY: `GpuAcceleratorCache` exclusively owns its Mach `IOKit` handles and immutable `CFStringRef`
// keys and only mutates them under `&mut self` on the collector thread.
unsafe impl Send for GpuAcceleratorCache {}

impl std::fmt::Debug for GpuAcceleratorCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuAcceleratorCache")
            .field("accelerator_count", &self.accelerators.len())
            .field("has_keys", &self.keys.is_some())
            .finish_non_exhaustive()
    }
}

impl GpuAcceleratorCache {
    fn refresh(&mut self, now: Instant) {
        if self.keys.is_none() {
            self.keys = GpuCfKeys::new();
        }
        let Some(keys) = self.keys.as_ref() else {
            return;
        };
        // SAFETY: Static C string passed to `IOServiceMatching`; reference ownership passes to `IOServiceGetMatchingServices`.
        let matching = unsafe { IOServiceMatching(c"IOAccelerator".as_ptr()) };
        if matching.is_null() {
            return;
        }
        let mut iter: IoIteratorT = 0;
        let port = K_IO_MAIN_PORT_DEFAULT;
        // SAFETY: Consumes `matching` reference and populates `iter`.
        if unsafe { IOServiceGetMatchingServices(port, matching, &raw mut iter) } != 0 {
            return;
        }
        let Some(_iter_guard) = IoObject::new(iter) else {
            return;
        };
        let mut next = Vec::new();
        loop {
            // SAFETY: `iter` is kept alive by `_iter_guard`.
            let handle = unsafe { IOIteratorNext(iter) };
            let Some(svc) = IoObject::new(handle) else {
                break;
            };
            let parent_pci = {
                let mut parent_raw: IoObjectT = 0;
                // SAFETY: Queries direct `IOService` parent entry; non-zero return means no parent.
                let kr = unsafe {
                    IORegistryEntryGetParentEntry(svc.0, c"IOService".as_ptr(), &raw mut parent_raw)
                };
                (kr == 0)
                    .then(|| IoObject::new(parent_raw))
                    .flatten()
                    .filter(|parent| {
                        // SAFETY: `parent.0` is an open `IOKit` object checked for `IOPCIDevice` conformance.
                        unsafe { IOObjectConformsTo(parent.0, c"IOPCIDevice".as_ptr()) != 0 }
                    })
            };
            let name = io_entry_str(&svc, "model")
                .or_else(|| parent_pci.as_ref().and_then(|p| io_entry_str(p, "model")))
                .or_else(|| io_entry_str(&svc, "IOName"))
                .or_else(|| io_entry_str(&svc, "IOClass"))
                .unwrap_or_else(|| String::from("Apple GPU"));
            let static_vram_total =
                io_entry_vram_bytes_keys(&svc, &keys.vram_total_mb, &keys.vram_total_size).or_else(
                    || {
                        parent_pci.as_ref().and_then(|p| {
                            io_entry_vram_bytes_keys(p, &keys.vram_total_mb, &keys.vram_total_size)
                        })
                    },
                );
            let has_perf_stats = io_entry_property_key(&svc, &keys.perf_stats).is_some_and(|p| {
                // SAFETY: `p` is a non-null owned `CFTypeRef`.
                unsafe { CFGetTypeID(p.as_ptr()) == CFDictionaryGetTypeID() }
            });
            next.push(CachedGpuAccelerator {
                svc,
                name,
                static_vram_total,
                has_perf_stats,
            });
        }
        self.accelerators = next;
        self.last_discovery = Some(now);
    }

    pub(crate) fn read(&mut self, now: Instant) -> Vec<MacosGpuRaw> {
        let mut refreshed = false;
        if self
            .last_discovery
            .is_none_or(|at| now.duration_since(at) >= IOKIT_TOPOLOGY_REFRESH_INTERVAL)
        {
            self.refresh(now);
            refreshed = true;
        }
        if self.keys.is_none() {
            self.keys = GpuCfKeys::new();
        }
        let Some(keys) = self.keys.as_ref() else {
            return Vec::new();
        };
        let (gpus, stale) = read_cached_gpu_accelerators(&self.accelerators, keys);
        if stale && !refreshed {
            self.refresh(now);
            let Some(keys) = self.keys.as_ref() else {
                return Vec::new();
            };
            return read_cached_gpu_accelerators(&self.accelerators, keys).0;
        }
        gpus
    }
}

fn read_cached_gpu_accelerators(
    accelerators: &[CachedGpuAccelerator],
    keys: &GpuCfKeys,
) -> (Vec<MacosGpuRaw>, bool) {
    let mut gpus = Vec::with_capacity(accelerators.len());
    let mut stale = false;
    for acc in accelerators {
        let stats_ref = io_entry_property_key(&acc.svc, &keys.perf_stats).filter(|prop| {
            // SAFETY: Non-null `CFTypeRef` check against `CFDictionaryGetTypeID`.
            unsafe { CFGetTypeID(prop.as_ptr()) == CFDictionaryGetTypeID() }
        });
        if acc.has_perf_stats && stats_ref.is_none() {
            stale = true;
            continue;
        }
        let (busy_pct, vram_used, stats_total) = if let Some(sref) = &stats_ref {
            let sdict = sref.as_ptr();
            let busy = cf_dict_f32_key(sdict, &keys.dev_util)
                .or_else(|| cf_dict_f32_key(sdict, &keys.renderer_util))
                .or_else(|| cf_dict_f32_key(sdict, &keys.tiler_util))
                .unwrap_or(0.0);
            let used = cf_dict_u64_key(sdict, &keys.in_use_sys)
                .or_else(|| cf_dict_u64_key(sdict, &keys.in_use_sys_drv))
                .or_else(|| cf_dict_u64_key(sdict, &keys.vram_used_bytes))
                .or_else(|| cf_dict_u64_key(sdict, &keys.alloc_sys))
                .unwrap_or(0);
            let total = cf_dict_vram_bytes_keys(sdict, &keys.vram_total_mb, &keys.vram_total_size);
            (busy, used, total)
        } else {
            (0.0, 0, None)
        };
        gpus.push(MacosGpuRaw {
            name: acc.name.clone(),
            busy_pct,
            vram_used,
            vram_total: stats_total.or(acc.static_vram_total),
        });
    }
    (gpus, stale)
}

/// Raw process counters gathered from `libproc` with stack-buffered name and explicit privilege status.
#[derive(Debug, Clone)]
pub(crate) struct MacosProcRaw {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) start_tvsec: u64,
    pub(crate) start_tvusec: u64,
    name_buf: [u8; 32],
    name_len: u8,
    pub(crate) cpu_time_raw: Option<u64>,
    pub(crate) rss_bytes: u64,
    pub(crate) io_bytes_total: Option<u64>,
    pub(crate) runnable_threads: u32,
    pub(crate) task_denied: bool,
}

impl MacosProcRaw {
    pub(crate) fn name_bytes(&self) -> ([u8; 32], u8) {
        (self.name_buf, self.name_len)
    }

    pub(crate) fn name_cow(&self) -> Cow<'_, str> {
        let len = usize::from(self.name_len).min(self.name_buf.len());
        match self.name_buf.get(..len) {
            Some(bytes) if !bytes.is_empty() => String::from_utf8_lossy(bytes),
            _ => Cow::Owned(format!("pid-{}", self.pid)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_data(pid: u32, name: &str, cpu_time_raw: Option<u64>) -> Self {
        let mut name_buf = [0_u8; 32];
        let raw = name.as_bytes();
        let len = raw.len().min(name_buf.len());
        if let (Some(dst), Some(src)) = (name_buf.get_mut(..len), raw.get(..len)) {
            dst.copy_from_slice(src);
        }
        Self {
            pid,
            ppid: 1,
            start_tvsec: 1000,
            start_tvusec: 0,
            name_buf,
            name_len: len as u8,
            cpu_time_raw,
            rss_bytes: 1024 * 1024,
            io_bytes_total: None,
            runnable_threads: 0,
            task_denied: false,
        }
    }
}

/// Process counters and identity fingerprints obtained from a single `proc_pid_rusage(RUSAGE_INFO_V2)` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacosProcRusage {
    pub(crate) start_abstime: u64,
    pub(crate) exit_abstime: u64,
    pub(crate) uuid: [u8; 16],
    pub(crate) cpu_time_raw: u64,
    pub(crate) rss_bytes: u64,
    pub(crate) io_bytes_total: u64,
}

/// Lightweight BSD identity fields returned by `PROC_PIDTBSDINFO` during staggered warm refreshes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacosProcBsdLite {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) start_tvsec: u64,
    pub(crate) start_tvusec: u64,
    pub(crate) name_buf: [u8; 32],
    pub(crate) name_len: u8,
    pub(crate) is_zombie: bool,
}

/// Outcome of a cold `libproc` probe distinguishing readable processes, `EPERM`-denied PIDs, and gone/zombie PIDs.
#[derive(Debug, Clone)]
pub(crate) enum MacosProcProbe {
    Sample {
        raw: MacosProcRaw,
        rusage: Option<MacosProcRusage>,
    },
    DeniedUnreadable,
    Gone,
}

enum ProcInfoFailure {
    PermissionDenied,
    Gone,
}

fn classify_proc_info_error() -> ProcInfoFailure {
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EPERM | libc::EACCES) => ProcInfoFailure::PermissionDenied,
        _ => ProcInfoFailure::Gone,
    }
}

/// Lists all active PIDs on the macOS host via `proc_listallpids`, reusing `out` capacity.
pub(crate) fn list_all_pids_into(out: &mut Vec<i32>) {
    out.clear();
    // SAFETY: Null buffer queries current number of PIDs.
    let count_est = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    if count_est <= 0 {
        return;
    }
    let cap = usize::try_from(count_est)
        .unwrap_or(0)
        .saturating_add(128)
        .min(65_536);
    out.resize(cap, 0);
    let byte_cap = i32::try_from(cap.saturating_mul(mem::size_of::<i32>())).unwrap_or(i32::MAX);
    // SAFETY: `out` provides `byte_cap` writable bytes for `proc_listallpids`.
    let actual_count = unsafe { libc::proc_listallpids(out.as_mut_ptr().cast(), byte_cap) };
    if actual_count <= 0 {
        out.clear();
        return;
    }
    let actual_usize = usize::try_from(actual_count).unwrap_or(0).min(out.len());
    out.truncate(actual_usize);
    out.retain(|&p| p > 0);
}

fn read_proc_bsd_checked(pid: i32) -> Result<libc::proc_bsdinfo, ProcInfoFailure> {
    let mut bsd_info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let bsd_size =
        i32::try_from(mem::size_of::<libc::proc_bsdinfo>()).map_err(|_| ProcInfoFailure::Gone)?;
    // SAFETY: `bsd_info` receives `PROC_PIDTBSDINFO` for `pid`.
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            bsd_info.as_mut_ptr().cast(),
            bsd_size,
        )
    };
    if ret <= 0 {
        return Err(classify_proc_info_error());
    }
    if ret != bsd_size {
        return Err(ProcInfoFailure::Gone);
    }
    // SAFETY: Kernel initialized full `proc_bsdinfo` structure on success.
    Ok(unsafe { bsd_info.assume_init() })
}

fn read_proc_taskall_checked(
    pid: i32,
) -> Result<(libc::proc_bsdinfo, libc::proc_taskinfo), ProcInfoFailure> {
    let mut all_info = MaybeUninit::<libc::proc_taskallinfo>::zeroed();
    let all_size = i32::try_from(mem::size_of::<libc::proc_taskallinfo>())
        .map_err(|_| ProcInfoFailure::Gone)?;
    // SAFETY: `all_info` receives `PROC_PIDTASKALLINFO` for `pid`.
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKALLINFO,
            0,
            all_info.as_mut_ptr().cast(),
            all_size,
        )
    };
    if ret <= 0 {
        return Err(classify_proc_info_error());
    }
    if ret != all_size {
        return Err(ProcInfoFailure::Gone);
    }
    // SAFETY: Kernel initialized full `proc_taskallinfo` structure on success.
    let info = unsafe { all_info.assume_init() };
    Ok((info.pbsd, info.ptinfo))
}

/// Reads `RUSAGE_INFO_V2` for one PID in a single syscall.
pub(crate) fn read_proc_rusage(pid: i32) -> Option<MacosProcRusage> {
    let mut rusage = MaybeUninit::<libc::rusage_info_v2>::zeroed();
    let rusage_ptr = rusage.as_mut_ptr().cast::<libc::rusage_info_t>();
    // SAFETY: `rusage` receives `RUSAGE_INFO_V2` for `pid`.
    let rusage_ret = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, rusage_ptr) };
    if rusage_ret != 0 {
        return None;
    }
    // SAFETY: Kernel initialized full `rusage_info_v2` structure on success.
    let ru = unsafe { rusage.assume_init() };
    let rss_bytes = if ru.ri_phys_footprint > 0 {
        ru.ri_phys_footprint
    } else {
        ru.ri_resident_size
    };
    Some(MacosProcRusage {
        start_abstime: ru.ri_proc_start_abstime,
        exit_abstime: ru.ri_proc_exit_abstime,
        uuid: ru.ri_uuid,
        cpu_time_raw: ru.ri_user_time.saturating_add(ru.ri_system_time),
        rss_bytes,
        io_bytes_total: ru
            .ri_diskio_bytesread
            .saturating_add(ru.ri_diskio_byteswritten),
    })
}

/// Reads current runnable thread count (`pti_numrunning`) via `PROC_PIDTASKINFO`.
pub(crate) fn read_proc_runnable_threads(pid: i32) -> Option<u32> {
    let mut info = MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let info_size = i32::try_from(mem::size_of::<libc::proc_taskinfo>()).ok()?;
    let info_ptr = info.as_mut_ptr().cast();
    // SAFETY: `info` receives `PROC_PIDTASKINFO` for `pid`.
    let ret = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, info_ptr, info_size) };
    if ret != info_size {
        return None;
    }
    // SAFETY: Kernel initialized full `proc_taskinfo` structure on success.
    let task = unsafe { info.assume_init() };
    u32::try_from(task.pti_numrunning.max(0)).ok()
}

/// Refreshes lightweight BSD metadata (`ppid`, `name`, start time, zombie flag) for a warm PID.
pub(crate) fn read_proc_bsd_refresh(pid: i32) -> Option<MacosProcBsdLite> {
    let bsd = read_proc_bsd_checked(pid).ok()?;
    let (name_buf, name_len) = copy_proc_name(&bsd.pbi_name, &bsd.pbi_comm);
    Some(MacosProcBsdLite {
        pid: bsd.pbi_pid,
        ppid: bsd.pbi_ppid,
        start_tvsec: bsd.pbi_start_tvsec,
        start_tvusec: bsd.pbi_start_tvusec,
        name_buf,
        name_len,
        is_zombie: bsd.pbi_status == libc::SZOMB || bsd.pbi_pid == 0,
    })
}

/// Cold probe reading full BSD/task metadata plus `rusage_info_v2`, surfacing `EPERM` distinctly.
pub(crate) fn read_proc_sample_cold(pid: i32, euid: u32) -> MacosProcProbe {
    let (bsd, task_opt) = match read_proc_taskall_checked(pid) {
        Ok((bsd, task)) => (bsd, Some(task)),
        Err(ProcInfoFailure::Gone) => return MacosProcProbe::Gone,
        Err(ProcInfoFailure::PermissionDenied) => match read_proc_bsd_checked(pid) {
            Ok(bsd) => (bsd, None),
            Err(ProcInfoFailure::PermissionDenied) if euid != 0 => {
                return MacosProcProbe::DeniedUnreadable;
            }
            Err(_) => return MacosProcProbe::Gone,
        },
    };

    if bsd.pbi_status == libc::SZOMB || bsd.pbi_pid == 0 {
        return MacosProcProbe::Gone;
    }

    if task_opt.is_none() && euid != 0 && bsd.pbi_uid != euid {
        return MacosProcProbe::Sample {
            raw: build_denied_proc_raw(&bsd),
            rusage: None,
        };
    }

    let rusage = read_proc_rusage(pid);
    let (cpu_time_raw, rss_bytes, io_bytes_total) = match (&rusage, task_opt) {
        (Some(ru), _) => (Some(ru.cpu_time_raw), ru.rss_bytes, Some(ru.io_bytes_total)),
        (None, Some(task)) => (
            Some(task.pti_total_user.saturating_add(task.pti_total_system)),
            task.pti_resident_size,
            None,
        ),
        (None, None) => (None, 0, None),
    };

    let (name_buf, name_len) = copy_proc_name(&bsd.pbi_name, &bsd.pbi_comm);
    let runnable_threads = task_opt
        .and_then(|t| u32::try_from(t.pti_numrunning.max(0)).ok())
        .unwrap_or(0);

    MacosProcProbe::Sample {
        raw: MacosProcRaw {
            pid: bsd.pbi_pid,
            ppid: bsd.pbi_ppid,
            start_tvsec: bsd.pbi_start_tvsec,
            start_tvusec: bsd.pbi_start_tvusec,
            name_buf,
            name_len,
            cpu_time_raw,
            rss_bytes,
            io_bytes_total,
            runnable_threads,
            task_denied: false,
        },
        rusage,
    }
}

fn build_denied_proc_raw(bsd: &libc::proc_bsdinfo) -> MacosProcRaw {
    let (name_buf, name_len) = copy_proc_name(&bsd.pbi_name, &bsd.pbi_comm);
    MacosProcRaw {
        pid: bsd.pbi_pid,
        ppid: bsd.pbi_ppid,
        start_tvsec: bsd.pbi_start_tvsec,
        start_tvusec: bsd.pbi_start_tvusec,
        name_buf,
        name_len,
        cpu_time_raw: None,
        rss_bytes: 0,
        io_bytes_total: None,
        runnable_threads: 0,
        task_denied: true,
    }
}

/// Reads executable path, full argument list, and environment session tag via `KERN_PROCARGS2`, retrying full capacity on truncation.
pub(crate) fn read_proc_args(pid: i32, scratch: &mut Vec<u8>) -> Option<MacosProcArgs> {
    const INITIAL_CAP: usize = 16_384;
    const MAX_CAP: usize = 262_144;

    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    if scratch.len() < INITIAL_CAP {
        scratch.resize(INITIAL_CAP, 0);
    } else {
        scratch.truncate(INITIAL_CAP);
    }

    let mut len = scratch.len();
    // SAFETY: `mib` has length 3 and `scratch` provides `len` writable bytes for `KERN_PROCARGS2`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            scratch.as_mut_ptr().cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    let truncated = (rc == 0 && len >= scratch.len())
        || (rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOMEM));

    if !truncated {
        if rc == 0 && len > 0 {
            return parse_kern_procargs2(scratch.get(..len.min(scratch.len()))?);
        }
        return None;
    }

    scratch.resize(MAX_CAP, 0);
    len = scratch.len();
    // SAFETY: Retries `KERN_PROCARGS2` with 256 KiB scratch buffer after `ENOMEM` or full-buffer truncation.
    let rc_big = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            scratch.as_mut_ptr().cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc_big == 0 && len > 0 {
        return parse_kern_procargs2(scratch.get(..len.min(scratch.len()))?);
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

type FnChans = unsafe extern "C" fn(CfStringRef, CfStringRef, u64, u64, u64) -> CfDictionaryRef;
type FnSub = unsafe extern "C" fn(
    *const c_void,
    CfMutableDictionaryRef,
    *mut CfMutableDictionaryRef,
    u64,
    *const c_void,
) -> *const c_void;
type FnSamp =
    unsafe extern "C" fn(*const c_void, CfMutableDictionaryRef, *const c_void) -> CfDictionaryRef;
type FnDelta =
    unsafe extern "C" fn(CfDictionaryRef, CfDictionaryRef, *const c_void) -> CfDictionaryRef;
type FnChName = unsafe extern "C" fn(CfDictionaryRef) -> CfStringRef;
type FnChUnit = unsafe extern "C" fn(CfDictionaryRef) -> CfStringRef;
type FnChFmt = unsafe extern "C" fn(CfDictionaryRef) -> u8;
type FnChInt = unsafe extern "C" fn(CfDictionaryRef, c_int) -> i64;

/// CPU and GPU package power telemetry returned by [`IoReportSampler`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MacosPowerRaw {
    pub(crate) cpu_w: Option<f32>,
    pub(crate) cpu_alive: bool,
    pub(crate) gpu_w: Option<f32>,
    pub(crate) priming: bool,
}

const IOREPORT_POLL_INTERVAL: Duration = Duration::from_millis(2_850);

/// Dynamic `libIOReport.dylib` sampler providing sudoless Apple Silicon CPU and GPU package watts.
///
/// Subscribes only to matching CPU/GPU energy channels and refreshes on a ~3s cadence to keep
/// kernel sample overhead low while avoiding 1 Hz timer-jitter beat.
pub(crate) struct IoReportSampler {
    prev_sample: Option<(CfRef, Instant)>,
    cached_power: Option<(MacosPowerRaw, Instant)>,
    cpu_energy_state: MacosCpuEnergyState,
    channels_key: CfRef,
    subbed: CfRef,
    sub: CfRef,
    create_samples: FnSamp,
    create_delta: FnDelta,
    channel_name: FnChName,
    channel_unit: FnChUnit,
    channel_format: FnChFmt,
    simple_int: FnChInt,
    _dylib: DylibHandle,
}

// SAFETY: `IoReportSampler` exclusively owns its `CF` objects and only runs under `&mut self` on the collector thread.
unsafe impl Send for IoReportSampler {}

impl std::fmt::Debug for IoReportSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IoReportSampler")
            .field("has_prev_sample", &self.prev_sample.is_some())
            .field("has_cached_power", &self.cached_power.is_some())
            .finish_non_exhaustive()
    }
}

fn filter_energy_channels(
    channels_dict: &CfRef,
    channels_key: &CfRef,
    channel_name: FnChName,
) -> Option<CfRef> {
    let arr_ptr = cf_dict_get_key(channels_dict.as_ptr(), channels_key)?;
    // SAFETY: Validates `arr_ptr` is a `CFArrayRef` before indexing.
    if unsafe { CFGetTypeID(arr_ptr) != CFArrayGetTypeID() } {
        return None;
    }
    // SAFETY: Creates mutable CFArray using standard CoreFoundation retain/release callbacks.
    let filtered_raw = unsafe {
        CFArrayCreateMutable(
            K_CF_ALLOCATOR_DEFAULT,
            8,
            (&raw const kCFTypeArrayCallBacks).cast(),
        )
    };
    let filtered = CfRef::from_owned(filtered_raw.cast_const())?;
    // SAFETY: Verified `arr_ptr` is a `CFArrayRef`.
    let count = unsafe { CFArrayGetCount(arr_ptr) };
    for idx in 0..count {
        // SAFETY: `idx` is within `0..count`.
        let chan = unsafe { CFArrayGetValueAtIndex(arr_ptr, idx) };
        if chan.is_null() {
            continue;
        }
        // SAFETY: Validates `chan` is a `CFDictionaryRef` before passing to `channel_name`.
        if unsafe { CFGetTypeID(chan) != CFDictionaryGetTypeID() } {
            continue;
        }
        // SAFETY: `chan` is a verified `IOReport` channel dictionary.
        let name_ptr = unsafe { channel_name(chan) };
        if cf_to_string(name_ptr).is_some_and(|name| classify_macos_energy_channel(&name).is_some())
        {
            // SAFETY: `filtered` is an owned mutable `CFArrayRef` using `kCFTypeArrayCallBacks`.
            unsafe { CFArrayAppendValue(filtered.as_mut_ptr(), chan) };
        }
    }
    // SAFETY: `filtered` is an owned `CFArrayRef`.
    if unsafe { CFArrayGetCount(filtered.as_ptr()) } == 0 {
        return None;
    }
    let dict = channels_dict.as_ptr();
    // SAFETY: Clones `channels_dict` into a mutable copy so `filtered` can replace the full array.
    let copy_raw = unsafe { CFDictionaryCreateMutableCopy(K_CF_ALLOCATOR_DEFAULT, 0, dict) };
    let copy = CfRef::from_owned(copy_raw.cast_const())?;
    // SAFETY: Sets `"IOReportChannels"` to the retained subset array on the owned mutable copy.
    unsafe { CFDictionarySetValue(copy.as_mut_ptr(), channels_key.as_ptr(), filtered.as_ptr()) };
    Some(copy)
}

impl IoReportSampler {
    pub(crate) fn try_new() -> Option<Self> {
        let dylib = DylibHandle::open(c"/usr/lib/libIOReport.dylib")?;
        // SAFETY: Signatures match Apple's `IOReport` SPI and `dylib` is stored inside `Self` past drop of handles.
        let copy_ch: FnChans = unsafe { dylib.symbol(c"IOReportCopyChannelsInGroup") }?;
        // SAFETY: Exact C SPI signature for `IOReportCreateSubscription`.
        let create_sub: FnSub = unsafe { dylib.symbol(c"IOReportCreateSubscription") }?;
        // SAFETY: Exact C SPI signature for `IOReportCreateSamples`.
        let create_samples: FnSamp = unsafe { dylib.symbol(c"IOReportCreateSamples") }?;
        // SAFETY: Exact C SPI signature for `IOReportCreateSamplesDelta`.
        let create_delta: FnDelta = unsafe { dylib.symbol(c"IOReportCreateSamplesDelta") }?;
        // SAFETY: Exact C SPI signature for `IOReportChannelGetChannelName`.
        let channel_name: FnChName = unsafe { dylib.symbol(c"IOReportChannelGetChannelName") }?;
        // SAFETY: Exact C SPI signature for `IOReportChannelGetUnitLabel`.
        let channel_unit: FnChUnit = unsafe { dylib.symbol(c"IOReportChannelGetUnitLabel") }?;
        // SAFETY: `IOReportChannelGetFormat` returns `IOReportFormat` (`uint8_t`).
        let channel_format: FnChFmt = unsafe { dylib.symbol(c"IOReportChannelGetFormat") }?;
        // SAFETY: Exact C SPI signature for `IOReportSimpleGetIntegerValue`.
        let simple_int: FnChInt = unsafe { dylib.symbol(c"IOReportSimpleGetIntegerValue") }?;

        let group = cf_str("Energy Model")?;
        let channels_key = cf_str("IOReportChannels")?;
        // SAFETY: Valid `CFStringRef` energy group name returns owned `IOReport` channels dictionary.
        let chan_raw = unsafe { copy_ch(group.as_ptr(), ptr::null(), 0, 0, 0) };
        let channels = CfRef::from_owned(chan_raw)?;
        let filtered_channels = filter_energy_channels(&channels, &channels_key, channel_name)?;

        let mut subbed_raw: CfMutableDictionaryRef = ptr::null_mut();
        // SAFETY: Creates `IOReport` subscription against the subsetted channels dictionary.
        let sub_raw = unsafe {
            create_sub(
                ptr::null(),
                filtered_channels.as_mut_ptr(),
                &raw mut subbed_raw,
                0,
                ptr::null(),
            )
        };
        let subbed_guard = CfRef::from_owned(subbed_raw.cast_const());
        let sub = CfRef::from_owned(sub_raw)?;
        let subbed = subbed_guard?;

        // SAFETY: Captures baseline sample `t0` so the next tick immediately produces valid deltas.
        let init_raw = unsafe { create_samples(sub.as_ptr(), subbed.as_mut_ptr(), ptr::null()) };
        let prev_sample = CfRef::from_owned(init_raw).map(|s| (s, Instant::now()));

        Some(Self {
            prev_sample,
            cached_power: None,
            cpu_energy_state: MacosCpuEnergyState::default(),
            channels_key,
            subbed,
            sub,
            create_samples,
            create_delta,
            channel_name,
            channel_unit,
            channel_format,
            simple_int,
            _dylib: dylib,
        })
    }

    /// Returns `(reading, refreshed)` where `refreshed` is `true` only when new kernel energy
    /// samples were read on this tick.
    pub(crate) fn sample_watts(&mut self, now: Instant) -> (MacosPowerRaw, bool) {
        if let Some((cached, at)) = self.cached_power
            && now.duration_since(at) < IOREPORT_POLL_INTERVAL
        {
            return (cached, false);
        }

        if self
            .prev_sample
            .as_ref()
            .is_some_and(|(_, prev_at)| now.duration_since(*prev_at).as_secs_f64() <= 0.005)
        {
            return (
                MacosPowerRaw {
                    cpu_alive: self.cpu_energy_state.is_alive(),
                    priming: true,
                    ..MacosPowerRaw::default()
                },
                false,
            );
        }

        let elapsed_ms = self
            .prev_sample
            .as_ref()
            .map_or(IOREPORT_POLL_INTERVAL.as_millis() as u64, |(_, prev_at)| {
                now.duration_since(*prev_at).as_millis() as u64
            });

        // SAFETY: `self.sub` and `self.subbed` remain valid owned CF objects for `self`'s lifetime.
        let cur_raw = unsafe {
            (self.create_samples)(self.sub.as_ptr(), self.subbed.as_mut_ptr(), ptr::null())
        };
        let Some(cur) = CfRef::from_owned(cur_raw) else {
            self.cpu_energy_state
                .record_sample_with_dt_ms(None, elapsed_ms);
            let raw = MacosPowerRaw {
                cpu_alive: self.cpu_energy_state.is_alive(),
                priming: false,
                ..MacosPowerRaw::default()
            };
            self.cached_power = Some((raw, now));
            return (raw, true);
        };

        let Some((prev, prev_at)) = self.prev_sample.take() else {
            self.prev_sample = Some((cur, now));
            return (
                MacosPowerRaw {
                    cpu_alive: self.cpu_energy_state.is_alive(),
                    priming: true,
                    ..MacosPowerRaw::default()
                },
                false,
            );
        };

        let dt = now.duration_since(prev_at).as_secs_f64();
        let dt_ms = (dt * 1_000.0).round() as u64;
        // SAFETY: Both `prev` and `cur` are valid `IOReport` sample dictionaries.
        let delta_raw = unsafe { (self.create_delta)(prev.as_ptr(), cur.as_ptr(), ptr::null()) };
        self.prev_sample = Some((cur, now));

        let Some(delta_dict) = CfRef::from_owned(delta_raw) else {
            self.cpu_energy_state.record_sample_with_dt_ms(None, dt_ms);
            let raw = MacosPowerRaw {
                cpu_alive: self.cpu_energy_state.is_alive(),
                priming: false,
                ..MacosPowerRaw::default()
            };
            self.cached_power = Some((raw, now));
            return (raw, true);
        };
        let (pkg_cpu_w, gfx_w) = self.extract_watts_from_delta(delta_dict.as_ptr(), dt);
        self.cpu_energy_state
            .record_sample_with_dt_ms(pkg_cpu_w, dt_ms);
        let raw = MacosPowerRaw {
            cpu_w: pkg_cpu_w,
            cpu_alive: self.cpu_energy_state.is_alive(),
            gpu_w: gfx_w,
            priming: false,
        };
        self.cached_power = Some((raw, now));
        (raw, true)
    }

    fn extract_watts_from_delta(
        &self,
        delta_dict: CfDictionaryRef,
        dt_secs: f64,
    ) -> (Option<f32>, Option<f32>) {
        const K_IOREPORT_FORMAT_SIMPLE: u8 = 1;

        let Some(arr_ptr) = cf_dict_get_key(delta_dict, &self.channels_key) else {
            return (None, None);
        };
        // SAFETY: Validates `arr_ptr` is a `CFArrayRef` before indexing.
        if unsafe { CFGetTypeID(arr_ptr) != CFArrayGetTypeID() } {
            return (None, None);
        }
        // SAFETY: Verified `arr_ptr` is a `CFArrayRef`.
        let count = unsafe { CFArrayGetCount(arr_ptr) };
        let mut pkg_cpu_watts: Option<f32> = None;
        let mut gfx_watts: Option<f32> = None;
        let mut gfx_fallback_watts: Option<f32> = None;

        for idx in 0..count {
            // SAFETY: `idx` is within `0..count` for `CFArrayGetValueAtIndex`.
            let chan = unsafe { CFArrayGetValueAtIndex(arr_ptr, idx) };
            if chan.is_null() {
                continue;
            }
            // SAFETY: Validates `chan` is a `CFDictionaryRef` before reading channel metadata.
            if unsafe { CFGetTypeID(chan) != CFDictionaryGetTypeID() } {
                continue;
            }
            // SAFETY: `chan` is a verified `IOReport` channel dictionary.
            let name_ptr = unsafe { (self.channel_name)(chan) };
            let Some(name) = cf_to_string(name_ptr) else {
                continue;
            };
            let Some(target) = classify_macos_energy_channel(&name) else {
                continue;
            };
            // SAFETY: `chan` is a verified `IOReport` channel dictionary.
            if unsafe { (self.channel_format)(chan) } != K_IOREPORT_FORMAT_SIMPLE {
                continue;
            }
            // SAFETY: `chan` is a verified simple `IOReport` channel dictionary.
            let unit_ptr = unsafe { (self.channel_unit)(chan) };
            let Some(unit) = cf_to_string(unit_ptr) else {
                continue;
            };
            // SAFETY: `chan` has verified format `kIOReportFormatSimple`.
            let val = unsafe { (self.simple_int)(chan, 0) };
            let Some(watts) = ioreport_energy_to_watts(val, &unit, dt_secs) else {
                continue;
            };

            match target {
                MacosEnergyChannel::Cpu => {
                    pkg_cpu_watts = Some(pkg_cpu_watts.unwrap_or(0.0) + watts);
                }
                MacosEnergyChannel::GpuPrimary => {
                    gfx_watts = Some(gfx_watts.unwrap_or(0.0) + watts);
                }
                MacosEnergyChannel::GpuFallback => {
                    gfx_fallback_watts = Some(gfx_fallback_watts.unwrap_or(0.0) + watts);
                }
            }
        }

        (pkg_cpu_watts, gfx_watts.or(gfx_fallback_watts))
    }
}

type FnHidCreate = unsafe extern "C" fn(CfAllocatorRef) -> *const c_void;
type FnHidMatch = unsafe extern "C" fn(*const c_void, CfDictionaryRef);
type FnHidSvcs = unsafe extern "C" fn(*const c_void) -> CfArrayRef;
type FnHidProp = unsafe extern "C" fn(*const c_void, CfStringRef) -> CfTypeRef;
type FnHidEvent = unsafe extern "C" fn(*const c_void, u32, *const c_void, u32) -> *const c_void;
type FnHidFloat = unsafe extern "C" fn(*const c_void, u32) -> f64;

/// CPU and GPU die temperatures in degrees Celsius.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct MacosTempsRaw {
    pub(crate) cpu_celsius: Option<f32>,
    pub(crate) gpu_celsius: Option<f32>,
    pub(crate) gpu_junction: Option<f32>,
}

/// Dynamic `IOHIDEventSystemClient` die-temperature sampler caching classified service handles.
pub(crate) struct HidTempSampler {
    sensors: Vec<(CfRef, MacosTempKind)>,
    _client: CfRef,
    copy_event: FnHidEvent,
    event_float: FnHidFloat,
    _dylib: DylibHandle,
}

// SAFETY: `HidTempSampler` exclusively owns its client/service CF handles and only runs under `&mut self`.
unsafe impl Send for HidTempSampler {}

impl std::fmt::Debug for HidTempSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HidTempSampler")
            .field("sensor_count", &self.sensors.len())
            .finish_non_exhaustive()
    }
}

impl HidTempSampler {
    pub(crate) fn try_new() -> Option<Self> {
        let dylib = DylibHandle::open(c"/System/Library/Frameworks/IOKit.framework/IOKit")?;
        // SAFETY: `IOHIDEventSystemClientCreate` matches `CFAllocatorRef -> IOHIDEventSystemClientRef`.
        let create_client: FnHidCreate = unsafe { dylib.symbol(c"IOHIDEventSystemClientCreate") }?;
        // SAFETY: `IOHIDEventSystemClientSetMatching` matches `(client, CFDictionaryRef) -> void`.
        let set_match: FnHidMatch = unsafe { dylib.symbol(c"IOHIDEventSystemClientSetMatching") }?;
        // SAFETY: `IOHIDEventSystemClientCopyServices` matches `client -> CFArrayRef`.
        let copy_svcs: FnHidSvcs = unsafe { dylib.symbol(c"IOHIDEventSystemClientCopyServices") }?;
        // SAFETY: `IOHIDServiceClientCopyProperty` matches `(service, CFStringRef) -> CFTypeRef`.
        let copy_prop: FnHidProp = unsafe { dylib.symbol(c"IOHIDServiceClientCopyProperty") }?;
        // SAFETY: `IOHIDServiceClientCopyEvent` matches `(service, u32, IOHIDEventRef, u32) -> IOHIDEventRef`.
        let copy_event: FnHidEvent = unsafe { dylib.symbol(c"IOHIDServiceClientCopyEvent") }?;
        // SAFETY: `IOHIDEventGetFloatValue` matches `(IOHIDEventRef, u32) -> f64`.
        let event_float: FnHidFloat = unsafe { dylib.symbol(c"IOHIDEventGetFloatValue") }?;

        // SAFETY: Creates owned `IOHIDEventSystemClientRef` handle.
        let client_raw = unsafe { create_client(K_CF_ALLOCATOR_DEFAULT) };
        let client = CfRef::from_owned(client_raw)?;
        // SAFETY: Creates mutable CF dictionary using standard `CoreFoundation` callback tables.
        let match_raw = unsafe {
            CFDictionaryCreateMutable(
                K_CF_ALLOCATOR_DEFAULT,
                2,
                (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
                (&raw const kCFTypeDictionaryValueCallBacks).cast(),
            )
            .cast_const()
        };
        let match_dict = CfRef::from_owned(match_raw)?;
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
            set_match(client.as_ptr(), match_dict.as_ptr());
        }

        let sensors = discover_hid_sensors(&client, copy_svcs, copy_prop, copy_event, event_float);
        if sensors.is_empty() {
            return None;
        }

        Some(Self {
            sensors,
            _client: client,
            copy_event,
            event_float,
            _dylib: dylib,
        })
    }

    pub(crate) fn sample_temps(&mut self, read_cpu: bool, poll_gpu: bool) -> MacosTempsRaw {
        let mut out = MacosTempsRaw::default();
        if !read_cpu && !poll_gpu {
            return out;
        }
        let mut core_temp_sum = 0.0_f64;
        let mut core_temp_cnt = 0_u32;
        let mut gfx_temp_sum = 0.0_f64;
        let mut gfx_temp_cnt = 0_u32;
        let mut gfx_temp_max = 0.0_f32;

        for (svc, kind) in &self.sensors {
            match kind {
                MacosTempKind::Cpu if !read_cpu => continue,
                MacosTempKind::Gpu if !poll_gpu => continue,
                MacosTempKind::Cpu | MacosTempKind::Gpu => {}
            }
            let Some(temp) = read_hid_service_temp(svc.as_ptr(), self.copy_event, self.event_float)
            else {
                continue;
            };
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

fn read_hid_service_temp(
    svc_ptr: CfTypeRef,
    copy_event: FnHidEvent,
    event_float: FnHidFloat,
) -> Option<f64> {
    const TEMP_TYPE: u32 = 15;
    const TEMP_FIELD: u32 = 15 << 16;

    // SAFETY: `copy_event` matches Apple's `(service, u32, null, 0)` SPI returning +1 `IOHIDEventRef`.
    let ev_raw = unsafe { copy_event(svc_ptr, TEMP_TYPE, ptr::null(), 0) };
    let event = CfRef::from_owned(ev_raw)?;
    // SAFETY: `event` is a verified temperature event returned by `copy_event`.
    let temp = unsafe { event_float(event.as_ptr(), TEMP_FIELD) };
    (temp.is_finite() && (1.0..=130.0).contains(&temp)).then_some(temp)
}

fn discover_hid_sensors(
    client: &CfRef,
    copy_services: FnHidSvcs,
    copy_property: FnHidProp,
    copy_event: FnHidEvent,
    event_float: FnHidFloat,
) -> Vec<(CfRef, MacosTempKind)> {
    const MAX_SENSORS_PER_KIND: usize = 4;

    let mut sensors = Vec::new();
    // SAFETY: Returns +1 retained `CFArrayRef` of matching HID thermal services.
    let raw_svcs = unsafe { copy_services(client.as_ptr()) };
    let Some(services) = CfRef::from_owned(raw_svcs) else {
        return sensors;
    };
    // SAFETY: Verifies `services` is a `CFArrayRef`.
    if unsafe { CFGetTypeID(services.as_ptr()) != CFArrayGetTypeID() } {
        return sensors;
    }
    let Some(prod_key) = cf_str("Product") else {
        return sensors;
    };

    // SAFETY: Verified `services` is a valid `CFArrayRef`.
    let count = unsafe { CFArrayGetCount(services.as_ptr()) };
    let mut cpu_count = 0_usize;
    let mut gpu_count = 0_usize;
    let mut fallback_gpu: Vec<(CfRef, MacosTempKind)> = Vec::new();

    for idx in 0..count {
        if cpu_count >= MAX_SENSORS_PER_KIND && gpu_count >= MAX_SENSORS_PER_KIND {
            break;
        }
        // SAFETY: `idx` is within `0..count`.
        let svc = unsafe { CFArrayGetValueAtIndex(services.as_ptr(), idx) };
        if svc.is_null() {
            continue;
        }
        // SAFETY: `copy_property` returns +1 retained `CFTypeRef` for `Product`.
        let prop_raw = unsafe { copy_property(svc, prod_key.as_ptr()) };
        let Some(name_ref) = CfRef::from_owned(prop_raw) else {
            continue;
        };
        let Some(name) = cf_to_string(name_ref.as_ptr()) else {
            continue;
        };
        let Some(kind) = classify_macos_temp_sensor(&name) else {
            continue;
        };
        let slot_count = match kind {
            MacosTempKind::Cpu => &mut cpu_count,
            MacosTempKind::Gpu => &mut gpu_count,
        };
        if *slot_count >= MAX_SENSORS_PER_KIND {
            continue;
        }
        if read_hid_service_temp(svc, copy_event, event_float).is_none() {
            if matches!(kind, MacosTempKind::Gpu)
                && fallback_gpu.len() < MAX_SENSORS_PER_KIND
                && let Some(retained) = CfRef::retain_from(svc)
            {
                fallback_gpu.push((retained, kind));
            }
            continue;
        }
        if let Some(retained) = CfRef::retain_from(svc) {
            sensors.push((retained, kind));
            *slot_count += 1;
        }
    }
    if gpu_count == 0 {
        sensors.extend(fallback_gpu);
    }
    sensors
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

/// Optional `AppleSMC` sampler caching present thermal, fan, and power keys upfront so warm ticks issue zero failed IPCs.
#[derive(Debug)]
pub(crate) struct SmcSampler {
    conn: IoConnect,
    key_info_cache: HashMap<[u8; 4], Option<(u32, [u8; 4])>>,
    cpu_temp_keys: Vec<[u8; 4]>,
    gpu_temp_keys: Vec<[u8; 4]>,
    fan_keys: Vec<[u8; 4]>,
    cpu_power_key: Option<([u8; 4], MacosSmcPowerDomain)>,
}

impl SmcSampler {
    pub(crate) fn try_new() -> Option<Self> {
        // SAFETY: `IOServiceMatching` returns retained dictionary consumed by `IOServiceGetMatchingServices`.
        let matching = unsafe { IOServiceMatching(c"AppleSMC".as_ptr()) };
        if matching.is_null() {
            return None;
        }
        let mut iter: IoIteratorT = 0;
        let port = K_IO_MAIN_PORT_DEFAULT;
        // SAFETY: Consumes `matching` and enumerates `AppleSMC` services.
        if unsafe { IOServiceGetMatchingServices(port, matching, &raw mut iter) } != 0 {
            return None;
        }
        let _iter_guard = IoObject::new(iter)?;
        // SAFETY: `iter` is a live `IOKit` iterator.
        let svc = IoObject::new(unsafe { IOIteratorNext(iter) })?;
        let mut conn_id: IoConnectT = 0;
        let task = current_mach_task();
        // SAFETY: Opens user-space `IOKit` connection to `AppleSMC`.
        let kr = unsafe { IOServiceOpen(svc.0, task, 0, &raw mut conn_id) };
        if kr != 0 || conn_id == 0 {
            return None;
        }
        let mut sampler = Self {
            conn: IoConnect(conn_id),
            key_info_cache: HashMap::with_capacity(32),
            cpu_temp_keys: Vec::with_capacity(4),
            gpu_temp_keys: Vec::with_capacity(4),
            fan_keys: Vec::with_capacity(2),
            cpu_power_key: None,
        };
        sampler.discover_keys();
        Some(sampler)
    }

    fn discover_keys(&mut self) {
        const CPU_TEMP_CANDIDATES: [[u8; 4]; 11] = [
            *b"Tp00", *b"Tp04", *b"Te04", *b"Te08", *b"Tp01", *b"Tp05", *b"Tp09", *b"Tp0C",
            *b"Tp0f", *b"Te05", *b"TC0P",
        ];
        const GPU_TEMP_CANDIDATES: [[u8; 4]; 9] = [
            *b"Tg04", *b"Tg05", *b"Tg0C", *b"Tg0D", *b"Tg0f", *b"Tg0j", *b"Tg0L", *b"Tg0T",
            *b"TG0P",
        ];
        const FAN_CANDIDATES: [[u8; 4]; 2] = [*b"F0Ac", *b"F1Ac"];
        const CPU_POWER_CANDIDATES: [([u8; 4], MacosSmcPowerDomain); 4] = [
            (*b"PCPC", MacosSmcPowerDomain::CpuOnly),
            (*b"PC0R", MacosSmcPowerDomain::CpuOnly),
            (*b"PHPC", MacosSmcPowerDomain::PackageSoc),
            (*b"PPMR", MacosSmcPowerDomain::PackageSoc),
        ];
        const MAX_CACHED_TEMPS: usize = 4;

        for key in CPU_TEMP_CANDIDATES {
            if self.cpu_temp_keys.len() >= MAX_CACHED_TEMPS {
                break;
            }
            if read_smc_temp_key(&self.conn, &mut self.key_info_cache, key).is_some() {
                self.cpu_temp_keys.push(key);
            }
        }

        let mut fallback_gpu_keys = Vec::with_capacity(MAX_CACHED_TEMPS);
        for key in GPU_TEMP_CANDIDATES {
            if self.gpu_temp_keys.len() >= MAX_CACHED_TEMPS {
                break;
            }
            if read_smc_temp_key(&self.conn, &mut self.key_info_cache, key).is_some() {
                self.gpu_temp_keys.push(key);
            } else if fallback_gpu_keys.len() < MAX_CACHED_TEMPS
                && smc_key_info(&self.conn, &mut self.key_info_cache, key)
                    .is_some_and(|(_, dt)| is_supported_smc_data_type(dt))
            {
                fallback_gpu_keys.push(key);
            }
        }
        if self.gpu_temp_keys.is_empty() {
            self.gpu_temp_keys = fallback_gpu_keys;
        }

        for key in FAN_CANDIDATES {
            if smc_key_info(&self.conn, &mut self.key_info_cache, key).is_some() {
                self.fan_keys.push(key);
            }
        }

        let mut fallback_power: Option<([u8; 4], MacosSmcPowerDomain)> = None;
        for (key, domain) in CPU_POWER_CANDIDATES {
            if let Some(watts) = read_smc_key(&self.conn, &mut self.key_info_cache, key)
                && watts.is_finite()
                && (0.01..=500.0).contains(&watts)
            {
                self.cpu_power_key = Some((key, domain));
                break;
            }
            if fallback_power.is_none()
                && smc_key_info(&self.conn, &mut self.key_info_cache, key)
                    .is_some_and(|(_, dt)| is_supported_smc_data_type(dt))
            {
                fallback_power = Some((key, domain));
            }
        }
        if self.cpu_power_key.is_none() {
            self.cpu_power_key = fallback_power;
        }
    }

    pub(crate) fn read_fan_rpm(&mut self) -> Option<u32> {
        let mut max_rpm: Option<f32> = None;
        for &key in &self.fan_keys {
            if let Some(rpm) = read_smc_key(&self.conn, &mut self.key_info_cache, key)
                && rpm.is_finite()
                && rpm > 0.0
            {
                max_rpm = Some(max_rpm.map_or(rpm, |prev| prev.max(rpm)));
            }
        }
        max_rpm.map(|r| r.round() as u32)
    }

    pub(crate) fn read_cpu_temp_c(&mut self) -> Option<f32> {
        read_smc_temp_avg_and_max(&self.conn, &mut self.key_info_cache, &self.cpu_temp_keys)
            .map(|(avg, _max)| avg)
    }

    pub(crate) fn read_gpu_temp_c(&mut self) -> Option<(f32, f32)> {
        read_smc_temp_avg_and_max(&self.conn, &mut self.key_info_cache, &self.gpu_temp_keys)
    }

    pub(crate) fn read_cpu_power_w(&mut self) -> Option<(f32, MacosSmcPowerDomain)> {
        let (key, domain) = self.cpu_power_key?;
        let watts = read_smc_key(&self.conn, &mut self.key_info_cache, key)?;
        (watts.is_finite() && (0.01..=500.0).contains(&watts)).then_some((watts, domain))
    }
}

fn read_smc_temp_key(
    conn: &IoConnect,
    cache: &mut HashMap<[u8; 4], Option<(u32, [u8; 4])>>,
    key: [u8; 4],
) -> Option<f32> {
    let temp = read_smc_key(conn, cache, key)?;
    (temp.is_finite() && (1.0..=130.0).contains(&temp)).then_some(temp)
}

fn read_smc_temp_avg_and_max(
    conn: &IoConnect,
    cache: &mut HashMap<[u8; 4], Option<(u32, [u8; 4])>>,
    keys: &[[u8; 4]],
) -> Option<(f32, f32)> {
    let mut sum = 0.0_f64;
    let mut count = 0_u32;
    let mut max_temp = 0.0_f32;
    for &key in keys {
        if let Some(temp) = read_smc_temp_key(conn, cache, key) {
            sum += f64::from(temp);
            count = count.saturating_add(1);
            if temp > max_temp {
                max_temp = temp;
            }
        }
    }
    (count > 0).then_some(((sum / f64::from(count)) as f32, max_temp))
}

fn smc_key_info(
    conn: &IoConnect,
    cache: &mut HashMap<[u8; 4], Option<(u32, [u8; 4])>>,
    key: [u8; 4],
) -> Option<(u32, [u8; 4])> {
    const KERNEL_INDEX_SMC: u32 = 2;
    const SMC_CMD_READ_KEYINFO: u8 = 9;
    const K_SMC_KEY_NOT_FOUND: u8 = 0x84;

    if let Some(&cached) = cache.get(&key) {
        return cached;
    }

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
            conn.0,
            KERNEL_INDEX_SMC,
            (&raw const input).cast(),
            struct_size,
            (&raw mut output).cast(),
            &raw mut out_size,
        )
    };

    if kr == 0 && out_size == struct_size && output.result == 0 && output.key_info.data_size > 0 {
        let resolved = Some((
            output.key_info.data_size,
            output.key_info.data_type.to_be_bytes(),
        ));
        cache.insert(key, resolved);
        resolved
    } else if kr == 0 && out_size == struct_size && output.result == K_SMC_KEY_NOT_FOUND {
        cache.insert(key, None);
        None
    } else {
        None
    }
}

fn read_smc_key(
    conn: &IoConnect,
    cache: &mut HashMap<[u8; 4], Option<(u32, [u8; 4])>>,
    key: [u8; 4],
) -> Option<f32> {
    const KERNEL_INDEX_SMC: u32 = 2;
    const SMC_CMD_READ_BYTES: u8 = 5;

    let (data_size, data_type) = smc_key_info(conn, cache, key)?;
    let len = usize::try_from(data_size).ok()?.min(32);
    if len == 0 {
        return None;
    }

    // SAFETY: Zero-initialized `#[repr(C)]` POD `SmcKeyData` buffer matches driver expectation.
    let mut input: SmcKeyData = unsafe { mem::zeroed() };
    // SAFETY: Zero-initialized `#[repr(C)]` POD `SmcKeyData` buffer matches driver expectation.
    let mut output: SmcKeyData = unsafe { mem::zeroed() };
    input.key = u32::from_be_bytes(key);
    input.key_info.data_size = data_size;
    input.data8 = SMC_CMD_READ_BYTES;

    let struct_size = mem::size_of::<SmcKeyData>();
    let mut out_size = struct_size;
    // SAFETY: Passes 80-byte input and output `SmcKeyData` structs to `AppleSMC` selector 2.
    let kr = unsafe {
        IOConnectCallStructMethod(
            conn.0,
            KERNEL_INDEX_SMC,
            (&raw const input).cast(),
            struct_size,
            (&raw mut output).cast(),
            &raw mut out_size,
        )
    };
    if kr != 0 || out_size != struct_size || output.result != 0 {
        return None;
    }
    decode_smc_value(data_type, output.bytes.get(..len)?)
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
