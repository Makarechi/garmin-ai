use ga_domain::{
    event_input::{local_midnight, source_offset_datetime},
    localization::catalog_text,
    timestamp::StoredInstant,
};
use serde_json::Value;
use std::fmt::Write;
use time::{Date, format_description::well_known::Iso8601};

use super::STRESS_DAY;

/// Only display clock times from the cited read; locale and wording do not affect selection.
pub(super) fn render(evidence: &[Value], language: &str, has_narrative: bool) -> String {
    evidence
        .iter()
        .filter(|item| item["tool"] == STRESS_DAY)
        .filter_map(|item| render_day(&item["result"], language, has_narrative))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_day(result: &Value, language: &str, has_narrative: bool) -> Option<String> {
    let day = result["day"].as_str()?;
    let timezone = result["timezone"].as_str()?;
    let intervals = result["intervals"].as_array()?;
    let total = result["interval_count"].as_u64()?;
    let mut heading = format!("{day} · {timezone}");
    let status_key = match result["status"].as_str()? {
        "no_measurements" => Some("agent.stress_day.no_measurements"),
        "none_elevated" => Some("agent.stress_day.none_elevated"),
        "elevated" => None,
        _ => return None,
    };
    if let Some(key) = status_key {
        return if has_narrative {
            Some(format!("{heading} · Garmin"))
        } else {
            Some(format!("{heading}\n{}", catalog_text(language, key)?))
        };
    }
    let date = Date::parse(day, &Iso8601::DATE).ok()?;
    let midnight_offset =
        |date| Some(source_offset_datetime(local_midnight(date, timezone)?, timezone)?.offset());
    let show_offset = midnight_offset(date)? != midnight_offset(date.next_day()?)?;
    let clock = |value: &Value| {
        let local =
            source_offset_datetime(value.as_str()?.parse::<StoredInstant>().ok()?, timezone)?;
        let mut clock = format!("{:02}:{:02}", local.hour(), local.minute());
        if show_offset {
            let offset = local.offset().whole_seconds();
            let minutes = offset.unsigned_abs() / 60;
            write!(
                clock,
                " ({sign}{:02}:{:02})",
                minutes / 60,
                minutes % 60,
                sign = if offset < 0 { '-' } else { '+' }
            )
            .ok()?;
        }
        Some(clock)
    };
    let mut ranges = Vec::new();
    for interval in intervals {
        let start = clock(&interval["start"])?;
        let end = clock(&interval["end"])?;
        ranges.push(if start == end {
            start
        } else {
            format!("{start}–{end}")
        });
    }
    let threshold = result["threshold"].as_f64()?;
    write!(heading, " · Garmin ≥ {threshold}/100").ok()?;
    if u64::try_from(ranges.len()).ok()? < total {
        write!(heading, " · {}/{total}", ranges.len()).ok()?;
    }
    Some(format!("{heading}\n{}", ranges.join(", ")))
}
