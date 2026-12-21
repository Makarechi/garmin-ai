use ga_archive::{Archive, PutLimits};
use ga_db::{
    Database,
    fit_ingest::{FitIngestOutcome, LegacyFitCapture},
    proactive_control::snore::PhotoOutcome,
};
use ga_domain::{event_input::source_calendar_date, timestamp::StoredInstant};
use ga_fit::{ExportLimits, MAX_FIT_BYTES};
use serde_json::json;
use sqlx::PgPool;
use std::{env, error::Error, io::Cursor, num::NonZeroUsize, sync::Arc, time::Duration};
use time::OffsetDateTime;
use uuid::Uuid;

#[path = "../../ga-fit/tests/support/snore.rs"]
mod snore;

#[tokio::test]
#[ignore = "uses a fresh disposable migrated TimescaleDB"]
async fn snore_ingest_local_dates_pairing_and_dedup() -> Result<(), Box<dyn Error>> {
    let url = env::var("GA_TEST_DATABASE_URL")?;
    let inspect = PgPool::connect(&url.replace("postgresql+psycopg://", "postgresql://")).await?;
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&inspect)
        .await?;
    assert!(name.ends_with("_test"));
    let db = Database::connect_lazy(&url).map_err(|_| "invalid test URL")?;
    sqlx::query(
        "UPDATE module_configs SET collection_enabled=true WHERE pack_key IN ('training','sleep')",
    )
    .execute(&inspect)
    .await?;
    let account = "a".repeat(64);
    sqlx::query("INSERT INTO app_state(key,value) VALUES ('account:garmin',jsonb_build_object('fingerprint',$1::text))")
        .bind(&account).execute(&inspect).await?;
    let root = tempfile::tempdir()?;
    let archive = Arc::new(Archive::open(&root.path().canonicalize()?.join("raw"))?);
    let put = PutLimits {
        max_bytes: MAX_FIT_BYTES,
        disk_reserve_bytes: 0,
    };
    let read = ExportLimits {
        max_bytes: MAX_FIT_BYTES,
        max_zip_entries: NonZeroUsize::MIN,
        max_duration: Duration::from_secs(10),
    };
    let now = OffsetDateTime::now_utc();
    let end = u32::try_from(now.unix_timestamp() - 90)?;
    let timestamp = StoredInstant::from_unix_microseconds(i64::from(end) * 1_000_000)?;
    let day = source_calendar_date(timestamp, "Pacific/Kiritimati").ok_or("timezone")?;
    let past = source_calendar_date(timestamp, "Pacific/Honolulu").ok_or("timezone")?;
    assert_ne!(day, past);

    let ingest = async |activity: &str,
                        data: Vec<u8>,
                        backfill: bool|
           -> Result<(), Box<dyn Error>> {
        let now = OffsetDateTime::now_utc();
        sqlx::query("INSERT INTO activities(id,kind,start,\"end\",timezone,details) VALUES($1,'running',now(),now(),'UTC','{}')")
            .bind(activity).execute(&inspect).await?;
        let job = Uuid::new_v4();
        sqlx::query("INSERT INTO jobs(id,kind,payload,dedup_key,run_at,status,attempts) VALUES($1,'garmin_fit',$2::jsonb,$3,$4,'pending',0)")
            .bind(job).bind(json!({"account":account,"activity_id":activity,"backfill":backfill}).to_string())
            .bind(format!("fit:synthetic:{job}")).bind(now-time::Duration::seconds(1)).execute(&inspect).await?;
        let fetched_at = StoredInstant::from_unix_microseconds(i64::try_from(
            now.unix_timestamp_nanos() / 1000,
        )?)?;
        let lease = db
            .claim_garmin_job(fetched_at, now.date(), 60, false)
            .await?
            .ok_or("no lease")?;
        assert_eq!(lease.id(), job);
        let result = db
            .ingest_leased_legacy_fit(
                LegacyFitCapture {
                    activity_id: activity,
                    authenticated_fingerprint: &account,
                    fetched_at,
                },
                &lease,
                Cursor::new(data),
                archive.clone(),
                put,
                read,
            )
            .await?;
        assert_eq!(result, FitIngestOutcome::Normalized { rows: 1 });
        Ok(())
    };
    let policy = ga_db::proactive_control::NotificationPolicy {
        timezone: "UTC",
        default_enabled: true,
        daily_budget: None,
        quiet_start: time::Time::MIDNIGHT,
        quiet_end: time::Time::MIDNIGHT,
        snoozed_until: None,
        destination: None,
        exclusions: ga_db::proactive_control::NotificationExclusions::default(),
    };
    ingest("1", snore::synthetic(end, 1, false), false).await?;
    assert!(
        db.claim_snore_photo("primary", 123, &policy, timestamp)
            .await?
            .is_none()
    );
    sqlx::query("INSERT INTO channel_bindings(id,owner_id,channel,channel_instance_id,external_id,confirmation_method,confirmed_at)
        SELECT gen_random_uuid(),id,'telegram','primary','123','local_pairing_code',now()-interval '10 days' FROM people")
        .execute(&inspect).await?;
    ingest("2", snore::synthetic(end, 2, true), true).await?;
    // A watch may export a completed night days later. The export is new
    // to the live scan even though the session is old.
    let delayed = end - 2 * 86_400;
    ingest("3", snore::synthetic(delayed, 3, false), false).await?;
    let photo = db
        .claim_snore_photo("primary", 123, &policy, timestamp)
        .await?
        .ok_or("delayed live export was dropped")?;
    assert_eq!(photo.night["session_id"], 3);
    db.finish_snore_photo(photo, PhotoOutcome::Retry(60))
        .await?;
    assert!(
        db.claim_snore_photo("primary", 123, &policy, timestamp)
            .await?
            .is_none()
    );
    // Simulate an extended outage after a rate limit, without waiting.
    sqlx::query("UPDATE app_state SET updated_at=now()-interval '25 hours' WHERE key LIKE 'snore-photo:%' AND value->>'activity'='3'")
        .execute(&inspect).await?;
    let retry = db
        .claim_snore_photo("primary", 123, &policy, timestamp)
        .await?
        .ok_or("overdue photo was dropped")?;
    assert_eq!(retry.night["session_id"], 3);
    db.finish_snore_photo(retry, PhotoOutcome::Sent).await?;
    ingest("7", snore::synthetic(delayed, 3, true), false).await?;
    // Sessions before pairing or ending in the future remain ineligible.
    ingest("8", snore::synthetic(end - 11 * 86_400, 8, true), false).await?;
    ingest("9", snore::synthetic(end + 2 * 86_400, 9, true), false).await?;
    assert!(
        db.claim_snore_photo("primary", 123, &policy, timestamp)
            .await?
            .is_none()
    );
    ingest("4", snore::synthetic(end, 4, false), false).await?;
    ingest("5", snore::synthetic(end, 4, true), false).await?;
    assert!(
        db.claim_snore_photo("primary", 456, &policy, timestamp)
            .await
            .is_err()
    );
    sqlx::query("INSERT INTO app_state(key,value) VALUES('proactive:enabled',jsonb_build_object('enabled',false))").execute(&inspect).await?;
    assert!(
        db.claim_snore_photo("primary", 123, &policy, timestamp)
            .await?
            .is_none()
    );
    sqlx::query("UPDATE app_state SET value=jsonb_build_object('enabled',true) WHERE key='proactive:enabled'").execute(&inspect).await?;
    let quiet = ga_db::proactive_control::NotificationPolicy {
        quiet_start: time::Time::from_hms(22, 0, 0)?,
        quiet_end: time::Time::from_hms(8, 0, 0)?,
        ..policy
    };
    let midnight =
        StoredInstant::from_unix_microseconds((i64::from(end) / 86_400) * 86_400_000_000)?;
    assert!(
        db.claim_snore_photo("primary", 123, &quiet, midnight)
            .await?
            .is_none()
    );
    let (a, b) = tokio::join!(
        db.claim_snore_photo("primary", 123, &policy, timestamp),
        db.claim_snore_photo("primary", 123, &policy, timestamp)
    );
    let photos: Vec<_> = [a?, b?].into_iter().flatten().collect();
    assert_eq!(photos.len(), 1);
    for photo in photos {
        assert_eq!(photo.night["session_id"], 4);
        db.finish_snore_photo(photo, PhotoOutcome::Sent).await?;
    }
    assert!(
        db.claim_snore_photo("primary", 123, &policy, timestamp)
            .await?
            .is_none()
    );
    let result = db
        .verified_health_reader()
        .await?
        .snore_nights(day, true, "Pacific/Kiritimati")
        .await?;
    assert_eq!(result["rows"].as_array().ok_or("rows")?.len(), 3);
    assert_eq!(
        result["rows"][0]["timeline"][1]["missing_audio_ms"],
        300_000
    );
    let result = db
        .verified_health_reader()
        .await?
        .snore_nights(past, false, "Pacific/Honolulu")
        .await?;
    assert_eq!(result["rows"].as_array().ok_or("rows")?.len(), 3);
    assert!(result["rows"][0].get("timeline").is_none());
    let range = db
        .verified_health_reader()
        .await?
        .activity_summaries(
            timestamp,
            StoredInstant::from_unix_microseconds(timestamp.unix_microseconds() + 3_600_000_000)?,
            None,
            10,
        )
        .await?;
    assert_eq!(range["rows"], json!([]));
    if let Ok(path) = env::var("GA_SNORE_FIT") {
        ingest("6", std::fs::read(path)?, true).await?;
        assert!(
            db.claim_snore_photo("primary", 123, &policy, timestamp)
                .await?
                .is_none()
        );
    }
    Ok(())
}
