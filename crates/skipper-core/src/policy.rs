//! `SKIPPER_STALE_DAYS` and `SKIPPER_MAX_QUARANTINE_DAYS`.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};

use crate::error::{Error, Result};
use crate::logger::alert;

/// A positive whole number from the environment; `None` when unset or invalid.
pub(crate) fn days_from_env(name: &str) -> Option<i64> {
    let raw = std::env::var(name).ok().filter(|v| !v.is_empty())?;
    let days = raw.parse::<u32>().ok().filter(|d| *d > 0).map(i64::from);
    if days.is_none() {
        alert(format!(
            "{name} must be a positive whole number; ignoring {raw:?}."
        ));
    }
    days
}

/// Days between `today` and the last disabled day (the stored instant is the
/// midnight after it).
fn days_ahead(until: DateTime<Utc>, today: NaiveDate) -> i64 {
    (until.date_naive() - today).num_days() - 1
}

/// Warn about dates further ahead than `SKIPPER_MAX_QUARANTINE_DAYS`, or fail
/// when `SKIPPER_MAX_QUARANTINE_FAIL` is `true`.
pub(crate) fn check_max_quarantine(entries: &HashMap<String, Option<DateTime<Utc>>>) -> Result<()> {
    let Some(limit) = days_from_env("SKIPPER_MAX_QUARANTINE_DAYS") else {
        return Ok(());
    };
    let fail = std::env::var("SKIPPER_MAX_QUARANTINE_FAIL").is_ok_and(|v| v == "true");
    check(entries, limit, fail)
}

fn check(entries: &HashMap<String, Option<DateTime<Utc>>>, limit: i64, fail: bool) -> Result<()> {
    let today = Utc::now().date_naive();
    let mut too_long: Vec<&str> = entries
        .iter()
        .filter(|(_, until)| until.is_some_and(|u| days_ahead(u, today) > limit))
        .map(|(id, _)| id.as_str())
        .collect();
    if too_long.is_empty() {
        return Ok(());
    }
    too_long.sort_unstable();
    let message = format!(
        "{} test(s) disabled for more than {limit} days (SKIPPER_MAX_QUARANTINE_DAYS): {}",
        too_long.len(),
        too_long.join(", ")
    );
    if fail {
        return Err(Error(format!("[skipper] {message}")));
    }
    alert(message);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::parse_disabled_until;

    #[test]
    fn warns_or_fails_beyond_the_limit() {
        let in_days = |n| {
            let day = Utc::now().date_naive() + chrono::Duration::days(n);
            parse_disabled_until(&day.to_string(), 0).unwrap()
        };
        let entries = HashMap::from([
            ("ok".to_string(), in_days(10)),
            ("long".to_string(), in_days(11)),
            ("none".to_string(), None),
        ]);
        assert!(check(&entries, 10, false).is_ok());
        assert!(check(&entries, 11, true).is_ok());
        let err = check(&entries, 10, true).unwrap_err();
        assert!(err.0.ends_with(": long"), "{err}");
    }
}
