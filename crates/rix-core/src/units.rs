//! nginx-style value parsers: sizes (`10m`), durations (`30s`), booleans.

use std::time::Duration;

/// Parse a size value such as `1024`, `10k`, `8m`, `2g`.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty size".into());
    }
    let (num, mult) = match s.as_bytes()[s.len() - 1].to_ascii_lowercase() {
        b'k' => (&s[..s.len() - 1], 1024u64),
        b'm' => (&s[..s.len() - 1], 1024 * 1024),
        b'g' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    let n: u64 = num.parse().map_err(|_| format!("invalid size `{s}`"))?;
    n.checked_mul(mult)
        .ok_or_else(|| format!("size `{s}` overflows"))
}

/// Parse a duration value (`500ms`, `30s`, `5m`, `1h`, `7d`), bare numbers are seconds.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    if let Some(rest) = s.strip_suffix("ms") {
        let n: u64 = rest
            .parse()
            .map_err(|_| format!("invalid duration `{s}`"))?;
        return Ok(Duration::from_millis(n));
    }
    let (num, mult) = match s.as_bytes()[s.len() - 1] {
        b's' => (&s[..s.len() - 1], 1u64),
        b'm' => (&s[..s.len() - 1], 60),
        b'h' => (&s[..s.len() - 1], 3600),
        b'd' => (&s[..s.len() - 1], 86400),
        b'w' => (&s[..s.len() - 1], 604800),
        b'M' => (&s[..s.len() - 1], 2_592_000),
        b'y' => (&s[..s.len() - 1], 31_536_000),
        _ => (s, 1),
    };
    let n: u64 = num.parse().map_err(|_| format!("invalid duration `{s}`"))?;
    Ok(Duration::from_secs(n.saturating_mul(mult)))
}

/// Parse `on` / `off` (nginx also accepts `yes`/`no` in some directives).
pub fn parse_bool(s: &str) -> Result<bool, String> {
    match s.to_ascii_lowercase().as_str() {
        "on" | "yes" | "true" | "1" => Ok(true),
        "off" | "no" | "false" | "0" => Ok(false),
        other => Err(format!("expected on/off, got `{other}`")),
    }
}

pub fn parse_u32(s: &str) -> Result<u32, String> {
    s.parse::<u32>()
        .map_err(|_| format!("invalid number `{s}`"))
}

pub fn parse_u64(s: &str) -> Result<u64, String> {
    s.parse::<u64>()
        .map_err(|_| format!("invalid number `{s}`"))
}

pub fn parse_usize(s: &str) -> Result<usize, String> {
    s.parse::<usize>()
        .map_err(|_| format!("invalid number `{s}`"))
}

/// Parse an HTTP status code.
pub fn parse_status(s: &str) -> Result<u16, String> {
    let code: u16 = s
        .parse()
        .map_err(|_| format!("invalid status code `{s}`"))?;
    if !(100..=599).contains(&code) {
        return Err(format!("invalid status code `{s}`"));
    }
    Ok(code)
}

/// Parse a rate used by `limit_req_zone`, e.g. `10r/s`, `30r/m`.
pub fn parse_rate(s: &str) -> Result<f64, String> {
    let s = s.trim();
    let (num, per) = if let Some(n) = s.strip_suffix("r/s") {
        (n, 1.0)
    } else if let Some(n) = s.strip_suffix("r/m") {
        (n, 60.0)
    } else {
        return Err(format!("invalid rate `{s}` (expected e.g. 10r/s)"));
    };
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("invalid rate `{s}`"))?;
    if n <= 0.0 {
        return Err(format!("rate must be positive: `{s}`"));
    }
    Ok(n / per)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert_eq!(parse_size("10k").unwrap(), 10240);
        assert_eq!(parse_size("2M").unwrap(), 2 * 1024 * 1024);
        assert!(parse_size("abc").is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert!(parse_duration("1x").is_err());
    }

    #[test]
    fn rates() {
        assert!((parse_rate("10r/s").unwrap() - 10.0).abs() < f64::EPSILON);
        assert!((parse_rate("60r/m").unwrap() - 1.0).abs() < f64::EPSILON);
        assert!(parse_rate("10").is_err());
    }
}
