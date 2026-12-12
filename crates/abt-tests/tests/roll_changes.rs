//! Theorem L-7.7 (08-levels): a root's table of contracts kept at its
//! changes (`Roll::changes`) answers the simulator what the whole table
//! does. Held on generated tables with bars that repeat, receipts in and
//! out of order, and contracts and adjustments that hold for runs: at
//! every bar and every barrier the entry that holds has the whole table's
//! contract and adjustment, a run's first barrier measures a roll against
//! an entry of the same values, and a walk of barriers charges the same
//! rolls. And the two entries the rule must keep, each alone.

use abt_kernel::kernel::bind::Roll;
use abt_kernel::kernel::Sym;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// What the simulator reads of an entry: its contract and its adjustment.
type Held = (Sym, u64);

fn held(r: &Roll) -> Held {
    (r.contract, r.adjustment.to_bits())
}

/// A barrier of the simulator over a root's table (`SimExecutor::rolls`):
/// the entry that holds at `t` as received by `now`, and the roll charged,
/// from the entry seen at the barrier before (at a run's first barrier,
/// from the one before an entry at the bar itself) when its contract is
/// another.
fn barrier(table: &[Roll], seen: &mut Option<usize>, t: i64, now: i64) -> (Option<Held>, Option<(Held, Held)>) {
    let Some((i, at)) = Roll::at(table, t, now) else { return (None, None) };
    let j = match seen.replace(i) {
        Some(j) => j,
        None if at.t == t && i > 0 => i - 1,
        None => return (Some(held(at)), None),
    };
    let before = &table[j];
    (Some(held(at)), (j != i && before.contract != at.contract).then(|| (held(before), held(at))))
}

/// A table sorted by bar: bars that repeat, receipts at the bar, a little
/// after it, or unrelated to it, values that hold for runs.
fn table(rng: &mut Rng) -> Vec<Roll> {
    let n = 1 + rng.below(14) as usize;
    let receipts = rng.below(3);
    let adjustments = [0.0, 4.0, -0.0, f64::NAN];
    let (mut contract, mut adjustment) = (1 as Sym, 0.0f64);
    let mut bars: Vec<i64> = (0..n).map(|_| rng.below(10) as i64).collect();
    bars.sort_unstable();
    bars.iter()
        .map(|&t| {
            if rng.below(4) == 0 {
                contract = 1 + rng.below(3) as Sym;
            }
            if rng.below(5) == 0 {
                adjustment = adjustments[rng.below(4) as usize];
            }
            let r = match receipts {
                0 => t,
                1 => t + rng.below(3) as i64,
                _ => rng.below(12) as i64,
            };
            Roll { t, r, contract, adjustment }
        })
        .collect()
}

#[test]
fn a_table_kept_at_its_changes_answers_the_simulator_what_the_whole_does() {
    let mut rng = Rng(5);
    let (mut entries, mut kept_entries, mut rolls) = (0usize, 0usize, 0usize);
    for case in 0..4_000 {
        let whole = table(&mut rng);
        let mut kept = whole.clone();
        Roll::changes(&mut kept);
        entries += whole.len();
        kept_entries += kept.len();
        // Every bar and every barrier, as a run's first barrier reads it.
        for t in -1..=11 {
            for now in -1..=15 {
                let (a, b) = (barrier(&whole, &mut None, t, now), barrier(&kept, &mut None, t, now));
                assert_eq!(a, b, "case {} at {} as of {}: {:?} kept as {:?}", case, t, now, whole, kept);
            }
        }
        // Walks of barriers: every bar, every other, every third, each
        // receiving what came up to it, a bar later, or everything.
        for step in 1..=3 {
            for lag in [0, 1, 100] {
                let (mut sa, mut sb) = (None, None);
                for t in (0..=11).step_by(step) {
                    let (a, b) = (barrier(&whole, &mut sa, t, t + lag), barrier(&kept, &mut sb, t, t + lag));
                    assert_eq!(a, b, "case {} walking by {} at {} lag {}: {:?} kept as {:?}", case, step, t, lag, whole, kept);
                    rolls += a.1.is_some() as usize;
                }
            }
        }
        // Every contract the whole holds is one the kept table holds (the
        // scope of a root is its contracts, E-99).
        let contracts = |v: &[Roll]| v.iter().map(|r| r.contract).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(contracts(&whole), contracts(&kept));
    }
    assert!(kept_entries * 10 < entries * 9 && rolls > 10_000, "{} of {} entries kept, {} rolls", kept_entries, entries, rolls);
}

/// A minute store's table: one entry a bar, received at its bar, the
/// contract changing at a roll. Its changes are the rolls.
#[test]
fn a_minute_table_is_kept_at_its_rolls() {
    let mut whole: Vec<Roll> = (0..100_000i64)
        .map(|t| Roll {
            t,
            r: t,
            contract: 1 + (t / 30_000) as Sym,
            adjustment: (3 - t / 30_000) as f64,
        })
        .collect();
    Roll::changes(&mut whole);
    assert_eq!(whole.iter().map(|r| (r.t, r.contract)).collect::<Vec<_>>(), vec![(0, 1), (30_000, 2), (60_000, 3), (90_000, 4)]);
}

/// The two entries that repeat the one before them and are kept. One
/// received before its predecessor: a barrier between the two receipts
/// holds it and not the predecessor. One at its predecessor's bar: a run's
/// first barrier at that bar measures a roll against the entry before the
/// one that holds, which is the predecessor and not the bar before.
#[test]
fn an_entry_received_earlier_or_at_the_same_bar_is_kept() {
    let roll = |t: i64, r: i64, contract: Sym| Roll { t, r, contract, adjustment: 0.0 };
    let mut early = vec![roll(0, 5, 1), roll(1, 1, 1)];
    Roll::changes(&mut early);
    assert_eq!(early.len(), 2);
    assert_eq!(Roll::at(&early, 1, 1).map(|(_, r)| r.t), Some(1));

    let mut same_bar = vec![roll(0, 0, 2), roll(1, 1, 1), roll(1, 2, 1)];
    Roll::changes(&mut same_bar);
    assert_eq!(same_bar.len(), 3);
    assert_eq!(barrier(&same_bar, &mut None, 1, 2), (Some((1, 0f64.to_bits())), None));
}
