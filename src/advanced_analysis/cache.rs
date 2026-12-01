//! Private, immutable PCM spools and checksummed atomic statistics records.
//! All writers and readers that map PCM hold the cache job lock. The cache
//! root is application-owned; no pathname from a media file is used as an
//! output filename. Records are disposable, never authoritative library data.

use super::{check, Options, Progress};
use anyhow::{bail, Context, Result};
use audioscopy::Format;
use bincode::Options as _;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

// Increment for any change in decoder, conversion, measurement or cache
// semantics. A new schema is a cold cache, not an in-place migration.
const VERSION: &str = "tonepoet-advanced-analysis-v1-2026-12-01";
const MAGIC: &[u8; 8] = b"TPAA0001";
const MAX_RECORD_BYTES: u64 = 256 * 1024 * 1024;
const FREE_SPACE_RESERVE: u64 = 128 * 1024 * 1024;

fn codec() -> impl bincode::Options {
    bincode::DefaultOptions::new().with_fixint_encoding().with_little_endian()
        .with_limit(MAX_RECORD_BYTES).reject_trailing_bytes()
}

/// Bind records to all their inputs without lossy pathname conversion.
pub(super) fn key<T: Serialize>(domain: &str, value: &T) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(VERSION.as_bytes());
    hash.update([0]);
    hash.update(domain.as_bytes());
    hash.update([0]);
    hash.update(codec().serialize(value)?);
    Ok(hex::encode(hash.finalize()))
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(super) struct Stamp {
    path: Vec<u8>,
    len: u64,
    modified: (i64, u32),
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    content: [u8; 32],
}

impl Stamp {
    pub(super) fn capture(path: &Path, cancel: &CancellationToken) -> Result<Self> {
        check(cancel)?;
        let metadata = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
        if !metadata.is_file() {
            bail!("advanced analysis requires a regular file: {}", path.display());
        }
        let modified = metadata.modified()?;
        let modified = match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(t) => (i64::try_from(t.as_secs())?, t.subsec_nanos()),
            Err(e) => {
                let t = e.duration();
                let seconds = i64::try_from(t.as_secs())?;
                if t.subsec_nanos() == 0 { (-seconds, 0) }
                else { (-seconds - 1, 1_000_000_000 - t.subsec_nanos()) }
            }
        };
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            path: path.as_os_str().as_encoded_bytes().to_vec(),
            len: metadata.len(),
            modified,
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino(), metadata.ctime(), metadata.ctime_nsec()),
            #[cfg(not(unix))]
            content: digest_file(path, cancel)?,
        })
    }

    pub(super) fn verify(&self, path: &Path, cancel: &CancellationToken) -> Result<()> {
        if *self != Self::capture(path, cancel)? {
            bail!("source changed during advanced analysis: {}", path.display());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct PcmMeta {
    pub format: Format,
    pub frames: u64,
    pub digest: [u8; 32],
}
impl PcmMeta {
    pub fn byte_len(&self) -> Option<u64> {
        self.frames.checked_mul(u64::try_from(self.format.channels).ok()?)?.checked_mul(8)
    }
    pub fn valid(&self, max_bytes: u64) -> bool {
        self.frames > 0 && self.frames <= (1 << 48)
            && (8_000..=768_000).contains(&self.format.sample_rate)
            && (1..=64).contains(&self.format.channels)
            && self.format.loudness_roles.as_ref().is_none_or(|r| r.len() == self.format.channels)
            && !matches!(self.format.encoding, audioscopy::Encoding::Integer(n) if !(1..=32).contains(&n))
            && self.byte_len().is_some_and(|n| n <= max_bytes && n <= isize::MAX as u64)
    }
}

pub(super) struct Store {
    pub root: PathBuf,
    pub options: Options,
    // Held for the Store lifetime. A waiting worker is cancellable and never
    // blocks the UI thread. Process death releases the OS advisory lock.
    _lock: File,
    occupied: u64,
}
impl Store {
    pub fn open(root: &Path, options: Options, cancel: &CancellationToken, progress: &watch::Sender<Progress>) -> Result<Self> {
        if options.max_source_bytes == 0 || options.max_cache_bytes < options.max_source_bytes {
            bail!("invalid advanced analysis cache limits");
        }
        check(cancel)?;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(root)?;
        let root = root.canonicalize()?;
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(root.join("job.lock"))?;
        progress.send_replace(Progress::WaitingForCache);
        loop {
            check(cancel)?;
            match fs2::FileExt::try_lock_exclusive(&lock) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(40));
                }
                Err(e) => return Err(e.into()),
            }
        }
        // Only private, flat cache artifacts count toward the configured cap.
        // A process killed before publishing can leave a NamedTempFile. All
        // writers use this lock, so stale scratch files can be safely removed.
        let mut occupied = 0_u64;
        for entry in fs::read_dir(&root)? {
            check(cancel)?;
            let entry = entry?;
            let ty = entry.file_type()?;
            if !ty.is_file() { continue; }
            if entry.file_name().to_string_lossy().starts_with(".aa-tmp-") {
                fs::remove_file(entry.path())?;
            } else {
                occupied = occupied.saturating_add(entry.metadata()?.len());
            }
        }
        Ok(Self { root, options, _lock: lock, occupied })
    }

    pub fn path(&self, kind: &str, id: &str) -> PathBuf {
        // Every id is a SHA-256 hex digest produced by key().
        self.root.join(format!("{kind}-{id}"))
    }

    pub fn temp(&self) -> Result<NamedTempFile> {
        Ok(tempfile::Builder::new().prefix(".aa-tmp-").tempfile_in(&self.root)?)
    }

    /// Maximum additional bytes including temporary files. Never count a
    /// replacement as free until its atomic commit has succeeded.
    pub fn remaining(&self) -> Result<u64> {
        Ok(self.options.max_cache_bytes.saturating_sub(self.occupied)
            .min(fs2::available_space(&self.root)?.saturating_sub(FREE_SPACE_RESERVE)))
    }

    pub fn read<T: DeserializeOwned>(&self, kind: &str, id: &str) -> Result<Option<T>> {
        let path = self.path(kind, id);
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let size = file.metadata()?.len();
        if !(40..=MAX_RECORD_BYTES + 40).contains(&size) { return Ok(None); }
        let mut reader = BufReader::new(file);
        let mut magic = [0_u8; 8];
        let mut expected = [0_u8; 32];
        reader.read_exact(&mut magic)?;
        reader.read_exact(&mut expected)?;
        if &magic != MAGIC { return Ok(None); }
        let mut payload = Vec::new();
        payload.try_reserve_exact(usize::try_from(size - 40)?)?;
        reader.take(size - 40).read_to_end(&mut payload)?;
        if payload.len() as u64 != size - 40 || checksum(kind, id, &payload) != expected {
            return Ok(None);
        }
        // A torn, stale or incompatible record is a miss, never a numeric
        // measurement. Bincode retains infinities, enum outcomes and f64 bits.
        Ok(codec().deserialize(&payload).ok())
    }

    pub fn write<T: Serialize>(&mut self, kind: &str, id: &str, value: &T, cancel: &CancellationToken) -> Result<()> {
        check(cancel)?;
        let payload = codec().serialize(value)?;
        if payload.len() as u64 > MAX_RECORD_BYTES { bail!("advanced record exceeds storage limit"); }
        let mut tmp = self.temp()?;
        let size = payload.len() as u64 + 40;
        if size > self.remaining()? { bail!("advanced analysis cache capacity exhausted"); }
        tmp.write_all(MAGIC)?;
        tmp.write_all(&checksum(kind, id, &payload))?;
        tmp.write_all(&payload)?;
        let target = self.path(kind, id);
        self.commit(tmp, &target, cancel)
    }

    pub fn commit(&mut self, temp: NamedTempFile, target: &Path, cancel: &CancellationToken) -> Result<()> {
        check(cancel)?;
        let size = temp.as_file().metadata()?.len();
        let old = match fs::metadata(target) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        let next = self.occupied.saturating_sub(old).checked_add(size)
            .ok_or_else(|| anyhow::anyhow!("cache size overflow"))?;
        if next > self.options.max_cache_bytes { bail!("advanced analysis cache capacity exhausted"); }
        temp.as_file().sync_all()?;
        check(cancel)?;
        temp.persist(target).map_err(|e| e.error)?;
        self.occupied = next;
        // The directory entry is disposable after a crash; sync it on Unix
        // so a successful commit also survives an ordinary reboot.
        #[cfg(unix)]
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    pub fn pcm(&self, id: &str) -> PathBuf { self.path("pcm", id) }

    pub fn pcm_meta(&self, id: &str) -> Result<Option<PcmMeta>> {
        let Some(meta) = self.read::<PcmMeta>("source", id)? else { return Ok(None); };
        if !meta.valid(self.options.max_source_bytes) { return Ok(None); }
        let actual = match fs::metadata(self.pcm(id)) {
            Ok(m) if m.is_file() => m.len(),
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok((Some(actual) == meta.byte_len()).then_some(meta))
    }
}

fn checksum(kind: &str, id: &str, payload: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(MAGIC);
    hash.update(kind.as_bytes());
    hash.update([0]);
    hash.update(id.as_bytes());
    hash.update([0]);
    hash.update(payload);
    hash.finalize().into()
}

pub(super) fn digest_file(path: &Path, cancel: &CancellationToken) -> Result<[u8; 32]> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut buffer = vec![0_u8; 256 * 1024];
    let mut hash = Sha256::new();
    loop {
        check(cancel)?;
        let n = reader.read(&mut buffer)?;
        if n == 0 { break; }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize().into())
}

/// Write binary64 samples with exact little-endian bit patterns. Use a reusable
/// block rather than one system call per sample. No format conversion here.
pub(super) struct PcmWriter<'a> {
    writer: BufWriter<&'a mut File>,
    bytes: Vec<u8>,
    hash: Sha256,
    written: u64,
    limit: u64,
}
impl<'a> PcmWriter<'a> {
    pub fn new(file: &'a mut File, limit: u64) -> Self {
        Self { writer: BufWriter::with_capacity(256 * 1024, file), bytes: Vec::new(),
            hash: Sha256::new(), written: 0, limit }
    }
    pub fn push(&mut self, samples: &[f64]) -> Result<()> {
        let n = samples.len().checked_mul(8).ok_or_else(|| anyhow::anyhow!("PCM size overflow"))?;
        let next = self.written.checked_add(n as u64).ok_or_else(|| anyhow::anyhow!("PCM size overflow"))?;
        if next > self.limit { bail!("decoded PCM exceeds advanced analysis storage budget"); }
        self.bytes.clear();
        self.bytes.try_reserve(n)?;
        for &sample in samples { self.bytes.extend_from_slice(&sample.to_le_bytes()); }
        self.writer.write_all(&self.bytes)?;
        self.hash.update(&self.bytes);
        self.written = next;
        Ok(())
    }
    pub fn finish(mut self) -> Result<[u8; 32]> {
        self.writer.flush()?;
        Ok(self.hash.finalize().into())
    }
}

/// A read-only PCM mapping on the supported little-endian 64-bit Unix hosts.
/// Mapping keeps long comparison inputs file-backed and allows the OS to
/// evict pages. Only the current pair is mapped. Other targets use a bounded
/// owned fallback instead of an unbounded whole-album allocation.
#[cfg(all(unix, target_endian = "little", target_pointer_width = "64"))]
pub(super) struct PcmMap {
    ptr: std::ptr::NonNull<f64>,
    bytes: usize,
}
#[cfg(all(unix, target_endian = "little", target_pointer_width = "64"))]
impl PcmMap {
    pub fn open(path: &Path, meta: &PcmMeta) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let file = File::open(path)?;
        let bytes = usize::try_from(meta.byte_len().ok_or_else(|| anyhow::anyhow!("PCM extent overflow"))?)?;
        if bytes == 0 || bytes > isize::MAX as usize || file.metadata()?.len() != bytes as u64 {
            bail!("cached PCM extent differs from its manifest");
        }
        // SAFETY: regular file, verified nonempty length, page-aligned mapping,
        // read-only private mapping. The application cache lock prevents our
        // writers from truncating/replacing active files. Atomic replacement
        // never truncates an existing inode. f64 permits all bit patterns.
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), bytes, libc::PROT_READ,
            libc::MAP_PRIVATE, file.as_raw_fd(), 0) };
        if ptr == libc::MAP_FAILED { return Err(std::io::Error::last_os_error().into()); }
        let Some(ptr) = std::ptr::NonNull::new(ptr.cast::<f64>()) else {
            unsafe { libc::munmap(ptr, bytes); }
            bail!("unexpected null PCM mapping");
        };
        Ok(Self { ptr, bytes })
    }
    pub fn samples(&self) -> &[f64] {
        // SAFETY: the mapping stays live and read-only for this borrow.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.bytes / 8) }
    }
}
#[cfg(all(unix, target_endian = "little", target_pointer_width = "64"))]
impl Drop for PcmMap {
    fn drop(&mut self) { unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.bytes); } }
}

#[cfg(not(all(unix, target_endian = "little", target_pointer_width = "64")))]
pub(super) struct PcmMap(Vec<f64>);
#[cfg(not(all(unix, target_endian = "little", target_pointer_width = "64")))]
impl PcmMap {
    pub fn open(path: &Path, meta: &PcmMeta) -> Result<Self> {
        let bytes = meta.byte_len().ok_or_else(|| anyhow::anyhow!("PCM extent overflow"))?;
        if bytes > 512 * 1024 * 1024 { bail!("PCM mapping unavailable and fallback memory budget exceeded"); }
        let mut reader = BufReader::new(File::open(path)?);
        if reader.get_ref().metadata()?.len() != bytes { bail!("cached PCM extent mismatch"); }
        let mut pcm = Vec::new();
        pcm.try_reserve_exact(usize::try_from(bytes / 8)?)?;
        let mut chunk = [0_u8; 8];
        for _ in 0..bytes / 8 { reader.read_exact(&mut chunk)?; pcm.push(f64::from_le_bytes(chunk)); }
        Ok(Self(pcm))
    }
    pub fn samples(&self) -> &[f64] { &self.0 }
}
