//! R7 and R9 (compiler design, 4.9; 08-levels, L-4 and L-7): the level
//! rewrites. They change no rule's meaning and no literal of the normal
//! form; they change what a read is answered from, and the log shows each.
//!
//! * **R7, level recognition.** A read of a bar relation that is a
//!   bucket's summary on the decision calendar (a rule's aggregate literal,
//!   an accessor of the execution) becomes a read of the level's row in a
//!   store of the kernel's. Law: Theorem L-6.1, a closed bucket's summary
//!   is its level's row, bit for bit, under the guards G1 to G5 the data
//!   layer proves at bind.
//! * **R9, stream projection.** A bar relation every reader of which reads
//!   a level is not carried at the base: its tuples are counted in the
//!   stream's order and not sent. Law: Proposition L-7.1, every event sent
//!   keeps its place in the order (ERRATA E-220).
//!
//! * **R8, level composition.** An aggregate over a relation that is a
//!   level's view reads the level's rows: five rows of a three-minute
//!   level for a fifteen-minute accumulation, and no row of the base. Law:
//!   Proposition L-9.1, the level's rows are the view's tuples, so the
//!   window over them is the window as written; where the window is a
//!   union of the level's buckets and the summaries compose (L-9.2), it is
//!   the coarser level's row.
//!
//! * **R10, a bucket's last bar.** The universe's view on a coarser
//!   calendar, written as the count of a bucket's bars at which the
//!   universe holds, ranges over the bucket's last bar where the universe
//!   holds on in every bucket (`analysis::levels::universe_holds_on`). Law:
//!   Proposition L-9.3, such a universe holds at a bar of a bucket exactly
//!   when it holds at the last.
//!
//! The measure is the number of readers of base rows: R7 lowers it by one
//! a read, R9 by none (it removes a relation of the stream), R8 and R10 by
//! none (they change which bars a derived relation is read at), and none
//! raises it, so the pass runs once.

use crate::analysis::levels::{LevelFacts, Verdict};
use crate::check::Program;

use super::RewriteLog;

/// Log R7 for every level read and R9 for every relation read only
/// through levels. `true` when an entry was written.
pub fn levels(prog: &Program, facts: &LevelFacts, log: &mut RewriteLog) -> bool {
    let rows_readers = |facts: &LevelFacts| facts.relations.iter().flat_map(|r| r.readers.iter()).count();
    let mut left = rows_readers(facts);
    let before = log.entries.len();
    for r in &facts.relations {
        for x in &r.readers {
            let Some(l) = &x.level else { continue };
            let rule = match x.at {
                Some((ri, _)) => prog.rule_label(ri),
                None => x.who.clone(),
            };
            let was = match x.at {
                Some(_) => x.what.clone(),
                None => format!("{}: {}({}) over bucket({})", x.what, l.function, r.relation, l.calendar),
            };
            log.push(
                "R7",
                &rule,
                &x.span,
                was,
                format!("{}  [level ({}, {}, {})]", l.store, l.relation, l.calendar, l.function),
                "L-6.1: a closed bucket's summary is its level's row, under the guards G1 to G5 proved at bind",
                [left, left - 1],
            );
            left -= 1;
        }
    }
    for c in &facts.compositions {
        let window = c.window.split_once(" in ").map(|(_, w)| w).unwrap_or(c.window.as_str());
        log.push(
            "R8",
            &c.who,
            &c.span,
            c.what.clone(),
            format!(
                "{} over {} of {}  [{} of level ({}, {}, {})]",
                c.function, window, c.over.store, c.function, c.over.relation, c.over.calendar, c.over.function
            ),
            "L-9.1: an aggregate over a level's view reads the level's rows and no row of the base",
            [left, left],
        );
    }
    for r in facts.relations.iter().filter(|r| r.verdict == Verdict::Levels) {
        let mut stores: Vec<&str> = r.readers.iter().filter_map(|x| x.level.as_ref()).map(|l| l.store.as_str()).collect();
        stores.sort_unstable();
        stores.dedup();
        log.push(
            "R9",
            &r.relation,
            &r.span,
            format!("stream carries `{}` {}", r.relation, facts.base),
            format!("stream counts `{}` and carries {} on `{}`", r.relation, stores.join(", "), facts.decision),
            "L-7.1: a relation read only through levels is counted in the stream's order and not sent, so every event keeps its seq",
            [left, left],
        );
    }
    for l in &facts.last_bars {
        log.push(
            "R10",
            &l.who,
            &l.span,
            l.what.clone(),
            format!("universe(A, T1), T1 the last bar of bucket({}, T)", l.calendar),
            "L-9.3: a universe that holds on in every bucket holds at a bar of a bucket exactly when it holds at the last",
            [left, left],
        );
    }
    log.entries.len() > before
}
