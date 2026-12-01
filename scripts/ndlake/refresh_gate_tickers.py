"""Re-read the full history of the adjustment gate's ten tickers, for a daily run rejected by that gate alone.

`gates.adjustment_reconciles` recomputes the adjusted history of ten large US names from the lake and compares it with
Norgate's own. When Norgate restates an old bar of one of them, the daily build (which re-reads 7 days) cannot pick
the correction up, and the gate rejects every run after. This reads those ten names' whole history through the
pipeline's own bulk ingest (change detection records the corrections; the security master's merge leaves every
other security as it is), then rebuilds the derived by-symbol copy for the years it touched. The daily build that
follows runs the gates again and publishes.

    C:\\NDExport\\.venv\\Scripts\\python.exe C:\\ndlake-builder\\refresh_gate_tickers.py
"""
import sys
import time

sys.path.insert(0, r"C:\NDExport\pipeline")
from ndlake import by_symbol, ingest, manifest as mf, production, util  # noqa: E402

# The gate's own default list (ndlake/gates.py, adjustment_reconciles).
TICKERS = ["AAPL", "MSFT", "KO", "XOM", "JNJ", "PG", "IBM", "CVX", "T", "GE"]


def log(m):
    print(f"[{time.strftime('%H:%M:%S')}] {m}", flush=True)


def main() -> int:
    secs = [s for s in production.build_maximal_universe(databases=["US Equities"], log=log) if s.ticker in TICKERS]
    found = sorted(s.ticker for s in secs)
    log(f"{len(secs)} securities: {found}")
    if sorted(set(found)) != sorted(TICKERS):
        log(f"!! not every gate ticker resolved: missing {sorted(set(TICKERS) - set(found))}")
        return 2
    r = ingest.run_bulk_ingest(
        lambda ch: production.ProductionNorgateSource(ch, start_date=None),
        [secs], snapshot_date=production.default_snapshot_date(), log=log)
    years = sorted(int(y) for y in r.get("years", []))
    log(f"ingested {r['n_rows']:,} rows over {len(years)} year(s)")
    if years:
        con = util.connect()
        info = by_symbol.build(con, mf.Manifest.load(), years=years)
        log(f"by_symbol: {info['slices_written']} slice(s) rebuilt for years {info['years']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
