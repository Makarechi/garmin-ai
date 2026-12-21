mod chart;

use super::{MAX_ACK_BYTES, TelegramTransport, TelegramTransportError, send::observed_reference};
use crate::telegram_settings::TelegramIngressSettings;
use ga_db::{Database, proactive_control::snore::PhotoOutcome};
use reqwest::{
    header::ACCEPT_ENCODING,
    multipart::{Form, Part},
};
use std::{future, time::Duration};
use tokio::{sync::watch, time::sleep};

impl TelegramTransport {
    pub async fn run_snore_photos(
        &self,
        db: &Database,
        settings: &TelegramIngressSettings,
        reminders: &super::DiaryReminderSettings,
        mut ready: watch::Receiver<bool>,
    ) -> ! {
        // This is a requested report, independent of the diary question budget.
        // Explicit /pause, quiet hours and current channel controls still apply.
        let policy = ga_db::proactive_control::NotificationPolicy {
            daily_budget: None,
            default_enabled: true,
            ..reminders.policy()
        };
        loop {
            if ready.wait_for(|ready| *ready).await.is_err() {
                future::pending::<()>().await;
            }
            let chat = settings.external_owner_id();
            if let Ok(now) = super::poller::wall_clock()
                && let Ok(Some(photo)) = db
                    .claim_snore_photo(settings.instance_id(), chat, &policy, now)
                    .await
            {
                let image = tokio::task::spawn_blocking(move || {
                    let image = chart::render(&photo.night, &photo.timezone);
                    (photo, image)
                })
                .await;
                if let Ok((photo, png)) = image {
                    let result = if let Some(png) = png {
                        if *ready.borrow() && settings.confirmed_binding(db).await.is_ok() {
                            match self.send_snore_photo(chat, png).await {
                                Ok(()) => PhotoOutcome::Sent,
                                Err(TelegramTransportError::RateLimited(delay)) => {
                                    PhotoOutcome::Retry(
                                        i32::try_from(delay.as_secs()).unwrap_or(i32::MAX),
                                    )
                                }
                                Err(_) => PhotoOutcome::Unknown,
                            }
                        } else {
                            PhotoOutcome::Retry(30)
                        }
                    } else {
                        PhotoOutcome::Unknown
                    };
                    let _ = db.finish_snore_photo(photo, result).await;
                }
            }
            sleep(Duration::from_secs(30)).await;
        }
    }

    pub(super) async fn send_snore_photo(
        &self,
        chat: i64,
        png: Vec<u8>,
    ) -> Result<(), TelegramTransportError> {
        let part = Part::bytes(png)
            .file_name("night.png")
            .mime_str("image/png")
            .map_err(|_| TelegramTransportError::InvalidInput)?;
        let caption = concat!(
            "Звуки, похожие на храп. Часы не определяют, кто издавал звук. ",
            "Время интервалов приблизительное, пропуски не означают тишину."
        );
        let form = Form::new()
            .text("chat_id", chat.to_string())
            .text("protect_content", "true")
            .text("caption", caption)
            .part("photo", part);
        let response = self
            .delivery
            .post(format!("{}/sendPhoto", self.base))
            .header(ACCEPT_ENCODING, "identity")
            .multipart(form)
            .send()
            .await
            .map_err(|_| TelegramTransportError::Unavailable)?;
        let message = Self::result(response, MAX_ACK_BYTES).await?;
        observed_reference(&message, chat)?;
        Ok(())
    }
}
