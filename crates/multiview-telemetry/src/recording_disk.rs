//! Off-clock recorder capacity observations (REC-6 / REC-7).

pub use multiview_fssys::DiskSpace;
use std::path::Path;

/// Probe an existing recording directory on the writer thread, never the clock.
/// A failed probe returns no sample, **not** the last good reading. The writer
/// must still validate its target and handle open/write failures separately.
#[must_use]
pub fn probe(directory: &Path) -> Option<DiskSpace> {
    multiview_fssys::statvfs_avail(directory).ok().filter(valid)
}

/// Reject impossible capacities and the sensor's saturated conversion sentinel.
#[must_use]
pub fn valid(space: &DiskSpace) -> bool {
    space.total_bytes != 0
        && space.total_bytes != u64::MAX
        && space.avail_bytes <= space.total_bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_sample_does_not_fall_back_to_previous_capacity() {
        #[cfg(unix)]
        assert!(probe(Path::new(".")).is_some());
        #[cfg(not(unix))]
        assert!(probe(Path::new(".")).is_none());
        assert!(probe(Path::new("invalid\0path")).is_none());
    }
}
