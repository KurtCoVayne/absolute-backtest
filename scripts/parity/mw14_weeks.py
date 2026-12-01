#!/usr/bin/env python3
"""Two MW14 runs' weekly returns, week by week: what a newer lake (or another
engine) changed in the weeks both runs decided.

  python scripts/parity/mw14_weeks.py A/rep1/returns.csv B/rep1/returns.csv [--top N] [--json FILE]

Each file is the `returns.csv` scripts/bench-mw14.sh keeps per repetition
(`decided`, `t`, `ret`: mw14_compare.py --returns). The runs are joined on the
decision week. Printed: the weeks each has and those they share; how many of
the shared weeks are equal to the last bit, to 1e-12, 1e-9 and 1e-4; the
first week that differs and the differing weeks per year; the largest
differences; both runs' statistics over the shared weeks (the book's own
conventions, as mw14_compare.py); and the weeks only one run has.

Two runs that differ in one input differ from the first week that input
reaches a decision, and may differ in every week after it: the book's
holdings follow from its earlier ones.
"""
from __future__ import annotations

import argparse
import json
import sys

import numpy as np
import pandas as pd


def stats(r: np.ndarray) -> dict:
    eq = np.cumprod(1 + r)
    return {
        "weeks": len(r),
        "cagr": eq[-1] ** (52 / len(r)) - 1,
        "vol": r.std() * np.sqrt(52),
        "sharpe": r.mean() / r.std() * np.sqrt(52),
        "maxdd": (eq / np.maximum.accumulate(eq) - 1).min(),
        "pnl": r.sum() * 1e6,
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("a")
    ap.add_argument("b")
    ap.add_argument("--top", type=int, default=12)
    ap.add_argument("--json", default=None)
    args = ap.parse_args()
    a = pd.read_csv(args.a, parse_dates=["decided", "t"])
    b = pd.read_csv(args.b, parse_dates=["decided", "t"])
    j = a.merge(b, on="decided", suffixes=("_a", "_b"))
    d = (j["ret_b"] - j["ret_a"]).to_numpy()
    ad = np.abs(d)
    out = {
        "a_weeks": len(a), "b_weeks": len(b), "shared": len(j),
        "a_first": str(a["decided"].min().date()), "a_last": str(a["decided"].max().date()),
        "b_first": str(b["decided"].min().date()), "b_last": str(b["decided"].max().date()),
        "equal_bits": int((d == 0).sum()), "equal_1e-12": int((ad < 1e-12).sum()),
        "equal_1e-9": int((ad < 1e-9).sum()), "equal_1e-4": int((ad < 1e-4).sum()),
        "max_abs_diff": float(ad.max()) if len(j) else None,
        "correlation": float(np.corrcoef(j["ret_a"], j["ret_b"])[0, 1]) if len(j) > 1 else None,
    }
    print(f"a: {out['a_weeks']} weeks, {out['a_first']} .. {out['a_last']}; b: {out['b_weeks']} weeks, {out['b_first']} .. {out['b_last']}; shared {out['shared']}")
    print(f"shared weeks equal to the last bit: {out['equal_bits']}; to 1e-12: {out['equal_1e-12']}; to 1e-9: {out['equal_1e-9']}; to 1e-4: {out['equal_1e-4']}")
    diff = j[d != 0]
    if len(diff):
        out["first_diff"] = str(diff["decided"].iloc[0].date())
        by_year = diff.groupby(diff["decided"].dt.year).size()
        over = j[ad >= 1e-4].groupby(j["decided"].dt.year).size()
        out["diff_by_year"] = {int(k): int(v) for k, v in by_year.items()}
        out["diff_1e-4_by_year"] = {int(k): int(v) for k, v in over.items()}
        print(f"first week that differs: {out['first_diff']}; largest |difference| {out['max_abs_diff']:.3e}; correlation {out['correlation']:.9f}")
        print("weeks that differ, per year (those by 1e-4 or more in brackets): " + ", ".join(f"{y}: {n} ({int(over.get(y, 0))})" for y, n in by_year.items()))
        print(f"largest differences (decision week, a, b, b - a):")
        top = j.assign(d=d).reindex(pd.Series(ad).sort_values(ascending=False).index[: args.top]).sort_values("decided")
        out["largest"] = [[str(r.decided.date()), r.ret_a, r.ret_b, r.d] for r in top.itertuples()]
        for r in top.itertuples():
            print(f"  {r.decided.date()}  {r.ret_a: .6f}  {r.ret_b: .6f}  {r.d: .6f}")
    else:
        print("no shared week differs")
    if len(j) > 1:
        sa, sb = stats(j["ret_a"].to_numpy()), stats(j["ret_b"].to_numpy())
        out["a"], out["b"] = {k: float(v) for k, v in sa.items()}, {k: float(v) for k, v in sb.items()}
        print(f"over the shared weeks:  {'a':>14s} {'b':>14s} {'b - a':>12s}")
        for k in ("cagr", "maxdd", "sharpe", "vol", "pnl"):
            print(f"  {k:8s} {sa[k]:14.6f} {sb[k]:14.6f} {sb[k] - sa[k]:12.6f}")
    for name, x, other in (("a", a, b), ("b", b, a)):
        only = x[~x["decided"].isin(other["decided"])]
        out[f"only_{name}"] = len(only)
        if len(only):
            r = only["ret"].to_numpy()
            out[f"only_{name}_range"] = [str(only["decided"].min().date()), str(only["decided"].max().date())]
            out[f"only_{name}_sum"] = float(r.sum())
            print(f"weeks only {name} has: {len(only)}, {only['decided'].min().date()} .. {only['decided'].max().date()}; their returns sum to {r.sum():.6f}")
    if args.json:
        with open(args.json, "w") as f:
            json.dump(out, f)
    return 0


if __name__ == "__main__":
    sys.exit(main())
