//! Application state and input handling.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use hem_core::cluster::{Clusters, Template};
use hem_core::collapse::repeat_key;
use hem_core::filter::{FieldPredicate, Filter, FilterSpec, Matcher, TemplateMatch};
use hem_core::format::Format;
use hem_core::merge::Merged;
use hem_core::parse::{parse_line, LineMeta, MetaCache};
use hem_core::search::Search;
use hem_core::source::{Notice as SourceNotice, SourceOptions};
use hem_core::timestamp::{self, TsDisplay};
use hem_core::view::{Base, Row, SourceId, View, ViewSpec};
use hem_core::{Level, Source};

use crate::clipboard::{Clipboard, CopyOutcome};
use crate::config::Config;
use crate::keymap::{Action, Key, KeyMap};
use crate::modal::{
    FilterEditorState, Input, Modal, PromptKind, SettingItem, TemplateSort, TemplatesState,
};
use crate::session::{self, LineRef, Session, TabState};
use crate::theme::{Depth, Theme};
use crate::RunOptions;

/// Maximum lines expanded inline for a collapsed run.
pub const MAX_EXPAND: usize = 500;
/// Columns moved by one sideways scroll.
pub const HSCROLL_STEP: usize = 8;
/// With "confirm before quitting" on, the second quit press must come
/// within this long of the first.
const QUIT_CONFIRM_WINDOW: Duration = Duration::from_secs(2);

/// Something clickable, recorded during render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hit {
    Tab(usize),
    Chip(usize),
    ClearChips,
    Row(usize),
    /// A line in the pinned strip (index into `Tab::pins`).
    Pin(usize),
    Minimap {
        cell: usize,
        cells: usize,
    },
    Track {
        cell: usize,
        cells: usize,
    },
    Scrollbar,
    Action(Action),
    ModalItem(usize),
    ModalClose,
    /// Anywhere inside a modal's box that is not an item: swallows the
    /// click so it reaches neither the widgets underneath nor "outside".
    ModalBody,
    TemplateRow(usize),
    TemplateHeader(usize),
    Prompt,
}

/// A filter chip in the filter bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chip {
    Include(usize),
    Exclude(usize),
    Level,
    Time,
    Field(usize),
    Template,
    Search,
    Highlight,
}

/// Transient status-bar notice.
#[derive(Debug, Clone)]
pub struct Notice {
    pub text: String,
    pub until: Instant,
    pub warning: bool,
}

/// One open source (or the merged stream).
pub struct Tab {
    pub name: String,
    pub base: Base,
    pub view: View,
    pub filter: Filter,
    pub collapse: bool,
    pub top: usize,
    pub cursor: usize,
    pub hscroll: usize,
    /// Furthest useful sideways scroll for the rows drawn in the last
    /// frame (set by the renderer).
    pub hscroll_max: usize,
    pub follow: bool,
    pub wrap: bool,
    pub columns: bool,
    pub search: Option<Search>,
    pub search_text: String,
    pub current_match: Option<usize>,
    /// Jump to the first match after the cursor once the search has found
    /// it (set when a search is submitted, cleared by any other input).
    pub search_jump: bool,
    /// Pinned lines as `(source, line)`, in the order they were pinned.
    pub pins: Vec<(SourceId, u64)>,
    /// Where each pin sits in the current view (parallel to `pins`).
    pub pin_pos: Vec<PinPos>,
    /// Merged views: rows already scanned for unresolved pins.
    pin_scan: usize,
    pub highlight: Option<Matcher>,
    pub clusters: Option<Clusters>,
    pub templates: TemplatesState,
    pub expanded: HashSet<usize>,
    pub meta: MetaCache,
    /// Rows drawn in the last frame: (row index, y, height).
    pub last_visible: Vec<(usize, u16, u16)>,
    pub last_height: usize,
    pub last_len: usize,
    pub member_cache: HashMap<usize, Vec<Row>>,
    pub pending_anchor: Option<(SourceId, u64)>,
    /// Where the cursor was before the view became empty.  An empty view
    /// has no row to anchor on, so the next rebuild falls back to this.
    parked_anchor: Option<(SourceId, u64)>,
    pub view_gen: u32,
    /// Generation of each source when pins were last checked against it.
    source_gens: Vec<u32>,
    /// Field-column layout; `None` until computed for the current view.
    pub col_layout: Option<ColumnLayout>,
    col_sampled_len: usize,
}

/// Where a pinned line sits in the current view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinPos {
    /// Not located yet (the view is still being built).
    Unknown,
    Row(usize),
    /// Filtered out of the current view.
    Hidden,
}

/// Field-column layout, sampled once per view so columns stay put while
/// scrolling.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnLayout {
    pub keys: Vec<String>,
    /// Display width per key.  The message column (always last) has width
    /// 0: it is not padded and the remaining fields follow it.
    pub widths: Vec<usize>,
    /// Width of the leading repeat-count column (0 when not collapsing).
    pub count_w: usize,
}

impl ColumnLayout {
    /// Index of the field shown in column `key`.  Timestamp, level and
    /// message keys stand in for each other, so merged sources that name
    /// them differently (`time` / `ts`, `msg` / `message`) share a column.
    pub fn field_for(fields: &[hem_core::fields::Field], key: &str) -> Option<usize> {
        fields.iter().position(|(k, _)| k == key).or_else(|| {
            let group = alias_group(key)?;
            fields.iter().position(|(k, _)| group.contains(&k.as_str()))
        })
    }
}

/// The alias group a column key belongs to, if any.
fn alias_group(key: &str) -> Option<&'static [&'static str]> {
    [&TIME_KEYS[..], &LEVEL_KEYS[..], &MESSAGE_KEYS[..]]
        .into_iter()
        .find(|g| g.contains(&key))
}

/// Columns at most, before the remaining fields are shown inline.
const MAX_COLUMNS: usize = 10;
/// Column width cap; longer values are truncated with an ellipsis.
const MAX_COLUMN_WIDTH: usize = 32;
/// Keys treated as the free-text message and placed last.
const MESSAGE_KEYS: [&str; 5] = ["msg", "message", "@message", "event", "log"];
/// Keys placed first, in this order of preference.
const TIME_KEYS: [&str; 5] = ["time", "ts", "timestamp", "@timestamp", "datetime"];
const LEVEL_KEYS: [&str; 5] = ["level", "lvl", "severity", "loglevel", "log.level"];
/// How far above a collapsed run to look for the level its lines inherit.
const INHERIT_LOOKBACK: usize = 4096;
/// Rows scanned per tick when locating pins in a merged view.
const PIN_SCAN_BUDGET: usize = 2_000_000;

impl std::fmt::Debug for Tab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tab").field("name", &self.name).finish()
    }
}

impl Tab {
    fn new(
        name: String,
        base: Base,
        filter: Filter,
        collapse: bool,
        follow: bool,
        wrap: bool,
        columns: bool,
    ) -> Tab {
        // Built when the tab is first shown (`App::tick` resumes the
        // active tab's view).
        let view = View::deferred(
            base.clone(),
            ViewSpec {
                filter: filter.clone(),
                collapse,
            },
        );
        let view_gen = view.generation();
        let source_gens = base.sources().iter().map(|s| s.generation()).collect();
        Tab {
            name,
            source_gens,
            base,
            view,
            filter,
            collapse,
            top: 0,
            cursor: 0,
            hscroll: 0,
            // No limit until a frame has measured the lines.
            hscroll_max: usize::MAX,
            follow,
            wrap,
            columns,
            search: None,
            search_text: String::new(),
            current_match: None,
            search_jump: false,
            pins: Vec::new(),
            pin_pos: Vec::new(),
            pin_scan: 0,
            highlight: None,
            clusters: None,
            templates: TemplatesState::default(),
            expanded: HashSet::new(),
            meta: MetaCache::default(),
            last_visible: Vec::new(),
            last_height: 20,
            last_len: 0,
            member_cache: HashMap::new(),
            pending_anchor: None,
            parked_anchor: None,
            view_gen,
            col_layout: None,
            col_sampled_len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.view.len()
    }

    pub fn is_empty(&self) -> bool {
        self.view.is_empty()
    }

    pub fn format_for(&self, source: SourceId) -> Format {
        self.view.format_for(source)
    }

    pub fn is_pinned(&self, row: Row) -> bool {
        self.pins.contains(&(row.source(), row.line()))
    }

    /// Pin or unpin a row.  Returns true when it is now pinned.
    pub fn toggle_pin(&mut self, row: Row) -> bool {
        let key = (row.source(), row.line());
        let pinned = if let Some(i) = self.pins.iter().position(|p| *p == key) {
            self.pins.remove(i);
            false
        } else {
            self.pins.push(key);
            true
        };
        self.invalidate_pins();
        pinned
    }

    /// Drop the pins of sources that started over (truncated, rotated or
    /// rewritten): those line numbers now belong to other lines.  Returns
    /// how many were dropped.
    fn drop_stale_pins(&mut self) -> usize {
        let gens: Vec<u32> = self.base.sources().iter().map(|s| s.generation()).collect();
        let before = self.pins.len();
        let old = &self.source_gens;
        self.pins
            .retain(|&(src, _)| gens.get(src as usize) == old.get(src as usize));
        self.source_gens = gens;
        self.invalidate_pins();
        before - self.pins.len()
    }

    /// Forget where pins are; they are located again on the next tick.
    pub fn invalidate_pins(&mut self) {
        self.pin_pos = vec![PinPos::Unknown; self.pins.len()];
        self.pin_scan = 0;
    }

    /// Locate pinned lines in the view.  Single-source views binary-search;
    /// merged views (ordered by time, not line) scan the rows incrementally
    /// with bounded work per call.  Returns true when anything changed.
    pub fn resolve_pins(&mut self) -> bool {
        if self.pin_pos.len() != self.pins.len() {
            self.invalidate_pins();
        }
        if !self.pin_pos.contains(&PinPos::Unknown) {
            return false;
        }
        let n = self.len();
        let complete = self.view.is_complete() && self.base.is_complete();
        let covers = |r: Row, src: SourceId, line: u64| {
            r.source() == src && r.line() <= line && line < r.line() + r.count().max(1) as u64
        };
        let before = self.pin_pos.clone();
        if !self.base.is_merged() {
            for (i, &(src, line)) in self.pins.iter().enumerate() {
                if self.pin_pos[i] != PinPos::Unknown {
                    continue;
                }
                if n == 0 {
                    // Nothing to look up in.  Once the view is known to be
                    // empty, every pin is filtered out.
                    if complete {
                        self.pin_pos[i] = PinPos::Hidden;
                    }
                    continue;
                }
                let p = self.view.row_for_line(src, line);
                if self.view.row(p).is_some_and(|r| covers(r, src, line)) {
                    self.pin_pos[i] = PinPos::Row(p);
                } else if complete {
                    self.pin_pos[i] = PinPos::Hidden;
                }
            }
        } else {
            let stop = (self.pin_scan + PIN_SCAN_BUDGET).min(n);
            let mut a = self.pin_scan;
            while a < stop {
                let b = (a + 65_536).min(stop);
                for (k, r) in self.view.rows(a, b).into_iter().enumerate() {
                    for (i, &(src, line)) in self.pins.iter().enumerate() {
                        if self.pin_pos[i] == PinPos::Unknown && covers(r, src, line) {
                            self.pin_pos[i] = PinPos::Row(a + k);
                        }
                    }
                }
                a = b;
            }
            self.pin_scan = a;
            if complete && a >= n {
                for p in &mut self.pin_pos {
                    if *p == PinPos::Unknown {
                        *p = PinPos::Hidden;
                    }
                }
            }
        }
        self.pin_pos != before
    }

    /// Pin indices in view order: located pins by row, then the rest by
    /// source and line.
    pub fn pins_in_order(&self) -> Vec<(usize, PinPos)> {
        let mut v: Vec<(usize, PinPos)> = (0..self.pins.len())
            .map(|i| (i, self.pin_pos.get(i).copied().unwrap_or(PinPos::Unknown)))
            .collect();
        v.sort_by_key(|(i, p)| match p {
            PinPos::Row(r) => (0, *r as u64, 0),
            _ => (1, self.pins[*i].0 as u64, self.pins[*i].1),
        });
        v
    }

    /// The field-column layout for this view, sampling it if needed.
    pub fn ensure_columns(&mut self) -> &ColumnLayout {
        let n = self.len();
        let stale = match &self.col_layout {
            None => true,
            // Nothing structured seen yet: try again as rows arrive.
            Some(l) => l.keys.is_empty() && n != self.col_sampled_len,
        };
        if stale {
            self.col_layout = Some(self.compute_columns());
            self.col_sampled_len = n;
        }
        self.col_layout.get_or_insert_with(ColumnLayout::default)
    }

    /// Pick columns from a sample of rows near the current position and
    /// spread over the view: keys present in at least a fifth of the
    /// structured lines, in their usual order, the message key last; each
    /// column as wide as 90 % of its values.
    fn compute_columns(&self) -> ColumnLayout {
        let n = self.len();
        let mut samples: Vec<(Format, Vec<u8>)> = Vec::new();
        if n > 0 {
            let a = self.top.min(n - 1);
            let b = (a + 200).min(n);
            let chunk = self.view.chunk(a, b);
            for k in 0..chunk.len() {
                samples.push((
                    self.format_for(chunk.row(k).source()),
                    chunk.line(k).to_vec(),
                ));
            }
            if n > b - a {
                for i in 0..200 {
                    if let Some(row) = self.view.row(i * n / 200) {
                        samples.push((self.format_for(row.source()), self.line_bytes(row)));
                    }
                }
            }
        }
        struct Stat {
            count: usize,
            pos: f64,
            widths: Vec<usize>,
        }
        let mut stats: HashMap<String, Stat> = HashMap::new();
        let mut structured = 0usize;
        for (fmt, line) in &samples {
            if !fmt.has_fields() {
                continue;
            }
            let fields = hem_core::fields::extract(line, *fmt);
            if fields.is_empty() {
                continue;
            }
            structured += 1;
            let len = fields.len() as f64;
            for (i, (k, v)) in fields.into_iter().enumerate() {
                let s = stats.entry(k).or_insert(Stat {
                    count: 0,
                    pos: 0.0,
                    widths: Vec::new(),
                });
                s.count += 1;
                s.pos += i as f64 / len;
                s.widths
                    .push(unicode_width::UnicodeWidthStr::width(v.as_str()));
            }
        }
        if structured == 0 {
            return ColumnLayout::default();
        }
        // Fold aliases into the most common member of each group.
        for group in [&TIME_KEYS[..], &LEVEL_KEYS[..], &MESSAGE_KEYS[..]] {
            let mut present: Vec<String> = group
                .iter()
                .filter(|k| stats.contains_key(**k))
                .map(|k| k.to_string())
                .collect();
            if present.len() < 2 {
                continue;
            }
            present.sort_by_key(|k| std::cmp::Reverse(stats[k].count));
            let primary = present.remove(0);
            for k in present {
                if let Some(s) = stats.remove(&k) {
                    let p = stats.get_mut(&primary).expect("primary present");
                    p.count += s.count;
                    p.pos += s.pos;
                    p.widths.extend(s.widths);
                }
            }
        }
        let mut keys: Vec<(String, f64)> = stats
            .iter()
            .filter(|(_, s)| s.count * 5 >= structured)
            .map(|(k, s)| (k.clone(), s.pos / s.count as f64))
            .collect();
        // Timestamp first, then level, then the rest in their usual order
        // (JSON objects come back with sorted keys, so this matters).
        let rank = |k: &str| {
            if TIME_KEYS.contains(&k) {
                0
            } else if LEVEL_KEYS.contains(&k) {
                1
            } else {
                2
            }
        };
        keys.sort_by(|a, b| {
            rank(&a.0)
                .cmp(&rank(&b.0))
                .then(a.1.total_cmp(&b.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        let mut keys: Vec<String> = keys.into_iter().map(|(k, _)| k).collect();
        let msg = MESSAGE_KEYS
            .iter()
            .find_map(|m| keys.iter().position(|k| k == m));
        let msg_key = msg.map(|i| keys.remove(i));
        keys.truncate(MAX_COLUMNS - usize::from(msg_key.is_some()));
        let mut widths: Vec<usize> = keys
            .iter()
            .map(|k| {
                let mut w = stats[k].widths.clone();
                w.sort_unstable();
                let p90 = w[(w.len() * 9 / 10).min(w.len() - 1)];
                p90.max(unicode_width::UnicodeWidthStr::width(k.as_str()))
                    .clamp(1, MAX_COLUMN_WIDTH)
            })
            .collect();
        if let Some(m) = msg_key {
            keys.push(m);
            widths.push(0);
        }
        ColumnLayout {
            keys,
            widths,
            count_w: if self.collapse { 7 } else { 0 },
        }
    }

    pub fn line_bytes(&self, row: Row) -> Vec<u8> {
        self.base.line_bytes(row).unwrap_or_default()
    }

    pub fn meta_for(&self, row: Row, line: &[u8]) -> LineMeta {
        let gen = self.view.generation();
        let key = ((row.source() as u64) << 48) | row.line();
        self.meta.get_or_parse(
            gen,
            key,
            line,
            self.format_for(row.source()),
            self.view.default_year(),
        )
    }

    /// Member lines of a collapsed run (bounded).
    pub fn members(&mut self, row_idx: usize) -> Vec<Row> {
        if let Some(m) = self.member_cache.get(&row_idx) {
            return m.clone();
        }
        let Some(row) = self.view.row(row_idx) else {
            return Vec::new();
        };
        let want = row.count() as usize;
        let mut out = vec![row.with_count(1)];
        if want <= 1 {
            return out;
        }
        if let Some(src) = self.base.source(row.source()) {
            let g = src.read();
            let fmt = self.format_for(row.source());
            let year = self.view.default_year();
            let rep = g
                .line(row.line() as usize)
                .map(|l| l.into_owned())
                .unwrap_or_default();
            let own = parse_line(&rep, fmt, year);
            let key = repeat_key(&rep, own.level);
            // The filter sees each line with the level and time it inherits
            // (see `hem_core::view`), so follow those along from the row on.
            let (mut level, mut ts) = (own.level, own.ts);
            let f = &self.filter;
            if f.min_level.is_some() || f.since.is_some() || f.until.is_some() {
                for i in (0..row.line() as usize).rev().take(INHERIT_LOOKBACK) {
                    if level.is_some() && ts.is_some() {
                        break;
                    }
                    let Some(line) = g.line(i) else { break };
                    let m = parse_line(&line, fmt, year);
                    level = level.or(m.level);
                    ts = ts.or(m.ts);
                }
            }
            let mut l = row.line() as usize + 1;
            let mut scanned = 0usize;
            let n = g.line_count();
            while out.len() < want.min(MAX_EXPAND) && l < n && scanned < 200_000 {
                if let Some(line) = g.line(l) {
                    let line: &[u8] = &line;
                    let meta = parse_line(line, fmt, year);
                    level = meta.level.or(level);
                    ts = meta.ts.or(ts);
                    let effective = LineMeta { level, ts, ..meta };
                    if self.filter.matches(line, &effective, fmt) {
                        if repeat_key(line, meta.level) == key {
                            out.push(Row::new(l as u64, row.source(), 1));
                        } else if !self.base.is_merged() {
                            // Consecutive (in filtered order) means the run ended.
                            break;
                        }
                    }
                }
                l += 1;
                scanned += 1;
            }
        }
        if self.member_cache.len() > 256 {
            self.member_cache.clear();
        }
        self.member_cache.insert(row_idx, out.clone());
        out
    }

    /// Sparkline heights (0..=8) for a collapsed run: where in time (or
    /// position) its repeats occurred.
    pub fn sparkline(&mut self, row_idx: usize, cells: usize) -> Vec<u8> {
        let members = self.members(row_idx);
        if members.len() < 2 || cells == 0 {
            return Vec::new();
        }
        let fmt = self.format_for(members[0].source());
        let year = self.view.default_year();
        let mut keys: Vec<i64> = Vec::with_capacity(members.len());
        if let Some(src) = self.base.source(members[0].source()) {
            let g = src.read();
            for m in &members {
                let line = g.line(m.line() as usize).unwrap_or_default();
                if let Some(ts) = parse_line(&line, fmt, year).ts {
                    keys.push(ts);
                }
            }
        }
        if keys.len() < 2 || keys.iter().all(|k| *k == keys[0]) {
            return Vec::new();
        }
        let (min, max) = (
            keys.iter().copied().min().unwrap_or(0),
            keys.iter().copied().max().unwrap_or(0),
        );
        let mut buckets = vec![0u32; cells];
        for k in &keys {
            let i = if max > min {
                (((k - min) as u128 * cells as u128) / (max - min + 1) as u128) as usize
            } else {
                0
            };
            buckets[i.min(cells - 1)] += 1;
        }
        let peak = buckets.iter().copied().max().unwrap_or(1).max(1);
        buckets
            .iter()
            .map(|b| {
                if *b == 0 {
                    0
                } else {
                    (1 + (*b as u64 * 7) / peak as u64) as u8
                }
            })
            .collect()
    }
}

/// Top-level application state.
pub struct App {
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub config: Config,
    pub config_path: Option<PathBuf>,
    pub theme: Theme,
    pub keymap: KeyMap,
    pub modal: Option<Modal>,
    pub templates_mode: bool,
    pub notices: VecDeque<Notice>,
    pub quit: bool,
    pub ascii: bool,
    pub mouse: bool,
    pub minimap: bool,
    pub ts_display: TsDisplay,
    pub hits: Vec<(Rect, Hit)>,
    pub chips: Vec<Chip>,
    pub clipboard: Clipboard,
    pub debug: Option<std::fs::File>,
    pub size: (u16, u16),
    dirty: Arc<AtomicBool>,
    osc52: Option<String>,
    minimap_drag: bool,
    last_progress: String,
    cluster_cap: usize,
    pub palette_items: Vec<PaletteItem>,
    pub wake: Arc<dyn Fn() + Send + Sync>,
    /// Named session saved on quit (every quit also saves `session::LAST`).
    pub session_name: Option<String>,
    /// When quit was last pressed, with "confirm before quitting" on.
    quit_armed: Option<Instant>,
    /// A background failure (`hem_core::crash`) was shown.
    crash_reported: bool,
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("tabs", &self.tabs.len())
            .finish()
    }
}

/// An entry in the command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteItem {
    Action(Action),
    Preset(String),
    Theme(String),
    MergeAll,
    Tab(usize),
}

impl PaletteItem {
    pub fn label(&self, app: &App) -> String {
        match self {
            PaletteItem::Action(a) => a.label().to_string(),
            PaletteItem::Preset(p) => format!("Preset: {p}"),
            PaletteItem::Theme(t) => format!("Theme: {t}"),
            PaletteItem::MergeAll => "Merge all sources by timestamp".into(),
            PaletteItem::Tab(i) => format!(
                "Switch to: {}",
                app.tabs.get(*i).map(|t| t.name.as_str()).unwrap_or("?")
            ),
        }
    }
}

impl App {
    pub fn new(opts: RunOptions) -> Result<App> {
        let depth = Depth::detect();
        let theme_name = opts
            .theme
            .clone()
            .or_else(|| opts.config.theme.clone())
            .unwrap_or_else(|| "dark".into());
        let mut theme = Theme::by_name(&theme_name).unwrap_or_else(Theme::dark);
        let bad = theme.apply_overrides(&opts.config.colors);
        theme = theme.adapt(depth);
        let mut keymap = KeyMap::default();
        let key_errors = keymap.apply_overrides(&opts.config.keys);

        let defaults = &opts.config.defaults;
        let collapse = opts.collapse.unwrap_or(defaults.collapse);
        let follow = opts.follow || defaults.follow;
        let filter = Filter::from_spec(&opts.initial_filter)?;
        let dirty = Arc::new(AtomicBool::new(true));
        let wake: Arc<dyn Fn() + Send + Sync> = {
            let d = Arc::clone(&dirty);
            Arc::new(move || d.store(true, Ordering::Release))
        };

        let mut tabs = Vec::new();
        for src in &opts.sources {
            src.add_waker(Arc::clone(&wake));
            let tab = Tab::new(
                src.name().to_string(),
                Base::Single(src.clone()),
                filter.clone(),
                collapse,
                follow,
                defaults.wrap,
                defaults.columns,
            );
            tab.view.add_waker(Arc::clone(&wake));
            tabs.push(tab);
        }
        let mut app = App {
            tabs,
            active: 0,
            config: opts.config.clone(),
            config_path: opts.config_path.clone(),
            theme,
            keymap,
            modal: None,
            templates_mode: false,
            notices: VecDeque::new(),
            crash_reported: false,
            quit: false,
            ascii: opts.ascii || defaults.ascii,
            mouse: opts.mouse && defaults.mouse,
            minimap: defaults.minimap,
            ts_display: defaults.timestamp,
            hits: Vec::new(),
            chips: Vec::new(),
            clipboard: Clipboard::new(),
            debug: None,
            size: (80, 24),
            dirty,
            osc52: None,
            minimap_drag: false,
            last_progress: String::new(),
            cluster_cap: if defaults.cluster_cap == 0 {
                usize::MAX / 2
            } else {
                defaults.cluster_cap
            },
            palette_items: Vec::new(),
            wake,
            session_name: opts.session_name.clone(),
            quit_armed: None,
        };
        if opts.merge && opts.sources.len() > 1 {
            app.add_merged_tab(opts.sources.clone(), filter.clone(), collapse, follow);
            app.active = app.tabs.len() - 1;
        }
        for b in bad {
            app.notice_warn(format!("config: unknown colour {b}"));
        }
        for e in key_errors {
            app.notice_warn(format!("config: {e}"));
        }
        if app.tabs.is_empty() {
            anyhow::bail!("no sources");
        }
        if let Some(s) = &opts.session {
            // Filters or --follow given on the command line beat saved ones.
            app.apply_session(s, !opts.initial_filter.is_empty(), opts.follow);
        }
        app.tab().view.resume();
        Ok(app)
    }

    // --- Sessions -------------------------------------------------------

    /// Session key of a tab: its file's absolute path, or `merged`.
    fn tab_key(t: &Tab) -> Option<String> {
        if t.base.is_merged() {
            Some(session::MERGED.to_string())
        } else {
            t.base.sources()[0].path().map(session::absolute)
        }
    }

    /// Restore saved tab state onto the open tabs.  Tabs are matched by
    /// file path; pins and positions in files that changed since the save
    /// are dropped.
    pub fn apply_session(&mut self, s: &Session, keep_filters: bool, follow: bool) {
        let changed: HashSet<String> = s.changed_files().into_iter().collect();
        let mut dropped = 0usize;
        let wake = Arc::clone(&self.wake);
        let mut errors = Vec::new();
        for t in &mut self.tabs {
            let Some(key) = Self::tab_key(t) else {
                continue;
            };
            let Some(st) = s.tab(&key) else {
                continue;
            };
            // Source ids by path for this tab's base.
            let ids: HashMap<String, SourceId> = t
                .base
                .sources()
                .iter()
                .enumerate()
                .filter_map(|(i, src)| Some((session::absolute(src.path()?), i as SourceId)))
                .collect();
            let resolve = |r: &LineRef| -> Option<(SourceId, u64)> {
                if changed.contains(&r.file) {
                    return None;
                }
                ids.get(&r.file).map(|&id| (id, r.line))
            };
            if !keep_filters {
                match Filter::from_spec(&st.filter) {
                    Ok(mut f) => {
                        f.template = st.template();
                        t.filter = f;
                    }
                    Err(e) => errors.push(format!("{}: {e}", t.name)),
                }
            }
            t.collapse = st.collapse;
            t.wrap = st.wrap;
            t.columns = st.columns;
            t.follow = st.follow || follow;
            t.view.cancel();
            t.view = View::deferred(
                t.base.clone(),
                ViewSpec {
                    filter: t.filter.clone(),
                    collapse: t.collapse,
                },
            );
            t.view.add_waker(Arc::clone(&wake));
            t.view_gen = t.view.generation();
            // Searches start when the tab is first shown (see `tick`).
            t.search_text = st.search.clone();
            t.highlight = (!st.highlight.is_empty())
                .then(|| Matcher::new(&st.highlight, true).ok())
                .flatten();
            t.pins = st.pins.iter().filter_map(resolve).collect();
            dropped += st.pins.len() - t.pins.len();
            t.invalidate_pins();
            if !t.follow {
                t.pending_anchor = st.cursor.as_ref().and_then(resolve);
            }
        }
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| Self::tab_key(t).as_deref() == Some(s.active.as_str()))
        {
            self.active = i;
        }
        for e in errors {
            self.notice_warn(format!("session: {e}"));
        }
        if dropped > 0 {
            self.notice_warn(format!(
                "session: {dropped} pin(s) dropped; their file changed since it was saved"
            ));
        }
    }

    /// The current state as a session.  Tabs that were never shown and
    /// carry nothing worth keeping are left out.
    pub fn session_snapshot(&self) -> Session {
        let mut s = Session {
            merge: self.tabs.iter().any(|t| t.base.is_merged()),
            active: Self::tab_key(self.tab()).unwrap_or_default(),
            name: self
                .session_name
                .clone()
                .filter(|n| n != session::LAST)
                .unwrap_or_default(),
            timezone: hem_core::zone::current(),
            ..Default::default()
        };
        let mut seen = HashSet::new();
        for t in &self.tabs {
            for src in t.base.sources() {
                if let Some(p) = src.path() {
                    let a = session::absolute(p);
                    if seen.insert(a.clone()) {
                        s.files.push(session::FileEntry::new(&a));
                    }
                }
            }
        }
        for t in &self.tabs {
            let Some(key) = Self::tab_key(t) else {
                continue;
            };
            let worth = t.view.is_started()
                || !t.filter.is_empty()
                || !t.pins.is_empty()
                || !t.search_text.is_empty()
                || t.highlight.is_some()
                || t.pending_anchor.is_some();
            if !worth {
                continue;
            }
            let path_of = |id: SourceId| -> Option<String> {
                t.base
                    .sources()
                    .get(id as usize)
                    .and_then(|src| src.path())
                    .map(session::absolute)
            };
            let line_ref = |(id, line): (SourceId, u64)| -> Option<LineRef> {
                path_of(id).map(|file| LineRef { file, line })
            };
            let mut spec = t.filter.spec.clone();
            // Relative times ("15m") are saved as the instant they meant.
            spec.since = t.filter.since.map(timestamp::format_instant);
            spec.until = t.filter.until.map(timestamp::format_instant);
            let cursor = t
                .pending_anchor
                .or_else(|| t.view.row(t.cursor).map(|r| (r.source(), r.line())))
                .or(t.parked_anchor);
            let mut st = TabState {
                key,
                filter: spec,
                collapse: t.collapse,
                wrap: t.wrap,
                columns: t.columns,
                follow: t.follow,
                search: t.search_text.clone(),
                highlight: t
                    .highlight
                    .as_ref()
                    .map(|m| m.text.clone())
                    .unwrap_or_default(),
                cursor: cursor.and_then(line_ref),
                pins: t.pins.iter().copied().filter_map(line_ref).collect(),
                ..Default::default()
            };
            st.set_template(t.filter.template.as_ref());
            s.tabs.push(st);
        }
        s
    }

    /// Save under `name` (and remember it as this session's name).
    pub fn save_session_as(&mut self, name: &str) {
        let prev = self.session_name.replace(name.to_string());
        let snap = self.session_snapshot();
        let result = if snap.files.is_empty() {
            Err(anyhow::anyhow!(
                "nothing to save: sessions need files (not stdin)"
            ))
        } else {
            session::save(name, &snap)
        };
        match result {
            Ok(_) => self.notice(format!("session saved · reopen with: hem --session {name}")),
            Err(e) => {
                self.session_name = prev;
                self.notice_warn(format!("{e:#}"));
            }
        }
    }

    /// Save on quit: the named session if there is one, and always
    /// `session::LAST` (for `hem --resume`).  Returns the named session's
    /// name when it was saved.
    pub fn save_session_on_exit(&self) -> Result<Option<String>> {
        let snap = self.session_snapshot();
        if snap.files.is_empty() {
            return Ok(None);
        }
        session::save(session::LAST, &snap)?;
        match &self.session_name {
            Some(n) if n != session::LAST => {
                session::save(n, &snap)?;
                Ok(Some(n.clone()))
            }
            _ => Ok(None),
        }
    }

    // --- Accessors ------------------------------------------------------

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active.min(self.tabs.len() - 1)]
    }

    pub fn tab_mut(&mut self) -> &mut Tab {
        let i = self.active.min(self.tabs.len() - 1);
        &mut self.tabs[i]
    }

    pub fn take_dirty(&mut self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    pub fn take_osc52(&mut self) -> Option<String> {
        self.osc52.take()
    }

    pub fn animating(&self) -> bool {
        false
    }

    /// Any background work still running?
    pub fn busy(&self) -> bool {
        let t = self.tab();
        let src_busy = t.base.sources().iter().any(|s| !s.is_complete());
        src_busy
            || !t.view.is_complete()
            || t.search.as_ref().map(|s| !s.is_complete()).unwrap_or(false)
            || t.clusters
                .as_ref()
                .map(|c| !c.is_complete())
                .unwrap_or(false)
            || t.pending_anchor.is_some()
            || (t.base.is_merged() && t.pin_pos.contains(&PinPos::Unknown) && t.pin_scan < t.len())
    }

    pub fn log_debug(&mut self, msg: &str) {
        if let Some(f) = self.debug.as_mut() {
            let _ = writeln!(
                f,
                "{} {msg}",
                jiff::ZonedDateTime::now().strftime("%H:%M:%S%.3f")
            );
        }
    }

    // --- Notices ---------------------------------------------------------

    pub fn notice(&mut self, text: impl Into<String>) {
        self.push_notice(text.into(), false);
    }

    pub fn notice_warn(&mut self, text: impl Into<String>) {
        self.push_notice(text.into(), true);
    }

    fn push_notice(&mut self, text: String, warning: bool) {
        self.log_debug(&format!("notice: {text}"));
        self.notices.push_back(Notice {
            text,
            until: Instant::now() + Duration::from_secs(4),
            warning,
        });
        while self.notices.len() > 3 {
            self.notices.pop_front();
        }
        self.mark_dirty();
    }

    // --- Periodic update ---------------------------------------------------

    pub fn tick(&mut self) {
        self.resolve_search_jump();
        if !self.crash_reported {
            if let Some(msg) = hem_core::crash::failure() {
                self.crash_reported = true;
                self.log_debug(&format!("background failure: {msg}"));
                self.notices.push_back(Notice {
                    text: format!("internal error, results may be incomplete: {msg}"),
                    until: Instant::now() + Duration::from_secs(60),
                    warning: true,
                });
                self.mark_dirty();
            }
        }
        self.tab().view.resume();
        // A search restored from a session starts when its tab is shown.
        if self.tab().search.is_none() && !self.tab().search_text.is_empty() {
            let pat = self.tab().search_text.clone();
            self.start_search(&pat);
            if self.tab().search.is_none() {
                self.tab_mut().search_text.clear();
            }
        }
        let now = Instant::now();
        let before = self.notices.len();
        self.notices.retain(|n| n.until > now);
        if self.notices.len() != before {
            self.mark_dirty();
        }
        // Source notices.
        let mut msgs = Vec::new();
        for t in &self.tabs {
            for s in t.base.sources() {
                for n in s.take_notices() {
                    msgs.push(match n {
                        SourceNotice::Truncated => {
                            (format!("{}: file truncated, re-indexed", s.name()), true)
                        }
                        SourceNotice::Rotated => {
                            (format!("{}: file rotated, re-opened", s.name()), true)
                        }
                        SourceNotice::Removed => (
                            format!("{}: file removed (still showing last contents)", s.name()),
                            true,
                        ),
                        SourceNotice::Error(e) => (format!("{}: {e}", s.name()), true),
                    });
                }
            }
        }
        for (m, w) in msgs {
            self.push_notice(m, w);
        }
        // View generation changes (rotation) reset positions.
        let mut unpinned = Vec::new();
        for t in &mut self.tabs {
            let g = t.view.generation();
            if g != t.view_gen {
                t.view_gen = g;
                t.top = 0;
                t.cursor = 0;
                t.parked_anchor = None;
                t.expanded.clear();
                t.member_cache.clear();
                t.meta.clear();
                match t.drop_stale_pins() {
                    0 => {}
                    n => unpinned.push(format!("{}: {n} pin(s) removed with the old file", t.name)),
                }
                t.col_layout = None;
            }
            // Pending anchor after a view rebuild.
            if let Some((src, line)) = t.pending_anchor {
                let n = t.len();
                if n > 0 {
                    let pos = t.view.row_for_line(src, line);
                    if t.view.is_complete() || pos + 1 < n {
                        t.cursor = pos.min(n - 1);
                        t.top = t.cursor.saturating_sub(t.last_height / 3);
                        t.pending_anchor = None;
                        t.parked_anchor = None;
                    }
                } else if t.view.is_complete() && t.base.is_complete() {
                    // Nothing matches: remember the place for the next
                    // rebuild, which has no row to take it from.
                    t.parked_anchor = t.pending_anchor.take();
                }
            }
            // A view that ended up shorter than the cursor position (no
            // anchor to restore) must not leave the cursor past its end.
            let n = t.len();
            if n > 0 && t.cursor >= n && t.pending_anchor.is_none() && t.view.is_complete() {
                t.cursor = n - 1;
                t.top = n.saturating_sub(t.last_height.max(1));
            }
            // Follow.
            let n = t.len();
            if t.follow && n != t.last_len {
                t.cursor = n.saturating_sub(1);
                t.top = n.saturating_sub(t.last_height.max(1));
            }
            if n != t.last_len {
                t.last_len = n;
            }
        }
        for m in unpinned {
            self.notice_warn(m);
        }
        if self.tab_mut().resolve_pins() {
            self.mark_dirty();
        }
        // Progress text changes should redraw.
        let p = self.progress_text();
        if p != self.last_progress {
            self.last_progress = p;
            self.mark_dirty();
        }
    }

    /// Short indexing / search progress summary for the status bar.
    pub fn progress_text(&self) -> String {
        let t = self.tab();
        let mut parts = Vec::new();
        for s in t.base.sources() {
            if !s.is_complete() {
                parts.push(format!(
                    "indexing {} {:.0}%",
                    s.name(),
                    s.progress() * 100.0
                ));
            }
        }
        if !t.view.is_complete() && t.base.is_complete() {
            parts.push(format!("filtering {:.0}%", t.view.progress() * 100.0));
        }
        if let Some(s) = &t.search {
            if !s.is_complete() {
                parts.push(format!("searching {:.0}%", s.progress() * 100.0));
            }
        }
        if let Some(c) = &t.clusters {
            if !c.is_complete() {
                parts.push(format!("clustering {:.0}%", c.progress() * 100.0));
            }
        }
        parts.join(" · ")
    }

    // --- Tabs & sources -----------------------------------------------------

    fn add_merged_tab(
        &mut self,
        sources: Vec<Source>,
        filter: Filter,
        collapse: bool,
        follow: bool,
    ) {
        let merged = Merged::start(sources);
        merged.add_waker(Arc::clone(&self.wake));
        let tab = Tab::new(
            "merged".into(),
            Base::Merged(merged),
            filter,
            collapse,
            follow,
            self.config.defaults.wrap,
            self.config.defaults.columns,
        );
        tab.view.add_waker(Arc::clone(&self.wake));
        self.tabs.push(tab);
    }

    pub fn open_path(&mut self, path: &str) {
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        let opts = SourceOptions {
            follow: true,
            ..Default::default()
        };
        match Source::open(path, opts) {
            Ok(src) => {
                src.add_waker(Arc::clone(&self.wake));
                let t = self.tab();
                let (filter, collapse, follow, wrap, columns) =
                    (t.filter.clone(), t.collapse, t.follow, t.wrap, t.columns);
                let tab = Tab::new(
                    src.name().to_string(),
                    Base::Single(src),
                    filter,
                    collapse,
                    follow,
                    wrap,
                    columns,
                );
                tab.view.add_waker(Arc::clone(&self.wake));
                self.tabs.push(tab);
                self.active = self.tabs.len() - 1;
                self.notice(format!("opened {path}"));
            }
            Err(e) => self.notice_warn(e.to_string()),
        }
    }

    pub fn merge_all(&mut self) {
        let sources: Vec<Source> = self
            .tabs
            .iter()
            .filter(|t| !t.base.is_merged())
            .flat_map(|t| t.base.sources())
            .collect();
        if sources.len() < 2 {
            self.notice_warn("need at least two sources to merge");
            return;
        }
        if let Some(i) = self.tabs.iter().position(|t| t.base.is_merged()) {
            self.active = i;
            return;
        }
        let t = self.tab();
        let (filter, collapse, follow) = (t.filter.clone(), t.collapse, t.follow);
        self.add_merged_tab(sources, filter, collapse, follow);
        self.active = self.tabs.len() - 1;
    }

    pub fn close_tab(&mut self, i: usize) {
        if self.tabs.len() <= 1 {
            self.quit = true;
            return;
        }
        if i < self.tabs.len() {
            let t = self.tabs.remove(i);
            t.view.cancel();
            if let Some(s) = &t.search {
                s.cancel();
            }
            if let Some(c) = &t.clusters {
                c.cancel();
            }
            if let Base::Merged(m) = &t.base {
                m.cancel();
            }
            // Tabs after the closed one moved down by one: keep pointing
            // at the same tab.
            if i < self.active {
                self.active -= 1;
            }
            if self.active >= self.tabs.len() {
                self.active = self.tabs.len() - 1;
            }
        }
    }

    // --- View rebuilding ---------------------------------------------------

    /// Rebuild the active tab's view after a filter / collapse change.
    pub fn rebuild_view(&mut self) {
        let wake = Arc::clone(&self.wake);
        let t = self.tab_mut();
        // An anchor still waiting from the previous rebuild is where the
        // cursor belongs (the cursor itself has not been placed yet).  An
        // empty view has no row at all, so fall back to the place it held
        // before it became empty.
        let anchor = t
            .pending_anchor
            .or_else(|| t.view.row(t.cursor).map(|r| (r.source(), r.line())))
            .or(t.parked_anchor);
        t.view.cancel();
        if let Some(s) = t.search.take() {
            s.cancel();
        }
        t.view = View::start(
            t.base.clone(),
            ViewSpec {
                filter: t.filter.clone(),
                collapse: t.collapse,
            },
        );
        t.view.add_waker(wake);
        t.view_gen = t.view.generation();
        t.expanded.clear();
        t.member_cache.clear();
        t.invalidate_pins();
        t.col_layout = None;
        t.current_match = None;
        t.last_len = 0;
        t.pending_anchor = anchor;
        if !t.search_text.is_empty() {
            let pat = t.search_text.clone();
            self.start_search(&pat);
        }
        self.mark_dirty();
    }

    pub fn start_search(&mut self, pattern: &str) {
        let wake = Arc::clone(&self.wake);
        let t = self.tab_mut();
        if let Some(s) = t.search.take() {
            s.cancel();
        }
        t.current_match = None;
        t.search_jump = false;
        if pattern.is_empty() {
            t.search_text.clear();
            return;
        }
        match Matcher::new(pattern, false) {
            Ok(m) => {
                t.search_text = pattern.to_string();
                let s = Search::start(t.view.clone(), m);
                s.add_waker(wake);
                t.search = Some(s);
            }
            Err(e) => {
                let msg = e.to_string();
                self.notice_warn(msg);
            }
        }
    }

    // --- Scrolling ------------------------------------------------------

    fn page_size(&self) -> usize {
        self.tab().last_height.max(1)
    }

    /// Rows moved by a page key.  A wrapped or expanded row takes several
    /// lines, so a page is the rows that were on screen, not the pane
    /// height.
    fn page_rows(&self) -> usize {
        let t = self.tab();
        if (t.wrap || !t.expanded.is_empty()) && !t.last_visible.is_empty() {
            t.last_visible.len()
        } else {
            self.page_size()
        }
    }

    pub fn set_cursor(&mut self, row: usize) {
        let h = self.page_size();
        let t = self.tab_mut();
        let n = t.len();
        if n == 0 {
            t.cursor = 0;
            t.top = 0;
            return;
        }
        t.cursor = row.min(n - 1);
        if t.cursor < t.top {
            t.top = t.cursor;
        } else if t.cursor >= t.top + h {
            t.top = t.cursor + 1 - h;
        }
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let n = self.tab().len();
        let cur = self.tab().cursor as isize;
        let target = (cur + delta).clamp(0, n.saturating_sub(1) as isize) as usize;
        let live = self.tab().base.is_live();
        self.set_cursor(target);
        let t = self.tab_mut();
        if delta < 0 {
            t.follow = false;
        } else if live && t.cursor + 1 >= n && n > 0 && delta > 0 {
            t.follow = true;
        }
    }

    pub fn center_on(&mut self, row: usize) {
        let h = self.page_size();
        let t = self.tab_mut();
        let n = t.len();
        if n == 0 {
            return;
        }
        t.cursor = row.min(n - 1);
        t.top = t.cursor.saturating_sub(h / 2);
        t.follow = false;
    }

    pub fn go_bottom(&mut self) {
        let n = self.tab().len();
        let live = self.tab().base.is_live();
        self.set_cursor(n.saturating_sub(1));
        if live {
            self.tab_mut().follow = true;
        }
    }

    // --- Actions -----------------------------------------------------------

    pub fn do_action(&mut self, action: Action) {
        self.log_debug(&format!("action: {action:?}"));
        self.mark_dirty();
        let page = self.page_rows();
        match action {
            Action::ScrollUp => self.scroll_by(-1),
            Action::ScrollDown => self.scroll_by(1),
            Action::ScrollLeft => {
                let t = self.tab_mut();
                t.hscroll = t.hscroll.saturating_sub(HSCROLL_STEP);
            }
            Action::ScrollRight => {
                // Stop where the longest line on screen ends, so the way
                // back is never longer than what was visibly scrolled.
                let t = self.tab_mut();
                let limit = t.hscroll_max.max(t.hscroll);
                t.hscroll = t.hscroll.saturating_add(HSCROLL_STEP).min(limit);
            }
            Action::PageUp => self.scroll_by(-(page as isize)),
            Action::PageDown => self.scroll_by(page as isize),
            Action::HalfPageUp => self.scroll_by(-((page / 2).max(1) as isize)),
            Action::HalfPageDown => self.scroll_by((page / 2).max(1) as isize),
            Action::Top => {
                self.set_cursor(0);
                self.tab_mut().follow = false;
            }
            Action::Bottom => self.go_bottom(),
            Action::ToggleFollow => {
                let f = !self.tab().follow;
                self.tab_mut().follow = f;
                if f {
                    self.go_bottom();
                    self.notice("following");
                } else {
                    self.notice("follow off");
                }
            }
            Action::Search => self.open_prompt(PromptKind::Search, &self.tab().search_text.clone()),
            Action::NextMatch => self.jump_match(true),
            Action::PrevMatch => self.jump_match(false),
            Action::ClearSearch => {
                let t = self.tab_mut();
                if let Some(s) = t.search.take() {
                    s.cancel();
                }
                t.search_text.clear();
                t.current_match = None;
            }
            Action::Filter => self.open_prompt(PromptKind::Include, ""),
            Action::Exclude => self.open_prompt(PromptKind::Exclude, ""),
            Action::FieldFilter => self.open_prompt(PromptKind::Field, ""),
            Action::FilterEditor => self.open_filter_editor(),
            Action::ClearFilters => {
                let t = self.tab_mut();
                if t.filter.is_empty() {
                    return;
                }
                t.filter = Filter::default();
                self.rebuild_view();
                self.notice("filters cleared");
            }
            Action::CycleLevel => {
                let t = self.tab_mut();
                t.filter.min_level = match t.filter.min_level {
                    None => Some(Level::Debug),
                    Some(Level::Debug) => Some(Level::Info),
                    Some(Level::Info) => Some(Level::Warn),
                    Some(Level::Warn) => Some(Level::Error),
                    Some(Level::Error) => Some(Level::Fatal),
                    _ => None,
                };
                t.filter.sync_spec();
                let msg = match t.filter.min_level {
                    Some(l) => format!("level ≥ {l}"),
                    None => "all levels".to_string(),
                };
                self.rebuild_view();
                self.notice(msg);
            }
            Action::NextError => self.jump_error(true),
            Action::PrevError => self.jump_error(false),
            Action::ToggleCollapse => {
                let t = self.tab_mut();
                t.collapse = !t.collapse;
                let on = t.collapse;
                self.rebuild_view();
                self.notice(if on {
                    "collapsing repeats"
                } else {
                    "showing every line"
                });
            }
            Action::Expand => {
                let t = self.tab_mut();
                let c = t.cursor;
                if t.view.row(c).map(|r| r.count() > 1).unwrap_or(false) {
                    if !t.expanded.remove(&c) {
                        t.expanded.insert(c);
                    }
                } else {
                    self.open_detail();
                }
            }
            Action::Templates => self.toggle_templates(),
            Action::Detail => {
                if self.templates_mode {
                    self.apply_selected_template();
                } else {
                    self.open_detail();
                }
            }
            Action::Pin => {
                let t = self.tab_mut();
                if let Some(r) = t.view.row(t.cursor) {
                    if t.toggle_pin(r) {
                        t.resolve_pins();
                        let keys = format!(
                            "{} / {}",
                            self.keymap.keys_label(Action::NextPin, self.ascii),
                            self.keymap.keys_label(Action::PrevPin, self.ascii)
                        );
                        self.notice(format!("pinned · {keys} jumps between pins"));
                    } else {
                        self.notice("unpinned");
                    }
                }
            }
            Action::NextPin => self.jump_pin(true),
            Action::PrevPin => self.jump_pin(false),
            Action::ClearPins => {
                let t = self.tab_mut();
                let n = t.pins.len();
                t.pins.clear();
                t.invalidate_pins();
                self.notice(match n {
                    0 => "no pins".to_string(),
                    1 => "unpinned 1 line".to_string(),
                    n => format!("unpinned {n} lines"),
                });
            }
            Action::HighlightValue => self.open_prompt(PromptKind::Highlight, ""),
            Action::ClearHighlight => {
                self.tab_mut().highlight = None;
            }
            Action::Copy => self.copy_current_line(),
            Action::CopyView => self.copy_visible(),
            Action::ToggleWrap => {
                let t = self.tab_mut();
                t.wrap = !t.wrap;
                t.hscroll = 0;
            }
            Action::ToggleColumns => {
                let t = self.tab_mut();
                t.columns = !t.columns;
                if !t.columns {
                    self.notice("field columns off");
                } else {
                    t.col_layout = None;
                    let n = t.ensure_columns().keys.len();
                    if n == 0 {
                        self.notice_warn("field columns: no JSON / logfmt fields in view yet");
                    } else {
                        self.notice(format!(
                            "field columns: {n} · {} / {} scroll sideways",
                            self.keymap.keys_label(Action::ScrollLeft, self.ascii),
                            self.keymap.keys_label(Action::ScrollRight, self.ascii)
                        ));
                    }
                }
            }
            Action::CycleTimestamp => {
                self.ts_display = match self.ts_display {
                    TsDisplay::Original => TsDisplay::Time,
                    TsDisplay::Time => TsDisplay::Iso,
                    TsDisplay::Iso => TsDisplay::Local,
                    TsDisplay::Local => TsDisplay::Relative,
                    TsDisplay::Relative => TsDisplay::Original,
                };
                self.notice(format!("timestamps: {:?}", self.ts_display).to_lowercase());
            }
            Action::NextTab => {
                if self.tabs.len() > 1 {
                    self.active = (self.active + 1) % self.tabs.len();
                }
            }
            Action::PrevTab => {
                if self.tabs.len() > 1 {
                    self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
                }
            }
            Action::Sources => {
                self.modal = Some(Modal::Sources {
                    selected: self.active,
                    filter: Input::default(),
                })
            }
            Action::OpenFile => self.open_prompt(PromptKind::OpenFile, ""),
            Action::Goto => self.open_prompt(PromptKind::Goto, ""),
            Action::Palette => self.open_palette(),
            Action::Settings => self.modal = Some(Modal::Settings { selected: 0 }),
            Action::Help => self.modal = Some(Modal::Help { scroll: 0 }),
            Action::Close => {
                if self.modal.is_some() {
                    self.modal = None;
                } else if self.templates_mode {
                    self.templates_mode = false;
                } else {
                    // Esc is pressed to back out of things, often once too
                    // often, so on its own it does not quit.
                    let keys = self.keymap.keys_label(Action::Quit, self.ascii);
                    self.notice(format!("{keys} quits"));
                }
            }
            Action::Quit => {
                if self.modal.is_some() {
                    self.modal = None;
                } else if self.templates_mode {
                    self.templates_mode = false;
                } else if self.config.defaults.confirm_quit
                    && !self
                        .quit_armed
                        .is_some_and(|t| t.elapsed() < QUIT_CONFIRM_WINDOW)
                {
                    self.quit_armed = Some(Instant::now());
                    let keys = self.keymap.keys_label(Action::Quit, self.ascii);
                    self.notice(format!("press {keys} again to quit"));
                } else {
                    self.quit = true;
                }
            }
            Action::SaveSession => {
                let name = self
                    .session_name
                    .clone()
                    .filter(|n| n != session::LAST)
                    .unwrap_or_default();
                self.open_prompt(PromptKind::SessionName, &name);
            }
            Action::SortTemplates => {
                let t = self.tab_mut();
                t.templates.sort = t.templates.sort.next();
                t.templates.selected = 0;
                t.templates.scroll = 0;
            }
            Action::SortTemplatesReverse => {
                let t = self.tab_mut();
                t.templates.ascending = !t.templates.ascending;
                t.templates.selected = 0;
                t.templates.scroll = 0;
            }
            Action::Refresh => {
                for s in self.tab().base.sources() {
                    s.poke();
                }
            }
        }
    }

    /// Make a pending "jump to the first match" happen once it can be
    /// decided: matches arrive in row order, so the first one after the
    /// cursor is final as soon as any match after the cursor is known; with
    /// none, wait until the search has finished (and then wrap around).
    fn resolve_search_jump(&mut self) {
        let t = self.tab();
        if !t.search_jump {
            return;
        }
        let Some(s) = &t.search else {
            self.tab_mut().search_jump = false;
            return;
        };
        let cur = t.cursor;
        let ready = s.is_complete() || s.next_after(cur).is_some_and(|(_, row)| row > cur);
        if ready {
            self.tab_mut().search_jump = false;
            self.jump_match(true);
        }
    }

    fn jump_match(&mut self, forward: bool) {
        let t = self.tab();
        let Some(s) = &t.search else {
            self.notice("no search · press / to search");
            return;
        };
        let cur = t.cursor;
        let found = if forward {
            s.next_after(cur)
        } else {
            s.prev_before(cur)
        };
        let total = s.count();
        match found {
            Some((i, row)) => {
                self.center_on(row);
                self.tab_mut().current_match = Some(i);
                self.notice(format!("match {}/{total}", i + 1));
            }
            None => self.notice("no matches"),
        }
    }

    /// Jump to the next / previous pinned line, wrapping around.
    fn jump_pin(&mut self, forward: bool) {
        let pin_key = self.keymap.keys_label(Action::Pin, self.ascii);
        let t = self.tab_mut();
        if t.pins.is_empty() {
            self.notice(format!("no pins · {pin_key} pins the current line"));
            return;
        }
        t.resolve_pins();
        let mut rows: Vec<usize> = t
            .pin_pos
            .iter()
            .filter_map(|p| match p {
                PinPos::Row(r) => Some(*r),
                _ => None,
            })
            .collect();
        rows.sort_unstable();
        rows.dedup();
        let hidden = t.pin_pos.iter().filter(|p| **p == PinPos::Hidden).count();
        if rows.is_empty() {
            let all_hidden = hidden == t.pins.len();
            self.notice(if all_hidden {
                "pinned lines are hidden by the current filters"
            } else {
                "still locating pinned lines…"
            });
            return;
        }
        let cur = t.cursor;
        let i = if forward {
            rows.iter().position(|&r| r > cur).unwrap_or(0)
        } else {
            rows.iter()
                .rposition(|&r| r < cur)
                .unwrap_or(rows.len() - 1)
        };
        let total = rows.len();
        self.center_on(rows[i]);
        let extra = if hidden > 0 {
            format!(" · {hidden} hidden by filters")
        } else {
            String::new()
        };
        self.notice(format!("pin {}/{total}{extra}", i + 1));
    }

    /// Jump to one pin (clicked in the pinned strip).
    pub fn jump_to_pin(&mut self, idx: usize) {
        let t = self.tab_mut();
        t.resolve_pins();
        let Some(&key) = t.pins.get(idx) else {
            return;
        };
        match t.pin_pos.get(idx).copied().unwrap_or(PinPos::Unknown) {
            PinPos::Row(r) => self.center_on(r),
            PinPos::Hidden => self.notice("that pinned line is hidden by the current filters"),
            PinPos::Unknown => {
                t.pending_anchor = Some(key);
                t.follow = false;
            }
        }
    }

    fn jump_error(&mut self, forward: bool) {
        let t = self.tab();
        let from = if forward {
            t.cursor + 1
        } else {
            t.cursor.saturating_sub(1)
        };
        if (forward && from >= t.len()) || (!forward && t.cursor == 0) {
            self.notice("no more errors");
            return;
        }
        match t.view.find_level(from, Level::Error, forward) {
            Some(row) => self.center_on(row),
            None => self.notice(if forward {
                "no more errors"
            } else {
                "no earlier errors"
            }),
        }
    }

    pub fn jump_to_line(&mut self, line: u64) {
        let row = self.tab().view.row_for_line(0, line.saturating_sub(1));
        self.center_on(row);
    }

    pub fn jump_to_fraction(&mut self, pct: f64) {
        let n = self.tab().len();
        let row = ((n as f64) * pct.clamp(0.0, 1.0)) as usize;
        self.center_on(row.min(n.saturating_sub(1)));
    }

    pub fn jump_to_timestamp(&mut self, ts: i64) {
        let row = self.tab().view.row_for_timestamp(ts);
        self.center_on(row);
    }

    fn copy_text(&mut self, text: String, what: &str) {
        match self.clipboard.copy(&text) {
            CopyOutcome::System => self.notice(format!("copied {what}")),
            CopyOutcome::Osc52(seq) => {
                self.osc52 = Some(seq);
                self.notice(format!("copied {what} (OSC 52)"));
            }
        }
    }

    fn copy_current_line(&mut self) {
        let t = self.tab();
        let Some(row) = t.view.row(t.cursor) else {
            return;
        };
        let text = String::from_utf8_lossy(&t.line_bytes(row)).into_owned();
        self.copy_text(text, "line");
    }

    fn copy_visible(&mut self) {
        let t = self.tab();
        let rows: Vec<usize> = t.last_visible.iter().map(|(r, _, _)| *r).collect();
        let mut out = String::new();
        for r in rows {
            if let Some(row) = t.view.row(r) {
                out.push_str(&String::from_utf8_lossy(&t.line_bytes(row)));
                out.push('\n');
            }
        }
        let n = out.lines().count();
        self.copy_text(out, &format!("{n} lines"));
    }

    // --- Modals ---------------------------------------------------------------

    fn open_prompt(&mut self, kind: PromptKind, initial: &str) {
        self.modal = Some(Modal::Prompt {
            kind,
            input: Input::with(initial),
        });
    }

    fn open_palette(&mut self) {
        self.palette_items = self.build_palette_items();
        self.modal = Some(Modal::Palette {
            input: Input::default(),
            selected: 0,
        });
    }

    fn build_palette_items(&self) -> Vec<PaletteItem> {
        let mut items: Vec<PaletteItem> = Action::ALL
            .iter()
            .map(|a| PaletteItem::Action(*a))
            .collect();
        for p in self.config.presets.keys() {
            items.push(PaletteItem::Preset(p.clone()));
        }
        for t in Theme::names() {
            items.push(PaletteItem::Theme(t.to_string()));
        }
        if self.tabs.len() > 1 {
            items.push(PaletteItem::MergeAll);
            for i in 0..self.tabs.len() {
                items.push(PaletteItem::Tab(i));
            }
        }
        items
    }

    /// Palette entries matching the query, best first.
    pub fn palette_matches(&self, query: &str) -> Vec<(usize, i32)> {
        let mut v: Vec<(usize, i32)> = self
            .palette_items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| fuzzy_score(query, &item.label(self)).map(|s| (i, s)))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }

    fn run_palette_item(&mut self, item: PaletteItem) {
        match item {
            PaletteItem::Action(a) => self.do_action(a),
            PaletteItem::Preset(p) => self.apply_preset(&p),
            PaletteItem::Theme(t) => self.set_theme(&t),
            PaletteItem::MergeAll => self.merge_all(),
            PaletteItem::Tab(i) => {
                if i < self.tabs.len() {
                    self.active = i;
                }
            }
        }
    }

    pub fn apply_preset(&mut self, name: &str) {
        let Some(spec) = self.config.presets.get(name).cloned() else {
            self.notice_warn(format!("no preset {name}"));
            return;
        };
        match Filter::from_spec(&spec) {
            Ok(f) => {
                self.tab_mut().filter = f;
                self.rebuild_view();
                self.notice(format!("preset {name}"));
            }
            Err(e) => self.notice_warn(e.to_string()),
        }
    }

    pub fn set_theme(&mut self, name: &str) {
        let Some(mut t) = Theme::by_name(name) else {
            self.notice_warn(format!("unknown theme {name}"));
            return;
        };
        t.apply_overrides(&self.config.colors);
        let depth = self.theme.depth;
        self.theme = t.adapt(depth);
        self.config.theme = Some(name.to_string());
        self.save_config();
    }

    pub fn save_config(&mut self) {
        let Some(path) = self.config_path.clone() else {
            self.notice_warn("no config path available");
            return;
        };
        match self.config.save(&path) {
            Ok(()) => self.notice(format!("saved {}", path.display())),
            Err(e) => self.notice_warn(format!("save failed: {e}")),
        }
    }

    fn open_filter_editor(&mut self) {
        let f = &self.tab().filter;
        let st = FilterEditorState {
            include: Input::with(
                &f.include
                    .iter()
                    .map(|m| m.text.clone())
                    .collect::<Vec<_>>()
                    .join(" && "),
            ),
            exclude: Input::with(
                &f.exclude
                    .iter()
                    .map(|m| m.text.clone())
                    .collect::<Vec<_>>()
                    .join(" && "),
            ),
            fields: Input::with(
                &f.fields
                    .iter()
                    .map(|p| p.display())
                    .collect::<Vec<_>>()
                    .join(" && "),
            ),
            since: Input::with(f.spec.since.as_deref().unwrap_or("")),
            until: Input::with(f.spec.until.as_deref().unwrap_or("")),
            level: f.min_level,
            literal: f.spec.literal,
            focus: 0,
            error: None,
        };
        self.modal = Some(Modal::FilterEditor(Box::new(st)));
    }

    fn apply_filter_editor(&mut self, st: &FilterEditorState) -> Result<(), String> {
        let spec = FilterSpec {
            include: split_entries(&st.include.text),
            exclude: split_entries(&st.exclude.text),
            level: st.level,
            since: Some(st.since.text.trim().to_string()).filter(|s| !s.is_empty()),
            until: Some(st.until.text.trim().to_string()).filter(|s| !s.is_empty()),
            fields: split_entries(&st.fields.text),
            literal: st.literal,
        };
        let mut f = Filter::from_spec(&spec).map_err(|e| e.to_string())?;
        f.template = self.tab().filter.template.clone();
        self.tab_mut().filter = f;
        self.rebuild_view();
        Ok(())
    }

    fn open_detail(&mut self) {
        let t = self.tab();
        let Some(row) = t.view.row(t.cursor) else {
            return;
        };
        self.modal = Some(Modal::Detail {
            row_idx: t.cursor,
            row,
            scroll: 0,
            selected_field: 0,
        });
    }

    fn toggle_templates(&mut self) {
        if self.templates_mode {
            self.templates_mode = false;
            return;
        }
        let wake = Arc::clone(&self.wake);
        let cap = self.cluster_cap;
        let t = self.tab_mut();
        if t.clusters.is_none() {
            let c = Clusters::start(t.base.clone(), cap);
            c.add_waker(wake);
            t.clusters = Some(c);
        }
        self.templates_mode = true;
    }

    /// Templates sorted for display.
    pub fn sorted_templates(&self) -> Vec<Template> {
        let t = self.tab();
        let Some(c) = &t.clusters else {
            return Vec::new();
        };
        let mut v: Vec<Template> = c.templates().iter().cloned().collect();
        let q = t.templates.filter.text.to_lowercase();
        if !q.is_empty() {
            v.retain(|t| t.display().to_lowercase().contains(&q));
        }
        let st = &t.templates;
        v.sort_by(|a, b| {
            let ord = match st.sort {
                TemplateSort::Count => a.count.cmp(&b.count),
                TemplateSort::Level => a.max_level().cmp(&b.max_level()),
                TemplateSort::First => a.first_ts.cmp(&b.first_ts).then(a.first.cmp(&b.first)),
                TemplateSort::Last => a.last_ts.cmp(&b.last_ts).then(a.last.cmp(&b.last)),
                TemplateSort::Template => a.display().cmp(&b.display()),
            };
            if st.ascending {
                ord
            } else {
                ord.reverse()
            }
        });
        v
    }

    fn apply_selected_template(&mut self) {
        let list = self.sorted_templates();
        let sel = self.tab().templates.selected;
        let Some(tpl) = list.get(sel) else { return };
        let m: TemplateMatch = tpl.matcher();
        let label = m.display();
        let first = tpl.first;
        let t = self.tab_mut();
        t.filter.template = Some(m);
        self.rebuild_view();
        self.templates_mode = false;
        self.tab_mut().pending_anchor = Some((first.source(), first.line()));
        self.notice(format!("template: {}", truncate(&label, 60)));
    }

    // --- Chips -------------------------------------------------------------

    /// Rebuild the chip list from the active filter (called by the renderer).
    pub fn compute_chips(&mut self) -> Vec<(Chip, String)> {
        let t = self.tab();
        let f = &t.filter;
        let mut v = Vec::new();
        for (i, m) in f.include.iter().enumerate() {
            v.push((Chip::Include(i), format!("filter: {}", m.text)));
        }
        for (i, m) in f.exclude.iter().enumerate() {
            v.push((Chip::Exclude(i), format!("exclude: {}", m.text)));
        }
        if let Some(l) = f.min_level {
            v.push((Chip::Level, format!("level ≥ {l}")));
        }
        if f.since.is_some() || f.until.is_some() {
            let s = f.spec.since.clone().unwrap_or_else(|| "…".into());
            let u = f.spec.until.clone().unwrap_or_else(|| "…".into());
            v.push((Chip::Time, format!("{s} → {u}")));
        }
        for (i, p) in f.fields.iter().enumerate() {
            v.push((Chip::Field(i), p.display()));
        }
        if let Some(tm) = &f.template {
            v.push((
                Chip::Template,
                format!("template: {}", truncate(&tm.display(), 40)),
            ));
        }
        if !t.search_text.is_empty() {
            v.push((Chip::Search, format!("/{}", t.search_text)));
        }
        if let Some(h) = &t.highlight {
            v.push((Chip::Highlight, format!("highlight: {}", h.text)));
        }
        self.chips = v.iter().map(|(c, _)| c.clone()).collect();
        v
    }

    pub fn remove_chip(&mut self, chip: Chip) {
        let t = self.tab_mut();
        let mut rebuild = true;
        match chip {
            Chip::Include(i) => {
                if i < t.filter.include.len() {
                    t.filter.include.remove(i);
                }
            }
            Chip::Exclude(i) => {
                if i < t.filter.exclude.len() {
                    t.filter.exclude.remove(i);
                }
            }
            Chip::Level => t.filter.min_level = None,
            Chip::Time => {
                t.filter.since = None;
                t.filter.until = None;
                t.filter.spec.since = None;
                t.filter.spec.until = None;
            }
            Chip::Field(i) => {
                if i < t.filter.fields.len() {
                    t.filter.fields.remove(i);
                }
            }
            Chip::Template => t.filter.template = None,
            Chip::Search => {
                rebuild = false;
                if let Some(s) = t.search.take() {
                    s.cancel();
                }
                t.search_text.clear();
                t.current_match = None;
            }
            Chip::Highlight => {
                rebuild = false;
                t.highlight = None;
            }
        }
        t.filter.sync_spec();
        if rebuild {
            self.rebuild_view();
        }
        self.mark_dirty();
    }

    // --- Input ---------------------------------------------------------------

    pub fn handle_resize(&mut self, w: u16, h: u16) {
        self.size = (w, h);
        self.mark_dirty();
    }

    pub fn handle_paste(&mut self, s: &str) {
        // Like typing it: a changed query starts over at its first match.
        match self.modal.as_mut() {
            Some(Modal::Prompt { input, .. }) => input.insert_str(s),
            Some(Modal::Palette { input, selected })
            | Some(Modal::Sources {
                filter: input,
                selected,
            }) => {
                input.insert_str(s);
                *selected = 0;
            }
            Some(Modal::FilterEditor(st)) => {
                if let Some(i) = st.input_mut() {
                    i.insert_str(s);
                }
            }
            Some(_) => {}
            None => {
                let on = self.templates_mode;
                let t = &mut self.tab_mut().templates;
                if on && t.filtering {
                    t.filter.insert_str(s);
                    t.selected = 0;
                }
            }
        }
        self.mark_dirty();
    }

    pub fn handle_key(&mut self, ev: KeyEvent) {
        self.mark_dirty();
        // Anything typed after submitting a search overrides its pending
        // jump (submitting a new one sets it again).
        self.tab_mut().search_jump = false;
        if self.modal.is_some() {
            self.modal_key(ev);
            return;
        }
        if self.templates_mode && self.templates_key(ev) {
            return;
        }
        if let Some(action) = self.keymap.lookup_event(&ev) {
            self.do_action(action);
        }
    }

    fn templates_key(&mut self, ev: KeyEvent) -> bool {
        let n = self.sorted_templates().len();
        let t = self.tab_mut();
        if t.templates.filtering {
            match ev.code {
                KeyCode::Esc => {
                    t.templates.filtering = false;
                    t.templates.filter.clear();
                }
                KeyCode::Enter => t.templates.filtering = false,
                KeyCode::Backspace => t.templates.filter.backspace(),
                KeyCode::Char(c) if !is_ctrl(&ev) => {
                    t.templates.filter.insert(c);
                    t.templates.selected = 0;
                }
                _ => {}
            }
            return true;
        }
        let key = Key::from_event(&ev);
        match key.code {
            KeyCode::Char('/') => {
                t.templates.filtering = true;
                true
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if n > 0 {
                    t.templates.selected = (t.templates.selected + 1).min(n - 1);
                }
                true
            }
            KeyCode::Char('k') | KeyCode::Up => {
                t.templates.selected = t.templates.selected.saturating_sub(1);
                true
            }
            KeyCode::PageDown => {
                if n > 0 {
                    t.templates.selected = (t.templates.selected + 20).min(n - 1);
                }
                true
            }
            KeyCode::PageUp => {
                t.templates.selected = t.templates.selected.saturating_sub(20);
                true
            }
            KeyCode::Char('g') | KeyCode::Home => {
                t.templates.selected = 0;
                true
            }
            KeyCode::Char('G') | KeyCode::End => {
                t.templates.selected = n.saturating_sub(1);
                true
            }
            KeyCode::Enter => {
                self.apply_selected_template();
                true
            }
            KeyCode::Char('y') => {
                let list = self.sorted_templates();
                if let Some(tp) = list.get(self.tab().templates.selected) {
                    let s = tp.display();
                    self.copy_text(s, "template");
                }
                true
            }
            _ => false,
        }
    }

    fn modal_key(&mut self, ev: KeyEvent) {
        let Some(mut modal) = self.modal.take() else {
            return;
        };
        let ctrl = is_ctrl(&ev);
        let mut keep = true;
        match &mut modal {
            Modal::Prompt { kind, input } => match ev.code {
                KeyCode::Esc => keep = false,
                KeyCode::Enter => {
                    let text = input.text.clone();
                    let kind = *kind;
                    keep = false;
                    self.submit_prompt(kind, &text);
                }
                _ => edit_input(input, &ev),
            },
            Modal::Palette { input, selected } => match ev.code {
                KeyCode::Esc => keep = false,
                KeyCode::Enter => {
                    let matches = self.palette_matches(&input.text);
                    if let Some((idx, _)) = matches.get(*selected) {
                        let item = self.palette_items[*idx].clone();
                        self.modal = None;
                        self.run_palette_item(item);
                        return;
                    }
                    keep = false;
                }
                KeyCode::Down | KeyCode::Tab => {
                    let n = self.palette_matches(&input.text).len();
                    if n > 0 {
                        *selected = (*selected + 1).min(n - 1);
                    }
                }
                KeyCode::Up | KeyCode::BackTab => *selected = selected.saturating_sub(1),
                KeyCode::Char('n') if ctrl => {
                    let n = self.palette_matches(&input.text).len();
                    if n > 0 {
                        *selected = (*selected + 1).min(n - 1);
                    }
                }
                KeyCode::Char('p') if ctrl => *selected = selected.saturating_sub(1),
                _ => {
                    edit_input(input, &ev);
                    *selected = 0;
                }
            },
            Modal::FilterEditor(st) => match ev.code {
                KeyCode::Esc => keep = false,
                KeyCode::Tab | KeyCode::Down => {
                    st.focus = (st.focus + 1) % FilterEditorState::FIELDS
                }
                KeyCode::BackTab | KeyCode::Up => {
                    st.focus =
                        (st.focus + FilterEditorState::FIELDS - 1) % FilterEditorState::FIELDS
                }
                KeyCode::Enter => match st.focus {
                    6 => st.literal = !st.literal,
                    8 => {
                        self.tab_mut().filter = Filter::default();
                        self.rebuild_view();
                        keep = false;
                    }
                    _ => match self.apply_filter_editor(st) {
                        Ok(()) => keep = false,
                        Err(e) => st.error = Some(e),
                    },
                },
                KeyCode::Left if st.focus == 3 => st.cycle_level(false),
                KeyCode::Right if st.focus == 3 => st.cycle_level(true),
                KeyCode::Char(' ') if st.focus == 6 => st.literal = !st.literal,
                KeyCode::Char(' ') if st.focus == 3 => st.cycle_level(true),
                _ => {
                    if let Some(i) = st.input_mut() {
                        edit_input(i, &ev);
                    }
                }
            },
            Modal::Settings { selected } => {
                let items = SettingItem::ALL;
                match ev.code {
                    KeyCode::Esc | KeyCode::Char('q') => keep = false,
                    KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                        *selected = (*selected + 1) % items.len()
                    }
                    KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                        *selected = (*selected + items.len() - 1) % items.len()
                    }
                    KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Left => {
                        let forward = ev.code != KeyCode::Left;
                        let item = items[*selected];
                        self.toggle_setting(item, forward);
                    }
                    KeyCode::Char('s') => self.save_config(),
                    _ => {}
                }
            }
            Modal::Help { scroll } => match ev.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Enter => {
                    keep = false
                }
                KeyCode::Down | KeyCode::Char('j') => *scroll += 1,
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::PageDown | KeyCode::Char(' ') => *scroll += 10,
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::Home | KeyCode::Char('g') => *scroll = 0,
                _ => {}
            },
            Modal::Sources { selected, filter } => {
                let items = self.source_matches(&filter.text);
                let n = items.len();
                match ev.code {
                    KeyCode::Esc if !filter.is_empty() => {
                        filter.clear();
                        *selected = self.active;
                    }
                    KeyCode::Esc => keep = false,
                    KeyCode::Down | KeyCode::Tab if n > 0 => *selected = (*selected + 1) % n,
                    KeyCode::Up | KeyCode::BackTab if n > 0 => *selected = (*selected + n - 1) % n,
                    KeyCode::Char('n') if ctrl && n > 0 => *selected = (*selected + 1) % n,
                    KeyCode::Char('p') if ctrl && n > 0 => *selected = (*selected + n - 1) % n,
                    KeyCode::PageDown if n > 0 => *selected = (*selected + 10).min(n - 1),
                    KeyCode::PageUp => *selected = selected.saturating_sub(10),
                    KeyCode::Enter => {
                        if let Some(&s) = items.get(*selected) {
                            keep = false;
                            self.source_pick(s);
                        }
                    }
                    KeyCode::Char('d') if ctrl => {
                        if let Some(&s) = items.get(*selected) {
                            self.close_source_in_picker(s, selected, filter);
                        }
                    }
                    KeyCode::Delete if filter.is_empty() => {
                        if let Some(&s) = items.get(*selected) {
                            self.close_source_in_picker(s, selected, filter);
                        }
                    }
                    _ => {
                        let before = filter.text.clone();
                        edit_input(filter, &ev);
                        if filter.text != before {
                            // Keep the active tab selected while it still
                            // matches; otherwise start at the top.
                            let items = self.source_matches(&filter.text);
                            *selected = items.iter().position(|&i| i == self.active).unwrap_or(0);
                        }
                    }
                }
            }
            Modal::Detail {
                row_idx,
                row,
                scroll,
                selected_field,
            } => match ev.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => keep = false,
                KeyCode::Down | KeyCode::Char('j') => *scroll += 1,
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::PageDown => *scroll += 10,
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::Tab => {
                    let last = self.detail_fields(*row).len().saturating_sub(1);
                    *selected_field = (*selected_field + 1).min(last);
                }
                KeyCode::BackTab => *selected_field = selected_field.saturating_sub(1),
                KeyCode::Char('n') | KeyCode::Char(']') => {
                    let next = *row_idx + 1;
                    if let Some(r) = self.tab().view.row(next) {
                        *row_idx = next;
                        *row = r;
                        *scroll = 0;
                        self.set_cursor(next);
                    }
                }
                KeyCode::Char('N') | KeyCode::Char('[') => {
                    if *row_idx > 0 {
                        let prev = *row_idx - 1;
                        if let Some(r) = self.tab().view.row(prev) {
                            *row_idx = prev;
                            *row = r;
                            *scroll = 0;
                            self.set_cursor(prev);
                        }
                    }
                }
                KeyCode::Char('y') => {
                    let text = String::from_utf8_lossy(&self.tab().line_bytes(*row)).into_owned();
                    self.copy_text(text, "line");
                }
                KeyCode::Char('p') => {
                    let r = *row;
                    self.tab_mut().toggle_pin(r);
                }
                KeyCode::Char('*') => {
                    let fields = self.detail_fields(*row);
                    if let Some((_, v)) = fields.get(*selected_field) {
                        if let Ok(m) = Matcher::new(v, true) {
                            self.tab_mut().highlight = Some(m);
                            self.notice(format!("highlighting {}", truncate(v, 40)));
                        }
                    }
                }
                _ => {}
            },
            Modal::Message { .. } => keep = false,
        }
        if keep {
            self.modal = Some(modal);
        }
    }

    /// The fields the detail modal lists for `row`.  The format is decided
    /// per line, as the modal does: a JSON or logfmt line in a plain-text
    /// source still has fields.
    pub fn detail_fields(&self, row: Row) -> Vec<hem_core::fields::Field> {
        let t = self.tab();
        let line = t.line_bytes(row);
        let fmt = t.format_for(row.source()).for_line(&line);
        hem_core::fields::extract(&line, fmt)
    }

    /// Source picker entries matching `query`, as indices for
    /// `source_pick`: tabs first (in tab order), then "merge all" and
    /// "open file".  Every whitespace-separated term must occur in the tab
    /// name or path, ignoring case.  Substrings rather than fuzzy matching:
    /// with hundreds of similarly named files, a subsequence matches nearly
    /// all of them.
    pub fn source_matches(&self, query: &str) -> Vec<usize> {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let n = self.tabs.len();
        let mut v: Vec<usize> = (0..n)
            .filter(|&i| {
                if terms.is_empty() {
                    return true;
                }
                let t = &self.tabs[i];
                let mut hay = t.name.to_lowercase();
                if !t.base.is_merged() {
                    if let Some(p) = t.base.sources()[0].path() {
                        hay.push(' ');
                        hay.push_str(&p.to_string_lossy().to_lowercase());
                    }
                }
                terms.iter().all(|term| hay.contains(term.as_str()))
            })
            .collect();
        v.extend([n, n + 1]);
        v
    }

    fn close_source_in_picker(&mut self, s: usize, selected: &mut usize, filter: &Input) {
        if s >= self.tabs.len() {
            return;
        }
        self.close_tab(s);
        let n = self.source_matches(&filter.text).len();
        *selected = (*selected).min(n.saturating_sub(1));
    }

    fn source_pick(&mut self, s: usize) {
        if s < self.tabs.len() {
            self.active = s;
        } else if s == self.tabs.len() {
            self.merge_all();
        } else {
            self.open_prompt(PromptKind::OpenFile, "");
        }
    }

    fn toggle_setting(&mut self, item: SettingItem, forward: bool) {
        match item {
            SettingItem::Theme => {
                let names = Theme::names();
                let cur = names
                    .iter()
                    .position(|n| *n == self.theme.name)
                    .unwrap_or(0);
                let next = if forward {
                    (cur + 1) % names.len()
                } else {
                    (cur + names.len() - 1) % names.len()
                };
                self.set_theme(names[next]);
                return;
            }
            SettingItem::Collapse => {
                self.config.defaults.collapse = !self.config.defaults.collapse;
                let v = self.config.defaults.collapse;
                if self.tab().collapse != v {
                    self.tab_mut().collapse = v;
                    self.rebuild_view();
                }
            }
            SettingItem::Timestamp => {
                let order = [
                    TsDisplay::Original,
                    TsDisplay::Time,
                    TsDisplay::Iso,
                    TsDisplay::Local,
                    TsDisplay::Relative,
                ];
                let cur = order
                    .iter()
                    .position(|o| *o == self.ts_display)
                    .unwrap_or(0);
                let next = if forward {
                    (cur + 1) % order.len()
                } else {
                    (cur + order.len() - 1) % order.len()
                };
                self.ts_display = order[next];
                self.config.defaults.timestamp = self.ts_display;
            }
            SettingItem::Wrap => {
                self.config.defaults.wrap = !self.config.defaults.wrap;
                let v = self.config.defaults.wrap;
                self.tab_mut().wrap = v;
            }
            SettingItem::Follow => {
                self.config.defaults.follow = !self.config.defaults.follow;
            }
            SettingItem::Columns => {
                self.config.defaults.columns = !self.config.defaults.columns;
                let v = self.config.defaults.columns;
                self.tab_mut().columns = v;
            }
            SettingItem::Minimap => {
                self.config.defaults.minimap = !self.config.defaults.minimap;
                self.minimap = self.config.defaults.minimap;
            }
            SettingItem::Mouse => {
                self.config.defaults.mouse = !self.config.defaults.mouse;
                self.notice("mouse setting applies on next start");
            }
            SettingItem::Ascii => {
                // Flip what is on screen (`--ascii` may have set it for this
                // run only); the toggle is what gets saved.
                self.ascii = !self.ascii;
                self.config.defaults.ascii = self.ascii;
            }
            SettingItem::ConfirmQuit => {
                self.config.defaults.confirm_quit = !self.config.defaults.confirm_quit;
            }
        }
        self.save_config();
    }

    fn submit_prompt(&mut self, kind: PromptKind, text: &str) {
        let text = text.trim();
        match kind {
            PromptKind::Search => {
                self.start_search(text);
                if self.tab().search.is_some() {
                    // The search runs in the background: jump to the first
                    // match as soon as it is known (see `tick`).
                    self.tab_mut().search_jump = true;
                    self.resolve_search_jump();
                }
            }
            PromptKind::Include | PromptKind::Exclude => {
                // The same reading as the filter editor, which shows these
                // patterns joined by `&&` and splits them again on Apply:
                // `&&` separates entries, and the tab's "literal" setting
                // decides whether they are regexes.
                let literal = self.tab().filter.spec.literal;
                let parsed: Result<Vec<Matcher>, _> = split_entries(text)
                    .iter()
                    .map(|p| Matcher::new(p, literal))
                    .collect();
                match parsed {
                    Ok(ms) if ms.is_empty() => {}
                    Ok(ms) => {
                        let t = self.tab_mut();
                        if kind == PromptKind::Include {
                            t.filter.include.extend(ms);
                        } else {
                            t.filter.exclude.extend(ms);
                        }
                        t.filter.sync_spec();
                        self.rebuild_view();
                    }
                    Err(e) => self.notice_warn(e.to_string()),
                }
            }
            PromptKind::Field => {
                let parsed: Result<Vec<FieldPredicate>, _> = split_entries(text)
                    .iter()
                    .map(|p| FieldPredicate::parse(p))
                    .collect();
                match parsed {
                    Ok(ps) if ps.is_empty() => {}
                    Ok(ps) => {
                        let t = self.tab_mut();
                        t.filter.fields.extend(ps);
                        t.filter.sync_spec();
                        self.rebuild_view();
                    }
                    Err(e) => self.notice_warn(e.to_string()),
                }
            }
            PromptKind::OpenFile => self.open_path(text),
            PromptKind::Highlight => {
                if text.is_empty() {
                    self.tab_mut().highlight = None;
                } else {
                    match Matcher::new(text, true) {
                        Ok(m) => self.tab_mut().highlight = Some(m),
                        Err(e) => self.notice_warn(e.to_string()),
                    }
                }
            }
            PromptKind::Goto => self.goto(text),
            PromptKind::SessionName => {
                if text.is_empty() {
                    return;
                }
                match session::check_name(text) {
                    Ok(()) => self.save_session_as(text),
                    Err(e) => self.notice_warn(e.to_string()),
                }
            }
        }
    }

    pub fn goto(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if let Some(p) = text.strip_suffix('%') {
            if let Ok(v) = p.trim().parse::<f64>() {
                self.jump_to_fraction(v / 100.0);
                return;
            }
        }
        if let Ok(n) = text.parse::<u64>() {
            self.jump_to_line(n);
            return;
        }
        if let Some(ts) = timestamp::parse_user(text) {
            self.jump_to_timestamp(ts);
            return;
        }
        self.notice_warn(format!(
            "cannot interpret {text:?} as a line, percentage or time"
        ));
    }

    // --- Mouse -----------------------------------------------------------------

    fn hit_at(&self, x: u16, y: u16) -> Option<Hit> {
        // Later entries are drawn on top; search from the end.
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
            .map(|(_, h)| h.clone())
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent) {
        if !self.mouse {
            return;
        }
        self.mark_dirty();
        if !matches!(ev.kind, MouseEventKind::Moved) {
            self.tab_mut().search_jump = false;
        }
        let (x, y) = (ev.column, ev.row);
        match ev.kind {
            MouseEventKind::ScrollDown => {
                if let Some(m) = self.modal.as_mut() {
                    match m {
                        Modal::Help { scroll } | Modal::Detail { scroll, .. } => *scroll += 3,
                        _ => {}
                    }
                } else if self.templates_mode {
                    let n = self.sorted_templates().len();
                    let t = self.tab_mut();
                    if n > 0 {
                        t.templates.selected = (t.templates.selected + 3).min(n - 1);
                    }
                } else {
                    self.scroll_by(3);
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(m) = self.modal.as_mut() {
                    match m {
                        Modal::Help { scroll } | Modal::Detail { scroll, .. } => {
                            *scroll = scroll.saturating_sub(3)
                        }
                        _ => {}
                    }
                } else if self.templates_mode {
                    let t = self.tab_mut();
                    t.templates.selected = t.templates.selected.saturating_sub(3);
                } else {
                    self.scroll_by(-3);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self.hit_at(x, y);
                if self.modal.is_some() {
                    // A modal owns the mouse.  Tabs, chips, the minimap and
                    // the rest are still registered underneath it, so only
                    // the modal's own regions count; a click anywhere else
                    // is a click outside, which closes it.
                    self.minimap_drag = false;
                    match hit {
                        Some(h @ (Hit::ModalItem(_) | Hit::ModalClose)) => self.click(h, x, y),
                        Some(Hit::ModalBody | Hit::Prompt) => {}
                        _ => self.modal = None,
                    }
                    return;
                }
                self.minimap_drag = matches!(hit, Some(Hit::Minimap { .. } | Hit::Track { .. }));
                if let Some(h) = hit {
                    self.click(h, x, y);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.minimap_drag {
                    if let Some(h @ (Hit::Minimap { .. } | Hit::Track { .. })) = self.hit_at(x, y) {
                        self.click(h, x, y);
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => self.minimap_drag = false,
            _ => {}
        }
    }

    fn click(&mut self, hit: Hit, _x: u16, _y: u16) {
        match hit {
            Hit::Tab(i) => {
                if i < self.tabs.len() {
                    self.active = i;
                }
            }
            Hit::Chip(i) => {
                if let Some(c) = self.chips.get(i).cloned() {
                    self.remove_chip(c);
                }
            }
            Hit::ClearChips => {
                self.do_action(Action::ClearFilters);
                self.do_action(Action::ClearSearch);
                self.tab_mut().highlight = None;
            }
            Hit::Row(r) => {
                if self.modal.is_none() {
                    let was = self.tab().cursor;
                    self.set_cursor(r);
                    self.tab_mut().follow = false;
                    if was == r {
                        // Second click on the same row opens detail / expands.
                        self.do_action(Action::Expand);
                    }
                }
            }
            Hit::Pin(i) => {
                if self.modal.is_none() {
                    self.jump_to_pin(i);
                }
            }
            Hit::Minimap { cell, cells } => self.jump_minimap(cell, cells),
            Hit::Track { cell, cells } => {
                self.jump_to_fraction((cell as f64 + 0.5) / cells.max(1) as f64)
            }
            Hit::Scrollbar => {}
            Hit::Action(a) => self.do_action(a),
            Hit::ModalItem(i) => self.modal_item_click(i),
            Hit::ModalClose => self.modal = None,
            Hit::ModalBody => {}
            Hit::TemplateRow(i) => {
                let t = self.tab_mut();
                if t.templates.selected == i {
                    self.apply_selected_template();
                } else {
                    t.templates.selected = i;
                }
            }
            Hit::TemplateHeader(col) => {
                let t = self.tab_mut();
                let s = TemplateSort::ALL[col.min(TemplateSort::ALL.len() - 1)];
                if t.templates.sort == s {
                    t.templates.ascending = !t.templates.ascending;
                } else {
                    t.templates.sort = s;
                }
                t.templates.selected = 0;
            }
            Hit::Prompt => {}
        }
    }

    fn jump_minimap(&mut self, cell: usize, cells: usize) {
        let t = self.tab();
        let hist = t.view.histogram();
        if hist.total == 0 || cells == 0 {
            self.jump_to_fraction(cell as f64 / cells as f64);
            return;
        }
        let (key, _) = hist.cell_range(cell, cells);
        let row = t.view.row_for_key(key);
        self.center_on(row);
    }

    fn modal_item_click(&mut self, i: usize) {
        let Some(modal) = self.modal.clone() else {
            return;
        };
        match modal {
            Modal::Palette { input, .. } => {
                let matches = self.palette_matches(&input.text);
                if let Some((idx, _)) = matches.get(i) {
                    let item = self.palette_items[*idx].clone();
                    self.modal = None;
                    self.run_palette_item(item);
                }
            }
            Modal::Settings { .. } => {
                if let Some(item) = SettingItem::ALL.get(i) {
                    self.modal = Some(Modal::Settings { selected: i });
                    self.toggle_setting(*item, true);
                }
            }
            Modal::Sources { filter, .. } => {
                if let Some(&s) = self.source_matches(&filter.text).get(i) {
                    self.modal = None;
                    self.source_pick(s);
                }
            }
            Modal::FilterEditor(mut st) => {
                st.focus = i.min(FilterEditorState::FIELDS - 1);
                match st.focus {
                    3 => st.cycle_level(true),
                    6 => st.literal = !st.literal,
                    7 => {
                        if let Err(e) = self.apply_filter_editor(&st) {
                            st.error = Some(e);
                        } else {
                            return;
                        }
                    }
                    8 => {
                        self.tab_mut().filter = Filter::default();
                        self.rebuild_view();
                        return;
                    }
                    _ => {}
                }
                self.modal = Some(Modal::FilterEditor(st));
            }
            Modal::Detail {
                row_idx,
                row,
                scroll,
                ..
            } => {
                self.modal = Some(Modal::Detail {
                    row_idx,
                    row,
                    scroll,
                    selected_field: i,
                });
            }
            _ => {}
        }
    }
}

/// Split a filter row or prompt into its entries: `&&` separates them,
/// blank ones are dropped.
fn split_entries(text: &str) -> Vec<String> {
    text.split("&&")
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// True for a Ctrl chord. AltGr arrives as Ctrl+Alt on Windows, and on
/// Swedish, German or French keyboards it is how `[ ] { } \ | @` are typed:
/// that is text, not a control chord.
fn is_ctrl(ev: &KeyEvent) -> bool {
    ev.modifiers.contains(KeyModifiers::CONTROL) && !ev.modifiers.contains(KeyModifiers::ALT)
}

/// Apply a key event to a text input (shared by prompts and editors).
pub fn edit_input(input: &mut Input, ev: &KeyEvent) {
    let ctrl = is_ctrl(ev);
    match ev.code {
        KeyCode::Char('u') if ctrl => input.kill_to_start(),
        KeyCode::Char('w') if ctrl => input.delete_word(),
        KeyCode::Char('a') if ctrl => input.home(),
        KeyCode::Char('e') if ctrl => input.end(),
        KeyCode::Char(c) if !ctrl => input.insert(c),
        KeyCode::Backspace => input.backspace(),
        KeyCode::Delete => input.delete(),
        KeyCode::Left => input.left(),
        KeyCode::Right => input.right(),
        KeyCode::Home => input.home(),
        KeyCode::End => input.end(),
        _ => {}
    }
}

/// Simple subsequence fuzzy score: higher is better, `None` if no match.
pub fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    let q: Vec<char> = query
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if q.is_empty() {
        return Some(0);
    }
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let mut score = 0i32;
    let mut qi = 0;
    let mut last: Option<usize> = None;
    for (i, c) in t.iter().enumerate() {
        if qi < q.len() && *c == q[qi] {
            score += 10;
            if let Some(l) = last {
                if l + 1 == i {
                    score += 15;
                }
            }
            if i == 0 || !t[i - 1].is_alphanumeric() {
                score += 8;
            }
            last = Some(i);
            qi += 1;
        }
    }
    if qi < q.len() {
        return None;
    }
    if let Some(pos) = text.to_lowercase().find(&query.to_lowercase()) {
        score += 40 - (pos as i32).min(30);
    }
    Some(score - t.len() as i32 / 8)
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy() {
        assert!(
            fuzzy_score("ne", "Next error").unwrap()
                > fuzzy_score("ne", "Toggle line wrap").unwrap_or(-999)
        );
        assert_eq!(fuzzy_score("zzz", "Next error"), None);
        assert!(fuzzy_score("", "anything").is_some());
    }
}
