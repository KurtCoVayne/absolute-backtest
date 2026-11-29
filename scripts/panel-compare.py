#!/usr/bin/env python3
"""scripts/panel-compare.py BEFORE AFTER [--json OUT]: two panels of scripts/panel.sh held against each other.

BEFORE and AFTER are panel directories ($BENCH/panel-NAME) or their cells.jsonl files; either may be given several
times as A,B,C (repeated cold runs of the same tree: the returns must agree among them, the times are their median).
For each program: the returns' SHA-256, their rows, the decisions and the fills must be the same before and after
(a change that is meant to keep every result leaves them equal), and the wall time and peak memory are printed
side by side, with the bars and tuples read where they changed. The exit code is 1 when a result differs or a
program finished on one side only; one that finished on neither side, for the same reason, is listed and is no
difference.
"""
import json
import statistics
import sys
from pathlib import Path

SAME = ("returns_sha", "returns_rows", "decisions", "fills")  # the results
READ = ("bars", "tuples")  # what the run read: a change that bounds a run may lower them, so they are shown, not held equal


def cells(spec):
    """program -> the list of its cells over the runs named by SPEC."""
    out = {}
    for p in spec.split(","):
        f = Path(p)
        f = f / "cells.jsonl" if f.is_dir() else f
        for line in f.read_text().splitlines():
            if line.strip():
                c = json.loads(line)
                out.setdefault(c["program"], []).append(c)
    return out


def one(runs):
    """A program's runs as one cell: the values every run agrees on, the median time and memory, what disagreed."""
    done = [c for c in runs if c.get("rc") == 0]
    if not done:
        return {"rc": runs[0].get("rc"), "why": runs[0].get("why", "")}
    cell = {"rc": 0, "runs": len(done), "unstable": []}
    for k in SAME + READ:
        vals = {json.dumps(c.get(k)) for c in done}
        cell[k] = done[0].get(k)
        if len(vals) > 1 and k in SAME:
            cell["unstable"].append(k)
    for k in ("wall_s", "run_s", "rss_gb", "cpu_s"):
        xs = [c[k] for c in done if c.get(k) is not None]
        cell[k] = round(statistics.median(xs), 3) if xs else None
    return cell


def main():
    args, out = sys.argv[1:], None
    if "--json" in args:
        i = args.index("--json")
        out, args = args[i + 1], args[:i] + args[i + 2:]
    if len(args) != 2:
        sys.exit(__doc__)
    before, after = ({p: one(r) for p, r in cells(a).items()} for a in args)
    rows, bad = [], 0
    for p in sorted(set(before) | set(after)):
        b, a = before.get(p), after.get(p)
        row = {"program": p, "before": b, "after": a, "differs": []}
        if b is None or a is None or b.get("rc") != 0 or a.get("rc") != 0:
            if bool(b and b.get("rc") == 0) != bool(a and a.get("rc") == 0):
                row["differs"].append("finished on one side only")
            elif b is None or a is None or (b.get("rc"), b.get("why")) != (a.get("rc"), a.get("why")):
                row["differs"].append("finished on neither side, for different reasons")
            else:
                row["neither"] = a.get("why") or f"exit {a.get('rc')}"
        else:
            row["differs"] += [k for k in SAME if b.get(k) != a.get(k)]
            row["differs"] += ["unstable before: " + ",".join(b["unstable"])] if b["unstable"] else []
            row["differs"] += ["unstable after: " + ",".join(a["unstable"])] if a["unstable"] else []
        bad += bool(row["differs"])
        rows.append(row)
    f = lambda x, n=1: "-" if x is None else f"{x:.{n}f}"
    print(f"{'program':28} {'same':5} {'wall s':>17} {'ratio':>6} {'peak GB':>15} {'returns':>17} {'decisions':>10} {'fills':>9}")
    for r in rows:
        b, a = r["before"] or {}, r["after"] or {}
        ratio = f(b["wall_s"] / a["wall_s"], 2) if b.get("wall_s") and a.get("wall_s") else "-"
        if r.get("neither"):
            print(f"{r['program']:28} {'-':5} finished on neither side: {r['neither'][:140]}")
            continue
        print(f"{r['program']:28} {'yes' if not r['differs'] else 'NO':5} {f(b.get('wall_s')):>8} {f(a.get('wall_s')):>8} {ratio:>6} "
              f"{f(b.get('rss_gb'), 2):>7} {f(a.get('rss_gb'), 2):>7} {str(a.get('returns_sha') or b.get('returns_sha') or '-'):>17} "
              f"{str(a.get('decisions', '-')):>10} {str(a.get('fills', '-')):>9}")
        read = [f"{k} {b.get(k):.0f} -> {a.get(k):.0f}" for k in READ if b.get(k) is not None and a.get(k) is not None and b.get(k) != a.get(k)]
        if read:
            print(f"    read: {', '.join(read)}")
        if r["differs"]:
            print(f"    differs: {'; '.join(r['differs'])}; before {json.dumps({k: b.get(k) for k in SAME + ('rc', 'why')})} after {json.dumps({k: a.get(k) for k in SAME + ('rc', 'why')})}")
    walls = [(r["before"]["wall_s"], r["after"]["wall_s"]) for r in rows if not r["differs"] and r["before"].get("wall_s") and r["after"].get("wall_s")]
    if walls:
        print(f"{len(rows)} programs, {bad} differ; wall time over the equal ones: {sum(b for b, _ in walls):.0f} s before, {sum(a for _, a in walls):.0f} s after")
    if out:
        Path(out).write_text(json.dumps(rows, indent=1))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
