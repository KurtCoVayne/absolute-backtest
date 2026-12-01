#!/usr/bin/env bash
# mw14-on-pipeline.sh TAG LAKE END: MW14 through scripts/bench-mw14.sh on the pipeline machine, one cold run
# (docs/handoff/benchmark.md, "The pipeline machine"). Installed there as /srv/absolute/m8/mw14-run.sh.
#   TAG   names the run: its series in inputs/mw14/fresh-TAG, its logs in bench/run-TAG-<time>
#   LAKE  a Norgate lake; resolve /srv/absolute/data/vendor/ndlake-current first (readlink -f)
#   END   the day after the lake's last whole US session
# The book's two series are first carried to the lake's last day (scripts/mw14-series.py; MW14_SPXTR=book|lake where
# the vendor has restated the index). It waits for no open team request (/health), so that the seconds it reports
# are the run's alone (NOWAIT=1 skips that wait: a staging, or a run made for its returns), and for the machine's
# ingest lock, and holds the slot reserve (2) while it runs. LISTS and SPANS pass through to bench-mw14.sh (the Russell 3000 cell).
# SRC is the clone whose scripts and corpus run and SLOT the engine slot (defaults: the merged build of Nov 27).
# Start it as a capped transient unit:
#   systemd-run --uid=ubuntu --gid=ubuntu --unit=m8-mw14-TAG --collect -p MemoryMax=20G -p Nice=5 \
#     /bin/bash -c "MW14_SPXTR=book /srv/absolute/m8/mw14-run.sh TAG LAKE END > /srv/absolute/m8/logs/mw14-TAG.log 2>&1"
set -euo pipefail
M=/srv/absolute/m8; TAG=$1; LAKE=$2; END=$3
SRC=${SRC:-$M/src-9c9271c}                      # the clone whose scripts and corpus run
SLOT=${SLOT:-9c9271cafdc6}                      # the engine slot under /srv/absolute/engines (a release build)
ABT=/srv/absolute/engines/$SLOT/bin/abt
IN=$M/inputs/mw14; SER=$IN/fresh-$TAG
LOCK=/srv/absolute/full/ingest.lock; RESERVE=/srv/absolute/locks/reserve
say() { echo "[$(date -u +%FT%TZ)] $*"; }
cd "$SRC"
say "tree $(git rev-parse --short HEAD), abt $SLOT $(sha256sum "$ABT" | cut -c1-12), lake $LAKE, END $END, LISTS ${LISTS:-S&P 1500 (the book)}"
if [ ! -f $SER/spxtr_daily.parquet ]; then
  $M/py/bin/python scripts/mw14-series.py "$LAKE" $IN/spxtr_daily.parquet $IN/vix_weekly.parquet $IN/VIX_History.csv $SER
fi
if [ "${NOWAIT:-0}" != 1 ]; then until curl -s -m 30 http://172.31.0.200:7788/health | grep -q '"open": 0'; do say "a team request is open; waiting"; sleep 120; done; fi
exec 9>>$LOCK; say "waiting for the ingest lock"; flock 9; say "lock held"
echo 2 > $RESERVE; trap 'echo 0 > $RESERVE; say "reserve back to 0"' EXIT
BENCH=$M/bench OUT=$M/bench/run-$TAG-$(date -u +%Y%m%dT%H%M) ABT=$ABT \
  PY=$M/py/bin/python END=$END EXTRA="--evaluator block" \
  scripts/bench-mw14.sh "$LAKE" $SER/spxtr_daily.parquet $SER/vix_weekly.parquet $IN/_canon_wkret_mw14_full.npy 1
say "done"
