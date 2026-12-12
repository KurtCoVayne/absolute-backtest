//! Level demand (08-levels, L-4). A program asks its bars at a base
//! resolution and decides on a calendar; when the calendar is coarser, a
//! reader of a bar relation reads either a *level* of it (the relation's
//! column, a calendar, a summary: the last close of the session, the summed
//! volume of the week) or its rows. This pass lists, for every bar relation
//! asked at the base, who reads it and as what:
//!
//! * a rule's aggregate over a bucket of the decision calendar at the
//!   rule's own label reads the level the aggregate names (the literals
//!   `pushdown::deliverable` admits, a bar view's rule among them);
//! * the execution reads a bar through the kernel's accessors, each a
//!   level (`kernel::levels::Role`): the last price, the summed volume, the
//!   first open, the highest high, the lowest low of the decision bucket;
//! * every other read is of the rows: an atom at the bar, a window the
//!   data layer's pass cannot answer closed, an observation.
//!
//! A relation whose every reader reads a level is not carried at the base:
//! the data layer answers each level one row an instrument and decision
//! bar, and the stream counts the relation's tuples without sending them
//! (L-7.1; ERRATA E-220, E-222). The verdict here is the plan; the run
//! keeps it where the data proves each level's guards (L-3) and reads the
//! rows where it does not, with the same results either way (Theorem
//! L-6.1). Warning A012 states the verdict; rewrites R7 and R9 show it in
//! the rewritten form's log (`rewrite::levels`).

use std::collections::{BTreeMap, BTreeSet};

use crate::check::Program;
use crate::ir::{Builtin, Cal, CmpOp, Expr, Kind, Literal, Mode, Rule, Term, WindowKind};
use crate::kernel::levels::{self as bars, Role};
use crate::kernel::pushdown::{self, Shape};

use super::Warning;

/// A level: a stored relation's column summarised over the buckets of a
/// calendar (Definition L-2.3), with the kernel's store its rows come to.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Level {
    pub relation: String,
    pub calendar: String,
    pub function: String,
    pub store: String,
}

/// One reader of a bar relation.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Reader {
    /// A rule's label, `execution` or `observe`.
    pub who: String,
    /// The rule and the literal of its body, when a rule reads.
    pub at: Option<(usize, usize)>,
    pub span: String,
    /// The read: the literal as written, or the accessor in words.
    pub what: String,
    /// The level read; `None` for a read of the rows.
    pub level: Option<Level>,
    /// Why the rows are read, when they are.
    pub rows: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Verdict {
    /// Every reader reads a level: the base rows are not carried.
    Levels,
    /// A reader reads the rows: they stay in the stream.
    Rows,
    /// Nothing reads the relation.
    Unread,
}

impl Verdict {
    pub fn text(self) -> &'static str {
        match self {
            Verdict::Levels => "levels",
            Verdict::Rows => "rows",
            Verdict::Unread => "unread",
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct RelationLevels {
    pub relation: String,
    pub span: String,
    pub readers: Vec<Reader>,
    pub verdict: Verdict,
}

/// An aggregate over a level's rows (08-levels, L-9): a window over a
/// relation that is a level's view, the one rule of a delivered literal.
/// The window reads the level's rows and no row of the base: five rows of
/// a three-minute level where the minutes hold fifteen.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Composition {
    pub who: String,
    pub at: (usize, usize),
    pub span: String,
    /// The literal as written.
    pub what: String,
    pub function: String,
    /// The window, as written (`T1 in rows[5] min 1`).
    pub window: String,
    /// The relation the window reads, and the level it is.
    pub view: String,
    pub over: Level,
}

/// The level demand of a program: empty when it decides on its base
/// calendar, where every bar is read at the calendar it is asked at.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct LevelFacts {
    /// The resolution the bars are asked at (`@1m`).
    pub base: String,
    /// The decision calendar's name.
    pub decision: String,
    pub relations: Vec<RelationLevels>,
    /// The aggregates over levels' rows.
    pub compositions: Vec<Composition>,
    /// The universe's views on coarser calendars read at each bucket's
    /// last bar (L-9.3).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub last_bars: Vec<LastBar>,
}

/// A view of the universe on a coarser calendar that is read at each
/// bucket's last bar (08-levels, L-9.3). The checker writes the view as a
/// count of the bucket's bars at which the universe holds; where every
/// rule of the universe, once it holds at a bar of a bucket, holds at
/// every later bar of it (`universe_holds_on`), a bucket has such a bar
/// exactly when its last bar is one (Proposition L-9.3), and the view's
/// window ranges over that bar alone.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct LastBar {
    /// The view (`universe@session`) and its calendar's name.
    pub relation: String,
    pub calendar: String,
    /// The view's rule, and its label and text as written.
    pub rule: usize,
    pub who: String,
    pub what: String,
    pub span: String,
    /// Whether a rule of the universe reads `session_of`: the kernel then
    /// keeps the view as written unless each instrument's sessions are
    /// apart (guard G6).
    pub sessions: bool,
}

impl LevelFacts {
    pub fn relation(&self, name: &str) -> Option<&RelationLevels> {
        self.relations.iter().find(|r| r.relation == name)
    }

    /// The relations whose every reader reads a level.
    pub fn on_levels(&self) -> Vec<&str> {
        self.relations.iter().filter(|r| r.verdict == Verdict::Levels).map(|r| r.relation.as_str()).collect()
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        for r in &self.relations {
            out.push_str(&format!("  {}  [{}]\n", r.relation, r.verdict.text()));
            for x in &r.readers {
                let at = match x.at {
                    Some((_, li)) => format!("{} literal {}", x.who, li + 1),
                    None => x.who.clone(),
                };
                match (&x.level, &x.rows) {
                    (Some(l), _) => out.push_str(&format!("    {} on {}  <- {}: {}  -> {}\n", l.function, l.calendar, at, x.what, l.store)),
                    (None, why) => out.push_str(&format!("    rows  <- {}: {}  ({})\n", at, x.what, why.as_deref().unwrap_or("read at the bar"))),
                }
            }
        }
        for c in &self.compositions {
            out.push_str(&format!(
                "  {} literal {}: {} over `{}`, the level ({}, {}, {})\n",
                c.who,
                c.at.1 + 1,
                c.function,
                c.view,
                c.over.relation,
                c.over.calendar,
                c.over.function
            ));
        }
        out
    }
}

/// Where a rule's atom stands: at the bar, or in the conjunction of the
/// rule's aggregate literal with the pushdown's verdict on it.
enum Place<'a> {
    Bar,
    Window(&'a Result<Shape, String>),
}

/// The level demand of a checked program.
pub fn levels(prog: &Program) -> LevelFacts {
    let decision = prog.cal_name(&prog.decision_cal);
    let mut facts = LevelFacts {
        base: prog.base.to_string(),
        decision: decision.clone(),
        relations: Vec::new(),
        compositions: Vec::new(),
        last_bars: last_bars(prog),
    };
    if prog.decision_cal == Cal::Base {
        return facts;
    }
    // The aggregate literals the stream can deliver (E-157), else why not.
    let windows: BTreeMap<(usize, usize), Result<Shape, String>> = pushdown::eligibilities(prog)
        .into_iter()
        .map(|(at, e)| (at, e.and_then(|s| pushdown::deliverable(&s, prog).map(|()| s))))
        .collect();
    let unknown: Result<Shape, String> = Err("an aggregate inside another literal".into());
    // Every atom of every rule, with its place (walked as the kernel's
    // `relations_read` walks them).
    let mut reads: Vec<(usize, usize, &str, Place)> = Vec::new();
    for (ri, rule) in prog.rules.iter().enumerate() {
        for (li, top) in rule.body.iter().enumerate() {
            let place = || match top {
                Literal::Agg { .. } => Place::Window(windows.get(&(ri, li)).unwrap_or(&unknown)),
                _ => Place::Bar,
            };
            let mut stack: Vec<&Literal> = vec![top];
            while let Some(lit) = stack.pop() {
                let atom = match lit {
                    Literal::Atom(a) | Literal::Neg(a) => Some(a),
                    Literal::AsOf { atom, .. } | Literal::Top { atom, .. } => Some(atom),
                    Literal::Agg { conj, .. } => {
                        stack.extend(conj.iter());
                        None
                    }
                    Literal::Case { branches, .. } => {
                        stack.extend(branches.iter().flat_map(|b| b.guard.iter()));
                        None
                    }
                    _ => None,
                };
                if let Some(a) = atom {
                    reads.push((ri, li, a.name.as_str(), place()));
                }
            }
        }
    }
    // A product of two stored relations (`pushdown::product_of`) that only
    // delivered windows read: its one rule's reads of its factors are those
    // windows' reads.
    let product_of = |place: &Place| match place {
        Place::Window(Ok(s)) => s.factor.as_ref().map(|f| f.product.clone()),
        _ => None,
    };
    let named: BTreeSet<String> = reads.iter().filter_map(|(_, _, _, place)| product_of(place)).collect();
    let products: BTreeSet<String> = named
        .into_iter()
        .filter(|q| reads.iter().all(|(_, _, name, place)| name != q || product_of(place).as_deref() == Some(q.as_str())))
        .collect();
    let level_of = |relation: &str, s: &Shape, at: (usize, usize), function: String| Level {
        relation: relation.to_string(),
        calendar: match &s.window {
            crate::ir::WindowKind::Bucket(c) => prog.cal_name(c),
            _ => decision.clone(),
        },
        function,
        store: pushdown::delivered_name(prog, at.0, at.1),
    };
    // The relations that are a level's view: the one rule of a delivered
    // literal over a stored relation; and the aggregates over their rows.
    let views: BTreeMap<&str, Level> = windows
        .iter()
        .filter_map(|(&(ri, li), w)| match w {
            Ok(s) if s.factor.is_none() => {
                let head = prog.rules[ri].head.name.as_str();
                (prog.rules_for(head).len() == 1).then(|| (head, level_of(&s.relation, s, (ri, li), s.function.clone())))
            }
            _ => None,
        })
        .collect();
    for (ri, rule) in prog.rules.iter().enumerate() {
        for (li, lit) in rule.body.iter().enumerate() {
            let Literal::Agg { agg, conj, .. } = lit else { continue };
            let window = conj.iter().find(|l| matches!(l, Literal::Window { .. }));
            let view = conj.iter().find_map(|l| match l {
                Literal::Atom(a) => views.get(a.name.as_str()).map(|v| (a.name.clone(), v.clone())),
                _ => None,
            });
            if let (Some(window), Some((view, over))) = (window, view) {
                facts.compositions.push(Composition {
                    who: prog.rule_label(ri),
                    at: (ri, li),
                    span: lit.span().to_string(),
                    what: written(lit),
                    function: agg.clone(),
                    window: window.describe(),
                    view,
                    over,
                });
            }
        }
    }
    let volume = prog.relations.contains_key("volume").then_some("volume");
    let roles = bars::candidates(prog, Some(prog.exec.price_instance.as_str()), volume);
    let companions = bars::orders_fill_in_the_bar(prog) || prog.class == "future";
    for (name, sig) in &prog.relations {
        if !matches!(sig.kind, Kind::Primitive { .. }) || sig.cal != Cal::Base || sig.native.is_some() || !sig.args.iter().any(|a| a.ty.is_entity()) {
            continue;
        }
        let mut readers: Vec<Reader> = Vec::new();
        for (ri, li, read, place) in &reads {
            if read != name {
                continue;
            }
            let head = prog.rules[*ri].head.name.as_str();
            if products.contains(head) {
                // A factor: read by the windows over the product.
                for (ro, lo, q, outer) in &reads {
                    if let (true, Place::Window(Ok(s))) = (*q == head, outer) {
                        readers.push(Reader {
                            who: prog.rule_label(*ro),
                            at: Some((*ro, *lo)),
                            span: prog.rules[*ro].body[*lo].span().to_string(),
                            what: written(&prog.rules[*ro].body[*lo]),
                            level: Some(level_of(name, s, (*ro, *lo), format!("{} of `{}`", s.function, head))),
                            rows: None,
                        });
                    }
                }
                continue;
            }
            let lit = &prog.rules[*ri].body[*li];
            let (level, rows) = match place {
                Place::Bar => (None, Some("read at the bar itself, not as a bucket's summary".to_string())),
                Place::Window(Ok(s)) if s.relation == *name && s.factor.is_none() => (Some(level_of(name, s, (*ri, *li), s.function.clone())), None),
                Place::Window(Ok(_)) => (None, Some("read beside the window's relation".to_string())),
                Place::Window(Err(why)) => (None, Some(why.clone())),
            };
            readers.push(Reader {
                who: prog.rule_label(*ri),
                at: Some((*ri, *li)),
                span: lit.span().to_string(),
                what: written(lit),
                level,
                rows,
            });
        }
        if prog.observes.iter().any(|o| o.rel == *name) {
            readers.push(Reader {
                who: "observe".into(),
                at: None,
                span: sig.span.to_string(),
                what: format!("observe {}", name),
                level: None,
                rows: Some("an observation reads its rows at every bar".into()),
            });
        }
        if let Some(why) = read_by_name(prog, name) {
            readers.push(Reader {
                who: "execution".into(),
                at: None,
                span: sig.span.to_string(),
                what: "the simulation".into(),
                level: None,
                rows: Some(why.into()),
            });
        }
        if prog.class != "option" {
            for (role, _) in roles.iter().filter(|(role, rel)| rel == name && (companions || matches!(role, Role::Price | Role::Volume))) {
                // The level a rule's literal already asks is asked once
                // (the same request, `bind::push_down`): a maximum or a
                // minimum is the execution's own, asked with the order's
                // guard (L-3, G5).
                let shared = readers
                    .iter()
                    .filter_map(|r| r.level.as_ref())
                    .find(|l| !role.ordered() && l.function == role.function() && l.calendar == decision)
                    .map(|l| l.store.clone());
                readers.push(Reader {
                    who: "execution".into(),
                    at: None,
                    span: sig.span.to_string(),
                    what: accessor(*role).into(),
                    level: Some(Level {
                        relation: name.clone(),
                        calendar: decision.clone(),
                        function: role.function().into(),
                        store: shared.unwrap_or_else(|| bars::level_name(name, *role)),
                    }),
                    rows: None,
                });
            }
        }
        let verdict = if readers.is_empty() {
            Verdict::Unread
        } else if readers.iter().all(|r| r.level.is_some()) {
            Verdict::Levels
        } else {
            Verdict::Rows
        };
        facts.relations.push(RelationLevels {
            relation: name.clone(),
            span: sig.span.to_string(),
            readers,
            verdict,
        });
    }
    facts
}

/// A literal as written, an aggregate with its conjunction.
fn written(lit: &Literal) -> String {
    match lit {
        Literal::Agg { var, agg, args, conj, .. } => format!(
            "{} = {}({}) over ({})",
            var,
            agg,
            args.iter().map(|e| e.to_string()).collect::<Vec<_>>().join(", "),
            conj.iter().map(|l| l.describe()).collect::<Vec<_>>().join(", ")
        ),
        l => l.describe(),
    }
}

/// Why the execution reads a relation's rows by name, when it does
/// (`SimExecutor::reads_stores`): an option's simulation every relation; a
/// future's every relation but the bars (its settlements, terms, rolls and
/// margins); an equity's the delistings, the margins, and the splits and
/// dividends its prices do not hold.
fn read_by_name(prog: &Program, name: &str) -> Option<&'static str> {
    let bar = matches!(name, "open" | "high" | "low" | "close" | "volume");
    match prog.class.as_str() {
        "option" => Some("an option's simulation reads its quotes, chains and bars by name"),
        "future" if !bar => Some("a future's simulation reads its settlements, terms, rolls and margins by name"),
        _ => match name {
            "delisted" | "margin" => Some("the simulation reads it by name"),
            "split" | "dividend" if !prog.exec.actions_in_price => Some("the simulation applies the actions its prices do not hold"),
            _ => None,
        },
    }
}

/// What the execution reads of a bar through each accessor.
pub fn accessor(role: Role) -> &'static str {
    match role {
        Role::Price => "the price a bar is marked and filled at (`bar_price`)",
        Role::Volume => "the volume a fill takes part of (`bar_volume`)",
        Role::Open => "the open an order fills at (`bar_open`)",
        Role::High => "the high a fill is bounded by (`bar_high`)",
        Role::Low => "the low a fill is bounded by (`bar_low`)",
    }
}

/// The views of the universe read at their buckets' last bars (L-9.3): the
/// rules the checker writes for the universe on a calendar the decision
/// calendar refines (`N = count(T1) over (T1 in bucket(C, T), universe(A,
/// T1)), N > 0`), where the universe holds on in every bucket of the
/// calendar.
pub fn last_bars(prog: &Program) -> Vec<LastBar> {
    let mut out = Vec::new();
    for (ri, rule) in prog.rules.iter().enumerate() {
        let Some(cal) = universe_view(rule) else { continue };
        let Some(sessions) = universe_holds_on(prog, cal) else { continue };
        out.push(LastBar {
            relation: rule.head.name.clone(),
            calendar: prog.cal_name(cal),
            rule: ri,
            who: prog.rule_label(ri),
            what: format!("count(T1) over (T1 in bucket({}, T), universe(A, T1)) > 0", prog.cal_name(cal)),
            span: prog.relations.get("universe").map(|s| s.span.to_string()).unwrap_or_default(),
            sessions,
        });
    }
    out
}

/// The calendar of a rule that is the checker's view of the universe on a
/// coarser calendar, exactly as `check::link` writes it: the head `(A, T)`,
/// the count of the bucket's bars `T1` at which `universe(A, T1)` holds,
/// and the test that there is one.
pub fn universe_view(rule: &Rule) -> Option<&Cal> {
    if !rule.head.name.starts_with("universe@") || rule.unit != "view" {
        return None;
    }
    let [Term::Var(a, _), Term::Var(t, _)] = rule.head.terms.as_slice() else { return None };
    let [Literal::Agg {
        var, agg, args, conj, within: None, ..
    }, Literal::Cmp {
        op: CmpOp::Gt,
        lhs: Expr::Var(n, _),
        rhs: Expr::Lit(crate::ir::Lit::Int(0), _),
        ..
    }] = rule.body.as_slice()
    else {
        return None;
    };
    if agg != "count" || var != n {
        return None;
    }
    let [Expr::Var(counted, _)] = args.as_slice() else { return None };
    let [Literal::Window {
        var: Term::Var(t1, _),
        kind: WindowKind::Bucket(cal),
        base: Term::Var(base, _),
        lo: None,
        ..
    }, Literal::Atom(atom)] = conj.as_slice()
    else {
        return None;
    };
    let [Term::Var(a1, _), Term::Var(key, _)] = atom.terms.as_slice() else { return None };
    (atom.name == "universe" && base == t && counted == t1 && key == t1 && a1 == a && t1 != t).then_some(cal)
}

/// Whether the universe, once it holds for an instrument at a bar of a
/// bucket of `cal`, holds for it at every later bar of the bucket; `None`
/// where the rules do not show it, else whether one reads `session_of`.
/// Every rule of `universe` must be a conjunction of
///
/// * atoms of constant tables keyed at the rule's bar (`constant_table`:
///   the instruments table), whose rows are the same at every bar;
/// * `session_of(A, T, _)` of the rule's own instrument and bar, on a
///   calendar each instrument has of its own (its sessions): every bar of
///   an instrument's session is a bar of that session (guard G6, the
///   sessions apart, which the kernel proves on the sessions it is given);
/// * comparisons `T >= e` and `T > e` (or `e <= T`, `e < T`) of the rule's
///   bar with a variable of a table, a literal or a parameter, and
///   comparisons of those with one another.
///
/// The tables' rows and the last kind's truth do not depend on the bar,
/// the second holds at every bar of the bucket, and the third, true at a
/// bar, is true at every later one: the conjunction holds on. No literal
/// reads a stored relation, so the universe at a bar is the same whenever
/// it is derived, and none can halt.
pub fn universe_holds_on(prog: &Program, cal: &Cal) -> Option<bool> {
    let rules: Vec<&Rule> = prog.rules.iter().filter(|r| r.head.name == "universe").collect();
    if rules.is_empty() {
        return None;
    }
    let mut sessions = false;
    for rule in rules {
        let [Term::Var(a, _), Term::Var(t, _)] = rule.head.terms.as_slice() else { return None };
        if a == t {
            return None;
        }
        // The variables the tables bind: constant over the bars.
        let mut fixed: BTreeSet<&str> = BTreeSet::new();
        for lit in &rule.body {
            let Literal::Atom(atom) = lit else { continue };
            let key = constant_table(prog, &atom.name)?;
            for (i, term) in atom.terms.iter().enumerate() {
                match term {
                    Term::Var(v, _) if i == key => {
                        if v != t {
                            return None;
                        }
                    }
                    Term::Var(v, _) => {
                        if v == t {
                            return None;
                        }
                        fixed.insert(v.as_str());
                    }
                    Term::Wild(_) | Term::Lit(..) if i != key => {}
                    _ => return None,
                }
            }
        }
        let constant = |e: &Expr| match e {
            Expr::Var(v, _) => fixed.contains(v.as_str()),
            Expr::Lit(..) | Expr::Param(..) => true,
            _ => false,
        };
        let bar = |e: &Expr| matches!(e, Expr::Var(v, _) if v == t);
        for lit in &rule.body {
            match lit {
                Literal::Atom(_) => {}
                Literal::Builtin(
                    Builtin::SessionOf {
                        a: Term::Var(a1, _),
                        t: Term::Var(t1, _),
                        s,
                    },
                    _,
                ) => {
                    let unused = match s {
                        Term::Wild(_) => true,
                        Term::Var(v, _) => v != a && v != t && !fixed.contains(v.as_str()) && mentions(rule, v) == 1,
                        _ => false,
                    };
                    if a1 != a || t1 != t || !unused || !cal.per_entity() {
                        return None;
                    }
                    sessions = true;
                }
                Literal::Cmp { op, lhs, rhs, .. } => {
                    let holds_on = match op {
                        CmpOp::Ge | CmpOp::Gt => bar(lhs) && constant(rhs),
                        CmpOp::Le | CmpOp::Lt => constant(lhs) && bar(rhs),
                        CmpOp::Eq => false,
                    };
                    if !holds_on && !(constant(lhs) && constant(rhs)) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }
    Some(sessions)
}

/// How many times a rule's body and head name the variable `v`.
fn mentions(rule: &Rule, v: &str) -> usize {
    let mut terms: Vec<&Term> = rule.head.terms.iter().collect();
    let mut vars: Vec<(String, crate::ir::Span)> = Vec::new();
    for lit in &rule.body {
        match lit {
            Literal::Atom(a) => terms.extend(a.terms.iter()),
            Literal::Builtin(Builtin::SessionOf { a, t, s }, _) => terms.extend([a, t, s]),
            Literal::Cmp { lhs, rhs, .. } => {
                lhs.vars(&mut vars);
                rhs.vars(&mut vars);
            }
            _ => {}
        }
    }
    terms.iter().filter(|t| matches!(t, Term::Var(x, _) if x == v)).count() + vars.iter().filter(|(x, _)| x == v).count()
}

/// A constant table: a derived relation every rule of which is a fact, its
/// head literals but for the key, which is a variable (the instruments
/// table, a row at every bar). The position of its key.
pub fn constant_table(prog: &Program, name: &str) -> Option<usize> {
    let sig = prog.relations.get(name)?;
    if !matches!(sig.kind, Kind::Derived { .. }) {
        return None;
    }
    let key = sig.args.iter().position(|a| a.mode == Mode::Key)?;
    let mut rules = prog.rules.iter().filter(|r| r.head.name == name).peekable();
    rules.peek()?;
    rules
        .all(|r| {
            r.body.is_empty()
                && r.head.terms.len() == sig.args.len()
                && r.head.terms.iter().enumerate().all(|(i, t)| match t {
                    Term::Var(..) => i == key,
                    Term::Lit(..) => i != key,
                    _ => false,
                })
        })
        .then_some(key)
}

/// Warning A012 (compiler design, 3.10): a bar relation asked at the base
/// and read only on the coarser decision calendar, with the levels the run
/// reads in its place; as a note, a relation whose rows a reader keeps in
/// the stream, with the reader and why.
pub fn warnings(facts: &LevelFacts) -> Vec<Warning> {
    let mut out = Vec::new();
    for r in &facts.relations {
        match r.verdict {
            Verdict::Unread => {}
            Verdict::Levels => {
                // The levels by function, each with its readers.
                let mut by: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                for x in &r.readers {
                    if let Some(l) = &x.level {
                        by.entry(format!("{} on `{}`", l.function, l.calendar))
                            .or_default()
                            .insert(if x.at.is_some() { format!("rule {}", x.who) } else { x.who.clone() });
                    }
                }
                let levels: Vec<String> = by.into_iter().map(|(l, who)| format!("{} ({})", l, who.into_iter().collect::<Vec<_>>().join(", "))).collect();
                out.push(Warning {
                    code: "A012".into(),
                    rule: None,
                    span: r.span.clone(),
                    message: format!(
                        "`{rel}` is asked {base} and read only on `{dec}`: {levels}. The data layer answers each level, one row an instrument and `{dec}` bar, and the stream carries no {base} row of `{rel}`; a level whose guards the data fails is read from the rows, with the same results (08-levels)",
                        rel = r.relation,
                        base = facts.base,
                        dec = facts.decision,
                        levels = levels.join("; ")
                    ),
                    bundle_relative: false,
                    note: false,
                });
            }
            Verdict::Rows => {
                let rows: Vec<&Reader> = r.readers.iter().filter(|x| x.level.is_none()).collect();
                let first = rows[0];
                let who = match first.at {
                    Some((_, li)) => format!("rule {} literal {}", first.who, li + 1),
                    None => first.who.clone(),
                };
                let more = if rows.len() > 1 { format!(", and {} more", rows.len() - 1) } else { String::new() };
                out.push(Warning {
                    code: "A012".into(),
                    rule: None,
                    span: r.span.clone(),
                    message: format!(
                        "`{rel}` is asked {base}, the program decides on `{dec}`, and its {base} rows stay in the stream: {who} reads them ({why}){more}",
                        rel = r.relation,
                        base = facts.base,
                        dec = facts.decision,
                        who = who,
                        why = first.rows.as_deref().unwrap_or("read at the bar"),
                        more = more
                    ),
                    bundle_relative: false,
                    note: true,
                });
            }
        }
    }
    for l in &facts.last_bars {
        out.push(Warning {
            code: "A013".into(),
            rule: None,
            span: l.span.clone(),
            message: format!(
                "`{rel}` is read at the last bar of each `{cal}` bucket: the universe is written at every bar, and by its rules an instrument in it at a bar of a bucket is in it at every later bar of the bucket, so the bucket holds a universe bar exactly when its last bar is one. The universe is derived there and not at each bar of the bucket; a run gives the same results either way (08-levels, L-9.3){guard}",
                rel = l.relation,
                cal = l.calendar,
                guard = if l.sessions { "; where an instrument's sessions overlap the run reads every bar" } else { "" }
            ),
            bundle_relative: false,
            note: false,
        });
    }
    out
}
