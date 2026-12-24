//! The MBR partition table of a Raspberry Pi OS image: where its FAT boot partition is.

use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const SECTOR: u64 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    pub index: usize,
    pub kind: u8,
    /// Offset from the start of the disk, in bytes.
    pub start: u64,
    /// Length in bytes.
    pub size: u64,
}

/// The four primary partitions of an MBR sector; empty entries are left out.
pub fn parse(sector: &[u8]) -> Result<Vec<Partition>> {
    if sector.len() < 512 || sector[510] != 0x55 || sector[511] != 0xAA {
        bail!("no MBR partition table (the image is not a Raspberry Pi OS disk image)");
    }
    let mut out = Vec::new();
    for index in 0..4 {
        let e = &sector[446 + index * 16..446 + (index + 1) * 16];
        let kind = e[4];
        let lba = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64;
        let sectors = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as u64;
        if kind == 0 || sectors == 0 {
            continue;
        }
        if kind == 0xEE {
            bail!("the image has a GPT partition table; only MBR images (Raspberry Pi OS) are supported");
        }
        out.push(Partition { index: index + 1, kind, start: lba * SECTOR, size: sectors * SECTOR });
    }
    Ok(out)
}

/// Whether a disk that starts with `sector` still has partitions: any entry in its table, also one
/// that a GPT puts there for the programs that know none.
pub fn has_entries(sector: &[u8]) -> bool {
    sector.get(446..510).is_some_and(|table| table.iter().any(|&b| b != 0))
}

/// The first partition, which must be FAT: Raspberry Pi OS keeps `cmdline.txt` and the
/// cloud-init seed files there (`/boot/firmware` on the running system).
pub fn boot_partition(image: &Path) -> Result<Partition> {
    let mut sector = [0u8; 512];
    File::open(image)
        .and_then(|mut f| f.read_exact(&mut sector))
        .with_context(|| format!("reading the partition table of {}", image.display()))?;
    let parts = parse(&sector)?;
    let Some(first) = parts.first().copied() else {
        bail!("the image has no partitions");
    };
    // 0x0b/0x0c FAT32, 0x0e FAT16 LBA, 0x06 FAT16.
    if !matches!(first.kind, 0x0b | 0x0c | 0x0e | 0x06) {
        bail!("the first partition is not FAT (type 0x{:02x})", first.kind);
    }
    Ok(first)
}

/// The image's partition table with its root partition (the second and last) made to fill a disk
/// of `disk_size` bytes, or `None` when it fills it already.
///
/// Raspberry Pi OS does this on the first start (`resize` on the kernel command line), and gives
/// the disk a new ID in the same step: the new ID goes into `cmdline.txt` and `/etc/fstab` at once,
/// but into the partition table only some seconds later, so a FIBER reset or cut off in between
/// looks for a disk that is not there and never starts again (seen on a FIBER, 2026-12-06). Grown
/// here, the table is final as written. Only the partition's length changes, and its end in the
/// old cylinder-head-sector form that nothing reads; the disk ID stays the image's.
pub fn grow_root(sector: &[u8], disk_size: u64) -> Result<Option<[u8; 512]>> {
    let parts = parse(sector)?;
    let &[boot, root] = parts.as_slice() else {
        bail!("the image has {} partitions, not Raspberry Pi OS's two", parts.len());
    };
    if boot.index != 1 || root.index != 2 || root.kind != 0x83 || root.start < boot.start + boot.size {
        bail!("the image's partitions are not Raspberry Pi OS's (the boot partition, then the root)");
    }
    // A partition table counts sectors in 32 bits: it reaches 2 TiB at most.
    let disk_sectors = (disk_size / SECTOR).min(1 << 32);
    let start = root.start / SECTOR;
    let sectors = disk_sectors.saturating_sub(start);
    if sectors <= root.size / SECTOR {
        return Ok(None);
    }
    let mut table = [0u8; 512];
    table.copy_from_slice(&sector[..512]);
    let e = &mut table[446 + 16..446 + 32];
    e[5..8].copy_from_slice(&chs(start + sectors - 1));
    e[12..16].copy_from_slice(&(sectors as u32).to_le_bytes());
    Ok(Some(table))
}

/// A sector's place as a partition entry gives it in cylinders, heads and sectors, with the 255
/// heads and 63 sectors the image's own entries use; past what that can say, its largest value,
/// as partitioning tools write it.
fn chs(lba: u64) -> [u8; 3] {
    const HEADS: u64 = 255;
    const SECTORS: u64 = 63;
    let cylinder = lba / (HEADS * SECTORS);
    if cylinder > 1023 {
        return [0xFE, 0xFF, 0xFF];
    }
    let head = lba / SECTORS % HEADS;
    let sector = lba % SECTORS + 1;
    [head as u8, ((cylinder >> 2) & 0xC0) as u8 | sector as u8, (cylinder & 0xFF) as u8]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The partition table of the FIBER platform 1.0.1's ready-made image, as it is.
    fn platform_image() -> Vec<u8> {
        let mut s = vec![0u8; 512];
        s[440..444].copy_from_slice(&0x27b9_4958u32.to_le_bytes());
        s[446..462].copy_from_slice(&[0, 0x00, 0x01, 0x80, 0x0c, 0x03, 0xe0, 0xff, 0, 0x40, 0, 0, 0, 0, 0x10, 0]);
        let root = [0, 0x4a, 0x09, 0x42, 0x83, 0x39, 0x79, 0xc0, 0, 0x40, 0x10, 0, 0, 0xa0, 0x5d, 0];
        s[462..478].copy_from_slice(&root);
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    #[test]
    fn the_root_fills_the_disk_and_nothing_else_changes() {
        let image = platform_image();
        // The entry's own end, worked out the same way: the geometry is the image's.
        assert_eq!(chs(1_064_960 + 6_135_808 - 1), [0x39, 0x79, 0xc0]);
        // An 8 GB eMMC, as the FIBER's: the length Raspberry Pi OS's first start gave it there.
        let table = grow_root(&image, 7_818_182_656).unwrap().unwrap();
        let parts = parse(&table).unwrap();
        assert_eq!(parts[1].start, 1_064_960 * 512);
        assert_eq!(parts[1].size, 14_204_928 * 512);
        assert_eq!(table[446 + 16 + 5..446 + 16 + 8], chs(1_064_960 + 14_204_928 - 1));
        let changed: Vec<usize> = (0..512).filter(|&i| table[i] != image[i]).collect();
        assert!(changed.iter().all(|i| (467..470).contains(i) || (474..478).contains(i)), "{changed:?}");
        assert_eq!(table[440..444], image[440..444], "the disk ID stays");
        // A 32 GB eMMC is past what the old form can say; a disk past 2 TiB stops at 2 TiB.
        let table = grow_root(&image, 32 << 30).unwrap().unwrap();
        assert_eq!(table[446 + 16 + 5..446 + 16 + 8], [0xFE, 0xFF, 0xFF]);
        let table = grow_root(&image, 4 << 40).unwrap().unwrap();
        assert_eq!(parse(&table).unwrap()[1].size, ((1u64 << 32) - 1_064_960) * 512);
    }

    #[test]
    fn a_disk_the_root_fills_already_is_left_as_it_is() {
        let image = platform_image();
        assert_eq!(grow_root(&image, 7_200_768 * 512).unwrap(), None);
        assert_eq!(grow_root(&image, 1 << 30).unwrap(), None);
    }

    #[test]
    fn grows_only_raspberry_pi_os_layout() {
        let mut three = platform_image();
        entry(&mut three, 2, 0x83, 8_000_000, 1000);
        assert!(grow_root(&three, 8 << 30).is_err());
        let mut swap = platform_image();
        swap[446 + 16 + 4] = 0x82;
        assert!(grow_root(&swap, 8 << 30).is_err());
        let mut one = platform_image();
        one[462..478].fill(0);
        assert!(grow_root(&one, 8 << 30).is_err());
    }

    fn entry(sector: &mut [u8], index: usize, kind: u8, lba: u32, sectors: u32) {
        let e = &mut sector[446 + index * 16..446 + (index + 1) * 16];
        e[4] = kind;
        e[8..12].copy_from_slice(&lba.to_le_bytes());
        e[12..16].copy_from_slice(&sectors.to_le_bytes());
    }

    #[test]
    fn reads_raspios_layout() {
        let mut s = vec![0u8; 512];
        s[510] = 0x55;
        s[511] = 0xAA;
        entry(&mut s, 0, 0x0c, 16384, 1_048_576);
        entry(&mut s, 1, 0x83, 1_064_960, 4_000_000);
        let p = parse(&s).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].start, 16384 * 512);
        assert_eq!(p[0].size, 1_048_576 * 512);
        assert_eq!(p[1].kind, 0x83);
    }

    #[test]
    fn tells_a_disk_with_partitions_from_a_cleared_one() {
        assert!(has_entries(&platform_image()));
        let mut gpt = vec![0u8; 512];
        entry(&mut gpt, 0, 0xEE, 1, 100);
        assert!(has_entries(&gpt));
        // Cleared, with the boot code and the disk ID left there or not.
        assert!(!has_entries(&[0u8; 4096]));
        let mut cleared = platform_image();
        cleared[446..510].fill(0);
        cleared[..440].fill(0xFA);
        assert!(!has_entries(&cleared));
    }

    #[test]
    fn refuses_no_signature_and_gpt() {
        assert!(parse(&[0u8; 512]).is_err());
        let mut s = vec![0u8; 512];
        s[510] = 0x55;
        s[511] = 0xAA;
        entry(&mut s, 0, 0xEE, 1, 100);
        assert!(parse(&s).is_err());
    }
}
