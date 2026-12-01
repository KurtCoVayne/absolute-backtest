#!/usr/bin/env bash
# ndlake-fetch: bring the Norgate lake from the bucket to the pipeline machine when the bucket holds a newer one.
#
# The bucket (s3://ndlake-094828274452) is written each day by the Windows box ndlake-builder.
# When its manifest is newer than the lake behind /srv/absolute/data/vendor/ndlake-current, this:
#   1. makes a hard-linked copy of the current lake (unchanged files are shared, not stored twice),
#   2. syncs into it the files the bucket's manifest names (plan.py), each replaced file written as a new file,
#      so the old copy's files stay as they were,
#   3. puts the membership file where the lakes on this machine keep it (indexes/index_membership/data.parquet),
#   4. removes from the copy every file the manifest does not name,
#   5. checks it against the bucket (check.py) and that the old copy is untouched,
#   6. points ndlake-current at it, and removes its own copies older than the one it linked from (two are kept:
#      a reader that started before the switch keeps its files for a day).
# It never changes or removes a lake it did not make (ndlake, the pipeline's own).
# Safe to repeat: one run at a time (flock), a lake that failed its check is not fetched again until the bucket changes.
#
# --exact-timestamps is load-bearing. Without it `aws s3 sync` skips a file of the same size unless the local one is
# newer, and the manifest (3,521 bytes) and meta.duckdb (1,585,152 bytes) are the same size every day: the first
# fetch of 2026-12-01 kept the manifest of Oct 27 beside the bars of Dec 1 (check.py refused it).
set -euo pipefail

BUCKET=ndlake-094828274452
B=s3://$BUCKET
V=/srv/absolute/data/vendor
CUR=$V/ndlake-current
SEED=$V/ndlake                     # what a first run links from, when ndlake-current does not exist: the pipeline's own lake
HERE=/srv/absolute/m8/ndlake-fetch
PY=/srv/absolute/venv/bin/python   # has pyarrow; used read only
FLOOR_GB=10                        # free space that must remain after the download
MARK=.made-by-ndlake-fetch
TMP=$V/.ndlake-fetch-partial
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT

say() { echo "[$(date -u +%FT%TZ)] $*"; }
record() { echo "{\"at\":\"$(date -u +%FT%TZ)\",$1}" >> "$HERE/history.jsonl"; }

exec 9>"$HERE/lock"
flock -n 9 || { say "another run holds the lock"; exit 0; }

aws s3 cp "$B/_meta/manifest.json" "$W/manifest.json" --only-show-errors
r_wm=$("$PY" -c 'import json,sys;print(json.load(open(sys.argv[1]))["watermark"])' "$W/manifest.json")
r_up=$("$PY" -c 'import json,sys;print(json.load(open(sys.argv[1]))["updated_at"])' "$W/manifest.json")

if [ -L "$CUR" ]; then base=$(readlink -f "$CUR"); else base=$SEED; fi
l_up=$("$PY" -c 'import json,sys;print(json.load(open(sys.argv[1]))["updated_at"])' "$base/_meta/manifest.json")
if [[ ! "$r_up" > "$l_up" ]]; then
  say "up to date: bucket $r_wm ($r_up), local $(basename "$base") ($l_up)"
  exit 0
fi
if [ -f "$HERE/refused" ] && [ "$(cat "$HERE/refused")" = "$r_up" ]; then
  say "the bucket's lake of $r_up failed its check before; waiting for a new upload"
  exit 0
fi

aws s3api list-objects-v2 --bucket "$BUCKET" --output json > "$W/listing.json"
if ! "$PY" "$HERE/plan.py" keys "$W/manifest.json" "$W/listing.json" > "$W/keys"; then
  say "not now: $(cat "$W/keys")"
  record "\"status\":\"not_now\",\"bucket\":\"$r_up\""
  exit 0
fi

t0=$(date +%s)
say "bucket $r_wm ($r_up) is newer than $(basename "$base") ($l_up): copying"
rm -rf "$TMP"                                   # a partial copy of an interrupted run of this script
before=$W/before; after=$W/after
(cd "$base" && find . -type f -printf '%P %s %T@ %i\n' | sort) > "$before"
cp -al "$base" "$TMP"
rm -f "$TMP/$MARK"
SYNC=(--exact-timestamps --exclude '*')
while IFS= read -r k; do SYNC+=(--include "$k"); done < "$W/keys"
plan=$(aws s3 sync "$B" "$TMP" --dryrun "${SYNC[@]}")
need=$(printf '%s\n' "$plan" | "$PY" "$HERE/plan.py" need "$W/listing.json")
free=$(df --output=avail -B1 "$V" | tail -1 | tr -dc 0-9)
if (( free < need + FLOOR_GB * 1000000000 )); then
  say "refused: $((free / 1000000000)) GB free, the download is $((need / 1000000)) MB and ${FLOOR_GB} GB must remain"
  record "\"status\":\"no_room\",\"free_gb\":$((free / 1000000000)),\"need_mb\":$((need / 1000000)),\"bucket\":\"$r_up\""
  rm -rf "$TMP"
  exit 1
fi
# Unlink every file the sync will replace, so that it is written as a new file whatever the transfer client does
# and no file shared with another lake is ever written into.
printf '%s\n' "$plan" | sed -n 's|^(dryrun) download: s3://[^ ]* to ||p' | while IFS= read -r f; do rm -f -- "$f"; done
aws s3 sync "$B" "$TMP" --only-show-errors --no-progress "${SYNC[@]}"
mkdir -p "$TMP/indexes/index_membership"
aws s3 cp "$B/indexes/index_membership.parquet" "$TMP/indexes/.membership.tmp" --only-show-errors
mv -f "$TMP/indexes/.membership.tmp" "$TMP/indexes/index_membership/data.parquet"
pruned_files=$("$PY" "$HERE/plan.py" prune "$TMP" "$W/manifest.json")
t1=$(date +%s)

(cd "$base" && find . -type f -printf '%P %s %T@ %i\n' | sort) > "$after"
if ! cmp -s "$before" "$after"; then
  say "STOP: the copy linked from was changed by the sync; nothing published"
  diff "$before" "$after" | head -20
  record "\"status\":\"base_changed\",\"bucket\":\"$r_up\""
  exit 2
fi
changed=$(cd "$TMP" && find . -type f -links 1 -printf '%s\n' | awk '{n++; s+=$1} END {printf "%d files, %.1f MB", n, s/1e6}')
shared=$(cd "$TMP" && find . -type f -links +1 | wc -l)

aws s3 cp "$B/_builder/receipts/latest.json" "$W/receipt.json" --only-show-errors || true
if ! summary=$("$PY" "$HERE/check.py" "$TMP" "$W/manifest.json" "$W/listing.json" "$base" "$W/receipt.json"); then
  say "check failed: $summary"
  echo "$r_up" > "$HERE/refused"
  rm -rf "$TMP"
  record "\"status\":\"check_failed\",\"bucket\":\"$r_up\",\"check\":${summary:-null}"
  exit 3
fi

name=ndlake-${r_wm//-/}
[ -e "$V/$name" ] && name=$name-$(date -u +%H%M)
touch "$TMP/$MARK"
mv "$TMP" "$V/$name"
ln -sfn "$V/$name" "$CUR.tmp" && mv -T "$CUR.tmp" "$CUR"
say "published $V/$name as ndlake-current: $changed new, $shared files shared with $(basename "$base"); not in the manifest and left out: $pruned_files; sync $((t1 - t0)) s"

# Two of this script's copies are kept: the new one and the one it was linked from, which a reader that started
# before the switch may still be walking (it shares every unchanged file, so it costs one day's changed files).
# Older copies of its own go. A lake without the mark is never removed.
pruned=
for d in "$V"/ndlake-*; do
  if [ -L "$d" ] || [ ! -d "$d" ] || [ ! -f "$d/$MARK" ]; then continue; fi
  if [ "$d" = "$V/$name" ] || [ "$d" = "$base" ]; then continue; fi
  rm -rf "$d"
  pruned="$pruned$(basename "$d") "
  say "removed an older copy this script made: $(basename "$d")"
done
pruned=${pruned:-none}; pruned=${pruned% }
rm -f "$HERE/refused"
record "\"status\":\"published\",\"lake\":\"$name\",\"watermark\":\"$r_wm\",\"bucket\":\"$r_up\",\"from\":\"$(basename "$base")\",\"new\":\"$changed\",\"shared_files\":$shared,\"left_out\":$pruned_files,\"sync_s\":$((t1 - t0)),\"pruned\":\"$pruned\",\"check\":$summary"
