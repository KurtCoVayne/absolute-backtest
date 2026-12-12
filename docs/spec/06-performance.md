# 06 · Performance engineering: algorithms and data structures per layer

Oct 12, 2026 · what each layer is built from, why, and how the separated system reaches the targets of A-7.3. Tags and cross-references as in `00-architecture.md`. Complexity bounds use `n` rows, `E` entities, `w` window length, `k` rows returned, `B` bars, `R` rules, `P` threads.

---

## 1. The principle

Separation is paid for exactly once, at the boundary, and the boundary is designed so that the payment is zero on the hot path: tables cross it as Arrow buffers without copying (in-process) or as one sequential IPC write (sockets); control crosses it as zero-copy FlatBuffers; nothing crosses it per tuple or per rule. Everything else is the ordinary discipline of fast code: columnar layouts, dense integer ids, sorted-merge joins, incremental window states, no allocation per instance, work off the critical path, and a fixed order wherever a reduction touches floating point. Each layer is then optimised for its own access pattern, which is the gain the split buys: the store is a scan engine, the kernel is a column engine over a sliding window, the query layer is an embarrassingly parallel reader of immutable tables.

---

## 2. The data layer

### 2.1 Structures

**Amended by `07-storage.md`.** For Norgate and Databento, the rows *Partitions*, *Resident cache*, *Compaction*, *Late rows* and *Snapshot reads* below are superseded by ST-4 to ST-8: instrument-contiguous lane-interleaved tick blocks, all hot and memory-mapped, with precomputed summaries, ladder, presence and wavelets; tails appended in place and visible by sequence number; revisions by copy-on-write. The aggregate pass of 2.2 then runs over each instrument's contiguous run of decoded blocks (thread `p` owns a range of instruments, so steps 1, 2 and 4 hold with no binary search), and a random window is answered from cumulative summaries (ST-5.1). The rows below remain the design for other sources and for `put`s.

| Component | Structure | Operation and bound | Why this one |
| --- | --- | --- | --- |
| Log (D-3.1) | append-only Arrow IPC stream file per (relation, stream); group commit of ≤ 4,096 rows or 10 ms live; one `write` and one `fdatasync` per group (fsync policy: every group live, every 64 MiB in historical ingest); footer index (seq → byte offset) every 4,096 rows | append O(1) amortised; seek to `seq` O(log n) then sequential | the log is the stream: replay is a sequential read at disk bandwidth with no merge |
| Hot tail (D-3.1) | per relation a ring of immutable Arrow batches held by `Arc`; index `t → (batch, start, len)` as a `BTreeMap<i64, SmallVec>` (arrivals are nearly time-ordered, late rows are rare inserts); index `(entity, t) → (batch, row)` as a Swiss table (`hashbrown`, `FxHash` on the packed 128-bit key) | lookup O(log n) / O(1); append amortised O(1); readers never block the writer | an `Arc` per batch and an atomic high-water `seq` give snapshot reads without locks: a reader clones the batch list at its `seq` and filters; batches are dropped only after compaction and when no reader holds them |
| Partitions (D-3.1) | Parquet, row groups of 65,536 rows sorted (`t`, `entity`, `r`), `zstd` 3, byte-stream-split for `f64`, dictionary + delta for ids and times; per row group zone maps (min/max per column); a **CSR entity offset index** per file (sorted entity ids + prefix offsets + `u32` row offsets, 4 B per row) in a sidecar `.idx`, memory-mapped | cross-section at `t`: binary search on the `t` column's zone maps then one contiguous slice, O(log n + k); series per entity: binary search in the sorted ids, O(log E), then a gather of `k` offsets | one physical order serves the three consumers (stream, cross-section, aggregate pass); per-entity reads are gathers, which `arrow::compute::take` does with SIMD |
| Resident cache (D-3.2) | decoded Arrow arrays per row group in an LRU (`clock` second-chance over a slab) under the resident budget; Parquet pages decoded lazily on first touch at 1–2 GB/s per core | hit O(1); miss = one row group decode | Parquet is not zero-copy; the hot history (the last 5 years @1m) stays decoded, the rest is paid on touch |
| Compaction (D-3.3) | take the tail's closed buckets, `sort_unstable_by_key` on the packed (`t`, `entity`, `r`) key (pdqsort: O(n) on presorted runs, O(n log n) worst), write the bucket's partition, build its CSR index, advance `S` | O(n log n) worst, O(n) typical | the tail is already nearly sorted; a radix sort gains nothing measurable here |
| Late rows (D-3.3) | delta partitions per bucket, merged on read by a 2-way merge on (`t`, `entity`, `r`), folded at the next full compaction | read O(k + d), `d` delta rows | a late row never rewrites a sealed file |
| Registry (D-2.4) | ids in `hashbrown` maps keyed by `u64`; vendor keys interned to `u32` labels; `(vendor, key) → sorted Vec<(from, to, id)>` with binary search on `t`; the label dictionary as an append-only `Vec<String>` plus a hash map | resolve (vendor, key, t) in O(log m) | identity attribution is on the ingest path for every row |
| Stream merge (D-5.3) | k-way merge with a `BinaryHeap` over per-relation cursors keyed by (`r`, relation id, identity); the calendar labels are one more cursor; batches assembled by Arrow builders and flushed at every barrier | O(n log k), `k` relations (≤ 20) | replay of a recorded stream is a sequential read with no merge; the merge runs only when a spec combines versions |
| Live path (D-5.4) | feed decoder thread → bounded MPSC ring (`crossbeam` `ArrayQueue`) → writer thread (group commit, `seq` assignment, log append, `Arc` publish of the tail batch) → per-subscriber bounded channels; barrier timer thread with a `BinaryHeap` of upcoming labels per calendar and the grace | per event O(1); barrier emission O(log calendars) | one writer, no locks on the path; the write-ahead order is the canonical order |
| Snapshot reads (D-3.3) | partitions carry a `seq` column; the tail filters by `seq ≤ N` on the batch's `seq` array with `arrow::compute::filter` | O(k) | exactness without MVCC bookkeeping |
| Predicates (D-4.1) | zone-map pruning per row group, then vectorised comparison kernels producing a boolean mask, then `filter` | O(n_touched) with SIMD | the predicate algebra has no joins by design, so every form is a scan with a mask |
| Content-addressed cache (D-3.5) | key = BLAKE3 of the canonical request; index as a relation (`cache.index`) loaded into a hash map at start; LRU by last-touch `seq`; pinned set as a bitmap over cache ids | hit O(1) | bar views and pushdown aggregates are computed once per version and shared by every run on it |
| Resolver (D-7.4) | offers sorted by span start; per need a DP over sorted endpoints (weighted interval cover) | O(m log m) per need | a handful of offers per need; exactness over cleverness |

### 2.2 The aggregate pass (D-6.4)

The pass is the one algorithm the data layer must get right, since it replaces the kernel's window re-solves.

1. **Dense slots.** The pass assigns each entity a dense `u32` slot in sorted-id order, so per-entity state is a `Vec<WindowState>` indexed by slot, contiguous and cache-resident (4,240 names × a few hundred bytes).
2. **Time-major scan with per-thread entity ranges.** Rows arrive in (`t`, `entity`) order as decoded column chunks. With `P` threads, thread `p` owns the slot range `[pE/P, (p+1)E/P)`. Each `t`-block is contiguous and sorted by entity, so thread `p` finds its subrange by two binary searches per block (O(log E)) and touches only its rows: no partitioning copy, no per-thread rescan of the data. Total work O(n + B·P·log E), bandwidth-bound.
3. **Window states** from `abt-agg` (P-1.2): a two-stacks deque for `min`/`max` (O(1) amortised), Neumaier running sums for `sum`/`count`/`mean`, the shifted compensated sliding sums rebuilt exactly every `w` rows for the moments in `running` mode and the two-pass formulas over a ring of the window's rows in `two_pass` mode, and for `median`/`quantile` a Fenwick tree over the entity's coordinate-compressed values (the pass is over a sealed version, so the value domain is known before the pass: O(log w) insert, delete and k-th; the live incremental form uses the order-statistics tree of 3.2).
4. **Preallocated output.** The input scan counts rows; the output arrays (`entity`, `t`, `value`, `count`) are allocated once with that length and each thread writes its own rows in place, so the output is already in (`t`, `entity`) order with no merge.
5. **Bucket aggregates** are the same pass with the window state reset at each bucket boundary of the target calendar and one output row per (entity, bucket).

**Proposition 2.1 [N] (the pass is deterministic under parallelism).** The output of the pass does not depend on `P`. *Proof.* Each entity's state is updated by exactly one thread in `t` order, which is the canonical reduction order for that entity (A-4.7); outputs are written to positions fixed by the input order. ∎

---

## 3. The kernel

### 3.1 Structures

| Component | Structure | Operation and bound | Why this one |
| --- | --- | --- | --- |
| Entity slots | per run, an interning of entity ids to dense `u32` slots on first appearance (`hashbrown` map plus a `Vec<u64>` back-map) | O(1) | every per-entity structure in the kernel (positions, marks, window states, last values, bitmaps) becomes a `Vec` indexed by slot |
| Stored tables E[R] for primitives (K-7.1) | per relation a `VecDeque<Arc<Chunk>>` over the retention horizon, a `Chunk` = one bar: sorted slot ids (`Vec<u32>`) and one `Vec<f64>` (or label `Vec<u32>`) per value column; a `Vec<(t, chunk_idx)>` for bar lookup; a per-slot `last: Vec<(t, chunk, row)>` for `latest` | point (slot, `t`): O(log E) binary search in the bar's chunk; cross-section: the chunk; `latest`: O(1); insert: amortised O(1) into the open bar's builder | the stream delivers whole bars; `Arc` chunks make the checkpoint and the query snapshot pointer copies (copy-on-write per bar) |
| Derived blocks (the memo) | per derived relation, per bar, one `Block` in the same chunk layout, indexed by (relation id, bar index) in a `Vec<Vec<Option<Arc<Block>>>>`; parametric relations keyed by (relation id, params hash, bar) in a small hash map | memo hit O(1) array index | the present memo hashes a `Vec<Value>` per call; set-at-a-time evaluation produces one block per rule application, so the key is a pair of integers |
| Universe and closed relations | per bar a bitmap over slots (`Vec<u64>`, one bit per entity) for `universe` and for every closed relation with no value columns | `not R(A, T)`: O(1) bit test; set algebra O(E/64) | negation and range restriction become bit operations |
| Joins between blocks | sorted-merge join on slot ids (both sides sorted by construction) | O(n + m) | no hash tables on the evaluator's path; the output is sorted, so the next join is also a merge |
| Tests and assignments | vectorised over the block's columns: a column-at-a-time interpreter over the expression tree with fused loops per rule (autovectorised by LLVM; `std::simd` where it measurably helps) | O(n) per literal | one loop per literal over contiguous `f64` columns, no environment per instance |
| Cross-sectional reductions (`within (T)`) | `count`/`sum`/`mean`: sequential over sorted slots (canonical order, A-4.7); `top[k]`: a bounded `BinaryHeap`, O(n log k); `rank`: `sort_unstable` of (key, slot) with the declared tie order, O(n log n) | | sequential where floating point is summed, so the result equals the data layer's and the single-thread evaluation |
| Rolling aggregates over derived relations | `abt-agg` window states in a `Vec<WindowState>` per (rule, literal) indexed by slot, advanced once per bar | O(1) amortised per entity per bar; O(log w) for order statistics | the present per-bar row cache re-solves rows; the state is the rows' summary |
| Order statistics live | a weight-balanced order-statistics tree in `abt-agg` (rank and select in O(log w)) | O(log w) | the live form cannot coordinate-compress ahead of time |
| Temporal recursion (K table) | per keyed recursive relation, the previous bar's block | O(1) | V-8.2 |
| `asof` on derived relations | per (relation, slot) the last bar with a tuple, a `Vec<i32>` of bar indices | O(1) | the present memoised walk back is replaced by an index maintained on insert |
| Window groups that cannot be reduced to a state (read the base time, several windows) | the present exact per-bar row cache, retained | O(w) per call | correctness over speed on the rare form |
| Provenance Δ (V-8.2) | per derived block, a CSR of input references: `Vec<u32>` offsets per row and `Vec<(block id, row)>` entries | O(body length) per row, no allocation per tuple | `why` is a walk over integer arrays |
| Failure table F | per (rule, bar), when `trace instances` is declared, a `Vec<(slot, literal index)>` | O(instances attempted) | |
| Per-barrier scratch | a bump arena (`bumpalo`) reset at the end of every barrier; persistent structures keep their capacity | O(1) per allocation, no free | no allocator traffic on the barrier path |
| Executor book | positions, marks, average cost, working orders, open targets as `Vec`s over slots; receivables as a `BinaryHeap` by pay date; corporate actions read from the bar's chunk of `split`/`dividend`/`delisted` (O(actions at `t`), which closes A6 of `docs/assessment.md`); ADV and realised volatility as `abt-agg` states per slot | O(positions + orders) per barrier | the present executor clones its bar list and scans dividend history each bar |
| Margin models (K-5.6) | `reg_t`: per underlying, the few legs are paired by exact enumeration (≤ 8 legs, ≤ 40 pairings); `portfolio`: the 11-point grid as a vectorised repricing over the underlying's positions; `span`: a dot product per contract over 16 scenarios | O(positions) per barrier | small by construction |
| Event log and book output | Arrow builders appended per event; flushed to `put` every N barriers by a writer thread | O(1) per event; I/O off the barrier path | |
| Checkpoint | the `Arc` chunk lists plus window states serialised on a background thread from a point-in-time clone (pointer copies) | O(state) off the barrier path | copy-on-write per bar makes the snapshot free |
| Query service | a read view = the `Arc` lists cloned at the last barrier, served on its own thread | no lock on the evaluator | V-8.8 |

### 3.2 Set-at-a-time evaluation (M-8)

A rule compiled to a block plan:

```
for each stratum in order:
  for each rule of the stratum, in plan order (tests first, generators by estimated bindings):
    bindings := the block of the first generator at this bar (or the universe bitmap)
    for each literal in Π order:
      generator  → bindings := merge_join(bindings, block_of(literal, bar))
      test       → bindings := filter(bindings, vectorised predicate)
      assignment → bindings := bindings ⊕ column(vectorised expression)
      aggregation over rows/window → column from the (rule, literal) window states, advanced for the slots present
      aggregation within (T) → one scalar, sequential over sorted slots
      negation   → bindings := andnot(bindings, bitmap_of(relation, bar))
    emit the head's block (sorted by slot by construction); record Δ as CSR
```

Entity-local strata (every rule's literals bind at most one entity and use no `within`) run in parallel over fixed slot ranges with `rayon`'s fixed-size chunking, each range writing its own slice of the output block; strata with a cross-sectional reduction run sequentially. The evaluator is kept equal to the demand-driven evaluator of today by translation validation on every corpus program and both books (M-8's gate).

**Proposition 3.1 [N] (bit identity under entity parallelism).** The blocks produced do not depend on the number of threads. *Proof.* Entity-local rules compute each row from that entity's inputs alone, in a fixed literal order; the output positions are fixed by slot order; reductions over the cross-section are sequential; `abt-agg` states are advanced by one thread per entity in bar order. ∎

### 3.3 Stream projection

The analyser computes the set of relations the program reads *outside* pushdown aggregates. The `StreamSpec` carries only those relations and only the columns read; pushed-down aggregates arrive as relations of their own. For MW14 the kernel therefore streams no daily bar tuples at all: the weekly views, the catalog relations and the series are its whole input (≈ 2.4M rows instead of 9.1M). For R8L the decision calendar is one label per session (`session + 30min`) plus the session closes, every session feature is a pushdown (`true_range@session`, `open0`, `close_before[M]`), and the kernel streams 178k decision barriers and the pushdown rows rather than 47M minute tuples; the executor's fills at specific minute prints are `point` queries (two per leg, 44k in all). This is the single largest effect of the split on the two books.

As built (ERRATA E-157), a pushed aggregate arrives as a relation of the stream when its window is the decision calendar's bucket at its rule's own label, its rule is on the decision calendar, its function cannot fail and the pass proves every answer row computed from rows received by its label's barrier (`inexact_rows` 0, E-156); the kernel holds it in a store of its own and reads it with no local window, and the data service keeps the object from the pruning of derived writes while the stream reads it. Any other pushed aggregate arrives as a table at bind and is read where its rows were received (E-47); a product the pass finds inexact is evaluated by the kernel. A `count` asking what a delivered sibling asks but for the function reads the count the sibling's rows carry (E-159). The relation a delivered aggregate reads is dropped at the fold's door, not held, when every rule reads it only inside delivered windows and nothing reads it by name: an observation, the invariants, the executor (`Executor::reads_stores`) or a command after the run (E-158). It still streams: the seqs the late table and a checkpoint's cursor hold are numbered with it. MW14 keeps its daily close (its membership test reads the name's last daily close of the week as of the label, E-160) and its daily volume (every fill records its participation of the bar's volume), so it streams about 52M tuples, not the 2.4M above (63.4M over the parity store). Under the block evaluator the operators read the answers as the row path does (E-175).

Since ERRATA E-220 to E-225 the projection is stated and proved as one rule (08-levels): each stored relation has a demand, the set of levels (column, calendar, summary) its readers read, and a relation every reader of which reads a level is counted by the stream and not carried (L-7.1), the executor's bar accessors included (L-5). A strategy on three-minute bars over a store of minutes therefore streams one row per instrument per three-minute bucket and level, whatever the stored calendar, and a view on a calendar the decision calendar refines (five three-minute bars read on a fifteen-minute clock) is delivered the same way (L-4.2). The compiler names the relations it puts on levels (A012) and logs the rewrite (R7 to R9); the run is bit-identical to the run on rows (L-6.1). What a run on levels still read of the base it now reads without its values or at its changes (ERRATA E-229, E-230): a counted relation by its instants (L-7.4), the base's labels as times (L-7.5), a root's contracts at the rows where they change (L-7.7). Measured on the R8L book's store on 2026-12-11 (08-levels, section 12): a session strategy asked on minute bars runs, the data layer's answers cached, in 3.3 s where it took 9.0 s for one root (245 MB where 1,411 MB) and in 12 s where it took 2 min 04 s for the 26 roots (0.65 GB where 8.3 GB), with the same results. A book that decides on its base has no level; what its profile showed computed at every base bar for an answer a session or a day is now computed once for each (ERRATA E-231: the universe's view on a coarser calendar at each bucket's last bar, 08-levels L-9.3; the trim's walk back and the executor's retention floor kept between the bars that move them; the relations' times asked together at bind). R8L on the same store and day runs in 2 min 35 s where it took 7 min 34 s on the serving engine, in 4.8 GB where 8.1 GB, with the same returns.

### 3.4 Receipt filtering is the stream order

Because the stream delivers tuples in receipt order and emits a barrier after every tuple with `r ≤ at(ℓ)` (D-5.2), Σ_t at barrier `ℓ` contains exactly the admissible tuples by construction; the evaluator applies no filter at all. The explicit `r ≤ at(ℓ)` is sent only on the rare `latest` query beyond the horizon and on live aggregate extensions.


### 3.5 A rows window asked behind its group's last bar (ERRATA E-237)

A `rows[N]` window keeps, per group (a rule's window literal and its outer values: the instrument), a state that a new group makes by walking back from the bar asked and that later bars feed one bar at a time (3.1). A request at a bar behind the group's last bar was answered by a new walk, made for that request and thrown away. A recursion that first reaches a stretch of history after the windows over it were opened at a later bar (MW14's latch at its first trading week, over the year before it) asks the window one bar lower each time, and so walks the whole stretch again for each bar of it: 262,598 walks, 27.4 of MW14's 122 seconds, in one barrier.

**Definition 3.2 (the walk).** For a group of a window of `N` rows, `N′ = N + checkpoint(N) + 16` (`rows_kept`). The walk from a bar `t` visits the group's calendar's bars from `t` down until `N′` of them are anchored (its anchor holds there) or the first bar, solving each bar's anchor going down and then each bar's conjunction going up; `b*(t)` is the lowest bar it visits. The window at `t` is the rows at the bars from the `N`-th anchored bar at or before `t` to `t` (all of them where fewer are anchored and the walk reached the first bar), reduced by the aggregate.

**Definition 3.3 (a state's held bars).** A state `S` of the group holds a contiguous range of bars `[lo(S), e(S)]`: every anchored bar of the calendar in it is among its anchors, and every row at a bar in it, from its first anchored bar up, is among its rows. Its bars were solved without a halt (a state whose walk or feed halted is not kept). `from_start(S)` holds when `lo(S)` is the group's first bar.

**Lemma 3.1 (a bar's solution).** The anchor and the conjunction's solutions at a bar are a function of the bar and the facts the run holds: every evaluation of them gives the same bits, and a halt there is the same halt. *Proof.* The memo is a cache of a pure derivation (K-4.4); a tuple received late is handled before any read of what it changes (E-181, `forget_from`).

**Proposition 3.3 (serving from a state).** Let `S` hold `t` (`lo(S) ≤ t ≤ e(S)`), with the reduction two-pass. If `S` holds `N′` anchored bars at or before `t`, or `from_start(S)`, then `[b*(t), t] ⊆ [lo(S), e(S)]`; the window at `t` read off `S` is the walk's window bit for bit, and neither halts. *Proof.* In the first case `b*(t)` is the `N′`-th anchored bar of `S` at or before `t` (the anchored bars are the same in both, Lemma 3.1, and `S` holds all of them in its range); in the second it is the group's first bar, `lo(S)`. The window depends on the anchored bars at or before `t` and the rows at bars from the `N`-th of them to `t`: the same bars, the same solutions in bar order (Lemma 3.1), so the same slice, and the two-pass reduction is a function of the slice. A bar with more than one solution sends both to the general path. The walk solves only bars of `S`'s range, none of which halted.

**Proposition 3.4 (extending a state below).** If `S` holds `t` but neither condition of 3.3 holds, let `k` be the anchored bars `S` holds at or before `t`. Walking from the bar below `S`'s first anchored bar down until `N′ − k` more are anchored, or the first bar, and solving those bars in the walk's orders, gives a state `S′` that holds `[b*(t), e(S)]`; it halts if and only if the walk from `t` halts, with the same halt, and otherwise serves `t` as in 3.3. *Proof.* The walk from `t` visits `[b*(t), lo(S) − 1]` and `[lo(S), t]`; the second part was solved without a halt. Its first halt going down (anchors) and its first going up (conjunctions) therefore lie in the first part, which the extension solves in the same two orders, and nothing else.

**Guard.** The reduction is two-pass (`numerics two_pass`, or an aggregate with no running form): under running sums a moment aggregate is reduced along the checkpoints of the walk from `t`, which these propositions do not cover, and the walk is made. A run whose stores are trimmed makes the walk too: there the walk's reads of bars behind the trim are answered from what the trim kept or halt the run (E-180, E-184), which the propositions do not cover. A request below `S`'s range makes the walk. `ExecConfig::rows_backward` (on; off only to compare) makes the walk always.

*What changes that is not a result.* The counters of walks and solved bars, and the coverage report's counts of the relations a walk's solves call. A state extended below keeps its extension until the next request at or after its last bar trims it to `N′` anchored bars (3.1); a descent's states are bounded by the stretch it walks.

**Proposition 3.5 (a second state, for requests below the first; ERRATA E-241).** A request below `S`'s held bars (case 3 of the guard) makes the walk, which makes a state `B` holding `[b*(t), t]`; `B` is kept beside `S` (one a group), not dropped. A later request at `t′` below `S` is served from `B`: by 3.3 or 3.4 when `B` holds `t′`; when `t′` is after `B`'s last bar `e(B)`, the bars after `e(B)` are visited from `t′` down, solving their anchors, as the walk from `t′` begins. If `N′` of them are anchored before `e(B)` is reached, the walk from `t′` lies within them: it is finished (their conjunctions solved going up) and its state replaces `B`. Otherwise `B` is brought up to `t′` with them (their conjunctions solved going up) and serves `t′`. When `t′` is below `B`, a new walk is made, whose state replaces `B`. Each answer, and each halt, is the walk's from `t′`. *Proof.* The visit from `t′` down is the walk's anchor pass, bar for bar, until one of the two stops. In the first case it is the whole of it. In the second the walk goes on into `B`'s bars, which hold `N′` anchored bars at or before `e(B)` (or reach the group's first bar), solved without a halt: so `b*(t′)` is among `B`'s bars or the new ones, and the walk's two passes meet a halt, if at all, among the new bars, in the order the visit and the bringing up solve them; the rest is 3.3. (Bringing `B` up without the visit would solve bars below `b*(t′)` the walk never reads, and halt where it does not.) Within the guard of 3.5. *The states after a halt.* A request that walks and halts, or meets a bar with more than one solution, drops its group's state (`group_take` without the state put back), so that the next requests walk or feed from a state made after it. Served from a state, such a request drops the group's states too (the first and the second), and keeps them only where it succeeds; the next requests then find the states the walk leaves, and the run goes on as the run that walks: a state kept over a halt would serve them, the walk's way, where the run that walks feeds a new state forward over the bar that halted. *What it is for:* the observed relations' ledger, read after the run at every bar including those before a book's first trade, asks a window at each of those bars in time order, below the states the run left (MW14: 80,519 walks after its last barrier, each from the group's first bar).

*Measured.* MW14 on the lake of 2026-12-09 with its whole history, on the pipeline machine with nothing else running, the build before this change and the build with it interleaved (before, after, before, after), each on its own copy of one staged store: 107.9 and 110.4 seconds before, 88.3 and 87.1 after, the same returns bytes in all four (`a30d65a514fed605`, 1,928 weeks). The first trading week's barrier takes 2.9 seconds where it took 25.7; the walks are 69,143 where they were 280,037 and the bars they walk 7,225,943 where they were 15,767,835; the decisions' phase is 43.4 seconds where it was 66.2. What MW14 has left is its weekly decisions (about 41 seconds over the other 1,927 weeks), the preconditions beside the push-down (15.8 and 11.3 seconds), and the fills (12.6).

*A behaviour kept, not chosen.* The walk solves `N′` anchored bars where the window reads `N`, so a halt at a bar outside the window halts the window (a bar `k` places below the window, for `k < N′ − N`). Proposition 3.4 keeps that, as bit identity asks; whether a window should halt on a bar it does not read is a question for the engine's review, not this change.

*Test.* `abt-tests/tests/rows_backward.rs`: MW14 trading from its second year under its compiled plan, run served from the states against the run that walks (8,580 requests behind a group's last bar, the walked bars five times fewer); a window asked one bar lower each time from a loaded kernel, against the walk, with a bad close inside the state's range, just below it, further below and below every walk (the first halt at the bar each proposition places it); a request below a state's held bars walking as with the switch off, and halting where the walk halts with a bad close between it and the state; requests below a state in time order, with a jump past the second state and bad closes before, inside and past what it brings up, request for request against the switch off (Proposition 3.5 and the states after a halt); under running sums the walks unchanged. Debug builds make the walk beside every request served from a state and compare (`Kernel::rows_served_walking`). Falsified by `scripts/mutations/p-3.5-*.patch` (six: the three of E-241 among them).
---

## 4. The query layer

| Component | Algorithm | Bound | Note |
| --- | --- | --- | --- |
| Return metrics | one pass over the NAV curve: Welford moments, running peak for drawdown, autocorrelations to lag 10 directly | O(B) | `B` ≤ 10⁴ for daily, ≤ 10⁶ for minute: direct is enough, no FFT |
| Newey–West | Bartlett weights over `L` lags | O(B·L) | |
| Block bootstrap | stationary bootstrap, 2,000 reps; reps parallel with per-rep seeds derived as `hash(seed, rep)` so the result is independent of `P` | O(reps·B) | |
| PBO (CSCV) | C(16, 8) = 12,870 splits × grid points; the in-sample ranks per split by `sort_unstable` | O(splits · G log G) | |
| Regression engine (`ic`, `half_life`, `fama_macbeth`, `adf`, `kpss`, `engle_granger`, `regression`) | Householder QR with column pivoting in `f64`; HAC covariance from the residuals | O(n·p²) | tolerances per NIST difficulty class: lower 1e-12 relative, average 1e-9, higher 1e-6 (Filip is the higher class and is accepted at that tolerance, as the certified digits are beyond `f64` normal equations) |
| Johansen | the generalised eigenproblem reduced by Cholesky to a symmetric one; Jacobi eigen-decomposition (`p` ≤ 10) | O(p³) | |
| Hill, quantiles | `select_nth_unstable` | O(n) | |
| Spearman IC per bar | rank by `sort_unstable` per bar | O(B · E log E) | parallel over bars |
| Co-activation | 2×2 counts from the kernel's C and F tables; permutation within bars for the exact test | O(instances) | |
| Effective rules | Jacobi over the `R × R` activation correlation matrix | O(R³), `R` ≤ 100 | |
| Plan executor | topological order over the DAG; a pool of kernel endpoints; steps dispatched as endpoints free up; every table read through the data layer as Arrow batches (zero-copy in-process) | | a grid of `G` points on `K` kernels runs in ⌈G/K⌉ waves |
| Tables | immutable Arrow batches; group-bys and joins the metrics need are sorted-merge over `run_id`/`t`, already sorted by the kernel's writes | O(n) | the query layer never builds a hash join |

The reads are no wider than their readers (08-levels, L-8.2; ERRATA E-227): a statistic over a window scans the window where the relation's event time is the registry's (`Data::scan_span`), a count is asked as a count (`CountRows`) and not as the rows, a run is read without its holdings by the steps that read none (`Run::read_trading`), and the forward-return panel starts at the first feature time.

Every statistic is a pure function of immutable tables, so a plan's steps that read different runs run on different threads with no coordination, and a report over 10,000 trials is a scan.

---

## 5. Reaching the targets

### 5.1 Where the time goes after the split

| Book | Today | After | How |
| --- | --- | --- | --- |
| MW14 (1991–2026, 4,240 names/week) | 126 s, 3.1 GB: ~400M window-bar solves of rolling features, per-call environments, two copies of the data | stream 2.4M rows ≈ 1 s; weekly views and `dvol` from the cache (first run 2 s, then 0); `clenow`'s two regressions as `abt-agg` `ols_slope`/`ols_r` states over `rows[18]` of a derived relation: 7.9M O(1) state advances ≈ 1 s; `ma`, `eligible`, `rank`, `latch`, `target` as block operations ≈ 2 s; executor ≈ 0.5 s; writes off-path | ≈ 6–10 s, < 1 GB resident (the horizon holds 52 weekly bars of 4,240 names plus the series) against the 60 s target |
| R8L (2000–2026, 26 roots, 47M minute bars) | 3.0 s, 0.6 GB on a bundle reduced to the prints the book reads; the full-minute bundle does not fit | the full bundle resident in the data layer (47M × 5 columns × 16 B = 3.8 GB decoded, 1 GB on disk); session features as one aggregate pass per version ≈ 1 s on 8 threads, cached; the kernel sees 178k barriers and 44k point queries ≈ 1 s | ≈ 1–2 s against the 3 s target, and the full bundle fits (A-7.3) |

### 5.2 Live latency (A-7.3: < 50 ms barrier to decision)

Barrier emission ≤ 1 ms after the clock (the write-ahead path is sequential); the batch holding the barrier is already in the kernel's channel; `fill` and `open_bar` are O(positions); `decide_at` on a MW14-class program over 10,000 names is block operations over resident columns (≈ 5–15 ms); limits and invariants O(orders + positions); the decision event is appended to a buffer. The measured phases go into the run report every barrier.

With levels (08-levels, section 10; ERRATA E-226) a session's stream is woken once a decision bar: the levels of the bar are made under the session's lock at the barrier's instant, one row an instrument and level, and the kernel inserts those rows and no base bar, so the work at the decision instant does not grow with the bucket's width. What a cycle still pays in the order of the session so far is the store's (a put rewrites the partition of the recorded clock and of each level relation, and saves the registry); it is before the barrier is sent, so it is in the barrier-to-decision time until those relations are appended to. No latency was measured for this path; the measured phases of the run report are the kernel's.

### 5.3 Memory (A-7.3)

Data layer: ≤ 16 B per resident value by decoded-Arrow accounting (`f64` 8 B, `t` and `entity` shared across the row's columns, dictionaries for labels), ≤ 4 B on disk with `zstd` and byte-stream-split. Kernel: the horizon bound of K-4.6, refused at start if over budget. Query layer: one run's tables at a time per thread.

### 5.4 Ingest (A-7.3: 200,000 rows/s)

Group commit amortises the syscalls; the registry's attribution is two hash lookups and one binary search per row; the tail's indices are updated per batch, not per row; compaction runs on its own thread. The historical path (vendor files) bypasses the live ring and writes batches straight to the log.

### 5.5 The measurement loop

Every claim above is a number the system records: D-9.1's budgets as tests, per-phase barrier timings in `kernel.<run>.report`, estimated versus observed cost per literal in `kernel.<run>.plans`, cache hit rates in `abt data stats`, and `scripts/bench.sh` on the reference machine at every migration step. A regression is a row that changed, not a profile session to be scheduled.

---

## 6. What is established, new and decided in this document

- [E] Group commit and write-ahead logging; CSR indices; zone maps; pdqsort; two-stacks sliding windows (Daniel Lemire's and the DABA family); Welford and Chan–Golub–LeVeque; Fenwick trees; order-statistics trees; sorted-merge joins; Householder QR with column pivoting; Jacobi eigen-decomposition; the stationary bootstrap.
- [N] The pass is deterministic under parallelism (2.1); bit identity under entity parallelism (3.1); stream projection as a consequence of the analyser's pushdown set (3.3); receipt filtering as the stream order (3.4).
- [D] Time-major partitions with a CSR entity index rather than a second entity-major copy; dense slots over hash maps everywhere in the kernel; one block per rule application as the memo rather than a hash per call; sequential cross-sectional reductions rather than tree reductions, for bit identity; direct autocorrelations rather than FFT; QR rather than normal equations.
