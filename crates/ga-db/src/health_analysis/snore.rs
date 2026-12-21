use ga_domain::event_input::known_timezone;
use serde_json::{Value, json};
use time::Date;

use super::{DailyHealthReader, HealthAnalysisError, owner_timezone};

impl DailyHealthReader {
    /// All original sessions ending on a local day. Duplicate Garmin activities
    /// can carry the same export, so select one current copy per session.
    pub async fn snore_nights(
        mut self,
        day: Date,
        bins: bool,
        configured: &str,
    ) -> Result<Value, HealthAnalysisError> {
        let zone = owner_timezone(&mut self.0, configured).await?;
        if !known_timezone(&zone) {
            return Err(HealthAnalysisError::InvalidTimezone);
        }
        let records: Vec<String> = sqlx::query_scalar(
            "WITH nights AS (
                SELECT DISTINCT ON (a.details->>'snore_session') p.payload
                FROM activities a JOIN activity_parts p ON p.activity_id=a.id
                    AND p.kind='fit_snore_night' AND p.sequence=0
                WHERE a.details ? 'snore_session' AND a.fit_key=a.details->>'parsed_fit_key'
                ORDER BY a.details->>'snore_session',p.payload->>'exported_utc' DESC,a.id
             )
             SELECT (CASE WHEN $3 THEN payload ELSE payload-'timeline' END)::text
             FROM nights WHERE ((payload->>'finished_utc')::timestamptz AT TIME ZONE $1)::date=$2
             ORDER BY payload->>'started_utc' LIMIT 33",
        )
        .bind(&zone)
        .bind(day)
        .bind(bins)
        .fetch_all(&mut *self.0)
        .await?;
        if records.len() > 32 {
            return Err(HealthAnalysisError::SleepSessionLimit);
        }
        self.0.commit().await?;
        let rows = records
            .iter()
            .map(|s| serde_json::from_str::<Value>(s))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| HealthAnalysisError::UnverifiedProjection)?;
        Ok(json!({"timezone":zone,"session_end_date":day.to_string(),"rows":rows}))
    }
}
