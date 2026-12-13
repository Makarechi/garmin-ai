//! At most one photo attempt per Garmin owner and watch session. Only the
//! live recent scan can enqueue, never a probe import, backfill or replay.
use crate::{
    Database,
    channel_ingress::telegram_poll::telegram_primary,
    garmin_owner::stored_garmin_fingerprint,
    health_analysis::owner_timezone,
    proactive_control::{
        NotificationDecision, NotificationPolicy, policy::decision_in,
        question_delivery::telegram_notification_connection,
    },
    telegram_binding::{TelegramBindingError, confirmed_pairing},
};
use ga_domain::event_input::known_timezone;
use serde_json::Value;
use sqlx::{Connection, PgConnection, Postgres, Transaction};

pub(crate) async fn queue(
    txn: &mut Transaction<'_, Postgres>,
    activity: &str,
    account: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO app_state(key,value)
         SELECT 'snore-photo:' || $2::text || ':' || (p.payload->>'idempotency_key'),
            jsonb_build_object('activity',p.activity_id,'status','pending',
              'owner',b.owner_id,'binding',b.id,'finished',p.payload->>'finished_utc')
         FROM activity_parts p
         JOIN channel_bindings b ON b.channel='telegram' AND b.confirmed_at <= (p.payload->>'finished_utc')::timestamptz
         WHERE p.activity_id=$1 AND p.kind='fit_snore_night' AND p.sequence=0
           AND (p.payload->>'finished_utc')::timestamptz BETWEEN now()-interval '12 hours' AND now()
           AND (p.payload->>'started_utc')::timestamptz <= (p.payload->>'finished_utc')::timestamptz
           AND NOT EXISTS (SELECT 1 FROM app_state WHERE key='proactive:enabled'
               AND value->'enabled' IS DISTINCT FROM 'true'::jsonb)
           AND (SELECT count(*) FROM channel_bindings WHERE channel='telegram' AND confirmed_at IS NOT NULL)=1
         ON CONFLICT(key) DO NOTHING")
        .bind(activity).bind(account).execute(&mut **txn).await?;
    Ok(())
}

pub struct SnorePhoto {
    // Shared consent, pairing and owner locks survive the commit and the provider call.
    _guard: PgConnection,
    key: String,
    pub night: Value,
    pub timezone: String,
}

impl Database {
    pub async fn claim_snore_photo(
        &self,
        instance: &str,
        chat: i64,
        policy: &NotificationPolicy<'_>,
        now: ga_domain::timestamp::StoredInstant,
    ) -> Result<Option<SnorePhoto>, TelegramBindingError> {
        let pending:bool=sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM app_state WHERE key >= 'snore-photo:' AND key < 'snore-photo;'
             AND updated_at BETWEEN now()-interval '12 hours' AND now() AND value->>'status'='pending')")
            .fetch_one(&self.work).await?;
        if !pending {
            return Ok(None);
        }
        let mut guard = telegram_notification_connection(self, false)
            .await
            .map_err(|_| TelegramBindingError::Busy)?;
        let mut txn = guard.begin().await?;
        sqlx::query("SET LOCAL statement_timeout='1000ms'")
            .execute(&mut *txn)
            .await?;
        crate::check_readiness(&mut txn)
            .await
            .map_err(TelegramBindingError::Storage)?;
        if !telegram_primary(&mut txn, instance).await? {
            return Ok(None);
        }
        let owner = confirmed_pairing(&mut txn, instance, chat).await?;
        let Some(account) = stored_garmin_fingerprint(&mut txn)
            .await
            .map_err(|_| TelegramBindingError::Mismatch)?
        else {
            return Ok(None);
        };
        let row:Option<(String,String)>=sqlx::query_as(
            "SELECT s.key,p.payload::text
             FROM app_state s
             JOIN channel_bindings b ON b.id::text=s.value->>'binding' AND b.owner_id=$1
                AND b.channel='telegram' AND b.channel_instance_id=$2 AND b.external_id=$3 AND b.confirmed_at IS NOT NULL
             JOIN activities a ON a.id=s.value->>'activity' AND a.details ? 'snore_session'
             JOIN activity_parts p ON p.activity_id=a.id AND p.kind='fit_snore_night' AND p.sequence=0
             WHERE s.key >= 'snore-photo:' AND s.key < 'snore-photo;'
               AND s.key=$4 || (p.payload->>'idempotency_key') AND s.value->>'status'='pending'
               AND s.value->>'owner'=$1::uuid::text AND s.value->>'finished'=p.payload->>'finished_utc'
               AND s.updated_at<=now() AND s.updated_at>=now()-interval '12 hours'
               AND (s.value->>'finished')::timestamptz BETWEEN now()-interval '12 hours' AND now()
               AND NOT EXISTS (SELECT 1 FROM module_configs WHERE owner_id=$1
                    AND pack_key IN ('training','sleep') AND NOT collection_enabled)
             ORDER BY s.updated_at LIMIT 1 FOR UPDATE OF s SKIP LOCKED")
            .bind(owner).bind(instance).bind(chat.to_string()).bind(format!("snore-photo:{account}:"))
            .fetch_optional(&mut *txn).await?;
        let Some((key, payload)) = row else {
            return Ok(None);
        };
        let timezone = owner_timezone(&mut txn, policy.timezone)
            .await
            .map_err(|_| TelegramBindingError::Database)?;
        if !known_timezone(&timezone) {
            return Err(TelegramBindingError::Database);
        }
        let settings = NotificationPolicy {
            timezone: &timezone,
            ..*policy
        };
        let decision = decision_in(&mut txn, &settings, now)
            .await
            .map_err(|_| TelegramBindingError::Database)?;
        if decision != NotificationDecision::Allow {
            return Ok(None);
        }
        let night = serde_json::from_str(&payload).map_err(|_| TelegramBindingError::Database)?;
        // Commit before network I/O. A lost response must not trigger another send.
        sqlx::query("UPDATE app_state SET value=value || jsonb_build_object('status','attempted'),updated_at=now() WHERE key=$1")
            .bind(&key).execute(&mut *txn).await?;
        txn.commit().await?;
        Ok(Some(SnorePhoto {
            _guard: guard,
            key,
            night,
            timezone,
        }))
    }

    pub async fn finish_snore_photo(
        &self,
        photo: SnorePhoto,
        result: PhotoOutcome,
    ) -> Result<(), sqlx::Error> {
        let (status, delay) = match result {
            PhotoOutcome::Sent => ("sent", 0),
            PhotoOutcome::Unknown => ("unknown", 0),
            PhotoOutcome::Retry(seconds) => ("pending", seconds.clamp(1, 43200)),
        };
        sqlx::query("UPDATE app_state SET value=value || jsonb_build_object('status',$2::text),
            updated_at=now()+$3::int*interval '1 second' WHERE key=$1 AND value->>'status'='attempted'")
            .bind(photo.key).bind(status).bind(delay).execute(&self.work).await?;
        Ok(())
    }
}

pub enum PhotoOutcome {
    Sent,
    Unknown,
    Retry(i32),
}
