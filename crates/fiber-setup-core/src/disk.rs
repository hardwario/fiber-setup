//! Block devices: finding the FIBER's eMMC, and writing and reading it back.
//!
//! Only a disk that rpiboot exposed on the FIBER's own USB port, with the CM4 gadget's SCSI
//! identity, is ever written (`flash.rs`).
//!
//! The probe here reads sysfs, so it is Linux's; on macOS the disks come from the I/O Registry and
//! are opened through `macos.rs`, on Windows from its storage management through `windows.rs`.

use crate::event::{Cancel, Event, Phase, Sink, Throttle};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(target_os = "macos")]
use std::os::unix::fs::FileTypeExt;
#[cfg(all(unix, not(target_os = "macos")))]
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", windows, test))]
use std::sync::{Mutex, PoisonError};
#[cfg(any(target_os = "macos", windows, test))]
use std::time::{Duration, Instant};

const CHUNK: usize = 4 << 20;
const ALIGN: usize = 4096;
/// How much is written between flushes to the eMMC.
const SYNC_EVERY: u64 = 64 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockDevice {
    pub path: String,
    pub size: u64,
    pub vendor: Option<String>,
    pub model: Option<String>,
    pub removable: bool,
    /// The USB path of the port the disk hangs on (`3-2`).
    pub usb_port: Option<String>,
    /// For the CM4 gadget: the CM4's serial number.
    pub usb_serial: Option<String>,
}

impl BlockDevice {
    /// The CM4 eMMC as rpiboot exposes it: a removable USB disk with SCSI vendor `mmcblk0` (the
    /// mass-storage gadget) or `RPi-MSD-` model `0001` (the boot ROM's own mass storage).
    pub fn looks_like_cm4_emmc(&self) -> bool {
        let v = self.vendor.as_deref().unwrap_or("").to_lowercase();
        let m = self.model.as_deref().unwrap_or("");
        self.removable && (v.starts_with("mmcblk") || (v.starts_with("rpi-msd") && m.starts_with("0001")))
    }

    pub fn name(&self) -> &str {
        self.path.trim_start_matches("/dev/")
    }
}

/// The disks on this computer, as they are now. On macOS only those behind a USB device: the
/// others are never a FIBER.
pub fn list() -> std::io::Result<Vec<BlockDevice>> {
    #[cfg(target_os = "macos")]
    return crate::macos::disks().map_err(|e| std::io::Error::other(format!("{e:#}")));
    #[cfg(windows)]
    return crate::windows::disks().map_err(|e| std::io::Error::other(format!("{e:#}")));
    #[cfg(all(unix, not(target_os = "macos")))]
    list_in(Path::new("/sys/block"))
}

/// [`list`] for a loop that waits for a disk. Every FIBER of a batch asks twice a second while its
/// memory comes up, and an answer takes macOS a fifth of a second and Windows a program of its own:
/// one that is young serves them all. What is decided right before a write asks [`list`].
pub fn list_recent() -> std::io::Result<Vec<BlockDevice>> {
    #[cfg(any(target_os = "macos", windows))]
    {
        const YOUNG: Duration = Duration::from_millis(if cfg!(windows) { 1000 } else { 300 });
        static LAST: Recent<Vec<BlockDevice>> = Recent::new(YOUNG);
        LAST.get(list)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    list()
}

/// The last answer to a question that is asked often and by many at once.
#[cfg(any(target_os = "macos", windows, test))]
struct Recent<T> {
    last: Mutex<Option<(Instant, T)>>,
    /// For how long an answer is given again.
    young: Duration,
}

#[cfg(any(target_os = "macos", windows, test))]
impl<T: Clone> Recent<T> {
    const fn new(young: Duration) -> Self {
        Self { last: Mutex::new(None), young }
    }

    /// The last answer while it is young, else a new one. Whoever asks meanwhile waits for that one
    /// instead of asking too. A failure is given to the one who asked and is not kept.
    fn get<E>(&self, ask: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, answer)) = last.as_ref()
            && at.elapsed() < self.young
        {
            return Ok(answer.clone());
        }
        let answer = ask()?;
        *last = Some((Instant::now(), answer.clone()));
        Ok(answer)
    }
}

/// The disks in a sysfs block directory (Linux).
pub fn list_in(root: &Path) -> std::io::Result<Vec<BlockDevice>> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if ["loop", "ram", "dm-", "zram", "sr"].iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let base = entry.path();
        let read = |f: &str| {
            std::fs::read_to_string(base.join(f)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        };
        let Some(sectors) = read("size").and_then(|s| s.parse::<u64>().ok()) else { continue };
        let (usb_serial, usb_port) = usb_identity(&base);
        out.push(BlockDevice {
            path: format!("/dev/{name}"),
            size: sectors.saturating_mul(512),
            vendor: read("device/vendor"),
            model: read("device/model"),
            removable: read("removable").as_deref() == Some("1"),
            usb_port,
            usb_serial,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Walks up from `/sys/block/<dev>/device` to the USB device; its directory is named after the
/// port.
fn usb_identity(block: &Path) -> (Option<String>, Option<String>) {
    let Ok(mut dir) = std::fs::canonicalize(block.join("device")) else { return (None, None) };
    for _ in 0..10 {
        if dir.join("idVendor").is_file() {
            let serial = std::fs::read_to_string(dir.join("serial"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            return (serial, dir.file_name().map(|n| n.to_string_lossy().into_owned()));
        }
        match dir.parent() {
            Some(p) => dir = p.to_path_buf(),
            None => break,
        }
    }
    (None, None)
}

/// Whether the disk or one of its partitions is mounted.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn is_mounted(dev: &BlockDevice) -> bool {
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else { return false };
    let prefix = dev.path.as_str();
    mounts.lines().filter_map(|l| l.split_whitespace().next()).any(|src| {
        src == prefix
            || src.strip_prefix(prefix).is_some_and(|rest| {
                let rest = rest.strip_prefix('p').unwrap_or(rest);
                !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
            })
    })
}

/// Nothing of the disk may be mounted while it is written. On Linux a mounted FIBER is refused:
/// the udev rule keeps the desktop from mounting its partitions, so a mount is somebody's choice.
/// macOS mounts every disk it sees, so there the FIBER's volumes are unmounted. So does Windows,
/// which lets go of a volume only with its partition: there the old partition table is removed
/// (the write would wipe it first anyway).
pub fn free_for_writing(dev: &BlockDevice) -> Result<()> {
    #[cfg(target_os = "macos")]
    return crate::macos::unmount(dev);
    #[cfg(windows)]
    return crate::windows::clean(dev);
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if is_mounted(dev) {
            bail!("{} is mounted on this computer; unmount it and try again", dev.path);
        }
        Ok(())
    }
}

/// Bytes that go over the image's own, from `offset` in the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    pub offset: u64,
    pub bytes: Vec<u8>,
}

/// What goes where: the raw image, with the parts of its boot partition that the settings
/// changed laid over it.
pub struct Source<'a> {
    pub raw: &'a Path,
    pub size: u64,
    pub patches: &'a [Patch],
}

impl Source<'_> {
    /// Fills `buf` with the image bytes at `offset`, patched.
    fn read_at(&self, file: &mut File, offset: u64, buf: &mut [u8]) -> Result<()> {
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf).with_context(|| format!("reading the image at {offset}"))?;
        for patch in self.patches {
            let start = offset.max(patch.offset);
            let end = (offset + buf.len() as u64).min(patch.offset + patch.bytes.len() as u64);
            if start < end {
                let b = (start - offset) as usize;
                let p = (start - patch.offset) as usize;
                let len = (end - start) as usize;
                buf[b..b + len].copy_from_slice(&patch.bytes[p..p + len]);
            }
        }
        Ok(())
    }

    fn chunks(&self) -> u64 {
        self.size.div_ceil(CHUNK as u64)
    }
}

/// Where to write: the eMMC, or a plain file for testing without a FIBER.
pub enum Target {
    Device(PathBuf),
    File(PathBuf),
}

impl Target {
    pub fn path(&self) -> &Path {
        match self {
            Target::Device(p) | Target::File(p) => p,
        }
    }

    fn open_write(&self) -> Result<File> {
        match self {
            Target::Device(p) => open_device(p),
            Target::File(p) => {
                // The CLI's --to-file must never become a way to write a disk.
                if let Ok(meta) = std::fs::symlink_metadata(p)
                    && !meta.file_type().is_file()
                {
                    bail!("{} exists and is not a regular file", p.display());
                }
                Ok(OpenOptions::new().write(true).create(true).truncate(true).open(p)?)
            }
        }
    }
}

/// Opens the eMMC for writing.
#[cfg(all(unix, not(target_os = "macos")))]
fn open_device(p: &Path) -> Result<File> {
    let meta = std::fs::metadata(p).with_context(|| format!("{} is gone", p.display()))?;
    if !meta.file_type().is_block_device() {
        bail!("{} is not a disk", p.display());
    }
    // O_EXCL on a block device fails while it (or a partition) is mounted or in use.
    let f = OpenOptions::new().write(true).custom_flags(libc::O_EXCL).open(p).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            anyhow::anyhow!("no permission to write {} (allow USB access first)", p.display())
        } else {
            anyhow::anyhow!("cannot open {} for writing: {e}", p.display())
        }
    })?;
    // The device node opened must still be the disk that was checked: compare its
    // major:minor with the kernel's record for that name.
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let sys = std::fs::read_to_string(Path::new("/sys/block").join(&name).join("dev")).unwrap_or_default();
    let rdev = f.metadata()?.rdev();
    if sys.trim() != format!("{}:{}", dev_major(rdev), dev_minor(rdev)) {
        bail!("{} changed while opening it; not writing", p.display());
    }
    Ok(f)
}

/// Opens the eMMC for writing, and for reading it back: macOS asks for the password for each
/// open, so one handle does both. It checks there that the disk is a FIBER's.
#[cfg(target_os = "macos")]
fn open_device(p: &Path) -> Result<File> {
    crate::macos::open_disk(p)
}

/// Opens the eMMC for writing and for reading it back, as on macOS with one handle for both.
/// It checks there that the disk is a FIBER's.
#[cfg(windows)]
fn open_device(p: &Path) -> Result<File> {
    crate::windows::open_disk(p)
}

/// glibc's encoding of a device number.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn dev_major(dev: u64) -> u64 {
    ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff)
}

#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn dev_minor(dev: u64) -> u64 {
    (dev & 0xff) | ((dev >> 12) & !0xff)
}

/// Makes sure what was written is on the disk. `all` includes the file's size and times.
fn flush(out: &File, all: bool) -> std::io::Result<()> {
    // A disk on macOS is written through its raw device: every write is on the disk when it
    // returns, and the full flush that std asks for there (F_FULLFSYNC) is for files only.
    #[cfg(target_os = "macos")]
    if out.metadata()?.file_type().is_char_device() {
        return Ok(rustix::fs::fsync(out)?);
    }
    if all { out.sync_all() } else { out.sync_data() }
}

/// Writes the image so that a stop half way never leaves a disk that boots: the old partition
/// table is wiped and flushed first, then everything but the first chunk is written, and the
/// first chunk (with the new partition table) goes last. Flushing every [`SYNC_EVERY`] bytes keeps
/// the progress honest and lets Cancel act within seconds instead of after a long final flush.
pub fn write(src: &Source<'_>, target: &Target, events: Sink<'_>, cancel: &Cancel) -> Result<()> {
    write_open(src, target, events, cancel).map(drop)
}

/// [`write`], giving back the target still open.
fn write_open(src: &Source<'_>, target: &Target, events: Sink<'_>, cancel: &Cancel) -> Result<File> {
    events(Event::Phase { phase: Phase::Write });
    if let (Target::File(p), Ok(raw)) = (target, std::fs::canonicalize(src.raw))
        && std::fs::canonicalize(p).is_ok_and(|t| t == raw)
    {
        bail!("{} is the source image; choose another file", p.display());
    }
    let mut input = File::open(src.raw).with_context(|| format!("opening {}", src.raw.display()))?;
    let mut out = target.open_write()?;
    write_to(src, &mut input, &mut out, target.path(), events, cancel)?;
    Ok(out)
}

fn write_to(
    src: &Source<'_>,
    input: &mut File,
    out: &mut File,
    path: &Path,
    events: Sink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let path = path.display().to_string();
    let mut buf = vec![0u8; CHUNK];
    let first = (src.size).min(CHUNK as u64) as usize;
    out.write_all(&buf[..first]).with_context(|| format!("clearing the partition table of {path}"))?;
    flush(out, false).with_context(|| format!("flushing {path}"))?;

    let mut throttle = Throttle::new(Phase::Write, src.size);
    let mut unsynced = 0u64;
    let mut done = 0u64;
    for i in 1..src.chunks() {
        cancel.check()?;
        let offset = i * CHUNK as u64;
        let len = (src.size - offset).min(CHUNK as u64) as usize;
        src.read_at(input, offset, &mut buf[..len])?;
        out.seek(SeekFrom::Start(offset))?;
        out.write_all(&buf[..len]).with_context(|| format!("writing {path} at {offset}"))?;
        unsynced += len as u64;
        if unsynced >= SYNC_EVERY {
            flush(out, false).with_context(|| format!("flushing {path}"))?;
            done += unsynced;
            unsynced = 0;
            throttle.report(events, done);
        }
    }
    flush(out, false).with_context(|| format!("flushing {path}"))?;
    cancel.check()?;
    src.read_at(input, 0, &mut buf[..first])?;
    out.seek(SeekFrom::Start(0))?;
    let table = out.write_all(&buf[..first]).with_context(|| format!("writing the partition table of {path}"));
    let table = table.and_then(|()| flush(out, true).with_context(|| format!("flushing {path}")));
    // Whatever of it is on the disk must not start a FIBER that is reported as failed.
    table.map_err(|why| unbootable(src, out, &path, events, why))?;
    throttle.report(events, src.size);
    Ok(())
}

/// Clears the partition table again of a target that is written, but was not found to be right: the
/// check found a difference, or did not come to its end. Put aside with the good ones, the FIBER
/// would start, and its damage would show later, as a fault nobody can explain. Gives back `why`,
/// and says so if the table could not be cleared.
fn unbootable(src: &Source<'_>, out: &mut File, path: &str, events: Sink<'_>, why: anyhow::Error) -> anyhow::Error {
    let nothing = vec![0u8; src.size.min(CHUNK as u64) as usize];
    let cleared = out.seek(SeekFrom::Start(0)).and_then(|_| out.write_all(&nothing)).and_then(|()| flush(out, false));
    match cleared {
        Ok(()) => {
            let line =
                format!("The partition table of {path} is cleared again: it does not start until it is written anew");
            events(Event::Log { line });
            why
        }
        // Said as a failure even if it was Cancel: "stopped" would hide that this one may start.
        Err(e) => anyhow::anyhow!("{why:#}. This FIBER may start all the same ({e}): do not use it, write it again"),
    }
}

/// A buffer whose start is aligned for O_DIRECT, found inside a slightly larger Vec.
struct Aligned {
    buf: Vec<u8>,
    start: usize,
}

impl Aligned {
    fn new(len: usize) -> Self {
        let buf = vec![0u8; len + ALIGN];
        let addr = buf.as_ptr() as usize;
        let start = (ALIGN - addr % ALIGN) % ALIGN;
        Self { buf, start }
    }

    fn slice(&mut self, len: usize) -> &mut [u8] {
        &mut self.buf[self.start..self.start + len]
    }
}

/// Reads everything back and compares it with what was meant to be written. O_DIRECT reads the
/// device, not the copy the kernel still has in memory from the write.
pub fn verify(src: &Source<'_>, target: &Target, events: Sink<'_>, cancel: &Cancel) -> Result<()> {
    events(Event::Phase { phase: Phase::Verify });
    let mut disk = open_verify(target)?;
    verify_from(src, &mut disk, target.path(), events, cancel)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_verify(target: &Target) -> Result<File> {
    let path = target.path();
    match (OpenOptions::new().read(true).custom_flags(libc::O_DIRECT).open(path), target) {
        (Ok(f), _) => Ok(f),
        // Some file systems (tmpfs) refuse O_DIRECT; a test file there is read normally. A disk
        // never is, or the check would compare the kernel's cached copy with itself.
        (Err(_), Target::File(_)) => File::open(path).with_context(|| format!("opening {} to verify", path.display())),
        (Err(e), Target::Device(_)) => bail!("cannot read {} back directly: {e}", path.display()),
    }
}

/// macOS and Windows have no O_DIRECT: a disk is read through its raw device, never from
/// memory, and for a file macOS switches the cache off (where the file system can).
#[cfg(any(target_os = "macos", windows))]
fn open_verify(target: &Target) -> Result<File> {
    match target {
        Target::Device(p) => open_device(p),
        Target::File(p) => {
            let f = File::open(p).with_context(|| format!("opening {} to verify", p.display()))?;
            #[cfg(target_os = "macos")]
            let _ = rustix::fs::fcntl_nocache(&f, true);
            Ok(f)
        }
    }
}

/// Writes and reads back in one go. The same as [`write`] and then [`verify`], except that a target
/// that does not pass the check is left without a partition table ([`unbootable`]).
pub fn write_and_verify(src: &Source<'_>, target: &Target, events: Sink<'_>, cancel: &Cancel) -> Result<()> {
    let out = write_open(src, target, events, cancel)?;
    read_back(src, target, out, events, cancel)
}

/// Opens several eMMCs for writing (and, on macOS and Windows, for reading back): one result
/// for each path, in their order. macOS asks for the password once for all of them.
pub fn open_devices(paths: &[PathBuf]) -> Vec<Result<File>> {
    #[cfg(target_os = "macos")]
    return crate::macos::open_disks(paths);
    #[cfg(not(target_os = "macos"))]
    paths.iter().map(|p| open_device(p)).collect()
}

/// [`write_and_verify`] onto a target that is open for writing already ([`open_devices`]): a
/// batch opens all its disks first, so that macOS asks once and not again for every FIBER,
/// minutes apart.
pub fn write_and_verify_open(
    src: &Source<'_>,
    target: &Target,
    mut out: File,
    events: Sink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    events(Event::Phase { phase: Phase::Write });
    let mut input = File::open(src.raw).with_context(|| format!("opening {}", src.raw.display()))?;
    write_to(src, &mut input, &mut out, target.path(), events, cancel)?;
    read_back(src, target, out, events, cancel)
}

/// [`verify`] of what was just written through `out`, which stays open until the check is through:
/// a target that does not pass loses its partition table through it, and until then nobody mounts
/// the new partitions.
fn read_back(src: &Source<'_>, target: &Target, mut out: File, events: Sink<'_>, cancel: &Cancel) -> Result<()> {
    let checked = verify_written(src, target, &mut out, events, cancel);
    checked.map_err(|why| unbootable(src, &mut out, &target.path().display().to_string(), events, why))
}

/// A disk on macOS and Windows is read back through the handle it was written with: each open asks
/// for the password on macOS.
#[cfg(any(target_os = "macos", windows))]
fn verify_written(src: &Source<'_>, target: &Target, out: &mut File, events: Sink<'_>, cancel: &Cancel) -> Result<()> {
    let Target::Device(p) = target else { return verify(src, target, events, cancel) };
    events(Event::Phase { phase: Phase::Verify });
    out.seek(SeekFrom::Start(0)).with_context(|| format!("reading back {}", p.display()))?;
    verify_from(src, out, p, events, cancel)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn verify_written(src: &Source<'_>, target: &Target, _out: &mut File, events: Sink<'_>, cancel: &Cancel) -> Result<()> {
    verify(src, target, events, cancel)
}

fn verify_from(src: &Source<'_>, disk: &mut File, path: &Path, events: Sink<'_>, cancel: &Cancel) -> Result<()> {
    let mut input = File::open(src.raw)?;
    let mut expected = vec![0u8; CHUNK];
    let mut aligned = Aligned::new(CHUNK);
    let mut throttle = Throttle::new(Phase::Verify, src.size);
    let mut offset = 0u64;
    while offset < src.size {
        cancel.check()?;
        let len = (src.size - offset).min(CHUNK as u64) as usize;
        src.read_at(&mut input, offset, &mut expected[..len])?;
        // O_DIRECT wants whole sectors; images are whole sectors, but round up to be safe.
        let want = len.div_ceil(512) * 512;
        let got = aligned.slice(want);
        let mut filled = 0;
        while filled < len {
            let n = disk.read(&mut got[filled..]).with_context(|| format!("reading back {}", path.display()))?;
            if n == 0 {
                bail!("{} ended at {} bytes while verifying", path.display(), offset + filled as u64);
            }
            filled += n;
        }
        if got[..len] != expected[..len] {
            let at = got[..len].iter().zip(&expected[..len]).position(|(a, b)| a != b).unwrap_or(0);
            bail!("verify failed: the eMMC differs from the image at byte {} (bad cable or eMMC?)", offset + at as u64);
        }
        offset += len as u64;
        throttle.report(events, offset);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_patched_and_verifies() {
        let t = tempfile::tempdir().unwrap();
        let raw = t.path().join("img.raw");
        let size = (CHUNK * 2 + 4096) as u64;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        std::fs::write(&raw, &data).unwrap();
        let patch = vec![0xAAu8; 10_000];
        let src = Source { raw: &raw, size, patches: &[Patch { offset: CHUNK as u64 - 5000, bytes: patch.clone() }] };
        let target = Target::File(t.path().join("out.img"));
        let noop = |_e: Event| {};
        write(&src, &target, &noop, &Cancel::new()).unwrap();
        verify(&src, &target, &noop, &Cancel::new()).unwrap();
        let out = std::fs::read(target.path()).unwrap();
        assert_eq!(out.len() as u64, size);
        let p = CHUNK - 5000;
        assert_eq!(&out[..p], &data[..p]);
        assert!(out[p..p + 10_000].iter().all(|&b| b == 0xAA));
        assert_eq!(&out[p + 10_000..], &data[p + 10_000..]);
        // A changed byte must fail the verify.
        let mut bad = out.clone();
        bad[123] ^= 1;
        std::fs::write(target.path(), &bad).unwrap();
        assert!(verify(&src, &target, &noop, &Cancel::new()).is_err());
    }

    /// A disk's raw device is not a file: whole sectors only, and its own idea of flushing. No
    /// FIBER is at hand in a test, so a scratch disk image stands in for its eMMC. Opened as
    /// this user, it can only be that image: real disks belong to root.
    #[cfg(target_os = "macos")]
    #[test]
    fn writes_and_verifies_a_raw_disk() {
        use std::os::unix::fs::MetadataExt;
        use std::process::Command;

        struct Attached(String);
        impl Drop for Attached {
            fn drop(&mut self) {
                let _ = Command::new("/usr/bin/hdiutil").args(["detach", "-force", &self.0]).output();
            }
        }

        let t = tempfile::tempdir().unwrap();
        let backing = t.path().join("emmc.img");
        File::create(&backing).unwrap().set_len(16 << 20).unwrap();
        let out = Command::new("/usr/bin/hdiutil")
            .args(["attach", "-nomount", "-imagekey", "diskimage-class=CRawDiskImage"])
            .arg(&backing)
            .output()
            .unwrap();
        assert!(out.status.success(), "hdiutil: {}", String::from_utf8_lossy(&out.stderr));
        let dev = String::from_utf8_lossy(&out.stdout).split_whitespace().next().unwrap().to_string();
        let attached = Attached(dev.clone());
        let raw = std::path::PathBuf::from(dev.replacen("/dev/disk", "/dev/rdisk", 1));
        assert_eq!(std::fs::metadata(&raw).unwrap().uid(), std::fs::metadata(&backing).unwrap().uid());

        let image = t.path().join("img.raw");
        let size = (CHUNK * 2 + 4096) as u64;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        std::fs::write(&image, &data).unwrap();
        let patch = vec![0xAAu8; 10_000];
        let src = Source { raw: &image, size, patches: &[Patch { offset: CHUNK as u64 - 5000, bytes: patch.clone() }] };
        let noop = |_e: Event| {};
        let mut input = File::open(&image).unwrap();
        let mut disk = OpenOptions::new().read(true).write(true).open(&raw).unwrap();
        write_to(&src, &mut input, &mut disk, &raw, &noop, &Cancel::new()).unwrap();
        disk.seek(SeekFrom::Start(0)).unwrap();
        verify_from(&src, &mut disk, &raw, &noop, &Cancel::new()).unwrap();

        // One changed sector must fail the verify.
        disk.seek(SeekFrom::Start(8192)).unwrap();
        disk.write_all(&[0x55u8; 512]).unwrap();
        disk.seek(SeekFrom::Start(0)).unwrap();
        let target = Target::Device(raw);
        let err = read_back(&src, &target, disk, &noop, &Cancel::new()).unwrap_err();
        assert!(err.to_string().contains("at byte 8192"), "{err}");

        // What went to the device is in the file behind it, but for the start with the partition
        // table, which is cleared again.
        drop(attached);
        let written = std::fs::read(&backing).unwrap();
        assert!(written[..CHUNK].iter().all(|&b| b == 0));
        assert!(written[CHUNK..CHUNK + 5000].iter().all(|&b| b == 0xAA));
        assert_eq!(&written[CHUNK + 5000..size as usize], &data[CHUNK + 5000..]);
    }

    /// The same on Windows, where a virtual disk (VHD) stands in for the eMMC. It first gets a
    /// mounted volume, as a FIBER that was set up before has, which must be gone before the
    /// write. Needs administrator rights, as the app has; without them the test passes unrun.
    #[cfg(windows)]
    #[test]
    fn writes_and_verifies_a_raw_disk() {
        use std::process::Command;

        fn diskpart(lines: &[String]) -> Option<std::process::Output> {
            let script = tempfile::Builder::new().suffix(".txt").tempfile().unwrap();
            std::fs::write(script.path(), lines.join("\r\n")).unwrap();
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let diskpart = Path::new(&root).join("System32").join("diskpart.exe");
            // Started without administrator rights, diskpart cannot start at all.
            Command::new(diskpart).arg("/s").arg(script.path()).output().ok()
        }
        struct Attached(String);
        impl Drop for Attached {
            fn drop(&mut self) {
                let _ = diskpart(&[format!("select vdisk file=\"{}\"", self.0), "detach vdisk".into()]);
            }
        }

        let t = tempfile::tempdir().unwrap();
        // By its full path: the temporary folder often comes in Windows' short form
        // (`RUNNER~1`), under which the disk service does not know a disk it attached.
        let folder = std::fs::canonicalize(t.path()).unwrap().display().to_string();
        let vhd = format!(r"{}\emmc.vhd", folder.trim_start_matches(r"\\?\"));
        let disk_size: u64 = 64 << 20;
        let Some(out) =
            diskpart(&[format!("create vdisk file=\"{vhd}\" maximum=64 type=fixed"), "attach vdisk".into()])
        else {
            assert!(std::env::var_os("CI").is_none(), "CI has administrator rights, so it must run there");
            eprintln!("not run: needs administrator rights");
            return;
        };
        assert!(out.status.success(), "diskpart: {}", String::from_utf8_lossy(&out.stdout));
        let attached = Attached(vhd);
        let find = || {
            let all = crate::windows::probe().unwrap();
            let mut ours =
                all.iter().filter(|p| p.size == disk_size && !p.boot && !p.system && p.bus.contains("Virtual"));
            let one = ours.next().cloned();
            assert!(ours.next().is_none(), "more than one 64 MB virtual disk: {all:?}");
            one.unwrap_or_else(|| panic!("the virtual disk is not among {all:?}"))
        };
        let emmc = find();

        // A volume on it, mounted: Windows refuses to write into it through the disk.
        let out = diskpart(&[
            format!("select disk {}", emmc.number),
            "create partition primary".into(),
            "format fs=fat32 quick".into(),
            "assign".into(),
        ])
        .unwrap();
        assert!(out.status.success(), "diskpart: {}", String::from_utf8_lossy(&out.stdout));
        crate::windows::clean_disk(&emmc.path, &emmc.bus).unwrap();
        // Still the same disk under the same path.
        assert_eq!(find().path, emmc.path);

        let image = t.path().join("img.raw");
        let size = (CHUNK * 2 + 4096) as u64;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        std::fs::write(&image, &data).unwrap();
        let patch = vec![0xAAu8; 10_000];
        let src = Source { raw: &image, size, patches: &[Patch { offset: CHUNK as u64 - 5000, bytes: patch.clone() }] };
        let noop = |_e: Event| {};
        let path = Path::new(&emmc.path);
        let mut input = File::open(&image).unwrap();
        let mut disk = OpenOptions::new().read(true).write(true).open(path).unwrap();
        write_to(&src, &mut input, &mut disk, path, &noop, &Cancel::new()).unwrap();
        disk.seek(SeekFrom::Start(0)).unwrap();
        verify_from(&src, &mut disk, path, &noop, &Cancel::new()).unwrap();

        // One changed sector must fail the verify.
        disk.seek(SeekFrom::Start(8192)).unwrap();
        disk.write_all(&[0x55u8; 512]).unwrap();
        disk.seek(SeekFrom::Start(0)).unwrap();
        let err = read_back(&src, &Target::Device(path.into()), disk, &noop, &Cancel::new()).unwrap_err();
        assert!(err.to_string().contains("at byte 8192"), "{err}");
        // And leaves it without a partition table.
        let mut start = vec![0xFFu8; CHUNK];
        File::open(path).unwrap().read_exact(&mut start).unwrap();
        assert!(start.iter().all(|&b| b == 0));

        // And the virtual disk goes away again (the guard above is for a test that failed).
        let out = diskpart(&[format!("select vdisk file=\"{}\"", attached.0), "detach vdisk".into()]).unwrap();
        assert!(out.status.success(), "diskpart: {}", String::from_utf8_lossy(&out.stdout));
    }

    #[test]
    fn file_target_never_writes_a_device_or_the_source() {
        let t = tempfile::tempdir().unwrap();
        let raw = t.path().join("img.raw");
        std::fs::write(&raw, vec![1u8; 8192]).unwrap();
        let src = Source { raw: &raw, size: 8192, patches: &[] };
        let noop = |_e: Event| {};
        // /dev/null is a character device: refused before anything is written.
        #[cfg(unix)]
        assert!(write(&src, &Target::File("/dev/null".into()), &noop, &Cancel::new()).is_err());
        assert!(write(&src, &Target::File(raw.clone()), &noop, &Cancel::new()).is_err());
        assert_eq!(std::fs::read(&raw).unwrap(), vec![1u8; 8192]);
    }

    /// The image with the patch laid over it, as the write must produce it.
    fn patched(data: &[u8], offset: usize, patch: &[u8]) -> Vec<u8> {
        let mut out = data.to_vec();
        out[offset..offset + patch.len()].copy_from_slice(patch);
        out
    }

    #[test]
    fn the_patch_lands_wherever_a_read_meets_it() {
        let t = tempfile::tempdir().unwrap();
        let raw = t.path().join("img.raw");
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&raw, &data).unwrap();
        let mut file = File::open(&raw).unwrap();
        // Where the patch lies: at the start, in the middle, up to the last byte, nowhere.
        for (patch_offset, patch_len) in [(0, 1000), (40_000, 20_000), (99_000, 1000), (50_000, 0)] {
            let patch = vec![0xEEu8; patch_len];
            let src = Source {
                raw: &raw,
                size: data.len() as u64,
                patches: &[Patch { offset: patch_offset as u64, bytes: patch.clone() }],
            };
            let expected = patched(&data, patch_offset, &patch);
            // Reads before it, after it, inside it, around it, and across each of its ends.
            for (offset, len) in [
                (0, 100_000),
                (0, 500),
                (500, 1000),
                (30_000, 5000),
                (39_999, 2),
                (45_000, 1000),
                (59_999, 2),
                (60_000, 40_000),
                (98_999, 1001),
                (99_999, 1),
            ] {
                let mut buf = vec![0u8; len];
                src.read_at(&mut file, offset as u64, &mut buf).unwrap();
                assert!(
                    buf == expected[offset..offset + len],
                    "patch {patch_len} at {patch_offset}, read {len} at {offset}"
                );
            }
        }
    }

    #[test]
    fn writes_images_of_any_length() {
        let t = tempfile::tempdir().unwrap();
        let raw = t.path().join("img.raw");
        let noop = |_e: Event| {};
        // Less than a chunk, exactly one, one and a sector, exactly two.
        for size in [512, 4096 * 3, CHUNK, CHUNK + 512, CHUNK * 2] {
            let data: Vec<u8> = (0..size).map(|i| (i % 249) as u8).collect();
            std::fs::write(&raw, &data).unwrap();
            let patch = vec![0x11u8; 300];
            let src = Source {
                raw: &raw,
                size: size as u64,
                patches: &[Patch { offset: (size - 400) as u64, bytes: patch.clone() }],
            };
            let target = Target::File(t.path().join("out.img"));
            // Over a longer file from an earlier write, which must not show through.
            std::fs::write(target.path(), vec![0x77u8; CHUNK * 3]).unwrap();
            write_and_verify(&src, &target, &noop, &Cancel::new()).unwrap();
            assert!(std::fs::read(target.path()).unwrap() == patched(&data, size - 400, &patch), "{size} bytes");
        }
    }

    /// Writes and reads back into a file, with `meddle` called once the image is on it and before it
    /// is checked. Gives the error, the log and what is in the file afterwards.
    fn write_and_meddle(
        size: usize,
        cancel: &Cancel,
        meddle: &(dyn Fn(&Path) + Sync),
    ) -> (anyhow::Error, Vec<String>, Vec<u8>) {
        let t = tempfile::tempdir().unwrap();
        let raw = t.path().join("img.raw");
        std::fs::write(&raw, vec![0xC3u8; size]).unwrap();
        let src = Source { raw: &raw, size: size as u64, patches: &[] };
        let target = Target::File(t.path().join("out.img"));
        let log = Mutex::new(Vec::new());
        let events = |e: Event| match e {
            Event::Phase { phase: Phase::Verify } => meddle(target.path()),
            Event::Log { line } => log.lock().unwrap().push(line),
            _ => {}
        };
        let why = write_and_verify(&src, &target, &events, cancel).unwrap_err();
        (why, log.into_inner().unwrap(), std::fs::read(target.path()).unwrap())
    }

    /// A FIBER whose check failed looks like any other on the table: it must not start.
    #[test]
    fn what_fails_the_check_is_left_without_a_partition_table() {
        // Longer than the part that is cleared, and shorter.
        for size in [CHUNK * 2, 8192] {
            let (why, log, left) = write_and_meddle(size, &Cancel::new(), &|path| {
                let mut file = OpenOptions::new().write(true).open(path).unwrap();
                file.seek(SeekFrom::Start(size as u64 - 100)).unwrap();
                file.write_all(&[0x3C]).unwrap();
            });
            assert!(why.to_string().contains(&format!("at byte {}", size - 100)), "{why:#}");
            assert!(log.iter().any(|l| l.contains("is cleared again")), "{log:?}");
            assert_eq!(left.len(), size);
            assert!(left[..size.min(CHUNK)].iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn a_check_that_is_stopped_leaves_no_partition_table_either() {
        let cancel = Cancel::new();
        let (why, _, left) = write_and_meddle(CHUNK + 512, &cancel, &|_| cancel.cancel());
        assert!(crate::event::was_cancelled(&why), "{why:#}");
        assert!(left[..CHUNK].iter().all(|&b| b == 0));
        // The rest is as it was written.
        assert!(left[CHUNK..].iter().all(|&b| b == 0xC3));
    }

    /// The cable came off: the table cannot be cleared, and the user has to know.
    #[test]
    fn says_so_when_the_partition_table_cannot_be_cleared() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("out.img");
        std::fs::write(&path, [1u8; 512]).unwrap();
        let src = Source { raw: &path, size: 512, patches: &[] };
        for why in [anyhow::anyhow!("verify failed"), crate::event::Cancelled.into()] {
            // Open for reading only: every write into it fails.
            let mut out = File::open(&path).unwrap();
            let log = Mutex::new(Vec::new());
            let said = format!("{why:#}");
            let told = unbootable(&src, &mut out, "/dev/sdb", &|e| log.lock().unwrap().push(e), why);
            assert!(
                format!("{told:#}").starts_with(&format!("{said}. This FIBER may start all the same (")),
                "{told:#}"
            );
            assert!(!crate::event::was_cancelled(&told));
            assert!(log.into_inner().unwrap().is_empty());
        }
    }

    #[test]
    fn a_young_answer_serves_all_who_ask() {
        let recent = Recent::new(Duration::from_secs(60));
        let asked = Mutex::new(0);
        let ask = || {
            *asked.lock().unwrap() += 1;
            // Long enough for the others to come while it is worked out.
            std::thread::sleep(Duration::from_millis(50));
            Ok::<_, ()>(7)
        };
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| assert_eq!(recent.get(ask), Ok(7)));
            }
        });
        assert_eq!(*asked.lock().unwrap(), 1);

        // An old one is asked for again, and a failure is not kept.
        let recent = Recent::new(Duration::ZERO);
        assert_eq!(recent.get(|| Ok::<_, &str>(1)), Ok(1));
        assert_eq!(recent.get(|| Err("no answer")), Err("no answer"));
        assert_eq!(recent.get(|| Ok::<_, &str>(2)), Ok(2));
    }

    #[test]
    fn verify_tells_where_the_target_ends_or_differs() {
        let t = tempfile::tempdir().unwrap();
        let raw = t.path().join("img.raw");
        let size = CHUNK + 8192;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        std::fs::write(&raw, &data).unwrap();
        let src = Source { raw: &raw, size: size as u64, patches: &[] };
        let target = Target::File(t.path().join("out.img"));
        let noop = |_e: Event| {};

        std::fs::write(target.path(), &data[..CHUNK + 4096]).unwrap();
        let error = verify(&src, &target, &noop, &Cancel::new()).unwrap_err().to_string();
        assert!(error.contains(&format!("ended at {} bytes", CHUNK + 4096)), "{error}");

        // The last byte of all.
        let mut bad = data.clone();
        bad[size - 1] ^= 0x80;
        std::fs::write(target.path(), &bad).unwrap();
        let error = verify(&src, &target, &noop, &Cancel::new()).unwrap_err().to_string();
        assert!(error.contains(&format!("at byte {}", size - 1)), "{error}");

        // A longer target is fine: an eMMC is larger than the image.
        let mut longer = data.clone();
        longer.extend_from_slice(&[0xFF; 4096]);
        std::fs::write(target.path(), &longer).unwrap();
        verify(&src, &target, &noop, &Cancel::new()).unwrap();

        std::fs::remove_file(target.path()).unwrap();
        assert!(verify(&src, &target, &noop, &Cancel::new()).is_err());
    }

    /// A link is refused as a target, wherever it points: the file it names could be a disk.
    #[cfg(unix)]
    #[test]
    fn file_target_is_not_followed_through_a_link() {
        let t = tempfile::tempdir().unwrap();
        let raw = t.path().join("img.raw");
        std::fs::write(&raw, vec![1u8; 8192]).unwrap();
        let other = t.path().join("other.bin");
        std::fs::write(&other, b"keep").unwrap();
        let link = t.path().join("out.img");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let src = Source { raw: &raw, size: 8192, patches: &[] };
        let error = write(&src, &Target::File(link), &|_| {}, &Cancel::new()).unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");
        assert_eq!(std::fs::read(&other).unwrap(), b"keep");
    }

    #[test]
    fn device_numbers() {
        // As glibc's makedev encodes them: sdb 8:16, nvme0n1 259:0, and a minor above 255.
        assert_eq!((dev_major(0x810), dev_minor(0x810)), (8, 16));
        assert_eq!((dev_major(0x10300), dev_minor(0x10300)), (259, 0));
        assert_eq!((dev_major(0x10082C), dev_minor(0x10082C)), (8, 300));
    }

    #[test]
    fn cm4_emmc_signature() {
        let d = |vendor: &str, model: &str, removable| BlockDevice {
            path: "/dev/sdb".into(),
            size: 7_818_182_656,
            vendor: Some(vendor.into()),
            model: Some(model.into()),
            removable,
            usb_port: Some("3-2".into()),
            usb_serial: None,
        };
        assert!(d("mmcblk0", "Raspberry Pi multi-function USB device", true).looks_like_cm4_emmc());
        assert!(d("RPi-MSD-", "0001", true).looks_like_cm4_emmc());
        assert!(!d("mmcblk0", "x", false).looks_like_cm4_emmc());
        assert!(!d("Kingston", "DataTraveler", true).looks_like_cm4_emmc());
    }
}
