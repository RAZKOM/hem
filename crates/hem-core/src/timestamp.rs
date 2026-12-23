//! Timestamp detection and parsing.
//!
//! All timestamps are normalised to **milliseconds since the Unix epoch**.
//! Timestamps without a zone are treated as UTC unless another zone is set
//! (see [`crate::zone`]); hem only needs them to be mutually consistent for
//! ordering, bucketing and `--since/--until`, and the original text is what
//! gets displayed.

use std::sync::atomic::{AtomicI64, Ordering};

use jiff::{tz::TimeZone, Timestamp};

use crate::zone;

/// A detected timestamp: epoch milliseconds plus the byte span in the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ts {
    pub ms: i64,
    pub start: usize,
    pub end: usize,
}

/// Days since 1970-01-01 for a proleptic Gregorian civil date.
/// (Howard Hinnant's `days_from_civil`.)
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Epoch milliseconds for a civil date-time in UTC.
pub fn civil_to_ms(y: i64, mo: u32, d: u32, h: u32, mi: u32, s: u32, ms: u32) -> i64 {
    let days = days_from_civil(y, mo, d);
    ((days * 86_400 + h as i64 * 3600 + mi as i64 * 60 + s as i64) * 1000) + ms as i64
}

fn valid_date(y: i64, m: u32, d: u32) -> bool {
    (1970..=2200).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d)
}

fn valid_time(h: u32, m: u32, s: u32) -> bool {
    h < 24 && m < 60 && s < 61
}

#[inline]
fn digit(b: u8) -> Option<u32> {
    if b.is_ascii_digit() {
        Some((b - b'0') as u32)
    } else {
        None
    }
}

#[inline]
fn num(buf: &[u8], at: usize, len: usize) -> Option<u32> {
    let mut v = 0u32;
    for i in 0..len {
        v = v * 10 + digit(*buf.get(at + i)?)?;
    }
    Some(v)
}

fn month_abbr(b: &[u8]) -> Option<u32> {
    if b.len() < 3 {
        return None;
    }
    let m = [
        b[0].to_ascii_lowercase(),
        b[1].to_ascii_lowercase(),
        b[2].to_ascii_lowercase(),
    ];
    Some(match &m {
        b"jan" => 1,
        b"feb" => 2,
        b"mar" => 3,
        b"apr" => 4,
        b"may" => 5,
        b"jun" => 6,
        b"jul" => 7,
        b"aug" => 8,
        b"sep" => 9,
        b"oct" => 10,
        b"nov" => 11,
        b"dec" => 12,
        _ => return None,
    })
}

/// Parse `HH:MM[:SS[.fff...]]` at `at`.  Returns (ms_of_day, end).
///
/// Seconds are optional: some programs log to the minute, and people type
/// `--since 10:30`.
fn parse_time(buf: &[u8], at: usize) -> Option<(i64, usize)> {
    let h = num(buf, at, 2)?;
    if buf.get(at + 2) != Some(&b':') {
        return None;
    }
    let mi = num(buf, at + 3, 2)?;
    let s = if buf.get(at + 5) == Some(&b':') {
        num(buf, at + 6, 2)
    } else {
        None
    };
    let Some(s) = s else {
        // `10:301` is not a time, and neither is `10:30:x`.
        let glued = matches!(buf.get(at + 5), Some(b) if b.is_ascii_digit() || *b == b':');
        if glued || !valid_time(h, mi, 0) {
            return None;
        }
        return Some(((h as i64 * 3600 + mi as i64 * 60) * 1000, at + 5));
    };
    if !valid_time(h, mi, s) {
        return None;
    }
    let mut end = at + 8;
    let mut frac_ms = 0i64;
    if matches!(buf.get(end), Some(b'.') | Some(b',')) {
        let mut i = end + 1;
        let mut scale = 100i64;
        let mut any = false;
        while let Some(d) = buf.get(i).and_then(|b| digit(*b)) {
            if scale > 0 {
                frac_ms += d as i64 * scale;
                scale /= 10;
            }
            i += 1;
            any = true;
        }
        if any {
            end = i;
        }
    }
    let ms = ((h as i64 * 3600 + mi as i64 * 60 + s as i64) * 1000) + frac_ms;
    Some((ms, end))
}

/// Parse an optional zone suffix (`Z`, `+02:00`, `-0500`, ` +0000`).
/// Returns (milliseconds east of UTC, end).
pub(crate) fn parse_zone(buf: &[u8], at: usize) -> (Option<i64>, usize) {
    let mut i = at;
    let spaced = buf.get(i) == Some(&b' ') && matches!(buf.get(i + 1), Some(b'+') | Some(b'-'));
    if spaced {
        i += 1;
    }
    match buf.get(i) {
        Some(b'Z') | Some(b'z') => (Some(0), i + 1),
        Some(sign @ (b'+' | b'-')) => {
            let Some(h) = num(buf, i + 1, 2) else {
                return (None, at);
            };
            let mut j = i + 3;
            if buf.get(j) == Some(&b':') {
                j += 1;
            }
            let minutes = num(buf, j, 2);
            let m = minutes.unwrap_or(0);
            if minutes.is_some() {
                j += 2;
            }
            // After a space only a full offset counts: in
            // `10:02:11 -10 degrees` the `-10` is the message.
            if h > 14 || m > 59 || (spaced && minutes.is_none()) {
                return (None, at);
            }
            let off = (h as i64 * 3600 + m as i64 * 60) * 1000;
            (Some(if *sign == b'+' { off } else { -off }), j)
        }
        _ => (None, at),
    }
}

/// Epoch milliseconds of a clock reading (given as if it were UTC), with
/// the offset that came with it or else the one of the zone in use.
#[inline]
fn to_epoch(wall_ms: i64, offset: Option<i64>) -> i64 {
    wall_ms - offset.unwrap_or_else(|| zone::offset_ms(wall_ms))
}

/// ISO 8601 / RFC 3339 / `YYYY-MM-DD HH:MM:SS[,fff]` / `YYYY/MM/DD`.
fn parse_iso(buf: &[u8], at: usize) -> Option<Ts> {
    let y = num(buf, at, 4)? as i64;
    let sep = *buf.get(at + 4)?;
    if sep != b'-' && sep != b'/' {
        return None;
    }
    let mo = num(buf, at + 5, 2)?;
    if buf.get(at + 7) != Some(&sep) {
        return None;
    }
    let d = num(buf, at + 8, 2)?;
    if !valid_date(y, mo, d) {
        return None;
    }
    let mut i = at + 10;
    let date_ms = days_from_civil(y, mo, d) * 86_400_000;
    match buf.get(i) {
        Some(b'T') | Some(b't') | Some(b' ') | Some(b'_') => i += 1,
        _ => {
            return Some(Ts {
                ms: to_epoch(date_ms, None),
                start: at,
                end: i,
            })
        }
    }
    let Some((tod, end)) = parse_time(buf, i) else {
        return Some(Ts {
            ms: to_epoch(date_ms, None),
            start: at,
            end: at + 10,
        });
    };
    let (off, end) = parse_zone(buf, end);
    Some(Ts {
        ms: to_epoch(date_ms + tod, off),
        start: at,
        end,
    })
}

/// Apache / nginx: `10/Oct/2026:13:55:36 -0500` (with or without brackets).
fn parse_clf(buf: &[u8], at: usize) -> Option<Ts> {
    let d = num(buf, at, 2)?;
    if buf.get(at + 2) != Some(&b'/') {
        return None;
    }
    let mo = month_abbr(buf.get(at + 3..at + 6)?)?;
    if buf.get(at + 6) != Some(&b'/') {
        return None;
    }
    let y = num(buf, at + 7, 4)? as i64;
    if buf.get(at + 11) != Some(&b':') || !valid_date(y, mo, d) {
        return None;
    }
    let (tod, end) = parse_time(buf, at + 12)?;
    let (off, end) = parse_zone(buf, end);
    Some(Ts {
        ms: to_epoch(days_from_civil(y, mo, d) * 86_400_000 + tod, off),
        start: at,
        end,
    })
}

/// Is `ms` more than a day after now?  (A day, because a local time read as
/// UTC can be some hours ahead.)
fn in_the_future(ms: i64) -> bool {
    const DAY: i64 = 86_400_000;
    // The last time the clock was read.  Nearly every line is older than
    // that, and then there is no need to read it again.
    static NOW: AtomicI64 = AtomicI64::new(0);
    if ms <= NOW.load(Ordering::Relaxed) + DAY {
        return false;
    }
    let now = Timestamp::now().as_millisecond();
    NOW.store(now, Ordering::Relaxed);
    ms > now + DAY
}

/// Syslog / ctime-ish: `Oct 13 10:02:11`, `Oct  3 10:02:11`,
/// `Oct 13, 2026 10:02:11`, `Oct 13 2026 10:02:11`.  A missing year is
/// taken from `default_year`, or is the one before when that would put the
/// line in the future: read in January, `Dec 31` was last year.
fn parse_syslog(buf: &[u8], at: usize, default_year: i64) -> Option<Ts> {
    let mo = month_abbr(buf.get(at..at + 3)?)?;
    if buf.get(at + 3) != Some(&b' ') {
        return None;
    }
    let mut i = at + 4;
    while buf.get(i) == Some(&b' ') {
        i += 1;
    }
    let (d, dl) = match (num(buf, i, 2), num(buf, i, 1)) {
        (Some(d), _) if buf.get(i + 2).map(|b| !b.is_ascii_digit()).unwrap_or(true) => (d, 2),
        (_, Some(d)) => (d, 1),
        _ => return None,
    };
    i += dl;
    if buf.get(i) == Some(&b',') {
        i += 1;
    }
    if buf.get(i) != Some(&b' ') {
        return None;
    }
    i += 1;
    let mut y = default_year;
    let mut year_given = false;
    if let Some(yy) = num(buf, i, 4) {
        if buf.get(i + 4) == Some(&b' ') {
            y = yy as i64;
            i += 5;
            year_given = true;
        }
    }
    let (tod, mut end) = parse_time(buf, i)?;
    // ctime and the Apache error log put the year last:
    // `[Tue Oct 13 10:02:11.123456 2025]`. Only when it closes the
    // timestamp, so a message that starts with a number is left alone.
    if !year_given && buf.get(end) == Some(&b' ') {
        if let Some(yy) = num(buf, end + 1, 4) {
            let closes = matches!(buf.get(end + 5), None | Some(b']'));
            if closes && valid_date(yy as i64, mo, d) {
                y = yy as i64;
                end += 5;
                year_given = true;
            }
        }
    }
    if !valid_date(y, mo, d) {
        return None;
    }
    let (off, end) = parse_zone(buf, end);
    let in_year = |y: i64| to_epoch(days_from_civil(y, mo, d) * 86_400_000 + tod, off);
    let mut ms = in_year(y);
    if !year_given && valid_date(y - 1, mo, d) && in_the_future(ms) {
        ms = in_year(y - 1);
    }
    Some(Ts { ms, start: at, end })
}

/// Epoch seconds / millis / micros / nanos, optionally with a fraction.
fn parse_epoch(buf: &[u8], at: usize) -> Option<Ts> {
    let mut i = at;
    let mut int: i64 = 0;
    let mut digits = 0;
    while let Some(d) = buf.get(i).and_then(|b| digit(*b)) {
        int = int.checked_mul(10)?.checked_add(d as i64)?;
        i += 1;
        digits += 1;
    }
    if digits == 0 {
        return None;
    }
    let mut frac = 0f64;
    let mut end = i;
    if buf.get(i) == Some(&b'.') {
        let mut j = i + 1;
        let mut scale = 0.1;
        while let Some(d) = buf.get(j).and_then(|b| digit(*b)) {
            frac += d as f64 * scale;
            scale /= 10.0;
            j += 1;
        }
        if j > i + 1 {
            end = j;
        }
    }
    if end < buf.len() && (buf[end].is_ascii_alphanumeric() || buf[end] == b'_') {
        return None;
    }
    // Plausible ranges: 2001-09-09 .. 2286-11-20 for seconds.
    let ms = match digits {
        9..=10 => int * 1000 + (frac * 1000.0) as i64,
        12..=13 => int,
        15..=16 => int / 1000,
        18..=19 => int / 1_000_000,
        _ => return None,
    };
    if !(1_000_000_000_000..10_000_000_000_000).contains(&ms) {
        return None;
    }
    Some(Ts { ms, start: at, end })
}

/// Try every textual format at position `at`.
pub fn parse_at(buf: &[u8], at: usize, default_year: i64) -> Option<Ts> {
    parse_dated(buf, at, default_year).or_else(|| {
        buf.get(at)
            .filter(|b| b.is_ascii_digit())
            .and_then(|_| parse_epoch(buf, at))
    })
}

/// The formats that spell out a date, which are safe to look for anywhere.
fn parse_dated(buf: &[u8], at: usize, default_year: i64) -> Option<Ts> {
    let b = *buf.get(at)?;
    if b.is_ascii_digit() {
        parse_iso(buf, at).or_else(|| parse_clf(buf, at))
    } else if b.is_ascii_alphabetic() {
        parse_syslog(buf, at, default_year)
    } else {
        None
    }
}

/// How many leading bytes of a line are scanned for a timestamp.
const SCAN_LIMIT: usize = 160;

/// Scan the beginning of a line for a timestamp in any supported format.
///
/// A bare number only counts as an epoch timestamp when it is the first
/// thing on the line: further in, a ten-digit number is a byte count or an
/// id far more often than a time (`allocated 1073741824 bytes` is not a
/// line from 2004).
pub fn find(line: &[u8], default_year: i64) -> Option<Ts> {
    let limit = line.len().min(SCAN_LIMIT);
    let mut i = 0;
    // Still in front of the line's first word.
    let mut leading = true;
    while i < limit {
        let b = line[i];
        if let Some(len) = crate::ansi::csi_len(line, i) {
            i += len;
            continue;
        }
        let word_start = i == 0
            || !(line[i - 1].is_ascii_alphanumeric())
            || crate::ansi::follows_escape(line, i);
        if word_start && (b.is_ascii_digit() || b.is_ascii_uppercase()) {
            let found = if leading {
                parse_at(line, i, default_year)
            } else {
                parse_dated(line, i, default_year)
            };
            if found.is_some() {
                return found;
            }
        }
        leading &= !b.is_ascii_alphanumeric();
        i += 1;
    }
    None
}

/// Parse a complete string (user input such as `--since`) into epoch ms.
/// Accepts every log format plus relative forms like `5m`, `2h`, `1d`
/// (meaning "that long ago"), `today`, and `now`.
pub fn parse_user(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let now = Timestamp::now().as_millisecond();
    if s.eq_ignore_ascii_case("now") {
        return Some(now);
    }
    if s.eq_ignore_ascii_case("today") {
        return Some(to_epoch(today(), None));
    }
    if let Some(ms) = parse_relative(s) {
        return Some(now - ms);
    }
    let b = s.as_bytes();
    if let Some(ts) = parse_at(b, 0, current_year()) {
        if ts.end == b.len() {
            return Some(ts.ms);
        }
    }
    // Time of day only: today at that time.
    if let Some((tod, end)) = parse_time(b, 0) {
        if end == b.len() {
            return Some(to_epoch(today() + tod, None));
        }
    }
    None
}

/// Midnight of the current date, as a clock reading.
fn today() -> i64 {
    let d = Timestamp::now().to_zoned_datetime(zone::calendar()).date();
    days_from_civil(d.year() as i64, d.month() as u32, d.day() as u32) * 86_400_000
}

fn parse_relative(s: &str) -> Option<i64> {
    let s = s.strip_prefix('-').unwrap_or(s);
    let idx = s.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let (n, unit) = s.split_at(idx);
    let n: f64 = n.parse().ok()?;
    let mult = match unit.trim() {
        "ms" => 1.0,
        "s" | "sec" | "secs" | "second" | "seconds" => 1000.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
        "d" | "day" | "days" => 86_400_000.0,
        "w" | "week" | "weeks" => 7.0 * 86_400_000.0,
        _ => return None,
    };
    Some((n * mult) as i64)
}

/// Display styles for timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum TsDisplay {
    /// Show the original text from the line.
    #[default]
    Original,
    /// `HH:MM:SS.mmm`, in the same zone as `Iso`.
    Time,
    /// `YYYY-MM-DD HH:MM:SS.mmm` in the zone given to hem
    /// ([`crate::zone`]), or UTC.
    Iso,
    /// `YYYY-MM-DD HH:MM:SS.mmm` in local time.
    Local,
    /// Seconds relative to the first timestamp in the file.
    Relative,
}

/// Format epoch milliseconds for display.
pub fn format_ms(ms: i64, style: TsDisplay, origin: Option<i64>) -> String {
    let show = |tz: TimeZone, format: &str| {
        Timestamp::from_millisecond(ms)
            .map(|t| t.to_zoned_datetime(tz).strftime(format).to_string())
            .unwrap_or_default()
    };
    match style {
        TsDisplay::Original | TsDisplay::Iso => show(zone::display(), "%Y-%m-%d %H:%M:%S%.3f"),
        TsDisplay::Time => show(zone::display(), "%H:%M:%S%.3f"),
        TsDisplay::Local => show(TimeZone::system(), "%Y-%m-%d %H:%M:%S%.3f"),
        TsDisplay::Relative => {
            let rel = ms - origin.unwrap_or(ms);
            let sign = if rel < 0 { "-" } else { "+" };
            let rel = rel.abs();
            format!("{sign}{}.{:03}s", rel / 1000, rel % 1000)
        }
    }
}

/// An exact instant as text that [`parse_user`] reads back the same in any
/// zone: like [`TsDisplay::Iso`], with the offset.
pub fn format_instant(ms: i64) -> String {
    Timestamp::from_millisecond(ms)
        .map(|t| {
            t.to_zoned_datetime(zone::display())
                .strftime("%Y-%m-%d %H:%M:%S%.3f%:z")
                .to_string()
        })
        .unwrap_or_default()
}

/// Human-friendly short form for axis labels: picks a precision suited to
/// the span being labelled.
pub fn format_axis(ms: i64, span_ms: i64) -> String {
    let Ok(t) = Timestamp::from_millisecond(ms) else {
        return String::new();
    };
    let format = if span_ms >= 2 * 86_400_000 {
        "%m-%d %H:%M"
    } else if span_ms >= 60_000 {
        "%H:%M:%S"
    } else {
        "%H:%M:%S%.3f"
    };
    t.to_zoned_datetime(zone::display())
        .strftime(format)
        .to_string()
}

/// Current year, used for year-less syslog timestamps.
pub fn current_year() -> i64 {
    Timestamp::now().to_zoned_datetime(zone::calendar()).year() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(s: &str) -> Option<i64> {
        find(s.as_bytes(), 2026).map(|t| t.ms)
    }

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11017);
        assert_eq!(civil_to_ms(2026, 10, 13, 10, 2, 11, 204), 1_791_885_731_204);
    }

    #[test]
    fn iso_variants() {
        let base = civil_to_ms(2026, 10, 13, 10, 2, 11, 204);
        assert_eq!(ms("2026-10-13T10:02:11.204Z info"), Some(base));
        assert_eq!(ms("2026-10-13 10:02:11.204 info"), Some(base));
        assert_eq!(ms("2026-10-13 10:02:11,204 info"), Some(base));
        assert_eq!(ms("2026/10/13 10:02:11.204 info"), Some(base));
        assert_eq!(
            ms("2026-10-13T12:02:11.204+02:00"),
            Some(base),
            "zone offset applied"
        );
        assert_eq!(ms("2026-10-13T05:02:11.204-0500"), Some(base));
        assert_eq!(
            ms("2026-10-13T10:02:11.204567Z"),
            Some(base),
            "micros truncated"
        );
        assert_eq!(
            ms("2026-10-13"),
            Some(civil_to_ms(2026, 10, 13, 0, 0, 0, 0))
        );
    }

    #[test]
    fn clf_and_syslog() {
        let base = civil_to_ms(2026, 10, 13, 18, 55, 36, 0);
        assert_eq!(
            ms(r#"1.2.3.4 - - [13/Oct/2026:13:55:36 -0500] "GET / HTTP/1.1" 200"#),
            Some(base)
        );
        assert_eq!(
            ms("Oct 13 10:02:11 host app[1]: hi"),
            Some(civil_to_ms(2026, 10, 13, 10, 2, 11, 0))
        );
        assert_eq!(
            ms("Oct  3 10:02:11 host app[1]: hi"),
            Some(civil_to_ms(2026, 10, 3, 10, 2, 11, 0))
        );
        assert_eq!(
            ms("Oct 13, 2025 10:02:11 x"),
            Some(civil_to_ms(2025, 10, 13, 10, 2, 11, 0))
        );
    }

    #[test]
    fn epoch_variants() {
        assert_eq!(ms("1791885731 x"), Some(1_791_885_731_000));
        assert_eq!(ms("1791885731.204 x"), Some(1_791_885_731_204));
        assert_eq!(ms("1791885731204 x"), Some(1_791_885_731_204));
        assert_eq!(ms("1791885731204567 x"), Some(1_791_885_731_204));
        assert_eq!(ms("1791885731204567890 x"), Some(1_791_885_731_204));
        assert_eq!(ms("12345 x"), None);
        // Leading punctuation is fine, a word in front is not.
        assert_eq!(ms("[1791885731] x"), Some(1_791_885_731_000));
        assert_eq!(ms("allocated 1073741824 bytes"), None);
        assert_eq!(ms("order 1791885731204 shipped"), None);
        // A dated timestamp is still found after other text.
        assert_eq!(
            ms("host-7 2026-10-13T10:02:11Z up"),
            Some(civil_to_ms(2026, 10, 13, 10, 2, 11, 0))
        );
    }

    #[test]
    fn minutes_without_seconds() {
        let base = civil_to_ms(2026, 10, 13, 10, 30, 0, 0);
        assert_eq!(ms("2026-10-13 10:30 backup started"), Some(base));
        assert_eq!(ms("2026-10-13T10:30Z x"), Some(base));
        assert_eq!(ms("Oct 13 10:30 host cron: x"), Some(base));
        let t = find(b"2026-10-13 10:30 x", 2026).unwrap();
        assert_eq!((t.start, t.end), (0, 16));
        // Not a time: the date alone is used.
        let day = civil_to_ms(2026, 10, 13, 0, 0, 0, 0);
        assert_eq!(ms("2026-10-13 10:301 x"), Some(day));
        assert_eq!(ms("2026-10-13 10:30:x"), Some(day));
        assert_eq!(ms("2026-10-13 25:30 x"), Some(day));
    }

    #[test]
    fn year_after_the_time() {
        let base = civil_to_ms(2025, 10, 13, 10, 2, 11, 123);
        assert_eq!(
            ms("[Tue Oct 13 10:02:11.123456 2025] [core:error] x"),
            Some(base)
        );
        assert_eq!(
            ms("Tue Oct 13 10:02:11 2025"),
            Some(civil_to_ms(2025, 10, 13, 10, 2, 11, 0))
        );
        // A number that starts the message is not a year.
        assert_eq!(
            ms("Oct 13 10:02:11 2025 requests served"),
            Some(civil_to_ms(2026, 10, 13, 10, 2, 11, 0))
        );
    }

    #[test]
    fn a_signed_number_after_the_time_is_not_a_zone() {
        let base = civil_to_ms(2026, 10, 13, 10, 2, 11, 0);
        assert_eq!(ms("2026-10-13 10:02:11 -10 degrees outside"), Some(base));
        assert_eq!(ms("2026-10-13 10:02:11 +10 points"), Some(base));
        // Real offsets, spaced or attached, still apply.
        assert_eq!(ms("2026-10-13 12:02:11 +0200 x"), Some(base));
        assert_eq!(ms("2026-10-13 12:02:11 +02:00 x"), Some(base));
        assert_eq!(ms("2026-10-13T12:02:11+02 x"), Some(base));
    }

    #[test]
    fn colour_codes_around_the_timestamp() {
        let base = civil_to_ms(2026, 10, 13, 10, 2, 11, 0);
        assert_eq!(ms("\x1b[2m2026-10-13 10:02:11\x1b[0m INFO x"), Some(base));
        assert_eq!(ms("\x1b[90m1791885731\x1b[0m x"), Some(1_791_885_731_000));
    }

    #[test]
    fn no_timestamp() {
        assert_eq!(ms("hello world 42"), None);
        assert_eq!(ms("   at com.example.Foo(Foo.java:12)"), None);
        assert_eq!(ms(""), None);
    }

    #[test]
    fn find_span() {
        let t = find(b"[2026-10-13T10:02:11Z] x", 2026).unwrap();
        assert_eq!((t.start, t.end), (1, 21));
    }

    #[test]
    fn user_input() {
        assert!(parse_user("5m").is_some());
        let ten = civil_to_ms(2026, 10, 13, 10, 0, 0, 0);
        assert_eq!(parse_user("2026-10-13 10:00:00"), Some(ten));
        assert_eq!(parse_user("2026-10-13 10:00"), Some(ten));
        // A time alone means today at that time.
        let today = parse_user("today").unwrap();
        assert_eq!(parse_user("10:30"), Some(today + 37_800_000));
        assert_eq!(parse_user("10:30:15"), Some(today + 37_815_000));
        assert_eq!(parse_user("10:3"), None);
        assert_eq!(
            parse_user("2026-10-13T10:00:00Z"),
            Some(civil_to_ms(2026, 10, 13, 10, 0, 0, 0))
        );
        assert_eq!(parse_user("garbage"), None);
    }

    #[test]
    fn formatting_for_display() {
        let t = civil_to_ms(2026, 3, 7, 4, 5, 6, 70);
        assert_eq!(
            format_ms(t, TsDisplay::Iso, None),
            "2026-03-07 04:05:06.070"
        );
        assert_eq!(format_ms(t, TsDisplay::Time, None), "04:05:06.070");
        assert_eq!(format_ms(t - 70, TsDisplay::Time, None), "04:05:06.000");
        assert_eq!(
            format_ms(-1, TsDisplay::Iso, None),
            "1969-12-31 23:59:59.999"
        );
        assert_eq!(
            format_ms(t, TsDisplay::Relative, Some(t - 1_500)),
            "+1.500s"
        );
        assert_eq!(format_ms(t, TsDisplay::Relative, Some(t + 70)), "-0.070s");
        // Local time has the same shape, whatever the zone here is.
        assert_eq!(format_ms(t, TsDisplay::Local, None).len(), 23);
        // Out of range: nothing, not a panic.
        assert_eq!(format_ms(i64::MAX, TsDisplay::Iso, None), "");
        assert_eq!(format_ms(i64::MIN, TsDisplay::Local, None), "");
        assert_eq!(format_axis(i64::MAX, 0), "");
        // Precision follows the span of the axis.
        assert_eq!(format_axis(t, 3 * 86_400_000), "03-07 04:05");
        assert_eq!(format_axis(t, 3_600_000), "04:05:06");
        assert_eq!(format_axis(t, 1_000), "04:05:06.070");
    }

    #[test]
    fn an_instant_as_text_reads_back_the_same() {
        let t = civil_to_ms(2026, 10, 13, 10, 2, 11, 204);
        assert_eq!(format_instant(t), "2026-10-13 10:02:11.204+00:00");
        assert_eq!(parse_user(&format_instant(t)), Some(t));
    }

    #[test]
    fn a_date_without_a_year_is_not_in_the_future() {
        // In January, `Dec 31` lines are from last year.
        const HOUR: i64 = 3_600;
        let now = Timestamp::now().as_second();
        // What a log says at `sec`, read in the year of that moment.
        let read = |sec: i64| {
            let t = Timestamp::from_second(sec).unwrap();
            let line = t.strftime("%b %e %H:%M:%S host app: x").to_string();
            let year = t.to_zoned_datetime(TimeZone::UTC).year() as i64;
            find(line.as_bytes(), year).unwrap().ms / 1000
        };
        let ahead = read(now + 40 * 24 * HOUR);
        assert!(ahead < now, "{ahead}");
        assert_eq!(read(now - 24 * HOUR), now - 24 * HOUR);
        // Local times read as UTC can be some hours ahead.
        assert_eq!(read(now + 12 * HOUR), now + 12 * HOUR);
        // A year in the line always stands.
        let year = current_year();
        let l = format!("Oct 13 10:02:11 {} ", year + 1);
        assert_eq!(
            find(l.trim_end().as_bytes(), year).map(|t| t.ms),
            Some(civil_to_ms(year + 1, 10, 13, 10, 2, 11, 0))
        );
    }
}
