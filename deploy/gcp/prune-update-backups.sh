#!/usr/bin/env bash
# Run on a dedicated host with the garmin-ai Compose project.
set -euo pipefail

mode=${1:---preview}
if [[ $# -gt 1 || ( $mode != --preview && $mode != --apply ) ]]; then
    echo 'Usage: prune-update-backups.sh [--preview | --apply]' >&2
    exit 2
fi

state='{{.State.Health.Status}} {{.Image}}'
worker=$(docker inspect -f '{{.Id}}' garmin-ai-worker-1)
worker_state=$(docker inspect -f "$state" "$worker")
api_state=$(docker inspect -f "$state" garmin-ai-api-1)
if [[ $worker_state != healthy\ * || $worker_state != "$api_state" ]]; then
    echo 'Waiting for a healthy release.'
    exit 0
fi

# The worker authenticates and flushes the daily archive before recording its
# file modification time and completing the job in the same transaction.
receipt=$(docker exec -i garmin-ai-db-1 sh -ec '
    export PGOPTIONS="-c default_transaction_read_only=on -c statement_timeout=5000"
    exec psql -XAtq -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB"
' <<'SQL'
SELECT s.value->>'path',
       trunc(extract(epoch FROM (s.value->>'at')::timestamptz) * 1000000)::bigint,
       trunc(extract(epoch FROM j.completed_at) * 1000000)::bigint,
       floor(extract(epoch FROM least(j.run_at, (s.value->>'at')::timestamptz)))::bigint
FROM app_state s JOIN jobs j
  ON j.dedup_key = 'backup:' || substring(s.value->>'path' FROM '/garmin-ai-([0-9]{4}-[0-9]{2}-[0-9]{2})[.]enc$')
WHERE s.key = 'backup:last_success' AND j.kind = 'backup' AND j.status = 'done'
  AND j.completed_at BETWEEN (s.value->>'at')::timestamptz AND clock_timestamp();
SQL
)
if [[ -z $receipt ]]; then
    echo 'Waiting for a verified daily backup.'
    exit 0
fi
IFS='|' read -r path published completed cutoff <<< "$receipt"
[[ $published =~ ^[0-9]+$ && $completed =~ ^[0-9]+$ && $cutoff =~ ^[0-9]+$ ]]

# Use the worker's own unprivileged user and backup mount across release changes.
docker exec -i "$worker" bash -se -- "$mode" "$path" "$published" "$completed" "$cutoff" <<'WORKER'
set -euo pipefail
export LC_ALL=C
mode=$1 path=$2 published=$3 completed=$4 cutoff=$5
daily=${path##*/}
[[ $daily =~ ^garmin-ai-[0-9]{4}-[0-9]{2}-[0-9]{2}\.enc$ ]]
[[ $path == "${GA_BACKUP_DIR%/}/$daily" && $(realpath -e -- "$GA_BACKUP_DIR") == "$GA_BACKUP_DIR" ]]
cd -- "$GA_BACKUP_DIR"
[[ -f $daily && ! -L $daily ]]
identity() { stat --printf='%d:%i:%h:%s:%y:%z' -- "$1"; }
daily_id=$(identity "$daily")
mtime=$(date -d "$(stat -c %y -- "$daily")" +%s%6N)
ctime=$(date -d "$(stat -c %z -- "$daily")" +%s%6N)
if [[ $mtime != "$published" ]] || (( ctime > completed )); then
    echo 'Daily archive no longer matches its verification record.' >&2
    exit 1
fi
has_envelope() { printf GARMINAI1 | cmp -s -n 9 - "$1"; }
has_envelope "$daily"

tag='[0-9a-f]{7,40}'
day='[0-9]{8}'
stamp="${day}T[0-9]{6}Z"
update="^(manual-${stamp}-[0-9]+|cutover-${tag}-${stamp}|predeploy-(${tag}|${day}-[0-9]{4})|before-${tag}(-${day})?|gcp-cutover-${day}|garmin-ai-pre-hotfix-[0-9]{4}-[0-9]{2}-[0-9]{2})[.]enc$"
shopt -s nullglob
eligible=0 removed=0
for file in *.enc; do
    [[ $file =~ $update && -f $file && ! -L $file ]] || continue
    candidate_id=$(identity "$file")
    read -r links modified changed < <(stat -c '%h %Y %Z' -- "$file")
    # Keep anything created, copied or changed after this backup job became due.
    (( links == 1 && modified < cutoff && changed < cutoff )) || continue
    has_envelope "$file" || continue
    [[ $(identity "$daily") == "$daily_id" && $(identity "$file") == "$candidate_id" ]]
    eligible=$((eligible + 1))
    if [[ $mode == --apply ]]; then
        rm -- "$file"
        removed=$((removed + 1))
    fi
done
[[ $(identity "$daily") == "$daily_id" ]]
printf 'Eligible update archives: %d. Removed: %d. Daily archive retained.\n' "$eligible" "$removed"
WORKER
