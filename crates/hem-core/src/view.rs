//! Views: the ordered list of rows the UI scrolls through.
//!
//! A view is built in the background from a [`Base`] (a single source or a
//! timestamp-merged set of sources) by applying a [`Filter`] and optional
//! repeat collapsing.  It also accumulates the timeline histogram and
//! level statistics in the same pass, so the minimap always reflects what
//! is being shown.
//!
//! Rows are packed into 8 bytes: 36 bits line index, 12 bits source index,
//! 16 bits repeat count.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};

use crate::collapse::repeat_key;
use crate::filter::Filter;
use crate::format::Format;
use crate::index::trim_eol;
use crate::level::Level;
use crate::merge::Merged;
use crate::parse::{parse_line, LineMeta};
use crate::source::{Data, Source};
use crate::timeline::Histogram;
use crate::timestamp;

/// Rows processed per work unit.
pub const CHUNK_ROWS: usize = 32 * 1024;
/// How many rows to read around one row to find a timestamp for it: a few
/// first, and more when they are all stack frames.
const ROW_LOOKUP: [usize; 3] = [8, 256, 8192];
/// How far back (in base rows) a chunk looks for the level / timestamp a
/// line without its own inherits: a short look first, then a longer one.
/// When neither finds it, the builder still knows the right value from the
/// chunks before (see [`Carry`]) and redoes the chunk with it.
const CARRY_LOOKBACK: [usize; 2] = [64, 4096];
const MAX_COUNT: u32 = 0xFFFF;

/// Index of a source within a [`Base`] (always 0 for a single source).
pub type SourceId = u16;

/// Packed row reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Row(u64);

impl Row {
    pub const LINE_BITS: u32 = 36;
    pub const LINE_MASK: u64 = (1 << Self::LINE_BITS) - 1;
    pub const SOURCE_BITS: u32 = 12;
    const SOURCE_MASK: u64 = (1 << Self::SOURCE_BITS) - 1;
    const COUNT_SHIFT: u32 = Self::LINE_BITS + Self::SOURCE_BITS;

    pub fn new(line: u64, source: SourceId, count: u32) -> Self {
        let count = count.min(MAX_COUNT) as u64;
        Row((line & Self::LINE_MASK)
            | ((source as u64 & Self::SOURCE_MASK) << Self::LINE_BITS)
            | (count << Self::COUNT_SHIFT))
    }

    pub fn line(self) -> u64 {
        self.0 & Self::LINE_MASK
    }

    pub fn source(self) -> SourceId {
        ((self.0 >> Self::LINE_BITS) & Self::SOURCE_MASK) as SourceId
    }

    pub fn count(self) -> u32 {
        ((self.0 >> Self::COUNT_SHIFT) & 0xFFFF) as u32
    }

    pub fn with_count(self, count: u32) -> Self {
        Row::new(self.line(), self.source(), count)
    }

    pub fn raw(self) -> u64 {
        self.0
    }
}

/// The bytes backing a chunk for one source.
#[derive(Debug)]
pub enum ChunkBuf {
    /// Zero-copy: the source's in-memory data (mapped or owned). Spans are
    /// absolute offsets into it.
    Shared(Arc<Data>),
    /// Bytes read out of a paged file. Spans index into this buffer.
    Owned(Vec<u8>),
}

impl ChunkBuf {
    pub fn bytes(&self) -> &[u8] {
        match self {
            ChunkBuf::Shared(d) => d.as_slice().unwrap_or(&[]),
            ChunkBuf::Owned(v) => v,
        }
    }
}

/// A batch of rows with their bytes, detached from the source locks.
#[derive(Debug)]
pub struct Chunk {
    /// One buffer per source, indexed by `row.source()`.
    pub bufs: Vec<ChunkBuf>,
    pub rows: Vec<Row>,
    /// `(start, len)` of each row's line (terminator excluded) within
    /// `bufs[row.source()]`.
    pub spans: Vec<(u64, u32)>,
    /// Index of the first row within the base.
    pub first: usize,
}

/// Position and length of a raw span `[s, e)` inside `bytes`, which start
/// at file offset `base`, with the line terminator trimmed.
fn trimmed(bytes: &[u8], base: u64, s: u64, e: u64) -> (u64, u32) {
    let rel_s = (s.saturating_sub(base) as usize).min(bytes.len());
    let rel_e = (e.saturating_sub(base) as usize).clamp(rel_s, bytes.len());
    let len = trim_eol(&bytes[rel_s..rel_e]).len();
    (rel_s as u64, len.min(u32::MAX as usize) as u32)
}

/// Load the bytes for a run of consecutive lines.
fn load_contiguous(data: &Arc<Data>, raws: &[(u64, u64)]) -> (ChunkBuf, Vec<(u64, u32)>) {
    if let Some(slice) = data.as_slice() {
        let spans = raws.iter().map(|&(s, e)| trimmed(slice, 0, s, e)).collect();
        return (ChunkBuf::Shared(Arc::clone(data)), spans);
    }
    let (Some(&(base, _)), Some(&(_, end))) = (raws.first(), raws.last()) else {
        return (ChunkBuf::Owned(Vec::new()), Vec::new());
    };
    let bytes = data.read(base, end).into_owned();
    let spans = raws
        .iter()
        .map(|&(s, e)| trimmed(&bytes, base, s, e))
        .collect();
    (ChunkBuf::Owned(bytes), spans)
}

impl Chunk {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn line(&self, i: usize) -> &[u8] {
        let (s, l) = self.spans[i];
        self.buf(self.rows[i].source())
            .get(s as usize..(s + l as u64) as usize)
            .unwrap_or(&[])
    }

    /// All bytes held for one source.
    pub fn buf(&self, source: SourceId) -> &[u8] {
        self.bufs
            .get(source as usize)
            .map(|b| b.bytes())
            .unwrap_or(&[])
    }

    pub fn row(&self, i: usize) -> Row {
        self.rows[i]
    }
}

/// What a view is built over.
#[derive(Debug, Clone)]
pub enum Base {
    Single(Source),
    Merged(Arc<Merged>),
}

impl Base {
    pub fn sources(&self) -> Vec<Source> {
        match self {
            Base::Single(s) => vec![s.clone()],
            Base::Merged(m) => m.sources.clone(),
        }
    }

    pub fn source(&self, idx: SourceId) -> Option<Source> {
        match self {
            Base::Single(s) if idx == 0 => Some(s.clone()),
            Base::Single(_) => None,
            Base::Merged(m) => m.sources.get(idx as usize).cloned(),
        }
    }

    pub fn is_merged(&self) -> bool {
        matches!(self, Base::Merged(_))
    }

    pub fn name(&self) -> String {
        match self {
            Base::Single(s) => s.name().to_string(),
            Base::Merged(_) => "merged".to_string(),
        }
    }

    /// Number of base rows available right now.
    pub fn len(&self) -> usize {
        match self {
            Base::Single(s) => s.line_count(),
            Base::Merged(m) => m.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Changes whenever the underlying data is reset (rotation/truncation).
    pub fn generation(&self) -> u32 {
        match self {
            Base::Single(s) => s.generation(),
            Base::Merged(m) => m.generation(),
        }
    }

    /// The generation the sources are at.  For a merge this runs ahead of
    /// [`Base::generation`] until the merge has noticed a reset.
    fn source_generation(&self) -> u32 {
        match self {
            Base::Single(s) => s.generation(),
            Base::Merged(m) => m.source_generation(),
        }
    }

    /// Everything currently on disk has been processed.
    pub fn is_complete(&self) -> bool {
        match self {
            Base::Single(s) => s.is_complete(),
            Base::Merged(m) => m.is_complete(),
        }
    }

    /// Will more rows ever arrive?
    pub fn is_live(&self) -> bool {
        match self {
            Base::Single(s) => s.is_live(),
            Base::Merged(m) => m.sources.iter().any(|s| s.is_live()),
        }
    }

    pub fn formats(&self) -> Vec<Format> {
        self.sources().iter().map(|s| s.format()).collect()
    }

    pub fn add_waker(&self, w: Arc<dyn Fn() + Send + Sync>) {
        match self {
            Base::Single(s) => s.add_waker(w),
            Base::Merged(m) => m.add_waker(w),
        }
    }

    /// Fetch base rows `a..b` with their bytes.
    pub fn chunk(&self, a: usize, b: usize) -> Chunk {
        match self {
            Base::Single(s) => {
                // Copy what we need out of the index, then release the lock
                // before touching the file.
                let (a, raws, data) = {
                    let g = s.read();
                    let b = b.min(g.line_count());
                    let a = a.min(b);
                    let mut raws = Vec::with_capacity(b - a);
                    g.raw_spans_into(a, b, &mut raws);
                    (a, raws, g.data_arc())
                };
                let rows = (a..a + raws.len())
                    .map(|i| Row::new(i as u64, 0, 1))
                    .collect();
                let (buf, spans) = load_contiguous(&data, &raws);
                Chunk {
                    bufs: vec![buf],
                    rows,
                    spans,
                    first: a,
                }
            }
            Base::Merged(m) => {
                let rows = m.rows_range(a, b);
                let mut c = self.fetch(&rows);
                c.first = a;
                c
            }
        }
    }

    /// Fetch arbitrary rows (e.g. a view's rows) with their bytes.
    ///
    /// For paged files, rows that are consecutive lines of the same source
    /// are read with one call; scattered rows go through the page cache.
    pub fn fetch(&self, rows: &[Row]) -> Chunk {
        let sources = self.sources();
        // Raw spans and data handles, taken under the locks...
        let (raws, datas) = {
            let guards: Vec<_> = sources.iter().map(|s| s.read()).collect();
            let raws: Vec<Option<(u64, u64)>> = rows
                .iter()
                .map(|r| {
                    guards
                        .get(r.source() as usize)
                        .and_then(|g| g.raw_span(r.line() as usize))
                })
                .collect();
            let datas: Vec<Arc<Data>> = guards.iter().map(|g| g.data_arc()).collect();
            (raws, datas)
        };
        // ...then file reads without holding them.  Rows are bucketed by
        // source in one pass (a merged chunk touches many sources).
        let mut by_source: Vec<Vec<(usize, (u64, u64))>> = vec![Vec::new(); datas.len()];
        for (k, r) in rows.iter().enumerate() {
            if let (Some(bucket), Some(span)) = (by_source.get_mut(r.source() as usize), raws[k]) {
                bucket.push((k, span));
            }
        }
        let mut spans = vec![(0u64, 0u32); rows.len()];
        let mut bufs = Vec::with_capacity(datas.len());
        for (data, mine) in datas.iter().zip(by_source) {
            if mine.is_empty() {
                bufs.push(ChunkBuf::Owned(Vec::new()));
                continue;
            }
            if let Some(slice) = data.as_slice() {
                for &(k, (s, e)) in &mine {
                    spans[k] = trimmed(slice, 0, s, e);
                }
                bufs.push(ChunkBuf::Shared(Arc::clone(data)));
                continue;
            }
            let mut arena: Vec<u8> = Vec::new();
            let mut i = 0;
            while i < mine.len() {
                let (start, mut end) = mine[i].1;
                let mut j = i + 1;
                while j < mine.len() && mine[j].1 .0 == end {
                    end = mine[j].1 .1;
                    j += 1;
                }
                let bytes = data.read(start, end);
                let offset = arena.len() as u64;
                for &(k, (s, e)) in &mine[i..j] {
                    let (rel, len) = trimmed(&bytes, start, s, e);
                    spans[k] = (offset + rel, len);
                }
                arena.extend_from_slice(&bytes);
                i = j;
            }
            bufs.push(ChunkBuf::Owned(arena));
        }
        Chunk {
            bufs,
            rows: rows.to_vec(),
            spans,
            first: 0,
        }
    }

    /// Bytes of a single line.
    pub fn line_bytes(&self, row: Row) -> Option<Vec<u8>> {
        let s = self.source(row.source())?;
        let g = s.read();
        g.line(row.line() as usize).map(|l| l.into_owned())
    }

    /// The time range the sources seem to cover, from the first timestamp
    /// near the start and the last one near the end of each.  Used to size
    /// the timeline before every line has been read; `None` when no source
    /// starts with timestamps.
    fn time_range_hint(&self, default_year: i64) -> Option<(i64, i64)> {
        let sources = self.sources();
        // With hundreds of files, a little of each is enough.
        let tail_len = if sources.len() > 64 { 8 } else { 64 } * 1024;
        let mut range: Option<(i64, i64)> = None;
        for src in sources {
            // Read the way the builder will read it: `"time":1791885731204`
            // is a timestamp by its key only, and a custom format may bring
            // a pattern of its own.
            let fmt = src.format();
            let ts_of = |line: &[u8]| parse_line(line, fmt, default_year).ts;
            let data = src.read().data_arc();
            let one = Base::Single(src);
            let first = [(0, 8), (8, 200)].into_iter().find_map(|(a, b)| {
                let chunk = one.chunk(a, b);
                (0..chunk.len()).find_map(|k| ts_of(chunk.line(k)))
            });
            let Some(first) = first else { continue };
            let len = data.len();
            let tail = data.read(len.saturating_sub(tail_len), len);
            let last = tail
                .split(|&b| b == b'\n')
                .rev()
                .take(200)
                .find_map(ts_of)
                .unwrap_or(first);
            // Some logs are written newest first.
            let (lo, hi) = (first.min(last), first.max(last));
            range = Some(range.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))));
        }
        range
    }
}

/// How a view should be built.
#[derive(Debug, Clone, Default)]
pub struct ViewSpec {
    pub filter: Filter,
    pub collapse: bool,
}

/// Aggregate statistics for a view.
#[derive(Debug, Clone, Default)]
pub struct ViewStats {
    /// Lines kept (before collapsing).
    pub lines: u64,
    pub levels: [u64; Level::COUNT + 1],
    pub ts_min: Option<i64>,
    pub ts_max: Option<i64>,
}

/// Which levels occur in a stretch of view rows.  Lets
/// [`View::find_level`] pass over the stretches that have nothing for it.
#[derive(Debug, Clone, Copy)]
struct LevelSpan {
    /// One past its last row; it starts where the span before it ends.
    end: usize,
    /// Bit `Level::index()` is set for every level seen.
    mask: u8,
}

struct Inner {
    base: Base,
    spec: ViewSpec,
    identity: bool,
    rows: RwLock<Vec<Row>>,
    hist: RwLock<Histogram>,
    stats: RwLock<ViewStats>,
    levels: RwLock<Vec<LevelSpan>>,
    consumed: AtomicU64,
    complete: AtomicBool,
    finished: AtomicBool,
    cancel: AtomicBool,
    generation: AtomicU32,
    wakers: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
    default_year: i64,
    /// Has the builder thread been started?
    started: AtomicBool,
}

/// A background-built, scrollable list of rows.
#[derive(Clone)]
pub struct View(Arc<Inner>);

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("View")
            .field("base", &self.0.base.name())
            .field("rows", &self.len())
            .field("identity", &self.0.identity)
            .finish()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl View {
    /// Start building a view.  Returns immediately; rows stream in.
    pub fn start(base: Base, spec: ViewSpec) -> View {
        let view = View::deferred(base, spec);
        view.resume();
        view
    }

    /// Create a view without building it yet; [`View::resume`] starts it.
    /// Used for tabs nobody has looked at: with hundreds of files open,
    /// building every per-file view up front would scan everything twice.
    pub fn deferred(base: Base, spec: ViewSpec) -> View {
        let identity = spec.filter.is_empty() && !spec.collapse && !base.is_merged();
        let default_year = timestamp::current_year();
        let inner = Arc::new(Inner {
            generation: AtomicU32::new(base.generation()),
            base,
            spec,
            identity,
            rows: RwLock::new(Vec::new()),
            // The builder picks the axis when it has seen some lines.
            hist: RwLock::new(Histogram::new_position(0)),
            stats: RwLock::new(ViewStats::default()),
            levels: RwLock::new(Vec::new()),
            consumed: AtomicU64::new(0),
            complete: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            wakers: Mutex::new(Vec::new()),
            default_year,
            started: AtomicBool::new(false),
        });
        View(inner)
    }

    /// Start building, if not started yet.  Cheap to call repeatedly.
    pub fn resume(&self) {
        if self.0.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let (v, v2) = (self.clone(), self.clone());
        let _ = crate::crash::spawn(
            "hem-view",
            move || builder_main(v),
            move || {
                v2.0.complete.store(true, Ordering::Release);
                v2.wake();
            },
        );
    }

    /// Has building started?
    pub fn is_started(&self) -> bool {
        self.0.started.load(Ordering::Acquire)
    }

    pub fn base(&self) -> &Base {
        &self.0.base
    }

    pub fn spec(&self) -> &ViewSpec {
        &self.0.spec
    }

    pub fn is_identity(&self) -> bool {
        self.0.identity
    }

    pub fn len(&self) -> usize {
        if self.0.identity {
            self.0.base.len()
        } else {
            self.0.rows.read().len()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn row(&self, i: usize) -> Option<Row> {
        if self.0.identity {
            (i < self.0.base.len()).then(|| Row::new(i as u64, 0, 1))
        } else {
            self.0.rows.read().get(i).copied()
        }
    }

    /// Rows `a..b` (clamped).
    pub fn rows(&self, a: usize, b: usize) -> Vec<Row> {
        if self.0.identity {
            let n = self.0.base.len();
            let b = b.min(n);
            (a.min(b)..b).map(|i| Row::new(i as u64, 0, 1)).collect()
        } else {
            let rows = self.0.rows.read();
            let b = b.min(rows.len());
            rows[a.min(b)..b].to_vec()
        }
    }

    /// Fetch rows `a..b` with bytes.
    pub fn chunk(&self, a: usize, b: usize) -> Chunk {
        if self.0.identity {
            self.0.base.chunk(a, b)
        } else {
            let rows = self.rows(a, b);
            let mut c = self.0.base.fetch(&rows);
            c.first = a;
            c
        }
    }

    /// Position of the row showing `line` of `source` (or the row just
    /// after it, if it was filtered out / collapsed).
    pub fn row_for_line(&self, source: SourceId, line: u64) -> usize {
        if self.0.identity {
            return (line as usize).min(self.len().saturating_sub(1));
        }
        let rows = self.0.rows.read();
        if !self.0.base.is_merged() {
            let p = rows.partition_point(|r| r.line() < line);
            // If the line is inside a collapsed run, point at that run.
            if p > 0 {
                let prev = rows[p - 1];
                if prev.line() + prev.count() as u64 > line {
                    return p - 1;
                }
            }
            return p.min(rows.len().saturating_sub(1));
        }
        rows.iter()
            .position(|r| r.source() == source && r.line() >= line)
            .unwrap_or(rows.len().saturating_sub(1))
    }

    /// The timestamp of row `i`: its own, or that of the nearest row above
    /// it that has one (a stack frame happened when its error did).
    pub fn row_timestamp(&self, i: usize) -> Option<i64> {
        let mut end = i + 1;
        for back in ROW_LOOKUP {
            let start = (i + 1).saturating_sub(back);
            let chunk = self.chunk(start, end);
            let found = (0..chunk.len())
                .rev()
                .find_map(|k| self.own_timestamp(&chunk, k));
            if found.is_some() || start == 0 {
                return found;
            }
            end = start;
        }
        None
    }

    /// The timestamp of the first row at or below `i` that has one.
    fn next_timestamp(&self, i: usize) -> Option<i64> {
        let mut start = i;
        for ahead in ROW_LOOKUP {
            let chunk = self.chunk(start, i + ahead);
            let found = (0..chunk.len()).find_map(|k| self.own_timestamp(&chunk, k));
            if found.is_some() || chunk.len() < i + ahead - start {
                return found;
            }
            start = i + ahead;
        }
        None
    }

    fn own_timestamp(&self, chunk: &Chunk, k: usize) -> Option<i64> {
        let fmt = self.format_for(chunk.row(k).source());
        parse_line(chunk.line(k), fmt, self.0.default_year).ts
    }

    /// Where row `i` is on the axis of [`View::histogram`]: its timestamp,
    /// or its place among the lines of the base.
    pub fn timeline_key(&self, i: usize) -> Option<i64> {
        if self.0.hist.read().is_time() {
            return self.row_timestamp(i);
        }
        if !self.0.base.is_merged() {
            return self.row(i).map(|r| r.line() as i64);
        }
        // Merged rows do not know their place in the merge; going by the
        // share of the view above them is close enough.
        let (n, all) = (self.len() as u64, self.0.base.len() as u64);
        (i as u64 * all).checked_div(n).map(|k| k as i64)
    }

    /// The first row at or after a key of the [`View::histogram`] axis (see
    /// [`View::timeline_key`]).
    pub fn row_for_key(&self, key: i64) -> usize {
        if self.0.hist.read().is_time() {
            return self.row_for_timestamp(key);
        }
        let key = key.max(0) as u64;
        if !self.0.base.is_merged() {
            return self.row_for_line(0, key);
        }
        let (n, all) = (self.len() as u64, self.0.base.len() as u64);
        let row = (key * n).checked_div(all).unwrap_or(0);
        row.min(n.saturating_sub(1)) as usize
    }

    /// Find the first row whose (inherited) timestamp is `>= ts`, assuming
    /// rows are roughly chronological.
    pub fn row_for_timestamp(&self, ts: i64) -> usize {
        let n = self.len();
        if n == 0 {
            return 0;
        }
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            // Above the first timestamp only the rows below can tell.
            let at = self.row_timestamp(mid).or_else(|| self.next_timestamp(mid));
            match at {
                Some(t) if t < ts => lo = mid + 1,
                _ => hi = mid,
            }
        }
        lo.min(n - 1)
    }

    /// Current (detected or overridden) format of a source.  Resolved on
    /// every call so detection can settle after the first lines arrive.
    pub fn format_for(&self, source: SourceId) -> Format {
        self.0
            .base
            .source(source)
            .map(|s| s.format())
            .unwrap_or(Format::Plain)
    }

    pub fn default_year(&self) -> i64 {
        self.0.default_year
    }

    pub fn histogram(&self) -> Histogram {
        self.0.hist.read().clone()
    }

    pub fn stats(&self) -> ViewStats {
        self.0.stats.read().clone()
    }

    /// Base rows consumed so far.
    pub fn consumed(&self) -> u64 {
        self.0.consumed.load(Ordering::Acquire)
    }

    /// Fraction of the base processed.
    pub fn progress(&self) -> f64 {
        let total = self.0.base.len() as f64;
        if total == 0.0 {
            return 1.0;
        }
        (self.consumed() as f64 / total).clamp(0.0, 1.0)
    }

    /// True when every base row currently available has been processed.
    pub fn is_complete(&self) -> bool {
        self.0.complete.load(Ordering::Acquire)
    }

    /// True once the builder has exited (finite input fully processed).
    pub fn is_finished(&self) -> bool {
        self.0.finished.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u32 {
        self.0.generation.load(Ordering::Acquire)
    }

    /// Is `generation` still that of the view and of the sources under it?
    ///
    /// A source starts over a moment before its views notice.  Until they
    /// do, a view has the old generation but reads the new content, so
    /// comparing [`View::generation`] alone is not enough.  Whoever can't
    /// take back what it did with some rows asks this after reading them.
    pub fn is_current(&self, generation: u32) -> bool {
        self.generation() == generation && self.0.base.source_generation() == generation
    }

    pub fn cancel(&self) {
        self.0.cancel.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancel.load(Ordering::Acquire)
    }

    pub fn add_waker(&self, w: Arc<dyn Fn() + Send + Sync>) {
        self.0.wakers.lock().push(w);
    }

    fn wake(&self) {
        for w in self.0.wakers.lock().iter() {
            w();
        }
    }

    /// Find the next row at or after `from` (or before, if `!forward`)
    /// whose level is at least `min`.  Passes over stretches the builder
    /// saw no such level in, and reads the lines of the others.
    pub fn find_level(&self, from: usize, min: Level, forward: bool) -> Option<usize> {
        let n = self.len();
        if n == 0 {
            return None;
        }
        let from = from.min(n - 1);
        let step = 4096;
        let mut pos = from;
        let spans = self.0.levels.read().clone();
        let wanted = (min.index()..Level::COUNT).fold(0u8, |m, i| m | 1 << i);
        loop {
            // Rows past the last span have not been looked at yet.
            let s = spans.partition_point(|s| s.end <= pos);
            if let Some(span) = spans.get(s).filter(|span| span.mask & wanted == 0) {
                if forward {
                    pos = span.end;
                    if pos >= n {
                        return None;
                    }
                } else {
                    let start = if s > 0 { spans[s - 1].end } else { 0 };
                    pos = start.checked_sub(1)?;
                }
                continue;
            }
            let (a, b) = if forward {
                (pos, (pos + step).min(n))
            } else {
                (pos.saturating_sub(step - 1), pos + 1)
            };
            if a >= b {
                return None;
            }
            let chunk = self.chunk(a, b);
            let indices: Box<dyn Iterator<Item = usize>> = if forward {
                Box::new(0..chunk.len())
            } else {
                Box::new((0..chunk.len()).rev())
            };
            for k in indices {
                let fmt = self.format_for(chunk.row(k).source());
                let m = parse_line(chunk.line(k), fmt, self.0.default_year);
                if m.level.map(|l| l >= min).unwrap_or(false) {
                    return Some(a + k);
                }
            }
            if forward {
                if b >= n {
                    return None;
                }
                pos = b;
            } else {
                if a == 0 {
                    return None;
                }
                pos = a - 1;
            }
            if self.is_cancelled() {
                return None;
            }
        }
    }
}

fn initial_histogram(base: &Base, default_year: i64) -> Histogram {
    match base.time_range_hint(default_year) {
        Some((first, last)) if last > first => Histogram::new_time(first, last),
        Some((first, _)) => Histogram::new_time(first, first + 60_000),
        None => Histogram::new_position(base.len() as u64),
    }
}

struct ChunkOut {
    rows: Vec<Row>,
    /// `(level slot, key)` per kept line, in order.
    marks: Vec<(u8, i64)>,
    first_key: u64,
    last_key: u64,
    ts_min: Option<i64>,
    ts_max: Option<i64>,
    saw_ts: bool,
    /// What the chunk assumed its lines inherit from before it (only for
    /// values that change the result), to be checked against [`Carry`].
    assumed: Vec<Assumed>,
    /// Per source in the chunk: its last own level and timestamp.
    last_own: Vec<(SourceId, Option<Level>, Option<i64>)>,
}

/// The level and timestamp a source's lines inherit at some point: those
/// of its last line that had one.  Tracked per source, so that in a merged
/// view a stack frame from one file never takes the level of another
/// file's line just above it.
#[derive(Debug, Clone, Default)]
struct Carry(Vec<(Option<Level>, Option<i64>)>);

impl Carry {
    fn get(&self, source: SourceId) -> (Option<Level>, Option<i64>) {
        self.0.get(source as usize).copied().unwrap_or_default()
    }

    /// Does the chunk's assumption about what came before hold?
    fn agrees(&self, assumed: &[Assumed]) -> bool {
        assumed.iter().all(|a| {
            let (level, ts) = self.get(a.source);
            a.level.is_none_or(|l| l == level) && a.ts.is_none_or(|t| t == ts)
        })
    }

    fn advance(&mut self, last_own: &[(SourceId, Option<Level>, Option<i64>)]) {
        for &(source, level, ts) in last_own {
            let i = source as usize;
            if self.0.len() <= i {
                self.0.resize(i + 1, (None, None));
            }
            if level.is_some() {
                self.0[i].0 = level;
            }
            if ts.is_some() {
                self.0[i].1 = ts;
            }
        }
    }
}

/// One source's lines within a chunk (see `process_chunk`).
#[derive(Debug, Clone, Copy, Default)]
struct SourceState {
    /// A line of this source was seen in the chunk.
    seen: bool,
    /// What its next line without a level / timestamp inherits.
    level: Option<Level>,
    ts: Option<i64>,
    /// One of its lines in the chunk had its own level / timestamp.
    own_level: bool,
    own_ts: bool,
}

/// A chunk's assumption about one source's inherited values: `Some` for
/// each value its first lines used.
#[derive(Debug, Clone, Copy)]
struct Assumed {
    source: SourceId,
    level: Option<Option<Level>>,
    ts: Option<Option<i64>>,
}

/// The rows just before a chunk, read (and parsed) only when one of its
/// lines needs to inherit something.
struct Lookback<'a> {
    v: &'a Inner,
    a: usize,
    formats: &'a [Format],
    /// Parsed `(source, level, ts)` of rows `a - len .. a`, nearest first.
    rows: Vec<(SourceId, Option<Level>, Option<i64>)>,
    stage: usize,
}

impl Lookback<'_> {
    /// The level and timestamp source `source` carries into the chunk, as
    /// far as the lookback can tell (`None` if it is too far back).
    fn find(&mut self, source: SourceId) -> (Option<Level>, Option<i64>) {
        let (mut level, mut ts) = (None, None);
        let mut k = 0;
        loop {
            while k < self.rows.len() {
                let (s, l, t) = self.rows[k];
                if s == source {
                    level = level.or(l);
                    ts = ts.or(t);
                    if level.is_some() && ts.is_some() {
                        return (level, ts);
                    }
                }
                k += 1;
            }
            if !self.extend() {
                return (level, ts);
            }
        }
    }

    /// Read the next, longer stretch of rows before the chunk.
    fn extend(&mut self) -> bool {
        let have = self.rows.len();
        let Some(&want) = CARRY_LOOKBACK.get(self.stage) else {
            return false;
        };
        self.stage += 1;
        let want = want.min(self.a);
        if want <= have {
            return want > have;
        }
        let back = self.v.base.chunk(self.a - want, self.a - have);
        for k in (0..back.len()).rev() {
            let source = back.row(k).source();
            let fmt = self
                .formats
                .get(source as usize)
                .copied()
                .unwrap_or_default();
            let m = parse_line(back.line(k), fmt, self.v.default_year);
            self.rows.push((source, m.level, m.ts));
        }
        true
    }
}

/// Per-chunk work: filter + collapse + metadata for the histogram.
///
/// Lines without a level or timestamp inherit those of the previous line of
/// the same source that had one.  For the first such lines of a chunk that
/// is found before it: from `carry` when the caller knows it, otherwise by
/// a bounded look back, recorded in [`ChunkOut::assumed`] so the builder can
/// check it and redo the chunk if it was wrong.
fn process_chunk(
    v: &Inner,
    a: usize,
    b: usize,
    time_axis: bool,
    carry: Option<&Carry>,
) -> ChunkOut {
    let chunk = v.base.chunk(a, b);
    let formats = v.base.formats();
    let filter = &v.spec.filter;
    let collapse = v.spec.collapse;
    let mut out = ChunkOut {
        rows: Vec::with_capacity(if filter.is_empty() { chunk.len() } else { 64 }),
        marks: Vec::with_capacity(chunk.len()),
        first_key: 0,
        last_key: 0,
        ts_min: None,
        ts_max: None,
        saw_ts: false,
        assumed: Vec::new(),
        last_own: Vec::new(),
    };
    // Inherited values only change the result when the filter looks at
    // levels / times, or (timestamps) when the histogram is on a time axis.
    let level_matters = filter.min_level.is_some();
    let ts_matters = time_axis || filter.since.is_some() || filter.until.is_some();
    let mut lookback = Lookback {
        v,
        a,
        formats: &formats,
        rows: Vec::new(),
        stage: 0,
    };
    // Per source; single-file views only ever use slot 0.
    let mut state = vec![SourceState::default(); formats.len().max(1)];
    let mut prev_key: Option<u64> = None;
    for i in 0..chunk.len() {
        let line = chunk.line(i);
        let row = chunk.row(i);
        let source = row.source();
        let fmt = formats.get(source as usize).copied().unwrap_or_default();
        let meta = parse_line(line, fmt, v.default_year);
        let si = source as usize;
        if si >= state.len() {
            state.resize(si + 1, SourceState::default());
        }
        let st = &mut state[si];
        if !st.seen {
            // First line of this source in the chunk: find what it inherits.
            st.seen = true;
            let need_level = meta.level.is_none() && level_matters;
            let need_ts = meta.ts.is_none() && ts_matters;
            if a > 0 && (need_level || need_ts) {
                let (level, ts) = match carry {
                    Some(c) => c.get(source),
                    None => lookback.find(source),
                };
                st.level = level;
                st.ts = ts;
                out.assumed.push(Assumed {
                    source,
                    level: need_level.then_some(level),
                    ts: need_ts.then_some(ts),
                });
            }
        }
        if meta.level.is_some() {
            st.level = meta.level;
            st.own_level = true;
        }
        if meta.ts.is_some() {
            st.ts = meta.ts;
            st.own_ts = true;
        }
        let (carry_level, carry_ts) = (st.level, st.ts);
        let effective = LineMeta {
            level: carry_level,
            ts: carry_ts,
            ..meta
        };
        if !filter.matches(line, &effective, fmt) {
            continue;
        }
        let slot = meta.level.map(|l| l.index()).unwrap_or(Level::COUNT) as u8;
        let key = if time_axis {
            carry_ts.unwrap_or(i64::MIN)
        } else {
            (a + i) as i64
        };
        out.marks.push((slot, key));
        if let Some(t) = meta.ts {
            out.saw_ts = true;
            out.ts_min = Some(out.ts_min.map_or(t, |m: i64| m.min(t)));
            out.ts_max = Some(out.ts_max.map_or(t, |m: i64| m.max(t)));
        }
        if collapse {
            let k = repeat_key(line, meta.level);
            if prev_key == Some(k) {
                if let Some(last) = out.rows.last_mut() {
                    if last.count() < MAX_COUNT {
                        *last = last.with_count(last.count() + 1);
                        continue;
                    }
                }
            }
            if out.rows.is_empty() {
                out.first_key = k;
            }
            prev_key = Some(k);
            out.last_key = k;
        }
        out.rows.push(row.with_count(1));
    }
    for (si, st) in state.iter().enumerate() {
        if st.own_level || st.own_ts {
            out.last_own.push((
                si as SourceId,
                st.level.filter(|_| st.own_level),
                st.ts.filter(|_| st.own_ts),
            ));
        }
    }
    out
}

fn builder_main(view: View) {
    let v = &view.0;
    let (tx, rx) = mpsc::channel::<()>();
    {
        let tx = tx.clone();
        v.base.add_waker(Arc::new(move || {
            let _ = tx.send(());
        }));
    }
    let threads = crate::par::worker_threads();
    // What the view was created for: its file may have been replaced since,
    // while its tab was waiting to be shown.
    let mut seen_gen = v.generation.load(Ordering::Acquire);
    let mut consumed: usize = 0;
    // What lines inherit at row `consumed`; carried over between batches.
    let mut carry = Carry::default();
    let mut last_key: Option<u64> = None;
    let mut last_wake = Instant::now();

    loop {
        if v.cancel.load(Ordering::Acquire) {
            break;
        }
        let gen = v.base.generation();
        if gen != seen_gen {
            seen_gen = gen;
            consumed = 0;
            carry = Carry::default();
            last_key = None;
            v.rows.write().clear();
            v.hist.write().clear();
            v.levels.write().clear();
            *v.stats.write() = ViewStats::default();
            v.consumed.store(0, Ordering::Release);
            v.generation.store(gen, Ordering::Release);
            view.wake();
        }
        // Read "complete" before the length: the base appends rows before
        // it flags completion, so this order can never mark the view
        // complete while rows that arrived in between are unprocessed.
        let base_done = v.base.is_complete();
        let avail = v.base.len();
        if v.base.generation() != gen {
            // Reset since the check above: these are lines of the new
            // content, not more of the old.
            continue;
        }
        if avail > consumed {
            v.complete.store(false, Ordering::Release);
            // Pick the axis from the first lines there are: a view is often
            // started before its source has any, and a rotated file starts
            // over at another time.
            if consumed == 0 {
                *v.hist.write() = initial_histogram(&v.base, v.default_year);
            }
            let time_axis = v.hist.read().is_time();
            let start = consumed;
            let n_chunks = (avail - start).div_ceil(CHUNK_ROWS);
            let collapse = v.spec.collapse;
            crate::par::ordered_scan(
                n_chunks,
                threads,
                &v.cancel,
                |i| {
                    let a = start + i * CHUNK_ROWS;
                    let b = (a + CHUNK_ROWS).min(avail);
                    process_chunk(v, a, b, time_axis, None)
                },
                |i, out: ChunkOut| {
                    let a = start + i * CHUNK_ROWS;
                    let b = (a + CHUNK_ROWS).min(avail);
                    // The chunk guessed what its first lines inherit (by
                    // looking back a little); the chunks before it say what
                    // they really inherit.  Redo it when the guess was wrong
                    // (a long stack trace across the chunk start, say).
                    let out = if carry.agrees(&out.assumed) {
                        out
                    } else {
                        process_chunk(v, a, b, time_axis, Some(&carry))
                    };
                    if v.base.generation() != gen {
                        // Reset while it was read; start over.
                        return false;
                    }
                    carry.advance(&out.last_own);
                    if !v.identity {
                        let mut rows = v.rows.write();
                        let mut incoming = out.rows;
                        if collapse
                            && !incoming.is_empty()
                            && last_key.is_some()
                            && last_key == Some(out.first_key)
                        {
                            if let Some(last) = rows.last_mut() {
                                let add = incoming[0].count();
                                if last.count() + add <= MAX_COUNT {
                                    *last = last.with_count(last.count() + add);
                                    incoming.remove(0);
                                }
                            }
                        }
                        if collapse && !incoming.is_empty() {
                            last_key = Some(out.last_key);
                        } else if collapse && incoming.is_empty() && !out.marks.is_empty() {
                            // merged entirely into previous row; key unchanged
                        }
                        rows.extend_from_slice(&incoming);
                    }
                    {
                        let end = if v.identity { b } else { v.rows.read().len() };
                        let mask = out.marks.iter().fold(0u8, |m, (slot, _)| m | 1 << slot);
                        let mut levels = v.levels.write();
                        let n = levels.len();
                        let start = if n > 1 { levels[n - 2].end } else { 0 };
                        match levels.last_mut() {
                            // Following a file adds a few rows at a time.
                            Some(last) if end - start <= CHUNK_ROWS => {
                                last.end = end;
                                last.mask |= mask;
                            }
                            _ => levels.push(LevelSpan { end, mask }),
                        }
                    }
                    {
                        let mut hist = v.hist.write();
                        for (slot, key) in &out.marks {
                            let level = Level::from_index(*slot as usize);
                            let key = if time_axis && *key == i64::MIN {
                                match hist.axis {
                                    crate::timeline::Axis::Time { start, .. } => start,
                                    _ => 0,
                                }
                            } else {
                                *key
                            };
                            hist.add(key, level);
                        }
                    }
                    {
                        let mut st = v.stats.write();
                        st.lines += out.marks.len() as u64;
                        for (slot, _) in &out.marks {
                            st.levels[*slot as usize] += 1;
                        }
                        if let Some(t) = out.ts_min {
                            st.ts_min = Some(st.ts_min.map_or(t, |m| m.min(t)));
                        }
                        if let Some(t) = out.ts_max {
                            st.ts_max = Some(st.ts_max.map_or(t, |m| m.max(t)));
                        }
                    }
                    consumed = b;
                    v.consumed.store(b as u64, Ordering::Release);
                    if last_wake.elapsed() > Duration::from_millis(40) {
                        view.wake();
                        last_wake = Instant::now();
                    }
                    !v.cancel.load(Ordering::Relaxed)
                },
            );
            if v.cancel.load(Ordering::Acquire) {
                break;
            }
            view.wake();
            continue;
        }
        if base_done {
            v.complete.store(true, Ordering::Release);
            view.wake();
            if !v.base.is_live() {
                break;
            }
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        while rx.try_recv().is_ok() {}
    }
    v.finished.store(true, Ordering::Release);
    view.wake();
}

/// Wait (with timeout) until the view has finished building.  For tests
/// and plain mode.
pub fn wait_complete(view: &View, timeout: Duration) -> bool {
    let start = Instant::now();
    while !(view.is_finished() || (view.is_complete() && view.base().is_complete())) {
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::FilterSpec;

    fn mem(text: &str) -> Base {
        Base::Single(Source::from_bytes("t", text.as_bytes().to_vec()))
    }

    fn built(base: Base, spec: ViewSpec) -> View {
        let v = View::start(base, spec);
        assert!(wait_complete(&v, Duration::from_secs(5)));
        v
    }

    #[test]
    fn row_packing() {
        let r = Row::new(68_000_000_000, 4095, 70_000);
        assert_eq!(r.line(), 68_000_000_000);
        assert_eq!(r.source(), 4095);
        assert_eq!(r.count(), 0xFFFF);
        assert_eq!(r.with_count(3).count(), 3);
        let r = Row::new(Row::LINE_MASK, 300, 1);
        assert_eq!((r.line(), r.source(), r.count()), (Row::LINE_MASK, 300, 1));
    }

    #[test]
    fn identity_view() {
        let v = built(mem("a\nb\nc\n"), ViewSpec::default());
        assert!(v.is_identity());
        assert_eq!(v.len(), 3);
        assert_eq!(v.row(1), Some(Row::new(1, 0, 1)));
        let st = v.stats();
        assert_eq!(st.lines, 3);
    }

    #[test]
    fn filtered_view_and_level_inheritance() {
        let text = "2026-10-13 10:00:00 INFO start\n\
                    2026-10-13 10:00:01 ERROR boom\n\
                    \tat Foo.bar(Foo.java:1)\n\
                    2026-10-13 10:00:02 INFO ok\n\
                    2026-10-13 10:00:03 WARN hmm\n";
        let spec = ViewSpec {
            filter: Filter::from_spec(&FilterSpec {
                level: Some(Level::Warn),
                ..Default::default()
            })
            .unwrap(),
            collapse: false,
        };
        let v = built(mem(text), spec);
        let lines: Vec<u64> = v.rows(0, 10).iter().map(|r| r.line()).collect();
        assert_eq!(lines, vec![1, 2, 4], "stack trace line inherits ERROR");
        assert_eq!(v.row_for_line(0, 3), 2);
        assert_eq!(v.row_for_line(0, 2), 1);
        let h = v.histogram();
        assert!(h.is_time());
        assert_eq!(h.total, 3);
        assert_eq!(v.stats().levels[Level::Error.index()], 1);
        assert_eq!(v.stats().levels[crate::timeline::NO_LEVEL], 1);
    }

    fn level_spec(level: Level) -> ViewSpec {
        ViewSpec {
            filter: Filter::from_spec(&FilterSpec {
                level: Some(level),
                ..Default::default()
            })
            .unwrap(),
            collapse: false,
        }
    }

    #[test]
    fn long_traces_inherit_across_chunks() {
        // An ERROR just before a chunk boundary, then more stack frames than
        // the short look back covers (inheritance used to stop after 64).
        // The frames end in a chunk of their own, and a lone level-less
        // block far from any level exercises the redo too.
        let mut text = String::new();
        for i in 0..CHUNK_ROWS - 3 {
            text.push_str(&format!("2026-10-13 10:00:00 INFO line {i}\n"));
        }
        text.push_str("2026-10-13 10:00:01 ERROR boom\n");
        for i in 0..CHUNK_ROWS + 5_000 {
            text.push_str(&format!("\tat Frame{i}(X.java:1)\n"));
        }
        text.push_str("2026-10-13 10:00:02 INFO after\n");
        let v = built(mem(&text), level_spec(Level::Error));
        assert_eq!(v.len(), 1 + CHUNK_ROWS + 5_000);
        let last = v.row(v.len() - 1).unwrap().line();
        assert_eq!(last as usize, CHUNK_ROWS - 3 + CHUNK_ROWS + 5_000);
    }

    #[test]
    fn merged_sources_inherit_from_their_own_lines() {
        // b.log's lines have no level: they must not take a.log's ERROR.
        let a = Source::from_bytes(
            "a.log",
            b"2026-10-13T10:00:00Z ERROR db lost\n\tat Db.connect\n".to_vec(),
        );
        let b = Source::from_bytes(
            "b.log",
            b"2026-10-13T10:00:01Z just a message\n2026-10-13T10:00:02Z another\n".to_vec(),
        );
        let merged = crate::merge::Merged::start(vec![a, b]);
        let v = built(Base::Merged(merged), level_spec(Level::Error));
        let rows: Vec<(SourceId, u64)> = v
            .rows(0, 10)
            .iter()
            .map(|r| (r.source(), r.line()))
            .collect();
        assert_eq!(rows, vec![(0, 0), (0, 1)]);
    }

    #[test]
    fn collapsed_view() {
        let mut text = String::new();
        text.push_str("INFO start\n");
        for i in 0..500 {
            text.push_str(&format!("ERROR connection reset by peer (attempt {i})\n"));
        }
        text.push_str("INFO end\n");
        let v = built(
            mem(&text),
            ViewSpec {
                filter: Filter::default(),
                collapse: true,
            },
        );
        let rows = v.rows(0, 10);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].count(), 500);
        assert_eq!(rows[1].line(), 1);
        assert_eq!(rows[2].line(), 501);
        assert_eq!(v.row_for_line(0, 250), 1);
        assert_eq!(v.stats().lines, 502);
    }

    #[test]
    fn collapse_across_chunk_boundary() {
        let n = CHUNK_ROWS * 2 + 10;
        let mut text = String::new();
        for i in 0..n {
            text.push_str(&format!("same line {i}\n"));
        }
        let v = built(
            mem(&text),
            ViewSpec {
                filter: Filter::default(),
                collapse: true,
            },
        );
        let rows = v.rows(0, 10);
        // 65546 lines collapse into ceil(n / 65535) rows.
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].count() as usize + rows[1].count() as usize, n);
    }

    #[test]
    fn find_level_and_timestamp_lookup() {
        let mut text = String::new();
        for i in 0..5000 {
            let lvl = if i == 4321 { "ERROR" } else { "INFO" };
            text.push_str(&format!(
                "2026-10-13 10:{:02}:{:02} {lvl} line {i}\n",
                (i / 60) % 60,
                i % 60
            ));
        }
        let v = built(mem(&text), ViewSpec::default());
        assert_eq!(v.find_level(0, Level::Error, true), Some(4321));
        assert_eq!(v.find_level(4999, Level::Error, false), Some(4321));
        assert_eq!(v.find_level(4322, Level::Error, true), None);
        let ts = timestamp::civil_to_ms(2026, 10, 13, 10, 10, 0, 0);
        assert_eq!(v.row_for_timestamp(ts), 600);
    }

    #[test]
    fn view_follows_growth() {
        let src = Source::from_bytes("m", b"a\nb\n".to_vec());
        let v = View::start(
            Base::Single(src.clone()),
            ViewSpec {
                filter: Filter::from_spec(&FilterSpec {
                    include: vec!["b".into()],
                    ..Default::default()
                })
                .unwrap(),
                collapse: false,
            },
        );
        assert!(wait_complete(&v, Duration::from_secs(5)));
        assert_eq!(v.len(), 1);
        src.append_bytes(b"bb\nc\n");
        let start = Instant::now();
        while v.len() < 2 && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(v.len(), 2);
        v.cancel();
    }

    fn cells(v: &View, n: usize) -> Vec<u32> {
        v.histogram()
            .resample(n)
            .iter()
            .map(|c| c.iter().sum())
            .collect()
    }

    #[test]
    fn epoch_times_in_fields_give_a_time_axis() {
        // pino writes `"time":1791885731204`; a bare number is only a
        // timestamp by its key, so the axis has to look at the format.
        let json: String = (0..50)
            .map(|i| {
                format!(
                    "{{\"level\":30,\"time\":{},\"msg\":\"x\"}}\n",
                    1_791_885_731_204i64 + i * 1000
                )
            })
            .collect();
        assert!(built(mem(&json), ViewSpec::default()).histogram().is_time());
        let logfmt: String = (0..50)
            .map(|i| format!("level=info ts={} msg=x\n", 1_791_885_731 + i))
            .collect();
        assert!(built(mem(&logfmt), ViewSpec::default())
            .histogram()
            .is_time());
    }

    #[test]
    fn the_axis_is_chosen_once_there_are_lines() {
        // hem starts a view right after opening the file, usually before
        // the first line has been indexed.
        let src = Source::from_bytes("t", Vec::new());
        let v = View::start(Base::Single(src.clone()), ViewSpec::default());
        std::thread::sleep(Duration::from_millis(50));
        src.append_bytes(b"2026-10-13 10:00:00 INFO a\n2026-10-13 11:00:00 INFO b\n");
        let start = Instant::now();
        while v.stats().lines < 2 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        let h = v.histogram();
        assert!(h.is_time(), "{:?}", h.axis);
        assert_eq!(h.total, 2);
    }

    #[test]
    fn merged_timeline_spans_all_sources() {
        let day = |d: u32| -> Vec<u8> {
            (0..24)
                .map(|h| format!("2026-10-{d:02} {h:02}:00:00 INFO x\n"))
                .collect::<String>()
                .into_bytes()
        };
        // Newest file first, as in `hem app.log app.log.1 app.log.2 -m`.
        let sources = [12, 11, 10]
            .map(|d| Source::from_bytes(format!("{d}.log"), day(d)))
            .to_vec();
        let merged = crate::merge::Merged::start(sources);
        let v = built(Base::Merged(merged), ViewSpec::default());
        let c = cells(&v, 6);
        assert_eq!(c.iter().sum::<u32>(), 72);
        assert!(c.iter().all(|&n| (8..=16).contains(&n)), "{c:?}");
    }

    #[test]
    fn the_axis_starts_over_after_a_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        let hours = |d: u32| -> String {
            (0..24)
                .map(|h| format!("2026-10-{d:02} {h:02}:00:00 INFO a longer line\n"))
                .collect()
        };
        std::fs::write(&path, hours(1)).unwrap();
        let opts = crate::source::SourceOptions {
            poll_interval: Duration::from_millis(20),
            ..Default::default()
        };
        let src = Source::open(&path, opts).unwrap();
        let v = built(Base::Single(src.clone()), ViewSpec::default());
        let gen = v.generation();
        std::fs::write(&path, "").unwrap();
        src.poke();
        let start = Instant::now();
        while v.generation() == gen {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::write(&path, hours(20)).unwrap();
        src.poke();
        while v.stats().lines < 24 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(v.histogram().is_time());
        // Not everything in the last cell, 19 days after the old start.
        let c = cells(&v, 4);
        assert!(c.iter().all(|&n| n > 0), "{c:?}");
        src.stop();
    }

    #[test]
    fn go_to_time_works_inside_a_long_trace() {
        let mut text = String::new();
        for m in 0..10 {
            text.push_str(&format!("2026-10-13 10:{m:02}:00 INFO tick\n"));
        }
        for i in 0..1000 {
            text.push_str(&format!("\tat Frame{i}(X.java:1)\n"));
        }
        for m in 10..20 {
            text.push_str(&format!("2026-10-13 10:{m:02}:00 INFO tick\n"));
        }
        let v = built(mem(&text), ViewSpec::default());
        let at = |m: u32| timestamp::civil_to_ms(2026, 10, 13, 10, m, 0, 0);
        assert_eq!(v.row_for_timestamp(at(15)), 10 + 1000 + 5);
        assert_eq!(v.row_for_timestamp(at(4)), 4);
        // Lines above the first timestamp do not stop the search either.
        let text = format!("{}{text}", "banner\n".repeat(5000));
        let v = built(mem(&text), ViewSpec::default());
        assert_eq!(v.row_for_timestamp(at(15)), 5000 + 10 + 1000 + 5);
    }

    #[test]
    fn next_and_previous_error_skip_quiet_stretches() {
        // Errors in the first, third and last chunk of a big view.
        let n = CHUNK_ROWS * 5 + 100;
        let errors = [5, CHUNK_ROWS * 2 + 7, CHUNK_ROWS * 2 + 9, n - 1];
        let mut text = String::new();
        for i in 0..n {
            let level = if errors.contains(&i) { "ERROR" } else { "INFO" };
            text.push_str(&format!("{level} line {i}\n"));
        }
        let collapsed = ViewSpec {
            collapse: true,
            ..Default::default()
        };
        for spec in [ViewSpec::default(), collapsed] {
            let v = built(mem(&text), spec);
            assert!(v.0.levels.read().len() > 1 || !v.is_identity());
            let mut found = Vec::new();
            let mut from = 0;
            while let Some(r) = v.find_level(from, Level::Error, true) {
                found.push(v.row(r).unwrap().line() as usize);
                from = r + 1;
                if from >= v.len() {
                    break;
                }
            }
            // Two errors with only numbers changed in between still are two
            // rows: the INFO line between them separates them.
            assert_eq!(found, errors, "forward");
            let mut found = Vec::new();
            let mut from = Some(v.len() - 1);
            while let Some(r) = from.and_then(|f| v.find_level(f, Level::Error, false)) {
                found.push(v.row(r).unwrap().line() as usize);
                from = r.checked_sub(1);
            }
            found.reverse();
            assert_eq!(found, errors, "backward");
            assert_eq!(v.find_level(0, Level::Fatal, true), None);
            assert_eq!(v.find_level(v.len() - 1, Level::Fatal, false), None);
        }
    }

    #[test]
    fn errors_that_arrive_later_are_found() {
        let src = Source::from_bytes("t", b"INFO a\nINFO b\n".to_vec());
        let v = built(Base::Single(src.clone()), ViewSpec::default());
        assert_eq!(v.find_level(0, Level::Error, true), None);
        src.append_bytes(b"ERROR c\n");
        // Whether or not the builder has got to it yet.
        assert_eq!(v.find_level(0, Level::Error, true), Some(2));
        let start = Instant::now();
        while v.stats().lines < 3 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(v.find_level(0, Level::Error, true), Some(2));
    }

    #[test]
    fn timeline_keys_lead_back_to_their_rows() {
        // No timestamps: the axis is the position in the file, also when
        // the view shows only some of its lines.
        let text: String = (0..1000)
            .map(|i| format!("{} {i}\n", if i >= 900 { "ERROR" } else { "INFO" }))
            .collect();
        let v = built(mem(&text), level_spec(Level::Error));
        assert_eq!(v.len(), 100);
        assert!(!v.histogram().is_time());
        assert_eq!(v.timeline_key(0), Some(900));
        assert_eq!(v.row_for_key(950), 50);
        assert_eq!(v.row_for_key(100), 0);
        // With timestamps it is the time, inherited by stack frames.
        let frames: String = (0..300).map(|i| format!("\tat F{i}\n")).collect();
        let text = format!("2026-10-13 10:00:00 ERROR a\n{frames}2026-10-13 10:05:00 INFO b\n");
        let v = built(mem(&text), ViewSpec::default());
        let at = |m: u32| timestamp::civil_to_ms(2026, 10, 13, 10, m, 0, 0);
        assert_eq!(v.timeline_key(250), Some(at(0)));
        assert_eq!(v.timeline_key(301), Some(at(5)));
        assert_eq!(v.row_for_key(at(5)), 301);
    }
}
