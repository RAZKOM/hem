//! Sources: a file, stdin, a gzip stream or an in-memory buffer, plus the
//! background thread that indexes it and follows growth.
//!
//! Files are read with positional reads through a page cache
//! ([`crate::paged`]) so that other processes stay free to truncate, rotate
//! or delete them. Memory mapping is available as an opt-in
//! ([`SourceOptions::mmap`]) for static files.
//!
//! All readers go through [`Source::read`], which returns a guard holding a
//! read lock on the current `(data, index)` pair.  The indexer thread only
//! takes the write lock for very short windows (to append a batch of
//! offsets or to swap in a longer view of the file), so the UI never stalls.

use std::borrow::Cow;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock, RwLockReadGuard};

use crate::error::{Error, Result};
use crate::format::Format;
use crate::index::{scan_offsets, trim_eol, LineIndex};
use crate::paged::Paged;

/// Chunk size for background scanning; each chunk becomes one batch of
/// offsets appended under the write lock.
const SCAN_CHUNK: usize = 32 * 1024 * 1024;

/// Raw bytes of a source.
pub enum Data {
    Empty,
    /// Opt-in memory mapping (`--mmap`).
    Mmap(memmap2::Mmap),
    /// In-memory buffer (tests, pasted input).
    Vec(Vec<u8>),
    /// Positional reads through a page cache (the default for files).
    Paged(Paged),
}

impl std::fmt::Debug for Data {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Data({} bytes)", self.len())
    }
}

impl Data {
    /// Length in bytes.
    pub fn len(&self) -> u64 {
        match self {
            Data::Empty => 0,
            Data::Mmap(m) => m.len() as u64,
            Data::Vec(v) => v.len() as u64,
            Data::Paged(p) => p.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The whole buffer as one slice, when it lives in memory (mapped or
    /// owned). `None` for paged files.
    pub fn as_slice(&self) -> Option<&[u8]> {
        match self {
            Data::Empty => Some(&[]),
            Data::Mmap(m) => Some(m),
            Data::Vec(v) => Some(v),
            Data::Paged(_) => None,
        }
    }

    /// Bytes `[start, end)`, clamped to the buffer. Borrowed for in-memory
    /// data, read from disk for paged files.
    pub fn read(&self, start: u64, end: u64) -> Cow<'_, [u8]> {
        match self {
            Data::Paged(p) => Cow::Owned(p.read(start, end)),
            other => {
                let s = other.as_slice().unwrap_or(&[]);
                let end = (end as usize).min(s.len());
                let start = (start as usize).min(end);
                Cow::Borrowed(&s[start..end])
            }
        }
    }
}

/// What kind of thing a source is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    File,
    Stdin,
    /// A named pipe or character device given as a path, such as the
    /// `/dev/fd/63` of `hem <(command)`.
    Pipe,
    Gzip,
    Memory,
}

/// Options controlling how a source is opened and followed.
#[derive(Debug, Clone)]
pub struct SourceOptions {
    /// Keep watching the file for growth / rotation after the initial index.
    pub follow: bool,
    /// Polling interval used as a fallback when filesystem events are
    /// unreliable (and as the heartbeat for stdin / gzip temp files).
    pub poll_interval: Duration,
    /// Force a line format instead of auto-detecting.
    pub format: Option<Format>,
    /// Memory-map files instead of reading them through the page cache.
    /// Slightly faster on static files, but while hem has the file mapped,
    /// Windows refuses to let other processes truncate it, and on Unix a
    /// truncation by another process can crash hem (SIGBUS).
    pub mmap: bool,
}

impl Default for SourceOptions {
    fn default() -> Self {
        Self {
            follow: true,
            poll_interval: Duration::from_millis(250),
            format: None,
            mmap: false,
        }
    }
}

/// Transient notices produced by the follower (shown in the status bar).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Truncated,
    Rotated,
    Removed,
    Error(String),
}

/// Shared `(data, index)` state.
#[derive(Debug)]
pub struct State {
    pub data: Arc<Data>,
    pub index: LineIndex,
    /// Incremented every time the file is reset (truncation / rotation) so
    /// that cached per-line metadata can be invalidated.
    pub generation: u32,
}

#[derive(Debug, Default)]
struct Stats {
    indexed_bytes: AtomicU64,
    total_bytes: AtomicU64,
    line_count: AtomicUsize,
    complete: AtomicBool,
    generation: AtomicU32,
    eof: AtomicBool,
}

type Waker = Arc<dyn Fn() + Send + Sync>;

struct Inner {
    name: String,
    path: Option<PathBuf>,
    kind: SourceKind,
    state: RwLock<State>,
    stats: Stats,
    notices: Mutex<Vec<Notice>>,
    stop: AtomicBool,
    wakers: Mutex<Vec<Waker>>,
    poke: Mutex<Option<Sender<()>>>,
    format_override: Option<Format>,
    format: Mutex<Option<Format>>,
    follow: bool,
    mmap: bool,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .finish()
    }
}

/// A log source.  Cheap to clone (it is an `Arc`).
#[derive(Debug, Clone)]
pub struct Source(Arc<Handle>);

/// What the clones of a [`Source`] share.  The background threads hold the
/// `Inner` directly, so that dropping the last clone stops them.
#[derive(Debug)]
struct Handle(Arc<Inner>);

impl std::ops::Deref for Handle {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.0.poke();
    }
}

/// Read guard over a source's data and index.
pub struct SourceGuard<'a> {
    guard: RwLockReadGuard<'a, State>,
}

impl std::fmt::Debug for SourceGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SourceGuard({} lines)", self.line_count())
    }
}

impl SourceGuard<'_> {
    /// The current data buffer.
    pub fn data(&self) -> &Data {
        &self.guard.data
    }

    /// A reference-counted handle to the current data buffer, for background
    /// jobs that want to scan without holding the lock.
    pub fn data_arc(&self) -> Arc<Data> {
        Arc::clone(&self.guard.data)
    }

    pub fn index(&self) -> &LineIndex {
        &self.guard.index
    }

    pub fn generation(&self) -> u32 {
        self.guard.generation
    }

    pub fn len(&self) -> u64 {
        self.guard.index.scanned()
    }

    pub fn is_empty(&self) -> bool {
        self.line_count() == 0
    }

    pub fn line_count(&self) -> usize {
        self.guard.index.line_count()
    }

    /// Bytes of line `i` without its terminator.
    pub fn line(&self, i: usize) -> Option<Cow<'_, [u8]>> {
        let (s, e) = self.guard.index.raw_span(i)?;
        Some(match self.guard.data.read(s, e) {
            Cow::Borrowed(b) => Cow::Borrowed(trim_eol(b)),
            Cow::Owned(mut v) => {
                let n = trim_eol(&v).len();
                v.truncate(n);
                Cow::Owned(v)
            }
        })
    }

    /// Byte span `[start, end)` of line `i`, *including* its terminator.
    pub fn raw_span(&self, i: usize) -> Option<(u64, u64)> {
        self.guard.index.raw_span(i)
    }

    pub fn line_at_offset(&self, offset: u64) -> usize {
        self.guard.index.line_at(offset)
    }

    /// Push raw `(start, end)` spans (terminators included) for lines
    /// `a..b`. No file access is needed: spans come from the index alone.
    pub fn raw_spans_into(&self, a: usize, b: usize, out: &mut Vec<(u64, u64)>) {
        let idx = &self.guard.index;
        let b = b.min(idx.line_count());
        out.reserve(b.saturating_sub(a));
        for i in a..b {
            if let Some(span) = idx.raw_span(i) {
                out.push(span);
            }
        }
    }
}

impl Source {
    /// Open a file (or a `.gz` file, which is transparently decompressed
    /// into a temp file in the background).
    pub fn open(path: impl AsRef<Path>, opts: SourceOptions) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let meta = std::fs::metadata(&path).map_err(|e| Error::Open {
            path: path.clone(),
            source: e,
        })?;
        if meta.is_dir() {
            return Err(Error::IsDirectory { path });
        }
        let is_gz = path
            .extension()
            .map(|e| e.eq_ignore_ascii_case("gz"))
            .unwrap_or(false);
        if is_gz {
            return Self::open_gzip(path, opts);
        }
        if is_stream(&meta) {
            // Opening a pipe blocks until someone writes to it, so that
            // happens on the reader thread too.
            let name = path.display().to_string();
            return Self::spooled(name, None, SourceKind::Pipe, opts, "read", move || {
                Ok(Box::new(File::open(path)?))
            });
        }
        let name = display_name(&path);
        let src = Self::with_inner(Inner::new(
            name,
            Some(path.clone()),
            SourceKind::File,
            &opts,
        ));
        src.spawn_follower(Input::Path(path), opts);
        Ok(src)
    }

    fn with_inner(inner: Inner) -> Self {
        Source(Arc::new(Handle(Arc::new(inner))))
    }

    fn open_gzip(path: PathBuf, opts: SourceOptions) -> Result<Self> {
        let file = File::open(&path).map_err(|e| Error::Open {
            path: path.clone(),
            source: e,
        })?;
        let name = display_name(&path);
        Self::spooled(
            name,
            Some(path),
            SourceKind::Gzip,
            opts,
            "gunzip",
            move || {
                let file = std::io::BufReader::new(file);
                Ok(Box::new(flate2::read::MultiGzDecoder::new(file)))
            },
        )
    }

    /// Read stdin into a temp file and follow it.
    pub fn stdin(opts: SourceOptions) -> Result<Self> {
        let name = "stdin".to_string();
        Self::spooled(name, None, SourceKind::Stdin, opts, "stdin", || {
            Ok(Box::new(std::io::stdin()))
        })
    }

    /// Copy a stream into a temp file on a thread of its own, and index the
    /// temp file as it grows.  `what` names the stream in error messages.
    ///
    /// The temp file has no name (the OS removes it when its last handle is
    /// closed), so nothing is left behind however hem ends: a quit while
    /// the input is still arriving, a closed `| head`, or a kill.
    fn spooled<R>(
        name: String,
        path: Option<PathBuf>,
        kind: SourceKind,
        opts: SourceOptions,
        what: &'static str,
        open: R,
    ) -> Result<Self>
    where
        R: FnOnce() -> std::io::Result<Box<dyn Read>> + Send + 'static,
    {
        let temp = Arc::new(tempfile::tempfile().map_err(Error::Io)?);
        let src = Self::with_inner(Inner::new(name, path, kind, &opts));
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let out = Arc::clone(&temp);
        let inner = Arc::clone(&src.0 .0);
        let failed = Arc::clone(&src.0 .0);
        crate::crash::spawn(
            &format!("hem-{what}"),
            move || {
                let copy = || -> std::io::Result<()> {
                    let mut input = open()?;
                    let mut buf = vec![0u8; 1 << 20];
                    let mut at = 0u64;
                    while !inner.stop.load(Ordering::Relaxed) {
                        let n = match input.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => n,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e),
                        };
                        // The follower reads through the same handle, so
                        // both sides say where instead of sharing a cursor.
                        crate::paged::write_all_at(&out, &buf[..n], at)?;
                        at += n as u64;
                        inner.poke();
                    }
                    Ok(())
                };
                if let Err(e) = copy() {
                    inner.push_notice(Notice::Error(format!("{what}: {e}")));
                }
                let _ = done_tx.send(());
                inner.poke();
            },
            // `done_tx` is dropped while unwinding, which the follower
            // treats as the end of the input.
            move || failed.poke(),
        )
        .map_err(Error::Io)?;
        src.spawn_follower(Input::Spool(temp, done_rx), opts);
        Ok(src)
    }

    /// An in-memory source, indexed synchronously.  Handy for tests and for
    /// small pasted inputs.
    pub fn from_bytes(name: impl Into<String>, bytes: Vec<u8>) -> Self {
        let opts = SourceOptions::default();
        let inner = Inner::new(name.into(), None, SourceKind::Memory, &opts);
        {
            let mut st = inner.state.write();
            let mut index = LineIndex::new();
            index.extend_from(&bytes);
            let len = bytes.len() as u64;
            st.data = Arc::new(Data::Vec(bytes));
            st.index = index;
            inner.stats.indexed_bytes.store(len, Ordering::Release);
            inner.stats.total_bytes.store(len, Ordering::Release);
            inner
                .stats
                .line_count
                .store(st.index.line_count(), Ordering::Release);
            inner.stats.complete.store(true, Ordering::Release);
            inner.stats.eof.store(true, Ordering::Release);
        }
        Self::with_inner(inner)
    }

    /// Append bytes to an in-memory source (tests / pasted input).
    pub fn append_bytes(&self, bytes: &[u8]) {
        let mut st = self.0.state.write();
        let mut v = match Arc::try_unwrap(std::mem::replace(&mut st.data, Arc::new(Data::Empty))) {
            Ok(Data::Vec(v)) => v,
            Ok(other) => other.read(0, other.len()).into_owned(),
            Err(arc) => arc.read(0, arc.len()).into_owned(),
        };
        v.extend_from_slice(bytes);
        st.index.extend_from(&v);
        let len = v.len() as u64;
        st.data = Arc::new(Data::Vec(v));
        self.0.stats.indexed_bytes.store(len, Ordering::Release);
        self.0.stats.total_bytes.store(len, Ordering::Release);
        self.0
            .stats
            .line_count
            .store(st.index.line_count(), Ordering::Release);
        drop(st);
        self.0.wake();
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn path(&self) -> Option<&Path> {
        self.0.path.as_deref()
    }

    pub fn kind(&self) -> SourceKind {
        self.0.kind
    }

    /// Acquire a read guard over the current data and index.
    pub fn read(&self) -> SourceGuard<'_> {
        SourceGuard {
            guard: self.0.state.read(),
        }
    }

    /// Lines indexed so far (lock-free).
    pub fn line_count(&self) -> usize {
        self.0.stats.line_count.load(Ordering::Acquire)
    }

    /// Bytes indexed so far (lock-free).
    pub fn indexed_bytes(&self) -> u64 {
        self.0.stats.indexed_bytes.load(Ordering::Acquire)
    }

    /// Size of the underlying file as last observed (lock-free).
    pub fn total_bytes(&self) -> u64 {
        self.0.stats.total_bytes.load(Ordering::Acquire)
    }

    /// True once everything currently in the file has been indexed.
    pub fn is_complete(&self) -> bool {
        self.0.stats.complete.load(Ordering::Acquire)
    }

    /// True once a finite input (stdin, a pipe, gzip, memory) has been
    /// fully read.
    pub fn is_eof(&self) -> bool {
        self.0.stats.eof.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u32 {
        self.0.stats.generation.load(Ordering::Acquire)
    }

    /// Indexing progress in `0.0..=1.0`.
    pub fn progress(&self) -> f64 {
        let total = self.total_bytes();
        if total == 0 {
            return if self.is_complete() { 1.0 } else { 0.0 };
        }
        (self.indexed_bytes() as f64 / total as f64).clamp(0.0, 1.0)
    }

    /// Drain pending notices.
    pub fn take_notices(&self) -> Vec<Notice> {
        std::mem::take(&mut *self.0.notices.lock())
    }

    /// Install a callback invoked whenever new data becomes available.
    pub fn add_waker(&self, waker: Waker) {
        self.0.wakers.lock().push(waker);
    }

    /// Does this source keep growing (file being followed / stdin / gzip
    /// still decompressing)?  Finite inputs report `false` once at EOF.
    pub fn is_live(&self) -> bool {
        match self.0.kind {
            SourceKind::File => self.0.follow,
            SourceKind::Memory => !self.0.stop.load(Ordering::Acquire),
            SourceKind::Stdin | SourceKind::Pipe | SourceKind::Gzip => !self.is_eof(),
        }
    }

    /// Ask the follower to re-check the file immediately.
    pub fn poke(&self) {
        self.0.poke();
    }

    /// Stop background threads.  Called automatically on drop of the last
    /// handle, but can be called earlier.
    pub fn stop(&self) {
        self.0.stop.store(true, Ordering::Release);
        self.0.poke();
    }

    /// The detected (or overridden) line format.  Detection samples the
    /// first lines once at least a handful are available and then caches
    /// the result.
    pub fn format(&self) -> Format {
        if let Some(f) = self.0.format_override {
            return f;
        }
        if let Some(f) = *self.0.format.lock() {
            return f;
        }
        let guard = self.read();
        let n = guard.line_count();
        if n == 0 {
            return Format::Plain;
        }
        let owned: Vec<Cow<'_, [u8]>> = (0..n.min(200)).filter_map(|i| guard.line(i)).collect();
        let sample: Vec<&[u8]> = owned.iter().map(|l| l.as_ref()).collect();
        let f = Format::detect(&sample);
        // Only cache once we have a decent sample or the input is finished.
        if n >= 20 || self.is_complete() {
            *self.0.format.lock() = Some(f);
        }
        f
    }

    /// Override the format at runtime.
    pub fn set_format(&self, format: Option<Format>) {
        *self.0.format.lock() = format;
    }

    fn spawn_follower(&self, input: Input, opts: SourceOptions) {
        let (tx, rx) = mpsc::channel::<()>();
        *self.0.poke.lock() = Some(tx.clone());
        let inner = Arc::clone(&self.0 .0);
        let failed = Arc::clone(&self.0 .0);
        let _ = crate::crash::spawn(
            &format!("hem-index-{}", inner.name),
            move || follower_main(inner, input, opts, tx, rx),
            move || {
                failed.stats.complete.store(true, Ordering::Release);
                failed.push_notice(Notice::Error("indexing stopped: internal error".into()));
            },
        );
    }
}

/// What a follower indexes.
enum Input {
    /// A file on disk, which may grow, shrink or be replaced.
    Path(PathBuf),
    /// The temp file of a stream, and the signal that all of it is there.
    Spool(Arc<File>, Receiver<()>),
}

impl Inner {
    fn new(name: String, path: Option<PathBuf>, kind: SourceKind, opts: &SourceOptions) -> Self {
        Self {
            name,
            path,
            kind,
            state: RwLock::new(State {
                data: Arc::new(Data::Empty),
                index: LineIndex::new(),
                generation: 0,
            }),
            stats: Stats::default(),
            notices: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            wakers: Mutex::new(Vec::new()),
            poke: Mutex::new(None),
            format_override: opts.format,
            format: Mutex::new(None),
            follow: opts.follow,
            mmap: opts.mmap && kind == SourceKind::File,
        }
    }

    fn push_notice(&self, n: Notice) {
        self.notices.lock().push(n);
        self.wake();
    }

    fn wake(&self) {
        for w in self.wakers.lock().iter() {
            w();
        }
    }

    fn poke(&self) {
        if let Some(tx) = self.poke.lock().as_ref() {
            let _ = tx.send(());
        }
    }

    fn reset(&self, notice: Notice) {
        {
            let mut st = self.state.write();
            st.data = Arc::new(Data::Empty);
            st.index.clear();
            st.generation = st.generation.wrapping_add(1);
            // The new generation goes out last.  Consumers start over when
            // they see it, and one that then still read the old line count
            // would take that many lines of the new file as already done.
            self.stats.complete.store(false, Ordering::Release);
            self.stats.line_count.store(0, Ordering::Release);
            self.stats.indexed_bytes.store(0, Ordering::Release);
            self.stats.total_bytes.store(0, Ordering::Release);
            *self.format.lock() = None;
            self.stats
                .generation
                .store(st.generation, Ordering::Release);
        }
        self.push_notice(notice);
    }
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Is this something to read once from start to end, rather than a file
/// with a size?
#[cfg(unix)]
fn is_stream(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::FileTypeExt;
    let t = meta.file_type();
    t.is_fifo() || t.is_char_device()
}

#[cfg(not(unix))]
fn is_stream(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Identity of a file (device+inode on Unix, volume+file index on
/// Windows), used to detect rotation: the path now refers to a different
/// file than the one we have open.
fn identity_of_path(path: &Path) -> Option<same_file::Handle> {
    same_file::Handle::from_path(path).ok()
}

/// Map the whole file.  Returns `Data::Empty` for zero-length files (an
/// empty mapping is an error on most platforms).
fn map_file(file: &File, len: u64) -> std::io::Result<Data> {
    if len == 0 {
        return Ok(Data::Empty);
    }
    // SAFETY: the mapping is read-only.  hem never writes to the files it
    // opens.  If another process truncates the file while it is mapped the
    // OS may fault on access; this is documented in DECISIONS.md and is the
    // standard trade-off every mmap-based viewer makes.
    let map = unsafe { memmap2::MmapOptions::new().len(len as usize).map(file)? };
    #[cfg(unix)]
    {
        let _ = map.advise(memmap2::Advice::Sequential);
    }
    Ok(Data::Mmap(map))
}

fn start_watcher(path: &Path, tx: Sender<()>) -> Option<notify::RecommendedWatcher> {
    use notify::Watcher;
    // "app.log" has the parent "", which means the current directory.
    let dir = match path.parent()? {
        p if p.as_os_str().is_empty() => Path::new("."),
        p => p,
    };
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if res.is_ok() {
            let _ = tx.send(());
        }
    })
    .ok()?;
    watcher
        .watch(dir, notify::RecursiveMode::NonRecursive)
        .ok()?;
    Some(watcher)
}

/// The first and last 64 bytes of `[0, scanned)`: bytes that stay the same
/// while a file only grows.  A writer that truncates a file and writes more
/// than it held before, all between two polls, leaves it longer than the
/// index, so the length alone looks like ordinary growth.  `None` when the
/// file cannot be read right now, which says nothing either way.
fn growth_probe(file: &File, scanned: u64) -> Option<Vec<u8>> {
    const N: u64 = 64;
    let head = scanned.min(N);
    let tail_start = scanned.saturating_sub(N).max(head);
    let mut buf = vec![0u8; (head + (scanned - tail_start)) as usize];
    let (h, t) = buf.split_at_mut(head as usize);
    let got_h = crate::paged::read_full_at(file, h, 0).ok()?;
    let got_t = crate::paged::read_full_at(file, t, tail_start).ok()?;
    buf.truncate(got_h + got_t);
    Some(buf)
}

/// The follower / indexer thread.
fn follower_main(
    inner: Arc<Inner>,
    input: Input,
    opts: SourceOptions,
    tx: Sender<()>,
    rx: Receiver<()>,
) {
    let (path, spool, eof_rx) = match input {
        Input::Path(p) => (p, None, None),
        // The path is only used for real files.
        Input::Spool(f, done) => (PathBuf::new(), Some(f), Some(done)),
    };
    let _watcher = if opts.follow && spool.is_none() {
        start_watcher(&path, tx.clone())
    } else {
        None
    };
    let mut file = match spool.map_or_else(|| File::open(&path).map(Arc::new), Ok) {
        Ok(f) => f,
        Err(e) => {
            inner.push_notice(Notice::Error(format!("open {}: {e}", path.display())));
            inner.stats.complete.store(true, Ordering::Release);
            return;
        }
    };
    let mut identity = match inner.kind {
        SourceKind::File => identity_of_path(&path),
        _ => None,
    };
    // Length of the current `Data` view of the file.
    let mut data_len: u64 = 0;
    // Shared handle + page cache for paged reads; replaced on reset.
    let mut paged: Option<Paged> = None;
    let mut scan_buf: Vec<u8> = Vec::new();
    let mut missing_reported = false;
    let mut shrunk = false;
    let mut last_progress = Instant::now();
    let finite = eof_rx.is_some();
    let mut writer_done = false;
    // Bytes of an indexed file that cannot change while it only grows
    // (see `growth_probe`).
    let mut probe: Option<Vec<u8>> = None;
    // Modification time when the file was last looked at.
    let mut modified: Option<std::time::SystemTime> = None;
    // The last read failed, and the user has been told.
    let mut read_failed = false;
    // When a rename rotation was seen: switch to the new file at this time.
    let mut rotate_at: Option<Instant> = None;
    // An unfinished last line (no `\n` yet) and since when it has not
    // changed: `(indexed bytes, since)`.
    let mut partial_since: Option<(u64, Instant)> = None;

    loop {
        if inner.stop.load(Ordering::Acquire) {
            break;
        }
        if let Some(rx) = &eof_rx {
            if !writer_done
                && matches!(
                    rx.try_recv(),
                    Ok(()) | Err(mpsc::TryRecvError::Disconnected)
                )
            {
                writer_done = true;
            }
        }

        // Rotation / removal detection (real files only).
        if inner.kind == SourceKind::File {
            match identity_of_path(&path) {
                Some(now) => {
                    if identity.as_ref() != Some(&now) {
                        // Lines written to the old file before it was renamed
                        // away come first, as with `tail -F`: keep indexing it
                        // for one more poll, so they reach the views (which
                        // may still be behind on lines indexed just before
                        // the rename), then switch to the new file.
                        let due =
                            *rotate_at.get_or_insert_with(|| Instant::now() + opts.poll_interval);
                        if Instant::now() >= due {
                            if let Ok(nf) = File::open(&path) {
                                file = Arc::new(nf);
                                identity = Some(now);
                                data_len = 0;
                                paged = None;
                                probe = None;
                                rotate_at = None;
                                inner.reset(Notice::Rotated);
                                continue;
                            }
                        }
                    }
                    missing_reported = false;
                }
                None => {
                    if !missing_reported {
                        inner.push_notice(Notice::Removed);
                        missing_reported = true;
                    }
                }
            }
        }

        let (len, touched) = match file.metadata() {
            Ok(m) => {
                let now = m.modified().ok();
                let touched = now != modified;
                modified = now;
                (m.len(), touched)
            }
            Err(e) => {
                inner.push_notice(Notice::Error(format!("stat: {e}")));
                inner.stats.complete.store(true, Ordering::Release);
                break;
            }
        };
        inner.stats.total_bytes.store(len, Ordering::Release);
        let scanned = inner.state.read().index.scanned();

        // Truncated, or truncated and written up to or past the old length
        // within one poll (only the probe can tell that from plain growth,
        // or from no change at all).
        let rewritten = (len > scanned || (len == scanned && touched))
            && inner.kind == SourceKind::File
            && probe
                .as_ref()
                .is_some_and(|p| growth_probe(&file, scanned).is_some_and(|now| now != *p));
        if len < scanned || rewritten {
            data_len = 0;
            paged = None;
            probe = None;
            inner.reset(Notice::Truncated);
            continue;
        }

        if len > scanned {
            if !read_failed {
                inner.stats.complete.store(false, Ordering::Release);
            }
            if len > data_len {
                let data = if inner.mmap {
                    match map_file(&file, len) {
                        Ok(d) => d,
                        Err(e) => {
                            inner.push_notice(Notice::Error(format!("mmap: {e}")));
                            inner.stats.complete.store(true, Ordering::Release);
                            break;
                        }
                    }
                } else {
                    let p = match &paged {
                        Some(p) => p.with_len(len),
                        None => Paged::new(Arc::clone(&file), len),
                    };
                    paged = Some(p.clone());
                    Data::Paged(p)
                };
                inner.state.write().data = Arc::new(data);
                data_len = len;
            }
            let data = inner.state.read().data.clone();
            let mut from = scanned as usize;
            let to = data_len as usize;
            let mut read_error = None;
            while from < to {
                if inner.stop.load(Ordering::Acquire) {
                    return;
                }
                let mut end = (from + SCAN_CHUNK).min(to);
                let offsets = match (data.as_slice(), &*data) {
                    (Some(slice), _) => scan_offsets(&slice[from..end], from as u64),
                    (None, Data::Paged(p)) => {
                        scan_buf.resize(end - from, 0);
                        let got = match p.read_into(from as u64, &mut scan_buf) {
                            Ok(n) => n,
                            Err(e) => {
                                read_error = Some(e);
                                break;
                            }
                        };
                        read_failed = false;
                        if got == 0 {
                            // The file shrank under us; the next poll
                            // detects the truncation and re-indexes.
                            std::thread::sleep(opts.poll_interval);
                            break;
                        }
                        end = from + got;
                        scan_offsets(&scan_buf[..got], from as u64)
                    }
                    (None, _) => break,
                };
                {
                    // Only lines that end with `\n` are published while
                    // indexing: a scan step usually ends inside a line, and
                    // consumers (filtered views, the merge, plain mode)
                    // treat every published line as final.  An unfinished
                    // last line is published once it is (see below).
                    let mut st = inner.state.write();
                    st.index.append_offsets(&offsets, end as u64);
                    inner
                        .stats
                        .line_count
                        .store(st.index.complete_lines(), Ordering::Release);
                }
                inner
                    .stats
                    .indexed_bytes
                    .store(end as u64, Ordering::Release);
                from = end;
                if last_progress.elapsed() > Duration::from_millis(30) {
                    inner.wake();
                    last_progress = Instant::now();
                }
            }
            if scan_buf.capacity() > SCAN_CHUNK {
                scan_buf = Vec::new();
            }
            if inner.kind == SourceKind::File {
                probe = growth_probe(&file, inner.state.read().index.scanned());
            }
            if let Some(e) = read_error {
                // The part that can't be read is not coming: nobody should
                // wait for it.  Another program may only have the file
                // locked for now, so a followed file is tried again.
                if !read_failed {
                    read_failed = true;
                    inner.push_notice(Notice::Error(format!("read: {e}")));
                }
                inner.stats.complete.store(true, Ordering::Release);
                inner.wake();
                if !opts.follow || finite {
                    inner.stats.eof.store(finite, Ordering::Release);
                    break;
                }
                std::thread::sleep(opts.poll_interval);
                continue;
            }
            inner.wake();
            continue;
        }

        if finite && !writer_done {
            // Still being written (stdin / gunzip): not complete yet.
            match rx.recv_timeout(opts.poll_interval) {
                Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while rx.try_recv().is_ok() {}
            continue;
        }
        if !shrunk {
            inner.state.write().index.shrink_to_fit();
            shrunk = true;
        }
        // Caught up.  An unfinished last line counts once no more data can
        // come (the input ended, or the file is not followed), or once it
        // has stayed the same for a while: a file without a final newline
        // still shows its last line, and a line whose writer is midway
        // through it is not taken for a whole one.
        {
            let st = inner.state.read();
            let (all, done) = (st.index.line_count(), st.index.complete_lines());
            let scanned = st.index.scanned();
            drop(st);
            let publish = if all > done {
                let final_input = (finite && writer_done) || (!opts.follow && !finite);
                let since = match partial_since {
                    Some((at, since)) if at == scanned => since,
                    _ => {
                        let now = Instant::now();
                        partial_since = Some((scanned, now));
                        now
                    }
                };
                if final_input || since.elapsed() >= opts.poll_interval * 4 {
                    all
                } else {
                    done
                }
            } else {
                partial_since = None;
                all
            };
            inner.stats.line_count.store(publish, Ordering::Release);
        }
        inner.stats.complete.store(true, Ordering::Release);
        inner.wake();

        if finite && writer_done {
            inner.stats.eof.store(true, Ordering::Release);
            break;
        }
        if !opts.follow && !finite {
            break;
        }

        match rx.recv_timeout(opts.poll_interval) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Coalesce bursts of events.
        while rx.try_recv().is_ok() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn wait_for(src: &Source, pred: impl Fn(&Source) -> bool) {
        let start = Instant::now();
        while !pred(src) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn memory_source_lines() {
        let src = Source::from_bytes("mem", b"one\ntwo\r\nthree".to_vec());
        let g = src.read();
        assert_eq!(g.line_count(), 3);
        assert_eq!(g.line(0).as_deref(), Some(&b"one"[..]));
        assert_eq!(g.line(1).as_deref(), Some(&b"two"[..]));
        assert_eq!(g.line(2).as_deref(), Some(&b"three"[..]));
        assert_eq!(g.line(3), None);
    }

    #[test]
    fn file_source_indexes_and_follows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        {
            let mut f = File::create(&path).unwrap();
            writeln!(f, "first").unwrap();
            writeln!(f, "second").unwrap();
        }
        let opts = SourceOptions {
            poll_interval: Duration::from_millis(30),
            ..Default::default()
        };
        let src = Source::open(&path, opts).unwrap();
        wait_for(&src, |s| s.is_complete() && s.line_count() == 2);
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f, "third").unwrap();
        }
        src.poke();
        wait_for(&src, |s| s.line_count() == 3);
        assert_eq!(src.read().line(2).as_deref(), Some(&b"third"[..]));
        src.stop();
    }

    /// In-place truncation (`copytruncate` rotation). With paged reads this
    /// works on every platform, including Windows, where a memory mapping
    /// would make the writer's truncate fail.
    #[test]
    fn truncation_resets_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.log");
        std::fs::write(&path, "a\nb\nc\n").unwrap();
        let opts = SourceOptions {
            poll_interval: Duration::from_millis(30),
            ..Default::default()
        };
        let src = Source::open(&path, opts).unwrap();
        wait_for(&src, |s| s.is_complete() && s.line_count() == 3);
        let gen0 = src.generation();
        // Truncate by rewriting a shorter file in place.
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.write_all(b"x\n").unwrap();
        }
        src.poke();
        wait_for(&src, |s| s.generation() != gen0 && s.line_count() == 1);
        assert_eq!(src.read().line(0).as_deref(), Some(&b"x"[..]));
        assert!(src.take_notices().contains(&Notice::Truncated));
        src.stop();
    }

    #[test]
    fn rotation_reopens_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.log");
        std::fs::write(&path, "old1\nold2\n").unwrap();
        let opts = SourceOptions {
            poll_interval: Duration::from_millis(30),
            ..Default::default()
        };
        let src = Source::open(&path, opts).unwrap();
        wait_for(&src, |s| s.is_complete() && s.line_count() == 2);
        let gen0 = src.generation();
        // Rotate: rename the old file away and create a fresh one.
        std::fs::rename(&path, dir.path().join("r.log.1")).unwrap();
        std::fs::write(&path, "new1\n").unwrap();
        src.poke();
        wait_for(&src, |s| s.generation() != gen0 && s.line_count() == 1);
        assert_eq!(src.read().line(0).as_deref(), Some(&b"new1"[..]));
        let notices = src.take_notices();
        assert!(notices.contains(&Notice::Rotated), "{notices:?}");
        src.stop();
    }

    /// While hem has a file open, the writer must still be able to
    /// truncate it, keep writing, and finally delete it.
    #[test]
    fn writer_can_truncate_and_delete_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.log");
        std::fs::write(&path, "line 1\nline 2\nline 3\n").unwrap();
        let opts = SourceOptions {
            poll_interval: Duration::from_millis(30),
            ..Default::default()
        };
        let src = Source::open(&path, opts).unwrap();
        wait_for(&src, |s| s.is_complete() && s.line_count() == 3);
        // Hold a read guard (as the UI does while drawing) during the write.
        {
            let _g = src.read();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(0)
                .expect("truncate while hem has the file open");
        }
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"after\n")
            .unwrap();
        src.poke();
        wait_for(&src, |s| {
            s.line_count() == 1 && s.read().line(0).as_deref() == Some(&b"after"[..])
        });
        std::fs::remove_file(&path).expect("delete while hem has the file open");
        src.stop();
    }

    #[test]
    fn mmap_opt_in_reads_the_same_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.log");
        std::fs::write(&path, "a\r\nbb\nccc").unwrap();
        for mmap in [false, true] {
            let opts = SourceOptions {
                follow: false,
                mmap,
                ..Default::default()
            };
            let src = Source::open(&path, opts).unwrap();
            wait_for(&src, |s| s.is_complete());
            let g = src.read();
            assert_eq!(g.data().as_slice().is_some(), mmap);
            let lines: Vec<Vec<u8>> = (0..g.line_count())
                .map(|i| g.line(i).unwrap().into_owned())
                .collect();
            assert_eq!(lines, vec![b"a".to_vec(), b"bb".to_vec(), b"ccc".to_vec()]);
        }
    }

    #[test]
    fn empty_file_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.log");
        std::fs::write(&path, "").unwrap();
        let src = Source::open(&path, SourceOptions::default()).unwrap();
        wait_for(&src, |s| s.is_complete());
        assert_eq!(src.line_count(), 0);
        assert!(src.read().line(0).is_none());
        src.stop();
    }

    /// Another program can hold a lock that makes reads fail (common on
    /// Windows). hem must say so instead of waiting forever.
    #[cfg(windows)]
    #[test]
    fn a_read_error_is_reported_and_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked.log");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        holder.lock().unwrap();
        let once = SourceOptions {
            follow: false,
            poll_interval: Duration::from_millis(20),
            ..Default::default()
        };
        let src = Source::open(&path, once.clone()).unwrap();
        wait_for(&src, |s| s.is_complete());
        let notices = src.take_notices();
        assert!(
            matches!(notices.as_slice(), [Notice::Error(_)]),
            "{notices:?}"
        );
        // When following, the file is read once the lock is gone.
        let follow = SourceOptions {
            follow: true,
            ..once
        };
        let src = Source::open(&path, follow).unwrap();
        wait_for(&src, |s| s.is_complete());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(src.take_notices().len(), 1, "reported once, not per poll");
        holder.unlock().unwrap();
        wait_for(&src, |s| s.is_complete() && s.line_count() == 2);
        src.stop();
    }

    #[test]
    fn a_rewrite_of_the_same_length_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.log");
        std::fs::write(&path, "state: starting\n").unwrap();
        let opts = SourceOptions {
            poll_interval: Duration::from_millis(30),
            ..Default::default()
        };
        let src = Source::open(&path, opts).unwrap();
        wait_for(&src, |s| s.is_complete() && s.line_count() == 1);
        let gen0 = src.generation();
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(&path, "state: finished\n").unwrap();
        src.poke();
        wait_for(&src, |s| s.generation() != gen0 && s.line_count() == 1);
        assert_eq!(src.read().line(0).as_deref(), Some(&b"state: finished"[..]));
        assert!(src.take_notices().contains(&Notice::Truncated));
        src.stop();
    }

    #[test]
    fn dropping_the_last_handle_stops_the_follower() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.log");
        std::fs::write(&path, "x\n").unwrap();
        let src = Source::open(&path, SourceOptions::default()).unwrap();
        wait_for(&src, |s| s.is_complete());
        let alive = Arc::new(());
        let held = Arc::clone(&alive);
        src.add_waker(Arc::new(move || {
            let _ = &held;
        }));
        let second = src.clone();
        drop(src);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(Arc::strong_count(&alive), 2, "a clone keeps it running");
        drop(second);
        let start = Instant::now();
        while Arc::strong_count(&alive) > 1 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "the follower thread is still running"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
