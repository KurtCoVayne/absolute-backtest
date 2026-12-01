"""check.py LAKE MANIFEST LISTING PREVIOUS [RECEIPT]: is a freshly fetched Norgate lake the bucket's, whole?

MANIFEST is the bucket's manifest as fetch.sh read it, LISTING the bucket's object listing, PREVIOUS the lake copied
from, RECEIPT the builder's latest receipt (optional). Refuses (exit 1) when:
- the lake's manifest is not byte for byte the bucket's;
- a file the manifest names is missing, is not the size the bucket lists, or is a Parquet file that does not open;
- the lake holds a file the manifest does not name;
- the builder's receipt for this manifest counts a different number of bars than the files hold;
- a year partition from 1990 to the watermark's year is missing;
- the newest year file's last date is more than 4 days before the watermark;
- the membership, the security master or the corporate actions are empty, or fewer rows than the previous lake's.
Prints one JSON object either way: what it measured.

The rows of the last 15 sessions are reported, not judged. Whether a day is whole is the builder's gate
(`trading_day_gaps`, per market), which passed before the upload; a rule on the whole lake's rows per day refused the
US holiday of 2026-11-26, when Canada, Australia and the futures traded (7,969 rows against a median of 24,508).
"""
import datetime as dt
import json
import pathlib
import statistics
import sys

import pyarrow.compute as pc
import pyarrow.parquet as pq

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import plan  # noqa: E402


def day(v):
    if isinstance(v, dt.datetime):
        return v.date()
    if isinstance(v, dt.date):
        return v
    return dt.date.fromisoformat(str(v)[:10])


def receipt_for(path, updated_at):
    """The pipeline's own receipt of the run that wrote this manifest, from the builder's wrapper receipt."""
    try:
        d = json.loads(pathlib.Path(path).read_text(encoding="utf-8-sig"))
    except Exception:
        return None
    cands = [d.get("receipt")] + [r.get("receipt") for r in d.get("runs") or []]
    at = dt.datetime.fromisoformat(updated_at)
    for r in cands:
        try:
            if r and r.get("status") == "published" and \
                    dt.datetime.fromisoformat(r["started_at"]) <= at <= dt.datetime.fromisoformat(r["finished_at"]):
                return r
        except Exception:
            pass
    return None


def main():
    lake, man_path, listing_path, prev = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3], pathlib.Path(sys.argv[4])
    out, bad = {}, []
    want = pathlib.Path(man_path).read_bytes()
    m = json.loads(want)
    wm = m["watermark"]
    out["watermark"], out["updated_at"] = wm, m["updated_at"]
    mine = lake / "_meta" / "manifest.json"
    if not mine.is_file() or mine.read_bytes() != want:
        got = json.loads(mine.read_text()) if mine.is_file() else {}
        bad.append(f"the lake's manifest ({got.get('watermark')}, {got.get('updated_at')}) is not the bucket's")
    wmd = dt.date.fromisoformat(wm)

    # Every named file: there, the bucket's size, and (Parquet) a footer that opens.
    objs = plan.objects(listing_path)
    keys = plan.named(m)
    bars = files = size = 0
    for k in keys + plan.META:
        p = lake / plan.local_of(k)
        if not p.is_file():
            bad.append(f"missing: {k}")
            continue
        files += 1
        size += p.stat().st_size
        if p.stat().st_size != objs[k]["Size"]:
            bad.append(f"{k}: {p.stat().st_size} bytes, the bucket lists {objs[k]['Size']}")
            continue
        if k.endswith(".parquet"):
            try:
                n = pq.ParquetFile(p).metadata.num_rows
            except Exception as e:
                bad.append(f"{k}: does not open ({type(e).__name__})")
                continue
            if k.startswith("curated/bars_by_date/"):
                bars += n
    out["files"], out["mb"], out["bars"] = files, round(size / 1e6, 1), bars
    keep = {plan.local_of(k) for k in keys} | set(plan.META) | {plan.MARK}
    extra = [p.relative_to(lake).as_posix() for p in lake.rglob("*") if p.is_file() and p.relative_to(lake).as_posix() not in keep]
    if extra:
        bad.append(f"{len(extra)} file(s) the manifest does not name, e.g. {extra[:3]}")

    r = receipt_for(sys.argv[5], m["updated_at"]) if len(sys.argv) > 5 else None
    out["builder_bars"] = r.get("bars") if r else None
    if r and r.get("bars") != bars:
        bad.append(f"the builder's receipt counts {r.get('bars')} bars, the files hold {bars}")

    missing = [y for y in range(1990, wmd.year + 1) if not (lake / "curated" / "bars_by_date" / f"year={y}" / "data.parquet").exists()]
    if missing:
        bad.append(f"year partitions missing: {missing}")

    f = lake / "curated" / "bars_by_date" / f"year={wmd.year}" / "data.parquet"
    if f.is_file():
        t = pq.read_table(f, columns=["date"])
        counts = sorted(((day(v["values"]), v["counts"]) for v in pc.value_counts(t.column("date")).to_pylist()), key=lambda x: x[0])
        last = counts[-1][0]
        out["last_date"] = str(last)
        out["rows_newest_year"] = t.num_rows
        if last < wmd - dt.timedelta(days=4):
            bad.append(f"newest bar {last} is far before the watermark {wm}")
        wk = [(k, n) for k, n in counts if k.weekday() < 5][-35:]
        out["last_sessions"] = [[str(k), n, statistics.median([x for _, x in wk[max(0, i - 20):i]]) if i else None]
                                for i, (k, n) in enumerate(wk)][-15:]

    for name, path in [
        ("membership", plan.MEMBERSHIP_LOCAL),
        ("security_master", "registry/security_master/data.parquet"),
        ("corporate_actions", "registry/corporate_actions/data.parquet"),
    ]:
        try:
            n = pq.ParquetFile(lake / path).metadata.num_rows
        except Exception:
            n = 0
        p = pq.ParquetFile(prev / path).metadata.num_rows if (prev / path).exists() else None
        out[name] = [n, p]
        if n == 0 or (p is not None and n < p):
            bad.append(f"{name}: {n} rows, the previous lake had {p}")

    out["ok"] = not bad
    out["problems"] = bad
    print(json.dumps(out, default=str))
    return 0 if not bad else 1


if __name__ == "__main__":
    sys.exit(main())
