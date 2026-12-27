//! Internal host ordinal fold classification and Windows OS build fingerprint.
//!
//! Single source of truth for "does this UTF-16 name require conservative
//! candidate inclusion?" across both `Store`/`StoreReadSession` and `Projection`.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

use windows_sys::Win32::Globalization::{CSTR_EQUAL, CSTR_GREATER_THAN, CompareStringOrdinal};

// 0 = unprobed, 1 = non-exceptional, 2 = exceptional.
static FOLD_PROBE_CACHE: [AtomicU8; 65536] = [const { AtomicU8::new(0) }; 65536];

static TESTING_FORCE_EXCEPTIONAL: [AtomicU8; 65536] = [const { AtomicU8::new(0) }; 65536];

static HOST_FOLD_SIGNATURE: OnceLock<u64> = OnceLock::new();

/// Returns `true` when this single UTF-16 unit may fold-equal some ASCII unit
/// on the host ordinal table, or is a UTF-16 surrogate unit.
///
/// Fails closed (`true`) on any comparison API error.
#[inline]
pub(crate) fn unit_may_fold_to_ascii(unit: u16) -> bool {
    if unit <= 0x7F {
        return false;
    }
    if (0xD800..=0xDFFF).contains(&unit) {
        return true;
    }
    if TESTING_FORCE_EXCEPTIONAL[unit as usize].load(Ordering::Relaxed) != 0 {
        return true;
    }
    let verdict = FOLD_PROBE_CACHE[unit as usize].load(Ordering::Acquire);
    if verdict != 0 {
        return verdict == 2;
    }

    // Fast path: under Win32 `CompareStringOrdinal(..., TRUE)`, every ASCII unit `0x00..=0x7F`
    // uppercases to `<= 0x7F` (with `0x7F` itself uppercasing to `0x7F`). Therefore, if `unit`
    // compares strictly greater than `0x7F`, it cannot fold-equal any ASCII unit.
    let ascii_max: u16 = 0x7F;
    // SAFETY: Both `unit` and `ascii_max` point to single 16-bit code units on the stack with
    // length `1`. `CompareStringOrdinal` reads only 1 code unit from each.
    let bound_res = unsafe { CompareStringOrdinal(&unit, 1, &ascii_max, 1, 1) };
    let exceptional = if bound_res == CSTR_GREATER_THAN {
        false
    } else if bound_res == 0 {
        true
    } else {
        let mut found = false;
        for ascii in 0u16..0x80u16 {
            // SAFETY: Both `unit` and `ascii` point to single 16-bit code units on the stack
            // with length `1`. `CompareStringOrdinal` reads only 1 code unit from each.
            let res = unsafe { CompareStringOrdinal(&unit, 1, &ascii, 1, 1) };
            if res == 0 || res == CSTR_EQUAL {
                found = true;
                break;
            }
        }
        found
    };
    FOLD_PROBE_CACHE[unit as usize].store(if exceptional { 2 } else { 1 }, Ordering::Release);
    exceptional
}

/// Returns `true` when the UTF-16 filename requires conservative inclusion in the
/// candidate exception side-set (either via host ordinal folding or Unicode simple
/// case folding to ASCII used by case-insensitive regexes: `U+017F` `ſ` -> `s` and
/// `U+212A` `K` -> `k`).
#[inline]
pub(crate) fn name_requires_candidate_side_set(name: &[u16]) -> bool {
    name.iter().any(|&unit| {
        unit > 0x7F && (unit == 0x017F || unit == 0x212A || unit_may_fold_to_ascii(unit))
    })
}

/// Exhaustive FNV-1a signature of every BMP unit's `CompareStringOrdinal`
/// cross-ASCII fold classification, computed at most once per process.
pub(crate) fn host_fold_signature() -> u64 {
    *HOST_FOLD_SIGNATURE.get_or_init(|| {
        const START: u32 = 0x80;
        const END: u32 = 0x10000;
        let threads = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(4)
            .clamp(1, 4);
        if threads > 1 {
            let total = (END - START) as usize;
            let chunk = total.div_ceil(threads);
            std::thread::scope(|scope| {
                for t in 0..threads {
                    let lo = START + (t * chunk) as u32;
                    if lo >= END {
                        break;
                    }
                    let hi = (lo + chunk as u32).min(END);
                    scope.spawn(move || {
                        for unit in lo..hi {
                            if (0xD800..=0xDFFF).contains(&unit) {
                                continue;
                            }
                            let _ = unit_may_fold_to_ascii(unit as u16);
                        }
                    });
                }
            });
        } else {
            for unit in START..END {
                if (0xD800..=0xDFFF).contains(&unit) {
                    continue;
                }
                let _ = unit_may_fold_to_ascii(unit as u16);
            }
        }
        let mut hash = 1_469_598_103_934_665_603_u64;
        for slot in &FOLD_PROBE_CACHE {
            let verdict = slot.load(Ordering::Acquire);
            hash ^= u64::from(verdict);
            hash = hash.wrapping_mul(1_099_511_628_211);
        }
        hash
    })
}

/// Testing seam: mirrors C++ `SetTestingFoldExceptionalUnit`.
/// Forces a UTF-16 unit to be treated as fold-exceptional (or restores its
/// cached state). Intended for tests only.
pub(crate) fn set_testing_fold_exceptional_unit(unit: u16, exceptional: bool) {
    TESTING_FORCE_EXCEPTIONAL[unit as usize].store(u8::from(exceptional), Ordering::Release);
    FOLD_PROBE_CACHE[unit as usize].store(if exceptional { 2 } else { 1 }, Ordering::Release);
}

#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        hkey: isize,
        lp_sub_key: *const u16,
        lp_value: *const u16,
        dw_flags: u32,
        pdw_type: *mut u32,
        pv_data: *mut c_void,
        pcb_data: *mut u32,
    ) -> i32;
}

const HKEY_LOCAL_MACHINE: isize = -0x7FFF_FFFE; // 0x80000002u32 as i32 as isize
const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
const ERROR_SUCCESS: i32 = 0;

static WINDOWS_OS_BUILD: OnceLock<String> = OnceLock::new();

/// Returns the Windows OS build fingerprint (`major.minor.build.UBR`) used to
/// cache `host_fold_signature` across restarts, or an empty string on failure.
pub(crate) fn current_windows_os_build() -> String {
    WINDOWS_OS_BUILD
        .get_or_init(query_current_windows_os_build)
        .clone()
}

fn query_current_windows_os_build() -> String {
    let ntdll_name: [u16; 10] = [
        b'n' as u16,
        b't' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];
    // SAFETY: `ntdll_name` is a NUL-terminated UTF-16 string and `c"RtlGetVersion"` is NUL-terminated ASCII.
    let proc_ptr = unsafe {
        let h_mod = GetModuleHandleW(ntdll_name.as_ptr());
        if h_mod.is_null() {
            return String::new();
        }
        GetProcAddress(h_mod, c"RtlGetVersion".as_ptr().cast::<u8>())
    };
    if proc_ptr.is_null() {
        return String::new();
    }

    // SAFETY: `RtlGetVersion` in `ntdll.dll` takes `*mut RtlOsVersionInfoW` and returns `NTSTATUS` (`i32`).
    let rtl_get_version: unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32 =
        unsafe { std::mem::transmute(proc_ptr) };

    let mut info = RtlOsVersionInfoW {
        dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
        dw_major_version: 0,
        dw_minor_version: 0,
        dw_build_number: 0,
        dw_platform_id: 0,
        sz_csd_version: [0; 128],
    };
    // SAFETY: `info` has `dw_os_version_info_size` initialized to its exact byte size.
    if unsafe { rtl_get_version(&mut info) } != 0 {
        return String::new();
    }

    let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\0"
        .encode_utf16()
        .collect();
    let value_name: Vec<u16> = "UBR\0".encode_utf16().collect();
    let mut ubr: u32 = 0;
    let mut ubr_size: u32 = std::mem::size_of::<u32>() as u32;
    // SAFETY: `subkey` and `value_name` are NUL-terminated UTF-16 strings; `ubr` and `ubr_size`
    // point to valid stack storage sized for one `u32`.
    let reg_status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value_name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut ubr).cast::<c_void>(),
            &raw mut ubr_size,
        )
    };
    if reg_status != ERROR_SUCCESS {
        return String::new();
    }

    format!(
        "{}.{}.{}.{}",
        info.dw_major_version, info.dw_minor_version, info.dw_build_number, ubr
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_unit_may_fold_to_ascii_matches_exhaustive_bmp_probe() {
        for unit in 0x80u32..0x10000u32 {
            if (0xD800..=0xDFFF).contains(&unit) {
                continue;
            }
            let u = unit as u16;
            if TESTING_FORCE_EXCEPTIONAL[u as usize].load(Ordering::Relaxed) != 0 {
                continue;
            }
            let fast = unit_may_fold_to_ascii(u);
            let mut brute = false;
            for ascii in 0u16..0x80u16 {
                // SAFETY: `u` and `ascii` point to valid single UTF-16 code units on the stack.
                let res = unsafe { CompareStringOrdinal(&u, 1, &ascii, 1, 1) };
                if res == 0 || res == CSTR_EQUAL {
                    brute = true;
                    break;
                }
            }
            assert_eq!(fast, brute, "mismatch at BMP unit {u:#06x}");
        }
    }
}
