mod backups;
mod garmin;
mod reminders;

use std::{
    env,
    error::Error,
    fmt, future,
    num::NonZeroUsize,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ga_app::{
    garmin_worker::GarminReauthNoticeSettings,
    model_gateway::{ModelEnvironmentError, RuntimeModelSettings},
    telegram_settings::TelegramIngressSettings,
    telegram_transport::{DiaryReminderSettings, TelegramTransport},
};
use ga_archive::Archive;
use ga_db::{
    Database, ReadinessError, WorkTopic,
    fit_ingest::{FitIngestError, FitReplayError},
    jobs::{JobStoreError, RecordedJobStatus},
    replay::{CalendarReplayError, ReplaySelectionError, ReplayWorkerError, RunReplayJob},
    runtime_lease::RuntimeLeaseError,
};
use ga_domain::{event_input::known_timezone, timestamp::StoredInstant};
use ga_fit::{ExportLimits, MAX_FIT_BYTES};
use tokio::{signal, sync::watch, time::Instant};

use crate::{
    configuration,
    extensions::{ScheduledChannelPlugins, ScheduledSourcePlugins},
};

const WORKER_IDLE: Duration = Duration::from_secs(30);
const CLAIM_RETRY: Duration = Duration::from_secs(5);
const REPLAY_BUSY_RETRY_MICROSECONDS: i64 = 2_000_000;
const PLAN_BUSY: Duration = Duration::from_secs(30);
const PLAN_IDLE: Duration = Duration::from_mins(15);
const LEASE_SECONDS: u32 = 120;
const MAX_JSON_BYTES: u64 = 8 * 1024 * 1024;
pub(crate) const FIT_EXPORT_LIMITS: ExportLimits = ExportLimits {
    max_bytes: MAX_FIT_BYTES,
    max_zip_entries: match NonZeroUsize::new(4096) {
        Some(limit) => limit,
        None => NonZeroUsize::MIN,
    },
    // A 100 MiB FIT can expand into hundreds of thousands of JSONB rows.
    // Allow time for the database to stage those rows on a single CPU.
    max_duration: Duration::from_secs(600),
};

#[derive(Debug)]
pub enum ReplayServiceError {
    Configuration,
    Archive,
    TelegramConfiguration,
    Clock,
    Shutdown,
    Planning(ReplaySelectionError),
    Lease(RuntimeLeaseError),
    Jobs(JobStoreError),
}

impl fmt::Display for ReplayServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration => f.write_str("Archive replay configuration is invalid"),
            Self::Archive => f.write_str("Could not open the existing Garmin archive"),
            Self::TelegramConfiguration => f.write_str("Telegram worker configuration is invalid"),
            Self::Clock => f.write_str("Archive replay clock cannot be represented"),
            Self::Shutdown => f.write_str("Could not listen for a worker shutdown signal"),
            Self::Planning(error) => error.fmt(f),
            Self::Lease(error) => error.fmt(f),
            Self::Jobs(error) => error.fmt(f),
        }
    }
}
impl Error for ReplayServiceError {}

struct Configuration {
    database_url: String,
    raw_archive: PathBuf,
    timezone: String,
    locale: String,
}

impl Configuration {
    fn read() -> Result<Self, ReplayServiceError> {
        let [url, path, timezone, locale] =
            configuration::read(["GA_DATABASE_URL", "GA_DATA_DIR", "GA_TIMEZONE", "GA_LOCALE"])
                .map_err(|_| ReplayServiceError::Configuration)?;
        let database_url = url
            .filter(|url| !url.is_empty())
            .ok_or(ReplayServiceError::Configuration)?;
        let data_dir = PathBuf::from(path.unwrap_or_else(|| "data".into()));
        let raw_archive = std::path::absolute(data_dir)
            .map_err(|_| ReplayServiceError::Configuration)?
            .join("raw");
        let timezone = timezone.unwrap_or_else(|| "Europe/Bratislava".into());
        if !known_timezone(&timezone) {
            return Err(ReplayServiceError::Configuration);
        }
        Ok(Self {
            database_url,
            raw_archive,
            timezone,
            locale: locale.unwrap_or_else(|| "ru".into()),
        })
    }
}

struct TelegramWorker {
    settings: TelegramIngressSettings,
    transport: TelegramTransport,
    reminders: DiaryReminderSettings,
    garmin_notice: Option<GarminReauthNoticeSettings>,
}

fn telegram_configuration(timezone: &str) -> Result<Option<TelegramWorker>, ReplayServiceError> {
    let failure = |_| ReplayServiceError::TelegramConfiguration;
    let [
        token,
        user,
        integrations,
        garmin_auth_url,
        garmin_email,
        garmin_password,
        garmin_tokens,
    ] = configuration::read([
        "GA_TELEGRAM_BOT_TOKEN",
        "GA_TELEGRAM_USER_ID",
        "GA_INTEGRATIONS",
        "GA_GARMIN_AUTH_URL",
        "GA_GARMIN_EMAIL",
        "GA_GARMIN_PASSWORD_SECRET_VERSION",
        "GA_TOKEN_DIR",
    ])
    .map_err(failure)?;
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(None);
    };
    let Some(settings) =
        TelegramIngressSettings::selected(user.as_deref(), integrations.as_deref())
            .map_err(|_| ReplayServiceError::TelegramConfiguration)?
    else {
        return Ok(None);
    };
    let transport =
        TelegramTransport::new(&token).map_err(|_| ReplayServiceError::TelegramConfiguration)?;
    let reminders =
        reminders::settings(timezone).map_err(|_| ReplayServiceError::TelegramConfiguration)?;
    Ok(Some(TelegramWorker {
        settings,
        transport,
        garmin_notice: GarminReauthNoticeSettings::resolve(
            integrations.as_deref(),
            &PathBuf::from(garmin_tokens.unwrap_or_else(|| "tokens/garmin".into())),
            garmin_auth_url.as_deref(),
            garmin_email.as_deref(),
            garmin_password,
        )
        .ok()
        .flatten(),
        reminders,
    }))
}

pub(crate) fn model_settings() -> Option<RuntimeModelSettings> {
    let settings = RuntimeModelSettings::resolve(
        |name| {
            configuration::read([name])
                .map(|[value]| value)
                .map_err(|_| ModelEnvironmentError::Invalid)
        },
        |name| match env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => Err(ModelEnvironmentError::Invalid),
        },
    );
    match settings {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("{error}");
            None
        }
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn run(once: bool, worker: bool) -> Result<(), ReplayServiceError> {
    let config = Configuration::read()?;
    let telegram = worker
        .then(|| telegram_configuration(&config.timezone))
        .transpose()?
        .flatten();
    let database = Database::connect_lazy(&config.database_url)
        .map_err(|_| ReplayServiceError::Configuration)?;
    let garmin = worker
        .then(|| match garmin::GarminWorkerSettings::read() {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("{error}");
                None
            }
        })
        .flatten();
    let backups = worker
        .then(|| match backups::ScheduledBackups::read() {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("{error}");
                None
            }
        })
        .flatten();
    let sources = worker
        .then(|| match ScheduledSourcePlugins::read() {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("{error}");
                None
            }
        })
        .flatten();
    let channels = worker
        .then(|| match ScheduledChannelPlugins::read() {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("{error}");
                None
            }
        })
        .flatten();
    let selected_model = telegram.as_ref().and_then(|_| model_settings());
    let model_configuration = selected_model
        .as_ref()
        .map(RuntimeModelSettings::configured);
    let model_gateway = if let Some(settings) = &model_configuration {
        settings.gateway(database.clone(), false, clock()?).ok()
    } else {
        None
    };
    let reminders_available = model_gateway.is_some();
    let archive = Arc::new(
        Archive::open_read_only(&config.raw_archive).map_err(|_| ReplayServiceError::Archive)?,
    );
    let mut singleton = database
        .acquire_runtime_lease()
        .await
        .map_err(ReplayServiceError::Lease)?;
    let timezone = singleton
        .owner_timezone()
        .await
        .map_err(ReplayServiceError::Lease)?
        .unwrap_or_else(|| config.timezone.clone());
    if worker {
        singleton
            .publish_worker_heartbeat()
            .await
            .map_err(ReplayServiceError::Lease)?;
    }
    let backup_worker = if backups.is_some() {
        Some(
            singleton
                .worker_identity()
                .await
                .map_err(ReplayServiceError::Lease)?,
        )
    } else {
        None
    };
    #[cfg(unix)]
    let mut terminate = signal::unix::signal(signal::unix::SignalKind::terminate())
        .map_err(|_| ReplayServiceError::Shutdown)?;
    let shutdown = async move {
        #[cfg(unix)]
        tokio::select! {
            result = signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
        #[cfg(not(unix))]
        signal::ctrl_c().await
    };
    println!(
        "{}",
        if worker {
            "Garmin AI worker ready"
        } else {
            "Archive replay worker ready"
        }
    );
    let (recovered, wait_for_recovery) = watch::channel(false);
    let receive = async {
        if let Some(telegram) = &telegram {
            telegram
                .transport
                .run_receiver_with_reminders(
                    &database,
                    &mut singleton,
                    &telegram.settings,
                    recovered,
                )
                .await
                .map_err(ReplayServiceError::Lease)
        } else {
            singleton
                .while_held(future::pending::<()>())
                .await
                .map_err(ReplayServiceError::Lease)
        }
    };
    let telegram_work = async {
        if let Some(TelegramWorker {
            transport,
            settings,
            reminders,
            garmin_notice,
        }) = &telegram
        {
            tokio::select! {
                result = transport.run_acknowledgements(&database, settings) => result,
                result = transport.run_owner_controls(&database, settings, u16::from(reminders.daily_budget), &config.timezone) => result,
                result = transport.run_local_diary(&database, settings, &config.timezone) => result,
                result = transport.run_tracker_setup(&database, settings, &config.timezone, &config.locale, reminders_available) => result,
                result = transport.run_tracker_forms(&database, settings, &config.timezone, &config.locale, reminders_available) => result,
                result = transport.run_local_text(&database, settings, &config.locale, reminders_available) => result,
                result = transport.run_replies_with_garmin_notices(&database, settings, garmin_notice.as_ref()) => result,
                result = transport.run_tracker_checkins(&database, settings, reminders, wait_for_recovery.clone()) => result,
                result = transport.run_snore_photos(&database, settings, reminders, wait_for_recovery.clone()) => result,
                result = transport.run_trend_notifications(&database, settings, reminders, wait_for_recovery.clone()) => result,
                result = async {
                    if let (Some(selected), Some(gateway)) = (&model_configuration, &model_gateway) {
                        transport.run_model_diary(&database,settings,selected,gateway,&config.timezone,&config.locale).await;
                    }
                    future::pending::<()>().await;
                } => result,
                result = async {
                    if reminders_available {
                        transport.run_diary_reminders(&database, settings, reminders, wait_for_recovery.clone()).await;
                    }
                    future::pending::<()>().await;
                } => result,
            }
        }
        future::pending::<Result<(), ReplayServiceError>>().await
    };
    let garmin_work = async {
        if let Some(settings) = &garmin {
            Box::pin(settings.run(
                &database,
                &config.raw_archive,
                &config.timezone,
                backups.is_some() && backup_worker.is_some(),
            ))
            .await
        } else {
            future::pending().await
        }
    };
    let backup_work = async {
        if let (Some(settings), Some(worker)) = (&backups, backup_worker) {
            settings.run(&database, worker, telegram.is_some()).await
        } else {
            future::pending().await
        }
    };
    let source_work = async {
        if let Some(sources) = &sources {
            sources.run(&database).await
        } else {
            future::pending().await
        }
    };
    let channel_work = async {
        if let Some(channels) = &channels {
            channels.run(&database).await
        } else {
            future::pending().await
        }
    };
    let web_reminders = async {
        if worker {
            if let Some(telegram) = &telegram {
                reminders::run_web(&database, &telegram.reminders).await;
            }
            match reminders::settings(&config.timezone) {
                Ok(settings) => reminders::run_web(&database, &settings).await,
                Err(error) => eprintln!("{error}"),
            }
        }
        future::pending().await
    };
    let trend_generation = async {
        if worker {
            reminders::run_trend_generation(&database, &config.timezone).await;
        }
        future::pending().await
    };
    tokio::select! {
        biased;
        result = shutdown => result.map_err(|_| ReplayServiceError::Shutdown),
        _ = database.run_work_wakeups() => future::pending().await,
        result = receive => result,
        result = telegram_work => result,
        result = garmin_work => result,
        result = backup_work => result,
        result = source_work => result,
        result = channel_work => result,
        result = web_reminders => result,
        result = trend_generation => result,
        result = process_archive(&database, archive, &timezone, once) => result,
    }
}

async fn process_archive(
    database: &Database,
    archive: Arc<Archive>,
    timezone: &str,
    once: bool,
) -> Result<(), ReplayServiceError> {
    // Subscribe before the first claim so a commit between an empty claim and
    // waiting is retained. The database listener also wakes future retries.
    let mut work = database.work_subscription(WorkTopic::Replay);
    let mut next_plan = Instant::now();
    loop {
        if Instant::now() >= next_plan {
            let delay = match database.schedule_bound_replay(clock()?).await {
                Ok(plan) if plan.plan_again_soon() => PLAN_BUSY,
                Ok(_) => PLAN_IDLE,
                Err(
                    error @ (ReplaySelectionError::StatementCanceled
                    | ReplaySelectionError::Unavailable(ReadinessError::Unavailable)),
                ) if !once => {
                    eprintln!("Archive replay planning will retry: {error}");
                    PLAN_BUSY
                }
                Err(error) => return Err(ReplayServiceError::Planning(error)),
            };
            next_plan = Instant::now() + delay;
        }
        let lease = match database.claim_replay_job(clock()?, LEASE_SECONDS).await {
            Ok(lease) => lease,
            Err(JobStoreError::Busy) if !once => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(
                error @ (JobStoreError::StatementCanceled
                | JobStoreError::Storage(ReadinessError::Unavailable)),
            ) if !once => {
                eprintln!("Archive replay job claim will retry: {error}");
                tokio::time::sleep(CLAIM_RETRY).await;
                continue;
            }
            Err(error) => return Err(ReplayServiceError::Jobs(error)),
        };
        if let Some(lease) = lease {
            let outcome = database
                .run_replay_job(
                    RunReplayJob {
                        lease: &lease,
                        configured_timezone: timezone,
                        max_json_bytes: MAX_JSON_BYTES,
                        fit_limits: FIT_EXPORT_LIMITS,
                    },
                    archive.clone(),
                    || false,
                )
                .await;
            let status = match outcome {
                Ok(result) => Some(result.job),
                Err(error) => {
                    if let ReplayWorkerError::Fit(FitReplayError::Publication(
                        FitIngestError::Stage(stage),
                    )) = &error
                    {
                        eprintln!("{stage}");
                    }
                    let busy_until = if matches!(
                        error,
                        ReplayWorkerError::Json(CalendarReplayError::Busy)
                            | ReplayWorkerError::Fit(FitReplayError::Busy)
                    ) {
                        let retry = clock()?.unix_microseconds() + REPLAY_BUSY_RETRY_MICROSECONDS;
                        Some(
                            StoredInstant::from_unix_microseconds(retry)
                                .map_err(|_| ReplayServiceError::Clock)?,
                        )
                    } else {
                        None
                    };
                    loop {
                        match database.fail_replay_job(&lease, busy_until).await {
                            Ok(status) => break Some(status),
                            Err(JobStoreError::LeaseLost) => break None,
                            Err(error @ JobStoreError::Storage(ReadinessError::Unavailable))
                                if !once =>
                            {
                                eprintln!("Archive replay failure recording will retry: {error}");
                                tokio::time::sleep(CLAIM_RETRY).await;
                            }
                            Err(error) => return Err(ReplayServiceError::Jobs(error)),
                        }
                    }
                }
            };
            println!(
                "{}",
                match status {
                    Some(RecordedJobStatus::Completed) => "Archive replay completed",
                    Some(RecordedJobStatus::Deferred) => "Archive replay scheduled to retry",
                    Some(RecordedJobStatus::Failed) => "Archive replay failed",
                    None => "Archive replay claim expired",
                }
            );
        } else if once {
            println!("No archive replay is due");
        } else {
            work.wait(WORKER_IDLE.min(next_plan.saturating_duration_since(Instant::now())))
                .await;
        }
        if once {
            return Ok(());
        }
    }
}

fn clock() -> Result<StoredInstant, ReplayServiceError> {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| i64::try_from(time.as_micros()).ok())
        .ok_or(ReplayServiceError::Clock)?;
    StoredInstant::from_unix_microseconds(micros).map_err(|_| ReplayServiceError::Clock)
}
