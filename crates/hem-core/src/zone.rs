//! The time zone of timestamps that do not name one.
//!
//! `2026-10-13 10:02:11` does not say where.  hem takes such a time for UTC
//! unless a [`Zone`] is set, process-wide and once, before the first source
//! is opened: the parser needs it for every line, on every thread.

use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

use jiff::{tz::TimeZone, Timestamp};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A zone as the user names it: `local`, `utc` or an offset like `+02:00`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Zone {
    /// The zone of this computer, daylight saving time included.
    Local,
    /// A fixed offset, in minutes east of UTC.
    Fixed(i32),
}

impl Zone {
    pub const UTC: Zone = Zone::Fixed(0);
}

impl FromStr for Zone {
    type Err = Error;

    fn from_str(s: &str) -> Result<Zone> {
        let t = s.trim();
        if t.eq_ignore_ascii_case("local") {
            return Ok(Zone::Local);
        }
        if t.eq_ignore_ascii_case("utc") {
            return Ok(Zone::UTC);
        }
        match crate::timestamp::parse_zone(t.as_bytes(), 0) {
            (Some(ms), end) if end == t.len() => Ok(Zone::Fixed((ms / 60_000) as i32)),
            _ => Err(Error::BadZone(s.to_string())),
        }
    }
}

impl fmt::Display for Zone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Zone::Local => f.write_str("local"),
            Zone::UTC => f.write_str("utc"),
            Zone::Fixed(m) => {
                let sign = if m < 0 { '-' } else { '+' };
                write!(f, "{sign}{:02}:{:02}", m.abs() / 60, m.abs() % 60)
            }
        }
    }
}

impl TryFrom<String> for Zone {
    type Error = Error;
    fn try_from(s: String) -> Result<Zone> {
        s.parse()
    }
}

impl From<Zone> for String {
    fn from(z: Zone) -> String {
        z.to_string()
    }
}

/// A zone made ready for the parser.
#[derive(Debug)]
struct Active {
    zone: Zone,
    tz: TimeZone,
    offsets: Offsets,
}

static ACTIVE: OnceLock<Active> = OnceLock::new();

/// Read timestamps without a zone as being in `zone`.  The first call in a
/// process wins; make it before opening a source.
pub fn set(zone: Zone) -> Result<()> {
    let tz = match zone {
        Zone::Local => TimeZone::try_system().map_err(|e| Error::NoLocalZone(e.to_string()))?,
        Zone::Fixed(m) => jiff::tz::Offset::from_seconds(m * 60)
            .map_err(|_| Error::BadZone(zone.to_string()))?
            .to_time_zone(),
    };
    let offsets = Offsets::new(&tz);
    let _ = ACTIVE.set(Active { zone, tz, offsets });
    Ok(())
}

/// The zone that was [`set`], if any.
pub fn current() -> Option<Zone> {
    ACTIVE.get().map(|a| a.zone)
}

/// The zone to show times in, so that they look like the ones in the log.
pub(crate) fn display() -> TimeZone {
    ACTIVE.get().map_or(TimeZone::UTC, |a| a.tz.clone())
}

/// The zone whose date is today's.  Without a zone set that is the local
/// one: hem then compares times as they are written, and a log written
/// here has the local date in it.
pub(crate) fn calendar() -> TimeZone {
    ACTIVE.get().map_or_else(TimeZone::system, |a| a.tz.clone())
}

/// Offset from UTC in milliseconds for a clock reading without a zone,
/// given as if it were UTC.
#[inline]
pub(crate) fn offset_ms(wall_ms: i64) -> i64 {
    ACTIVE.get().map_or(0, |a| a.offsets.at(wall_ms))
}

/// The offsets of a zone by clock reading.  This runs for every line of a
/// log, so they are worked out once, for all years the parser accepts.
#[derive(Debug)]
struct Offsets(Vec<(i64, i64)>);

impl Offsets {
    fn new(tz: &TimeZone) -> Self {
        // 1970-01-01 and 2201-01-01.
        let start = Timestamp::UNIX_EPOCH;
        let end = Timestamp::from_second(7_289_654_400).unwrap_or(Timestamp::MAX);
        let ms = |o: jiff::tz::Offset| o.seconds() as i64 * 1000;
        let mut before = ms(tz.to_offset(start));
        let mut table = vec![(i64::MIN, before)];
        for t in tz.following(start).take_while(|t| t.timestamp() < end) {
            let after = ms(t.offset());
            if after != before {
                // Clocks going back show an hour twice: take the first.
                // Going forward they skip one: read it as if they had not.
                // Either way the old offset holds until the later reading.
                let at = t.timestamp().as_millisecond() + before.max(after);
                table.push((at, after));
                before = after;
            }
        }
        Offsets(table)
    }

    fn at(&self, wall_ms: i64) -> i64 {
        let i = self.0.partition_point(|&(from, _)| from <= wall_ms);
        self.0[i.saturating_sub(1)].1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::civil_to_ms;

    #[test]
    fn names_and_offsets() {
        for (text, zone, shown) in [
            ("local", Zone::Local, "local"),
            ("UTC", Zone::UTC, "utc"),
            ("Z", Zone::UTC, "utc"),
            ("+02:00", Zone::Fixed(120), "+02:00"),
            ("-0330", Zone::Fixed(-210), "-03:30"),
            ("+05", Zone::Fixed(300), "+05:00"),
        ] {
            let z: Zone = text.parse().unwrap();
            assert_eq!((z, z.to_string().as_str()), (zone, shown), "{text}");
            assert_eq!(shown.parse::<Zone>().unwrap(), zone);
        }
        for bad in ["", "CEST", "2", "+2:00", "+02:00x", "+25:00", "--plain"] {
            let err = bad.parse::<Zone>().unwrap_err().to_string();
            assert!(err.contains("+02:00"), "{err}");
        }
    }

    #[test]
    fn offsets_follow_daylight_saving_time() {
        let tz = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        let o = Offsets::new(&tz);
        let hours = |mo, d, h, mi| o.at(civil_to_ms(2026, mo, d, h, mi, 0, 0)) / 3_600_000;
        assert_eq!(hours(1, 15, 12, 0), -5);
        assert_eq!(hours(7, 15, 12, 0), -4);
        // 8 March: 02:00 to 03:00 does not exist.
        assert_eq!(hours(3, 8, 1, 59), -5);
        assert_eq!(hours(3, 8, 2, 30), -5);
        assert_eq!(hours(3, 8, 3, 0), -4);
        // 1 November: 01:00 to 02:00 comes twice.
        assert_eq!(hours(11, 1, 1, 30), -4);
        assert_eq!(hours(11, 1, 2, 0), -5);
        // As far ahead as the parser goes.
        assert_eq!(o.at(civil_to_ms(2200, 7, 1, 0, 0, 0, 0)), -4 * 3_600_000);
    }

    /// The table has to agree with jiff's own conversion, also for zones
    /// with an unusual past.  (Not every system has the named ones.)
    #[test]
    fn offsets_agree_with_the_library() {
        let named = [
            "America/New_York",
            "Europe/London",
            "Africa/Casablanca",
            "Australia/Lord_Howe",
            "Pacific/Apia",
        ];
        let zones = named
            .iter()
            .filter_map(|n| TimeZone::get(n).ok())
            .chain(TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").ok());
        for tz in zones {
            let o = Offsets::new(&tz);
            // Every 7 hours and 13 minutes from 1970 on.
            for i in 0..90_000i64 {
                let wall = i * 26_000_000 + 86_400_000;
                let civil = TimeZone::UTC.to_datetime(Timestamp::from_millisecond(wall).unwrap());
                let there = civil.to_zoned_datetime(tz.clone()).unwrap();
                assert_eq!(
                    wall - o.at(wall),
                    there.timestamp().as_millisecond(),
                    "{civil} in {tz:?}"
                );
            }
        }
    }
}
