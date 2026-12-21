use ga_archive::{Archive, PutLimits};
use ga_db::{
    Database,
    fit_ingest::{FitIngestOutcome, FitReplayOutcome, LegacyFitCapture},
    proactive_control::snore::PhotoOutcome,
    replay::{
        GARMIN_PARSER_VERSION, ReadReplayInput, ReplayJobOutcome, ReplaySelection, ReplaySkip,
        RunReplayJob,
    },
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
    // Simulate an export with developer identity previously normalized as
    // ordinary activity messages. Rebuild only its FIT projection offline.
    let source_id: Uuid = sqlx::query_scalar(
        "UPDATE source_payloads SET parser_version=9 WHERE endpoint='activity_fit' AND source_key='2' RETURNING id",
    ).fetch_one(&inspect).await?;
    sqlx::query("UPDATE activities SET details=details-'snore_session' WHERE id='2'")
        .execute(&inspect)
        .await?;
    sqlx::query("UPDATE activity_parts SET kind='fit_session',payload='{}' WHERE activity_id='2'")
        .execute(&inspect)
        .await?;
    sqlx::query("INSERT INTO source_payloads(id,source,endpoint,source_key,payload_hash,archive_key,parser_version,status,payload)
         VALUES(gen_random_uuid(),'garmin_connect','daily','2026-10-25',repeat('a',64),'synthetic',9,'normalized','{}')")
        .execute(&inspect).await?;
    let page = db
        .replay_source_page(ReplaySelection {
            authenticated_fingerprint: &account,
            target_parser_version: GARMIN_PARSER_VERSION,
            after: None,
        })
        .await?;
    assert_eq!(page.sources.len(), 1);
    assert_eq!(page.sources[0].id, source_id);
    assert!(page.sources[0].canonical);
    let input = ReadReplayInput {
        authenticated_fingerprint: &account,
        source_id,
        target_parser_version: GARMIN_PARSER_VERSION,
        configured_timezone: "UTC",
        max_json_bytes: 0,
        max_fit_bytes: MAX_FIT_BYTES,
    };
    // A previous parser may already have exhausted this job's retries.
    let replay_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO jobs(id,kind,payload,dedup_key,run_at,status,attempts)
        VALUES($1,'raw_replay',$2::jsonb,$3,now(),'failed',8)",
    )
    .bind(replay_id)
    .bind(
        json!({"account":account,"raw_ref":source_id.to_string(),"target_version":9,
            "backfill":true,"repair_version":2,"repair_parser_version":9})
        .to_string(),
    )
    .bind(format!("raw-replay:{source_id}:9"))
    .execute(&inspect)
    .await?;
    assert!(!db.replay_status(GARMIN_PARSER_VERSION).await?.ready);
    let schedule = db.schedule_bound_replay(timestamp).await?;
    assert_eq!((schedule.repaired, schedule.queued), (1, 0));
    let claim_at: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&inspect)
        .await?;
    let lease = db
        .claim_replay_job(claim_at.try_into()?, 60)
        .await?
        .ok_or("replay not scheduled")?;
    assert_eq!(lease.id(), replay_id);
    let result = db
        .run_replay_job(
            RunReplayJob {
                lease: &lease,
                configured_timezone: "UTC",
                max_json_bytes: 0,
                fit_limits: read,
            },
            archive.clone(),
            || false,
        )
        .await?;
    assert_eq!(
        result.replay,
        ReplayJobOutcome::Fit(FitReplayOutcome::Applied(FitIngestOutcome::Normalized {
            rows: 1
        }))
    );
    let status = db.replay_status(GARMIN_PARSER_VERSION).await?;
    assert!(status.ready);
    assert_eq!(status.outcomes.get("normalized"), Some(&1));
    let repeat = db.schedule_bound_replay(timestamp).await?;
    assert_eq!((repeat.repaired, repeat.queued), (0, 0));
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT a.details->>'snore_session'=p.payload->>'idempotency_key' FROM activities a
         JOIN activity_parts p ON a.id=p.activity_id WHERE a.id='2' AND p.kind='fit_snore_night'",
        )
        .fetch_one(&inspect)
        .await?
    );
    assert_eq!(
        db.replay_fit(input, archive.clone(), read, || false)
            .await?,
        FitReplayOutcome::Skipped(ReplaySkip::Unchanged)
    );
    assert!(db.replay_status(GARMIN_PARSER_VERSION).await?.ready);
    assert!(
        db.claim_snore_photo("primary", 123, &policy, timestamp)
            .await?
            .is_none()
    );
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
