use crate::Result;
use std::{ffi::CString, mem::MaybeUninit, path::Path};

pub const GIB: u64 = 1 << 30;
// The Incus pool's 160 GiB reserve plus 10 GiB for new heavy workloads.
pub const HEAVY_LAUNCH_FLOOR: u64 = 170 * GIB;
pub const WARNING_FLOOR: u64 = 250_000_000_000;

pub fn heavy_launch_held(available_bytes: u64) -> bool {
    available_bytes < HEAVY_LAUNCH_FLOOR
}

pub fn available_bytes(pool: &Path) -> Result<u64> {
    if !pool.is_absolute() {
        return Err("storage_pool".into());
    }
    let path = CString::new(pool.as_os_str().as_encoded_bytes()).map_err(|_| "storage_pool")?;
    let mut data = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the structure only on success.
    if unsafe { libc::statvfs(path.as_ptr(), data.as_mut_ptr()) } != 0 {
        return Err("storage_stat".into());
    }
    let data = unsafe { data.assume_init() };
    Ok(data.f_bavail.saturating_mul(data.f_frsize))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heavy_launch_floor_uses_binary_gibibytes() {
        assert_eq!(HEAVY_LAUNCH_FLOOR, 182_536_110_080);
        assert!(heavy_launch_held(170_000_000_000));
        assert!(heavy_launch_held(HEAVY_LAUNCH_FLOOR - 1));
        assert!(!heavy_launch_held(HEAVY_LAUNCH_FLOOR));
        assert!(!heavy_launch_held(HEAVY_LAUNCH_FLOOR + 1));
    }
}
