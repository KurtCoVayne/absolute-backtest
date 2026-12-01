//! What a run's window can reach (ERRATA E-183). A run with a `start`
//! decides nothing before its first decision bar, so a tuple keyed before
//! the earliest bar any read made from that bar on can land at is never
//! read: the fold drops it at its door (`Fold::step_inner`). The earliest
//! bar is found per relation, over the graph of the program's reads: every
//! relation is read at the window's first decision bar at the earliest (the
//! decision, the observations, a query after the run), the executor reads
//! the bars of that bar's bucket, and a rule evaluated at a bar reads each
//! atom of its body no earlier than the bar its temporal literals step back
//! to (`prev`, `lag`, a window, a bucket, a session, an as-of read within a
//! bucket), each step taken on the calendar's own labels. The bound of a
//! relation is the least over every path to it.
//!
//! A relation has no bound (it is kept whole) when some read of it has no
//! earliest bar: a `rows` window (its rows are counted, not dated: the walk
//! goes back until enough of them are anchored), an as-of read without a
//! bucket, a lookback that is no literal and no parameter, a key that is
//! bound from the data, a temporally recursive relation (its chain goes back
//! to each entity's first row), the corporate actions the executor reads
//! from the start, and every relation of a program with options.
//!
//! The same calendar facts give the memo's horizon of a bucket, a session
//! and a `prev` (`Kernel::build`): the longest one the schedule holds.
//!
//! Inside the window the same graph bounds what the retention horizon may
//! drop (`Kernel::held_reach`, `Reads::Held`): the earliest bar a read made
//! from a bar on can land at over every chain of reads, not the longest
//! single lookback. A relation read only through another rule's `lag` is
//! derived at the earlier bar when that rule asks, and reads its own window
//! from there: the rows are kept back to the sum.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use super::hash::FxHashMap;
use super::{time, Kernel, Sym, Value};
use crate::ir::*;

/// The bar no read reaches: a relation bounded by it is kept whole.
pub(crate) const WHOLE: i64 = i64::MIN;

/// A relation nothing has read yet, in a reach followed from one relation
/// (`Kernel::reach_from`): its rules are not evaluated.
const UNREAD: i64 = i64::MAX;

/// Where a bound is read from (ERRATA E-183).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reads {
    /// From the window's first decision bar, nothing evaluated before it:
    /// what the fold may leave out of the stream. A `rows` window is cold
    /// there and walks back as far as its instrument's rows go, an as-of
    /// read without a bucket finds a key however old, and a recursion goes
    /// back to its first row: their relations are whole.
    Window,
    /// From a bar inside the window: what the retention horizon may drop
    /// behind it. The run has evaluated the bars before, so a `rows` window
    /// is fed forward from the rows its group keeps (the horizon counts
    /// its rows from the latest bar), an as-of read behind the horizon is
    /// answered from the latest row kept of each identity, and a
    /// recursion's own chain from the latest tuple kept of each entity
    /// (E-126): none of them steps back here. A key a rule takes from a
    /// tuple (an entity's previous row) is not followed either: the
    /// horizon keeps a week of slack for it, as it always did. A `prev` on
    /// a calendar each instrument has of its own is followed only to the
    /// reads that what is kept per entity does not answer (ERRATA E-184,
    /// `rule_reads`).
    Held,
}

/// The calendars a bound is read from: every label of every calendar over
/// the whole dataset, and every instrument's sessions (open, label), both
/// known when the run is bound.
pub(crate) struct Calendars<'a> {
    pub schedule: &'a HashMap<Cal, BTreeSet<i64>>,
    pub sessions: &'a FxHashMap<Sym, Arc<Vec<(i64, i64)>>>,
}

impl Calendars<'_> {
    /// The sessions of the instruments that have one labelled at or after
    /// `x`, each with the index of that session: an instrument whose
    /// sessions all ended before `x` is evaluated at no bar from `x` on.
    fn live_at(&self, x: i64) -> impl Iterator<Item = (&[(i64, i64)], usize)> + '_ {
        self.sessions.values().filter_map(move |v| {
            let i = v.partition_point(|(_, l)| *l < x);
            (i < v.len()).then_some((v.as_slice(), i))
        })
    }

    /// The earliest label `prev` binds from a bar at or after `x` on the
    /// calendar `c`: the label before `x`, per instrument on the sessions
    /// calendar.
    pub fn prev(&self, c: &Cal, x: i64) -> i64 {
        if x == WHOLE {
            return WHOLE;
        }
        let mut lo = x;
        if c.per_entity() {
            for (v, i) in self.live_at(x) {
                if i > 0 {
                    lo = lo.min(v[i - 1].1);
                }
            }
        }
        match self.schedule.get(c) {
            Some(d) => {
                if let Some(&p) = d.range(..x).next_back() {
                    lo = lo.min(p);
                }
            }
            None if !c.per_entity() => return WHOLE,
            None => {}
        }
        lo
    }

    /// The earliest label `lag` binds from a bar at or after `x`: the
    /// latest label at or before `x - d`.
    pub fn lag(&self, c: &Cal, x: i64, d: Duration) -> i64 {
        if x == WHOLE {
            return WHOLE;
        }
        let at = time::sub_duration(x, d);
        let mut lo = at.min(x);
        if c.per_entity() {
            for (v, _) in self.live_at(x) {
                let i = v.partition_point(|(_, l)| *l <= at);
                if i > 0 {
                    lo = lo.min(v[i - 1].1);
                }
            }
        }
        match self.schedule.get(c) {
            Some(labels) => {
                if let Some(&p) = labels.range(..=at).next_back() {
                    lo = lo.min(p);
                }
            }
            None if !c.per_entity() => return WHOLE,
            None => {}
        }
        lo
    }

    /// The earliest bar of a `window[D]` from a bar at or after `x`.
    pub fn window(&self, x: i64, d: Duration) -> i64 {
        if x == WHOLE {
            return WHOLE;
        }
        time::sub_duration(x, d).min(x)
    }

    /// The earliest base bar of the bucket of `c` holding a bar at or after
    /// `x`: the bar after the label before `x`; of an instrument's session
    /// on the sessions calendar, the bar after its open. The first bucket of
    /// a calendar begins with the data.
    pub fn bucket(&self, c: &Cal, x: i64) -> i64 {
        if x == WHOLE {
            return WHOLE;
        }
        if c.per_entity() {
            return self.session(x);
        }
        match self.schedule.get(c).and_then(|d| d.range(..x).next_back()) {
            Some(&p) => p.saturating_add(1).min(x),
            None => WHOLE,
        }
    }

    /// The earliest base bar of an instrument's session holding, or
    /// labelled, a bar at or after `x`.
    pub fn session(&self, x: i64) -> i64 {
        if x == WHOLE {
            return WHOLE;
        }
        let mut lo = x;
        for (v, i) in self.live_at(x) {
            lo = lo.min(v[i].0.saturating_add(1));
        }
        lo
    }

    /// The earliest key an as-of read within the bucket of `c` finds from a
    /// bar at or after `x` (`Kernel::asof_floor`): the bar after the label
    /// before; with no label before, the read has no floor.
    pub fn asof_bucket(&self, c: &Cal, x: i64) -> i64 {
        if x == WHOLE {
            return WHOLE;
        }
        let mut lo = x;
        if c.per_entity() {
            for (v, i) in self.live_at(x) {
                if i == 0 {
                    return WHOLE;
                }
                lo = lo.min(v[i - 1].1.saturating_add(1));
            }
        }
        match self.schedule.get(c) {
            Some(d) => match d.range(..x).next_back() {
                Some(&p) => lo.min(p.saturating_add(1)),
                None => WHOLE,
            },
            None if !c.per_entity() => WHOLE,
            None => lo,
        }
    }

    /// The longest bucket of `c` the schedule holds, in nanoseconds: the
    /// widest step between two labels, the first bucket measured from the
    /// first base bar; on the sessions calendar the longest session. `None`
    /// when the calendar has no label to measure.
    pub fn longest_bucket(&self, c: &Cal) -> Option<i64> {
        if c.per_entity() {
            return self.longest_session();
        }
        let labels = self.schedule.get(c)?;
        let first = *labels.first()?;
        let base = self.schedule.get(&Cal::Base).and_then(|b| b.first().copied()).unwrap_or(first);
        let mut widest = first.saturating_sub(base.min(first));
        let mut before = first;
        for &l in labels.iter().skip(1) {
            widest = widest.max(l - before);
            before = l;
        }
        Some(widest)
    }

    /// The longest session of any instrument, from its open to its label.
    pub fn longest_session(&self) -> Option<i64> {
        self.sessions.values().flat_map(|v| v.iter().map(|(open, label)| label - open)).max()
    }

    /// The widest step `prev` takes on `c`: between two labels of the
    /// schedule (on the sessions calendar, of the union of every
    /// instrument's sessions; an instrument's own sessions only when the
    /// schedule holds none).
    pub fn longest_step(&self, c: &Cal) -> Option<i64> {
        let step = |labels: &mut dyn Iterator<Item = i64>| -> Option<i64> {
            let mut before = labels.next()?;
            let mut widest = 0;
            for l in labels {
                widest = widest.max(l - before);
                before = l;
            }
            Some(widest)
        };
        let global = self.schedule.get(c).and_then(|d| step(&mut d.iter().copied()));
        if !c.per_entity() {
            return global;
        }
        // On a calendar each instrument has of its own, the step of the
        // union of their sessions: an instrument's own step across an
        // absence reaches its last session, which a read behind the horizon
        // finds among what is kept per entity (ERRATA E-184); the longest
        // absence of any instrument is no horizon of every other.
        global.or_else(|| self.sessions.values().filter_map(|v| step(&mut v.iter().map(|(_, l)| *l))).max())
    }
}

/// Every literal of a rule body, those of its aggregates' conjunctions and
/// of its case guards with it.
fn literals(body: &[Literal]) -> Vec<&Literal> {
    let mut out = Vec::new();
    let mut stack: Vec<&Literal> = body.iter().rev().collect();
    while let Some(lit) = stack.pop() {
        out.push(lit);
        match lit {
            Literal::Agg { conj, .. } => stack.extend(conj.iter().rev()),
            Literal::Case { branches, .. } => stack.extend(branches.iter().rev().flat_map(|b| b.guard.iter().rev())),
            _ => {}
        }
    }
    out
}

fn var_of(t: &Term) -> Option<&str> {
    match t {
        Term::Var(v, _) => Some(v.as_str()),
        _ => None,
    }
}

/// Lowers a time variable's earliest bar to `to`; whether it moved.
fn lower_var(lower: &mut HashMap<String, i64>, v: &str, to: i64) -> bool {
    match lower.get_mut(v) {
        Some(slot) if to < *slot => {
            *slot = to;
            true
        }
        Some(_) => false,
        None => {
            lower.insert(v.to_string(), to);
            true
        }
    }
}

fn lower_term(lower: &mut HashMap<String, i64>, t: &Term, to: i64) -> bool {
    var_of(t).is_some_and(|v| lower_var(lower, v, to))
}

impl Kernel<'_> {
    /// A lookback written as a literal or bound to a parameter.
    fn static_duration(&self, unit: &str, e: &Expr) -> Option<Duration> {
        match e {
            Expr::Lit(Lit::Duration(d), _) => Some(*d),
            Expr::Param(p, _) => match self.params.get(&(unit.to_string(), p.clone())) {
                Some(Value::Dur(d)) => Some(**d),
                _ => None,
            },
            _ => None,
        }
    }

    /// The earliest key an as-of read at a bar at or after `at` finds:
    /// within a bucket, the bucket's first bar. A read with no floor (no
    /// bucket, or the first bucket of its calendar) finds a key however
    /// old: no bar before the window opens; held, the bar itself, since
    /// behind the horizon it is answered from the latest row the trim kept
    /// of each identity (`Store::trim_before`).
    fn asof_key(&self, cals: &Calendars, at: Option<i64>, within: Option<&Cal>, held: bool) -> i64 {
        let Some(b) = at else { return WHOLE };
        let floor = within.map_or(WHOLE, |c| cals.asof_bucket(c, b));
        if held && floor == WHOLE {
            b
        } else {
            floor
        }
    }

    /// The calendar a builtin steps on: its argument's (`Kernel::term_cal`).
    fn stepping_cal(&self, ri: usize, t: &Term) -> Cal {
        if let Some(c) = var_of(t).and_then(|v| self.prog.var_cals.get(ri).and_then(|m| m.get(v))) {
            return c.clone();
        }
        self.prog.infos[ri].cal.clone()
    }

    /// What the rule `ri` reads when it is evaluated at a bar at or after
    /// `x`: each relation of its body with the earliest key the read can
    /// have. A time variable is bounded when the head's key reaches it
    /// through the rule's temporal literals; a key that is none of those is
    /// bound from the data and has no bound.
    fn rule_reads(&self, cals: &Calendars, ri: usize, head_key: usize, x: i64, mode: Reads) -> Vec<(usize, i64)> {
        let rule = &self.prog.rules[ri];
        let held = mode == Reads::Held;
        let lits = literals(&rule.body);
        // Held, the step back on a calendar each instrument has of its own
        // crosses an instrument's absence to its last session, however long
        // ago. It is not followed to what is answered there per entity
        // (ERRATA E-184): a relation kept per entity, from the latest tuples
        // kept of the entity, and a stored relation read at that session,
        // from the latest row kept of each of its identities, none of which
        // is later than the session when the instrument had no row since.
        // It is followed to every other read (`own`): an as-of read of a
        // stored relation, whose series may go on through the absence (a
        // tick size; the latest row kept is then later than the session),
        // and a derived relation kept whole or not at all.
        let crosses = held && lits.iter().any(|l| matches!(l, Literal::Builtin(Builtin::Prev { t, .. }, _) if self.stepping_cal(ri, t).per_entity()));
        let lowered = |follow_own: bool| -> HashMap<String, i64> {
            let mut lower: HashMap<String, i64> = HashMap::new();
            match rule.head.terms.get(head_key).and_then(var_of) {
                Some(v) if x != WHOLE => {
                    lower.insert(v.to_string(), x);
                }
                _ => {}
            }
            self.lower_vars(cals, ri, &lits, &mut lower, held, follow_own);
            lower
        };
        let lower = lowered(!held);
        let own = if crosses { Some(lowered(true)) } else { None };
        // The earliest bar of the variable `v` a read of `id` is keyed at:
        // `exact` for a read at a key (an atom), as against an as-of read; a
        // stored relation with no entity has nothing kept per entity.
        let bar_of = |id: usize, exact: bool, v: &str| -> Option<i64> {
            let info = &self.rels[id];
            let per_entity = self.entity_kept.get(id).copied().unwrap_or(false) || (exact && info.stored && !info.entity_positions.is_empty());
            match &own {
                Some(own) if !per_entity => own.get(v).copied(),
                _ => lower.get(v).copied(),
            }
        };
        // Held, a key the rule takes from a tuple (an entity's previous
        // row, `prev_row`; an ex-date) is not followed: it has no earliest
        // bar, and the horizon has always kept its week of slack for it
        // and no more (E-126, E-134).
        let from_a_tuple = |var: Option<&str>, key: Option<i64>| held && x != WHOLE && var.is_some() && key.is_none();
        let mut reads: HashMap<usize, i64> = HashMap::new();
        let mut read = |id: usize, key: Option<i64>| {
            let to = key.unwrap_or(WHOLE);
            let slot = reads.entry(id).or_insert(i64::MAX);
            *slot = (*slot).min(to);
        };
        for lit in &lits {
            match lit {
                Literal::Atom(a) | Literal::Neg(a) | Literal::Top { atom: a, .. } => {
                    let Some(&id) = self.rel_ids.get(&a.name) else { continue };
                    let var = a.terms.get(self.rels[id].key_pos).and_then(var_of);
                    let key = var.and_then(|v| bar_of(id, true, v));
                    if from_a_tuple(var, key) {
                        continue;
                    }
                    read(id, key);
                }
                Literal::AsOf { atom, at: when, within_bucket, .. } => {
                    let Some(&id) = self.rel_ids.get(&atom.name) else { continue };
                    let at = var_of(when).and_then(|v| bar_of(id, false, v));
                    if from_a_tuple(var_of(when), at) {
                        continue;
                    }
                    read(id, Some(self.asof_key(cals, at, within_bucket.as_ref(), held)));
                }
                _ => {}
            }
        }
        reads.into_iter().collect()
    }

    /// The earliest bar of each time variable of a rule's body, lowered from
    /// what `lower` holds through its temporal literals (`rule_reads`), with
    /// the step back on a calendar each instrument has of its own followed
    /// only when `follow_own` says so.
    fn lower_vars(&self, cals: &Calendars, ri: usize, lits: &[&Literal], lower: &mut HashMap<String, i64>, held: bool, follow_own: bool) {
        let rule = &self.prog.rules[ri];
        let at = |lower: &HashMap<String, i64>, t: &Term| var_of(t).and_then(|v| lower.get(v).copied());
        // The literals are in the written order, not the order they are
        // solved in: every pass lowers what the last one bound.
        for _ in 0..=lits.len() {
            let mut changed = false;
            for lit in lits {
                match lit {
                    Literal::Builtin(Builtin::Prev { t, t1 }, _) => {
                        if let Some(b) = at(lower, t) {
                            let c = self.stepping_cal(ri, t);
                            if c.per_entity() && !follow_own {
                                continue;
                            }
                            changed |= lower_term(lower, t1, cals.prev(&c, b));
                        }
                    }
                    Literal::Builtin(Builtin::Lag { t, n, t1 }, _) => {
                        if let Some(b) = at(lower, t) {
                            let to = match self.static_duration(&rule.unit, n) {
                                Some(d) => cals.lag(&self.stepping_cal(ri, t), b, d),
                                None => WHOLE,
                            };
                            changed |= lower_term(lower, t1, to);
                        }
                    }
                    Literal::Builtin(Builtin::SessionOf { t, s, .. }, _) => {
                        if let Some(b) = at(lower, t) {
                            changed |= lower_term(lower, s, b);
                        }
                    }
                    Literal::Window { var, kind, base, dur, .. } => {
                        if let Some(b) = at(lower, base) {
                            let to = match kind {
                                WindowKind::Window | WindowKind::Prior => match self.static_duration(&rule.unit, dur) {
                                    Some(d) => cals.window(b, d),
                                    None => WHOLE,
                                },
                                // Held, a `rows` window is fed forward bar by
                                // bar from the rows its group keeps: it reads
                                // the bar it is evaluated at, and the horizon
                                // counts its rows from the latest bar.
                                WindowKind::Rows | WindowKind::PriorRows if held => b,
                                WindowKind::Rows | WindowKind::PriorRows => WHOLE,
                                WindowKind::Bucket(c) => cals.bucket(c, b),
                                WindowKind::Session => cals.session(b),
                            };
                            changed |= lower_term(lower, var, to);
                        }
                    }
                    Literal::AsOf { atom, at: when, within_bucket, .. } => {
                        let to = self.asof_key(cals, at(lower, when), within_bucket.as_ref(), held);
                        if let Some(key) = self.rel_ids.get(&atom.name).and_then(|&id| atom.terms.get(self.rels[id].key_pos)) {
                            changed |= lower_term(lower, key, to);
                        }
                    }
                    Literal::Assign { var, expr: Expr::Var(from, _), .. } => {
                        if let Some(&b) = lower.get(from.as_str()) {
                            changed |= lower_var(lower, var, b);
                        }
                    }
                    _ => {}
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// The earliest key each relation can be read at by a run whose window
    /// opens at `start`, in relation order (`WHOLE` for a relation with no
    /// bound); empty when the window bounds none, which is every run
    /// without a decision bar at or after `start` and every program with
    /// options. `executor_reads` are the relations the executor reads by
    /// name (`Executor::reads_stores`): read over the first decision bar's
    /// bucket. A function of the program, the binding's calendars and the
    /// window alone (E-133).
    pub(crate) fn window_floors(&self, start: i64, executor_reads: &[String]) -> Vec<i64> {
        let cals = Calendars {
            schedule: &self.schedule,
            sessions: &self.sessions,
        };
        let dcal = &self.prog.decision_cal;
        let Some(first) = self.schedule.get(dcal).and_then(|d| d.range(start..).next().copied()) else {
            return Vec::new();
        };
        if self.has_options {
            return Vec::new();
        }
        let n = self.prog.relations.len().min(self.rels.len());
        // Every relation is read at the first decision bar at the earliest:
        // by the decision, by an observation, by a warm-up or a query.
        let mut floor = vec![first; self.rels.len()];
        // The answers the data layer delivers are not the stream's tuples.
        for f in floor.iter_mut().skip(n) {
            *f = WHOLE;
        }
        // The executor reads the fine bars of the decision bar's bucket.
        let bucket = if *dcal == Cal::Base { first } else { cals.bucket(dcal, first) };
        let mut by_name: Vec<usize> = executor_reads.iter().filter_map(|name| self.rel_ids.get(name).copied()).collect();
        by_name.extend(
            [self.price_rel, self.volume_rel, self.open_rel.map(|r| r.0), self.high_rel.map(|r| r.0), self.low_rel.map(|r| r.0)]
                .into_iter()
                .flatten(),
        );
        by_name.extend(self.rel_ids.get("close").copied());
        for id in by_name {
            if id < n {
                floor[id] = floor[id].min(bucket);
            }
        }
        // The actions are read from the start (a dividend's ex-date, a
        // delisting met at the first bar), a recursion back to its first row.
        for id in [self.split_rel, self.dividend_rel, self.delisted_rel, self.special_dividend_rel].into_iter().flatten() {
            floor[id] = WHOLE;
        }
        for &id in &self.recursive_rels {
            floor[id] = WHOLE;
        }
        let floor = self.settle(&cals, floor, Reads::Window);
        if floor.iter().all(|&f| f == WHOLE) {
            return Vec::new();
        }
        floor
    }

    /// The least over every path of reads, from the bars `floor` gives each
    /// relation (`UNREAD`: none, until a rule that is evaluated reads it):
    /// a pass lowers each relation read by a rule of a relation the last
    /// pass lowered. Without a cycle that steps back the passes end within
    /// the relations' count; a relation still lowered after that is on
    /// such a cycle, and has no bound.
    fn settle(&self, cals: &Calendars, mut floor: Vec<i64>, mode: Reads) -> Vec<i64> {
        let n = self.prog.relations.len().min(self.rels.len());
        let mut pass = 0;
        loop {
            let mut changed = false;
            for q in 0..n {
                if floor[q] == UNREAD {
                    continue;
                }
                let key = self.rels[q].key_pos;
                for &ri in &self.rels[q].rules {
                    if ri >= self.prog.rules.len() {
                        continue;
                    }
                    for (r, to) in self.rule_reads(cals, ri, key, floor[q], mode) {
                        // Inside the window a recursion's own chain is the
                        // memo's: the latest tuple kept of each entity.
                        if mode == Reads::Held && r == q && self.recursive_rels.contains(&q) {
                            continue;
                        }
                        if to < floor[r] {
                            floor[r] = if pass > n + 2 { WHOLE } else { to };
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
            pass += 1;
        }
        floor
    }

    /// The earliest bar a read made from the bar `t` on can land at inside
    /// the window, over every chain of the program's reads and every
    /// relation (`Reads::Held`): what the retention horizon keeps back to.
    /// `WHOLE` when some chain has no earliest bar. Never later for an
    /// earlier `t`: every step back is monotone in the bar it is taken from.
    pub(crate) fn held_reach(&self, t: i64) -> i64 {
        let n = self.prog.relations.len().min(self.rels.len());
        self.held_floors(t)[..n].iter().copied().min().unwrap_or(t)
    }

    /// Per relation, the earliest bar it is read at along those chains,
    /// every relation being read at `t` (`held_reach` is the least of
    /// them): a derivation of the relation at or after that bar reads no
    /// earlier than `held_reach(t)`.
    pub(crate) fn held_floors(&self, t: i64) -> Vec<i64> {
        let cals = Calendars {
            schedule: &self.schedule,
            sessions: &self.sessions,
        };
        self.settle(&cals, vec![t; self.rels.len()], Reads::Held)
    }

    /// The earliest bar a derivation of `rel` at the bar `key` reads, over
    /// the chains of reads from that one relation there (`Reads::Held`):
    /// what `held_reach` is for every relation at the bar decided, for a
    /// relation asked for at a key no chain from that bar leads to (a key a
    /// rule took from a tuple, `Kernel::reads_dropped`). `WHOLE` when a
    /// chain has no earliest bar.
    pub(crate) fn reach_from(&self, rel: usize, key: i64) -> i64 {
        let cals = Calendars {
            schedule: &self.schedule,
            sessions: &self.sessions,
        };
        let n = self.prog.relations.len().min(self.rels.len());
        let mut floor = vec![UNREAD; self.rels.len()];
        if let Some(f) = floor.get_mut(rel) {
            *f = key;
        }
        let floor = self.settle(&cals, floor, Reads::Held);
        floor[..n].iter().copied().filter(|f| *f != UNREAD).min().unwrap_or(key)
    }

    /// The reads that have no earliest bar inside the window, each as the
    /// relation read and the relation whose rule reads it: with one, the
    /// retention horizon drops nothing (`held_reach` is `WHOLE`).
    pub fn unbounded_reads(&self, t: i64) -> Vec<(String, String)> {
        let cals = Calendars {
            schedule: &self.schedule,
            sessions: &self.sessions,
        };
        let n = self.prog.relations.len().min(self.rels.len());
        let floor = self.settle(&cals, vec![t; self.rels.len()], Reads::Held);
        let mut out = Vec::new();
        for (q, &at) in floor.iter().enumerate().take(n) {
            for &ri in &self.rels[q].rules {
                if ri >= self.prog.rules.len() || at == WHOLE {
                    continue;
                }
                for (r, to) in self.rule_reads(&cals, ri, self.rels[q].key_pos, at, Reads::Held) {
                    if to == WHOLE && !(r == q && self.recursive_rels.contains(&q)) {
                        out.push((self.rels[r].name.clone(), self.rels[q].name.clone()));
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The relations an entity can be read at behind the horizon (ERRATA
    /// E-184), per relation in relation order: `behind` those a rule reads
    /// at a key no step from the head's bar dates -- as of a bar with no
    /// bucket, or within a bucket of a calendar each instrument has of its
    /// own; at a key a rule takes from a tuple (an entity's previous row);
    /// at a bar of a `rows` window, which a group fed again after its
    /// entity's absence solves over the absence; at a `prev` on a calendar
    /// each instrument has of its own (it crosses the instrument's absence);
    /// and at any key bound from those -- and `walked`, the derived ones of
    /// them read as of a bar with no floor, whose walk back finds the key an
    /// entity's previous row is read at. A pass over the program's rules,
    /// read as written: a time variable is dated when the head's key reaches
    /// it through `prev`, `lag`, `session_of`, a calendar window, an as-of
    /// read within a bucket of a calendar of all instruments, or a copy.
    pub(crate) fn reads_behind(&self) -> (Vec<bool>, Vec<bool>) {
        let n = self.rels.len();
        let (mut behind, mut walked) = (vec![false; n], vec![false; n]);
        for (ri, rule) in self.prog.rules.iter().enumerate() {
            let Some(&head) = self.rel_ids.get(&rule.head.name) else { continue };
            let lits = literals(&rule.body);
            let mut dated: std::collections::HashSet<&str> = std::collections::HashSet::new();
            if let Some(v) = rule.head.terms.get(self.rels[head].key_pos).and_then(var_of) {
                dated.insert(v);
            }
            for _ in 0..=lits.len() {
                let mut changed = false;
                for lit in &lits {
                    let (from, to): (Option<&Term>, Option<&Term>) = match lit {
                        Literal::Builtin(Builtin::Prev { t, t1 }, _) if !self.stepping_cal(ri, t).per_entity() => (Some(t), Some(t1)),
                        Literal::Builtin(Builtin::Lag { t, t1, .. }, _) => (Some(t), Some(t1)),
                        Literal::Builtin(Builtin::SessionOf { t, s, .. }, _) => (Some(t), Some(s)),
                        Literal::Window { var, kind, base, .. } if !matches!(kind, WindowKind::Rows | WindowKind::PriorRows) => (Some(base), Some(var)),
                        Literal::AsOf { atom, at, within_bucket: Some(c), .. } if !c.per_entity() => (Some(at), self.rel_ids.get(&atom.name).and_then(|&id| atom.terms.get(self.rels[id].key_pos))),
                        _ => (None, None),
                    };
                    if let (Some(a), Some(b)) = (from.and_then(var_of), to.and_then(var_of)) {
                        if dated.contains(a) && dated.insert(b) {
                            changed = true;
                        }
                    }
                    if let Literal::Assign { var, expr: Expr::Var(from, _), .. } = lit {
                        if dated.contains(from.as_str()) && dated.insert(var.as_str()) {
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
            for lit in &lits {
                match lit {
                    Literal::Atom(a) | Literal::Neg(a) | Literal::Top { atom: a, .. } => {
                        if let Some(&id) = self.rel_ids.get(&a.name) {
                            let key = a.terms.get(self.rels[id].key_pos).and_then(var_of);
                            behind[id] |= key.is_some_and(|k| !dated.contains(k));
                        }
                    }
                    Literal::AsOf { atom, within_bucket, .. } => {
                        if let Some(&id) = self.rel_ids.get(&atom.name) {
                            behind[id] |= within_bucket.as_ref().is_none_or(|c| c.per_entity());
                            if within_bucket.is_none() && !self.rels[id].stored {
                                walked[id] = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        (behind, walked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000_000_000;
    const DAY: i64 = 24 * 60 * MIN;

    /// Three days of minute bars from 09:31 to 16:00, a Friday, the Monday
    /// after and the Tuesday, with their `minutes(30)` labels.
    fn minutes() -> HashMap<Cal, BTreeSet<i64>> {
        let (mut base, mut m30) = (BTreeSet::new(), BTreeSet::new());
        for day in [0, 3, 4] {
            let open = day * DAY + 570 * MIN;
            for m in 1..=390 {
                base.insert(open + m * MIN);
                if m % 30 == 0 {
                    m30.insert(open + m * MIN);
                }
            }
        }
        HashMap::from([(Cal::Base, base), (Cal::Minutes(30), m30)])
    }

    #[test]
    fn a_minutes_bucket_is_as_long_as_its_calendars_longest_step_not_a_year() {
        let (schedule, sessions) = (minutes(), FxHashMap::default());
        let cals = Calendars {
            schedule: &schedule,
            sessions: &sessions,
        };
        // The bucket labelled 10:00 on Monday begins after Friday's 16:00.
        let over_the_weekend = 3 * DAY - 390 * MIN + 30 * MIN;
        assert_eq!(cals.longest_bucket(&Cal::Minutes(30)), Some(over_the_weekend));
        assert_eq!(cals.longest_step(&Cal::Minutes(30)), Some(over_the_weekend));
        assert!(over_the_weekend < 366 * DAY);
        // A calendar the schedule does not hold has no measure.
        assert_eq!(cals.longest_bucket(&Cal::Minutes(45)), None);
    }

    #[test]
    fn a_step_back_lands_on_the_calendars_own_labels() {
        let (schedule, sessions) = (minutes(), FxHashMap::default());
        let cals = Calendars {
            schedule: &schedule,
            sessions: &sessions,
        };
        let monday_open = 3 * DAY + 570 * MIN;
        let friday_close = 570 * MIN + 390 * MIN;
        let m30 = Cal::Minutes(30);
        // From Monday's first half hour: the label before is Friday's last,
        // and the bucket's first bar the one after it.
        assert_eq!(cals.prev(&m30, monday_open + 30 * MIN), friday_close);
        assert_eq!(cals.bucket(&m30, monday_open + 30 * MIN), friday_close + 1);
        assert_eq!(cals.asof_bucket(&m30, monday_open + 30 * MIN), friday_close + 1);
        // A lag of a day from Monday noon finds no label on Sunday: the
        // latest before it is Friday's close.
        let day = Duration { months: 0, days: 1, nanos: 0 };
        assert_eq!(cals.lag(&m30, monday_open + 150 * MIN, day), friday_close);
        assert_eq!(cals.window(monday_open + 150 * MIN, day), monday_open + 150 * MIN - DAY);
        // The first bucket of a calendar begins with the data, and a
        // relation kept whole stays whole through every step.
        assert_eq!(cals.bucket(&m30, 570 * MIN + 30 * MIN), WHOLE);
        assert_eq!(cals.prev(&m30, WHOLE), WHOLE);
        assert_eq!(cals.window(WHOLE, day), WHOLE);
    }
}
