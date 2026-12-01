use ga_domain::{event_input::local_midnight, timestamp::StoredInstant};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use time::{Date, Duration, OffsetDateTime};

use super::{HealthAnalysisError, isoformat, require_current_projection};
use crate::activity_documents::PARSER_VERSION;

const ELEVATED: f64 = 51.0;
const DISPLAY_LIMIT: usize = 80;

pub(super) async fn stress_day_in(
    txn: &mut Transaction<'_, Postgres>,
    day: Date,
    timezone: &str,
    at: StoredInstant,
) -> Result<Value, HealthAnalysisError> {
    let midnight = |day| local_midnight(day, timezone).map(OffsetDateTime::from);
    let start = midnight(day).ok_or(HealthAnalysisError::InvalidTimezone)?;
    let end = day
        .next_day()
        .and_then(midnight)
        .ok_or(HealthAnalysisError::CalendarBoundary)?;
    let failed_capture: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM app_state WHERE key=$1 AND value->>'status'='error')",
    )
    .bind(format!("ingest:garmin_connect:stress:{day}"))
    .fetch_one(&mut **txn)
    .await?;
    if failed_capture {
        return Err(HealthAnalysisError::UnverifiedProjection);
    }
    let samples: Vec<(OffsetDateTime, Option<f64>, Option<bool>)> =
        sqlx::query_as(include_str!("stress_day.sql"))
            .bind(start)
            .bind(end)
            .bind(OffsetDateTime::from(at))
            .bind(PARSER_VERSION)
            .fetch_all(&mut **txn)
            .await?;
    if samples.len() > 100_000 {
        return Err(HealthAnalysisError::DateRange);
    }
    // A replay elsewhere does not invalidate observations owned by current Garmin
    // sources. Unversioned legacy readings still require the full readiness check.
    if samples.iter().any(|sample| sample.2 == Some(false)) {
        return Err(HealthAnalysisError::UnverifiedProjection);
    }
    if samples.iter().any(|sample| sample.2.is_none()) {
        require_current_projection(txn).await?;
    }
    let mut runs: Vec<(OffsetDateTime, OffsetDateTime)> = Vec::new();
    let mut previous_elevated = false;
    let mut observed = 0;
    for (time, score, _) in samples {
        observed += usize::from(score.is_some());
        let elevated = score.is_some_and(|score| score >= ELEVATED);
        if elevated {
            if let Some((_, end)) = runs
                .last_mut()
                .filter(|(_, last)| previous_elevated && time - *last <= Duration::minutes(5))
            {
                *end = time;
            } else {
                runs.push((time, time));
            }
        }
        previous_elevated = elevated;
    }
    let intervals: Vec<_> = runs
        .iter()
        .take(DISPLAY_LIMIT)
        .map(|(start, end)| json!({"start":isoformat(*start),"end":isoformat(*end)}))
        .collect();
    Ok(json!({
        "day":day.to_string(), "timezone":timezone, "checked_at":at.to_string(),
        "metric":"stress_score","source":"garmin_connect","threshold":ELEVATED,
        "status": if observed == 0 {"no_measurements"} else if runs.is_empty() {"none_elevated"} else {"elevated"},
        "observed_samples":observed, "interval_count":runs.len(),"intervals":intervals,
        "limitations":["Only synced readings through the question time are included. Unobserved time is unknown.",
            "Each interval spans the first and last elevated readings, at most five minutes apart. Equal endpoints denote one reading.",
            "Garmin estimates physiological stress; its cause and emotional experience are unknown."]
    }))
}
