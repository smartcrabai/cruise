use std::time::Duration;

use crate::error::{CruiseError, Result};

/// Parse a timeout string like `"30"`, `"5m"`, `"1h"` into a [`Duration`].
///
/// # Errors
///
/// Returns [`CruiseError::InvalidStepConfig`] if the string is empty, zero, too
/// large, or contains non-numeric/garbage characters.
pub fn parse_timeout(s: &str) -> Result<Duration> {
    if s.is_empty() {
        return Err(CruiseError::InvalidStepConfig(
            "timeout must be positive".to_string(),
        ));
    }

    let (num_part, multiplier) = match s.as_bytes()[s.len() - 1] {
        b'h' => (&s[..s.len() - 1], 3600u64),
        b'm' => (&s[..s.len() - 1], 60u64),
        b's' => (&s[..s.len() - 1], 1u64),
        _ => (s, 1u64),
    };

    let invalid = || CruiseError::InvalidStepConfig(format!("invalid timeout: '{s}'"));
    let value: u64 = num_part.parse().map_err(|_| invalid())?;

    if value == 0 {
        return Err(CruiseError::InvalidStepConfig(
            "timeout must be positive".to_string(),
        ));
    }

    let seconds = value.checked_mul(multiplier).ok_or_else(invalid)?;
    Ok(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::err_string;

    #[test]
    fn parse_timeout_plain_digits() {
        let result = parse_timeout("30").unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result, Duration::from_secs(30));
    }

    #[test]
    fn parse_timeout_seconds_suffix() {
        assert_eq!(
            parse_timeout("1s").unwrap_or_else(|e| panic!("{e:?}")),
            Duration::from_secs(1)
        );
        assert!(parse_timeout("0s").is_err());
        assert!(parse_timeout("s").is_err());
    }

    #[test]
    fn parse_timeout_minutes() {
        let result = parse_timeout("5m").unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result, Duration::from_mins(5));
    }

    #[test]
    fn parse_timeout_hours() {
        let result = parse_timeout("1h").unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result, Duration::from_hours(1));
    }

    #[test]
    fn parse_timeout_zero_is_error() {
        let result = parse_timeout("0");
        assert!(result.is_err(), "expected Err for '0'");
        let msg = err_string(result);
        assert!(
            msg.contains("positive"),
            "error should mention positive, got: {msg}"
        );
    }

    #[test]
    fn parse_timeout_empty_is_error() {
        let result = parse_timeout("");
        assert!(result.is_err(), "expected Err for empty string");
        let msg = err_string(result);
        assert!(
            msg.contains("positive"),
            "error should mention positive, got: {msg}"
        );
    }

    #[test]
    fn parse_timeout_rejects_5min() {
        let result = parse_timeout("5min");
        assert!(result.is_err(), "expected Err for '5min'");
    }

    #[test]
    fn parse_timeout_rejects_negative() {
        let result = parse_timeout("-5");
        assert!(result.is_err(), "expected Err for '-5'");
    }

    #[test]
    fn parse_timeout_rejects_abc() {
        let result = parse_timeout("abc");
        assert!(result.is_err(), "expected Err for 'abc'");
    }

    #[test]
    fn parse_timeout_large_value() {
        let result = parse_timeout("24h").unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result, Duration::from_hours(24));
    }

    #[test]
    fn parse_timeout_single_minute() {
        let result = parse_timeout("1m").unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result, Duration::from_mins(1));
    }

    #[test]
    fn parse_timeout_rejects_values_beyond_u64_seconds() {
        for value in ["5124095576030432h", "307445734561825861m"] {
            assert_eq!(
                err_string(parse_timeout(value)),
                format!("invalid step config: invalid timeout: '{value}'")
            );
        }
        assert!(parse_timeout("5124095576030431h").is_ok());
        assert!(parse_timeout("18446744073709551615s").is_ok());
    }
}
