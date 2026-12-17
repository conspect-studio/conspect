//! CUDA device numbers are process-local, not NVML indices. Resolve by UUID
//! before opening any media contexts. No SDK or link-time driver dependency.

#[cfg(any(target_os = "linux", test))]
fn resolve(id: &str, devices: &[[u8; 16]]) -> Option<usize> {
    let mut matches = devices.iter().enumerate().filter_map(|(ordinal, bytes)| {
        let hex = format!("{:032x}", u128::from_be_bytes(*bytes));
        let (first, rest) = hex.split_at(8);
        let (second, rest) = rest.split_at(4);
        let (third, rest) = rest.split_at(4);
        let (fourth, last) = rest.split_at(4);
        id.eq_ignore_ascii_case(&format!("GPU-{first}-{second}-{third}-{fourth}-{last}"))
            .then_some(ordinal)
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Map a canonical physical NVML UUID to the CUDA driver ordinal, or `None`
/// on a missing driver, incomplete inventory, masked device or ambiguous match.
/// Linux only for now. Call off clock: driver initialization can block.
#[must_use]
pub fn ordinal(id: &str) -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        resolve(id, &enumerate()?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = id;
        None
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn enumerate() -> Option<Vec<[u8; 16]>> {
    use libloading::{Library, Symbol};
    use std::ffi::{c_int, c_uint};
    use std::sync::OnceLock;

    type Init = unsafe extern "C" fn(c_uint) -> c_int;
    type Count = unsafe extern "C" fn(*mut c_int) -> c_int;
    type Get = unsafe extern "C" fn(*mut c_int, c_int) -> c_int;
    type Uuid = unsafe extern "C" fn(*mut [u8; 16], c_int) -> c_int;

    // Hold the driver for process lifetime: other media threads may already
    // have active contexts. Never unload it after a failed enumeration.
    static DRIVER: OnceLock<Option<Library>> = OnceLock::new();
    let driver = DRIVER
        .get_or_init(|| {
            // SAFETY: fixed system NVIDIA driver SONAME, trusted loader search
            // path as for libav's CUDA backend. No user-supplied path or symbol.
            unsafe { Library::new("libcuda.so.1") }.ok()
        })
        .as_ref()?;
    // SAFETY: CUDA Driver API on Linux uses C calling convention, int
    // CUdevice/CUresult and CUuuid of exactly 16 contiguous bytes (alignment
    // one). Outputs are initialized writable locals valid through each call.
    // Only successful calls supply inputs to the next one. v2 distinguishes
    // MIG instances from the physical card; never substitute the v1 UUID.
    unsafe {
        let init: Symbol<'_, Init> = driver.get(b"cuInit\0").ok()?;
        let count: Symbol<'_, Count> = driver.get(b"cuDeviceGetCount\0").ok()?;
        let get: Symbol<'_, Get> = driver.get(b"cuDeviceGet\0").ok()?;
        let uuid: Symbol<'_, Uuid> = driver.get(b"cuDeviceGetUuid_v2\0").ok()?;
        let mut n = 0;
        if init(0) != 0 || count(&raw mut n) != 0 || !(1..=1024).contains(&n) {
            return None;
        }
        let mut devices = Vec::with_capacity(usize::try_from(n).ok()?);
        for index in 0..n {
            let mut device = 0;
            let mut bytes = [0; 16];
            if get(&raw mut device, index) != 0 || uuid(&raw mut bytes, device) != 0 {
                return None;
            }
            devices.push(bytes);
        }
        Some(devices)
    }
}

#[cfg(test)]
mod tests {
    use super::resolve;

    #[test]
    fn driver_identity_witness() {
        if let Ok(id) = std::env::var("CONSPECT_TEST_CUDA_UUID") {
            // Run in a fresh process with CUDA_VISIBLE_DEVICES=<that UUID>.
            assert_eq!(super::ordinal(&id), Some(0));
            if let Ok(hidden) = std::env::var("CONSPECT_TEST_MASKED_UUID") {
                assert_eq!(super::ordinal(&hidden), None);
            }
        } else {
            assert_eq!(super::ordinal("not-a-device"), None);
        }
    }

    #[test]
    fn reordered_masked_unknown_and_duplicate_devices() {
        let id = "GPU-00112233-4455-6677-8899-aabbccddeeff";
        let a = 0x0011_2233_4455_6677_8899_aabb_ccdd_eeff_u128.to_be_bytes();
        let b = [7; 16];
        assert_eq!(resolve(id, &[b, a]), Some(1));
        assert_eq!(resolve(id, &[a]), Some(0));
        assert_eq!(resolve(id, &[b]), None);
        assert_eq!(resolve(id, &[a, b, a]), None);
        assert_eq!(resolve("GPU-00112233", &[a]), None);
        assert_eq!(
            resolve("MIG-00112233-4455-6677-8899-aabbccddeeff", &[a]),
            None
        );
    }
}
