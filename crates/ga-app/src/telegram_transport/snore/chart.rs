//! Draw on a fixed-size canvas with an embedded Cyrillic font. No filesystem,
//! system fonts, temporary medical records or external rendering services.
use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use jiff::{Timestamp, tz};
use serde_json::Value;

type Color = [u8; 3];
const INK: Color = [22, 41, 69];
const MUTED: Color = [72, 96, 123];
const BLUE: Color = [39, 87, 197];
const SEA: Color = [5, 132, 126];
const GAP: Color = [236, 166, 63];
const W: usize = 1200;
const H: usize = 810;

struct Canvas {
    pixels: Vec<u8>,
    font: FontRef<'static>,
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
impl Canvas {
    fn rect(&mut self, left: usize, top: usize, right: usize, bottom: usize, color: Color) {
        for y in top..bottom.min(H) {
            for x in left..right.min(W) {
                let i = 3 * (y * W + x);
                self.pixels[i..i + 3].copy_from_slice(&color);
            }
        }
    }

    fn text(&mut self, x: usize, y: usize, size: f32, text: &str, color: Color) {
        let font = self.font.as_scaled(PxScale::from(size));
        let mut cursor = x as f32;
        for c in text.chars() {
            let mut glyph = font.scaled_glyph(c);
            glyph.position = point(cursor, y as f32);
            cursor += font.h_advance(glyph.id);
            if let Some(shape) = font.outline_glyph(glyph) {
                let bounds = shape.px_bounds();
                shape.draw(|dx, dy, a| {
                    let x = (bounds.min.x + dx as f32) as usize;
                    let y = (bounds.min.y + dy as f32) as usize;
                    if x < W && y < H {
                        let i = 3 * (y * W + x);
                        for (pixel, channel) in self.pixels[i..i + 3].iter_mut().zip(color) {
                            *pixel = (f32::from(*pixel) * (1.0 - a) + f32::from(channel) * a)
                                .round() as u8;
                        }
                    }
                });
            }
        }
    }

    fn png(&self) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, W as u32, H as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder
            .write_header()
            .ok()?
            .write_image_data(&self.pixels)
            .ok()?;
        Some(bytes)
    }
}

fn duration(ms: u64) -> String {
    match ms {
        1..1000 => "< 1 с".to_owned(),
        0..60000 => format!("{} с", ms / 1000),
        60_000..3_600_000 => format!("{} мин {:02} с", ms / 60_000, ms / 1000 % 60),
        _ => format!("{} ч {:02} мин", ms / 3_600_000, ms / 60_000 % 60),
    }
}

pub(super) fn render(night: &Value, timezone: &str) -> Option<Vec<u8>> {
    let zone = tz::db().get(timezone).ok()?;
    let start = night["started_utc"].as_str()?.parse::<Timestamp>().ok()?;
    let finish = night["finished_utc"]
        .as_str()?
        .parse::<Timestamp>()
        .ok()?
        .to_zoned_datetime(zone.clone());
    let local = start.to_zoned_datetime(zone.clone());
    let elapsed = night["elapsed_ms"].as_u64()?;
    let bins = night["timeline"].as_array()?;
    if bins.len() > 144 || elapsed > 43_200_000 {
        return None;
    }
    let mut canvas = Canvas {
        pixels: vec![255; W * H * 3],
        font: FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT).ok()?,
    };
    canvas.rect(0, 0, W, 10, BLUE);
    canvas.text(52, 80, 54.0, "Звуки, похожие на храп", INK);
    canvas.text(
        52,
        132,
        35.0,
        &format!(
            "{}  —  {}    ·    {timezone}",
            local.strftime("%d.%m %H:%M"),
            finish.strftime("%d.%m.%Y %H:%M")
        ),
        MUTED,
    );
    canvas.rect(48, 164, 1152, 283, [241, 246, 253]);
    let summary = &night["summary"];
    let valid = summary["usable_audio_ms"].as_u64()?;
    let coverage = summary["coverage_percent"].as_f64().unwrap_or_default();
    for (x, label, value) in [
        (
            72,
            "Похожий звук",
            if valid > 0 {
                duration(summary["snore_like_ms"].as_u64()?)
            } else {
                "Нет данных".into()
            },
        ),
        (
            485,
            "Эпизоды",
            if valid > 0 {
                summary["episodes"].as_u64()?.to_string()
            } else {
                "—".into()
            },
        ),
        (
            810,
            "Доля записи",
            format!("{coverage:.1} %").replace('.', ","),
        ),
    ] {
        canvas.text(x, 205, 32.0, label, MUTED);
        canvas.text(x, 260, 51.0, &value, INK);
    }
    canvas.text(
        52,
        340,
        34.0,
        "Секунды похожего звука за каждые 5 минут",
        INK,
    );
    let peak = bins
        .iter()
        .filter_map(|b| b["snore_like_ms"].as_u64())
        .max()
        .unwrap_or(0);
    let scale = [3, 6, 15, 30, 60, 120, 180, 240, 300]
        .into_iter()
        .find(|max| peak <= max * 1000)?;
    const LEFT: usize = 107;
    const WIDTH: usize = 1008;
    const BASE: usize = 585;
    for line in 0..=3 {
        let y = BASE - line * 69;
        canvas.rect(LEFT, y, LEFT + WIDTH, y + 2, [218, 227, 237]);
        canvas.text(
            38,
            y + 9,
            32.0,
            &(scale * line as u64 / 3).to_string(),
            MUTED,
        );
    }
    let position =
        |ms: u64| LEFT + usize::try_from(ms * WIDTH as u64 / elapsed.max(1)).unwrap_or_default();
    for bin in bins {
        let offset = bin["offset_ms"].as_u64()?;
        let length = bin["duration_ms"].as_u64()?;
        let usable = bin["usable_audio_ms"].as_u64()?;
        let sound = bin["snore_like_ms"].as_u64()?;
        if length == 0
            || offset > elapsed
            || length > elapsed - offset
            || usable > length
            || sound > usable
        {
            return None;
        }
        let left = position(offset);
        let right = position(offset + length).max(left + 1);
        if usable == 0 {
            canvas.rect(left, BASE - 207, right, BASE, [253, 240, 216]);
        }
        if sound > 0 {
            let height = usize::try_from((sound * 207).div_ceil(scale * 1000))
                .ok()?
                .max(2);
            canvas.rect(
                left,
                BASE - height,
                right.saturating_sub(1).max(left + 1),
                BASE,
                BLUE,
            );
        }
        let missing = usize::try_from(((length - usable) * 24 + length / 2) / length).ok()?;
        canvas.rect(left, 602, right, 602 + missing, GAP);
        canvas.rect(left, 602 + missing, right, 626, SEA);
    }
    if valid == 0 {
        canvas.text(346, 491, 42.0, "Нет пригодной записи", INK);
    } else if peak == 0 {
        canvas.text(315, 491, 42.0, "Похожий звук не обнаружен", INK);
    }
    let ticks = if elapsed < 300_000 { 1 } else { 6 };
    for i in 0..=ticks {
        let ms = elapsed * i / ticks;
        let time = Timestamp::from_millisecond(start.as_millisecond() + i64::try_from(ms).ok()?)
            .ok()?
            .to_zoned_datetime(zone.clone());
        canvas.text(
            LEFT + WIDTH * usize::try_from(i).ok()? / usize::try_from(ticks).ok()? - 38,
            669,
            32.0,
            &time.strftime("%H:%M").to_string(),
            MUTED,
        );
    }
    for (x, color, title) in [(52, SEA, "Есть запись"), (317, GAP, "Пропуски")] {
        canvas.rect(x, 707, x + 22, 729, color);
        canvas.text(x + 34, 729, 32.0, title, INK);
    }
    canvas.text(
        670,
        729,
        32.0,
        &format!(
            "Без записи   {}",
            duration(summary["missing_audio_ms"].as_u64()?)
        ),
        MUTED,
    );
    let note = if night["time_alignment"]["wall_clock_discrepancy_ms"]
        .as_i64()?
        .unsigned_abs()
        > 60_000
    {
        "Время на часах менялось. Шкала построена от начала записи.".into()
    } else if local.offset() != finish.offset() {
        format!(
            "Переход с UTC{} на UTC{}. Источник звука неизвестен.",
            local.offset(),
            finish.offset()
        )
    } else if night["status"] != "complete"
        || night["time_alignment"]["unobserved_tail_after_recovery"] == true
    {
        "Запись неполная. Источник звука неизвестен.".into()
    } else {
        "Время приблизительное. Источник звука неизвестен.".into()
    };
    canvas.text(52, 779, 31.0, &note, MUTED);
    canvas.png()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ga_fit::{ExportLimits, MAX_FIT_BYTES, visit_activity_projection};
    use std::{env, error::Error, fs, num::NonZeroUsize, time::Duration};

    #[test]
    #[ignore = "requires private original and output path"]
    fn snore_preview() -> Result<(), Box<dyn Error>> {
        let file = fs::File::open(env::var("GA_SNORE_FIT")?)?;
        let limits = ExportLimits {
            max_bytes: MAX_FIT_BYTES,
            max_zip_entries: NonZeroUsize::MIN,
            max_duration: Duration::from_secs(10),
        };
        let mut night = Value::Null;
        visit_activity_projection(
            file,
            limits,
            || false,
            |row| {
                night = row.message.payload;
                Ok(())
            },
        )?;
        let image = render(&night, "Europe/Bratislava").ok_or("no chart")?;
        fs::write(env::var("GA_SNORE_PREVIEW")?, image)?;
        Ok(())
    }

    #[test]
    fn snore_missing_and_dst() {
        let night = serde_json::json!({"started_utc":"2026-10-25T00:55:00Z","finished_utc":"2026-10-25T01:05:00Z",
            "timeline":[{"offset_ms":0,"duration_ms":300_000,"usable_audio_ms":0,"snore_like_ms":0},
                        {"offset_ms":300_000,"duration_ms":300_000,"usable_audio_ms":0,"snore_like_ms":0}],
            "elapsed_ms":600_000,"summary":{"usable_audio_ms":0,"missing_audio_ms":600_000},
            "time_alignment":{"wall_clock_discrepancy_ms":0}});
        assert!(render(&night, "Missing/Zone").is_none());
        assert!(
            render(&night, "Europe/Bratislava")
                .is_some_and(|png| png.starts_with(b"\x89PNG\r\n\x1a\n"))
        );
    }
}
