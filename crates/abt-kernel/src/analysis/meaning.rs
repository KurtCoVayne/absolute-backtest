//! Warnings on programs that check and run and do not mean what they say
//! (compiler design, 3.10): A014, a `lag` by a clock duration on a session
//! label, which steps whole sessions (E-232); A015, an equity program whose
//! universe is the store's whole population and which never reads index
//! membership, a survivorship bias (E-236). Both are syntactic: they read
//! the checked rules and the calendars the elaborator inferred, and change
//! no plan and no result.

use std::collections::BTreeSet;

use super::Warning;
use crate::check::Program;
use crate::ir::*;

/// Every literal of a body, those inside an aggregation group and a case
/// guard included.
fn each_literal<'a>(body: &'a [Literal], f: &mut dyn FnMut(&'a Literal)) {
    for l in body {
        f(l);
        match l {
            Literal::Agg { conj, .. } => each_literal(conj, f),
            Literal::Case { branches, .. } => branches.iter().for_each(|b| each_literal(&b.guard, f)),
            _ => {}
        }
    }
}

/// The durations a `lag`'s length can take: a literal, or a parameter's
/// default and the bounds of its declared range.
fn durations(prog: &Program, unit: &str, n: &Expr) -> Vec<Duration> {
    let of = |l: &Lit| match l {
        Lit::Duration(d) => Some(*d),
        _ => None,
    };
    match n {
        Expr::Lit(l, _) => of(l).into_iter().collect(),
        Expr::Param(p, _) => match prog.param(unit, p) {
            Some(p) => {
                let mut out: Vec<Duration> = of(&p.value).into_iter().collect();
                if let Some((lo, hi)) = &p.range {
                    out.extend(of(lo));
                    out.extend(of(hi));
                }
                out
            }
            None => vec![],
        },
        _ => vec![],
    }
}

/// Warning A014 (E-232): `lag(S, d, S0)` with S a session label, bound by
/// `session_of` or on a sessions calendar, and d a duration with a clock
/// part. The sessions calendar holds only the labels (each session's last
/// bar), so the lag is the latest label at or before S − d: for any clock
/// duration shorter than a session that is the session before, the same
/// for `1min` as for `8h`, never a time d before the close. A whole number
/// of days or months is the form that steps sessions by the calendar
/// (`lag(S, 1d)`, the session a day back) and is not warned.
pub fn session_lags(prog: &Program) -> Vec<Warning> {
    let mut out = Vec::new();
    for (ri, rule) in prog.rules.iter().enumerate() {
        let cals = prog.var_cals.get(ri);
        let mut labels: BTreeSet<&str> = BTreeSet::new();
        each_literal(&rule.body, &mut |l| {
            if let Literal::Builtin(Builtin::SessionOf { s: Term::Var(s, _), .. }, _) = l {
                labels.insert(s.as_str());
            }
        });
        each_literal(&rule.body, &mut |l| {
            let Literal::Builtin(Builtin::Lag { t: Term::Var(v, _), n, .. }, span) = l else { return };
            let why = if labels.contains(v.as_str()) {
                "bound by `session_of`".to_string()
            } else {
                match cals.and_then(|m| m.get(v)).filter(|c| c.is_sessions()) {
                    Some(c) => format!("on `{}`", prog.cal_name(c)),
                    None => return,
                }
            };
            let Some(d) = durations(prog, &rule.unit, n).into_iter().find(|d| d.nanos != 0) else { return };
            out.push(Warning {
                code: "A014".into(),
                rule: Some(prog.rule_label(ri)),
                span: span.to_string(),
                message: format!(
                    "`{lit}` steps whole sessions: `{v}` is a session label ({why}), the session's last bar, and `lag` binds the latest label at or before {v} - {d}, which for a duration with a clock part is an earlier session's label (`lag({v}, 1min)` and `lag({v}, 8h)` are both the session before), never a time {d} before the close. A time within the session is `T1 in session(T, [a, b))`, offsets from the session's open (`[15h, 22h)`); the session of the bar {d} back is `lag(T, {d}, T0), session_of(A, T0, S0)`",
                    lit = l.describe(),
                    v = v,
                    why = why,
                    d = d,
                ),
                bundle_relative: false,
                note: false,
            });
        });
    }
    out
}

/// A rule of the universe that names its instrument: a ticker in the head,
/// `A = "SPY"`, or the instrument's ticker compared with a literal.
fn names_its_instrument(rule: &Rule) -> bool {
    let a = match rule.head.terms.first() {
        Some(Term::Lit(Lit::Entity(_) | Lit::Str(_), _)) => return true,
        Some(Term::Var(a, _)) => a,
        _ => return false,
    };
    let literal = |e: &Expr| matches!(e, Expr::Lit(Lit::Entity(_) | Lit::Str(_), _));
    let var = |e: &Expr| matches!(e, Expr::Var(v, _) if v == a);
    let mut named = false;
    each_literal(&rule.body, &mut |l| match l {
        Literal::Assign { var: v, expr, .. } if v == a && literal(expr) => named = true,
        Literal::Cmp { op: CmpOp::Eq, lhs, rhs, .. } if (var(lhs) && literal(rhs)) || (literal(lhs) && var(rhs)) => named = true,
        Literal::Atom(at) if at.name == "ticker" && matches!(at.terms.first(), Some(Term::Var(v, _)) if v == a) && matches!(at.terms.last(), Some(Term::Lit(..))) => named = true,
        _ => {}
    });
    named
}

/// The atom a literal reads, when it reads one.
fn atom_of(l: &Literal) -> Option<&Atom> {
    match l {
        Literal::Atom(a) | Literal::Neg(a) | Literal::Top { atom: a, .. } | Literal::AsOf { atom: a, .. } => Some(a),
        _ => None,
    }
}

/// Warning A015 (E-236): an equity program whose universe ranges over the
/// instruments the store holds (no instruments table, no ticker in every
/// universe rule, a decision of an instrument no ticker names) and no rule the
/// run derives reads `member`. A store whose population is chosen by an
/// index (every name ever in it over the store's span, each with its whole
/// history) then puts a future member in the universe years before it
/// joins: a survivorship bias, which the program states nowhere. A store
/// whose population is no index's leaves the program right; the warning
/// says what to add where it is not.
pub fn survivorship(prog: &Program, demanded: &BTreeSet<String>) -> Option<Warning> {
    if prog.class != "equity" {
        return None;
    }
    // The instruments the program names (an instruments table, a ticker in
    // the data block) are its universe.
    if !prog.instruments.is_empty() || prog.demand.instruments_where.iter().any(|(k, _)| matches!(k.as_str(), "root" | "symbol" | "ticker")) {
        return None;
    }
    let universe: Vec<usize> = prog.rules_for("universe");
    if !universe.is_empty() && universe.iter().all(|&i| names_its_instrument(&prog.rules[i])) {
        return None;
    }
    // Every decision names its ticker, a literal or a parameter's.
    let decides = prog.rules_for("decide");
    let named = |unit: &str, t: Option<&Term>| match t {
        Some(Term::Lit(Lit::Entity(_) | Lit::Str(_), _)) => true,
        Some(Term::Param(p, _)) => prog.param(unit, p).is_some_and(|p| matches!(p.value, Lit::Entity(_) | Lit::Str(_))),
        _ => false,
    };
    if !decides.is_empty()
        && decides.iter().all(|&i| match prog.rules[i].head.terms.get(1) {
            Some(Term::Ctor(_, subs, _)) => named(&prog.rules[i].unit, subs.first()),
            _ => false,
        })
    {
        return None;
    }
    // A rule the run derives that reads membership, gate or exclusion.
    let reads_member = prog.rules.iter().any(|r| {
        if r.head.name != "universe" && r.head.name != "decide" && !demanded.contains(&r.head.name) {
            return false;
        }
        let mut found = false;
        each_literal(&r.body, &mut |l| {
            if atom_of(l).is_some_and(|a| a.name == "member" || a.name.starts_with("member@")) {
                found = true;
            }
        });
        found
    });
    if reads_member {
        return None;
    }
    let (rule, span) = match universe.first() {
        Some(&i) => (Some(prog.rule_label(i)), prog.rules[i].span.to_string()),
        None => (None, Span::default().to_string()),
    };
    Some(Warning {
        code: "A015".into(),
        rule,
        span,
        message: "the universe ranges over every equity the store holds and no rule reads `member`: where the store's population is an index's members over its whole span (every name ever in the S&P 500, each with its full history), the universe holds a future member years before it joins, a survivorship bias. Gate the universe on membership as of the bar, `universe(A, T) :- listed(A, T), traded@base(A, T), member(A, T, \"SPX\").` with `need lists \"SPX\"`, or name the instruments the program trades".into(),
        bundle_relative: false,
        note: false,
    })
}
