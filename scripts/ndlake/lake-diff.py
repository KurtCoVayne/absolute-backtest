#!/usr/bin/env python3
"""lake-diff.py OLD NEW LAST_DAY OUT.json: what a newer Norgate lake changed in the history an older one already had.

Compared up to LAST_DAY (the older lake's last whole US session), for the S&P 1500 (every asset either lake ever
lists in the S&P 500, MidCap 400 or SmallCap 600) and for the whole lake:
- bars: per year, the (asset_id, date) keys only one lake has and those both have with another raw_hash, split into
  a changed close, another changed price, and volume or turnover alone;
- corporate actions (asset_id, action_type, ex_date, div_cash, split_ratio): the rows only one lake has;
- membership intervals of the three lists (index_name, asset_id, member_from, member_to): the rows only one has.
"""
import datetime as dt
import json
import sys

import numpy as np
import pandas as pd
import pyarrow.compute as pc
import pyarrow.parquet as pq

old, new, last_day, out_path = sys.argv[1:5]
last = dt.date.fromisoformat(last_day)
LISTS = ["S&P 500", "S&P MidCap 400", "S&P SmallCap 600"]
out = {"old": old, "new": new, "last_day": last_day}


def mem(lake):
    t = pq.read_table(f"{lake}/indexes/index_membership/data.parquet").to_pandas()
    return t[t.index_name.isin(LISTS)]


mo, mn = mem(old), mem(new)
universe = sorted(set(mo.asset_id) | set(mn.asset_id))
out["universe_assets"] = len(universe)
sm = pq.read_table(f"{new}/registry/security_master/data.parquet", columns=["asset_id", "ticker", "is_current"]).to_pandas()
tick = sm.sort_values("is_current").drop_duplicates("asset_id", keep="last").set_index("asset_id").ticker.to_dict()


def rows(df, cols):
    x = df[cols].copy()
    for c in x.columns:
        if x[c].dtype.kind == "f":
            x[c] = x[c].round(9)
    return set(map(tuple, x.astype(object).where(x.notna(), None).itertuples(index=False)))


# membership: intervals that start by LAST_DAY; an open end and an end after LAST_DAY are the same fact then.
def intervals(m):
    m = m[m.member_from <= last].copy()
    m["member_to"] = m.member_to.where(m.member_to.notna() & (m.member_to <= last), None)
    return rows(m, ["index_name", "asset_id", "member_from", "member_to"])


io, inn = intervals(mo), intervals(mn)
only_o, only_n = sorted(io - inn, key=str), sorted(inn - io, key=str)
out["membership"] = {"old": len(io), "new": len(inn), "only_old": len(only_o), "only_new": len(only_n),
                     "sample_only_old": [[r[0], tick.get(r[1], r[1]), str(r[2]), str(r[3])] for r in only_o[:12]],
                     "sample_only_new": [[r[0], tick.get(r[1], r[1]), str(r[2]), str(r[3])] for r in only_n[:12]]}


def actions(lake):
    t = pq.read_table(f"{lake}/registry/corporate_actions/data.parquet").to_pandas()
    return t[(t.ex_date <= last)]


ao, an = actions(old), actions(new)
cols = ["asset_id", "action_type", "ex_date", "div_cash", "split_ratio"]
res = {}
for name, f in (("lake", lambda t: t), ("sp1500", lambda t: t[t.asset_id.isin(universe)])):
    so, sn = rows(f(ao), cols), rows(f(an), cols)
    a, b = sorted(so - sn, key=str), sorted(sn - so, key=str)
    by = lambda rs: dict(sorted(pd.Series([r[2].year for r in rs]).value_counts().items())) if rs else {}
    res[name] = {"old": len(so), "new": len(sn), "only_old": len(a), "only_new": len(b),
                 "only_old_by_year": {int(k): int(v) for k, v in by(a).items()}, "only_new_by_year": {int(k): int(v) for k, v in by(b).items()},
                 "sample_only_old": [[tick.get(r[0], r[0]), r[1], str(r[2]), r[3], r[4]] for r in a[:10]],
                 "sample_only_new": [[tick.get(r[0], r[0]), r[1], str(r[2]), r[3], r[4]] for r in b[:10]]}
out["corporate_actions"] = res

# bars, year by year
bcols = ["asset_id", "date", "open", "high", "low", "close", "volume", "turnover", "raw_hash"]
uni = set(universe)
years, worst, per_asset, first_change = {}, [], {}, None


def year_bars(lake, y):
    t = pq.read_table(f"{lake}/curated/bars_by_date/year={y}/data.parquet", columns=bcols, filters=[("date", "<=", last)])
    t = t.set_column(t.schema.get_field_index("date"), "date", t["date"].cast("int32"))
    return t.to_pandas()


def differs(ch, c):
    return ~np.isclose(ch[f"{c}_o"].to_numpy("float64"), ch[f"{c}_n"].to_numpy("float64"), rtol=1e-9, atol=0.0, equal_nan=True)


for y in range(1990, last.year + 1):
    o, n = year_bars(old, y), year_bars(new, y)
    j = o.merge(n, on=["asset_id", "date"], how="outer", suffixes=("_o", "_n"), indicator=True)
    ch = j[(j._merge == "both") & (j.raw_hash_o != j.raw_hash_n)]
    close_ch = differs(ch, "close")
    price_ch = differs(ch, "open") | differs(ch, "high") | differs(ch, "low")
    in_u = ch.asset_id.isin(uni).to_numpy()
    j_u = j.asset_id.isin(uni)
    yr = {"rows_old": int(len(o)), "rows_new": int(len(n)),
          "lake": {"only_old": int((j._merge == "left_only").sum()), "only_new": int((j._merge == "right_only").sum()),
                   "changed": int(len(ch)), "close": int(close_ch.sum()), "other_price": int((price_ch & ~close_ch).sum())},
          "sp1500": {"only_old": int(((j._merge == "left_only") & j_u).sum()), "only_new": int(((j._merge == "right_only") & j_u).sum()),
                     "changed": int(in_u.sum()), "close": int((close_ch & in_u).sum()), "other_price": int((price_ch & ~close_ch & in_u).sum())}}
    for k in ("lake", "sp1500"):
        yr[k]["volume_only"] = yr[k]["changed"] - yr[k]["close"] - yr[k]["other_price"]
    years[y] = yr
    pu = ch[in_u & (close_ch | price_ch)]
    if len(pu):
        d0 = int(pu.date.min())
        first_change = d0 if first_change is None or d0 < first_change else first_change
        for a, k in pu.asset_id.value_counts().items():
            per_asset[a] = per_asset.get(a, 0) + int(k)
        w = pu.assign(rel=(pu.close_n / pu.close_o - 1).abs().replace([np.inf], np.nan)).dropna(subset=["rel"]).nlargest(5, "rel")
        worst += [[tick.get(r.asset_id, r.asset_id), str(dt.date(1970, 1, 1) + dt.timedelta(days=int(r.date))), r.close_o, r.close_n, float(r.rel)] for r in w.itertuples()]
    only = j[(j._merge != "both") & j_u]
    if len(only):
        d0 = int(only.date.min())
        first_only = d0 if "first_only" not in out or d0 < out["first_only"] else out["first_only"]
        out["first_only"] = first_only
    print(y, json.dumps(yr), flush=True)
out["bars_by_year"] = years
tot = lambda k, f: int(sum(v[k][f] for v in years.values()))
out["bars_total"] = {k: {f: tot(k, f) for f in ("only_old", "only_new", "changed", "close", "other_price", "volume_only")} for k in ("lake", "sp1500")}
out["bars_total"]["rows_old"] = int(sum(v["rows_old"] for v in years.values()))
out["sp1500_first_price_change"] = str(dt.date(1970, 1, 1) + dt.timedelta(days=first_change)) if first_change is not None else None
out["sp1500_first_key_in_one_lake_only"] = str(dt.date(1970, 1, 1) + dt.timedelta(days=out.pop("first_only"))) if "first_only" in out else None
out["sp1500_assets_with_price_change"] = len(per_asset)
out["sp1500_top_assets"] = [[tick.get(a, a), k] for a, k in sorted(per_asset.items(), key=lambda x: -x[1])[:15]]
out["sp1500_largest_close_changes"] = sorted(worst, key=lambda r: -r[4])[:15]
json.dump(out, open(out_path, "w"), default=str, indent=1)
print(json.dumps({k: out[k] for k in ("universe_assets", "membership", "bars_total", "sp1500_first_price_change", "sp1500_first_key_in_one_lake_only", "sp1500_assets_with_price_change", "sp1500_top_assets", "sp1500_largest_close_changes")}, default=str, indent=1))
print(json.dumps(out["corporate_actions"], default=str)[:3000])
