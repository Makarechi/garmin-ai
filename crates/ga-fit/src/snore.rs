//! Schema 1 from `scripts/snore/import_fit.py`. Decode only a complete original
//! export. The ordinary profile reader cannot handle the missing message 207.
use crate::{
    ByteOrder, FitError, FitWireMessage,
    wire::{WireRecord, visit_fit_records},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) const LIMIT: u64 = 8 * 1024 * 1024;
const INVALID: FitError = FitError::InvalidRecord;
const APP: &str = "745805cf26ed4d659432aa5b6f63d3a1";
const ID: [u8; 16] = 0x7458_05cf_26ed_4d65_9432_aa5b_6f63_d3a1_u128.to_be_bytes();
const ID_LE: [u8; 16] = 0xcf05_5874_ed26_654d_9432_aa5b_6f63_d3a1_u128.to_be_bytes();
const BIN: u32 = 300_000;
const SESSION: &[(u8, u8)] = &[
    (0, 1),
    (2, 4),
    (5, 4),
    (6, 4),
    (7, 4),
    (8, 4),
    (26, 33),
    (30, 88),
];
const LAP: &[(u8, u8)] = &[(40, 4), (41, 2), (42, 1), (43, 64), (44, 64), (45, 64)];
const NAMES: [&str; 8] = [
    "snm_schema",
    "snm_session_id",
    "snm_elapsed_ms",
    "snm_valid_ms",
    "snm_snore_ms",
    "snm_episodes",
    "snm_app_id",
    "snm_metadata",
];
const REASONS: [&str; 14] = [
    "none",
    "user",
    "background",
    "capture",
    "format",
    "parser",
    "overrun",
    "no_audio",
    "battery",
    "storage",
    "system",
    "limit",
    "clock",
    "memory",
];

pub(super) fn candidate(bytes: &[u8]) -> bool {
    memchr::memmem::find(bytes, APP.as_bytes()).is_some()
}

fn native(message: &FitWireMessage, n: u8) -> &[u8] {
    message
        .fields
        .iter()
        .find(|f| f.developer_data_index.is_none() && f.number == n)
        .map_or(&[], |f| &f.bytes)
}

fn uint(bytes: &[u8]) -> Result<u32, FitError> {
    match bytes {
        [a] if *a != 255 => Ok(u32::from(*a)),
        [a, b] if bytes != [255; 2] => Ok(u32::from(u16::from_le_bytes([*a, *b]))),
        [a, b, c, d] if bytes != [255; 4] => Ok(u32::from_le_bytes([*a, *b, *c, *d])),
        _ => Err(INVALID),
    }
}

fn description(message: &FitWireMessage, position: usize) -> Result<(u8, bool), FitError> {
    let [number] = native(message, 1) else {
        return Err(INVALID);
    };
    let base = match number {
        0 | 42 => 2,
        41 => 4,
        26 => 7,
        2 | 5..=8 | 30 | 40 | 43..=45 => 6,
        _ => return Err(INVALID),
    };
    if !matches!(native(message,2),[b] if b&31==base)
        || !matches!(native(message, 6), [] | [1 | 255])
        || !matches!(native(message, 7), [] | [0 | 127])
        || native(message, 5).iter().any(|b| *b != 0)
    {
        return Err(INVALID);
    }
    let name = native(message, 3)
        .split(|b| *b == 0)
        .next()
        .unwrap_or_default();
    let exact = SESSION
        .get(position)
        .is_some_and(|(id, _)| id == number && NAMES[position].as_bytes() == name)
        && native(message, 14) == [18, 0];
    Ok((*number, exact))
}

pub(super) fn decode(bytes: &[u8], cancelled: &dyn Fn() -> bool) -> Result<Value, FitError> {
    let mut identity = None;
    let mut descriptions = Vec::new();
    let mut session = None;
    let mut laps = Vec::new();
    let mut developer = None;
    let inventory = visit_fit_records(bytes, LIMIT, cancelled, |record| {
        match record {
            WireRecord::Frame => (),
            WireRecord::Definition(_, def) => {
                let mut fields = def
                    .fields
                    .iter()
                    .filter_map(|f| f.developer_data_index.map(|id| (f.number, f.size, id)))
                    .peekable();
                let layout = match def.global_number {
                    18 => SESSION,
                    19 => LAP,
                    _ if fields.peek().is_none() => return Ok(()),
                    _ => return Err(INVALID),
                };
                let index = fields.peek().ok_or(INVALID)?.2;
                if def.order != ByteOrder::Little
                    || developer.replace(index).is_some_and(|old| old != index)
                    || !fields.eq(layout.iter().map(|&(n, w)| (n, w, index)))
                {
                    return Err(INVALID);
                }
            }
            WireRecord::Message(m) => match m.global_number {
                207 => {
                    if identity.is_some() {
                        return Err(INVALID);
                    }
                    let raw = native(m, 1);
                    if raw != ID && raw != ID_LE && raw != [0; 16] {
                        return Err(INVALID);
                    }
                    let [index] = native(m, 3) else {
                        return Err(INVALID);
                    };
                    identity = Some((*index, raw != [0; 16]));
                }
                206 => {
                    let [index] = native(m, 0) else {
                        return Err(INVALID);
                    };
                    if descriptions.len() >= 14
                        || developer.replace(*index).is_some_and(|old| old != *index)
                    {
                        return Err(INVALID);
                    }
                    let (number, exact) = description(m, descriptions.len())?;
                    if descriptions.iter().any(|&(n, _)| n == number) {
                        return Err(INVALID);
                    }
                    descriptions.push((number, exact));
                }
                18 | 19 => {
                    let fields = m
                        .fields
                        .iter()
                        .filter(|f| f.developer_data_index.is_some())
                        .map(|f| f.bytes.clone())
                        .collect::<Vec<_>>();
                    match m.global_number {
                        18 if session.is_none() => session = Some(fields),
                        19 if laps.len() < 10 => laps.push(fields),
                        _ => return Err(INVALID),
                    }
                }
                _ => (),
            },
        }
        Ok(())
    })?;
    if inventory.member.frames != 1 {
        return Err(INVALID);
    }
    let verified = match identity {
        None if developer == Some(0)
            && descriptions.len() == 8
            && descriptions.iter().all(|d| d.1) =>
        {
            false
        }
        Some((index, verified)) if developer == Some(index) && descriptions.len() == 14 => verified,
        _ => return Err(INVALID),
    };
    let s = session.ok_or(INVALID)?;
    if s[6].strip_suffix(&[0]) != Some(APP.as_bytes()) || uint(&s[0])? != 1 {
        return Err(INVALID);
    }
    let mut night = normalize(&s, &laps, verified)?;
    use std::fmt::Write;
    let mut digest = String::new();
    for byte in Sha256::digest(bytes) {
        write!(digest, "{byte:02x}").map_err(|_| INVALID)?;
    }
    night["provenance"] = json!({"source":"original_fit","sha256":digest,"integrity_checked":true});
    Ok(night)
}

fn utc(epoch: u32, offset: u32) -> Result<String, FitError> {
    let start = OffsetDateTime::from_unix_timestamp(i64::from(epoch)).map_err(|_| INVALID)?;
    (start + time::Duration::milliseconds(i64::from(offset)))
        .format(&Rfc3339)
        .map_err(|_| INVALID)
}

fn percent(part: u32, total: u32) -> Option<f64> {
    (total > 0).then(|| 100.0 * f64::from(part) / f64::from(total))
}

fn normalize(s: &[Vec<u8>], laps: &[Vec<Vec<u8>>], verified: bool) -> Result<Value, FitError> {
    let [id, elapsed, valid, snore, episodes] = [
        uint(&s[1])?,
        uint(&s[2])?,
        uint(&s[3])?,
        uint(&s[4])?,
        uint(&s[5])?,
    ];
    let metadata = s[7]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| uint(bytes))
        .collect::<Result<Vec<_>, _>>()?;
    let &[
        model,
        start,
        finish,
        status,
        reason,
        bin,
        count,
        source,
        quality,
        recovered,
        capture,
        parser,
        overruns,
        interruptions,
        timing,
        storage,
        battery_start,
        battery_end,
        version,
        exported,
        rate,
        last,
    ] = metadata.as_slice()
    else {
        return Err(INVALID);
    };
    if !(1..=3).contains(&model)
        || source != 0
        || quality != 0
        || !(1..=3).contains(&status)
        || reason >= 14
        || bin != BIN
        || count != elapsed.div_ceil(BIN)
        || count > 144
        || snore > valid
        || valid > elapsed
        || (snore == 0) != (episodes == 0)
        || recovered > 1
        || battery_start.max(battery_end) > 10000
        || !matches!(rate, 0 | 8000 | 16000)
        || last > elapsed
        || (valid == 0) != (last == 0)
    {
        return Err(INVALID);
    }
    let mut bins = vec![Value::Null; count as usize];
    let mut padding = false;
    let mut totals = [0_u64; 3];
    for lap in laps {
        let session = uint(&lap[0])?;
        let first = uint(&lap[1])?;
        let size = uint(&lap[2])?;
        if size == 0 {
            if padding || session != 0 || first != 0 {
                return Err(INVALID);
            }
            padding = true;
        } else if session != id
            || !first.is_multiple_of(16)
            || first >= count
            || size != (count - first).min(16)
        {
            return Err(INVALID);
        }
        for i in 0..16 {
            let at = i as usize * 4;
            let value = |k: usize| uint(&lap[k][at..at + 4]);
            let (audio, sound, events) = (value(3)?, value(4)?, value(5)?);
            if i >= size {
                if audio | sound | events != 0 {
                    return Err(INVALID);
                }
                continue;
            }
            let index = first + i;
            let offset = index * BIN;
            let duration = BIN.min(elapsed - offset);
            let slot = &mut bins[index as usize];
            if !slot.is_null() || sound > audio || audio > duration || (audio == 0 && events > 0) {
                return Err(INVALID);
            }
            for (sum, v) in totals.iter_mut().zip([audio, sound, events]) {
                *sum += u64::from(v);
            }
            *slot = json!({"index":index,"offset_ms":offset,"duration_ms":duration,"estimated_start_utc":utc(start,offset)?,
                "usable_audio_ms":audio,"snore_like_ms":sound,"other_analyzed_audio_ms":audio-sound,
                "missing_audio_ms":duration-audio,"episodes":events});
        }
    }
    if bins.iter().any(Value::is_null) || totals != [valid, snore, episodes].map(u64::from) {
        return Err(INVALID);
    }
    let wall = (i64::from(finish) - i64::from(start)) * 1000;
    Ok(json!({
        "schema":"garmin-snore-monitor/night/v1","application":{"id":APP,"version_code":version,"detector_version":model,"test_export":false,
          "identity_basis":if verified {"standard_and_payload_ids_match"}else{"unverified_sideload_payload_marker"}},
        "idempotency_key":format!("{APP}:{id}"),"session_id":id,"started_utc":utc(start,0)?,"finished_utc":utc(finish,0)?,
        "exported_utc":utc(exported,0)?,"elapsed_ms":elapsed,"status":(["complete","partial","interrupted"][status as usize-1]),"stop_reason":REASONS[reason as usize],
        "summary":{"usable_audio_ms":valid,"snore_like_ms":snore,"other_analyzed_audio_ms":valid-snore,"missing_audio_ms":elapsed-valid,"episodes":episodes,
            "coverage_percent":percent(valid,elapsed),"snore_percent_of_usable_audio":percent(snore,valid),"snore_percent_of_elapsed_time":percent(snore,elapsed)},
        "interpretation":{"sound_presence":if valid==0 {"no_usable_audio"}else if snore>0 {"detected"}else{"not_detected"},
            "snore_like_sound_detected":(valid>0).then_some(snore>0),"wearer_snored":null,"source_identity":"unknown",
            "detector_validation":if model==3 {"offline_clip_evaluation_only"}else{"unvalidated_heuristic"},"reliable_personal_snoring_conclusion":false},
        "time_alignment":{"bin_time_basis":"session_start_utc_plus_monotonic_offset","bin_timestamps_are_estimates":true,
            "wall_clock_elapsed_ms":wall,"wall_clock_discrepancy_ms":wall-i64::from(elapsed),
            "unobserved_tail_after_recovery":recovered==1,"standard_fit_timestamps_describe":"export_activity_only"},
        "diagnostics":{"capture_errors":capture,"parser_errors":parser,"overruns":overruns,"interruptions":interruptions,"timing_errors":timing,
            "storage_errors":storage,"sample_rate_hz":rate,"last_valid_offset_ms":last,
            "battery_start_percent":f64::from(battery_start)/100.0,"battery_end_percent":f64::from(battery_end)/100.0},
        "bin_size_ms":BIN,"timeline":bins
    }))
}
