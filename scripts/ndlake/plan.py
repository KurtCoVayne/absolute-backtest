"""plan.py: what a Norgate lake in the bucket consists of, for fetch.sh.

The lake is the files its manifest names (plus the manifest and meta.duckdb). The bucket may hold objects no
manifest names (until 2026-12-01: 94 `year=1896..1989` files of the layout before the `archive` partition). They are
not part of the lake.

    plan.py keys  MANIFEST LISTING        the bucket keys to sync, one per line (the membership file is fetched apart)
    plan.py need  LISTING                 bytes the `aws s3 sync --dryrun` plan on stdin would download
    plan.py prune LAKE MANIFEST           unlink every file of LAKE the manifest does not name; print what went

`keys` refuses (exit 1, the reason on stdout) when a named file is not in the bucket, or when a data object is newer
than the manifest object: the builder uploads the manifest last, so that is an upload in progress.
"""
import json
import pathlib
import re
import sys

MEMBERSHIP_KEY = "indexes/index_membership.parquet"
MEMBERSHIP_LOCAL = "indexes/index_membership/data.parquet"   # where the lakes on this machine keep it
META = ["_meta/manifest.json", "_meta/meta.duckdb"]
MARK = ".made-by-ndlake-fetch"


def named(manifest):
    """The bucket keys the manifest's datasets name."""
    out = []
    for v in manifest["datasets"].values():
        if isinstance(v, dict):
            out += [p.replace("\\", "/") for p in v.values()]
        elif v:
            out.append(v.replace("\\", "/"))
    return sorted(out)


def local_of(key):
    return MEMBERSHIP_LOCAL if key == MEMBERSHIP_KEY else key


def objects(listing_path):
    return {o["Key"]: o for o in json.load(open(listing_path)).get("Contents", [])}


def main():
    cmd = sys.argv[1]
    if cmd == "keys":
        m, objs = json.load(open(sys.argv[2])), objects(sys.argv[3])
        keys = named(m)
        missing = [k for k in keys + META if k not in objs]
        if missing:
            print(f"the manifest names files the bucket lacks: {missing[:5]}")
            return 1
        at = objs["_meta/manifest.json"]["LastModified"]
        later = [k for k in keys if objs[k]["LastModified"] > at]
        if later:
            print(f"an upload is in progress: {len(later)} data object(s) newer than the manifest, e.g. {later[:3]}")
            return 1
        print("\n".join(META + [k for k in keys if k != MEMBERSHIP_KEY]))
        return 0
    if cmd == "need":
        objs = objects(sys.argv[2])
        keys = re.findall(r"^\(dryrun\) download: s3://[^/]+/(\S+) to ", sys.stdin.read(), flags=re.M)
        print(sum(objs[k]["Size"] for k in keys if k in objs))
        return 0
    if cmd == "prune":
        lake, m = pathlib.Path(sys.argv[2]), json.load(open(sys.argv[3]))
        keep = {local_of(k) for k in named(m)} | set(META) | {MARK}
        gone, size = [], 0
        for p in sorted(lake.rglob("*")):
            if p.is_file() and p.relative_to(lake).as_posix() not in keep:
                size += p.stat().st_size
                gone.append(p.relative_to(lake).as_posix())
                p.unlink()          # this copy's link only: a file shared with another lake stays there
        for d in sorted((p for p in lake.rglob("*") if p.is_dir()), reverse=True):
            if not any(d.iterdir()):
                d.rmdir()
        print(json.dumps({"files": len(gone), "mb": round(size / 1e6, 1), "sample": gone[:3]}))
        return 0
    print(f"unknown command {cmd}")
    return 2


if __name__ == "__main__":
    sys.exit(main())
