//! Routine schedules: natural phrases (`every 30m`, `hourly`, `daily 09:00`, `weekdays 09:00`, `mon 09:00`, `manual`)
//! and standard 5-field cron expressions evaluated in local time or a named timezone.
//! Schedule expression semantics inspired by quaresc/cockpit (MIT License); see THIRD_PARTY_NOTICES.md.

use std::str::FromStr;

use chrono::{Datelike, Duration, FixedOffset, Local, NaiveDateTime, TimeZone, Timelike};
use chrono_tz::Tz;

const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// How a routine is scheduled to run.
#[derive(Clone, Debug, PartialEq)]
pub enum When {
    /// Only runs when triggered manually.
    Manual,
    /// Runs every `N` seconds after the previous run started.
    Every(u64),
    /// Runs on matching wall-clock minutes of one or more 5-field cron expressions.
    Cron(Vec<Cron>),
}

/// Time zone used when evaluating cron expressions.
#[derive(Clone, Debug, PartialEq)]
pub enum Zone {
    Local,
    Named(Tz),
    Fixed(FixedOffset),
}

impl Zone {
    /// Parses an empty string / `local` as local time, an IANA zone name, or an explicit `±HH:MM` offset.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("local") {
            return Ok(Self::Local);
        }
        if s.eq_ignore_ascii_case("utc") || s.eq_ignore_ascii_case("z") {
            return Ok(Self::Fixed(
                FixedOffset::east_opt(0).expect("valid UTC offset"),
            ));
        }
        if let Ok(tz) = Tz::from_str(s) {
            return Ok(Self::Named(tz));
        }
        if let Some(offset) = parse_offset(s) {
            return Ok(Self::Fixed(offset));
        }
        Err(format!("unknown timezone {s:?}"))
    }

    /// Converts a Unix millisecond timestamp into a naive wall-clock date/time in this zone.
    pub fn wall(&self, epoch_ms: u64) -> NaiveDateTime {
        let secs = (epoch_ms / 1000) as i64;
        let nsecs = ((epoch_ms % 1000) * 1_000_000) as u32;
        let utc = chrono::DateTime::from_timestamp(secs, nsecs).unwrap_or_default();
        match self {
            Self::Local => utc.with_timezone(&Local).naive_local(),
            Self::Named(tz) => utc.with_timezone(tz).naive_local(),
            Self::Fixed(off) => utc.with_timezone(off).naive_local(),
        }
    }

    /// Converts a naive wall-clock date/time in this zone to Unix milliseconds.
    pub fn epoch_ms(&self, at: NaiveDateTime) -> Option<u64> {
        let convert = |dt: NaiveDateTime| match self {
            Self::Local => Local
                .from_local_datetime(&dt)
                .earliest()
                .map(|t| t.timestamp_millis()),
            Self::Named(tz) => tz
                .from_local_datetime(&dt)
                .earliest()
                .map(|t| t.timestamp_millis()),
            Self::Fixed(off) => off
                .from_local_datetime(&dt)
                .earliest()
                .map(|t| t.timestamp_millis()),
        };
        (0..=180)
            .find_map(|m| convert(at + Duration::minutes(m)))
            .map(|ms| ms.max(0) as u64)
    }
}

fn parse_offset(s: &str) -> Option<FixedOffset> {
    let sign = match s.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let rest = &s[1..];
    let (h, m) = match rest.split_once(':') {
        Some((h, m)) => (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?),
        None => (rest.parse::<i32>().ok()?, 0),
    };
    if h > 23 || m > 59 {
        return None;
    }
    FixedOffset::east_opt(sign * (h * 3600 + m * 60))
}

/// Bitset-backed 5-field cron schedule.
#[derive(Clone, Debug, PartialEq)]
pub struct Cron {
    minutes: u64,
    hours: u32,
    days: u32,
    months: u16,
    weekdays: u8,
    any_day: bool,
    any_weekday: bool,
}

fn parse_field(text: &str, min: u32, max: u32) -> Result<u64, String> {
    let mut bits = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (
                r,
                s.parse::<u32>()
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or_else(|| format!("bad step in {part:?}"))?,
            ),
            None => (part, 1),
        };
        let num = |s: &str| {
            s.parse::<u32>()
                .ok()
                .filter(|n| (min..=max).contains(n))
                .ok_or_else(|| format!("{s:?} is not between {min} and {max}"))
        };
        let (from, to) = match range {
            "*" => (min, max),
            _ => match range.split_once('-') {
                Some((a, b)) => (num(a)?, num(b)?),
                None if step > 1 => (num(range)?, max),
                None => (num(range)?, num(range)?),
            },
        };
        if from > to {
            return Err(format!("{part:?} runs backwards"));
        }
        for n in (from..=to).step_by(step as usize) {
            bits |= 1u64 << n;
        }
    }
    Ok(bits)
}

impl Cron {
    /// Parses a standard 5-field cron expression (`min hour dom month dow`, with 0 or 7 = Sunday).
    pub fn parse(text: &str) -> Result<Self, String> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err("cron takes 5 fields: minute hour day month weekday".into());
        };
        let mut weekdays = parse_field(weekday, 0, 7)?;
        if weekdays & (1 << 7) != 0 {
            weekdays = (weekdays | 1) & 0x7f;
        }
        Ok(Self {
            minutes: parse_field(minute, 0, 59)?,
            hours: parse_field(hour, 0, 23)? as u32,
            days: parse_field(day, 1, 31)? as u32,
            months: parse_field(month, 1, 12)? as u16,
            weekdays: weekdays as u8,
            any_day: day == "*",
            any_weekday: weekday == "*",
        })
    }

    fn at_times(times: &[(u32, u32)], weekdays: u8) -> Vec<Self> {
        times
            .iter()
            .map(|(h, m)| Self {
                minutes: 1u64 << m,
                hours: 1u32 << h,
                days: u32::MAX,
                months: u16::MAX,
                weekdays,
                any_day: true,
                any_weekday: weekdays == 0x7f,
            })
            .collect()
    }

    /// Returns whether `dt` matches this cron expression.
    pub fn matches(&self, dt: NaiveDateTime) -> bool {
        let min_ok = (self.minutes & (1u64 << dt.minute())) != 0;
        let hour_ok = (self.hours & (1u32 << dt.hour())) != 0;
        let month_ok = (self.months & (1u16 << dt.month())) != 0;
        if !(min_ok && hour_ok && month_ok) {
            return false;
        }
        let dom_ok = (self.days & (1u32 << dt.day())) != 0;
        let dow = dt.weekday().num_days_from_sunday();
        let dow_ok = (self.weekdays & (1u8 << dow)) != 0;
        match (self.any_day, self.any_weekday) {
            (true, true) => true,
            (true, false) => dow_ok,
            (false, true) => dom_ok,
            (false, false) => dom_ok || dow_ok,
        }
    }
}

/// Parses a duration phrase like `30m`, `2h`, `1d`, `45s` into seconds.
pub fn parse_duration_secs(raw: &str) -> Option<u64> {
    let s = raw.trim().to_lowercase();
    let s = s.strip_prefix("every").map(str::trim).unwrap_or(&s);
    if s.is_empty() {
        return None;
    }
    let split = s.find(|c: char| !c.is_ascii_digit())?;
    let n: u64 = s[..split].parse().ok()?;
    if n == 0 {
        return None;
    }
    let unit = s[split..].trim();
    let mult = match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        _ => return None,
    };
    n.checked_mul(mult)
}

fn parse_hm(raw: &str) -> Option<(u32, u32)> {
    let (h, m) = raw.trim().split_once(':')?;
    let h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    (h <= 23 && m <= 59).then_some((h, m))
}

fn parse_times(parts: &[&str]) -> Result<Vec<(u32, u32)>, String> {
    if parts.is_empty() {
        return Ok(vec![(9, 0)]);
    }
    parts
        .iter()
        .map(|p| {
            parse_hm(p.trim_end_matches(','))
                .ok_or_else(|| format!("bad time {p:?} (expected HH:MM)"))
        })
        .collect()
}

/// Parses a routine `when` field into a `When` schedule.
pub fn parse_when(raw: &str) -> Result<When, String> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("manual") || s.eq_ignore_ascii_case("by hand") {
        return Ok(When::Manual);
    }
    let lower = s.to_lowercase();
    if lower == "hourly" {
        return Ok(When::Every(3600));
    }
    if lower.starts_with("every ") {
        let secs =
            parse_duration_secs(&lower).ok_or_else(|| format!("cannot parse interval {s:?}"))?;
        if secs < 60 {
            return Err("interval must be at least 1 minute".into());
        }
        return Ok(When::Every(secs));
    }
    let parts: Vec<&str> = lower.split_whitespace().collect();
    if parts.len() == 5 && Cron::parse(&lower).is_ok() {
        return Ok(When::Cron(vec![Cron::parse(&lower)?]));
    }
    match parts.first().copied() {
        Some("daily") => {
            let times = parse_times(&parts[1..])?;
            return Ok(When::Cron(Cron::at_times(&times, 0x7f)));
        }
        Some("weekdays") => {
            let times = parse_times(&parts[1..])?;
            return Ok(When::Cron(Cron::at_times(&times, 0b011_1110)));
        }
        Some("weekends") => {
            let times = parse_times(&parts[1..])?;
            return Ok(When::Cron(Cron::at_times(&times, 0b100_0001)));
        }
        Some(day_word) => {
            let mut mask = 0u8;
            let mut matched = true;
            for tok in day_word.split(',') {
                let key = tok.get(..3).unwrap_or(tok);
                if let Some(idx) = DAYS.iter().position(|d| *d == key) {
                    mask |= 1u8 << idx;
                } else {
                    matched = false;
                    break;
                }
            }
            if matched && mask != 0 {
                let times = parse_times(&parts[1..])?;
                return Ok(When::Cron(Cron::at_times(&times, mask)));
            }
        }
        None => {}
    }
    Cron::parse(&lower).map(|c| When::Cron(vec![c]))
}

/// Computes up to `count` upcoming run timestamps (Unix ms) strictly after `from_ms`.
pub fn next_runs(when: &When, zone: &Zone, from_ms: u64, count: usize) -> Vec<u64> {
    if count == 0 {
        return Vec::new();
    }
    match when {
        When::Manual => Vec::new(),
        When::Every(secs) => {
            let step = secs.saturating_mul(1000);
            (1..=count as u64)
                .map(|i| from_ms.saturating_add(step * i))
                .collect()
        }
        When::Cron(crons) => {
            let mut out = Vec::with_capacity(count);
            let start_wall = zone.wall(from_ms);
            // Advance to next whole minute.
            let mut cursor = start_wall
                .with_second(0)
                .and_then(|d| d.with_nanosecond(0))
                .unwrap_or(start_wall)
                + Duration::minutes(1);
            // Bound search to 400 days so invalid combinations never loop forever.
            let limit = cursor + Duration::days(400);
            while cursor <= limit && out.len() < count {
                if crons.iter().any(|c| c.matches(cursor))
                    && let Some(ms) = zone.epoch_ms(cursor)
                    && ms > from_ms
                {
                    out.push(ms);
                }
                cursor += Duration::minutes(1);
            }
            out
        }
    }
}

/// Result of checking whether a routine is currently due to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    Waiting,
    /// Due right now for the scheduled timestamp (Unix ms).
    Now(u64),
    /// Missed a scheduled timestamp past the allowed catch-up window.
    Missed(u64),
}

/// Determines whether a routine with schedule `when` is due at `now_ms`, given its `last_check_ms`
/// (the last run or missed timestamp) and allowed `catch_up_mins` grace window.
pub fn check_due(when: &When, zone: &Zone, last_ms: u64, now_ms: u64, catch_up_mins: u64) -> Due {
    const ON_TIME_MS: u64 = 120_000;
    match when {
        When::Manual => Due::Waiting,
        When::Every(secs) => {
            let step = secs.saturating_mul(1000);
            if last_ms == 0 {
                return Due::Waiting;
            }
            let target = last_ms.saturating_add(step);
            if now_ms >= target {
                Due::Now(target)
            } else {
                Due::Waiting
            }
        }
        When::Cron(_) => {
            if last_ms == 0 || last_ms >= now_ms {
                return Due::Waiting;
            }
            let upcoming = next_runs(when, zone, last_ms, 1);
            let Some(&scheduled) = upcoming.first() else {
                return Due::Waiting;
            };
            if scheduled > now_ms {
                return Due::Waiting;
            }
            let late_ms = now_ms.saturating_sub(scheduled);
            let grace_ms = ON_TIME_MS.max(catch_up_mins.saturating_mul(60_000));
            if late_ms <= grace_ms {
                Due::Now(scheduled)
            } else {
                Due::Missed(scheduled)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_natural_and_cron_schedules() {
        assert_eq!(parse_when("manual").unwrap(), When::Manual);
        assert_eq!(parse_when("hourly").unwrap(), When::Every(3600));
        assert_eq!(parse_when("every 30m").unwrap(), When::Every(1800));
        assert!(parse_when("every 10s").is_err());
        assert!(matches!(
            parse_when("weekdays 09:00").unwrap(),
            When::Cron(_)
        ));
        assert!(matches!(
            parse_when("mon,wed,fri 08:30").unwrap(),
            When::Cron(_)
        ));
        assert!(matches!(parse_when("0 9 * * 1-5").unwrap(), When::Cron(_)));
    }

    #[test]
    fn computes_next_cron_run_in_utc() {
        let when = parse_when("daily 09:00").unwrap();
        let zone = Zone::parse("UTC").unwrap();
        // 2026-12-16 08:30:00 UTC
        let base = chrono::DateTime::parse_from_rfc3339("2026-12-16T08:30:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let next = next_runs(&when, &zone, base, 2);
        let expected_1 = chrono::DateTime::parse_from_rfc3339("2026-12-16T09:00:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let expected_2 = chrono::DateTime::parse_from_rfc3339("2026-12-17T09:00:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        assert_eq!(next, vec![expected_1, expected_2]);
    }

    #[test]
    fn due_respects_catch_up_window() {
        let when = parse_when("daily 09:00").unwrap();
        let zone = Zone::parse("UTC").unwrap();
        let last = chrono::DateTime::parse_from_rfc3339("2026-12-16T08:00:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let on_time = chrono::DateTime::parse_from_rfc3339("2026-12-16T09:01:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let late_ok = chrono::DateTime::parse_from_rfc3339("2026-12-16T10:30:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let missed = chrono::DateTime::parse_from_rfc3339("2026-12-16T13:00:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        let scheduled = chrono::DateTime::parse_from_rfc3339("2026-12-16T09:00:00Z")
            .unwrap()
            .timestamp_millis() as u64;
        assert_eq!(
            check_due(&when, &zone, last, on_time, 0),
            Due::Now(scheduled)
        );
        assert_eq!(
            check_due(&when, &zone, last, late_ok, 120),
            Due::Now(scheduled)
        );
        assert_eq!(
            check_due(&when, &zone, last, missed, 120),
            Due::Missed(scheduled)
        );
    }
}
