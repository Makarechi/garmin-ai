#!/usr/bin/env python3
"""Decode an original Snore Monitor FIT export into a strict, agent-safe JSON record.

Garmin's SDK is imported only by decode_fit(); contract validation uses stdlib.
No network requests, database writes, account identifiers or audio are involved.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import struct
import sys
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any
from uuid import UUID
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

APP_ID = "745805cf26ed4d659432aa5b6f63d3a1"
TEST_APP_ID = "9bf4cad82f304d9b8b97a399ef63c172"
BIN_MS = 300_000
MAX_BINS = 144
CHUNK_SIZE = 16
MAX_FILE_BYTES = 8 * 1024 * 1024
# FIT base-type identifiers (without the endian flag), stable wire field IDs.
LOGICAL_FIELDS = {
    0: ("snm_schema", 2),
    1: ("snm_model", 4),
    2: ("snm_session_id", 6),
    3: ("snm_started_utc", 6),
    4: ("snm_finished_utc", 6),
    5: ("snm_elapsed_ms", 6),
    6: ("snm_valid_ms", 6),
    7: ("snm_snore_ms", 6),
    8: ("snm_episodes", 6),
    9: ("snm_status", 2),
    10: ("snm_reason", 2),
    11: ("snm_bin_ms", 6),
    12: ("snm_bin_count", 4),
    13: ("snm_source", 2),
    14: ("snm_quality", 2),
    15: ("snm_recovered_tail", 2),
    16: ("snm_capture_errors", 6),
    17: ("snm_parser_errors", 6),
    18: ("snm_overruns", 6),
    19: ("snm_interruptions", 6),
    20: ("snm_timing_errors", 6),
    21: ("snm_storage_errors", 6),
    22: ("snm_battery_start", 4),
    23: ("snm_battery_end", 4),
    24: ("snm_app_version", 6),
    25: ("snm_exported_utc", 6),
    26: ("snm_app_id", 7),
    27: ("snm_sample_rate", 6),
    28: ("snm_last_valid_ms", 6),
}
# SDK 9.3 native verification failed on the 17th created field.
# Eight summary fields + six lap fields avoid that observed ceiling.
METADATA_FIELD_IDS = (
    1,
    3,
    4,
    9,
    10,
    11,
    12,
    13,
    14,
    15,
    16,
    17,
    18,
    19,
    20,
    21,
    22,
    23,
    24,
    25,
    27,
    28,
)
SESSION_FIELDS = {key: LOGICAL_FIELDS[key] for key in (0, 2, 5, 6, 7, 8, 26)}
SESSION_FIELDS[30] = ("snm_metadata", 6)
LAP_FIELDS = {
    40: ("snm_chunk_session", 6),
    41: ("snm_chunk_start", 4),
    42: ("snm_chunk_count", 2),
    43: ("snm_valid_bins", 6),
    44: ("snm_snore_bins", 6),
    45: ("snm_episode_bins", 6),
}
# Config.REASON_LIMIT is 11; keep wire codes explicit instead of positional inference.
REASON_NAMES = {
    0: "none",
    1: "user",
    2: "background",
    3: "capture",
    4: "format",
    5: "parser",
    6: "overrun",
    7: "no_audio",
    8: "battery",
    9: "storage",
    10: "system",
    11: "limit",
    12: "clock",
    13: "memory",
}


def _integer(value: Any, label: str, maximum: int = 0xFFFFFFFE) -> int:
    # FIT's all-ones invalid sentinel is never a measurement, nor is Python bool.
    if type(value) is not int or not 0 <= value <= maximum:
        raise ValueError(f"{label}: expected a nonnegative integer within range")
    return value


def _scalar(value: Any, base_type: int, label: str) -> int | str:
    if base_type == 7:
        if type(value) is not str or re.fullmatch(r"[a-f0-9]{32}", value) is None:
            raise ValueError(f"{label}: expected an exact lowercase application marker")
        return value
    if isinstance(value, (tuple, list)) and len(value) == 1:
        value = value[0]
    return _integer(value, label, {2: 0xFE, 4: 0xFFFE, 6: 0xFFFFFFFE}[base_type])


def _utc(epoch: int, milliseconds: int = 0) -> str:
    try:
        moment = datetime.fromtimestamp(epoch, UTC) + timedelta(milliseconds=milliseconds)
    except (OverflowError, OSError, ValueError) as exc:
        raise ValueError("Timestamp cannot be represented as UTC") from exc
    return moment.isoformat(timespec="milliseconds" if milliseconds % 1000 else "seconds").replace(
        "+00:00", "Z"
    )


def canonical_app_id(value: Any, allow_test_app: bool = False) -> str | None:
    """Match the exact 128-bit id; known GUID byte orders are explicit, not fuzzy."""
    if not isinstance(value, (tuple, list, bytes, bytearray)) or len(value) != 16:
        return None
    try:
        raw = bytes(_integer(v, "application_id byte", 255) for v in value)
    except ValueError:
        return None
    allowed = [APP_ID] + ([TEST_APP_ID] if allow_test_app else [])
    for app_id in allowed:
        guid = UUID(app_id)
        if raw in (guid.bytes, guid.bytes_le):
            return app_id
    return None


def select_fields(
    messages: dict,
    descriptions: list[tuple],
    *,
    allow_test_app: bool = False,
    allow_sideload: bool = False,
) -> tuple[str, dict, list[dict]]:
    """Map SDK description keys to immutable application + field-number identities.

    The SDK's developer_fields keys are description ordinals, not field IDs.
    Field display names and units may be translated, so they are never used to
    identify the application or infer the meaning of a measurement.
    """
    definitions = {}
    identities = set()
    for key, developer, description in descriptions:
        app_id = canonical_app_id(developer.get("application_id"), allow_test_app)
        if app_id is None:
            raw_id = developer.get("application_id")
            if (
                not allow_sideload
                or not isinstance(raw_id, (list, tuple, bytes, bytearray))
                or list(raw_id) != [0] * 16
            ):
                continue
            app_id = "anonymous_sideload"
        field = description.get("field_definition_number")
        if field not in SESSION_FIELDS and field not in LAP_FIELDS:
            raise ValueError(f"Unknown Snore Monitor field number: {field}")
        expected_type = (SESSION_FIELDS | LAP_FIELDS)[field][1]
        encoded_type = description.get("fit_base_type_id")
        if type(encoded_type) is not int or (encoded_type & 0x1F) != expected_type:
            raise ValueError(f"Wrong FIT type for field {field}")
        # These fields store unscaled integer aggregates. A future scaled schema
        # must be handled explicitly rather than silently changing units.
        if description.get("scale") not in (None, 1) or description.get("offset") not in (None, 0):
            raise ValueError(f"Unexpected scale/offset for field {field}")
        if description.get("components") not in (None, ""):
            raise ValueError(f"Unexpected components for field {field}")
        identity = (app_id, developer.get("developer_data_index"), field)
        if key in definitions or identity in identities:
            raise ValueError("Duplicate Snore Monitor field description")
        if developer.get("developer_data_index") != description.get("developer_data_index"):
            raise ValueError("Developer data index mismatch")
        identities.add(identity)
        definitions[key] = (app_id, field, expected_type)
    if not definitions:
        raise ValueError("No recognized Snore Monitor application developer fields")
    apps = {value[0] for value in definitions.values()}
    if len(apps) != 1:
        raise ValueError("Mixed production/test application exports")
    app_id = next(iter(apps))

    def extract(message: dict, expected: dict) -> dict:
        values = {}
        for key, value in message.get("developer_fields", {}).items():
            if key not in definitions:
                continue  # Other applications can contribute to a FIT activity.
            _, field, base_type = definitions[key]
            if field not in expected:
                raise ValueError(f"Field {field} on the wrong FIT message type")
            if field in values:
                raise ValueError(f"Duplicate developer field {field} in a message")
            if field in (30, 43, 44, 45):
                count = len(METADATA_FIELD_IDS) if field == 30 else CHUNK_SIZE
                if not isinstance(value, (tuple, list)) or len(value) != count:
                    raise ValueError(f"Field {field}: expected exactly {count} values")
                values[field] = [_scalar(v, base_type, f"field {field}") for v in value]
            else:
                values[field] = _scalar(value, base_type, f"field {field}")
        if values and values.keys() != expected.keys():
            raise ValueError("Incomplete developer fields in a FIT message")
        return values

    sessions = [
        values
        for message in messages.get("session_mesgs", [])
        if (values := extract(message, SESSION_FIELDS))
    ]
    if len(sessions) != 1:
        raise ValueError("Expected exactly one Snore Monitor session")
    chunks = [
        values
        for message in messages.get("lap_mesgs", [])
        if (values := extract(message, LAP_FIELDS))
    ]
    marker = sessions[0][26]
    allowed = {APP_ID} | ({TEST_APP_ID} if allow_test_app else set())
    if marker not in allowed:
        raise ValueError("Unrecognized or disallowed application marker")
    if app_id != "anonymous_sideload" and marker != app_id:
        raise ValueError("Standard application ID does not match payload marker")
    return marker, unpack_session(sessions[0]), chunks


def unpack_session(wire: dict) -> dict:
    """Expand the fixed-order schema-1 metadata array to logical field values."""
    if wire.keys() != SESSION_FIELDS.keys():
        raise ValueError("Incomplete compact session fields")
    metadata = wire[30]
    if not isinstance(metadata, (list, tuple)) or len(metadata) != len(METADATA_FIELD_IDS):
        raise ValueError("Metadata array must contain exactly 22 values")
    values = {key: value for key, value in wire.items() if key != 30}
    for key, value in zip(METADATA_FIELD_IDS, metadata, strict=False):
        # On the wire every metadata item is uint32; the logical schema still
        # imposes its narrower enum/uint8/uint16 bounds below.
        values[key] = _scalar(value, LOGICAL_FIELDS[key][1], f"metadata field {key}")
    return values


def normalize_night(
    session: dict, chunks: list[dict], *, app_id: str = APP_ID, timezone_name: str | None = None
) -> dict:
    """Validate all aggregate invariants before constructing a machine record."""
    if app_id not in (APP_ID, TEST_APP_ID):
        raise ValueError("Unrecognized application ID")
    if session.keys() != LOGICAL_FIELDS.keys():
        raise ValueError("Incomplete session fields")
    s = {
        key: _scalar(value, LOGICAL_FIELDS[key][1], f"field {key}")
        for key, value in session.items()
    }
    if s[26] != app_id:
        raise ValueError("Payload application marker does not match identity")
    if s[0] != 1:
        raise ValueError("Unsupported Snore Monitor schema")
    if s[1] not in (1, 2, 3) or s[13] != 0 or s[14] != 0:
        raise ValueError("Unknown classifier, source or quality semantics")
    if s[9] not in (1, 2, 3) or s[10] not in REASON_NAMES:
        raise ValueError("Session is running or has unknown status/reason")
    if s[11] != BIN_MS or s[5] > BIN_MS * MAX_BINS:
        raise ValueError("Invalid interval size or session duration")
    count = (s[5] + BIN_MS - 1) // BIN_MS
    if s[12] != count or s[12] > MAX_BINS:
        raise ValueError("Bin count does not match elapsed duration")
    if not s[7] <= s[6] <= s[5]:
        raise ValueError("Invalid snore/usable/elapsed duration totals")
    if (s[7] == 0) != (s[8] == 0):
        raise ValueError("Inconsistent event count and snore duration")
    if s[15] not in (0, 1) or max(s[22], s[23]) > 10000:
        raise ValueError("Invalid recovery flag or battery percentage")
    if s[27] not in (0, 8000, 16000) or s[28] > s[5]:
        raise ValueError("Invalid audio rate or last-valid offset")
    if (s[6] == 0 and (s[7] != 0 or s[8] != 0 or s[28] != 0)) or (s[6] > 0 and s[28] == 0):
        raise ValueError("Inconsistent absence of usable audio")
    if len(chunks) > MAX_BINS // CHUNK_SIZE + 1:
        raise ValueError("Too many FIT chunks")
    bins = {}
    padding_count = 0
    for chunk in chunks:
        if chunk.keys() != LAP_FIELDS.keys():
            raise ValueError("Incomplete chunk fields")
        first = _scalar(chunk[41], 4, "chunk start")
        size = _scalar(chunk[42], 2, "chunk count")
        chunk_session = _scalar(chunk[40], 6, "chunk session")
        arrays = []
        for key in (43, 44, 45):
            if not isinstance(chunk[key], (list, tuple)) or len(chunk[key]) != CHUNK_SIZE:
                raise ValueError("Chunk arrays must have exactly 16 values")
            arrays.append([_scalar(value, 6, f"field {key}") for value in chunk[key]])
        if size == 0:
            if first != 0 or chunk_session != 0 or any(any(values) for values in arrays):
                raise ValueError("Nonempty zero-count padding chunk")
            padding_count += 1
            if padding_count > 1:
                raise ValueError("Repeated padding chunk")
            continue
        if chunk_session != s[2] or not 1 <= size <= CHUNK_SIZE or first + size > count:
            raise ValueError("Invalid chunk session or range")
        if first % CHUNK_SIZE or size != min(CHUNK_SIZE, count - first):
            raise ValueError("Noncanonical chunk boundary")
        if any(any(values[size:]) for values in arrays):
            raise ValueError("Nonzero data beyond chunk count")
        for at in range(size):
            index = first + at
            if index in bins:
                raise ValueError("Duplicate or overlapping chunk")
            duration = min(BIN_MS, s[5] - index * BIN_MS)
            valid, snore, episodes = (values[at] for values in arrays)
            if not snore <= valid <= duration:
                raise ValueError("Bin durations exceed observed interval")
            if valid == 0 and episodes:
                raise ValueError("Episodes without usable audio")
            bins[index] = (duration, valid, snore, episodes)
    if set(bins) != set(range(count)):
        raise ValueError("Missing timeline chunks")
    totals = tuple(sum(value[column] for value in bins.values()) for column in (1, 2, 3))
    if totals != (s[6], s[7], s[8]):
        raise ValueError("Timeline totals do not match session summary")

    timeline = []
    for index in range(count):
        duration, valid, snore, episodes = bins[index]
        timeline.append(
            {
                "index": index,
                "offset_ms": index * BIN_MS,
                "duration_ms": duration,
                "estimated_start_utc": _utc(s[3], index * BIN_MS),
                "usable_audio_ms": valid,
                "snore_like_ms": snore,
                "other_analyzed_audio_ms": valid - snore,
                "missing_audio_ms": duration - valid,
                "episodes": episodes,
            }
        )
    state = "no_usable_audio" if s[6] == 0 else ("detected" if s[7] else "not_detected")
    night = {
        "schema": "garmin-snore-monitor/night/v1",
        "application": {
            "id": app_id,
            "version_code": s[24],
            "detector_version": s[1],
            "test_export": app_id == TEST_APP_ID,
        },
        # Consumer must scope this stable key by its own user/device namespace.
        "idempotency_key": f"{app_id}:{s[2]}",
        "session_id": s[2],
        "started_utc": _utc(s[3]),
        "finished_utc": _utc(s[4]),
        "exported_utc": _utc(s[25]),
        "elapsed_ms": s[5],
        "status": {1: "complete", 2: "partial", 3: "interrupted"}[s[9]],
        "stop_reason": REASON_NAMES[s[10]],
        "summary": {
            "usable_audio_ms": s[6],
            "snore_like_ms": s[7],
            "other_analyzed_audio_ms": s[6] - s[7],
            "missing_audio_ms": s[5] - s[6],
            "episodes": s[8],
            "coverage_percent": 100 * s[6] / s[5] if s[5] else None,
            "snore_percent_of_usable_audio": 100 * s[7] / s[6] if s[6] else None,
            "snore_percent_of_elapsed_time": 100 * s[7] / s[5] if s[5] else None,
        },
        "interpretation": {
            "sound_presence": state,
            "snore_like_sound_detected": None if s[6] == 0 else s[7] > 0,
            "wearer_snored": None,
            "source_identity": "unknown",
            "detector_validation": "offline_clip_evaluation_only"
            if s[1] == 3
            else "unvalidated_heuristic",
            "reliable_personal_snoring_conclusion": False,
        },
        "time_alignment": {
            "bin_time_basis": "session_start_utc_plus_monotonic_offset",
            "bin_timestamps_are_estimates": True,
            "wall_clock_elapsed_ms": (s[4] - s[3]) * 1000,
            "wall_clock_discrepancy_ms": (s[4] - s[3]) * 1000 - s[5],
            "unobserved_tail_after_recovery": bool(s[15]),
            "standard_fit_timestamps_describe": "export_activity_only",
        },
        "diagnostics": {
            "capture_errors": s[16],
            "parser_errors": s[17],
            "overruns": s[18],
            "interruptions": s[19],
            "timing_errors": s[20],
            "storage_errors": s[21],
            "sample_rate_hz": s[27],
            "last_valid_offset_ms": s[28],
            "battery_start_percent": s[22] / 100,
            "battery_end_percent": s[23] / 100,
        },
        "bin_size_ms": BIN_MS,
        "timeline": timeline,
    }
    if timezone_name is not None:
        try:
            zone = ZoneInfo(timezone_name)
        except (ZoneInfoNotFoundError, ValueError) as exc:
            raise ValueError("Unknown IANA timezone") from exc
        finish = datetime.fromtimestamp(s[4], UTC).astimezone(zone)
        night["local_calendar"] = {
            "timezone": timezone_name,
            "session_end_date": finish.date().isoformat(),
            "finished_local": finish.isoformat(),
            "date_rule": "local_date_of_finished_utc",
        }
    return night


# fēnix 9 Pro sideloads can omit message 207 AND all lap descriptions.
# Only accept the exact SDK 9.3 wire layout, after explicit opt-in and CRC.
_WIRE = {
    18: ((0, 1), (2, 4), (5, 4), (6, 4), (7, 4), (8, 4), (26, 33), (30, 88)),
    19: ((40, 4), (41, 2), (42, 1), (43, 64), (44, 64), (45, 64)),
}


def _sideload_fields(data, messages, layouts, offsets, allow_test_app):
    if not layouts or any(
        n not in _WIRE or layout != [(i, w, 0, "little") for i, w in _WIRE[n]]
        for n, layout in layouts
    ):
        raise ValueError("Unrecognized sideload developer layout")
    if len(offsets[18]) != 1 or len(offsets[19]) > MAX_BINS // CHUNK_SIZE + 1:
        raise ValueError("Wrong number of sideload records")
    fields = messages.get("field_description_mesgs", [])
    if len(fields) != len(SESSION_FIELDS):
        raise ValueError("Unexpected sideload field descriptions")
    for d, (number, _) in zip(fields, _WIRE[18], strict=False):
        if (
            d.get("developer_data_index") != 0
            or d.get("native_mesg_num") != 18
            or d.get("field_definition_number") != number
            or (d.get("field_name"), d.get("fit_base_type_id", -1) & 31) != SESSION_FIELDS[number]
            or d.get("scale") not in (None, 1)
            or d.get("offset") not in (None, 0)
            or d.get("components") not in (None, "")
        ):
            raise ValueError("Sideload field description mismatch")

    def read_row(n, end):
        # The SDK cursor is just after the developer payload in mesg_listener.
        pos = end - sum(w for _, w in _WIRE[n])
        if pos < data[0] or end > len(data) - 2:
            raise ValueError("Truncated sideload payload")
        row = {}
        for number, width in _WIRE[n]:
            raw = data[pos : pos + width]
            pos += width
            if number == 26:
                allowed = (APP_ID, TEST_APP_ID) if allow_test_app else (APP_ID,)
                if raw not in [marker.encode("ascii") + b"\0" for marker in allowed]:
                    raise ValueError("Unrecognized or disallowed sideload marker")
                row[number] = raw[:-1].decode("ascii")
            elif width <= 4:
                row[number] = int.from_bytes(raw, "little")
            else:
                row[number] = list(struct.unpack("<" + "I" * (width // 4), raw))
        return row

    session = unpack_session(read_row(18, offsets[18][0]))
    return session[26], session, [read_row(19, end) for end in offsets[19]]


def decode_fit(
    path: Path, *, allow_test_app: bool = False, allow_sideload: bool = False
) -> tuple[str, dict, list[dict], str, bool]:
    try:
        from garmin_fit_sdk import Decoder, Stream
    except ImportError as exc:
        raise ValueError(
            "Install tools/requirements-fit.txt in your Python environment first"
        ) from exc
    with Path(path).open("rb") as source:
        data = source.read(MAX_FILE_BYTES + 1)
    if not 14 <= len(data) <= MAX_FILE_BYTES or data[0] not in (12, 14) or data[8:12] != b".FIT":
        raise ValueError("Not a bounded original FIT file")
    if len(data) != data[0] + struct.unpack_from("<I", data, 4)[0] + 2:
        raise ValueError("Truncated FIT file or unexpected trailing data")
    if not Decoder(Stream.from_byte_array(bytearray(data))).check_integrity():
        raise ValueError("FIT integrity/CRC check failed")
    descriptions = []
    layouts = []
    offsets = {18: [], 19: []}
    stream = Stream.from_byte_array(bytearray(data))

    def cursor(n, message):
        if n in offsets:
            offsets[n].append(stream.position())

    def describe(key, developer, description):
        descriptions.append((key, developer, description))

    def definition(message):
        defs = message.get("developer_field_defs", [])
        n = message["global_mesg_num"]
        if allow_sideload and (defs or n in _WIRE):
            layouts.append(
                (
                    n,
                    [
                        (
                            f["field_definition_number"],
                            f["size"],
                            f["developer_data_index"],
                            f["endianness"].value,
                        )
                        for f in defs
                    ],
                )
            )
        fields = [
            (field["developer_data_index"], field["field_definition_number"])
            for field in message.get("developer_field_defs", [])
        ]
        if len(fields) != len(set(fields)):
            raise ValueError("Duplicate field in FIT message definition")

    decoder = Decoder(stream)
    messages, errors = decoder.read(
        apply_scale_and_offset=False,
        convert_datetimes_to_dates=False,
        convert_types_to_strings=False,
        enable_crc_check=True,
        expand_sub_fields=False,
        expand_components=False,
        merge_heart_rates=False,
        field_description_listener=describe,
        mesg_definition_listener=definition,
        mesg_listener=cursor if allow_sideload else None,
    )
    if errors:
        raise ValueError(f"FIT decoding failed: {errors[0]}")
    if (
        allow_sideload
        and not messages.get("developer_data_id_mesgs")
        and not any(dev for _, dev, _ in descriptions)
    ):
        app_id, session, chunks = _sideload_fields(data, messages, layouts, offsets, allow_test_app)
    else:
        app_id, session, chunks = select_fields(
            messages, descriptions, allow_test_app=allow_test_app, allow_sideload=allow_sideload
        )
    standard_identity = any(
        canonical_app_id(developer.get("application_id"), allow_test_app) == app_id
        for _, developer, _ in descriptions
    )
    return app_id, session, chunks, hashlib.sha256(data).hexdigest(), standard_identity


def import_fit(
    path: Path,
    *,
    timezone_name: str | None = None,
    allow_test_app: bool = False,
    allow_sideload: bool = False,
) -> dict:
    app_id, session, chunks, digest, standard_identity = decode_fit(
        path, allow_test_app=allow_test_app, allow_sideload=allow_sideload
    )
    result = normalize_night(session, chunks, app_id=app_id, timezone_name=timezone_name)
    result["application"]["identity_basis"] = (
        "standard_and_payload_ids_match"
        if standard_identity
        else "unverified_sideload_payload_marker"
    )
    result["provenance"] = {"source": "original_fit", "sha256": digest, "integrity_checked": True}
    return result


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "input", type=Path, help="Original .fit downloaded from Garmin Connect or watch"
    )
    parser.add_argument("-o", "--output", type=Path, help="Write JSON to this file; default stdout")
    parser.add_argument(
        "--timezone", help="IANA timezone for local session-end date; never guessed"
    )
    parser.add_argument(
        "--allow-test-app", action="store_true", help="Allow separate simulator test app ID"
    )
    parser.add_argument(
        "--allow-sideload",
        action="store_true",
        help="Allow a zero or missing standard FIT app ID only with a known payload marker; identity remains unverified",
    )
    args = parser.parse_args(argv)
    try:
        if args.output and args.output.resolve() == args.input.resolve():
            raise ValueError("Output must not overwrite the original FIT input")
        result = import_fit(
            args.input,
            timezone_name=args.timezone,
            allow_test_app=args.allow_test_app,
            allow_sideload=args.allow_sideload,
        )
        encoded = json.dumps(result, ensure_ascii=False, indent=2, allow_nan=False) + "\n"
        if args.output:
            args.output.write_text(encoded, encoding="utf-8")
        else:
            sys.stdout.write(encoded)
    except (ValueError, OSError) as exc:
        print(f"Export rejected: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
