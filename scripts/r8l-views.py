#!/usr/bin/env python3
"""scripts/r8l-views.py OUT_DIR ROOT...: a futures root's Databento files, from every pull of them, as one view.

scripts/r8l-store.sh calls it. It is absolute-pipeline's scripts/store/combine_views.py with more sources and
ICE: one ingest of the view then rolls and back-adjusts the root's whole span.

The day files are linked from the history's outright-filtered files (or the vendor's), from live/, from the
extra pull, from the newest pull and from the repair of the days a pull cut. Where two hold a day the file
with more rows is taken, and the later source's when they hold as many: a day live/ recorded in part (its
last) is then the newest pull's whole one, and a session day a pull chunked by month kept only the first piece
of (the two hours before midnight UTC of a month's last day; docs/handoff/benchmark.md, "R8L's store") is the
whole one of whichever pull has it. A stretch of a root written again whole (scripts/r8l-repair.py span: the days
a pull framed off their day, REFRAME/whole.json) is taken from that pull alone, since a file of the others there
holds another day's bars. A file after LAST, the last whole session, is left out.

The definitions are the files' union, the definitions pulled for the contracts no pull defined (DEFS) first, with
one row for each listing: the vendor gives an expired contract's instrument_id to a new one (QG's 7706 is QGF2 to
2021-12-28 and QGN8 from 2022-11-23), so an id keeps a row for each raw symbol and expiration it was given, the
latest file's where several files hold one. The adapter takes a bar's definition among its id's rows by the bar's
symbol and date (docs/spec/ERRATA.md, E-210), and gives each contract an instrument of its own (E-211). Before
E-210 an id kept one row, the latest file's: an old contract's bars took a later listing's expiry, and the roll
froze on them.

The vendor's early files of some roots (NIY, UB, RP, QM, QG, DC, 6N, 6B, MGC; 2010 to 2015 mostly) hold a summary of
a contract's trade date as one minute bar, stamped 23:59 UTC: NIYU5's bar of 2015-08-24 23:59 holds the day's range,
1,190 points, and 154,514 contracts, where the minutes around it trade a few hundred. Such a bar is left out of the
view (its day file written without it, the others stay links; the bars left out are listed in
OUT_DIR/ROOT.summary-bars.txt): a bar at 23:59 UTC of an outright, not on a Sunday, whose volume is at least 90% of
the volume of the contract's own bars in the 24 hours before it, ten bars or more (a summary of the day carries the
day's volume, or more where the minute files hold part of it: NIYZ4's of 2014-10-15, 141,344 contracts against
3,554 in the minutes). On a Sunday the 24 hours before are the hour the market has been open, and a liquid root's
first bars outweigh it (GCM1 on 2011-03-13). On the 50 roots' views of Dec 11, 2026, of the liquid roots' 23:59
bars only one far month's on a holiday's reopening (RBJ5, 2025-01-01, 40 contracts) is such a bar. SUMMARY=0 keeps
them.

Env: VENDOR (the directory of the pulls, /srv/absolute/data/vendor), REFRESH (the newest pull's directory
name), REPAIR (the repair's, where there is one; several separated by colons, in the order they were made), REFRAME (the pull of the stretches written again whole, where
there is one), LAST (the last whole session, YYYY-MM-DD), FILTERED (the outright-filtered history, where there
is one), DEFS (the definitions pulled for the bars no pull defined, DEFS/ROOT/*.parquet: a directory name under
VENDOR or a path; '' for none; read for definitions only).
"""
import datetime
import json
import os
import sys
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq

V = Path(os.environ.get("VENDOR", "/srv/absolute/data/vendor"))
REFRESH = V / os.environ.get("REFRESH", "dbn-refresh-20261126")
REPAIRS = [V / n for n in os.environ.get("REPAIR", "dbn-repair-20261126").split(":") if n]
REFRAME = V / os.environ.get("REFRAME", "dbn-reframe-20261127")
LAST = os.environ.get("LAST", "2026-11-26")
# The last of each are the newest pull, the repairs and the stretches written again whole; the others are
# the history a root must have.
SRC = {
    "GLBX.MDP3": [V / "dbn/GLBX.MDP3", V / "dbn-live/GLBX.MDP3", V / "dbn-extra/GLBX.MDP3", REFRESH / "GLBX.MDP3", *(r / "GLBX.MDP3" for r in REPAIRS), REFRAME / "GLBX.MDP3"],
    "IFUS.IMPACT": [V / "dbn-ifus/IFUS.IMPACT", V / "dbn-extra/IFUS.IMPACT", REFRESH / "IFUS.IMPACT", *(r / "IFUS.IMPACT" for r in REPAIRS), REFRAME / "IFUS.IMPACT"],
}
NEWER = 2 + len(REPAIRS)  # the newest pull, the repairs and the stretches written again whole
WHOLE = json.loads((REFRAME / "whole.json").read_text()) if (REFRAME / "whole.json").exists() else {}
FILTERED = Path(os.environ.get("FILTERED", "/srv/absolute/full/outrights/GLBX.MDP3/ohlcv-1m"))
_DEFS = os.environ.get("DEFS", "dbn-repair-p7-defs-20261201")
DEFS = V / _DEFS if _DEFS else None
SUMMARY = os.environ.get("SUMMARY", "1") != "0"
MINUTE, DAY = 60 * 10**9, 86400 * 10**9


def summaries(files):
    """The vendor's day-summary bars among a root's day files, in the order of their days: {file name: {(instrument_id,
    symbol, ts_event)}}. A bar at 23:59 UTC of an outright, not on a Sunday, whose volume is at least 90% of the
    volume of the contract's own bars in the 24 hours before it, ten bars or more (those of the day file before and of
    its own)."""
    out, before = {}, {}
    for name, f in files:
        b = pq.read_table(f, columns=["ts_event", "instrument_id", "symbol", "volume"])
        ts = b.column("ts_event").cast(pa.int64()).to_numpy() if not pa.types.is_integer(b.column("ts_event").type) else b.column("ts_event").to_numpy()
        ids, syms, vol = b.column("instrument_id").to_pylist(), b.column("symbol").to_pylist(), b.column("volume").to_numpy()
        here = {}
        for k in range(b.num_rows):
            here.setdefault((ids[k], syms[k]), []).append((int(ts[k]), float(vol[k])))
        for key, bars in here.items():
            if not key[1] or "-" in key[1] or ":" in key[1] or all(t % DAY != (23 * 60 + 59) * MINUTE for t, _ in bars):
                continue
            seen = {t: v for t, v in before.get(key, []) + bars}  # one bar a minute, a file's own over the one before
            for t, v in bars:
                if t % DAY != (23 * 60 + 59) * MINUTE or (t // DAY + 3) % 7 == 6:  # 1970-01-01 was a Thursday
                    continue
                prev = [w for u, w in seen.items() if t - DAY <= u < t]
                if len(prev) >= 10 and v >= 0.9 * sum(prev):
                    out.setdefault(name, set()).add((key[0], key[1], t))
        before = here
    return out


out = Path(sys.argv[1])
for root in sys.argv[2:]:
    ds = next((d for d, dirs in SRC.items() if any((s / "ohlcv-1m" / f"{root}.FUT").is_dir() for s in dirs[:-NEWER])), None)
    if ds is None:
        sys.exit(f"{root}: no history in {V}")
    days = out / root / "ohlcv-1m" / f"{root}.FUT"
    days.mkdir(parents=True, exist_ok=True)
    for f in days.iterdir():
        f.unlink()
    names, per, fuller = {}, [], 0
    first, last = WHOLE.get(root, ("9", "0"))
    for i, s in enumerate(SRC[ds]):
        d = s / "ohlcv-1m" / f"{root}.FUT"
        if i == 0 and ds == "GLBX.MDP3" and (FILTERED / f"{root}.FUT.done").exists():
            d = FILTERED / f"{root}.FUT"
        fs = [f for f in sorted(d.glob("*.parquet")) if f.stem <= LAST] if d.is_dir() else []
        if i < len(SRC[ds]) - 1:  # the stretch written again whole is that pull's alone
            fs = [f for f in fs if not first <= f.stem <= last]
        for f in fs:
            held = names.get(f.name)
            # Two sources hold the day: the one with more rows (the files' footers), the later on a tie.
            if held is not None and pq.read_metadata(held[1]).num_rows > pq.read_metadata(f).num_rows:
                fuller += 1
                continue
            names[f.name] = (i, f)
        per.append((d.parent.parent.parent.name if "outrights" not in str(d) else "outrights", len(fs), fs[0].stem if fs else "-", fs[-1].stem if fs else "-"))
    flagged = summaries([(n, names[n][1]) for n in sorted(names)]) if SUMMARY else {}
    for name, (_, f) in names.items():
        if name not in flagged:
            (days / name).symlink_to(f)
            continue
        b = pq.read_table(f)
        ts = b.column("ts_event").cast(pa.int64()).to_pylist() if not pa.types.is_integer(b.column("ts_event").type) else b.column("ts_event").to_pylist()
        keep = [(i, s, t) not in flagged[name] for i, s, t in zip(b.column("instrument_id").to_pylist(), b.column("symbol").to_pylist(), ts)]
        pq.write_table(b.filter(pa.array(keep)), days / name)
    dropped = sorted((n[:10], s, i) for n, x in flagged.items() for i, s, _ in x)
    # The bars left out, one a line (ROOT, the bar's close, its symbol and id), beside the view: what a check of the
    # staged store against an earlier one counts as left out on purpose.
    with open(out / f"{root}.summary-bars.txt", "w") as w:
        for t, s, i in sorted((t, s, i) for x in flagged.values() for i, s, t in x):
            w.write(f"{root} {datetime.datetime.fromtimestamp((t + MINUTE) / 1e9, datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')} {s} {i}\n")
    extra = sorted((DEFS / root).glob("*.parquet")) if DEFS is not None and (DEFS / root).is_dir() else []
    defs = [pq.read_table(p) for p in [*extra, *(s / "definition" / f"{root}.parquet" for s in SRC[ds])] if p.exists()]
    t = pa.concat_tables(defs, promote_options="permissive") if len(defs) > 1 else defs[0]
    # One row a listing: an id, a raw symbol and an expiration, the latest file's.
    listing = zip(t.column("instrument_id").to_pylist(), t.column("raw_symbol").to_pylist(), t.column("expiration").to_pylist())
    last = {k: n for n, k in enumerate(listing)}
    t = t.take(pa.array(sorted(last.values())))
    reused = len(t.column("instrument_id").to_pylist()) - len(set(t.column("instrument_id").to_pylist()))
    (out / root / "definition").mkdir(parents=True, exist_ok=True)
    pq.write_table(t, out / root / "definition" / f"{root}.parquet")
    taken = [sum(1 for i, _ in names.values() if i == k) for k in range(len(SRC[ds]))]
    ordered = sorted(names)
    recent = [n for n in ordered if n >= "2026-08-03"]
    print(f"{root} {ds}: {len(names)} day files {ordered[0][:10]} to {ordered[-1][:10]} ({len(recent)} from Aug 3), {t.num_rows} definitions ({len(extra)} DEFS files; {reused} rows of an id defined before); taken per source {taken} ({fuller} days an earlier source holds more of); sources {per}; "
          f"{len(dropped)} day-summary bars left out{': ' + ', '.join(f'{d} {s}' for d, s, _ in dropped[:6]) if dropped else ''}")
