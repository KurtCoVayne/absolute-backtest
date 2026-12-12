# 08 · Levels: a program reads the bars of its own calendar

Dec 10, 2026 · what a program that asks bars finer than it decides on is given, in every layer, and why its results do not change. Tags and cross-references as in `00-architecture.md`; this document's labels are `L-n.m`. The errata are E-220 to E-228.

---

## 1. The flaw and the principle

A program names the frequency of the bars it asks (`need bars @1m`) and, separately, the calendar it decides on (`decide on m30`, `decide on sessions`). Before this change the two were independent all the way down: the stream carried every minute row of every bar relation, the kernel stored them, and each bucket was folded from its minutes at every read, by the rules and by the executor. A thirty-minute strategy over minute bars paid for thirty rows where it read one number.

**Principle L-1 [D].** A reader's demand is what it can observe. If every read a program makes of a stored relation is a summary of a closed bucket of a calendar, the program is given those summaries, one row an instrument and bucket, made where the rows are stored, and no row of the relation. This holds in the data layer (which makes the summaries), the stream (which carries them), the kernel (which reads them), the query layer (which asks only the rows its statistics use) and a live session (whose stream makes them as the clock closes each bucket).

The change is an optimisation in the strict sense: Theorems L-6.1 and L-10.2 state that every decision, fill, book row, late record and report figure is the same bits as before, and the tests named beside each statement hold the two runs equal.

---

## 2. The structure

**Definition L-2.1 (calendar) [E].** A calendar `C` is a set of labels `Λ_C ⊂ T`, strictly ordered. The bucket of a label `λ` is `b_C(λ) = (pred_C(λ), λ]`, the instants after the label before it. The base calendar holds every bar's time. `C` *refines* `D`, written `C ⪯ D`, when `Λ_D ⊆ Λ_C`: every bucket of `D` is then a disjoint union of consecutive buckets of `C`. Refinement is a partial order, and the calendars of a program are a finite sub-order of it with the base at the bottom.

**Definition L-2.2 (summary) [N].** A summary is a function `f` from finite sequences of values, in time order, to a set `S` with an associative operation `⊕` and `f(x · y) = f(x) ⊕ f(y)`: a homomorphism from the free monoid of rows. `sum`, `count`, `first`, `last`, `max`, `min` are summaries; `mean` is one on pairs (sum, count). A median or a quantile is not.

**Definition L-2.3 (level) [N].** The level `(X, C, f)` of a stored column `X` is the relation that holds, for each instrument `a` and each label `λ ∈ Λ_C` whose bucket holds a row of `a`, the one row `(a, λ, f(X_a | b_C(λ)))`. The rows of `X` are its level on the base under the identity. For `C ⪯ D` and a summary `f`,

    (X, D, f)(a, μ) = ⊕ { (X, C, f)(a, λ) : λ ∈ Λ_C, b_C(λ) ⊆ b_D(μ) }      (L-2.3a)

over the labels that have a row, in order: the levels of a column form an order isomorphic to the calendars', and a coarser level is computable from any finer one.

**Definition L-2.4 (demand) [N].** A *reader* of `X` in a program is an atom of a rule or an accessor of the executor. A reader is a *level reader* of `(X, C, f)` when what it observes of `X` is exactly the level's rows at labels whose barrier has been emitted (closed buckets). Otherwise it is a *rows reader*. The demand of the program on `X` is `Levels(S)` when every reader is a level reader, `S` the set of levels read; `Rows` when some reader is a rows reader; `Unread` when there is none. The analysis (`analysis::levels`) computes it statically, and it is the run's own verdict: on every corpus program the relations the analysis puts on levels are those the run leaves out of its stream (`level_analysis.rs`, `the_analysis_names_the_relations_every_corpus_run_leaves_out_of_its_stream`).

---

## 3. The guards

A level row stands for its bucket's rows only where the data makes the two indistinguishable. Each guard is proved on the bound data before the run starts (replay) or bucket by bucket as the session runs (live, section 10); a level that fails one is not used and its readers read rows, with the same results.

| Guard | Statement | What fails without it |
| --- | --- | --- |
| **G1** | one row an instrument and instant in the bucket (latest revision) | the kernel orders the rows of one instant by value, the pass by the store's key: `first`/`last` could differ |
| **G2** | no null in a column the reader decodes | the kernel reads a null as NaN or refuses the row; the pass skips it |
| **G3** | every row of the bucket was received by the barrier of its label | the reader at the barrier would not have seen a later row; the level would include it (look-ahead) |
| **G4** | `⊕` on the machine's values is the fold the reader makes | a float sum is not associative: the level is asked with the kernel's numerics and folded in time order, and a sum read by the executor is added to `0.0` as its fold starts (L-6.1, step 3) |
| **G5** | for `max` and `min` read by the executor: no NaN and no negative zero (`ordered`) | `f64::max` drops a NaN and the pass's maximum keeps the order's; `-0.0 == 0.0` but the bits differ, so the value depends on where the fold starts |

| **G6** | each instrument's sessions are apart: a session opens before its label and no earlier than the label of the session before it | a bar of a session's bucket could be a bar of another session, or of none, for `session_of`; a universe that reads `session_of` would not be known to hold on in the bucket (L-9.3) |

G1, G2 and G5 are counted by the pass as *inexact rows* (`AggregateResponse.inexact_rows`); G3 is the pass's count of rows received after their label's barrier; G4 is by construction. `AggregateRequest.ordered` (protocol 1.5, E-221) asks G5. G6 is not of the bars: the kernel proves it on the sessions it is given when it is built (`Kernel::build`), and it guards one reading, L-9.3.

---

## 4. Which reads are level reads

**Proposition L-4.1 (a bucket read at its own label) [E, E-157].** A rule on calendar `C` whose aggregate is `f` over `bucket(C, T)` at the rule's own label `T` observes of `X` exactly `(X, C, f)(a, T)`, and it is evaluated only when the barrier of `T` was emitted. It is a level reader when `C` is the decision calendar.

**Proposition L-4.2 (a finer calendar that refines) [N, E-225].** Let `C ⪯ D`, `D` the decision calendar, `C` not the base. A rule on `C` of the shape of L-4.1 is a level reader of `(X, C, f)`.
*Proof.* The kernel evaluates only at decision barriers. At the barrier of `μ ∈ Λ_D` the labels of `C` at or before `μ` are closed, because `μ ∈ Λ_C` (refinement) and the labels of one instant are emitted base first, decision last (E-13). A rule on `C` is derived at labels of `C` at or before the bar being decided, so every bucket it reads is closed and it observes level rows only. ∎
The bind also checks the refinement on the bound labels, `schedule[D] ⊆ schedule[C]`, since a session calendar or a holiday can break what the periods promise. A calendar that does not refine the decision calendar (`m20` under `m30`) has buckets a decision bar falls inside: its view reads an open bucket and stays on rows (`level_runs.rs`, `a_view_on_a_calendar_a_decision_bar_can_fall_inside_is_read_from_the_minutes`).

**Proposition L-4.3 (the executor's bar) [N, E-222].** The simulator reads a bar relation through five accessors at decision bars only, each a fold of the decision bucket's rows: price is `last`, volume `sum`, open `first`, high `max`, low `min`. Each accessor is a level reader of that level on the decision calendar. The open, high and low are read only when an order fills inside the bar (`moo`, `moo_moc`, `limit`, `stop`) or a contract settles; `Executor::reads_bars` names the relations so read, `reads_stores` those read by name, which are rows readers. A read of a level at an instant that is no decision bar halts the run (`Kernel::off_level_read`) rather than answer from a level that has no row there.

Everything else is a rows reader: a base relation in a rule on the base, an as-of read of a base relation, a product of two relations outside a delivered window, a relation the executor reads by name, any read after the run that the caller declared (`Replay::read_after`).

**The clock decides the level, not the instants decided at.** A clock on the base calendar at an offset (`decide on base at session + 30min`, R8L's) has the base as its decision calendar: every base bar is a barrier at which orders work, stops trigger and the book is marked, and the rules at the base and the executor read base rows. Nothing of such a program is on levels, however few bars it decides at, and this document changes nothing for it (its analysis names no level and its rewrite log has no R7 to R9). Reading its decision instants as a calendar of their own would coarsen it, and would change what the run does between them (which bars exist for a fill or a stop): a change of meaning, not an optimisation, and so not made here.

---

## 5. The kernel

**L-5 [D].** The kernel holds one store a level, `level.<relation>.<function>`, keyed (instrument, label); a rule's delivered literal and an accessor that ask the same request share one store. Where a store exists the accessor reads its row; where none does it folds the rows as before.

**L-5.2 (dropping) [N, E-158, E-220].** A stored relation whose demand is `Levels(S)` is left out: the fold keeps no row of it and the stream does not carry it (L-7.1). `Kernel::unread_after_delivery` decides this from the literals actually delivered and the levels actually bound, so a guard that failed at bind puts its relation back on rows. The warm-up of derived relations skips a rule that reads a relation so left (E-222).

---

## 6. Invariance

**Theorem L-6.1 [N].** Let `P` be a program, `R` its run on rows and `R'` its run on levels over the same bound versions and clock. Then `R` and `R'` produce the same events, fills, book rows, report and late records, bit for bit.

*Proof.* (1) *Same reads.* By L-4.1 to L-4.3 every read `R` makes of a relation on levels is the value `f(X_a | b(λ))` of a closed bucket. By G1 and G2 the pass and the kernel decode the same rows in the same order; by G3 the rows the kernel holds at the barrier are the bucket's rows; so the level row is that value. (2) *Same bits.* The pass folds with the kernel's numerics in time order (G4). A `first`, `last`, `max` or `min` is one of the bucket's values: under G5 it is the same value wherever a fold starts. (3) *The executor's sum.* The accessor's fold starts at `0.0` and the pass's at the first value; `0.0 + v` equals the pass's sum for every bucket (they differ only when every value is `-0.0`, where `0.0 + (-0.0) = 0.0` is what the accessor's fold gives), so the accessor returns `0.0 + level`. (4) *Absence.* A bucket without a row has no level row, and the reader on rows folds nothing: both answer absent. (5) *Order of events.* By L-7.1 every event `R'` receives has the seq it has in `R`'s stream but for the level rows, which the late record subtracts; barriers are the same barriers. (6) Nothing else reads the relation (L-2.4), so the two states agree at every decision barrier by induction on the barriers. ∎

*Tests.* `level_runs.rs` (three-minute and nested programs, with and without holes, whole, cut at a horizon, under a bounded window: the run on levels against the run that keeps every row and the run with no pushdown), `session_level.rs` (daily programs on session bars and on their minutes, each instrument's own sessions), `fold.rs`, `retention.rs`, `eval_set.rs`, `mw14_parity.rs`.

**Corollary L-6.2 (cuts and windows) [N, E-224].** A run cut at a horizon or held in a bounded window reads levels: the cut is a decision barrier, which has a seq in both streams, and the answers of the labels at or before it are those the uncut run reads.

---

## 7. The data layer

**L-7.1 (counted relations) [N, E-220].** `StreamSpec.counted` names relations whose tuples take their places in the canonical order (D-5.3) and are not sent. Every event the stream sends has the seq it has in the stream that carries them, so a seq held by a late record, a checkpoint or a cut means the same event in both.

**L-7.2 (each instrument's own buckets) [N, E-221, E-223].** Under a session calendar an instrument's bucket is its own session, whatever the other instruments' labels. `AggregateRequest.own_buckets` asks the pass each entity's buckets, read from the labels the kernel puts under the run's namespace.

**L-7.3 (readiness) [D].** A level is an ordinary aggregate answer: a cache object keyed by the request and the versions it read, computed once and reused by every run that asks it, and carried by the stream as a relation. No new storage form is introduced. A precomputed ladder of coarser bars as a *source* of levels (so that the pass reads thirty-minute rows to make a daily level, by L-2.3a) is sound under the same guards plus a receipt condition on the ladder's rows; it is specified here and not built (section 13).

**L-7.4 (a count reads instants) [N, E-229].** The seq of an event the stream sends is one more than the number of events before it in the canonical order, and of a counted relation that number depends on nothing but the instants of its tuples (and, at a tie, the relation's place in the order). So the stream reads of a counted relation's partition its instants and no other column (`Store::partition_instants`). Of a published hot version an instant is the label plus the receipt residual, for every label an instrument's presence marks in the partition's span, each superseded row at its own receipt, under the stream's cuts by receipt, sequence and instrument: the receipt lane is decoded, no value lane is, and no row is made. A hot version that holds appended rows, and a Parquet version, give the instants of their rows as before.

*Invariance.* The instants returned are, as a multiset, those of the instant column of the rows `read_partition_rows` gives the same filter: a hot row's receipt is its label plus its residual and a revision is a row at its own receipt (ST-9), and the cuts are the read's own conditions on the same numbers. `Counted::before` sorts them and counts, so it returns the same number at every key and L-7.1 stands as it was. *Test.* `column_reads.rs::the_instants_a_partition_is_counted_by_are_those_of_its_rows` (a published hot version with superseded rows, a hot version with appended rows, a Parquet version; five filters; the receipt and the time), and L-7.1's own test, which reads hot stores through this path.

**L-7.5 (the labels of the base are asked as times) [N, E-229].** Bind needs, of each relation read at its own bars, the set of its event times, which are the base calendar's labels, and no value. Of every instrument that was already the relation's `distinct` times (E-138). Of a few named instruments it was a read of every row of every such relation; it is now a scan with the instruments as its predicate that names the time column alone. The data layer answers it from the time and key columns of a Parquet version (E-138) and from the presence of a published hot version (`HotVersion::marked`: a row for each label an instrument's bitmap marks, a revised label once), no block decoded. A hot version with appended rows answers from its rows. Since E-231 the relations are asked together, each on a thread, and their answers put together in the relations' order; and where the clock is at an offset in the session (R8L) the scan of `close` names the instrument beside the time and its answer is also the clock's prints, the bars each instrument printed at, which were a second read of `close` whole, a series an instrument. The pairs are the pairs of that read (debug builds make both and compare).

*Invariance.* The column read is held equal to the row read, schema and batches (`column_reads.rs::a_scan_of_a_hot_relations_times_is_answered_from_its_presence_as_the_row_read`), and bind makes a set of the times.

**L-7.6 (a census of each bucket) [D], not built.** With L-7.4 a counted relation is still read twice the first time: once by the pass that folds its buckets and once, lane only, by the count. The pass already visits every row of a bucket; were it to keep, beside each bucket's value, the number of rows folded and their first and last instant, the stream could count a whole bucket from those three numbers whenever no key falls strictly inside the bucket's instants, and open the bucket's rows only when one does. A run whose answers are cached would then read no base row at all, and a first run would read each once. It is exact by the same argument as L-7.4 (the count of instants before a key outside `[first, last]` is zero or the bucket's count), for buckets every row of which the stream would count: a bucket that is inexact is sent as rows and is not in the census. It is not built: it adds a cached object per level, and what it saves depends on how often another relation's event falls inside a bucket, which is not yet measured on the stores.

**L-7.7 (a fact read for what holds is asked for its changes) [N, E-230].** The principle of section 1 is not the strategy's alone. `continuous` holds, at each bar of a root's series, the contract the series holds and its adjustment: on a minute store one row a minute a root, 1,627,201 for ES and 33,249,167 for the 26 roots, of a fact that changes at a roll, some seventy times a root in sixteen years. Bind read every row to build the table of which the simulator asks one thing, the entry that holds at a bar as a barrier has received it.

*Definition.* Let a root's rows be x_1 … x_n in bar order, x_k = (t_k, r_k, v_k), v the contract and the adjustment (a number by its bits). x_k *repeats* when k > 1, v_k = v_{k−1}, r_k ≥ r_{k−1} and t_k > t_{k−1}. A table's *changes* are a subsequence of it that leaves out only rows that repeat (`Roll::changes` leaves out all of them). For a bar t and a barrier's instant a, at(t, a) is the last x_k with t_k ≤ t and r_k ≤ a (`Roll::at`).

*Theorem L-7.7.* For every t and a: (i) the changes have an at(t, a) exactly when the whole has, and its v is the whole's; (ii) the changes' at(t, a) is at the bar t only where the whole's is, and there the entry before it in the changes has the v of the entry before it in the whole; where the whole's is at t and the changes' is not, the whole's entry and the one before it are of one contract. Hence the simulator's rolls (the entry at a barrier against the entry at the barrier before, and at a run's first barrier an entry at the bar itself against the one before it: K-5.4, E-116), the `contract` relation (K-2.4) and a root's scope (E-99) are those of the whole table.

*Proof.* Let x_m be the whole's at(t, a). If x_m is kept, every kept row after it with a bar ≤ t is a row of the whole received after a, so x_m is the changes' answer. If it is left out, let x_p be the last kept row before it: the rows p+1 … m are all left out, so all repeat, v_p = v_m and r_p ≤ r_m ≤ a, and x_p is the changes' answer. An answer of the changes is a row of the whole that (t, a) admits, so one exists when the other does: (i). For (ii): if x_m is left out it repeats, so t_p ≤ t_{m−1} < t_m ≤ t and v_{m−1} = v_m; if x_m is kept, the entry before it in the changes is the last kept row before m, whose v is v_{m−1} by the same chain. A walk of barriers compares the entries of two barriers by their contracts, which (i) gives. Each condition is needed: without r_k ≥ r_{k−1}, a barrier between the two receipts holds x_k in the whole and an older entry, or none, in the changes; without t_k > t_{k−1}, a first barrier at that bar measures x_k against x_{k−1} in the whole and against the row before both in the changes. ∎

*The data layer.* A `series`, a `scan` or a `catalog` may be asked for its changes (`QueryRequest.changes`, protocol 1.5). Of the rows it would answer, in their order, a row is left out when the row before it of the same instrument has the same value in every column but the time, the receipt and the sequence number (a missing value equal to a missing one), was received no later and is of an earlier time (`changes::of`). The comparison is on every column, so it is at least as fine as any reader's, and a row a reader skips (a contract it does not know) is skipped with the row it repeats. The row before is the reader's own predecessor because the rule is applied only to an answer in which each instrument's rows are in time order; an answer where they are not, and a relation whose facts are keyed by more than one instrument column, are given whole. `changes` is a leave and not a duty: the kernel applies `Roll::changes` to whatever it is answered, so a service that does not know the field answers every row and the run is the same.

*What it is not.* It is not a level: the answer holds at every instant and not at a calendar's labels, and there is no guard to fail. The data layer still reads the relation's rows once a query, from the groups it keeps resident when warm; a relation stored at its changes would need no read, which is the store's to decide.

---

## 8. The query layer

**L-8.1 [E].** The report calendar is applied by the kernel when it writes the run's book; the query layer resamples no market data.

**L-8.2 (a reader's demand is its request) [N].** Each read of the query layer asks the rows its statistic observes:

| Read | Was | Is | Why the numbers are the same |
| --- | --- | --- | --- |
| a feed statistic over a window | whole relation, filtered after | `Scan` with `t0`, `t1` (`Data::scan_span`), the filter kept | the scan's span bounds the event time; it is pushed only when that is the column the statistic keeps rows by, and the rows of `[t0, t1]` are the filter's |
| the count of a run's decisions | every row scanned | `CountRows` (`Data::count`) | the count of a scan's rows |
| a run's returns, trades, bars | the holdings read too | `Run::read_trading`, no holdings | only `book_metrics` and the options' metrics read them, through `Run::read` |
| the prices of a forward return | whole `close` | from the first feature's time (`inputs::prices_from`) | a forward return looks a price up at its row's time and `h` bars of the instrument later; no earlier row is read |

*Test.* `query_reads.rs`: each narrowed read against the whole read on every corpus program's stored market and run, to the bit.

---

## 9. Composition

**Proposition L-9.1 (an aggregate over a level's view) [N].** A rule that aggregates `g` over `rows[N]` or a bucket of the view `X@C` reads `N` level rows of `(X, C, f)`, not `N·k` rows of the base (`k` the base bars a bucket). The owner's example, five three-minute bars accumulated on a fifteen-minute clock, is so read: the three-minute levels are delivered (L-4.2), the accumulation folds five of them, and no minute row is carried (`level_runs.rs`, `five_three_minute_bars_accumulated_on_a_fifteen_minute_clock_are_read_as_three_minute_bars`). The rewrite log shows it as **R8**.

**Proposition L-9.2 (collapse to one coarser level) [N, specified, not built].** `sum` over `rows[N]` of `(X, C, sum)` at a label `μ` of `D`, with `C ⪯ D` and exactly `N` buckets of `C` in every bucket of `D`, equals `(X, D, sum)(a, μ)` when (a) every one of the `N` buckets holds a row of `a` (*whole-bucket density*: `rows[N]` counts rows, not buckets, so a missing bucket makes the window reach into the previous `D` bucket), and (b) `⊕` is exact on the values (integers, or decimals on one scale; a float sum regrouped is not the same bits, G4). Under (a) and (b) the read is the single level `(X, D, sum)` by L-2.3a. The gain over L-9.1 is `N` rows to one and is small beside L-9.1's `k`; the guard (a) is data-dependent per instrument and bucket, so the collapse needs the per-bucket fallback that section 10 builds for sessions. It is left specified.


**Definition L-9.3 (holding on).** A relation `U(a, t)` on the base calendar *holds on* in the buckets of a calendar `C` when, for every instrument `a`, every bucket `B` of `C` (the instrument's own, on a calendar each instrument has of its own) and every two bars `t ≤ t′` of `B`: `U(a, t) ⟹ U(a, t′)`.

**Proposition L-9.3 (a universe that holds on is read at a bucket's last bar) [N].** The checker writes the universe on a calendar `C` the decision calendar refines as a count (language-v2 7.1): `U@C(a, ℓ) ⟺ |{t ∈ W : U(a, t)}| > 0`, where `W = W(a, ℓ, τ)` is the set of base bars of the bucket labelled `ℓ` that the kernel holds at the instant `τ` at which the view is derived: the whole bucket once `ℓ` is closed, its bars so far inside an open one. If `U` holds on in the buckets of `C`, then

`U@C(a, ℓ) ⟺ W ≠ ∅ ∧ U(a, max W)`.

*Proof.* (⇐) `max W ∈ W`. (⇒) Take `t ∈ W` with `U(a, t)`. Then `t ≤ max W` and both are bars of the bucket, so `U(a, max W)` by L-9.3's definition. ∎ The statement is at every `τ`, so a view derived inside an open bucket, and kept by the memo as that derivation left it, is the same set in both forms.

**The guard of L-9.3 [D].** `analysis::levels::universe_holds_on` admits a universe every rule of which is a conjunction of (i) atoms of *constant tables* at the rule's bar: derived relations whose every rule is a fact with literals for all but the key (the instruments table), whose rows are therefore the same at every bar; (ii) `session_of(a, t, _)` of the rule's own instrument and bar, where `C` is the instruments' own sessions calendar; (iii) comparisons `t ≥ e` and `t > e` of the rule's bar with a table's variable, a literal or a parameter, and comparisons of those with one another. *Lemma.* Such a rule holds on. Fix the tables' rows, which do not depend on `t`. A comparison of kind (iii) true at `t` is true at every `t′ ≥ t`. Under G6 every bar of an instrument's session bucket `(open, ℓ]` is a bar of that session: the sessions before it end at or before `open`, so the first session whose label is at or after the bar is the bucket's own, and (ii) is true at every bar of `W`. A conjunction of conditions that hold on holds on, and so does a union of rules. No literal reads a stored relation or the book, so `U(a, t)` does not depend on when it is derived, and no literal is a partial operation, so neither form halts where the other does not. R8L's universe, `instruments(A, From), session_of(A, T, _), T >= From`, is the case; a universe that reads the bars or the listing (`listed`, `traded`) is not admitted, nor one bounded above (`T <= e`), nor one with `session_of` on a calendar that is not the instruments' own.

**What the kernel does [D].** In the view's rule the bucket window ranges over `max W` alone (`Kernel::window_times` under `CompiledRule::last_bar`, the one function through which every evaluator reaches a bucket's bars): the count is one or the instance is excluded, and the head does not carry it. The rule is flagged when the kernel is built, from the guard above and, where a rule of the universe reads `session_of`, G6 on the kernel's sessions; otherwise it is evaluated as written. `ExecConfig::last_bar` (off under `--no-pushdown`) keeps every such rule as written, for the comparison. A session's run turns the pushdown off (E-69) and keeps this reading: it asks nothing of the data layer.

**What it changes that is not a result.** `universe` and the tables it reads are derived at the decision bars and at the buckets' last bars, no longer at every base bar of every bucket: the coverage report's counts of their derivations are smaller, and `abt explain` of the view's rule shows a count of one. The run's decisions, fills, book and outputs are those of the rule as written (L-9.3; `abt-tests/tests/universe_last_bar.rs`, and R8L on real history, section 12).

---

## 10. A live session

A live run and the replay of its recording evaluated every aggregate from rows (E-69), because a pushed answer is the bucket's end's, not the barrier's instant's. Levels made *at the barrier* do not have that defect.

**L-10.1 (protocol) [D, E-226].** A session's run names in its stream's spec the levels it reads (`StreamSpec.levels`, one `LiveLevel { request, into }` a level of the decision calendar) and the relations they cover (`StreamSpec.covers`, `LiveCover { relation, calendar, rows }`, the relation also in `counted`). At each barrier of the decision calendar, under the session's lock, the data layer runs each request over the bucket's rows accepted so far, with the pass's own code, and puts one row an instrument in `into`, received at the barrier's instant; the stream carries it before the barrier. The relations are per run and under the session's source, as the recorded clock is (A-D56), so a replay of the recording reads them as ordinary relations.

**L-10.3 (exceptions) [N].** Live, a guard cannot be proved in advance; each is met where it fails, bucket by bucket.
- *G1, G2, G5 fail for an instrument's bucket* (the pass counts an inexact row, or the function fails): no level of that relation gets a row for that instrument and bucket, and the bucket's rows are put in the cover's `rows` relation, received at the barrier. The kernel keeps them as the relation's own. A delivered literal reads its level's row and solves its window over the rows it holds; the two never hold one bucket, so each instrument is answered once. An accessor that finds no level row folds the rows.
- *A label of the bucket is still open.* A run on rows reads a bucket at the labels of the base calendar its stream has closed (a window walks the calendar's domain, K-4.2), whatever rows it holds beyond them, and the accessors read every row held. Where the decision barrier of a label is emitted before the base barrier of one of the bucket's own labels (the decision calendar's grace is the shorter, and the loop woke in time), no single row is both reads: every instrument's bucket is carried as its rows, as above, and a row of it accepted later with them. With equal graces (the default) the two barriers are due at one instant and are one cycle, the base's first.
- *G3 fails* (a row accepted after its bucket's barrier): the stream sends the row itself where it stands in the order, as the stream on rows does, so the late record's seq is the same (K-4.4). The kernel logs it and invalidates from its bar, and does not keep it. The data layer makes the bucket's levels again and puts the revised rows, which replace the earlier ones; if the bucket is no longer exact it puts a row without a value in each level (the kernel then ignores the level's row there) and the bucket's rows in `rows`.

**Theorem L-10.2 [N].** For a session `S`, the live run on levels, the replay of its recording on levels and the replay of its recording on rows produce the same events, fills, bars and late records.
*Proof.* At a decision barrier at instant `at`, the run on rows holds the rows accepted by `at` and has closed the base labels whose barriers precede it. For an instrument and bucket closed at that barrier, either every label of the bucket is closed and the level row was made over exactly those rows by the pass with no inexact row, and equals the reader's fold by the argument of L-6.1 (G1, G2, G5 hold for that bucket, G3 by construction, G4 as before); or the kernel holds the bucket's rows, as the run on rows does, and reads them with the same code. A late row leaves both runs with the same log entry (same event, same seq less the rows only the level stream carries) and the same invalidation; afterwards the level store holds the fold over the bucket with the row, as the store on rows does. A covered relation has no other reader (L-5.2 with the further condition that no delivered window reads it beside the relation it aggregates), so the states agree at every decision barrier. The replay on levels reads the relations the live stream put, in the canonical order, which is the order the live stream emitted them in. ∎

**L-10.4 (the coarse clock) [D].** With levels the kernel acts only at decision barriers, and nothing but barriers would be sent between them. The live loop therefore sleeps to the due instants of the decision calendar; the barriers of the other calendars due by then are emitted in the same cycle, in due order, at the cycle's instant. One wake a decision bar replaces one a base bar. Barriers due at one instant are emitted in one cycle in every case (one put of the clock, one pass), where each was a cycle of its own.

**L-10.5 (cost) [D].** A cycle's events are those with instant in `(at_prev, at]`: every earlier one was sent, and the session's lock keeps a later row from being stamped earlier (a cycle's instant is past the cycle before's, so its barriers follow that cycle's). The work of a cycle is the rows accepted since the last and the buckets it closes: a relation the session accepted nothing of is not read, a late row is looked for in the event times of the batches accepted since, and each level is one read of its bucket. At the decision instant the kernel receives one level row an instrument and level, whatever the bucket's width.

What a cycle still does in the order of the session so far, as built: the recorded clock and each relation a cycle puts to are Parquet relations whose partition a put rewrites, and every put saves the registry and adds a version record (a property of the store, `Store::put`); the stream reads the recorded clock whole at each open. A cycle holds the session's lock through its level reads and its puts, so the recorder waits for it. The first is the next cost to remove (a hot, appended form for the clock and the level relations); neither changes what is sent.

Not on levels in a session: a calendar finer than the decision calendar (L-4.2 holds, but two calendars' buckets of one relation would need the fallback of one to withdraw the other), a product, each instrument's own sessions, a pushed answer read as a table. A run under the broker's executor reads rows too: it declares every stored relation read (the default of `Executor::reads_stores`), so none is covered until that executor names the bars it reads through the accessors alone, as the simulator does.

---

## 11. What the compiler says

**A012 [D].** `analysis::levels` reports, for each stored relation asked finer than the decision calendar: a *warning* that it is read only on the decision calendar, naming each level and stating that the stream carries no base row of it; or a *note* naming the first rows reader and why it keeps the relation on rows. It is the static form of L-2.4; the bind may still put a level back on rows (section 3).
The warning is in the analysed stage (`abt ir --stage analysed`), among the verifier's tier-1 obligations, and on the error stream where `abt run` starts, after the checker's warnings; a run whose own options keep the rows says nothing of levels there (`--no-pushdown`, `--ledger`, `--tables`, a replay of a recording, a broker's executor). A level the bind puts back on rows is in the run's warnings (`pushdown`).

**The coverage report [D].** A relation the run read through its levels alone has no tuple in the kernel: the stream counted them. The run's coverage entry carries `on_levels`, and the report says `read through its levels: the stream counts its tuples and carries none` where it would say `EMPTY: no tuple at all`, which is true of the kernel and false of the data (`cli_options.rs`, `a_run_names_the_levels_it_reads_in_place_of_the_base_rows`).

**R7 to R10 [D].** The rewritten stage's log (`RewriteLog`) records the optimisation as rewrites, each with its law:
- **R7** a reader of a closed bucket becomes a read of its level's row (law L-6.1), one entry a reader, measured in readers of base rows;
- **R8** an aggregate over a level's view reads the level's rows (law L-9.1);
- **R9** the stream counts the relation and carries its levels (law L-7.1), one entry a relation;
- **R10** the universe's view on a coarser calendar ranges over the bucket's last bar (law L-9.3), one entry a view.

**A013 [D].** For each view of the universe that L-9.3's guard admits the analysis warns that the view is read at the last bar of each bucket and why the results are the same, and, where a rule of the universe reads `session_of`, that a run whose sessions overlap reads every bar (G6). It stands with A012: in the analysed stage (under `the universe on coarser calendars`), among the verifier's tier-1 obligations as proved, and on the error stream where `abt run` starts unless the run is asked `--no-pushdown`.

---

## 12. Estimates

Let `k` be the base bars a decision bucket, `ℓ` the levels read of a relation, `E` instruments, `B` decision bars.

| Quantity | On rows | On levels | Factor |
| --- | --- | --- | --- |
| tuples of the relation in the stream and decoded | `k·E·B` | `ℓ·E·B` | `k/ℓ` |
| rows the kernel stores of it | `k·E·B` (less the window's trim) | `ℓ·E·B` | `k/ℓ` |
| a bucket read by a rule or an accessor | a fold of `k` rows | one lookup | `k` |
| the pass, once a request and version set, then cached | none | `O(k·E·B)` | paid once, outside the fold |
| live: work at the decision instant | `k·E` inserts and the folds | `ℓ·E` inserts | `k/ℓ` |
| live: wakes a decision bar | `k + 1` | 1 | `k + 1` |

`k` is 3 for a three-minute strategy on minute bars, 30 for thirty minutes, about 390 for a daily equity strategy on minutes and about 1,380 for a daily strategy on a 23-hour future; `ℓ` is 1 to 5. The corpus's own programs: `resampled_momentum` leaves `close` and `volume` out, MW14 leaves `volume` out (its `close` has a rows reader). The pipeline's committed templates that ask minute bars and decide on sessions (`tmpl_donchian_moo`, `tmpl_roots_moo`) leave all five bar relations out: their views are levels on `session` and their fills read the session's open, high, low and volume; `tmpl_daily_moo` and R8L decide on their base and have no level (section 4). The fixtures' counts are in the tests of section 6 (a three-minute run receives no minute of any bar).

**Measured on real history.** On `absolute-pipeline` (8 CPUs, 62 GB), 2026-12-11, one cold run each, each engine on its own copy of the store behind its own data service: *before* is the engine that serves the team (slot `f733e45ccd1a`), *after* this change built in release over the same commit. Another session's gate ran on the machine during the futures runs, so their seconds are indicative; tuples, memory and results do not depend on it. The futures store is the R8L book's (26 roots of minute bars, 3,476 contracts, from 2010-06-07).

| Program | Quantity | Before | After |
| --- | --- | --- | --- |
| `tmpl_roots_moo` (ES; asked `@1m`, decides on `session`; 4,234 session bars to 2026-11-26) | tuples the kernel received | 8,157,175 | 38,106 |
| | kernel peak memory | 1,410.9 MB | 398.1 MB |
| | run | 15.2 s | 11.7 s |
| | returns | SHA-256 `910bce43a98c0912`, 252 lines | the same bytes |
| `tmpl_donchian_moo` (every root; asked `@1m`, decides on `session`) | wall, its halted window attempt included | 149.5 s | 50.5 s |
| | process peak memory | 8.31 GB | 4.90 GB |
| | result | halted by its own risk policy at 2021-04-28, equity −798,006.17 | the same halt, the same equity |
| R8L (decides on its base: no level, section 4) | run | 454.3 s | 376.8 s |
| | of which warm-up | 78.3 s | 3.1 s |
| | window solves / delivered answers | 408,896 / 12,843 | 338,072 / 83,667 |
| | tuples the kernel received | 166,547,251 | 166,547,251 |
| | kernel peak memory | 8,127 MB | 8,093 MB |
| | returns | SHA-256 `2743ef6d6cbb43e6`, 343 lines; 16,353 decisions, 32,706 fills | the same bytes, decisions and fills |
| MW14 (decides weekly on daily bars: `volume` left out, `close` keeps a rows reader) | tuples the kernel received | 64,839,541 | 48,554,623 |
| | kernel peak memory | 11,017 MB | 10,218 MB |
| | run | 122.4 s | 120.3 s |
| | returns | SHA-256 `a30d65a514fed605`, the same run id | the same bytes |

MW14 was run with its whole history kept (`--history all`): the benchmark's window run halts on both engines on the lake of 2026-12-09 (`clenow` read at 1990-03-02, behind the window the run keeps), which is reported to the engine's flaw review. Its time is its rules' (71 of the 120 seconds are window solves at the decision bars), which a level does not touch: a quarter of its tuples go and the seconds stay.

The ES template is the case of section 1: the stream carries a row a contract, session and level in place of every minute, 214 times fewer tuples. The whole-universe template halts on its own risk policy on both engines, so it has no run report and no tuple count; what is measured of it is the time and memory to the same halt. R8L keeps every base row, because its rules and its fills read the base; its gain is the session views over each root's own sessions, which the data layer now answers (E-221, E-223): 70,824 window solves became delivered answers, and the warm-up no longer solves them.

**Where the remaining time was.** The ES template's tuples fell 214 times and its time by a quarter. The phases of the same runs (`ABT_TIMING_RELS=1`, whole history, in seconds; the second run of each engine is on the same served store, the data layer's answers cached; a staging and a gate ran beside them):

| Phase | Before, first run | After, first run | Before, answers cached | After, answers cached |
| --- | --- | --- | --- | --- |
| whole run | 15.6 | 12.8 | 11.8 | 7.6 |
| bind | 4.6 | 6.0 | 2.6 | 3.2 |
| the data layer computing its answers | 0.7 | 1.6 | 0.0 | 0.0 |
| the kernel decoding and storing tuples | 4.1 | 0.19 | 4.5 | 0.18 |
| the kernel waiting on the stream | 3.5 | 3.0 | 1.5 | 1.2 |
| the rest (spec, open, write, decide, report) | 2.7 | 2.0 | 3.2 | 3.0 |

Handling tuples was a quarter of the run and fell 22 times. What was left was not the kernel's. Bind read every row of the five bar relations (1,627,201 rows each, 0.33 s each) to make the set of their times; and the stream read every row of them again, a day's partition at a time (some 21,000 row reads), to count the tuples it no longer sends. The bars are held hot, each instrument's values contiguous in blocks of 1,024 ticks, but every read of them made rows: lanes decoded, rows gathered and put in time order across instruments, an Arrow batch built, and for bind the batch sent over the socket and decoded again, about five million rows a second end to end. L-7.4 and L-7.5 take the rows out of both reads.

**After L-7.4 and L-7.5.** The same template on three engines, one after the other: the engine that serves, the level build before E-229, and with it (binary `893a8a82761b`). Seconds; the second run of each is on the same served store. Returns are the same bytes in all six runs (`910bce43a98c0912`).

| | Serving engine | Levels, before E-229 | Levels, with E-229 |
| --- | --- | --- | --- |
| first run | 15.2 | 10.6 | 7.8 |
| second run, answers cached | 9.7 | 6.0 | 4.2 |
| bind, second run | 2.61 | 2.42 | 1.32 |
| of it, the data layer's answers | 1.90 | 1.74 | 0.93 |
| the times of one bar relation (1,627,201) | 0.28, its rows | 0.25, its rows | 0.08, its presence |
| the kernel waiting on the stream, second run | 0.97 | 1.15 | 0.55 |
| the data service's CPU over both runs | 18.7 | 14.6 | 12.3 |
| the kernel's peak memory | 1,411 MB | 376 MB | 356 MB |

The 26-root template (`tmpl_donchian_moo`, which its own risk policy halts at 2021-04-28 on every engine, at the same bar): first run 2:38, 0:41 and 0:36; second run 2:16, 0:23 and 0:20; the kernel's peak 8.3, 4.8 and 4.8 GB. These seconds were taken while another session's gate ran on the machine (load 3 to 7 on its 8 CPUs), the three engines one after the other under it: the ratios stand and the seconds are an upper bound.

What was left of the second run was no longer the bars' rows. For ES: the root's roll table read whole (`continuous`, 1,627,201 rows, 0.38 s), the run's clock put into the store (every base label, 0.86 s), the stream opened (0.36 s), the stream's 1.6 million base barriers and their count (1.1 s), and the results written (0.47 s). For the 26 roots the roll table was the largest single thing in the run: 33,249,167 rows, 5.9 of the 19.7 seconds in the data layer's answer alone and most of the kernel's 4.8 GB, for a fact that changes at a roll. That is L-7.7.

**After L-7.7.** The serving engine, the build with E-229 and the build with E-230 (binary `63c92009e64d`), each on its own copy of the store, a first run and a second, on the machine with nothing else running (load about 2). Seconds unless marked.

| | Serving engine | With E-229 | With E-230 |
| --- | --- | --- | --- |
| ES template, first run | 11.9 | 6.3 | 5.9 |
| second run, answers cached | 9.0 | 3.6 | 3.3 |
| its roll table, second run | 1,627,201 rows, 0.37 | 1,627,201 rows, 0.35 | 67 rows, 0.21 |
| bind, second run | 2.61 | 1.21 | 0.91 |
| the kernel's peak memory | 1,411 MB | 357 MB | 245 MB |
| 26 roots, first run (wall) | 2:16 | 0:35 | 0:27 |
| second run (wall) | 2:04 | 0:19 | 0:12 |
| its roll table, second run | 33,249,167 rows, 5.6 | 33,249,167 rows, 5.8 | 2,417 rows, 2.2 |
| the kernel's peak memory | 8.3 GB | 4.8 GB | 0.65 GB |
| the data service's CPU, both runs | 98.9 | 72.8 | 67.3 |

The ES template's returns are the same bytes on the three engines and in both runs (`910bce43a98c0912`); the 26-root template is halted by its own risk policy at the same bar (2021-04-28) with the same equity on all three. From the serving engine to this one a second run of the ES template takes 2.7 times less time and 5.8 times less memory, and of the 26 roots 10.5 times less time and 12.8 times less memory.

Of the ES template's second run (3.3 s) there remain: the stream (1.08, of it 0.54 waiting on the data layer), bind (0.91: the five relations' times 0.40, the roll table's changes 0.21, the sessions 0.10), the clock put (0.83), the stream opened (0.34), the decisions (0.17). The data layer reads and compares the roll table's rows at each run (2.2 s for the 26 roots): the answer is not kept as a cache object as an aggregate's is (D-3.5), which would make a second run's a lookup.

What remains grows with the base calendar's labels and not with the decision calendar's: the clock the run puts and the base barriers it receives and counts are the base calendar itself, which the run still binds bar by bar. Binding the base at the coarse level (section 13) is what would remove them; L-7.6 would remove the count's read.

**R8L on the build with E-230.** Its returns are the serving engine's bytes (`2743ef6d6cbb43e6`, 343 lines): the 26 roots' roll tables, read at their changes, give the simulator the rolls the whole tables gave it (Theorem L-7.7 on real history). On the machine with nothing else running its run takes 379.1 s (454.3 s on the serving engine, 376.8 s on this branch before E-229: the two reads' changes leave its time where it was) and the kernel's peak is 5,992 MB (8,127 MB on the serving engine): the roll tables are no longer held whole. The book has no level (section 4) and its 166,547,251 tuples are those of the serving engine's run.

**Where the time is after this change.** Each book's kernel sampled with `perf` (`cpu-clock` at 499 Hz, frame-pointer stacks, the build of `scripts/build-profiling.sh`) on the same machine and day: R8L on the build with E-230 (372 s under the sampler, 174,479 samples), MW14 on this branch before E-229 (129 s, 56,750 samples, the same returns bytes; its rules and executor are the same code in both). The shares are of the kernel's CPU. The data service's process was not sampled (the sampler did not follow its threads); the kernel is 94% of R8L's CPU.

R8L (phases of the sampled run: bind 38.0 s; stream 314.0 s, of it `observe` 112.0, trim 49.3, unattributed 45.2, fill 25.1, insert 22.7, invariants 18.0, decide 15.8, decode 9.9; write 8.9). Receiving, decoding and inserting its tuples is a tenth of the run, and deciding at its 18,970 decision barriers a twentieth. The cost is what is computed again at each of the 2,484,733 base barriers and has one answer a session:

| Where | Share | What is computed |
| --- | --- | --- |
| The universe on the session calendar | 31.9% | `universe@session(A, S)` is generated as the count of the base bars of S's bucket at which `universe(A, .)` holds (language-v2 7.1): `universe` is derived at every minute of every session (2,484,727 derivations, 34 s) and with it `instruments`, a relation with no time key, each time (24.6 s). The time is under `observe` because the observation of `m_median` is the first to demand it in a session; a decision would demand it otherwise |
| The executor's retention floor | 12.1% | `SimExecutor::retention_floor` walks back over the executor's bars of the last `max(adv, vol) + 2` days at every barrier; its answer moves once a day |
| The trim's cutoff | 14.2% | `Kernel::trim_stores` walks each rows window's labels back for each instrument at every barrier (`rows_back_from`, 8.9%); `Kernel::evict_memo` keeps the same walk once a label of the window's calendar (E-184), the trim does not |
| The marks, the inserts, the invariants, the decisions | 5.7%, 5.7%, 4.6%, 4.6% | |

Bind (38 s) asks the base calendar's labels once for each relation read at its own bars (five answers of 33,249,167 instants, 3.3 s each, the same bars') and the clock's prints once more a root (26 reads of `close`): 199.6 million rows for 2,484,733 labels.

MW14 (phases: the preconditions 17.8 s beside the push-down 13.3; stream 108.2, of it decide 76.1, fill 15.5, insert 7.4, decode 4.3). Its time is its rules', as section 12 says above, and inside them:

| Where | Share | What is computed |
| --- | --- | --- |
| The rows windows of `clenow`, `ma` and `eligible` | 38.8% | 280,037 walks back over 15,767,835 bars to make a window anew, each bar's anchor read by a binary search of the bar's memoised universe (`anchor_holds`, 14.9%), and the window's conjunction solved at each bar (`rows_solve_bar`, 17.5%). The aggregates' arithmetic (`abt_agg`) is under 4% |
| The book's valuation | 12.0% | `SimExecutor::nav` prices each position by its own call of the derived price relation |
| The other rules of a decision | about 21% | |
| An entity's tuples found in a bar's result, across the rows above | about 27% | `anchor_holds` 12.5%, the narrowing of `Kernel::call` 6.2%, `Value`'s comparisons 7.9% |

None of these is a level: they are what the kernel does at a bar, not which rows reach it. R8L's three were built next (E-231); MW14's are listed in section 13 and not built.

**R8L after E-231.** The same run on the same machine and day, the machine quiet, one change after another; the returns are the same bytes in every run (`2743ef6d6cbb43e6`, 343 lines), and the tuples, the decisions and the fills the same counts.

| | run, s | bind | stream | of it: the view (`observe`) | trim | unattributed | kernel peak, MB |
| --- | --- | --- | --- | --- | --- | --- | --- |
| the serving engine | 454.3 | | | | | | 8,127 |
| with E-230 | 379.1 | 38.1 | 321.0 | 111.7 | 57.9 | 44.7 | 5,992 |
| the trim's walk and the retention floor kept | 264.1 | 35.1 | 209.9 | 98.3 | 14.3 | 2.3 | 5,993 |
| the universe's view at each session's last bar (L-9.3) | 168.6 | 34.5 | 115.9 | 16.8 | 11.2 | 2.2 | 5,127 |
| the relations' times asked together, the prints from `close`'s answer (L-7.5) | 154.9 | 17.5 | 118.0 | 16.9 | 11.2 | 2.2 | 4,779 |
| no observation read at a bar no clock strikes at (E-237), against the row above in the same quiet hour | 147.3 against 152.0 | 14.6 against 14.2 | 114.4 against 119.6 | 15.8 against 17.3 | 10.9 against 11.4 | 2.2 against 2.3 | 4,780 against 4,776 |

From the serving engine to this build R8L takes 2.9 times less time and 1.7 times less memory, with the same returns. The memo holds 37,688 results at the end where it held 413,316. Bind's five answers are in the kernel at once, so its peak before the first barrier is 3,566 MB where it was 2,055 MB; the run's peak is later and lower than before.

What is left of R8L (154.9 s) is bind 17.5 (the five relations' 33 million instants each, asked together), the push-down 8.6, the write 8.1, and the stream 118.0: the marks and fills at each bar 21.4, the inserts 18.9, the observation 16.9, the invariants 15.1, the decisions 12.7, the trim 11.2, decoding 9.8. All but the decisions are done at each of the 2,484,733 base barriers of a run that decides at 18,970 of them: they are what a run that decides on its base does between its decisions, the ruling of section 4.


---

## 13. Status

| Item | State |
| --- | --- |
| Counted relations, `ordered`, own buckets, cuts with delivery (data layer, wire 1.5) | built, tested |
| Level stores, executor roles, dropping, finer calendars delivered (kernel) | built, tested |
| A012 and A013, R7 to R10, the level facts in the analysed stage | built, tested |
| Narrowed reads of the query layer (L-8.2) | built, tested |
| A counted relation read by its instants; the base's labels asked as times (L-7.4, L-7.5) | built, tested |
| A root's contracts asked for their changes, the table kept at them (L-7.7; wire 1.5 `QueryRequest.changes`) | built, tested |
| A census of each bucket kept by the pass, so that a counted relation is read once (L-7.6) | specified |
| The changes of a relation kept as a cache object, so that a second run's are a lookup (L-7.7) | specified |
| Session levels, exceptions, the coarse live clock (section 10) | built, tested: the simulated executor's live run and the replays of its recording; a broker's run stays on rows |
| Collapse to one coarser level (L-9.2) | specified |
| A ladder of stored coarser bars as a source of levels (L-7.3) | specified |
| A clock on the base at an offset (R8L) read as a calendar of its decision instants | not built: a change of what the run does between decisions, for the owner to rule on (section 4) |
| Binding the program's base at the coarse level when every relation is on levels | specified: equivalent to the above for the stream; it would also drop the base calendar's barriers, which needs each read of the base domain (`domains[Cal::Base]`, some twenty sites) shown unreachable |
| The universe on a coarser calendar read at each bucket's last bar where it holds on (L-9.3, G6; A013, R10; E-231) | built, tested: found by the profile (section 12), a third of R8L's kernel |
| A relation with no time key derived once a run | not built: after L-9.3 the instruments table is derived at the decision bars and the buckets' last bars, not at every base bar |
| The trim's walk back and the executor's retention floor kept between the bars that move them (E-231) | built, tested: found by the profile, a quarter of R8L's kernel |
| The relations' instants asked together at bind, and the clock's prints from the answer for `close` (L-7.5, E-231) | built, tested: found by the profile. The instants are still asked of each relation: that two relations are columns of one bar is not something the data layer states |
| A rows window's anchors, a call's narrowing and the book's valuation read through an index by entity | found by the profile: MW14; not built |
| Real-history measurements before and after (MW14, R8L, the futures templates) and the two books' profiles | run on the pipeline machine, 2026-12-11 (section 12) |
