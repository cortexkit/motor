//! The host grows a checkout's disk file; the filesystem on it follows at boot.
use super::*;
use std::os::unix::fs::OpenOptionsExt;

#[derive(Debug, PartialEq, Eq)]
struct Geometry {
    block_size: u64,
    blocks: u64,
}

impl Geometry {
    fn parse(info: &str) -> io::Result<Self> {
        let data = info
            .lines()
            .find(|line| line.starts_with("data "))
            .ok_or_else(|| io::Error::other("xfs_info has no data geometry"))?;
        let number = |key: &str| -> io::Result<u64> {
            data.split_whitespace()
                .find_map(|word| word.strip_prefix(key))
                .ok_or_else(|| io::Error::other("missing XFS geometry field"))?
                .trim_end_matches(',')
                .parse()
                .map_err(io::Error::other)
        };
        let geometry = Self {
            block_size: number("bsize=")?,
            blocks: number("blocks=")?,
        };
        if geometry.block_size == 0 || geometry.blocks == 0 {
            return Err(io::Error::other("zero XFS geometry"));
        }
        Ok(geometry)
    }

    fn needs_grow(&self, device_bytes: u64) -> bool {
        device_bytes / self.block_size > self.blocks
    }
}

/// Grows the XFS filesystem mounted at /tenant to fill /dev/vdb when the
/// block device is larger than the filesystem, and does nothing otherwise.
pub(super) fn to_device() -> io::Result<()> {
    let device = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/dev/vdb")?;
    let mut bytes: u64 = 0;
    // BLKGETSIZE64 reports the block device's current size.
    if unsafe {
        libc::ioctl(
            device.as_raw_fd(),
            0x80081272_u32 as libc::Ioctl,
            &mut bytes,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let info = Command::new("xfs_info").arg("/tenant").output()?;
    if !info.status.success() {
        return Err(io::Error::other("xfs_info failed"));
    }
    let geometry = Geometry::parse(&String::from_utf8_lossy(&info.stdout))?;
    grow_if_needed(&geometry, bytes, || command("xfs_growfs", &["/tenant"]))
}

fn grow_if_needed(
    geometry: &Geometry,
    bytes: u64,
    grow: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if geometry.needs_grow(bytes) {
        grow()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_grows_only_a_larger_device() {
        let geometry = Geometry::parse("meta-data=/dev/vdb isize=512\ndata     = bsize=4096   blocks=26214400, imaxpct=25\nlog =internal bsize=4096 blocks=16384\n").unwrap();
        assert_eq!(
            geometry,
            Geometry {
                block_size: 4096,
                blocks: 26214400
            }
        );
        assert!(!geometry.needs_grow(100 << 30));
        assert!(!geometry.needs_grow((100 << 30) + 4095));
        assert!(geometry.needs_grow(600 << 30));
        assert!(!geometry.needs_grow(99 << 30));
        for info in [
            "",
            "data = bsize=0 blocks=1",
            "data = bsize=4096 blocks=oops",
        ] {
            assert!(Geometry::parse(info).is_err());
        }
    }

    #[test]
    fn repeated_boot_does_not_grow_matching_geometry() {
        let mut grows = 0;
        for blocks in [26214400, 157286400, 157286400] {
            let geometry = Geometry {
                block_size: 4096,
                blocks,
            };
            grow_if_needed(&geometry, 600 << 30, || {
                grows += 1;
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(grows, 1);
    }
}
