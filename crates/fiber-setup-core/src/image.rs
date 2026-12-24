//! Getting the image ready: download (or reuse a copy), check its checksum, unpack it once into
//! the cache as a raw disk image that the writer copies from.
//!
//! The app and the command line share the cache folder, so a job in it holds its lock ([`Job`]).
//! It keeps two unpacked images, the known one and the last one the user picked, each with its
//! checksum, and removes what earlier versions and stopped runs left there.

use crate::catalog::{self, OsImage};
use crate::event::{Cancel, Event, Phase, Sink, Throttle};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File, TryLockError};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const CHUNK: usize = 4 << 20;

/// The file in the cache folder whose lock a job holds while it works there.
const LOCK: &str = "lock";

/// A raw disk image ready to be written.
#[derive(Debug, Clone, Serialize)]
pub struct Prepared {
    /// The raw (unpacked) image.
    pub raw: PathBuf,
    pub size: u64,
    /// sha256 of the file it came from (compressed or not).
    pub source_sha256: String,
    /// Whether that checksum is the known image's, packed or unpacked. Its root partition is then
    /// made to fill the FIBER's memory before the first start (`flash::personalise`).
    pub official: bool,
    pub name: String,
    /// Keeps the unpacked image in the cache for as long as this exists: another copy of FIBER
    /// Setup cleaning the cache leaves an image alone while someone holds its lock.
    #[serde(skip)]
    pub in_use: Option<Arc<File>>,
}

/// The cache folder: `$XDG_CACHE_HOME/fiber-setup` or `~/.cache/fiber-setup`; on Windows
/// `%LOCALAPPDATA%\fiber-setup`.
pub fn cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FIBER_SETUP_CACHE") {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").filter(|_| cfg!(windows)).map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("fiber-setup")
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub image: OsImage,
    /// Unpacked and ready, nothing to download.
    pub ready: bool,
}

pub fn status(cache: &Path, image: &OsImage) -> Status {
    Status { image: *image, ready: read_marker(cache, image.sha256).is_some() }
}

/// The start of the checksum an unpacked image is named by.
fn short(sha256: &str) -> &str {
    &sha256[..16.min(sha256.len())]
}

fn raw_path(cache: &Path, sha256: &str) -> PathBuf {
    cache.join(format!("{}.img", short(sha256)))
}

fn marker_path(cache: &Path, sha256: &str) -> PathBuf {
    cache.join(format!("{}.img.ok", short(sha256)))
}

/// What is known of an unpacked image: written beside it once it is complete.
#[derive(Debug, PartialEq, Eq)]
struct Marker {
    size: u64,
    /// sha256 of the unpacked image itself.
    raw_sha256: String,
    /// The user picked it, so it is not one that a newer FIBER Setup replaces.
    picked: bool,
}

/// The marker of an unpacked image, by its checksum or the start of it, if the image is there in
/// its full size. Up to 1.4.1 a marker had no checksum of the unpacked image; such an image counts
/// as not there and is unpacked again.
fn read_marker(cache: &Path, sha256: &str) -> Option<Marker> {
    let text = fs::read_to_string(marker_path(cache, sha256)).ok()?;
    let mut lines = text.lines();
    if !lines.next()?.starts_with(sha256) {
        return None;
    }
    let size: u64 = lines.next()?.parse().ok()?;
    let raw_sha256 = lines.next().filter(|l| l.len() == 64)?.to_string();
    let picked = lines.next()? == "picked";
    let actual = fs::metadata(raw_path(cache, sha256)).ok()?.len();
    (actual == size).then_some(Marker { size, raw_sha256, picked })
}

fn write_marker(cache: &Path, sha256: &str, marker: &Marker) -> Result<()> {
    let path = marker_path(cache, sha256);
    let whose = if marker.picked { "picked" } else { "known" };
    fs::write(&path, format!("{sha256}\n{}\n{}\n{whose}\n", marker.size, marker.raw_sha256))
        .with_context(|| format!("writing {}", path.display()))
}

/// A file FIBER Setup itself makes in the cache folder, told by its name. Anything else there is
/// not ours and stays.
#[derive(Debug, PartialEq, Eq)]
enum Ours<'a> {
    /// `<16 digits>.img`, an unpacked image.
    Raw(&'a str),
    /// `<16 digits>.img.ok`, its marker.
    Marker(&'a str),
    /// The download of a known image, of this version or an earlier one.
    Download(&'a str),
    /// Half a file, of a run that was ended in the middle.
    Part,
}

fn ours(name: &str) -> Option<Ours<'_>> {
    let digits = |s: &str| s.len() == 16 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    // Raspberry Pi OS, which was written before the FIBER platform had its own image, and those.
    let download = |s: &str| {
        s == "2026-10-06-raspios-trixie-arm64-lite.img.xz"
            || s.strip_prefix("fiber-platform-")
                .and_then(|s| s.strip_suffix("-image-arm64.img.xz"))
                .is_some_and(|v| semver::Version::parse(v).is_ok())
    };
    if let Some(whole) = name.strip_suffix(".part") {
        return (download(whole) || whole.strip_suffix(".img").is_some_and(digits)).then_some(Ours::Part);
    }
    if let Some(id) = name.strip_suffix(".img").filter(|s| digits(s)) {
        return Some(Ours::Raw(id));
    }
    if let Some(id) = name.strip_suffix(".img.ok").filter(|s| digits(s)) {
        return Some(Ours::Marker(id));
    }
    download(name).then_some(Ours::Download(name))
}

/// Whether someone holds the file's lock: another copy of FIBER Setup that writes from it.
fn in_use(path: &Path) -> bool {
    File::open(path).is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
}

/// Gigabytes with one decimal, for the free space rounded down and for what is needed up.
fn gigabytes(bytes: u64, up: bool) -> String {
    let tenths = if up { bytes.div_ceil(100_000_000) } else { bytes / 100_000_000 };
    format!("{}.{} GB", tenths / 10, tenths % 10)
}

/// One job in the cache folder. It has the folder to itself: a second one, of the other program or
/// of another copy of the app, waits until this one is done.
struct Job<'a> {
    cache: &'a Path,
    /// The image this version writes by itself.
    known: &'a OsImage,
    /// The file the user picked, which is never removed even if it lies in the cache.
    picked: Option<&'a Path>,
    events: Sink<'a>,
    cancel: &'a Cancel,
    /// `None` on a file system without locks; nothing is removed there, as nothing tells what
    /// another copy works with.
    lock: Option<File>,
}

impl<'a> Job<'a> {
    fn start(
        cache: &'a Path,
        known: &'a OsImage,
        picked: Option<&'a Path>,
        events: Sink<'a>,
        cancel: &'a Cancel,
    ) -> Result<Self> {
        let path = cache.join(LOCK);
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let mut job = Self { cache, known, picked, events, cancel, lock: None };
        let mut waiting = false;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    job.lock = Some(file);
                    break;
                }
                Err(TryLockError::WouldBlock) => {
                    if !waiting {
                        job.log("Another copy of FIBER Setup is getting an image ready; waiting for it");
                    }
                    waiting = true;
                    cancel.check()?;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(TryLockError::Error(e)) => {
                    job.log(format!("{} cannot be locked: {e}", cache.display()));
                    break;
                }
            }
        }
        // Nobody else works here now, so whatever is half done is nobody's.
        job.remove(|file| matches!(file, Ours::Part));
        Ok(job)
    }

    fn log(&self, line: impl Into<String>) {
        (self.events)(Event::Log { line: line.into() });
    }

    /// The unpacked image of an earlier run, if it is still what was unpacked. The check after a
    /// write compares the FIBER with this very file, so a change in it would go onto every FIBER
    /// unnoticed. One that is not used is removed: another takes its place.
    fn unpacked(&self, sha256: &str) -> Result<Option<Marker>> {
        let raw = raw_path(self.cache, sha256);
        if let Some(marker) = read_marker(self.cache, sha256) {
            self.log(format!("Checking the unpacked image {}", raw.display()));
            match hash_file(&raw, self.events, self.cancel) {
                Ok(now) if now == marker.raw_sha256 => {
                    let picked = sha256 != self.known.sha256;
                    if picked == marker.picked {
                        return Ok(Some(marker));
                    }
                    // It was picked once and is the known one now, or the other way round.
                    let marker = Marker { picked, ..marker };
                    write_marker(self.cache, sha256, &marker)?;
                    return Ok(Some(marker));
                }
                Ok(_) => self.log("It is not what was unpacked, so it is not used"),
                Err(e) if crate::event::was_cancelled(&e) => return Err(e),
                Err(e) => self.log(format!("It cannot be read, so it is not used: {e:#}")),
            }
        }
        let _ = fs::remove_file(marker_path(self.cache, sha256));
        let _ = fs::remove_file(&raw);
        Ok(None)
    }

    /// Unpacks `xz`, whose checksum is `sha256`, into the cache.
    fn unpack(&self, xz: &Path, sha256: &str) -> Result<Marker> {
        // A file whose size cannot be told is left to run into the end of the disk.
        self.make_room(sha256, unpacked_size(xz).unwrap_or(0))?;
        let (size, raw_sha256) = unpack(xz, &raw_path(self.cache, sha256), self.events, self.cancel)?;
        let marker = Marker { size, raw_sha256, picked: sha256 != self.known.sha256 };
        write_marker(self.cache, sha256, &marker)?;
        Ok(marker)
    }

    /// Makes sure that `need` bytes fit on the disk, before gigabytes are written in vain. What is
    /// no longer needed goes first, if that is what it takes.
    fn make_room(&self, sha256: &str, need: u64) -> Result<()> {
        // Not every file system tells; there the writing itself finds the end of the disk.
        let free = || fs4::available_space(self.cache).unwrap_or(u64::MAX);
        if free() < need {
            self.tidy(sha256);
        }
        let free = free();
        if free < need {
            bail!(
                "not enough space on the disk: the image needs {} in {}, {} is free",
                gigabytes(need, true),
                self.cache.display(),
                gigabytes(free, false)
            );
        }
        Ok(())
    }

    /// Removes what nobody will use again, now that the image of `sha256` is the current one: the
    /// images of earlier versions, every picked one but the last, and the download of an image
    /// that is unpacked.
    fn tidy(&self, sha256: &str) {
        let known_is_current = sha256 == self.known.sha256;
        let keep = |id: &str| {
            id == short(sha256)
                || id == short(self.known.sha256)
                || (known_is_current && read_marker(self.cache, id).is_some_and(|m| m.picked))
        };
        let unpacked = read_marker(self.cache, self.known.sha256).is_some();
        self.remove(|file| match file {
            Ours::Raw(id) | Ours::Marker(id) => !keep(id),
            Ours::Download(name) => unpacked || *name != self.known.file_name,
            Ours::Part => true,
        });
    }

    /// Removes those of our files in the cache for which `which` says so, but never an image that
    /// is in use nor the file the user picked.
    fn remove(&self, which: impl Fn(&Ours) -> bool) {
        if self.lock.is_none() {
            return;
        }
        let picked = self.picked.and_then(|p| p.canonicalize().ok());
        let Ok(entries) = fs::read_dir(self.cache) else { return };
        // Judged all together first: whether an image stays depends on its marker too.
        let names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        let gone: Vec<(&String, Ours)> =
            names.iter().filter_map(|name| Some((name, ours(name)?))).filter(|(_, file)| which(file)).collect();
        for (name, file) in gone {
            let path = self.cache.join(name);
            // A marker goes and stays with its image.
            let image = if let Ours::Marker(id) = file { raw_path(self.cache, id) } else { path.clone() };
            if in_use(&image) || (picked.is_some() && image.canonicalize().ok() == picked) {
                continue;
            }
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if fs::remove_file(&path).is_ok() && !matches!(file, Ours::Marker(_)) {
                self.log(format!("Removed {} ({}), no longer needed", path.display(), gigabytes(size, true)));
            }
        }
    }

    /// The image in the cache, ready to be written.
    fn ready(&self, sha256: &str, size: u64, official: bool, name: String) -> Prepared {
        let raw = raw_path(self.cache, sha256);
        let in_use = File::open(&raw).ok().filter(|f| f.try_lock_shared().is_ok()).map(Arc::new);
        Prepared { raw, size, source_sha256: sha256.to_string(), official, name, in_use }
    }
}

/// The known image: reuse what is cached, else download it, check it and unpack it.
pub fn prepare_official(cache: &Path, image: &OsImage, events: Sink<'_>, cancel: &Cancel) -> Result<Prepared> {
    fs::create_dir_all(cache).with_context(|| format!("creating {}", cache.display()))?;
    let job = Job::start(cache, image, None, events, cancel)?;
    let marker = match job.unpacked(image.sha256)? {
        Some(marker) => marker,
        None => job.unpack(&downloaded(&job)?, image.sha256)?,
    };
    job.tidy(image.sha256);
    Ok(job.ready(image.sha256, marker.size, true, format!("{} ({})", image.name, image.version)))
}

/// The known image as it is published: the download of an earlier run that was stopped before it
/// unpacked it, or a new one.
fn downloaded(job: &Job<'_>) -> Result<PathBuf> {
    let image = job.known;
    let path = job.cache.join(image.file_name);
    if fs::metadata(&path).map(|m| m.len() == image.size).unwrap_or(false) {
        job.log(format!("Checking {}", path.display()));
        if hash_file(&path, job.events, job.cancel)? == image.sha256 {
            return Ok(path);
        }
        job.log(format!("{} has another checksum, not used", path.display()));
        let _ = fs::remove_file(&path);
    }
    job.make_room(image.sha256, image.size.saturating_add(image.unpacked_size))?;
    download(job.cache, image, job.events, job.cancel)
}

/// An image file the user picked: `.img.xz` is checked and unpacked into the cache, a raw `.img`
/// is used where it is.
pub fn prepare_local(cache: &Path, path: &Path, events: Sink<'_>, cancel: &Cancel) -> Result<Prepared> {
    prepare_picked(cache, path, &catalog::FIBER_IMAGE, events, cancel)
}

fn prepare_picked(cache: &Path, path: &Path, known: &OsImage, events: Sink<'_>, cancel: &Cancel) -> Result<Prepared> {
    fs::create_dir_all(cache).with_context(|| format!("creating {}", cache.display()))?;
    let sha = hash_file(path, events, cancel)?;
    // A browser or the system may have unpacked the download already: it is the same image.
    let official = sha == known.sha256 || sha == known.unpacked_sha256;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if is_xz(path)? {
        let job = Job::start(cache, known, Some(path), events, cancel)?;
        let marker = match job.unpacked(&sha)? {
            Some(marker) => marker,
            None => job.unpack(path, &sha)?,
        };
        job.tidy(&sha);
        Ok(job.ready(&sha, marker.size, official, name))
    } else {
        let size = fs::metadata(path)?.len();
        if !size.is_multiple_of(crate::mbr::SECTOR) {
            bail!("{} is not a disk image (its size is not a whole number of sectors)", path.display());
        }
        crate::mbr::boot_partition(path)?;
        Ok(Prepared { raw: path.to_path_buf(), size, source_sha256: sha, official, name, in_use: None })
    }
}

fn is_xz(path: &Path) -> Result<bool> {
    let mut magic = [0u8; 6];
    let n =
        File::open(path).and_then(|mut f| f.read(&mut magic)).with_context(|| format!("opening {}", path.display()))?;
    Ok(n == 6 && magic == [0xFD, b'7', b'z', b'X', b'Z', 0x00])
}

pub fn hash_file(path: &Path, events: Sink<'_>, cancel: &Cancel) -> Result<String> {
    events(Event::Phase { phase: Phase::Check });
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let total = f.metadata()?.len();
    let mut throttle = Throttle::new(Phase::Check, total);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut done = 0u64;
    loop {
        cancel.check()?;
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        done += n as u64;
        throttle.report(events, done);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// A file being written under a temporary name; removed unless [`Part::finish`] renames it, so an
/// error or Cancel never leaves gigabytes of half a file in the cache.
struct Part(PathBuf);

impl Part {
    fn finish(self, to: &Path) -> Result<()> {
        fs::rename(&self.0, to)?;
        std::mem::forget(self);
        Ok(())
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// How long the download bears with a bad connection. The tests shorten the waits.
struct Patience {
    /// A connection that sends nothing for this long is dropped and the download goes on over a
    /// new one, from where it stopped.
    stall: Duration,
    /// So many attempts in a row that bring no new byte end the download with an error.
    attempts: u32,
    /// The wait before the next attempt; doubled after each attempt that brought nothing.
    pause: Duration,
}

const PATIENCE: Patience = Patience { stall: Duration::from_secs(20), attempts: 4, pause: Duration::from_secs(1) };

/// Why a connection ended before the file was complete.
enum Stop {
    /// The connection's fault (silence, a reset, an early end): worth another connection.
    Again(anyhow::Error),
    /// Nothing another attempt would change: Cancel, a full disk, the server's refusal.
    Fail(anyhow::Error),
}

/// The file as far as it is downloaded.
struct Partial {
    file: File,
    hasher: Sha256,
    done: u64,
}

impl Partial {
    /// Back to an empty file, for a server that sends the file from its beginning again.
    fn restart(&mut self) -> std::io::Result<()> {
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.hasher = Sha256::new();
        self.done = 0;
        Ok(())
    }
}

/// Downloads into `<file>.part`, checking the checksum on the way, and renames it when it matches.
fn download(cache: &Path, image: &OsImage, events: Sink<'_>, cancel: &Cancel) -> Result<PathBuf> {
    download_with(cache, image, events, cancel, &PATIENCE)
}

fn download_with(
    cache: &Path,
    image: &OsImage,
    events: Sink<'_>,
    cancel: &Cancel,
    patience: &Patience,
) -> Result<PathBuf> {
    events(Event::Phase { phase: Phase::Download });
    events(Event::Log { line: format!("Downloading {}", image.url) });
    let target = cache.join(image.file_name);
    let part = Part(cache.join(format!("{}.part", image.file_name)));
    // A connection that goes silent must not block the download forever: each read has its
    // time limit. There is no limit for the whole file, which takes as long as the line needs.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(patience.stall))
        .tls_config(crate::tls())
        .build()
        .into();
    let mut partial = Partial {
        file: File::create(&part.0).with_context(|| format!("creating {}", part.0.display()))?,
        hasher: Sha256::new(),
        done: 0,
    };
    let mut throttle = Throttle::new(Phase::Download, image.size);
    // Attempts in a row that brought nothing.
    let mut idle = 0u32;
    loop {
        cancel.check()?;
        let before = partial.done;
        let why = match fetch(&agent, image, &mut partial, &mut throttle, events, cancel) {
            Ok(()) => break,
            Err(Stop::Fail(e)) => return Err(e),
            Err(Stop::Again(e)) => e,
        };
        idle = if partial.done > before { 0 } else { idle + 1 };
        if idle >= patience.attempts {
            return Err(why.context(format!("downloading {} ({} attempts without progress)", image.url, idle)));
        }
        events(Event::Log { line: format!("The download stopped at {} MB ({why:#}); continuing", partial.done >> 20) });
        let wait = patience.pause * (1 << idle.saturating_sub(1).min(6));
        let until = Instant::now() + wait;
        while Instant::now() < until {
            cancel.check()?;
            std::thread::sleep(wait.min(Duration::from_millis(100)));
        }
    }
    partial.file.sync_all()?;
    let sha = hex::encode(partial.hasher.finalize());
    drop(partial.file);
    if sha != image.sha256 {
        bail!("the downloaded file has the wrong checksum ({sha}); try again");
    }
    part.finish(&target)?;
    Ok(target)
}

/// One connection: asks for the file from where the download stopped and appends what comes,
/// until the file is complete (`Ok`) or the connection ends.
fn fetch(
    agent: &ureq::Agent,
    image: &OsImage,
    partial: &mut Partial,
    throttle: &mut Throttle,
    events: Sink<'_>,
    cancel: &Cancel,
) -> Result<(), Stop> {
    let mut request = agent
        .get(image.url)
        .header("User-Agent", concat!("fiber-setup/", env!("CARGO_PKG_VERSION")))
        // The file as it is, so that a position in the answer is a position in the file.
        .header("Accept-Encoding", "identity");
    if partial.done > 0 {
        request = request.header("Range", format!("bytes={}-", partial.done));
    }
    let response = match request.call() {
        Ok(r) => r,
        // The server's "no" (not found, forbidden): the same answer would come again. "Too
        // many requests" and "request timeout" are worth waiting out.
        Err(ureq::Error::StatusCode(code)) if (400..500).contains(&code) && code != 408 && code != 429 => {
            return Err(Stop::Fail(anyhow!("downloading {}: the server answered {code}", image.url)));
        }
        Err(e) => return Err(Stop::Again(anyhow::Error::new(e).context("connecting"))),
    };
    if partial.done > 0 {
        if response.status().as_u16() == 206 {
            // "bytes <first>-<last>/<size>": the rest must start exactly where the file ends.
            let range = response.headers().get("content-range").and_then(|v| v.to_str().ok()).unwrap_or_default();
            if !range.starts_with(&format!("bytes {}-", partial.done)) {
                return Err(Stop::Fail(anyhow!("downloading {}: the server sent another part ({range})", image.url)));
            }
        } else {
            // A server that knows no ranges sends the whole file again.
            partial.restart().map_err(|e| Stop::Fail(e.into()))?;
        }
    }

    // The body is read on a thread of its own: a read on a silent connection returns only after
    // its time limit, and Cancel must not wait that long.
    let mut reader = response.into_body().into_reader();
    let (tx, rx) = mpsc::sync_channel::<std::io::Result<Vec<u8>>>(8);
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 256 << 10];
        loop {
            let message = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => Ok(buf[..n].to_vec()),
                Err(e) => Err(e),
            };
            let last = message.is_err();
            // Nobody listens any more after Cancel or an error on the other side.
            if tx.send(message).is_err() || last {
                break;
            }
        }
    });
    loop {
        cancel.check().map_err(Stop::Fail)?;
        let chunk = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(chunk)) => chunk,
            Ok(Err(e)) => return Err(Stop::Again(e.into())),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            // The thread is done: the server ended the body.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        partial.done += chunk.len() as u64;
        if partial.done > image.size {
            return Err(Stop::Fail(anyhow!("the download is larger than the image ({} bytes)", image.size)));
        }
        partial
            .file
            .write_all(&chunk)
            .map_err(|e| Stop::Fail(anyhow::Error::new(e).context("writing the downloaded file")))?;
        partial.hasher.update(&chunk);
        throttle.report(events, partial.done);
    }
    if partial.done < image.size {
        return Err(Stop::Again(anyhow!("the connection closed early")));
    }
    Ok(())
}

/// Counts the compressed bytes read, for the unpack progress.
struct Counting<R> {
    inner: R,
    count: Arc<std::sync::atomic::AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

/// The size of what an `.xz` file unpacks to, from the index at its end: a footer of 12 bytes, and
/// before it the sizes of each block. `None` for a file that is not one whole stream, whose sizes
/// are not all in one place.
fn unpacked_size(xz: &Path) -> Option<u64> {
    fn number(index: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..63).step_by(7) {
            let (byte, rest) = index.split_first()?;
            *index = rest;
            value |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    let mut file = File::open(xz).ok()?;
    let len = file.metadata().ok()?.len();
    let mut footer = [0u8; 12];
    file.seek(SeekFrom::Start(len.checked_sub(12)?)).ok()?;
    file.read_exact(&mut footer).ok()?;
    if &footer[10..] != b"YZ" {
        return None;
    }
    let size = (u64::from(u32::from_le_bytes([footer[4], footer[5], footer[6], footer[7]])) + 1) * 4;
    // An index of megabytes would be one of hundreds of thousands of blocks.
    if size > 16 << 20 {
        return None;
    }
    let mut index = vec![0u8; size as usize];
    file.seek(SeekFrom::Start(len.checked_sub(12 + size)?)).ok()?;
    file.read_exact(&mut index).ok()?;
    let mut index = index.strip_prefix(&[0u8])?;
    let blocks = number(&mut index)?;
    let (mut packed, mut unpacked) = (0u64, 0u64);
    for _ in 0..blocks {
        packed = packed.checked_add(number(&mut index)?.checked_next_multiple_of(4)?)?;
        unpacked = unpacked.checked_add(number(&mut index)?)?;
    }
    // The header of 12 bytes, the blocks, the index and the footer are all there is.
    (packed.checked_add(24 + size)? == len).then_some(unpacked)
}

/// Unpacks an `.xz` file into `<raw>.part` and renames it when complete. Returns the size and the
/// checksum of what it unpacked to.
fn unpack(xz: &Path, raw: &Path, events: Sink<'_>, cancel: &Cancel) -> Result<(u64, String)> {
    events(Event::Phase { phase: Phase::Unpack });
    let input = File::open(xz).with_context(|| format!("opening {}", xz.display()))?;
    let total = input.metadata()?.len();
    let count = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut decoder = liblzma::read::XzDecoder::new_multi_decoder(Counting {
        inner: std::io::BufReader::new(input),
        count: count.clone(),
    });
    let part = Part(raw.with_extension("img.part"));
    let mut out = BufWriter::with_capacity(
        CHUNK,
        File::create(&part.0).with_context(|| format!("creating {}", part.0.display()))?,
    );
    let mut throttle = Throttle::new(Phase::Unpack, total);
    let mut buf = vec![0u8; CHUNK];
    let mut size = 0u64;
    let mut hasher = Sha256::new();
    loop {
        cancel.check()?;
        let n = decoder.read(&mut buf).with_context(|| format!("unpacking {}", xz.display()))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).with_context(|| format!("writing {}", part.0.display()))?;
        hasher.update(&buf[..n]);
        size += n as u64;
        throttle.report(events, count.load(std::sync::atomic::Ordering::Relaxed));
    }
    out.flush()?;
    out.get_ref().sync_all()?;
    drop(out);
    if !size.is_multiple_of(crate::mbr::SECTOR) {
        bail!("{} does not unpack to a disk image (not whole sectors)", xz.display());
    }
    // Checked before it gets its name: what is no disk image must not stay in the cache.
    crate::mbr::boot_partition(&part.0)?;
    part.finish(raw)?;
    Ok((size, hex::encode(hasher.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;

    /// What the test server does with one connection, after reading the request.
    #[derive(Clone, Copy)]
    enum Serve {
        /// Answers with the part of the file that was asked for.
        All,
        /// Sends so many bytes of it, then nothing more; the connection stays open.
        Stall(usize),
        /// Sends so many bytes of it, then closes the connection.
        Cut(usize),
        /// Answers with the whole file whatever part was asked for, as a server without ranges.
        Whole,
        /// Never answers.
        Silent,
        /// Answers with this status and no file.
        Status(u16),
    }

    /// A web server for one file. The connections are served one after another as the script
    /// says; once the script is over, each gets what it asks for.
    struct Server {
        url: String,
        /// The `Range: bytes=N-` of each request, in order; `None` for a request without one.
        asked: Arc<Mutex<Vec<Option<u64>>>>,
    }

    fn serve(file: Vec<u8>, script: Vec<Serve>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/image.img.xz", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        std::thread::spawn(move || {
            // The silent connections, kept open for as long as the server lives.
            let mut open: Vec<TcpStream> = Vec::new();
            let mut script = script.into_iter();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut from = None;
                let mut lines = std::io::BufReader::new(stream.try_clone().unwrap()).lines();
                while let Some(Ok(line)) = lines.next() {
                    if line.is_empty() {
                        break;
                    }
                    if let Some(range) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        from = range.trim_end_matches('-').parse::<u64>().ok();
                    }
                }
                seen.lock().unwrap().push(from);
                let what = script.next().unwrap_or(Serve::All);
                let start = if matches!(what, Serve::Whole) { 0 } else { from.unwrap_or(0) as usize };
                let body = &file[start.min(file.len())..];
                let head = match what {
                    Serve::Silent => {
                        open.push(stream);
                        continue;
                    }
                    Serve::Status(code) => {
                        format!("HTTP/1.1 {code} No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    }
                    _ if start > 0 => format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        body.len(),
                        start,
                        file.len() - 1,
                        file.len()
                    ),
                    _ => format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()),
                };
                let _ = stream.write_all(head.as_bytes());
                match what {
                    Serve::All | Serve::Whole => {
                        let _ = stream.write_all(body);
                    }
                    Serve::Stall(n) => {
                        let _ = stream.write_all(&body[..n.min(body.len())]);
                        let _ = stream.flush();
                        open.push(stream);
                    }
                    Serve::Cut(n) => {
                        let _ = stream.write_all(&body[..n.min(body.len())]);
                    }
                    Serve::Silent | Serve::Status(_) => {}
                }
            }
        });
        Server { url, asked }
    }

    /// Bytes that do not repeat, so a part in the wrong place shows in the checksum.
    fn bytes(len: usize) -> Vec<u8> {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn sha256(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    /// An image as the catalog describes one, served by the test server.
    fn image_at(url: &str, file: &[u8]) -> OsImage {
        OsImage {
            id: "test",
            name: "Test",
            version: "1",
            url: Box::leak(url.to_string().into_boxed_str()),
            sha256: Box::leak(sha256(file).into_boxed_str()),
            size: file.len() as u64,
            unpacked_size: crate::testimg::SIZE as u64,
            unpacked_sha256: Box::leak(sha256(&crate::testimg::disk()).into_boxed_str()),
            file_name: "fiber-platform-9.0.0-image-arm64.img.xz",
        }
    }

    const QUICK: Patience =
        Patience { stall: Duration::from_millis(300), attempts: 3, pause: Duration::from_millis(10) };

    /// Runs the download and collects its log lines.
    fn run(cache: &Path, image: &OsImage, cancel: &Cancel, patience: &Patience) -> (Result<PathBuf>, Vec<String>) {
        let log = Mutex::new(Vec::new());
        let result = download_with(
            cache,
            image,
            &|e| {
                if let Event::Log { line } = e {
                    log.lock().unwrap().push(line);
                }
            },
            cancel,
            patience,
        );
        (result, log.into_inner().unwrap())
    }

    fn stops(log: &[String]) -> usize {
        log.iter().filter(|l| l.starts_with("The download stopped")).count()
    }

    /// What is in the cache, without the file for its lock.
    fn files(dir: &Path) -> Vec<String> {
        let names = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned());
        let mut names: Vec<String> = names.filter(|n| n != LOCK).collect();
        names.sort();
        names
    }

    #[test]
    fn downloads_the_file() {
        let file = bytes(300_000);
        let server = serve(file.clone(), vec![]);
        let cache = tempfile::tempdir().unwrap();
        let image = image_at(&server.url, &file);
        let (result, log) = run(cache.path(), &image, &Cancel::new(), &QUICK);
        let path = result.unwrap();
        assert_eq!(path, cache.path().join(image.file_name));
        assert_eq!(fs::read(&path).unwrap(), file);
        assert_eq!(files(cache.path()), [image.file_name]);
        assert_eq!(*server.asked.lock().unwrap(), [None]);
        assert_eq!(stops(&log), 0);
    }

    #[test]
    fn goes_on_after_a_silent_and_a_closed_connection() {
        let file = bytes(300_000);
        let server = serve(file.clone(), vec![Serve::Stall(100_000), Serve::Cut(50_000), Serve::Silent]);
        let cache = tempfile::tempdir().unwrap();
        let image = image_at(&server.url, &file);
        let (result, log) = run(cache.path(), &image, &Cancel::new(), &QUICK);
        assert_eq!(fs::read(result.unwrap()).unwrap(), file);
        // Each new connection asked for the rest, from where the one before it stopped.
        assert_eq!(*server.asked.lock().unwrap(), [None, Some(100_000), Some(150_000), Some(150_000)]);
        assert_eq!(stops(&log), 3, "{log:?}");
        assert_eq!(files(cache.path()), [image.file_name]);
    }

    #[test]
    fn starts_again_when_the_server_knows_no_ranges() {
        let file = bytes(300_000);
        let server = serve(file.clone(), vec![Serve::Stall(100_000), Serve::Whole]);
        let cache = tempfile::tempdir().unwrap();
        let image = image_at(&server.url, &file);
        let (result, _) = run(cache.path(), &image, &Cancel::new(), &QUICK);
        assert_eq!(fs::read(result.unwrap()).unwrap(), file);
        assert_eq!(*server.asked.lock().unwrap(), [None, Some(100_000)]);
    }

    #[test]
    fn gives_up_when_nothing_comes() {
        let file = bytes(300_000);
        let server = serve(file.clone(), vec![Serve::Stall(1000), Serve::Silent, Serve::Stall(0), Serve::Silent]);
        let cache = tempfile::tempdir().unwrap();
        let image = image_at(&server.url, &file);
        let (result, log) = run(cache.path(), &image, &Cancel::new(), &QUICK);
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("3 attempts without progress"), "{error}");
        // The first connection brought something, so it does not count; three more brought nothing.
        assert_eq!(*server.asked.lock().unwrap(), [None, Some(1000), Some(1000), Some(1000)]);
        assert_eq!(stops(&log), 3, "{log:?}");
        // Nothing is left of half a file.
        assert!(files(cache.path()).is_empty());
    }

    #[test]
    fn cancel_does_not_wait_for_a_silent_connection() {
        let file = bytes(300_000);
        let server = serve(file.clone(), vec![Serve::Stall(1000)]);
        let cache = tempfile::tempdir().unwrap();
        let image = image_at(&server.url, &file);
        let cancel = Cancel::new();
        let stop = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stop.cancel();
        });
        let patient = Patience { stall: Duration::from_secs(60), attempts: 3, pause: Duration::from_secs(60) };
        let started = Instant::now();
        let (result, _) = run(cache.path(), &image, &cancel, &patient);
        let error = result.unwrap_err();
        assert!(crate::event::was_cancelled(&error), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert!(files(cache.path()).is_empty());
    }

    #[test]
    fn cancel_does_not_wait_for_the_next_attempt() {
        let file = bytes(300_000);
        let server = serve(file.clone(), vec![Serve::Cut(1000)]);
        let cache = tempfile::tempdir().unwrap();
        let image = image_at(&server.url, &file);
        let cancel = Cancel::new();
        let stop = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stop.cancel();
        });
        let patient = Patience { stall: Duration::from_secs(60), attempts: 3, pause: Duration::from_secs(60) };
        let started = Instant::now();
        let (result, log) = run(cache.path(), &image, &cancel, &patient);
        let error = result.unwrap_err();
        assert!(crate::event::was_cancelled(&error), "{error:#}");
        assert_eq!(stops(&log), 1);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn the_servers_no_is_final_but_its_trouble_is_not() {
        let file = bytes(300_000);
        let server = serve(file.clone(), vec![Serve::Status(404)]);
        let cache = tempfile::tempdir().unwrap();
        let image = image_at(&server.url, &file);
        let (result, log) = run(cache.path(), &image, &Cancel::new(), &QUICK);
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("the server answered 404"), "{error}");
        assert_eq!(server.asked.lock().unwrap().len(), 1);
        assert_eq!(stops(&log), 0);
        assert!(files(cache.path()).is_empty());

        let server = serve(file.clone(), vec![Serve::Status(503), Serve::Status(429)]);
        let image = image_at(&server.url, &file);
        let (result, log) = run(cache.path(), &image, &Cancel::new(), &QUICK);
        assert_eq!(fs::read(result.unwrap()).unwrap(), file);
        assert_eq!(stops(&log), 2, "{log:?}");
    }

    #[test]
    fn refuses_a_wrong_checksum_and_a_longer_file() {
        let file = bytes(300_000);
        let server = serve(file.clone(), vec![]);
        let cache = tempfile::tempdir().unwrap();
        let mut image = image_at(&server.url, &file);
        image.sha256 = "0000000000000000000000000000000000000000000000000000000000000000";
        let (result, _) = run(cache.path(), &image, &Cancel::new(), &QUICK);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("wrong checksum"), "{error}");
        assert!(files(cache.path()).is_empty());

        let mut image = image_at(&server.url, &file);
        image.size = 200_000;
        let (result, log) = run(cache.path(), &image, &Cancel::new(), &QUICK);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("larger than the image"), "{error}");
        assert_eq!(stops(&log), 0);
        assert!(files(cache.path()).is_empty());
    }

    /// The events of a run: its stages in order, and its log.
    #[derive(Default)]
    struct Seen(Mutex<Vec<Event>>);

    impl Seen {
        fn sink(&self) -> impl Fn(Event) + Send + Sync + '_ {
            |e| self.0.lock().unwrap().push(e)
        }

        fn phases(&self) -> Vec<Phase> {
            let events = self.0.lock().unwrap();
            events.iter().filter_map(|e| if let Event::Phase { phase } = e { Some(*phase) } else { None }).collect()
        }
    }

    #[test]
    fn a_raw_image_is_used_where_it_is() {
        let t = tempfile::tempdir().unwrap();
        let cache = t.path().join("cache");
        let disk = crate::testimg::disk();
        let file = t.path().join("my.img");
        fs::write(&file, &disk).unwrap();
        let seen = Seen::default();
        let p = prepare_local(&cache, &file, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(p.raw, file);
        assert_eq!(p.size, disk.len() as u64);
        assert_eq!(p.source_sha256, sha256(&disk));
        assert!(!p.official);
        assert_eq!(p.name, "my.img");
        assert_eq!(seen.phases(), [Phase::Check]);
        assert!(files(&cache).is_empty());
    }

    /// The system unpacked the download by itself and the user picked that: it is the known image,
    /// with all that is done for it. Another one is not, by a single byte.
    #[test]
    fn the_known_image_is_known_unpacked_too() {
        let t = tempfile::tempdir().unwrap();
        let mut disk = crate::testimg::disk();
        let known = image_at("", &crate::testimg::xz(&disk));
        let file = t.path().join("fiber-platform-9.0.0-image-arm64.img");
        for official in [true, false] {
            fs::write(&file, &disk).unwrap();
            let p = prepare_picked(t.path(), &file, &known, &|_| {}, &Cancel::new()).unwrap();
            assert_eq!(p.official, official);
            assert_eq!(p.raw, file);
            *disk.last_mut().unwrap() ^= 1;
        }
    }

    #[test]
    fn a_packed_image_is_unpacked_once() {
        let t = tempfile::tempdir().unwrap();
        let cache = t.path().join("cache");
        let disk = crate::testimg::disk();
        let packed = crate::testimg::xz(&disk);
        let file = t.path().join("my.img.xz");
        fs::write(&file, &packed).unwrap();
        let seen = Seen::default();
        let p = prepare_local(&cache, &file, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(seen.phases(), [Phase::Check, Phase::Unpack]);
        assert_eq!(p.size, disk.len() as u64);
        assert_eq!(p.source_sha256, sha256(&packed));
        assert_eq!(fs::read(&p.raw).unwrap(), disk);
        let short = &p.source_sha256[..16];
        assert_eq!(files(&cache), [format!("{short}.img"), format!("{short}.img.ok")]);

        // The second time it is there already: both files are checked, nothing is unpacked.
        let seen = Seen::default();
        let again = prepare_local(&cache, &file, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(seen.phases(), [Phase::Check, Phase::Check]);
        assert_eq!(again.raw, p.raw);
        assert_eq!(again.size, p.size);

        // An unpacked image that lost a part is not trusted: it is unpacked again. Windows lets
        // nobody write into an image in use, so it is let go of first.
        let raw = p.raw.clone();
        drop((p, again));
        fs::write(&raw, &disk[..disk.len() / 2]).unwrap();
        let seen = Seen::default();
        prepare_local(&cache, &file, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(seen.phases(), [Phase::Check, Phase::Unpack]);
        assert_eq!(fs::read(&raw).unwrap(), disk);
    }

    #[test]
    fn what_is_no_disk_image_is_refused_and_leaves_nothing() {
        let t = tempfile::tempdir().unwrap();
        let cache = t.path().join("cache");
        let prepare = |name: &str, data: &[u8]| {
            let file = t.path().join(name);
            fs::write(&file, data).unwrap();
            let error = prepare_local(&cache, &file, &|_| {}, &Cancel::new()).unwrap_err();
            assert!(files(&cache).is_empty(), "{:?}", files(&cache));
            format!("{error:#}")
        };
        let disk = crate::testimg::disk();
        let error = prepare("notes.img", &bytes(4096));
        assert!(error.contains("no MBR partition table"), "{error}");
        let error = prepare("odd.img", &disk[..disk.len() - 100]);
        assert!(error.contains("not a whole number of sectors"), "{error}");
        let error = prepare("notes.img.xz", &crate::testimg::xz(&bytes(4096)));
        assert!(error.contains("no MBR partition table"), "{error}");
        let error = prepare("odd.img.xz", &crate::testimg::xz(&disk[..disk.len() - 100]));
        assert!(error.contains("not whole sectors"), "{error}");
        // Packed, but cut off in the middle.
        let packed = crate::testimg::xz(&disk);
        let error = prepare("cut.img.xz", &packed[..packed.len() / 2]);
        assert!(error.contains("unpacking"), "{error}");
        let error = prepare_local(&cache, &t.path().join("none.img"), &|_| {}, &Cancel::new()).unwrap_err();
        assert!(format!("{error:#}").contains("opening"), "{error:#}");
    }

    #[test]
    fn cancel_stops_the_unpacking_and_leaves_nothing() {
        let t = tempfile::tempdir().unwrap();
        let cache = t.path().join("cache");
        let file = t.path().join("my.img.xz");
        fs::write(&file, crate::testimg::xz(&crate::testimg::disk())).unwrap();
        let cancel = Cancel::new();
        let stop = cancel.clone();
        let error = prepare_local(
            &cache,
            &file,
            &|e| {
                if matches!(e, Event::Phase { phase: Phase::Unpack }) {
                    stop.cancel();
                }
            },
            &cancel,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "cancelled");
        assert!(files(&cache).is_empty());
    }

    #[test]
    fn the_known_image_is_downloaded_once_and_then_reused() {
        let disk = crate::testimg::disk();
        let packed = crate::testimg::xz(&disk);
        let server = serve(packed.clone(), vec![]);
        let image = image_at(&server.url, &packed);
        let t = tempfile::tempdir().unwrap();
        let cache = t.path().join("cache");
        assert!(!status(&cache, &image).ready);

        let seen = Seen::default();
        let p = prepare_official(&cache, &image, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(seen.phases(), [Phase::Download, Phase::Unpack]);
        assert!(p.official);
        assert_eq!(p.name, "Test (1)");
        assert_eq!(p.source_sha256, image.sha256);
        assert_eq!(fs::read(&p.raw).unwrap(), disk);
        assert!(status(&cache, &image).ready);

        // Its download has served and is gone.
        let short = &image.sha256[..16];
        assert_eq!(files(&cache), [format!("{short}.img"), format!("{short}.img.ok")]);

        // The next time the unpacked image is checked, and nothing else happens.
        let seen = Seen::default();
        let again = prepare_official(&cache, &image, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(seen.phases(), [Phase::Check]);
        assert_eq!(again.raw, p.raw);
        assert_eq!(server.asked.lock().unwrap().len(), 1);

        // Stopped while it unpacks: the download stays, and is checked and unpacked the next time.
        fs::remove_file(&p.raw).unwrap();
        assert!(!status(&cache, &image).ready);
        let cancel = Cancel::new();
        let stop = cancel.clone();
        let stopping = |e| {
            if matches!(e, Event::Phase { phase: Phase::Unpack }) {
                stop.cancel();
            }
        };
        let error = prepare_official(&cache, &image, &stopping, &cancel).unwrap_err();
        assert!(crate::event::was_cancelled(&error), "{error:#}");
        assert_eq!(files(&cache), [image.file_name]);
        assert_eq!(server.asked.lock().unwrap().len(), 2);
        let seen = Seen::default();
        prepare_official(&cache, &image, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(seen.phases(), [Phase::Check, Phase::Unpack]);
        assert_eq!(server.asked.lock().unwrap().len(), 2);

        // A download of the right size and the wrong content is downloaded anew.
        fs::remove_file(&p.raw).unwrap();
        let mut damaged = packed.clone();
        damaged[1000] ^= 1;
        fs::write(cache.join(image.file_name), &damaged).unwrap();
        let seen = Seen::default();
        prepare_official(&cache, &image, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(seen.phases(), [Phase::Check, Phase::Download, Phase::Unpack]);
        assert_eq!(server.asked.lock().unwrap().len(), 3);
        assert_eq!(fs::read(&p.raw).unwrap(), disk);
    }

    /// A disk image like the others but for its last byte, and packed.
    fn another(last: u8) -> (Vec<u8>, Vec<u8>) {
        let mut disk = crate::testimg::disk();
        *disk.last_mut().unwrap() = last;
        let packed = crate::testimg::xz(&disk);
        (disk, packed)
    }

    /// The names of an unpacked image and its marker.
    fn pair(packed: &[u8]) -> [String; 2] {
        let sha = sha256(packed);
        [format!("{}.img", &sha[..16]), format!("{}.img.ok", &sha[..16])]
    }

    fn sorted<const N: usize>(pairs: [[String; 2]; N]) -> Vec<String> {
        let mut names: Vec<String> = pairs.into_iter().flatten().collect();
        names.sort();
        names
    }

    #[test]
    fn a_changed_image_in_the_cache_is_never_written() {
        let (disk, packed) = another(1);
        let server = serve(packed.clone(), vec![]);
        let image = image_at(&server.url, &packed);
        let t = tempfile::tempdir().unwrap();
        let raw = prepare_official(t.path(), &image, &|_| {}, &Cancel::new()).unwrap().raw;

        // One byte of it, in the right size: what a bad disk or another program does.
        let mut changed = disk.clone();
        changed[5_000_000] ^= 1;
        fs::write(&raw, &changed).unwrap();
        let seen = Seen::default();
        prepare_official(t.path(), &image, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(seen.phases(), [Phase::Check, Phase::Download, Phase::Unpack]);
        assert_eq!(fs::read(&raw).unwrap(), disk);

        // The marker of an earlier version says nothing about the content: unpacked again.
        fs::write(&raw, &changed).unwrap();
        fs::write(marker_path(t.path(), image.sha256), format!("{}\n{}\n", image.sha256, disk.len())).unwrap();
        assert!(!status(t.path(), &image).ready);
        prepare_official(t.path(), &image, &|_| {}, &Cancel::new()).unwrap();
        assert_eq!(fs::read(&raw).unwrap(), disk);
        assert!(status(t.path(), &image).ready);
    }

    /// Two copies of FIBER Setup on one cache: the second starts in the middle of the first one's
    /// unpacking. Without the lock it emptied the file under the first one's hands.
    #[test]
    fn a_second_copy_waits_for_the_first() {
        let t = tempfile::tempdir().unwrap();
        let cache = t.path().join("cache");
        let (disk, packed) = another(1);
        let file = t.path().join("my.img.xz");
        fs::write(&file, &packed).unwrap();

        let (started, unpacking) = mpsc::channel();
        let (go_on, waits) = mpsc::channel::<()>();
        let (started, waits) = (Mutex::new(started), Mutex::new(waits));
        let seen = Seen::default();
        std::thread::scope(|s| {
            let first = s.spawn(|| {
                let hold = |e| {
                    if matches!(e, Event::Phase { phase: Phase::Unpack }) {
                        started.lock().unwrap().send(()).unwrap();
                        // Until `go_on` is dropped, which a failed check below does too.
                        let _ = waits.lock().unwrap().recv();
                    }
                };
                prepare_local(&cache, &file, &hold, &Cancel::new()).unwrap()
            });
            unpacking.recv().unwrap();

            // One that is stopped while it waits touches nothing.
            let cancel = Cancel::new();
            let stop = cancel.clone();
            let said = Mutex::new(Vec::new());
            let stopping = |e| {
                if let Event::Log { line } = e {
                    if line.contains("waiting for it") {
                        stop.cancel();
                    }
                    said.lock().unwrap().push(line);
                }
            };
            let error = prepare_local(&cache, &file, &stopping, &cancel).unwrap_err();
            assert!(crate::event::was_cancelled(&error), "{error:#}");
            assert_eq!(said.lock().unwrap().len(), 1, "{said:?}");

            // One that waits it out finds the image ready.
            let second = s.spawn(|| prepare_local(&cache, &file, &seen.sink(), &Cancel::new()).unwrap());
            std::thread::sleep(Duration::from_millis(300));
            assert!(!second.is_finished());
            drop(go_on);
            let (first, second) = (first.join().unwrap(), second.join().unwrap());
            assert_eq!(seen.phases(), [Phase::Check, Phase::Check]);
            assert_eq!(first.raw, second.raw);
            assert_eq!(fs::read(&second.raw).unwrap(), disk);
        });
        assert_eq!(files(&cache), pair(&packed));
    }

    #[test]
    fn only_the_current_images_stay_in_the_cache() {
        let t = tempfile::tempdir().unwrap();
        let cache = t.path().join("cache");
        fs::create_dir(&cache).unwrap();
        // What version 1.4.1 and those before it left, and a run that was ended in the middle.
        for name in [
            "00112233aabbccdd.img",
            "00112233aabbccdd.img.ok",
            "ffffffffffffffff.img.ok",
            "00112233aabbccee.img.part",
            "2026-10-06-raspios-trixie-arm64-lite.img.xz",
            "fiber-platform-1.1.2-image-arm64.img.xz",
            "fiber-platform-9.0.0-image-arm64.img.xz.part",
        ] {
            fs::write(cache.join(name), "old").unwrap();
        }
        // Not ours, whatever they are doing there.
        let others =
            ["holiday.img", "my.img.xz", "notes.txt", "00112233AABBCCEE.img", "fiber-platform-x-image-arm64.img.xz"];
        for name in others {
            fs::write(cache.join(name), "mine").unwrap();
        }
        let ours = |cache: &Path| -> Vec<String> {
            files(cache).into_iter().filter(|n| !others.contains(&n.as_str())).collect()
        };

        let (_, first) = another(1);
        let server = serve(first.clone(), vec![]);
        let image = image_at(&server.url, &first);
        let seen = Seen::default();
        prepare_official(&cache, &image, &seen.sink(), &Cancel::new()).unwrap();
        assert_eq!(ours(&cache), pair(&first));
        assert_eq!(files(&cache).len(), others.len() + 2);
        let events = seen.0.lock().unwrap();
        let removed =
            events.iter().filter(|e| matches!(e, Event::Log { line } if line.starts_with("Removed "))).count();
        assert_eq!(removed, 6, "{events:?}");

        // The user picks an image, then another: the last one stays, and the known one.
        let pick = |packed: &[u8], known: &OsImage| {
            let file = t.path().join("picked.img.xz");
            fs::write(&file, packed).unwrap();
            prepare_picked(&cache, &file, known, &|_| {}, &Cancel::new()).unwrap();
        };
        let ((_, second), (_, third)) = (another(2), another(3));
        pick(&second, &image);
        assert_eq!(ours(&cache), sorted([pair(&first), pair(&second)]));
        pick(&third, &image);
        assert_eq!(ours(&cache), sorted([pair(&first), pair(&third)]));

        // A newer FIBER Setup replaces the known image and leaves the picked one.
        let (_, fourth) = another(4);
        let server = serve(fourth.clone(), vec![]);
        let newer = OsImage { file_name: "fiber-platform-9.1.0-image-arm64.img.xz", ..image_at(&server.url, &fourth) };
        prepare_official(&cache, &newer, &|_| {}, &Cancel::new()).unwrap();
        assert_eq!(ours(&cache), sorted([pair(&third), pair(&fourth)]));

        // One the user picked that a later version knows by itself is its own from then on.
        let known_now =
            OsImage { file_name: "fiber-platform-9.2.0-image-arm64.img.xz", ..image_at(&server.url, &third) };
        prepare_official(&cache, &known_now, &|_| {}, &Cancel::new()).unwrap();
        assert_eq!(ours(&cache), pair(&third));
        assert!(!read_marker(&cache, known_now.sha256).unwrap().picked);
    }

    #[test]
    fn an_image_in_use_and_the_picked_file_stay() {
        let t = tempfile::tempdir().unwrap();
        let ((_, first), (_, second)) = (another(1), another(2));
        let server = serve(first.clone(), vec![]);
        let known = image_at(&server.url, &first);
        // An older release's file, picked right out of the cache.
        let older = t.path().join("fiber-platform-1.1.2-image-arm64.img.xz");
        fs::write(&older, &second).unwrap();
        let writing = prepare_picked(t.path(), &older, &known, &|_| {}, &Cancel::new()).unwrap();
        assert!(older.exists());

        // Someone writes from it while another image is picked: it goes once they are done.
        let (_, third) = another(3);
        let file = t.path().join("picked.img.xz");
        fs::write(&file, &third).unwrap();
        let prepare = || prepare_picked(t.path(), &file, &known, &|_| {}, &Cancel::new()).unwrap();
        prepare();
        assert!(writing.raw.exists() && read_marker(t.path(), &writing.source_sha256).is_some());
        assert!(!older.exists());
        let raw = writing.raw.clone();
        drop(writing);
        prepare();
        assert!(!raw.exists());
    }

    #[test]
    fn a_full_disk_is_told_before_the_download() {
        let (_, packed) = another(1);
        let server = serve(packed.clone(), vec![]);
        let image = OsImage { unpacked_size: 1 << 60, ..image_at(&server.url, &packed) };
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("fiber-platform-1.1.2-image-arm64.img.xz"), "old").unwrap();
        let error = prepare_official(t.path(), &image, &|_| {}, &Cancel::new()).unwrap_err().to_string();
        assert!(error.contains("not enough space on the disk: the image needs 1152921504.7 GB in"), "{error}");
        assert!(server.asked.lock().unwrap().is_empty());
        // What was no longer needed went first.
        assert!(files(t.path()).is_empty());

        assert_eq!(gigabytes(4_259_087_908, true), "4.3 GB");
        assert_eq!(gigabytes(4_259_087_908, false), "4.2 GB");
        assert_eq!(gigabytes(0, false), "0.0 GB");
    }

    #[test]
    fn the_unpacked_size_comes_from_the_packed_file() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("a.xz");
        let size = |data: &[u8]| {
            fs::write(&file, data).unwrap();
            unpacked_size(&file)
        };
        let packed = crate::testimg::xz(&bytes(1_234_567));
        assert_eq!(size(&packed), Some(1_234_567));
        // Two streams, a cut one and other files: not known, and nothing breaks.
        assert_eq!(size(&[packed.clone(), packed.clone()].concat()), None);
        assert_eq!(size(&packed[..packed.len() / 2]), None);
        assert_eq!(size(&bytes(4096)), None);
        assert_eq!(size(b"YZ"), None);
        assert_eq!(size(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0, 4, b'Y', b'Z']), None);
        assert_eq!(unpacked_size(&t.path().join("none.xz")), None);
    }
}
