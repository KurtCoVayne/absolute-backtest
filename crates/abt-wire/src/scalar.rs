//! The scalar types of every relation (D-2.1): an instrument id, a time in
//! nanoseconds since the Unix epoch (A-D7), a label code, a sequence number.
//! `Num` is `f64` and `Count` is `i64`; their dimensions are schema metadata,
//! never a runtime tag.

use std::fmt;

use serde::{Deserialize, Serialize};

/// An instrument id, assigned by the data layer's registry and never reused
/// (D-2.4).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Entity(pub u64);

/// A code into the registry's label dictionary (D-2.5).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Label(pub u32);

/// A position in a stream, monotone and gap-free per stream (A-D10, D-5.1).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seq(pub u64);

/// Nanoseconds since the Unix epoch, UTC (A-D7). The range of `i64` is the
/// years 1678 to 2262.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Time(pub i64);

pub const NANOS_PER_SECOND: i64 = 1_000_000_000;
pub const NANOS_PER_MINUTE: i64 = 60 * NANOS_PER_SECOND;
pub const NANOS_PER_HOUR: i64 = 3_600 * NANOS_PER_SECOND;
pub const NANOS_PER_DAY: i64 = 86_400 * NANOS_PER_SECOND;

impl Time {
    pub fn from_secs(s: i64) -> Time {
        Time(s * NANOS_PER_SECOND)
    }

    /// The ISO-8601 rendering with nanoseconds that `--json` prints (P-6):
    /// `2024-01-08T10:30:00.000000000Z`.
    pub fn iso(self) -> String {
        let days = self.0.div_euclid(NANOS_PER_DAY);
        let rem = self.0.rem_euclid(NANOS_PER_DAY);
        let (y, m, d) = civil_from_days(days);
        let secs = rem / NANOS_PER_SECOND;
        let nanos = rem % NANOS_PER_SECOND;
        format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z", y, m, d, secs / 3600, (secs % 3600) / 60, secs % 60, nanos)
    }

    /// Parses `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM[:SS[.fffffffff]]` with an
    /// optional `Z`; the inverse of [`Time::iso`] and of the date forms the
    /// command line takes.
    pub fn parse_iso(s: &str) -> Option<Time> {
        let s = s.strip_suffix('Z').unwrap_or(s);
        let (date, clock) = match s.split_once(['T', ' ']) {
            Some((d, c)) => (d, Some(c)),
            None => (s, None),
        };
        let mut parts = date.splitn(3, '-');
        let y: i64 = parts.next()?.parse().ok()?;
        let m: u32 = parts.next()?.parse().ok()?;
        let d: u32 = parts.next()?.parse().ok()?;
        if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
            return None;
        }
        let mut t = days_from_civil(y, m, d) * NANOS_PER_DAY;
        if let Some(c) = clock {
            let (hms, frac) = match c.split_once('.') {
                Some((a, f)) => (a, Some(f)),
                None => (c, None),
            };
            let mut it = hms.split(':');
            let h: i64 = it.next()?.parse().ok()?;
            let mi: i64 = it.next()?.parse().ok()?;
            let sec: i64 = it.next().map(|x| x.parse().ok()).unwrap_or(Some(0))?;
            if it.next().is_some() || h > 23 || mi > 59 || sec > 59 {
                return None;
            }
            t += (h * 3600 + mi * 60 + sec) * NANOS_PER_SECOND;
            if let Some(f) = frac {
                if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let scale = 10i64.pow(9 - f.len() as u32);
                t += f.parse::<i64>().ok()? * scale;
            }
        }
        Some(Time(t))
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.iso())
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The proleptic Gregorian date of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// `t` moved by `months` civil months, the day clamped to the month's last
/// and the clock kept: what a calendar duration's month part means, for the
/// kernel's windows and the data layer's alike (one implementation, A-D2).
pub fn add_months(t: i64, months: i64) -> i64 {
    if months == 0 {
        return t;
    }
    let days = t.div_euclid(NANOS_PER_DAY);
    let clock = t - days * NANOS_PER_DAY;
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m as i64 - 1) + months;
    let ny = total.div_euclid(12);
    let nm = (total - ny * 12) as u32 + 1;
    days_from_civil(ny, nm, d.min(days_in_month(ny, nm))) * NANOS_PER_DAY + clock
}

/// `YYYY-MM-DD`, optionally followed by ` HH:MM[:SS[.fffffffff]]` or
/// `THH:MM[:SS[.fffffffff]]`, as nanoseconds since the epoch; what every
/// layer reads a written time with (A-D2).
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = if s.len() > 10 { (s.get(..10)?, Some(s.get(11..)?.trim())) } else { (s, None) };
    let mut it = date.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() || !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    let mut t = days_from_civil(y, m, d) * NANOS_PER_DAY;
    if let Some(time) = time {
        let time = time.trim_end_matches('Z');
        let mut parts = time.split(':');
        let h: i64 = parts.next()?.parse().ok()?;
        let mi: i64 = parts.next()?.parse().ok()?;
        let (sec, frac) = match parts.next() {
            Some(x) => match x.split_once('.') {
                Some((s, f)) => (s.parse::<i64>().ok()?, Some(f)),
                None => (x.parse::<i64>().ok()?, None),
            },
            None => (0, None),
        };
        if h > 23 || mi > 59 || sec > 59 {
            return None;
        }
        t += h * NANOS_PER_HOUR + mi * NANOS_PER_MINUTE + sec * NANOS_PER_SECOND;
        if let Some(f) = frac {
            if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            t += f.parse::<i64>().ok()? * 10i64.pow(9 - f.len() as u32);
        }
    }
    Some(t)
}

/// `t − δ` for a calendar duration of `months`, `days` and `nanos`: months
/// first (civil, the day clamped), then the fixed parts.
pub fn sub_duration(t: i64, months: i64, days: i64, nanos: i64) -> i64 {
    add_months(t, -months) - days * NANOS_PER_DAY - nanos
}

/// `t + δ`, the forward form of [`sub_duration`].
pub fn add_duration(t: i64, months: i64, days: i64, nanos: i64) -> i64 {
    add_months(t, months) + days * NANOS_PER_DAY + nanos
}

/// The days (since the epoch) New York's daylight time starts and ends in
/// year `y` under the US rules: the second Sunday of March to the first
/// Sunday of November since 2007, the first Sunday of April to the last of
/// October from 1987, the last Sunday of April to the last of October from
/// 1967 (from January 6 in 1974 and February 23 in 1975); none before.
fn new_york_daylight(y: i64) -> Option<(i64, i64)> {
    // The Sunday on or after a date; 1970-01-01 was a Thursday, so
    // (x + 4) mod 7 is 0 on a Sunday.
    let sunday_from = |m: u32, d: u32| {
        let x = days_from_civil(y, m, d);
        x + (7 - (x + 4).rem_euclid(7)) % 7
    };
    let last_sunday = |m: u32| sunday_from(m, days_in_month(y, m) - 6);
    match y {
        _ if y >= 2007 => Some((sunday_from(3, 8), sunday_from(11, 1))),
        _ if y >= 1987 => Some((sunday_from(4, 1), last_sunday(10))),
        1974 => Some((days_from_civil(1974, 1, 6), last_sunday(10))),
        1975 => Some((days_from_civil(1975, 2, 23), last_sunday(10))),
        _ if y >= 1967 => Some((last_sunday(4), last_sunday(10))),
        _ => None,
    }
}

/// How far New York's clock is behind UTC on a civil day (days since the
/// epoch), in nanoseconds: four hours in daylight time, five otherwise, as
/// it is from the day's 02:00 on (the hour the clock changes at). The
/// futures adapter places its daily break with it (ERRATA E-176).
pub fn new_york_offset_on(day: i64) -> i64 {
    let (y, _, _) = civil_from_days(day);
    match new_york_daylight(y) {
        Some((start, end)) if start <= day && day < end => 4 * NANOS_PER_HOUR,
        _ => 5 * NANOS_PER_HOUR,
    }
}

/// How far New York's clock is behind UTC at the instant `t`: daylight time
/// starts at 02:00 standard time (07:00 UTC) and ends at 02:00 daylight
/// time (06:00 UTC).
pub fn new_york_offset_at(t: i64) -> i64 {
    let (y, _, _) = civil_from_days(t.div_euclid(NANOS_PER_DAY));
    match new_york_daylight(y) {
        Some((start, end)) if start * NANOS_PER_DAY + 7 * NANOS_PER_HOUR <= t && t < end * NANOS_PER_DAY + 6 * NANOS_PER_HOUR => 4 * NANOS_PER_HOUR,
        _ => 5 * NANOS_PER_HOUR,
    }
}

/// The session break a trade date turns at: 17:45 in New York, the
/// futures adapter's default break (ERRATA E-108), inside CME Globex's
/// daily pause.
pub const TRADE_DATE_BREAK: i64 = 17 * NANOS_PER_HOUR + 45 * NANOS_PER_MINUTE;

/// The trade date of a bar at `t` (ERRATA E-219), as days since the epoch:
/// the New York date of `t` moved past the session break, `t + 6h15m`. A
/// Globex session that opens at 18:00 New York is the next date's, and
/// one that closes at 17:00 its own. A daily bar labelled at its date's
/// 00:00 UTC has its UTC date, and so has a bar from 00:00 to 21:44 UTC.
/// The key is monotone in `t`: New York's date never steps back (its clock
/// repeats 01:00 to 02:00, inside one date).
pub fn trade_day(t: i64) -> i64 {
    let moved = t.saturating_add(NANOS_PER_DAY - TRADE_DATE_BREAK);
    moved.saturating_sub(new_york_offset_at(moved)).div_euclid(NANOS_PER_DAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_round_trips_with_nanoseconds() {
        for t in [0i64, 1, -1, 1_704_706_200 * NANOS_PER_SECOND + 123_456_789, -86_400 * NANOS_PER_SECOND * 365 * 250] {
            let s = Time(t).iso();
            assert_eq!(Time::parse_iso(&s), Some(Time(t)), "{}", s);
        }
        assert_eq!(Time::from_secs(1_704_706_200).iso(), "2024-01-08T09:30:00.000000000Z");
        assert_eq!(Time::parse_iso("2024-01-08"), Some(Time::from_secs(1_704_672_000)));
        assert_eq!(Time::parse_iso("2024-01-08T09:30"), Some(Time::from_secs(1_704_706_200)));
        assert_eq!(Time::parse_iso("2024-02-30"), None);
        assert_eq!(Time::parse_iso("2024-01-08T09:30:00.5"), Some(Time(1_704_706_200 * NANOS_PER_SECOND + 500_000_000)));
    }

    fn day(s: &str) -> i64 {
        parse_timestamp(s).unwrap().div_euclid(NANOS_PER_DAY)
    }

    #[test]
    fn new_yorks_clock_follows_the_us_rules() {
        let at = |s: &str| new_york_offset_at(parse_timestamp(s).unwrap()) / NANOS_PER_HOUR;
        // 2024: from 2024-03-10 07:00 UTC to 2024-11-03 06:00 UTC.
        assert_eq!((at("2024-03-10T06:59:59"), at("2024-03-10T07:00:00")), (5, 4));
        assert_eq!((at("2024-11-03T05:59:59"), at("2024-11-03T06:00:00")), (4, 5));
        // 2006: the first Sunday of April to the last of October.
        assert_eq!((at("2006-04-02T06:00:00"), at("2006-04-02T08:00:00")), (5, 4));
        assert_eq!((at("2006-10-29T05:00:00"), at("2006-10-29T07:00:00")), (4, 5));
        assert_eq!((at("1980-04-27T08:00:00"), at("1980-04-20T08:00:00")), (4, 5));
        assert_eq!(at("1960-07-01"), 5);
        // A day's offset from its 02:00, for the adapter's break.
        assert_eq!(new_york_offset_on(day("2024-03-10")) / NANOS_PER_HOUR, 4);
        assert_eq!(new_york_offset_on(day("2024-03-09")) / NANOS_PER_HOUR, 5);
        assert_eq!(new_york_offset_on(day("2024-11-03")) / NANOS_PER_HOUR, 5);
    }

    #[test]
    fn a_trade_date_turns_at_the_session_break_in_new_york() {
        let td = |s: &str| trade_day(parse_timestamp(s).unwrap());
        // A Sunday-evening open is Monday's, in winter (23:00 UTC is 18:00
        // New York) and in summer (22:00 UTC).
        assert_eq!(td("2024-01-07T23:01:00"), day("2024-01-08"));
        assert_eq!(td("2024-06-02T22:01:00"), day("2024-06-03"));
        // The close is its own date's: 17:00 New York.
        assert_eq!(td("2024-01-08T22:00:00"), day("2024-01-08"));
        assert_eq!(td("2024-06-03T21:00:00"), day("2024-06-03"));
        // 17:45 New York turns the date; a minute before does not.
        assert_eq!(td("2024-01-08T22:44:00"), day("2024-01-08"));
        assert_eq!(td("2024-01-08T22:45:00"), day("2024-01-09"));
        assert_eq!(td("2024-06-03T21:45:00"), day("2024-06-04"));
        // A month and a year turn inside a session.
        assert_eq!(td("2024-03-31T22:01:00"), day("2024-04-01"));
        assert_eq!(td("2023-12-31T23:01:00"), day("2024-01-01"));
        // Equities keep their UTC dates: a daily bar at its date's 00:00
        // UTC, and the minutes from 09:00 to 21:30 UTC, every day of
        // thirty years, either side of every change of New York's clock.
        for d in day("1995-01-01")..=day("2026-12-31") {
            let midnight = d * NANOS_PER_DAY;
            assert_eq!(trade_day(midnight), d);
            for m in (9 * 60..=21 * 60 + 30).step_by(15) {
                assert_eq!(trade_day(midnight + m * NANOS_PER_MINUTE), d, "{}", Time(midnight + m * NANOS_PER_MINUTE).iso());
            }
        }
        // Monotone: never a step back, minute by minute across both
        // changes of the clock.
        let mut t = parse_timestamp("2024-03-08").unwrap();
        let mut last = trade_day(t);
        while t < parse_timestamp("2024-11-06").unwrap() {
            t += NANOS_PER_MINUTE;
            let k = trade_day(t);
            assert!(k == last || k == last + 1, "{}", Time(t).iso());
            last = k;
        }
    }
}
