//! Bounded-memory storage for staged Git diffs (in-memory below threshold, secure temp spool above).

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// Default threshold (2 MiB) above which staged diffs spool to a temporary file.
pub const DEFAULT_DIFF_SPOOL_THRESHOLD_BYTES: usize = 2 * 1024 * 1024;

static SPOOL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Securely created temporary file that deletes itself on drop.
pub struct SpooledTempFile {
    path: PathBuf,
    byte_len: u64,
}

impl SpooledTempFile {
    fn create_secure() -> io::Result<(File, PathBuf)> {
        let base = std::env::temp_dir();
        for _ in 0..32 {
            let seq = SPOOL_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let candidate = base.join(format!(".commit-diff-spool-{pid}-{seq}.tmp"));

            let mut opts = OpenOptions::new();
            opts.write(true).read(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }

            match opts.open(&candidate) {
                Ok(file) => return Ok((file, candidate)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary diff spool file",
        ))
    }

    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }

    /// Expose path only for internal testing of cleanup/permissions; never log in production.
    #[doc(hidden)]
    pub fn temp_path(&self) -> &PathBuf {
        &self.path
    }
}

impl Drop for SpooledTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl fmt::Debug for SpooledTempFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpooledTempFile")
            .field("path", &"<redacted>")
            .field("byte_len", &self.byte_len)
            .finish()
    }
}

impl PartialEq for SpooledTempFile {
    fn eq(&self, other: &Self) -> bool {
        self.byte_len == other.byte_len && self.path == other.path
    }
}

impl Eq for SpooledTempFile {}

/// Bounded-memory container for raw staged diff bytes.
#[derive(Debug, PartialEq, Eq)]
pub enum DiffStorage {
    InMemory(Vec<u8>),
    Spooled(SpooledTempFile),
}

impl DiffStorage {
    /// Stream bytes from `reader` into memory, spooling to a secure temp file if `threshold_bytes` is exceeded.
    pub fn from_reader<R: Read>(mut reader: R, threshold_bytes: usize) -> io::Result<Self> {
        let mut mem = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        let mut spool: Option<(File, PathBuf, u64)> = None;

        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];

            if let Some((ref mut file, _, ref mut total)) = spool {
                file.write_all(chunk)?;
                *total += n as u64;
            } else if mem.len().saturating_add(n) > threshold_bytes {
                let (mut file, path) = SpooledTempFile::create_secure()?;
                let write_res = (|| -> io::Result<u64> {
                    if !mem.is_empty() {
                        file.write_all(&mem)?;
                    }
                    file.write_all(chunk)?;
                    file.flush()?;
                    Ok((mem.len() + n) as u64)
                })();
                match write_res {
                    Ok(total) => {
                        mem = Vec::new();
                        spool = Some((file, path, total));
                    }
                    Err(e) => {
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        return Err(e);
                    }
                }
            } else {
                mem.extend_from_slice(chunk);
            }
        }

        match spool {
            Some((mut file, path, byte_len)) => {
                file.flush()?;
                Ok(Self::Spooled(SpooledTempFile { path, byte_len }))
            }
            None => Ok(Self::InMemory(mem)),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.byte_len() == 0
    }

    pub fn byte_len(&self) -> u64 {
        match self {
            Self::InMemory(v) => v.len() as u64,
            Self::Spooled(s) => s.byte_len(),
        }
    }

    pub fn is_spooled(&self) -> bool {
        matches!(self, Self::Spooled(_))
    }

    /// Open a buffered incremental reader over the stored diff bytes.
    pub fn open_reader(&self) -> io::Result<Box<dyn BufRead + '_>> {
        match self {
            Self::InMemory(v) => Ok(Box::new(Cursor::new(v.as_slice()))),
            Self::Spooled(s) => {
                let file = File::open(&s.path)?;
                Ok(Box::new(BufReader::new(file)))
            }
        }
    }

    /// Convenience helper for small diffs/tests; reads all bytes into a `Vec<u8>`.
    pub fn read_all(&self) -> io::Result<Vec<u8>> {
        match self {
            Self::InMemory(v) => Ok(v.clone()),
            Self::Spooled(s) => std::fs::read(&s.path),
        }
    }
}
