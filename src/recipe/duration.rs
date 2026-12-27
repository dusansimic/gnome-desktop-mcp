//! Durations as people write them in a recipe: `500ms`, `1s`, `1.5s`, `2m`, `1h`.

use std::time::Duration;

/// Parses a number with a unit. A bare number is refused, because it does not say whether
/// it means seconds or milliseconds.
pub fn parse(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let unit_at = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .ok_or_else(|| {
            format!("{text:?} has no unit; write it with ms, s, m or h, for example 500ms or 1.5s")
        })?;
    let (number, unit) = text.split_at(unit_at);
    let per_unit_ms = match unit {
        "ms" => 1.0,
        "s" => 1_000.0,
        "m" => 60_000.0,
        "h" => 3_600_000.0,
        _ => {
            return Err(format!(
                "{text:?} is not a duration; the unit must be ms, s, m or h, for example 500ms or 1.5s"
            ));
        }
    };
    if number.is_empty() || number.matches('.').count() > 1 || number.ends_with('.') {
        return Err(format!(
            "{text:?} is not a duration; write a number and a unit, for example 500ms or 1.5s"
        ));
    }
    let value: f64 = number
        .parse()
        .map_err(|_| format!("{text:?} is not a duration"))?;
    let ms = (value * per_unit_ms).round();
    if !ms.is_finite() || ms > 1e12 {
        return Err(format!("{text:?} is too long"));
    }
    Ok(Duration::from_millis(ms as u64))
}

/// `500ms`, `1.5s`, `2m`: the shortest exact form.
pub fn format(d: Duration) -> String {
    let ms = d.as_millis();
    if ms == 0 {
        "0s".to_owned()
    } else if ms.is_multiple_of(3_600_000) {
        format!("{}h", ms / 3_600_000)
    } else if ms.is_multiple_of(60_000) {
        format!("{}m", ms / 60_000)
    } else if ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else if ms < 1000 {
        format!("{ms}ms")
    } else {
        let text = format!("{:.3}", ms as f64 / 1000.0);
        format!("{}s", text.trim_end_matches('0'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_are_milliseconds_seconds_minutes_and_hours() {
        let cases = [
            ("500ms", 500),
            ("1s", 1000),
            ("1.5s", 1500),
            ("2m", 120_000),
            ("0.25m", 15_000),
            ("1h", 3_600_000),
            ("0s", 0),
            ("  10s ", 10_000),
            ("0.5ms", 1),
        ];
        for (text, ms) in cases {
            assert_eq!(parse(text).unwrap(), Duration::from_millis(ms), "{text}");
        }
    }

    #[test]
    fn bad_durations_say_what_to_write() {
        for bad in [
            "",
            "10",
            "s",
            "1.5.5s",
            "-1s",
            "1 s",
            "1sec",
            "1.s",
            ".s",
            "abc",
            "1m30s",
            "1e3s",
            "99999999999999999999h",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(parse("10").unwrap_err().contains("no unit"));
    }

    #[test]
    fn formatting_gives_the_shortest_exact_form() {
        let cases = [
            (0, "0s"),
            (500, "500ms"),
            (1000, "1s"),
            (1500, "1.5s"),
            (1250, "1.25s"),
            (120_000, "2m"),
            (90_000, "90s"),
            (3_600_000, "1h"),
        ];
        for (ms, text) in cases {
            assert_eq!(format(Duration::from_millis(ms)), text);
            assert_eq!(parse(text).unwrap(), Duration::from_millis(ms));
        }
    }
}
