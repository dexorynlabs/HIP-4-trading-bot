//! Small dependency-free helpers: clocks and UTC calendar math.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (H. Hinnant).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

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

/// Parse Hyperliquid outcome timestamps: `YYYYMMDD-HHMM` (UTC) -> unix ms.
pub fn parse_hl_time(s: &str) -> Option<u64> {
    let s = s.trim();
    let (date, time) = s.split_once('-').unwrap_or((s, "0000"));
    if date.len() != 8 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y: i64 = date[0..4].parse().ok()?;
    let mo: u32 = date[4..6].parse().ok()?;
    let d: u32 = date[6..8].parse().ok()?;
    let (hh, mm): (u64, u64) = match time.len() {
        4 => (time[0..2].parse().ok()?, time[2..4].parse().ok()?),
        6 => (time[0..2].parse().ok()?, time[2..4].parse().ok()?), // HHMMSS: ignore seconds
        _ => return None,
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || hh > 23 || mm > 59 {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    if days < 0 {
        return None;
    }
    Some((days as u64 * 86_400 + hh * 3600 + mm * 60) * 1000)
}

/// `YYYY-MM-DD HH:MM UTC`
pub fn fmt_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let sod = secs % 86_400;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", sod / 3600, (sod % 3600) / 60)
}

/// Compact human duration: `1d04h`, `2h05m`, `3m20s`, `45s`, `-12s`.
pub fn fmt_duration_ms(ms: i64) -> String {
    let neg = ms < 0;
    let s = ms.unsigned_abs() / 1000;
    let body = if s >= 86_400 {
        format!("{}d{:02}h", s / 86_400, (s % 86_400) / 3600)
    } else if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hl_time_roundtrip() {
        let ms = parse_hl_time("20261113-0600").unwrap();
        assert_eq!(fmt_utc(ms), "2026-11-13 06:00 UTC");
        assert_eq!(parse_hl_time("19700101-0000"), Some(0));
        assert!(parse_hl_time("2026-11-13").is_none());
        assert!(parse_hl_time("20261313-0600").is_none());
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_duration_ms(45_000), "45s");
        assert_eq!(fmt_duration_ms(125_000), "2m05s");
        assert_eq!(fmt_duration_ms(-12_000), "-12s");
        assert_eq!(fmt_duration_ms(90_000_000), "1d01h");
    }
}
