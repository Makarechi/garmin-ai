#!/usr/bin/env bash
# Synthetic integration check using the production script and real Linux filesystem metadata.
set -euo pipefail
tool=$(cd "$(dirname "$0")/.." && pwd)/deploy/gcp/prune-update-backups.sh
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
export GA_BACKUP_DIR=$root/backups
mkdir -p "$root/bin" "$GA_BACKUP_DIR/nested"
export PATH="$root/bin:$PATH"
cat > "$root/bin/docker" <<'DOCKER'
#!/bin/sh
set -eu
case "$1/$3" in
    'inspect/{{.Id}}') echo fixture-worker ;;
    inspect/*) echo 'healthy fixture-image' ;;
    exec/garmin-ai-db-1) cat >/dev/null; echo "$RECEIPT" ;;
    exec/fixture-worker) shift 3; exec "$@" ;;
    *) exit 2 ;;
esac
DOCKER
chmod +x "$root/bin/docker"
cd "$GA_BACKUP_DIR"
daily=garmin-ai-2026-01-03.enc
old=manual-20260101T120000Z-10.enc
new=manual-20260103T120000Z-11.enc
legacy=cutover-1234abc-20260101T120000Z.enc
link=before-aaaaaaa.enc
hardlink=predeploy-fefefef.enc
invalid=predeploy-abcdef0.enc
for file in "$old" "$legacy" special.enc nested/"$old" "$daily"; do
    printf GARMINAI1fixture > "$file"
done
printf 'foreign' > "$invalid"
ln -s special.enc "$link"
ln special.enc "$hardlink"
# The daily job starts in a later whole second than the two old archives.
old_ctime=$(stat -c %Z "$old")
while (( $(date +%s) <= old_ctime )); do sleep 0.1; done
cutoff=$(date +%s)
printf GARMINAI1verified > "$daily"
printf GARMINAI1new > "$new"
touch -d "2026-01-01 UTC" "$new"
published=$(date -d "$(stat -c %y "$daily")" +%s%6N)
completed=$(date +%s%6N)
valid="$GA_BACKUP_DIR/$daily|$published|$completed|$cutoff"
export RECEIPT=
"$tool" --apply
test -f "$old"
export RECEIPT="$GA_BACKUP_DIR/$daily|1|$completed|$cutoff"
if "$tool" --apply; then exit 1; fi
test -f "$old"
export RECEIPT="$valid"
"$tool" --preview
test -f "$old"
test -f "$legacy"
"$tool" --apply
test ! -e "$old"
test ! -e "$legacy"
for protected in "$daily" "$new" "$invalid" special.enc nested/"$old" "$hardlink" "$link"; do
    test -f "$protected"
done
"$tool" --apply
# A changed daily archive cannot authorize another cleanup, even with its old mtime.
while (( $(date +%s%6N) <= completed )); do sleep 0.1; done
chmod u+x "$daily"
if "$tool" --apply; then exit 1; fi
echo 'Synthetic update backup cleanup passed.'
