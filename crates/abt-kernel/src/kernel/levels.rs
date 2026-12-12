//! Bar levels (08-levels, L-5; ERRATA E-222). An executor reads a bar
//! relation at a decision bar through the kernel's accessors (`bar_price`,
//! `bar_volume`, `bar_open`, `bar_high`, `bar_low`), which fold the base
//! bars of the decision bucket: the last price, the summed volume, the
//! first open, the highest high, the lowest low. Each is the summary of a
//! level (the relation's column, the decision calendar, the function), and
//! the data layer's pass answers it (D-6, a bucket window). Where the pass
//! proves the guards of L-3 over the relation's rows (no row received after
//! its bucket's barrier, one row an instrument and bar, no null, and for a
//! maximum or a minimum no value the order leaves out), the answers are
//! delivered in the stream (E-157) into a store of the kernel's and the
//! accessor reads the answer at the bar: the same number, bit for bit
//! (Theorem L-6.1), from one row a bucket and not one a base bar.

use crate::ir::{Cal, Kind, Lit, Term};
use crate::Program;

/// What an executor reads of a bar through the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role {
    Price,
    Volume,
    Open,
    High,
    Low,
}

impl Role {
    pub const ALL: [Role; 5] = [Role::Price, Role::Volume, Role::Open, Role::High, Role::Low];

    /// The summary of the role over a bucket: the function the accessor
    /// folds the bucket's base bars with, as the pass names it.
    pub fn function(self) -> &'static str {
        match self {
            Role::Price => "last",
            Role::Volume => "sum",
            Role::Open => "first",
            Role::High => "max",
            Role::Low => "min",
        }
    }

    /// Whether the accessor's fold and the pass's agree only over values
    /// the order holds (L-3, G5): a maximum or minimum folded from its
    /// first value is the one folded from an infinity unless every value
    /// is a NaN, and a zero of either sign is one value to `<`.
    pub fn ordered(self) -> bool {
        matches!(self, Role::High | Role::Low)
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

/// The name of the kernel's stored relation holding a role's level of a
/// relation: no relation of a program can be named so.
pub fn level_name(relation: &str, role: Role) -> String {
    format!("level.{}.{}", relation, role.function())
}

/// The bar relations a run's executor may read through the accessors over
/// a decision bucket, by role: the price and volume relations the
/// execution names (else `close` and `volume`) and the price's companions,
/// each a stored primitive on the base calendar, when the decision
/// calendar is another. A relation on the decision calendar is read at the
/// bar itself and has no level; a derived price relation is a rule's, and
/// its windows are the rules' own literals.
pub fn candidates(prog: &Program, price: Option<&str>, volume: Option<&str>) -> Vec<(Role, String)> {
    if prog.decision_cal == Cal::Base {
        return Vec::new();
    }
    let named = [
        (Role::Price, price.unwrap_or("close")),
        (Role::Volume, volume.unwrap_or("volume")),
        (Role::Open, "open"),
        (Role::High, "high"),
        (Role::Low, "low"),
    ];
    named
        .into_iter()
        .filter(|(_, name)| {
            prog.relations
                .get(*name)
                .is_some_and(|sig| matches!(sig.kind, Kind::Primitive { .. }) && sig.cal == Cal::Base && sig.native.is_none() && sig.args.iter().any(|a| a.ty.is_entity()))
        })
        .map(|(role, name)| (role, name.to_string()))
        .collect()
}

/// Whether a decision of the program can fill inside the bar's range: at
/// the open, or on a limit or a stop (the default order kind, or an order
/// named in a decide rule's head). Such a fill reads the bar's open, high
/// and low; no other does.
pub fn orders_fill_in_the_bar(prog: &Program) -> bool {
    fn names(t: &Term) -> bool {
        match t {
            Term::Ctor(c, subs, _) => matches!(c.as_str(), "moo" | "moo_moc" | "limit" | "stop") || subs.iter().any(names),
            Term::Lit(Lit::Label(s) | Lit::Str(s), _) => matches!(s.as_str(), "moo" | "moo_moc" | "limit" | "stop"),
            // A bare order kind in a head is a parameter term (check/rule.rs).
            Term::Param(p, _) => matches!(p.as_str(), "moo" | "moo_moc" | "limit" | "stop"),
            _ => false,
        }
    }
    matches!(prog.default_order.as_str(), "moo" | "moo_moc") || prog.rules.iter().filter(|r| r.head.name == "decide").any(|r| r.head.terms.iter().any(names))
}
