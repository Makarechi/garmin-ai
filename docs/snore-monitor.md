# Snore Monitor nights

The watch must save the export and sync to Garmin Connect. The existing worker
checks recent activities on a 15-minute schedule and requests original exports.
Actual delivery also depends on Garmin availability, job backlog and quiet hours.
Enable Garmin activity collection and sleep collection, and pair the owner's private
Telegram account as the primary channel. No second poller or watch login is needed.

## Read one local day

Use the MCP tool `snore_nights` or send a request to
`POST /tools/snore_nights` with the usual bearer credential for `read:health`.

```json
{"arguments":{"day":"2026-01-03","include_bins":true}}
```

Omit `include_bins` for summaries. MCP also requires the owner's model consent for
health, sleep and training. The date selects the local end of the watch session in
the owner's configured timezone. A day without an export has an empty `rows`
array. Up to 32 sessions can be returned for a day.

Each row contains UTC start, finish and export timestamps, detector and app versions,
status, stop reason, diagnostics, coverage, episode count and sound durations in
milliseconds. The optional timeline starts at the watch's original monitoring time.
Each estimated timestamp adds a monotonic offset to that UTC instant. A bin can
contain both measured and missing time. The last bin can be short. The standard
activity timestamps describe the later FIT export. Never infer the speaker, a
personal health conclusion or silence during missing audio.

## Storage and delivery

The native decoder validates schema 1, the production app marker, developer
fields, CRC, chunk continuity, durations and totals before publishing one
`activity_parts` row of kind `fit_snore_night`. A missing developer identity
requires the exact known sideload layout. The result explicitly identifies
unverified sideloads. Mixed FIT archives are rejected atomically.
A link in `activities.details` excludes these exports from training reads.
FIT parser 10 rebuilds version 9 FIT projections, including archived
exports that were previously treated as workouts. Non-FIT documents retain
their version 9 parser. The shared queue and its outcome keys stay on version
9 so jobs pending in older backups resume under their original identities.
The original remains in the existing private archive. No schema migration is needed.

The recent activity scan queues a photo when it first imports a completed
session, even if the watch exported it days later. Pending photos do not expire
while waiting for quiet hours to end or for a Telegram retry. History jobs,
manual archive imports and replay never queue a photo. Previously imported
sessions without a queued photo are not sent retroactively.
A confirmed pairing must predate the end of monitoring. Owner, account, channel
and session are checked again before delivery. The worker respects quiet hours
and explicit `/pause`. This requested report is independent of diary questions.
Re-exporting a session does not generate another photo. The worker records an
attempt before sending. Telegram rate limits can be retried. A lost provider
response or a crash after the attempt was recorded can leave a chart undelivered
because an uncertain send is never repeated automatically.

## Local verification

`cargo test --locked -p ga-fit` covers synthetic FIT exports including version
1018. Run `cargo test --locked -p ga-db --test snore -- --ignored` only with
`GA_TEST_DATABASE_URL` set to a fresh, migrated, disposable test database.
The Telegram upload test uses a loopback stub.

For optional comparison with the watch project's SDK reference, set
`GA_SNORE_FIT` to an absolute private FIT path. Run
`cargo test --locked -p ga-fit --test export snore_reference -- --ignored`.
The SDK version is pinned in `scripts/snore/requirements-fit.txt`. Python and
the SDK are needed only for this check. Set `GA_SNORE_PREVIEW` to an absolute
private PNG output path and run
`cargo test --locked -p ga-app --lib snore_preview -- --ignored` to render a chart.
Keep all personal files outside version control.
