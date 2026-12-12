//! The kernel as a fold over the data layer's stream (K-4.2): `state' =
//! step(state, event)`. An event is a stored relation's tuple, received at
//! its `r`, or a barrier, the close of a bucket of one of the program's
//! calendars at an instant after every tuple received by then (D-5.2). A
//! barrier opens its bucket in the calendar's time domain; a barrier of the
//! decision calendar runs the bar: the executor's fill, the bar's open, the
//! strategy's decisions and the executor's take, in that order. Per-bar
//! evaluation goes through the memoised evaluator, which only ever looks
//! back (`prev`, `lag`, windows, resample), so a time domain that grows as
//! buckets open is observationally the whole one. A tuple whose decision
//! bucket was already decided is late (K-4.4): it is stored, what was derived
//! from its key on is recomputed on demand, and decisions taken stand. A
//! backtest is this fold over a replayed stream; live is the same fold on a
//! live stream with another executor attached.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::eval::{WindowKey, WindowRows};
use super::time;
use super::{Ctor, Decision, Kernel, KernelStats, RunError, RunResult, Store, Sym, Tuple};
use crate::ir::Cal;
use crate::sim::Executor;

/// When the fold takes a checkpoint (data-bundle doc, section 2): at the end
/// of every calendar month of the decision bars, or every n decision bars.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointEvery {
    Month,
    Bars(usize),
}

/// The fold's state after a decision bar (K-4.7): the facts, the time
/// domains, the windowed groups' rows, the executor's book, the run so far,
/// and the stream's cursor, the seq of the first event still to come.
/// Derived values are not kept: they are recomputed from the facts on
/// demand.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checkpoint {
    /// The run it was taken of (Definition A-4.1): a restore into another
    /// program, binding, mode or run window is refused (K-4.7).
    pub identity: super::Identity,
    pub cursor: u64,
    pub last_bar: i64,
    pub symbols: Vec<String>,
    pub labels: Vec<String>,
    pub stores: Vec<Store>,
    pub domains: Vec<(Cal, Vec<i64>)>,
    pub last_price: Vec<(Sym, f64)>,
    pub windows: Vec<(WindowKey, Vec<(i64, WindowRows)>)>,
    pub stats: KernelStats,
    /// The coverage and per-literal counters so far, which a resumed run
    /// continues.
    #[serde(default)]
    pub coverage: Vec<(usize, usize, usize)>,
    #[serde(default)]
    pub literal_counts: Vec<Vec<(u64, u64, u64)>>,
    pub decided_once: bool,
    pub result: RunResult,
    pub executor: serde_json::Value,
    /// The answers the stream carried (ERRATA E-157), their cache objects,
    /// which the stream's seqs, and so the cursor, count; and the relations
    /// the fold dropped for them (E-158), which the stores do not hold.
    #[serde(default)]
    pub delivered: Vec<String>,
    /// The bound the run was held under until then (ERRATA E-183): per
    /// relation, the earliest key its window reaches, before which the
    /// stores hold no tuple of the stream; empty when the window bounds
    /// nothing. A run resumes under the bound it was checkpointed under.
    #[serde(default)]
    pub bound: Vec<i64>,
    /// Where the history of a run whose stores are trimmed ended (ERRATA
    /// E-184): the memo eviction's last cutoff and the stores' trim
    /// (`Kernel::behind_horizon`). The run resumed from it reads behind them
    /// as the unbroken run does, from what it keeps of the entities, which
    /// is nothing at first (the memo is cleared): such a read is counted,
    /// not derived from the trimmed stores. `None` when the stores are not
    /// trimmed, and in a checkpoint of an earlier build.
    #[serde(default)]
    pub cutoffs: Option<(i64, i64)>,
}

/// What delivery made of a kernel's stream, in order: the cache objects it
/// carries as delivered answers and the relations the fold drops for them.
fn delivered_objects(k: &Kernel) -> Vec<String> {
    let mut v: Vec<String> = k.pushed.values().filter_map(|p| p.delivered.as_ref().map(|d| d.relation.clone())).collect();
    v.extend((0..k.prog.relations.len()).filter(|&r| k.left_for_delivery(r)).map(|r| k.rels[r].name.clone()));
    v.sort_unstable();
    v.dedup();
    v
}

/// One event of the stream, as the fold takes it (D-5.1).
#[derive(Clone, Debug)]
pub enum Event {
    /// A stored relation's tuple, in the kernel's symbol order, keyed at
    /// `key` and received at `r`; `seq` is its position in the stream.
    Tuple { seq: u64, rel: usize, key: i64, r: i64, tuple: Tuple },
    /// The close of bucket `label` of a calendar, emitted at `at`.
    Barrier { seq: u64, cal: Cal, label: i64, at: i64 },
    /// A tuple only the stream of a session on levels carries (08-levels,
    /// L-10.3; ERRATA E-226): a covered relation's late row, a row of a
    /// bucket sent as rows, or a level's withdrawal.
    Session {
        seq: u64,
        rel: usize,
        key: i64,
        r: i64,
        kind: super::bind::SessionTuple,
        tuple: Tuple,
    },
}

impl From<super::bind::StreamEvent> for Event {
    fn from(e: super::bind::StreamEvent) -> Event {
        match e {
            super::bind::StreamEvent::Tuple { seq, rel, key, r, tuple } => Event::Tuple { seq, rel, key, r, tuple },
            super::bind::StreamEvent::Barrier { seq, cal, label, at } => Event::Barrier { seq, cal, label, at },
            super::bind::StreamEvent::Session { seq, rel, key, r, kind, tuple } => Event::Session { seq, rel, key, r, kind, tuple },
        }
    }
}

/// The fold: a kernel, an executor and the run so far.
pub struct Fold<'p, 'e> {
    pub kernel: Kernel<'p>,
    exec: &'e mut dyn Executor,
    result: RunResult,
    decided_once: bool,
    halted: bool,
    last_bar: Option<i64>,
    /// Whether `last_bar` is a label of the decision calendar's schedule:
    /// a replay's always is, a live clock's barrier need not be.
    last_scheduled: bool,
    checkpoint_every: Option<CheckpointEvery>,
    bars_since_checkpoint: usize,
    pending_checkpoint: Option<Checkpoint>,
    /// A checkpoint asked for (the kernel service's `control checkpoint`),
    /// taken at the end of the current decision bar.
    checkpoint_requested: bool,
    /// Whether the current event's barriers ran a decision bar.
    ran_decision: bool,
    /// The last decision bars, the memo kept for (see `evict_memo`).
    recent: std::collections::VecDeque<i64>,
    /// What the invariants keep between barriers (K-3.3).
    invariants: crate::contract::check::Invariants,
    /// A live run's lag against its deadline (K-6.3).
    live: Option<Lag>,
    /// The kill switch (K-6.5), read at every decision barrier.
    control: Option<crate::live::LiveControl>,
    /// The observed relations' ledger rows, collected at each barrier when
    /// the stores are trimmed (`outputs::observe_bar`, E-126).
    ledger_acc: Option<super::outputs::LedgerAcc>,
    /// Whether the stream's first barrier was met (the resident memory is
    /// read there, for `--timing`).
    seen_barrier: bool,
    /// Seconds inside the barriers and the checkpoints taken so far: what
    /// a batch's clock leaves out to time its tuples (`replay_observed`).
    outside_secs: f64,
}

/// A field of `/proc/self/status` given in kB, as MB.
#[cfg(any(target_os = "linux", test))]
fn status_mb(status: &str, field: &str) -> Option<f64> {
    let line = status.lines().find(|l| l.starts_with(field))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0)
}

/// The process's resident set in MB, now and at its peak: `VmRSS` and
/// `VmHWM` on Linux; on macOS the peak alone, `getrusage`'s `ru_maxrss`
/// (bytes); neither elsewhere.
pub fn resident_mb() -> (Option<f64>, Option<f64>) {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        (status_mb(&status, "VmRSS:"), status_mb(&status, "VmHWM:"))
    }
    #[cfg(target_os = "macos")]
    {
        // struct rusage: two timevals, then ru_maxrss as the first long.
        #[repr(C)]
        struct Rusage {
            times: [i64; 4],
            longs: [i64; 14],
        }
        extern "C" {
            fn getrusage(who: i32, usage: *mut Rusage) -> i32;
        }
        let mut u = Rusage { times: [0; 4], longs: [0; 14] };
        // SAFETY: getrusage writes one struct rusage, whose layout on 64-bit macOS this mirrors.
        let rc = unsafe { getrusage(0, &mut u) };
        (None, (rc == 0).then(|| u.longs[0] as f64 / (1024.0 * 1024.0)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (None, None)
    }
}

/// What a live run measures (K-6.3): each decision bar's lag, the time
/// between its barrier's instant and its evaluation, against the deadline.
#[derive(Clone, Debug)]
pub struct Live {
    pub clock: super::LiveClock,
    /// How long after its barrier a bar may be evaluated.
    pub deadline: i64,
    /// The fraction of late bars past which the run is warned.
    pub fraction: f64,
}

#[derive(Clone, Debug)]
struct Lag {
    live: Live,
    bars: u64,
    late: u64,
    max: i64,
    sum: i128,
}

impl<'p, 'e> Fold<'p, 'e> {
    pub fn new(kernel: Kernel<'p>, exec: &'e mut dyn Executor) -> Fold<'p, 'e> {
        let result = RunResult {
            symbols: kernel.symbols.names().to_vec(),
            warnings: kernel.cfg.warnings().into_iter().chain(kernel.run_warnings.iter().cloned()).collect(),
            price_relation: kernel.price_rel.map(|id| kernel.rels[id].name.clone()),
            volume_relation: kernel.volume_rel.map(|id| kernel.rels[id].name.clone()),
            base_capital: (!kernel.cfg.compounding).then_some(kernel.cfg.initial_cash),
            multipliers: kernel.contracts.iter().map(|(s, c)| (*s, c.multiplier)).collect(),
            contract: crate::contract::contract(kernel.prog),
            ..Default::default()
        };
        let invariants = crate::contract::check::Invariants::new(kernel.cfg.initial_cash, &result);
        Fold {
            kernel,
            exec,
            result,
            decided_once: false,
            halted: false,
            last_bar: None,
            last_scheduled: false,
            checkpoint_every: None,
            bars_since_checkpoint: 0,
            pending_checkpoint: None,
            checkpoint_requested: false,
            ran_decision: false,
            recent: Default::default(),
            invariants,
            live: None,
            control: None,
            ledger_acc: None,
            seen_barrier: false,
            outside_secs: 0.0,
        }
    }

    /// Reads the kill switch at every decision barrier (K-6.5): `flatten_all`
    /// emits closing decisions through the normal path, so they are logged
    /// and limited like any decision; `halt_all` stops evaluation after the
    /// barrier.
    pub fn with_control(mut self, control: crate::live::LiveControl) -> Self {
        self.control = Some(control);
        self
    }

    /// Measures every decision bar's lag against a live run's deadline: a
    /// late bar's decisions are flagged, or dropped under `late reject`.
    pub fn with_live(mut self, live: Live) -> Self {
        self.live = Some(Lag {
            live,
            bars: 0,
            late: 0,
            max: 0,
            sum: 0,
        });
        self
    }

    /// The contract its preconditions were checked against at bind (K-3.2);
    /// a resumed run keeps the statuses its checkpoint carries and takes the
    /// bind's.
    pub fn with_contract(mut self, c: crate::contract::Contract) -> Self {
        if self.result.events.is_empty() {
            self.result.contract = c;
        } else {
            for clause in c.clauses.into_iter().filter(|x| x.kind == crate::contract::Kind::Pre) {
                self.result.contract.set(&clause.id, clause.status);
            }
        }
        self
    }

    /// Take checkpoints on this schedule; `take_checkpoint` hands them out.
    pub fn with_checkpoints(mut self, every: CheckpointEvery) -> Self {
        self.checkpoint_every = Some(every);
        self
    }

    /// The run so far (what a halted run writes, K-7.1).
    pub fn result(&self) -> &RunResult {
        &self.result
    }

    /// Takes a checkpoint at the end of the current decision bar, as a
    /// periodic one is taken (K-4.7).
    pub fn request_checkpoint(&mut self) {
        self.checkpoint_requested = true;
    }

    /// The last decision barrier the fold closed.
    pub fn last_bar(&self) -> Option<i64> {
        self.last_bar
    }

    /// Seconds inside the barriers and the checkpoints taken so far.
    pub fn outside_secs(&self) -> f64 {
        self.outside_secs
    }

    /// The kernel and the run so far, together (what a query between
    /// barriers reads, K-7.3).
    pub fn parts(&mut self) -> (&mut Kernel<'p>, &RunResult) {
        (&mut self.kernel, &self.result)
    }

    /// The checkpoint the last `step` produced, if any.
    pub fn take_checkpoint(&mut self) -> Option<Checkpoint> {
        self.pending_checkpoint.take()
    }

    /// The fold's state now, for a replay resuming at the stream's `cursor`.
    pub fn checkpoint(&self, cursor: u64) -> Result<Checkpoint, RunError> {
        let k = &self.kernel;
        Ok(Checkpoint {
            identity: k.identity.clone(),
            cursor,
            last_bar: self.last_bar.unwrap_or(i64::MIN),
            symbols: k.symbols.names().to_vec(),
            labels: k.labels.names().to_vec(),
            stores: (*k.stores).clone(),
            domains: {
                let mut d: Vec<(Cal, Vec<i64>)> = k.domains.iter().map(|(r, s)| (r.clone(), s.iter().copied().collect())).collect();
                d.sort_by_key(|(r, _)| r.clone());
                d
            },
            last_price: {
                let mut v: Vec<(Sym, f64)> = k.last_price.iter().map(|(s, p)| (*s, *p)).collect();
                v.sort_by_key(|(s, _)| *s);
                v
            },
            windows: k.windows.iter().map(|(key, cache)| (key.clone(), cache.iter().map(|(t, rows)| (*t, rows.clone())).collect())).collect(),
            stats: k.stats(),
            coverage: k.coverage.clone(),
            literal_counts: k.literal_counts.clone(),
            decided_once: self.decided_once,
            result: self.result.clone(),
            executor: self.exec.checkpoint().map_err(RunError::Internal)?,
            delivered: delivered_objects(k),
            bound: k.floors.clone(),
            cutoffs: k.cfg.trim_stores.then_some((k.evict_cutoff, k.trim_cutoff)),
        })
    }

    /// A fold continuing from `cp`: `kernel` is a bound kernel of the same
    /// run (checked by the run's identity and the symbols), `exec` the same
    /// kind of executor. The stream resumes at the seq `cp.cursor`.
    /// Collect the observed relations' ledgers at the barriers (a run
    /// whose stores are trimmed observes as it goes).
    pub fn observe_as_it_goes(&mut self) {
        self.ledger_acc = Some(super::outputs::LedgerAcc::new(self.kernel.prog));
    }

    pub fn take_ledger_acc(&mut self) -> Option<super::outputs::LedgerAcc> {
        self.ledger_acc.take()
    }

    pub fn restore(mut kernel: Kernel<'p>, exec: &'e mut dyn Executor, cp: Checkpoint) -> Result<Fold<'p, 'e>, RunError> {
        let (here, there) = (&kernel.identity, &cp.identity);
        if there.program_hash != here.program_hash {
            return Err(RunError::Config(format!(
                "the checkpoint was taken of another program (H(P) {}, and this one is {})",
                there.program_hash, here.program_hash
            )));
        }
        if there.binding_id != here.binding_id {
            return Err(RunError::Config(format!(
                "the checkpoint was taken over another binding (β {}, and this run's is {}): other data versions or another parameter point",
                there.binding_id, here.binding_id
            )));
        }
        if there.mode != here.mode {
            return Err(RunError::Config(format!("the checkpoint was taken in mode {}, and this run is {}", there.mode, here.mode)));
        }
        if there.run_id != here.run_id {
            return Err(RunError::Config(
                "the checkpoint was taken of another run of this program and binding: its window, truncation or bundle date differ".into(),
            ));
        }
        if there.config != here.config {
            return Err(RunError::Config("the checkpoint was taken under another configuration".into()));
        }
        if cp.symbols != kernel.symbols.names() || cp.labels != kernel.labels.names() {
            return Err(RunError::Config("the checkpoint was taken over another dataset (its symbols differ)".into()));
        }
        if cp.stores.len() != kernel.stores.len() {
            return Err(RunError::Config("the checkpoint's relations do not match the program's".into()));
        }
        // Its cursor is a seq of a stream that carried these answers, and
        // its stores hold none of these relations.
        if cp.delivered != delivered_objects(&kernel) {
            return Err(RunError::Config(
                "the checkpoint was taken of a stream that carried other aggregate answers or left out other relations (pushdown, delivery or the relations kept set otherwise, E-157, E-158)".into(),
            ));
        }
        // Its stores hold what its window's reach kept: under another reach
        // a read this run allows would find tuples the checkpoint's run
        // dropped, or the run would hold tuples its own would not.
        if cp.bound != kernel.floors {
            return Err(RunError::Config(
                "the checkpoint was taken under another bound of the run's window (ERRATA E-183: the tuples kept before the window opens follow the program, the calendars and the window's start; a checkpoint of an earlier build was taken under none): run again from the start".into(),
            ));
        }
        kernel.stores = super::Shared::new(cp.stores);
        // A checkpoint's blocks may predate the index: re-sort on first use.
        for (st, info) in kernel.stores.iter_mut().zip(kernel.rels.iter()) {
            st.index_by(info.entity_positions.first().copied());
        }
        kernel.domains = cp.domains.into_iter().map(|(r, v)| (r, v.into_iter().collect::<BTreeSet<i64>>())).collect();
        // The trim's walks were over the labels just replaced.
        kernel.rows_back_trim.clear();
        kernel.last_price = cp.last_price.into_iter().collect();
        kernel.windows = cp.windows.into_iter().map(|(key, rows)| (key, rows.into_iter().collect())).collect();
        kernel.stats = cp.stats;
        if cp.coverage.len() == kernel.coverage.len() {
            kernel.coverage = cp.coverage;
        }
        if cp.literal_counts.len() == kernel.literal_counts.len() {
            kernel.literal_counts = cp.literal_counts;
        }
        kernel.memo.clear();
        kernel.memo_cleared();
        kernel.asof_memo.clear();
        kernel.memo_errors.clear();
        kernel.domain_vecs.clear();
        // A checkpoint of a run whose stores are trimmed holds trimmed
        // stores once a row was dropped before it (`Kernel::behind_horizon`;
        // the run's counters are the checkpoint's): until then the unbroken
        // run holds every row and derives what the whole history derives,
        // and so does the run resumed from it.
        if kernel.cfg.trim_stores && kernel.stats.trimmed_rows > 0 {
            match cp.cutoffs {
                // Behind the unbroken run's cutoffs from its first bar
                // (ERRATA E-184): a read there is answered from what is kept
                // of the entities, nothing yet, or counted, and is never
                // derived from the trimmed stores as if they held every row.
                Some((evict, trim)) => {
                    kernel.evict_cutoff = evict;
                    kernel.trim_cutoff = trim.max(i64::MIN + 1);
                }
                None => kernel.trim_cutoff = kernel.trim_cutoff.max(i64::MIN + 1),
            }
            // What is kept per entity is derived from the checkpoint's bar
            // on (`Kernel::keep_entities`): before it the stores no longer
            // hold what the derivations read, and an absence there is not
            // known.
            if cp.last_bar != i64::MIN {
                kernel.warmed_to.iter_mut().for_each(|w| *w = cp.last_bar);
            }
        }
        exec.restore(cp.executor).map_err(RunError::Config)?;
        let invariants = crate::contract::check::Invariants::new(kernel.cfg.initial_cash, &cp.result);
        let last_bar = if cp.last_bar == i64::MIN { None } else { Some(cp.last_bar) };
        let last_scheduled = last_bar.is_some_and(|last| kernel.decides_at(last));
        Ok(Fold {
            kernel,
            exec,
            invariants,
            result: cp.result,
            decided_once: cp.decided_once,
            halted: false,
            last_bar,
            last_scheduled,
            checkpoint_every: None,
            bars_since_checkpoint: 0,
            pending_checkpoint: None,
            checkpoint_requested: false,
            ran_decision: false,
            recent: Default::default(),
            live: None,
            control: None,
            ledger_acc: None,
            seen_barrier: false,
            outside_secs: 0.0,
        })
    }

    /// Process one event: a tuple closes the buckets before it (their
    /// barriers run first) and is stored; a decision barrier runs the bar.
    pub fn step(&mut self, ev: Event) -> Result<(), RunError> {
        if self.halted {
            return Err(RunError::Internal("the fold halted on an earlier event".into()));
        }
        let r = self.step_inner(ev);
        if r.is_err() {
            self.halted = true;
        }
        r
    }

    fn step_inner(&mut self, ev: Event) -> Result<(), RunError> {
        match ev {
            Event::Tuple { seq, rel, key, r, tuple } => {
                self.kernel.received_r = self.kernel.received_r.max(r);
                self.kernel.stats.received_rows += 1;
                if self.kernel.received.len() <= rel {
                    self.kernel.received.resize(rel + 1, 0);
                }
                self.kernel.received[rel] += 1;
                // A tuple of a relation nothing in the run reads is not kept (the
                // stream projection at the kernel's door, E-127: a live session
                // streams whole).
                if !self.kernel.read_rels.get(rel).copied().unwrap_or(true) {
                    return Ok(());
                }
                self.checkpoint_due(seq, key)?;
                // A tuple whose decision bucket was decided arrived late
                // (K-4.4): it is available from now on, and what was derived
                // meanwhile is recomputed on demand. Its bucket is the first
                // label of the decision calendar's schedule at or after its
                // key, so while the last decided label is one of the
                // schedule's the bucket was decided exactly when the key is
                // at or before that label, and no label is looked up. A
                // label the schedule does not hold is compared through it.
                let late = self.decided(key);
                // A delivered answer is merged before its label's barrier,
                // the pass having proved its rows received by then: one
                // after it is the service's fault (ERRATA E-157). A
                // session's level is made again after a late row of its
                // bucket: the row it replaces was read, and what was
                // derived from that bar on is made again as after the late
                // row itself, which is what the log holds (L-10.3).
                let level = self.kernel.is_delivery_store(rel);
                if late && level && !self.kernel.session_levels {
                    return Err(RunError::Internal(format!(
                        "a delivered aggregate answer at {} arrived after its bar was decided (`{}`, seq {})",
                        time::format_timestamp(key),
                        self.kernel.rels[rel].name,
                        seq
                    )));
                }
                let entity = if late {
                    self.kernel.rels[rel].entity_positions.first().and_then(|&p| tuple[p].as_equity())
                } else {
                    None
                };
                // A tuple keyed before what the run's window can reach is
                // counted and not kept (ERRATA E-183): no read of the run
                // lands on it, so nothing derived is recomputed for it
                // either. A late one is still logged as late.
                let unreached = self.kernel.before_reach(rel, key);
                if unreached {
                    self.kernel.stats.unreached_rows += 1;
                    self.kernel.store_mut(rel).pass();
                } else {
                    self.kernel.insert_fact(rel, tuple, r)?;
                }
                if late {
                    if unreached {
                        self.kernel.stats.late_tuples += 1;
                    } else {
                        self.kernel.invalidate_from(key)?;
                    }
                    // Its place in the stream without the delivered answers,
                    // as a run that reads its answers as tables numbers it:
                    // their rows are merged among the others by receipt, and
                    // each is held in its store (ERRATA E-157).
                    if !level {
                        let delivered = self.beside();
                        self.result.late.push(super::LateRecord {
                            seq: seq - delivered,
                            relation: self.kernel.rels[rel].name.clone(),
                            entity,
                            t: key,
                            r,
                        });
                    }
                }
                Ok(())
            }
            Event::Session { seq, rel, key, r, kind, tuple } => {
                use super::bind::SessionTuple;
                self.kernel.received_r = self.kernel.received_r.max(r);
                self.kernel.stats.received_rows += 1;
                if self.kernel.received.len() <= rel {
                    self.kernel.received.resize(rel + 1, 0);
                }
                self.kernel.received[rel] += 1;
                self.checkpoint_due(seq, key)?;
                let late = self.decided(key);
                match kind {
                    // The late row of a covered relation, where the run on
                    // rows meets it: logged with the seq it has there, and
                    // what was derived from its bar on made again. It is
                    // not kept: its bucket's level made again follows it,
                    // or the bucket's rows.
                    SessionTuple::Late => {
                        if late {
                            let entity = self.kernel.rels[rel].entity_positions.first().and_then(|&p| tuple.get(p)).and_then(|v| v.as_equity());
                            if self.kernel.before_reach(rel, key) {
                                self.kernel.stats.late_tuples += 1;
                            } else {
                                self.kernel.invalidate_from(key)?;
                            }
                            let delivered = self.beside();
                            self.result.late.push(super::LateRecord {
                                seq: seq - delivered,
                                relation: self.kernel.rels[rel].name.clone(),
                                entity,
                                t: key,
                                r,
                            });
                        }
                    }
                    // A row of a bucket no level answers: the relation's
                    // own, kept as the run on rows keeps it.
                    SessionTuple::Row => {
                        self.kernel.session_extra += 1;
                        if self.kernel.before_reach(rel, key) {
                            self.kernel.stats.unreached_rows += 1;
                            self.kernel.store_mut(rel).pass();
                        } else {
                            self.kernel.insert_fact(rel, tuple, r)?;
                            if late {
                                self.kernel.invalidate_from(key)?;
                            }
                        }
                    }
                    // A level withdrawn: its store's row at that bucket
                    // answers nothing from now on, the rows following.
                    SessionTuple::Gone => {
                        self.kernel.session_extra += 1;
                        if let Some(sym) = tuple.first().and_then(|v| v.as_equity()) {
                            self.kernel.level_gone.insert((rel, key, sym));
                        }
                        if late {
                            self.kernel.invalidate_from(key)?;
                        }
                    }
                }
                Ok(())
            }
            Event::Barrier { cal, label, at, .. } => {
                let started = std::time::Instant::now();
                if !self.seen_barrier {
                    self.seen_barrier = true;
                    let (now, peak) = resident_mb();
                    self.kernel.stats.rss_at_first_barrier_mb = now;
                    self.kernel.stats.peak_rss_at_first_barrier_mb = peak;
                }
                // Every tuple received by the barrier's instant precedes it
                // (D-5.3): the kernel holds what was received by `now`.
                self.kernel.now = at;
                self.kernel.open_bucket(&cal, label);
                let done = self.barrier(&cal, label, at);
                self.outside_secs += started.elapsed().as_secs_f64();
                done
            }
        }
    }

    /// A checkpoint at the end of a decision bar, before the next tuple is
    /// stored: the replay resumes at this tuple.
    fn checkpoint_due(&mut self, seq: u64, key: i64) -> Result<(), RunError> {
        if self.ran_decision {
            let due = match (self.checkpoint_every, self.last_bar) {
                (Some(CheckpointEvery::Month), Some(last)) => time::month_key(last) != time::month_key(key),
                (Some(CheckpointEvery::Bars(n)), _) => self.bars_since_checkpoint >= n,
                _ => false,
            };
            if due || self.checkpoint_requested {
                let started = std::time::Instant::now();
                self.pending_checkpoint = Some(self.checkpoint(seq)?);
                self.outside_secs += started.elapsed().as_secs_f64();
                self.bars_since_checkpoint = 0;
                self.checkpoint_requested = false;
            }
        }
        self.ran_decision = false;
        Ok(())
    }

    /// Whether the decision bucket of a tuple keyed `key` was decided
    /// (K-4.4). Its bucket is the first label of the decision calendar's
    /// schedule at or after its key, so while the last decided label is one
    /// of the schedule's the bucket was decided exactly when the key is at
    /// or before that label, and no label is looked up. A label the
    /// schedule does not hold is compared through it.
    fn decided(&self, key: i64) -> bool {
        match self.last_bar {
            Some(last) if self.last_scheduled => key <= last,
            Some(last) => {
                let prog = self.kernel.prog;
                self.kernel.label_on(&prog.decision_cal, key).is_some_and(|l| l <= last)
            }
            None => false,
        }
    }

    /// The tuples the stream carried so far beside the ones the run on
    /// rows reads: the delivered answers' rows (ERRATA E-157) and, in a
    /// session on levels, the rows of the buckets sent as rows and the
    /// withdrawals (L-10.3). An event's seq less them is its seq in the
    /// stream that run reads.
    fn beside(&self) -> u64 {
        let delivered: u64 = self.kernel.stores.iter().skip(self.kernel.prog.relations.len()).map(|s| s.inserted).sum();
        delivered + self.kernel.session_extra
    }

    /// A barrier, and what it recorded dropped again when the run halts in
    /// it on what is behind its window (`RunResult::cut_back`): the rows of
    /// that bar are the run's made again with its whole history.
    fn barrier(&mut self, res: &Cal, label: i64, at: i64) -> Result<(), RunError> {
        let recorded = self.result.recorded();
        let closed = self.close_bar(res, label, at);
        if matches!(closed, Err(RunError::BehindWindow(_))) {
            self.result.cut_back(&recorded);
        }
        closed
    }

    fn close_bar(&mut self, res: &Cal, label: i64, at: i64) -> Result<(), RunError> {
        if *res != self.kernel.prog.decision_cal {
            return Ok(());
        }
        // Outside the run's window a bar is data only.
        if self.kernel.cfg.start.map(|s| label < s).unwrap_or(false) || self.kernel.cfg.end.map(|e| label > e).unwrap_or(false) {
            return Ok(());
        }
        let arrived = std::time::Instant::now();
        self.settle_late()?;
        let started = arrived;
        if self.decided_once {
            self.exec.fill(&mut self.kernel, label, &mut self.result)?;
        }
        self.exec.open_bar(&mut self.kernel, label, &mut self.result)?;
        self.kernel.stats.fill_secs += started.elapsed().as_secs_f64();
        let started = std::time::Instant::now();
        let mut by_equity = self.kernel.decide_at(label, &mut self.result)?;
        self.kernel.stats.decide_secs += started.elapsed().as_secs_f64();
        let started = std::time::Instant::now();
        if let Some(source) = self.control.as_ref().and_then(|c| c.take_flatten()) {
            by_equity = self.flatten(label, by_equity, source);
        }
        // Live, a bar evaluated past its deadline is late (K-6.3): its
        // decisions are sent flagged, or dropped under `late reject`.
        if let Some(lag) = self.live.as_mut() {
            let d = lag.live.clock.now() - at;
            lag.bars += 1;
            lag.max = lag.max.max(d);
            lag.sum += d as i128;
            if d > lag.live.deadline {
                lag.late += 1;
                self.result.late_bars.insert(label);
                if self.kernel.cfg.late_reject {
                    for (sym, ds) in std::mem::take(&mut by_equity) {
                        for (decision, rule) in ds {
                            self.result.emit(
                                super::RunEvent::new(
                                    label,
                                    Some(sym),
                                    super::EventKind::Dropped {
                                        decided: label,
                                        decision,
                                        reason: "late".into(),
                                    },
                                )
                                .rule(rule),
                            );
                        }
                    }
                }
            }
        }
        self.exec.on_decisions(&mut self.kernel, label, &by_equity, &mut self.result)?;
        self.kernel.stats.exec_secs += started.elapsed().as_secs_f64();
        // The invariants after the executor's take (K-3.3, K-4.2).
        let started = std::time::Instant::now();
        let working = self.exec.working();
        let at = self.kernel.now;
        self.invariants.check(&mut self.kernel, self.exec.book(), &working, self.exec.expected(), &mut self.result, label, at)?;
        self.kernel.stats.inv_secs += started.elapsed().as_secs_f64();
        // Bucketed by time, eviction costs only what it drops: every bar,
        // keeping the last few decision bars' entries.
        // The observed relations at this bar, before the stores are trimmed.
        if let Some(acc) = &mut self.ledger_acc {
            let started = std::time::Instant::now();
            let prog = self.kernel.prog;
            super::outputs::observe_bar(prog, &mut self.kernel, self.last_bar, label, acc)?;
            self.kernel.stats.observe_secs += started.elapsed().as_secs_f64();
        }
        // A read behind the window whose halt a caller took for no answer:
        // the run asked to halt on such a read goes no further (E-180).
        if self.kernel.cfg.halt_behind_window && self.kernel.stats.horizon_misses > 0 {
            return Err(RunError::BehindWindow(format!(
                "a read at the bar {} was {}: the rows and results it needed are no longer held{}",
                time::format_timestamp(label),
                abt_wire::BEHIND_WINDOW,
                super::MAKE_IT_WHOLE
            )));
        }
        self.recent.push_back(label);
        if self.recent.len() > 4 {
            self.recent.pop_front();
        }
        // With the stores trimmed, the memo of a run whose price relation
        // is derived is kept as far back as the executor reads: its
        // volatility window reads that relation at its own last bars, and
        // behind the eviction's cutoff it would be answered as absent
        // (`Kernel::behind_horizon`). The year a bucket's horizon used to
        // be covered it; the calendar's own length does not (ERRATA E-183).
        let executor_floor = if self.kernel.cfg.trim_stores { self.exec.retention_floor(&self.kernel) } else { None };
        // What a read of an entity can reach behind the horizon, derived at
        // every label up to this bar before the eviction keeps of it each
        // entity's latest tuples (ERRATA E-184).
        self.kernel.keep_entities(label);
        let keep_from = self.recent.front().copied().unwrap_or(label);
        let memo_from = match executor_floor {
            Some(floor) if self.kernel.price_is_derived() => keep_from.min(floor),
            _ => keep_from,
        };
        self.kernel.evict_memo(label, memo_from);
        if let Some(floor) = executor_floor {
            self.kernel.trim_stores(label, floor);
        }
        // A read behind what the window kept, met where it could not be
        // refused (a store's block, a halt a warm-up swallowed), halts the
        // run at the bar that made it (ERRATA E-183).
        if let Some(e) = self.kernel.behind_reach() {
            return Err(e);
        }
        // A bar level read off its labels (ERRATA E-222).
        if let Some(e) = self.kernel.off_level_read() {
            return Err(e);
        }
        self.decided_once = true;
        self.last_bar = Some(label);
        self.last_scheduled = self.kernel.decides_at(label);
        self.ran_decision = true;
        self.bars_since_checkpoint += 1;
        let spent = arrived.elapsed().as_secs_f32();
        self.kernel.stats.barrier_secs.push(spent);
        // A decision barrier: a bar of the schedule and, under a
        // session-offset clock, one some instrument's clock strikes at.
        if self.last_scheduled && self.kernel.clock_syms_at(label).is_none_or(|syms| !syms.is_empty()) {
            self.kernel.stats.decision_barrier_secs.push(spent);
        }
        if let Some(source) = self.control.as_ref().and_then(|c| c.halt_requested()) {
            self.result.emit(super::RunEvent::new(
                label,
                None,
                super::EventKind::Control {
                    action: "halt_all".into(),
                    source: source.clone(),
                },
            ));
            return Err(RunError::Risk {
                t: label,
                rule: "(kill switch)".into(),
                decision: "(halt_all)".into(),
                message: format!("the kill switch halted the run after its barrier at {} ({})", time::format_timestamp(label), source),
            });
        }
        Ok(())
    }

    /// `flatten_all` (K-6.5): the bar's decisions give way to a closing
    /// decision on every position the book holds and every instrument with
    /// an order working, each a decision of the run (logged, then limited
    /// and sent like the program's, its rule `NO_RULE`). The program's own
    /// decisions at the bar are dropped, naming why.
    fn flatten(&mut self, label: i64, by_equity: BTreeMap<Sym, Vec<(Decision, usize)>>, source: String) -> BTreeMap<Sym, Vec<(Decision, usize)>> {
        self.result.emit(super::RunEvent::new(label, None, super::EventKind::Control { action: "flatten_all".into(), source }));
        for (sym, ds) in by_equity {
            for (decision, rule) in ds {
                self.result.emit(
                    super::RunEvent::new(
                        label,
                        Some(sym),
                        super::EventKind::Dropped {
                            decided: label,
                            decision,
                            reason: "flatten_all: the kill switch closes every position".into(),
                        },
                    )
                    .rule(rule),
                );
            }
        }
        let mut closing: BTreeSet<Sym> = self.exec.book().map(|b| b.positions.keys().copied().collect()).unwrap_or_default();
        closing.extend(self.exec.working());
        let mut out: BTreeMap<Sym, Vec<(Decision, usize)>> = BTreeMap::new();
        for sym in closing {
            let close = Decision::single(Ctor::HoldQuantity, sym, 0.0, super::value::Order::default());
            self.result
                .emit(super::RunEvent::new(label, Some(sym), super::EventKind::Decision { decision: close.clone() }).rule(crate::check::NO_RULE));
            out.entry(sym).or_default().push((close, crate::check::NO_RULE));
        }
        out
    }

    /// With the stores trimmed, what the tuples received late since the
    /// last decision barrier dropped, derived again in the order of the
    /// bars before anything reads it (`Kernel::rederive_late`), and the
    /// observed relations' rows of the bars from the earliest such tuple's
    /// on read again: the run that keeps its history reads every bar's
    /// rows once it has ended, with the tuple (E-181). At a decision
    /// barrier before the bar is filled and decided, and before the run
    /// ends. What is derived again may read behind the horizon where no
    /// constant bounds the read (a name's previous row, a `rows` window's
    /// bars): a read there answered with nothing is a result the run can
    /// no longer derive, whatever `Kernel::recomputable` allowed, and the
    /// run halts on it as on a tuple that function refuses.
    pub(crate) fn settle_late(&mut self) -> Result<(), RunError> {
        let missed = self.kernel.stats.horizon_misses;
        let Some((from, mut behind)) = self.kernel.rederive_late() else { return Ok(()) };
        // The bars observed are the bars the executor recorded.
        if let (Some(acc), true) = (&mut self.ledger_acc, self.result.bars.last().copied() == self.last_bar) {
            let started = std::time::Instant::now();
            let prog = self.kernel.prog;
            match super::outputs::observe_again(prog, &mut self.kernel, &self.result.bars, from, acc) {
                Err(RunError::BehindWindow(_)) => behind = true,
                other => other?,
            }
            self.kernel.stats.observe_secs += started.elapsed().as_secs_f64();
        }
        if behind || self.kernel.stats.horizon_misses > missed {
            return Err(Kernel::late_behind(
                from,
                "what the bars from it on read behind the run's horizon is no longer held, so they cannot be derived again",
            ));
        }
        Ok(())
    }

    /// The stream ended: close every open bucket (finer first) and let the
    /// executor finish. Returns the run and the kernel (for `explain`).
    pub fn finish(mut self) -> Result<(RunResult, Kernel<'p>), RunError> {
        if self.halted {
            return Err(RunError::Internal("the fold halted on an earlier event".into()));
        }
        if !self.decided_once {
            return Err(self.kernel.no_bars());
        }
        self.settle_late()?;
        self.exec.finish(&mut self.kernel, &mut self.result);
        if let Some(lag) = &self.live {
            if lag.bars > 0 && lag.late as f64 > lag.live.fraction * lag.bars as f64 {
                self.result.warnings.push(super::RunWarning {
                    bias: "latency".into(),
                    message: format!(
                        "{} of {} decision bars were evaluated more than {:.3} s after their barrier (the lag was {:.3} s at most, {:.3} s on average): their decisions are {}",
                        lag.late,
                        lag.bars,
                        lag.live.deadline as f64 / 1e9,
                        lag.max as f64 / 1e9,
                        lag.sum as f64 / lag.bars as f64 / 1e9,
                        if self.kernel.cfg.late_reject { "dropped (`late reject`)" } else { "flagged late (`late send`)" }
                    ),
                });
            }
        }
        // A commission per contract or on notional was charged: the costs
        // are not neglected, whatever the per-share fields say.
        if self.result.costs.commissions > 0.0 {
            self.result.warnings.retain(|w| w.bias != "transaction-cost neglect");
        }
        self.result.stats = self.kernel.stats();
        self.result.coverage = self.kernel.coverage();
        self.result.literal_counts = self.kernel.literal_counts().to_vec();
        self.result.plan = self.kernel.plan_label().to_string();
        crate::contract::check::postconditions(&mut self.result, self.kernel.prog, self.kernel.cfg.initial_cash, false);
        Ok((self.result, self.kernel))
    }
}

#[cfg(test)]
mod resident_tests {
    use super::*;

    #[test]
    fn a_status_field_in_kb_is_read_as_mb() {
        let status = "Name:\tabt\nVmHWM:\t 3670016 kB\nVmRSS:\t  524288 kB\n";
        assert_eq!(status_mb(status, "VmRSS:"), Some(512.0));
        assert_eq!(status_mb(status, "VmHWM:"), Some(3584.0));
        assert_eq!(status_mb(status, "VmSwap:"), None);
        assert_eq!(status_mb("VmRSS:\tmany kB\n", "VmRSS:"), None);
        // Whatever this machine gives is of a running process, and the
        // present size is not above the peak.
        let (now, peak) = resident_mb();
        assert!(now.is_none_or(|m| m > 0.0) && peak.is_none_or(|m| m > 0.0));
        if let (Some(now), Some(peak)) = (now, peak) {
            assert!(now <= peak);
        }
    }
}
