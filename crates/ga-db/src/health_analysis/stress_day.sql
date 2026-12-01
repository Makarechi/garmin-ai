WITH samples AS MATERIALIZED (
    SELECT ts, value, unit, quality, source_ref
    FROM measurements
    WHERE metric = 'stress_score' AND source = 'garmin_connect'
      AND ts >= $1 AND ts < $2 AND ts <= $3
    ORDER BY ts LIMIT 100001
), verified_sources AS (
    SELECT raw.id
    FROM (SELECT DISTINCT source_ref FROM samples) refs
    JOIN source_payloads raw ON raw.id = refs.source_ref
    WHERE raw.source = 'garmin_connect' AND raw.endpoint = 'stress'
      AND raw.parser_version = $4 AND raw.status = 'normalized'
      AND NOT EXISTS (
          SELECT FROM app_state meta WHERE meta.key = concat('ingest-meta:', raw.id)
            AND (jsonb_typeof(meta.value) IS DISTINCT FROM 'object'
                 OR meta.value->'failed_parser_version' = to_jsonb($4::integer))
      )
)
SELECT ts, CASE WHEN unit = 'score' AND quality = 'observed' AND value BETWEEN 0 AND 100
                THEN value END AS score,
       CASE WHEN samples.source_ref IS NOT NULL THEN verified_sources.id IS NOT NULL END AS verified
FROM samples LEFT JOIN verified_sources ON id = source_ref ORDER BY ts
