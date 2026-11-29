//! Parsing of `--for` / `--until` and the budget-in-`detail` encoding.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Local, NaiveTime, Utc};

/// How long a task may run, as the user stated it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    /// A duration counted from approval (spec section 6).
    For(Duration),
    /// An absolute deadline.
    Until(DateTime<Utc>),
}

const FOR_PREFIX: &str = "budget_for_secs=";

/// Parse `90m`, `2h`, `1h30m`, `45s`, `1d`. Units: `s`, `m`, `h`, `d`.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let mut total = Duration::zero();
    let mut digits = String::new();
    let mut any = false;
    for ch in s.trim().chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        let n: i64 = digits
            .parse()
            .with_context(|| format!("invalid duration {s:?}: expected e.g. 90m, 2h, 1h30m"))?;
        digits.clear();
        let unit = match ch {
            's' => Duration::try_seconds(n),
            'm' => Duration::try_minutes(n),
            'h' => Duration::try_hours(n),
            'd' => Duration::try_days(n),
            other => bail!("invalid duration {s:?}: unknown unit {other:?}"),
        };
        total = unit
            .and_then(|u| total.checked_add(&u))
            .with_context(|| format!("invalid duration {s:?}: too large"))?;
        any = true;
    }
    if !digits.is_empty() || !any {
        bail!("invalid duration {s:?}: expected e.g. 90m, 2h, 1h30m");
    }
    if total <= Duration::zero() {
        bail!("invalid duration {s:?}: must be positive");
    }
    Ok(total)
}

/// Parse `--max-cost`: plain digits are cents (`500`), a leading `$` means
/// dollars with up to two decimals (`$5`, `$5.25`). Zero is refused.
pub fn parse_cost(s: &str) -> Result<ohara_core::task::CostCents> {
    let bad = || anyhow::anyhow!("invalid cost {s:?}: expected cents (500) or dollars ($5, $5.25)");
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let cents: u64 = match s.strip_prefix('$') {
        None if digits(s) => s.parse().map_err(|_| bad())?,
        None => return Err(bad()),
        Some(dollars) => {
            let (whole, frac) = dollars.split_once('.').unwrap_or((dollars, ""));
            let frac_ok = frac.is_empty() || (frac.len() <= 2 && digits(frac));
            if !digits(whole) || !frac_ok || dollars.ends_with('.') {
                return Err(bad());
            }
            let whole: u64 = whole.parse().map_err(|_| bad())?;
            let frac: u64 = format!("{frac:0<2}").parse().map_err(|_| bad())?;
            whole
                .checked_mul(100)
                .and_then(|c| c.checked_add(frac))
                .ok_or_else(bad)?
        }
    };
    if cents == 0 {
        bail!("invalid cost {s:?}: must be positive");
    }
    Ok(ohara_core::task::CostCents(cents))
}

/// Parse `--until`: an RFC 3339 timestamp, or `HH:MM` today in local time.
/// A time that is not after `now` is an error.
pub fn parse_until(s: &str, now: DateTime<Utc>) -> Result<Budget> {
    let at = match DateTime::parse_from_rfc3339(s) {
        Ok(t) => t.with_timezone(&Utc),
        Err(_) => {
            let t = NaiveTime::parse_from_str(s, "%H:%M")
                .with_context(|| format!("invalid --until {s:?}: expected RFC 3339 or HH:MM"))?;
            let local = now.with_timezone(&Local).date_naive().and_time(t);
            let zoned = local
                .and_local_timezone(Local)
                .single()
                .with_context(|| format!("--until {s:?} is ambiguous in the local time zone"))?;
            zoned.with_timezone(&Utc)
        }
    };
    if at <= now {
        bail!("--until {s} is in the past");
    }
    Ok(Budget::Until(at))
}

/// Encode a `--for` duration for `TaskRecord.detail` until approval.
pub fn encode_for(d: Duration, note: Option<&str>) -> String {
    let head = format!("{FOR_PREFIX}{}", d.num_seconds());
    match note {
        Some(n) => format!("{head}; {n}"),
        None => head,
    }
}

/// Split `detail` into the pending `--for` duration and any free-text note.
pub fn split_detail(detail: Option<&str>) -> (Option<Duration>, Option<String>) {
    let Some(text) = detail else {
        return (None, None);
    };
    let Some(rest) = text.strip_prefix(FOR_PREFIX) else {
        return (None, Some(text.to_string()));
    };
    let (secs, note) = match rest.split_once("; ") {
        Some((s, n)) => (s, Some(n.to_string())),
        None => (rest, None),
    };
    (secs.parse().ok().map(Duration::seconds), note)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90m").unwrap(), Duration::minutes(90));
        assert_eq!(parse_duration("2h").unwrap(), Duration::hours(2));
        assert_eq!(parse_duration("1d").unwrap(), Duration::days(1));
        for bad in ["", "h", "5", "0m", "1x", "1h5"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn huge_duration_is_an_error_not_a_panic() {
        for huge in [
            "999999999999d",
            "99999999999999999999s",
            "9223372036854775807h",
        ] {
            assert!(parse_duration(huge).is_err(), "{huge}");
        }
        assert!(parse_duration("9223372036854775807d1d").is_err());
    }

    #[test]
    fn hh_mm_in_the_past_or_malformed_errors() {
        assert!(parse_until("25:99", Utc::now()).is_err());
        let far = Utc::now() + Duration::days(2);
        assert!(parse_until("00:00", far).is_err());
    }

    #[test]
    fn detail_round_trip() {
        let d = encode_for(Duration::hours(2), Some("fell back"));
        let (dur, note) = split_detail(Some(&d));
        assert_eq!(dur, Some(Duration::hours(2)));
        assert_eq!(note.as_deref(), Some("fell back"));
        assert_eq!(split_detail(Some("plain")), (None, Some("plain".into())));
        assert_eq!(split_detail(None), (None, None));
    }
}
