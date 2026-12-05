//! Shared helpers: errors, ids, time formatting, deterministic rounding.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct LogicError {
    pub code: &'static str,
    pub message: String,
}

impl LogicError {
    pub fn new(code: &'static str, msg: impl Into<String>) -> Self {
        LogicError {
            code,
            message: msg.into(),
        }
    }
    pub fn usage(msg: impl Into<String>) -> Self {
        Self::new("E_USAGE", msg)
    }
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::new("E_INVALID", msg)
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new("E_NOT_FOUND", msg)
    }
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new("E_CONFLICT", msg)
    }
    pub fn io(msg: impl Into<String>) -> Self {
        Self::new("E_IO", msg)
    }
}

impl fmt::Display for LogicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for LogicError {}

pub type Result<T> = std::result::Result<T, LogicError>;

/// Round to 6 decimal places, matching the JS implementation's display precision.
pub fn round(x: f64) -> f64 {
    let r = (x * 1_000_000.0).round() / 1_000_000.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

pub fn short_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = now ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 33;
    let alphabet = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = String::new();
    for _ in 0..10 {
        out.push(alphabet[(x % 36) as usize] as char);
        x /= 36;
    }
    out
}

/// Current time as ISO-8601 UTC (`2026-12-02T15:04:05.000Z`).
pub fn iso_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    iso_from_secs(secs)
}

pub fn iso_from_secs(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.000Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's civil_from_days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Seconds preserved from an ISO-8601 timestamp, tolerating a trailing Z.
pub fn parse_iso_secs(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let y = num(0, 4)?;
    let mo = num(5, 7)?;
    let d = num(8, 10)?;
    let h = num(11, 13)?;
    let mi = num(14, 16)?;
    let se = num(17, 19)?;
    Some(days_from_civil(y, mo as u32, d as u32) * 86_400 + h * 3600 + mi * 60 + se)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse a duration like `12`, `1.5`, `00:01:02.500`, or `1:02`.
pub fn parse_time(s: &str) -> Result<f64> {
    let s = s.trim();
    if s.is_empty() {
        return Err(LogicError::invalid("empty time value"));
    }
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() > 3 {
            return Err(LogicError::invalid(format!("bad time value \"{}\"", s)));
        }
        let mut total = 0.0;
        for (i, p) in parts.iter().enumerate() {
            if p.is_empty() {
                return Err(LogicError::invalid(format!("bad time value \"{}\"", s)));
            }
            let v: f64 = p
                .parse()
                .map_err(|_| LogicError::invalid(format!("bad time value \"{}\"", s)))?;
            if !v.is_finite() || v < 0.0 {
                return Err(LogicError::invalid(format!("bad time value \"{}\"", s)));
            }
            // Non-final components (hours/minutes) must be whole.
            if i + 1 < parts.len() && v.fract() != 0.0 {
                return Err(LogicError::invalid(format!("bad time value \"{}\"", s)));
            }
            let scale = 60f64.powi((parts.len() - 1 - i) as i32);
            total += v * scale;
        }
        return Ok(round(total));
    }
    let v: f64 = s
        .parse()
        .map_err(|_| LogicError::invalid(format!("bad time value \"{}\"", s)))?;
    if v < 0.0 || !v.is_finite() {
        return Err(LogicError::invalid(format!("bad time value \"{}\"", s)));
    }
    Ok(round(v))
}

pub fn fmt_time(t: f64) -> String {
    let t = round(t.max(0.0));
    let h = (t / 3600.0).floor() as u64;
    let m = ((t % 3600.0) / 60.0).floor() as u64;
    let s = t % 60.0;
    if h > 0 {
        format!("{}:{:02}:{:06.3}", h, m, s)
    } else {
        format!("{}:{:06.3}", m, s)
    }
}

/// Parse a human size (`512M`, `2G`, `1048576`) into bytes.
pub fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        return Err(LogicError::invalid("empty size value"));
    }
    if !s.is_ascii() {
        return Err(LogicError::invalid(format!("bad size \"{}\"", s)));
    }
    let lower = s.to_ascii_lowercase();
    let (num, mult) = match lower.chars().last().unwrap() {
        'k' => (&lower[..lower.len() - 1], 1024u64),
        'm' => (&lower[..lower.len() - 1], 1024 * 1024),
        'g' => (&lower[..lower.len() - 1], 1024 * 1024 * 1024),
        _ => (&lower[..], 1),
    };
    let v: f64 = num
        .parse()
        .map_err(|_| LogicError::invalid(format!("bad size \"{}\"", s)))?;
    if v <= 0.0 || !v.is_finite() {
        return Err(LogicError::invalid(format!("bad size \"{}\"", s)));
    }
    Ok((v * mult as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_roundtrip() {
        assert_eq!(iso_from_secs(0), "1970-01-01T00:00:00.000Z");
        let now = iso_now();
        let secs = parse_iso_secs(&now).unwrap();
        assert!((SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            - secs)
            .abs()
            <= 2);
        assert_eq!(
            iso_from_secs(parse_iso_secs("2026-12-02T15:04:05.000Z").unwrap()),
            "2026-12-02T15:04:05.000Z"
        );
    }

    #[test]
    fn times() {
        assert_eq!(parse_time("1:30").unwrap(), 90.0);
        assert_eq!(parse_time("00:01:02.5").unwrap(), 62.5);
        assert_eq!(parse_time("2.25").unwrap(), 2.25);
        assert!(parse_time("x").is_err());
        // Negative and out-of-range colon components are rejected.
        assert!(parse_time("-1:30").is_err());
        assert!(parse_time("1:-30").is_err());
        assert!(parse_time("1:-0.5").is_err());
        // Non-final components may not be fractional.
        assert!(parse_time("1.5:30").is_err());
        assert!(parse_time(":30").is_err());
        assert!(parse_time("1::30").is_err());
        assert_eq!(fmt_time(62.5), "1:02.500");
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512M").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_size("1.5g").unwrap(), 1610612736);
        assert!(parse_size("0").is_err());
        assert!(parse_size("12é").is_err());
        assert!(parse_size("½G").is_err());
    }
}
