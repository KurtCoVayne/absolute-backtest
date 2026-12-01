# MW14 in abt

MW14 is the company's weekly long-only S&P 1500 momentum book (stageanalyst
`strategy/ivmom/book.py`, canon re-frozen 2026-08-14), the production book.
abt reproduces it from the same NDLake daily bars, with every rule in
`corpus/company/mw14.dsl`, and matches the canonical weekly returns exactly.

## Result

The reference is the book's canonical series `_canon_wkret_mw14_full.npy`:
1,852 weekly returns from the decision week ending 1991-01-04, scored by the
book's own `run_mw1_core.stats` (52 weeks a year, risk-free 0, population
deviation, CAGR and drawdown compounded on the fixed-base returns).

| | Python canon | abt |
| --- | ---: | ---: |
| weeks | 1,852 | 1,852 |
| CAGR | 20.8995% | 20.8995% |
| max drawdown | −26.1782% | −26.1782% |
| Sharpe | 1.0199 | 1.0199 |
| volatility | 20.74% | 20.74% |
| P&L on the fixed $1M | $7,534,877 | $7,534,876.54 |
| weekly correlation | | 1.000000 |
| largest weekly difference | | 7.9e-15 |
| fixed-capital (additive) drawdown | −29.27% ($292,686) | −29.2686% ($292,686) |
| 1990s / 2000s / 2010s / 2020–26 CAGR | 25.54 / 16.04 / 12.30 / 36.88% | 25.54 / 16.04 / 12.30 / 36.88% |

Every one of the 1,852 weeks equals the canon to floating-point rounding
(`scripts/parity/mw14_compare.py`); so every target, every banded trade and
every cost agreed. abt's own report over the canon window (`--end
2026-07-02`, so that the book's last week, which books its cost with no
return, has the bar after it) prints the same figures: `cagr 0.208995
max_drawdown 0.261782 sharpe 1.0196 (population 1.0199)`, and on the
additive side `total_pnl 7534876.54`, drawdown 0.292686.

## How the book maps onto abt

**Data** (`scripts/ingest/ndlake_weekly.py`, env `corpus/env/equities_1w.dsl`).
The weekly panel of `data.py` is rebuilt from the daily bars: one bar per
market week keyed at the week's last trading day (a name that last traded on
Thursday is keyed at Friday, as the book keys rows by week), the name's last
raw close (the $3 floor), its weekly mean daily dollar volume, its split
factor, S&P 500/400/600 membership at its own week end (inclusive spells),
and the running total-return index the book accrues (the product of the
daily (close + dividend) x split / previous close) as the price the executor
fills and marks on. The gate's $SPXTR index is built in float32, as the
book's vendor export forces; VIX and its 4-week mean are the book's own
weekly inputs. Names that stop trading get a `delisted` event the week after.

**Rules** (`corpus/company/mw14.dsl`):

| Book | abt |
| --- | --- |
| `adj_close = close x cumprod(split)` | `cumf` by temporal recursion over the name's own rows (`asof` reaches its previous row) |
| Clenow: 18-row OLS of log adj_close on time, `(exp(52 b) - 1) R²` | `ols_beta` and `corr` over `rows(T, 18, min 18)` against a row counter |
| `in_universe`: member, raw close >= $3, 4-week dollar volume >= $2M | `eligible` (`rows(T, 4, min 4)`) |
| R1 ordinal rank of the score, ties by asset id, no score no rank | `rank(scored(...), by (S desc, A asc), as K)` (ids zero-padded asset ids) |
| R2 rank <= 7, gate, dollar-volume decile >= 5 | `enter`; the decile `ceil(rank / n x 10) >= 5` as `rank / n x 10 > 4` with `rank ... ties average` |
| R3 rank <= 28 or adj_close above its 40-row mean | `stay` (`rows(T, 40, min 40)`) |
| latch `stay & cummax(enter)` per run of stays | `lp`: 1 or 0 at every row, `stay and (enter or lp at the previous row)` |
| R5 gate or VIX at or below its 4-week mean, else scale 0 | `unpanicked` |
| R7 dial 0.70 when > 25% of latched names are > 50% above their 40-row mean | `crowded`, `scale` |
| R4 `min(1/N x scale, 0.15)`, kept above 1e-6 | `w` (in the book's order of operations) |
| R6 band 2.5% (1e-12 tolerance) on the drifted fixed-base weight; exits always | the four decide rules, `target_weight(A, W, moc)` |
| fills at the week's close, 10 bps a side on traded weight, fixed $1M | `moc`, `--commission-bps 10`, `--compounding off --capital 1000000` |

**Run**:

```
abt run --strategy mw14 --bundle B --untested --price-relation trclose --actions in-prices \
  --compounding off --capital 1000000 --lot fractional --frictionless --commission-bps 10 \
  --margin-rate 0 --on-leverage allow --delist-proceeds last-price \
  --start 1991-01-01 --end 2026-07-02 --periods-per-year 52 --window-sums exact \
  corpus/env corpus/company/mw14.dsl
```

`--window-sums exact` computes the rolling `mean`, `corr` and `ols_beta` with
the two-pass formulas, so the weeks equal the canon bit for bit. With the
default running sums the result is the same here (all 1,852 weeks), but a
last-bit difference could in principle move a name across a band edge.

`--untested` because the bundle's action-reconciliation test, calibrated on
daily bars, flags 8,560 weekly moves of small caps beyond its thresholds; the
data is the book's as it uses it, and the other five tests pass. The run
takes 145 s at a 3.1 GB peak on an Apple M4 (4,240 names, 4.2M asset-weeks,
12.8 bars/s; it took 16–18 minutes and 8–10 GB before the performance work
recorded in `docs/assessment.md`).

## Known differences, none of which occurred

The translation keeps three behaviours the book does not share; none moved a
week of 1991–2026, but they are the places to look on other data:

- A held name with no bar in a week (a halt) is kept and marked at its last
  price; the book drops it at no cost and may re-buy it.
- A held weight drifts as quantity x price / base here and as w (1 + r) in
  the book: equal up to rounding, which could flip a trade at the band's edge.
- The book's last decision week books its cost with no return. Here that
  needs a bar after it: the market series run past the equities, so ending
  the run at 2026-07-02 includes it (a run ending on the equities' last week
  settles its closing orders at the end of the run instead).

## Engine pieces the book needed

Fixed-base accounting (now the default), `moc` orders (trade at the signal
close), `rows` windows and `rank` in the DSL, completeness of recursive
relations, `--actions in-prices`, `--delist-proceeds last-price`,
`--commission-bps`, `--start`/`--end` (features warm up on 1990, trading
starts in 1991) and the metric conventions. See `docs/semantic-model.md`.

## Reproduce

The first formulation's input script (`scripts/ingest/ndlake_weekly.py`) and the class it wrote are
retired (M-6, ERRATA E-68); the recipe below is the record of how the result
was made, and the script is in the history before that step.

```
python scripts/ingest/ndlake_weekly.py --lake ~/data/ref/mw14/ndlake --artifacts ~/data/ref/mw14/artifacts --out IN
abt bundle build --from IN --env equities_1w --version mw14 --out B corpus/env corpus/company/mw14.dsl
abt run ... --returns R.parquet        # the command above
python scripts/parity/mw14_compare.py R.parquet ~/data/ref/mw14/artifacts/_canon_wkret_mw14_full.npy
```

`~/data/ref/mw14/` stands for wherever the book's inputs are kept; it is
not a directory that exists on the owner's machine. The lake, the two series
files and the canon are listed with their paths in `docs/handoff/README.md`,
"Data and benchmark inputs on the Mac".

Since M-4c the comparison reads the run's book from the data layer's store
(K-9.1, ERRATA E-52): the bundle is ingested, the run reads it through the
data service and writes its outputs there, and the script queries them.
**This second recipe has not been run at full size on the three-layer engine,
and may not bind**: `corpus-v2/company/mw14.dsl` has demanded `bars @1d …
complete` and `require reviewed` since Oct 12, the v1 bundle is weekly and
unreviewed, and the resolver refuses a stored calendar coarser than the one
asked for (`crates/abt-data/src/resolver/plan.rs`). Package 5 of
`docs/handoff/roadmap.md` tries it first.

```
abt data ingest --store S --adapter bundle_v2 --from B --class equity corpus-v2/catalog corpus-v2/lib
abt data serve --store S --socket S.sock &
abt run --strategy mw14 --data S.sock corpus-v2/catalog corpus-v2/lib corpus-v2/company/mw14.dsl   # prints `run RUN: ...`
python scripts/parity/mw14_compare.py S RUN ~/data/ref/mw14/artifacts/_canon_wkret_mw14_full.npy
```

Inputs and their checksums: `docs/parity-inputs.md`.

### The lake through the Norgate adapter (M-8, E-126)

The store the full replay ran on (`docs/assessment.md`, Nov 6) is the lake
itself, staged through `abt data ingest --adapter norgate` in five-year
chunks, with the series the lake does not hold -- from the book's own
`spxtr_daily.parquet` (`$SPXTR` rows from 1988, the close in float32) and
`vix_weekly.parquet` -- as two class-`series` bundles of the first
formulation's layout (`value(Name, T, V)`, `T` a nanosecond timestamp, a
manifest with `"tests": {}`), ingested without the catalog arguments
(`scripts/parity/mw14_series_bundles.py`): `series-spxtr`, the daily `SPXTR`,
and `series-weekly`, what the gate and the calm test read, each row keyed at
its week's last trading day (ERRATA E-146, E-147): the weekly VIX and the
mart's 4-week mean of it, `VIX` and `VIX_MA4`, and the book's weekly index of
`$SPXTR` with its 52-week mean from 1988, `SPXTR_W` and `SPXTR_W_MA52`:

```
abt data ingest --store S --adapter bundle_v2 --from series-spxtr  --class series --base 1d
abt data ingest --store S --adapter bundle_v2 --from series-weekly --class series --base 1w
for span in 1990-01-01:1994-12-31 ... 2020-01-01:2026-12-31; do
  abt data ingest --store S --adapter norgate --from LAKE \
    --lists 'S&P 500=SP500;S&P MidCap 400=SP400;S&P SmallCap 600=SP600' --tickers 'SPY=ETF;QQQ=ETF' \
    --start ${span%%:*} --end ${span##*:} --universe-start 1990-01-01 --universe-end 2026-12-31 \
    --member-to last_day --values lake --attributes reviewed=complete
done
abt data serve --store S --socket S.sock &
abt run --strategy mw14 --data S.sock --history window --start 1990-01-01 --end 2026-07-02 corpus-v2/catalog corpus-v2/lib corpus-v2/company/mw14.dsl
python scripts/parity/mw14_compare.py S RUN ~/data/ref/mw14/artifacts/_canon_wkret_mw14_full.npy
```

The adapter's three options are the book's reading of the lake (ERRATA
E-149): every chunk holds every bar of every asset that is a member at any
time in 1990-2026, as the book's panel does, where a chunk alone keeps only
its own members (4,437,783 bars from 1990 missing on Nov 25), and an asset
whose last print is a chunk's last trading day is delisted on the next
chunk's first; `member_to`, the lake's first trading day out, counts as a
member day, as the book's `member_from <= week_end <= member_to` does, and
MW14 tests membership at a name's own last bar of the week; the prices and
dividend amounts are the lake's single-precision values, not rounded to six
decimals. `indexes/index_membership` must be a directory of Parquet files (the lake
names its one file with a timestamp suffix); a lake copied from macOS carries
AppleDouble `._*` files that read as corrupt Parquet. The run starts at the
data's first week and the program trades from its `first_trade`, 1991-01-04,
the canon's first decision week: a run with the stores trimmed reads no row
before its first decision bar (E-135's path), so started at 1991-01-04 its
rows, latch and gate would begin there, where the book's were computed from
1990 (E-146). The comparison script aligns the two series on the decision
week from the canon's first, and reports the weeks the run decided before it,
whose returns are 0 when the book held nothing there, and the run's labels
that are no `SPXTR_W` key, the last exempt: the equities end on Wednesday
2026-06-24, inside a week the index runs through, so the last label reads the
week before's gate and VIX and decides only the book's uncompared last week
(E-147). Through this path the
kernel was not at the canon on Nov 6: weekly correlation 0.9777, CAGR 18.5%
against 20.9% (the result and the profile in `docs/assessment.md`). With
ERRATA E-144 to E-149 and E-160 to E-164 every one of the 1,851 compared
weeks equals the canon to 8e-15 (m8-bench2, the parity store, `p5c-div-3`,
Nov 26: correlation 0.9999999999999999, 258 s): the weekly total return
compounds each dividend at its ex-date's close as the book's daily
`(close + dividend) x split / previous close` does, a split day's dividend
is the vendor's amount, every dividend of a week counts, and a delisted
name leaves the book the week after its last row. Since ERRATA E-189 (the
owner's decision of Nov 29) a split day's dividend is the store's amount,
per share after the split, added to the day's close: the holder's real
return (DowDuPont on 2019-06-03: +12.6%, where the book's reading gives
−7.1%). The book adds the vendor's amount, per share before the split, so
the weeks that hold a split-day dividend of a held name differ from the
canon by the book's error. SPY and QQQ are not index members
and are not ingested, as the v1 universe had no ETF either.

