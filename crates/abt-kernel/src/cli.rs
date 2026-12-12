//! `abt`: the command line of the crate. `check` judges a workspace;
//! `run` executes a strategy on data of its class under the program's own
//! `execution` and `report` blocks (no option sets a cost, a policy or the
//! periods); `query` (the query language, V-8), `show`, `graph` and `table`
//! read the model; `ir`, `plan`, `rewrite-log` and `verify`
//! print the compiler's stages. The data layer's commands (`abt data`) and
//! the query layer's (a run's metrics, plans, the briefs harness) are the
//! front's. `usage()` holds the exact grammar of every command.
// `RunError` carries the rule, the decision and the message of a halt; the
// library allows the same lint for the same reason.
#![allow(clippy::result_large_err)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::str::FromStr;

use crate::check::{check_program, check_workspace, Severity, Workspace};
use crate::data;
use crate::kernel::time::{format_timestamp, parse_timestamp};
use crate::kernel::{ExecConfig, Kernel, RunError, RunResult, Value};
use crate::{observe, Ty};

struct Args {
    cmd: String,
    files: Vec<PathBuf>,
    opts: HashMap<String, String>,
    /// Repeatable options (`--bind`, `--param`), in the order given.
    multi: HashMap<String, Vec<String>>,
    flags: HashSet<String>,
}

const FLAGS: [&str; 12] = [
    "synthetic",
    "verify-causality",
    "quiet",
    "all",
    "fills",
    "timing",
    "json",
    "observed",
    "no-pushdown",
    "show",
    "paced",
    "halt-behind-window",
];
/// Options that may repeat.
const MULTI: [&str; 2] = ["text", "param"];
/// Every option. The executor's fields are not among them: a run is
/// configured by the program's `execution` block, and its reporting by the
/// `report` block (language-v2, 4.3 and 4.5); what remains here is what
/// describes the run itself (its data, its window, the bundle date), the
/// compiler's choices that keep the result, and the commands' arguments.
const OPTIONS: [&str; 37] = [
    "strategy",
    "evaluator",
    "threads",
    "history",
    "mode",
    "session",
    "deployment",
    "replay-of",
    "deadline",
    "memory-budget",
    "table",
    "tables",
    "stage",
    "plan",
    "tier",
    "solver",
    "replay-dir",
    "rel",
    "symbol",
    "ledger",
    "ledger-out",
    "start",
    "end",
    "returns",
    "nav",
    "checkpoint-every",
    "checkpoint-dir",
    "resume",
    "as-of",
    "param",
    "data",
    "text",
    "at",
    "out",
    "days",
    "symbols",
    "seed",
];

fn parse_args(raw: Vec<String>) -> Args {
    let mut it = raw.into_iter();
    let cmd = it.next().unwrap_or_else(|| usage(1));
    let mut files = Vec::new();
    let mut opts = HashMap::new();
    let mut multi: HashMap<String, Vec<String>> = HashMap::new();
    let mut flags = HashSet::new();
    let mut rest: Vec<String> = it.collect();
    let mut i = 0;
    while i < rest.len() {
        let a = std::mem::take(&mut rest[i]);
        if let Some(name) = a.strip_prefix("--") {
            if FLAGS.contains(&name) {
                flags.insert(name.to_string());
            } else if OPTIONS.contains(&name) {
                i += 1;
                let v = rest.get(i).cloned().unwrap_or_else(|| {
                    eprintln!("--{} needs a value", name);
                    usage(1)
                });
                if MULTI.contains(&name) {
                    multi.entry(name.to_string()).or_default().push(v);
                } else {
                    opts.insert(name.to_string(), v);
                }
            } else {
                eprintln!(
                    "unknown option --{} (the executor's fields are set by the program's execution block, the reporting by its report block)",
                    name
                );
                usage(1)
            }
        } else {
            files.push(PathBuf::from(a));
        }
        i += 1;
    }
    Args { cmd, files, opts, multi, flags }
}

/// Whether a path is a Unix socket (`--data SOCKET`: a data service's).
fn is_socket(p: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(p).map(|m| m.file_type().is_socket()).unwrap_or(false)
}

/// The data service a run reads: the one at `--data SOCKET`, one in this
/// process over the store at `--data DIR`, else one in this process holding
/// the dataset the options loaded (E-36).
static DATA_SOCKET: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
static DATA_STORE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Whether the run's data service keeps what it writes: a service at a
/// socket or over a store directory, not one over a dataset in memory.
fn lasting_store() -> bool {
    DATA_SOCKET.get().is_some() || DATA_STORE.get().is_some()
}

fn data_client(prog: &crate::check::Program, dataset: &crate::kernel::Dataset) -> Result<crate::kernel::DataClient, RunError> {
    match DATA_SOCKET.get() {
        Some(path) => {
            let path = path.clone();
            crate::kernel::DataClient::connect_with(std::sync::Arc::new(move || {
                abt_wire::transport::Connection::connect(&path).map_err(|e| format!("--data {}: {}", path.display(), e))
            }))
        }
        None => match DATA_STORE.get() {
            Some(dir) => crate::kernel::connect_store(dir),
            None => crate::kernel::connect_dataset(dataset, prog),
        },
    }
}

/// Run and keep the kernel afterwards for what reads the model after the
/// run: the explanations of the coverage report's root causes, the ledger
/// and the state tables. `made_whole` is the halt of the run that kept only
/// its window, when this one is that run made again whole (ERRATA E-184).
#[allow(clippy::too_many_arguments)]
fn run_keeping(
    prog: &crate::check::Program,
    lowered: Option<&crate::lower::Lowered>,
    client: &crate::kernel::DataClient,
    cfg: ExecConfig,
    ledger: &[String],
    ledger_out: Option<&Path>,
    tables: Option<(&Path, &crate::plan::Plan)>,
    made_whole: Option<&str>,
) -> Result<(RunResult, Vec<String>), RunError> {
    // A run writes its outputs to the data service it reads (K-7.1), what
    // its metrics are computed from (E-66). The ledger reads its relations
    // after the run (E-141), the tables every derived relation's extension
    // (E-158).
    let opts = crate::kernel::Replay {
        record_summaries: tables.is_some(),
        write_outputs: true,
        read_after: ledger.to_vec(),
        read_after_any: tables.is_some(),
        made_whole: made_whole.map(str::to_string),
        ..Default::default()
    };
    crate::kernel::run_keeping(prog, lowered, client, cfg, &opts, |result, k| {
        let posting = std::time::Instant::now();
        let timing = std::env::var_os("ABT_TIMING_RELS").is_some();
        let mut notes = Vec::new();
        // The seconds deriving every relation, read before the explanations
        // below derive more.
        let derive_total = k.derive_times().iter().map(|x| x.1).sum::<f64>();
        if timing {
            // Per derived relation, every one the run derived, slowest
            // first: the seconds deriving it, its derivations, and of those
            // the ones that left a stuck instance or a halt and the ones of
            // a few tuples.
            for (name, secs, calls, stuck, small) in k.derive_times().iter() {
                eprintln!("derive {:28} {:8.3} s {:8} calls stuck_bars={} small_bars={}", name, secs, calls, stuck, small);
            }
            // Under the block evaluator, per relation with a plan over
            // columns: the bars it derived and declined, its results built
            // into tuples, and the window steps its plan left to the row
            // path.
            if k.cfg.block_eval {
                for (name, planned, bars, declined, views) in k.plan_counts() {
                    let steps = k.row_steps(&name);
                    eprintln!(
                        "plan {:28} plan={} plan_bars={} plan_declined_bars={} row_views={} row_steps={}",
                        name, planned, bars, declined, views, steps
                    );
                }
            }
            // The rows the stream brought each stored relation, and what the
            // retention horizon left of them.
            for (name, received, held) in k.store_counts() {
                eprintln!("rows {:28} received={} held={}", name, received, held);
            }
        }
        let (_, causes) = observe::coverage_report(prog, &result.coverage, result.bars.len());
        for c in &causes {
            for ri in prog.rules_for(&c.relation) {
                let label = prog.rule_label(ri);
                let cal = prog.cal_of(&c.relation);
                let first = result.bars[0];
                let last = *result.bars.last().unwrap();
                let bars: Vec<i64> = k.bars_at(&cal).into_iter().filter(|&b| b >= first && b <= last).collect();
                let sample = if k.cfg.trim_stores { bars.len().saturating_sub(1) } else { bars.len() / 2 };
                let Some(&t) = bars.get(sample) else {
                    notes.push(format!("rule {}: no bar of {} inside the run to explain it at", label, prog.cal_name(&cal)));
                    continue;
                };
                match k.explain(ri, t, &[]) {
                    Ok(ex) => notes.push(format!("{} (a sample bar; abt query --text 'why not {}(A, BAR)' for another)", ex, c.relation)),
                    Err(e) => notes.push(format!("rule {} at {}: {}", label, format_timestamp(t), e)),
                }
            }
        }
        if let Some(dir) = ledger_out {
            write_ledger(k, prog, result, ledger, dir)?;
        }
        if let Some((dir, plan)) = tables {
            let n = write_tables(k, prog, result, plan, dir)?;
            notes.push(format!(
                "tables: {} ({} Arrow IPC file(s): coverage, plan, book, summary, binding, extension/, carried/, derivation, failure)",
                dir.display(),
                n
            ));
        }
        if timing {
            // The run's phases in the order they ran, `post` being this
            // closure; `wait` to `loop_other` are the parts of `stream`.
            k.stats.post_secs = posting.elapsed().as_secs_f64();
            let s = k.stats();
            eprintln!(
                "phases bind={:.3} check={:.3} build={:.3} spec={:.3} push={:.3} open={:.3} stream={:.3} write={:.3} post={:.3} wait={:.3} decode={:.3} insert={:.3} fill={:.3} decide={:.3} exec={:.3} inv={:.3} observe={:.3} warm={:.3} trim={:.3} evict={:.3} loop_other={:.3} derive_total={:.3}",
                s.bind_secs,
                s.check_secs,
                s.build_secs,
                s.spec_secs,
                s.push_secs,
                s.open_secs,
                s.stream_secs,
                s.write_secs,
                s.post_secs,
                s.wait_secs,
                s.decode_secs,
                s.insert_secs,
                s.fill_secs,
                s.decide_secs,
                s.exec_secs,
                s.inv_secs,
                s.observe_secs,
                s.warm_secs,
                s.trim_secs,
                s.evict_secs,
                s.loop_other_secs,
                derive_total
            );
        }
        Ok(notes)
    })
}

/// The count, mean, median, 99th percentile and maximum of a run's seconds
/// per barrier, in milliseconds, as `--timing` prints them.
fn latency_line(secs: &[f32]) -> String {
    if secs.is_empty() {
        return "n=0".into();
    }
    let mut v: Vec<f32> = secs.to_vec();
    v.sort_unstable_by(f32::total_cmp);
    let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize] as f64 * 1e3;
    let mean = v.iter().map(|x| *x as f64).sum::<f64>() / v.len() as f64 * 1e3;
    format!("n={} mean_ms={:.3} p50_ms={:.3} p99_ms={:.3} max_ms={:.3}", v.len(), mean, at(0.5), at(0.99), at(1.0))
}

/// The strategy named on the command line, checked (every diagnostic
/// printed; an error exits).
fn checked_program(args: &Args) -> (crate::check::Program, Vec<crate::check::Diagnostic>) {
    let ws = workspace(&args.files);
    let name = args.opts.get("strategy").cloned().unwrap_or_else(|| usage(1));
    let (prog, diags) = check_program(&ws, &name);
    for d in &diags {
        eprintln!("{}", d);
    }
    let Some(prog) = prog else {
        eprintln!("strategy `{}` does not check; fix the errors above", name);
        exit(1)
    };
    (prog, diags)
}

/// A run under the plan whose kernel, at the end of the stream, `f` reads
/// with the run (the state tables and the provenance commands);
/// `read_after` names the relations `f` reads (`Replay::read_after`), and
/// `read_after_any` says it reads every relation (`Replay::read_after_any`).
#[allow(clippy::too_many_arguments)]
fn with_kernel<T: Send>(
    prog: &crate::check::Program,
    client: &crate::kernel::DataClient,
    lowered: &crate::lower::Lowered,
    cfg: ExecConfig,
    record_summaries: bool,
    read_after: &[String],
    read_after_any: bool,
    f: impl for<'k> FnOnce(&RunResult, &mut Kernel<'k>) -> Result<T, RunError> + Send,
) -> Result<T, RunError> {
    let opts = crate::kernel::Replay {
        record_summaries,
        read_after: read_after.to_vec(),
        read_after_any,
        ..Default::default()
    };
    crate::kernel::run_keeping(prog, Some(lowered), client, cfg, &opts, f).map(|(_, t)| t)
}

/// `--at`, parsed.
fn at_option(args: &Args) -> Option<i64> {
    args.opts.get("at").map(|s| {
        parse_timestamp(s).unwrap_or_else(|| {
            eprintln!("--at: `{}` is not a timestamp (YYYY-MM-DD, optionally THH:MM[:SS])", s);
            exit(2)
        })
    })
}

/// The bar a query is about: `--at`, or the last bar of the relation's
/// resolution inside the run.
fn bar_for(k: &Kernel, prog: &crate::check::Program, rel: &str, at: Option<i64>, bars: &[i64]) -> Result<i64, RunError> {
    let cal = prog.cal_of(rel);
    let last = bars.last().copied().ok_or(RunError::NoBars)?;
    let t = match at {
        Some(t) => t,
        None => k.bars_at(&cal).into_iter().rfind(|&b| b <= last).unwrap_or(last),
    };
    k.check_bar(&cal, t)?;
    Ok(t)
}

/// `--symbol`, parsed as an instrument.
fn symbol_for(k: &Kernel, args: &Args) -> Result<Option<Value>, RunError> {
    match args.opts.get("symbol") {
        Some(s) => k.parse_binding(s).map(Some).map_err(|m| RunError::Request(format!("--symbol {}: {}", s, m))),
        None => Ok(None),
    }
}

/// The relation named by --rel, or an input error.
fn rel_option(args: &Args, what: &str) -> String {
    args.opts.get("rel").cloned().unwrap_or_else(|| {
        eprintln!("{} needs --rel RELATION", what);
        usage(1)
    })
}

/// Write the state tables of a run as Arrow IPC files under `dir`
/// (compiler design, section 7.2): coverage, plan with the observed
/// counts, book, summary, the extension of every demanded derived
/// relation, the carried values of the recursive ones, and the derivation
/// and failure tables of `decide` at the sampled bars. Returns the number
/// of files.
fn write_tables(k: &mut Kernel, prog: &crate::check::Program, result: &RunResult, plan: &crate::plan::Plan, dir: &Path) -> Result<usize, RunError> {
    use crate::state::tables;
    std::fs::create_dir_all(dir).map_err(|e| RunError::Request(format!("--tables {}: {}", dir.display(), e)))?;
    let mut files = 0usize;
    let mut write = |t: &tables::Table, name: &str| -> Result<(), RunError> {
        let path = dir.join(format!("{}.arrow", name));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| RunError::Request(format!("{}: {}", parent.display(), e)))?;
        }
        t.write(&path).map_err(RunError::Request)?;
        files += 1;
        Ok(())
    };
    write(&tables::coverage(result), "coverage")?;
    write(&tables::plan(&plan.clone().with_observed(k.literal_counts())), "plan")?;
    write(&tables::book(result), "book")?;
    write(&tables::summary(k, prog), "summary")?;
    let graph = observe::program_graph(prog);
    let names: Vec<String> = prog
        .relations
        .iter()
        .filter(|(_, s)| matches!(s.kind, crate::Kind::Derived { .. } | crate::Kind::Output))
        .filter(|(n, _)| plan.relations.iter().find(|r| &r.name == *n).map(|r| r.demanded && !r.elided).unwrap_or(false))
        .map(|(n, _)| n.clone())
        .collect();
    for name in &names {
        let ext = tables::extension(k, prog, name, &result.bars, None)?;
        write(&ext, &format!("extension/{}", name))?;
        if graph.node(name).map(|n| n.recursive).unwrap_or(false) {
            let car = tables::carried(k, prog, name, &result.bars, None)?;
            write(&car, &format!("carried/{}", name))?;
        }
    }
    let mut derivation: Option<tables::Table> = None;
    let mut failure: Option<tables::Table> = None;
    for bar in tables::sampled_bars(&result.bars, 10) {
        let d = tables::derivation(k, prog, "decide", bar, None)?;
        let f = tables::failure(k, prog, "decide", bar, None, None)?;
        match &mut derivation {
            Some(t) => t.rows.extend(d.rows),
            None => derivation = Some(d),
        }
        match &mut failure {
            Some(t) => t.rows.extend(f.rows),
            None => failure = Some(f),
        }
    }
    if let Some(mut d) = derivation {
        d.notes.push("the sampled bars of the run (section 7.3); `abt table --table derivation --at BAR` for another".into());
        write(&d, "derivation")?;
    }
    if let Some(mut f) = failure {
        f.notes.push("the sampled bars of the run (section 7.3); `abt table --table failure --at BAR` for another".into());
        write(&f, "failure")?;
    }
    Ok(files)
}

/// Write every tuple of the named relations at every bar of the run (of the
/// relation's own time domain inside the run's window) as DIR/<relation>.parquet,
/// one column per argument of the signature, and the coverage as
/// DIR/coverage.parquet.
fn write_ledger(k: &mut Kernel, prog: &crate::check::Program, result: &RunResult, ledger: &[String], dir: &Path) -> Result<(), RunError> {
    use crate::table::{write_table, Col};
    std::fs::create_dir_all(dir).map_err(|e| RunError::Request(format!("--ledger-out {}: {}", dir.display(), e)))?;
    let first = result.bars[0];
    let last = *result.bars.last().unwrap();
    for rel in ledger {
        let Some(sig) = prog.relations.get(rel) else {
            let names: Vec<&str> = prog.relations.keys().map(|s| s.as_str()).collect();
            return Err(RunError::Request(format!(
                "--ledger: `{}` is not a relation of {}; its relations are {}",
                rel,
                prog.strategy,
                names.join(", ")
            )));
        };
        let bars: Vec<i64> = k.bars_at(&sig.cal).into_iter().filter(|&b| b >= first && b <= last).collect();
        let width = sig.args.len();
        let mut times: Vec<Option<i64>> = Vec::new();
        let mut cols: Vec<Col> = sig
            .args
            .iter()
            .map(|a| match a.ty {
                Ty::Timestamp => Col::Time(Vec::new()),
                Ty::Count => Col::Int(Vec::new()),
                Ty::Quantity(_) => Col::Float(Vec::new()),
                _ => Col::Str(Vec::new()),
            })
            .collect();
        for t in bars {
            for tu in k.query(rel, t, &[])? {
                times.push(Some(t));
                for j in 0..width {
                    match (&mut cols[j], &tu[j]) {
                        (Col::Time(v), Value::Time(x)) => v.push(Some(*x)),
                        (Col::Time(v), _) => v.push(None),
                        (Col::Int(v), Value::Count(x)) => v.push(Some(*x)),
                        (Col::Int(v), _) => v.push(None),
                        (Col::Float(v), Value::Num(x)) => v.push(Some(*x)),
                        (Col::Float(v), Value::Count(x)) => v.push(Some(*x as f64)),
                        (Col::Float(v), _) => v.push(None),
                        (Col::Str(v), x) => v.push(Some(k.show(x))),
                        (Col::Bool(v), _) => v.push(None),
                    }
                }
            }
        }
        let mut table: Vec<(&str, Col)> = vec![("bar", Col::Time(times))];
        for (a, c) in sig.args.iter().zip(cols) {
            table.push((a.name.as_str(), c));
        }
        write_table(&dir.join(format!("{}.parquet", rel)), table).map_err(RunError::Request)?;
    }
    let cov = &result.coverage;
    write_table(
        &dir.join("coverage.parquet"),
        vec![
            ("relation", Col::Str(cov.iter().map(|c| Some(c.name.clone())).collect())),
            ("derived", Col::Bool(cov.iter().map(|c| Some(c.derived)).collect())),
            ("calls", Col::Int(cov.iter().map(|c| Some(c.calls as i64)).collect())),
            ("nonempty", Col::Int(cov.iter().map(|c| Some(c.nonempty as i64)).collect())),
            ("tuples", Col::Int(cov.iter().map(|c| Some(c.tuples as i64)).collect())),
        ],
    )
    .map_err(RunError::Request)?;
    Ok(())
}

/// What runs a checked program over a data service: the fold, or the fold
/// with checkpoints, truncated at a horizon when one is given.
type Runner = dyn Fn(&crate::check::Program, &crate::kernel::DataClient, ExecConfig, Option<i64>) -> Result<RunResult, RunError> + Sync;

/// What prints a run's returns: the query layer's metrics over the tables
/// the run wrote (Q-3.1), which the front installs; the kernel computes
/// none (E-66). Given a connection to the run's data service, the run and
/// the report block's calendar, it answers the lines to print and the
/// returns per reporting period (`t`, return, P&L).
pub type Reporter = dyn Fn(abt_wire::transport::Connection, &str, &str) -> Result<(Vec<String>, Vec<(i64, f64, f64)>), String> + Send + Sync;

static REPORTER: std::sync::OnceLock<Box<Reporter>> = std::sync::OnceLock::new();

/// Registers the reporter; the first registration wins.
pub fn install_reporter(r: Box<Reporter>) -> bool {
    REPORTER.set(r).is_ok()
}

fn usage(code: i32) -> ! {
    eprintln!(
        "usage:\n  abt check <files...>\n  abt run --strategy NAME (--data STORE|SOCKET | --synthetic [--days N] [--symbols A,B,C] [--seed N])\n          [--start DATE] [--end DATE] [--as-of DATE] [--param NAME=VALUE]... [--plan written|optimised]\n          [--mode replay-sim|live-sim|live-broker [--session S] [--deployment FILE]] [--replay-of RUN [--paced]] [--deadline SECONDS|none]\n          [--verify-causality] [--no-pushdown] [--evaluator set|tuple|block] [--threads N] [--history window|all] [--halt-behind-window] [--memory-budget BYTES] [--all] [--fills] [--nav FILE] [--returns FILE] [--tables DIR] [--ledger R1,R2,... --ledger-out DIR] [--quiet] [--timing] <files...>\n          (the executor is the program's `execution` block and the reporting its `report` block: no option sets a cost, a policy, a price relation or the periods)\n  abt show --strategy NAME <files...>   (the program graph: every relation decide reaches, from decide upward, with its signature, kind, calendar, completeness, stratum, loop, depth, reads and rules)\n  abt ir --strategy NAME [--stage parsed|checked|normalised|analysed|rewritten|planned] [--json] <files...>   (a compiler stage's result; the normalised stage carries the program hash and the name map)\n  abt hash --strategy NAME [--json | --show] <files...>   (H(P): BLAKE3 over the program's normal form without its report block, the program's identity; --json adds the normal form as source, --show prints the bytes hashed: the RFC 8785 form of the normal form's hash view)\n  abt rewrite-log --strategy NAME [--json] <files...>   (every rewrite applied: rule, span, before, after, the law, the measure; JSON lines with --json)\n  abt show plan --strategy NAME [--observed] [--json] [--plan written|optimised] [(--data STORE|SOCKET | --synthetic ...)] <files...>   (the compiler's plan: literal order and cost per rule, aggregate implementations, stores, strata; --observed runs it and adds the counts)\n  abt contract --strategy NAME [--json] [(--data STORE|SOCKET | --synthetic ...)] <files...>   (the contract derived from the program, K-3: preconditions, invariants, postconditions and limits with their source, discharge and policy; with data, the run's status of each)\n  abt verify --strategy NAME [--tier N] [--solver z3|cvc5] [--replay-dir DIR] [--json] [(--data STORE|SOCKET | --synthetic ...)] <files...>   (the verification report, tiers 0 to N: every obligation with its verdict, budget use and replay file; tiers 5 and 6 need a binding; exit 1 on a refuted obligation)\n  abt graph --strategy NAME <files...>   (the program graph of `show` with the compiler's facts: keyedness label, open or closed loop, demanded or elided, the abstract value of every column)\n  abt table --strategy NAME --table coverage|plan|book|binding|summary|extension|carried|derivation|failure [--rel R] [--at T] [--symbol SYM] [--out FILE] [--json] (--data STORE|SOCKET | --synthetic ...) <files...>   (a state table after the run, as text, JSON, or written to FILE as Arrow IPC, or Parquet for a .parquet name)\n  abt query --strategy NAME --text QUERY [--text QUERY]... [--json] [--out FILE] (--data STORE|SOCKET | --synthetic ...) <files...>\n          (the query language over the run, V-8: `? BODY at T = DATE | at T | over D1 .. D2 [for A = KEY]` (a rule body checked with the program, its solutions at the bars), `why R(...)` (the derivation down to supplied tuples), `why not R(A, T) [in written order]`, `trace R at DATE` (every instance attempted, fired or the literal that excluded it), `coverage [over D1 .. D2]`, `show program|plan [R]|schedule|calendars|contract`, `ledger R into NAME` (written through --data STORE|SOCKET as kernel.<run>.NAME))\n  abt data ...   (the data layer's commands: serve, ingest (a synthetic market, an imported bundle, a vendor's files), catalog, resolve, query, stats, pin, gc; each prints its usage)\n  abt plan|metrics|test|claim|feed|activation|lineage|dispute|briefs ...   (the query layer's commands: plans and their trials, a run's metrics, statistical tests and claims, feed and activation statistics, lineages, the briefs harness; each prints its usage)\n  abt query serve [--socket PATH] (--data SOCKET | --store DIR) [--kernel SOCKET... | --kernels N]   (the query layer's service, P-3.5: a query-layer command given --query SOCKET is asked of it, the files it names sent with it)\n  abt --version | -V   (the build: `abt VERSION (COMMIT)`, the crate's version and the commit the binary was built from; `abt-data --version` prints the data layer's program's)\n\n  --param NAME=VALUE    override a parameter's default (repeatable; a library's as unit::name)\n  --memory-budget B     the memory the derived state may take (K-4.6; default half the machine's): a program whose state bound exceeds it is refused before its first barrier\n  --no-pushdown         evaluate every aggregate in the kernel rather than having the data layer answer the eligible ones (K-4.5); a test switch: both give the same bits\n  --evaluator E         set (the default: a rule's body solved over blocks of bindings), tuple (one environment at a time, M-8) or block (set, and a relation with a plan over columns derived a whole bar at a time, E-150); a test switch: all three give the same bits\n  --history H           window (the default: the stored rows behind the run's lookback are dropped at every decision bar, so the run holds its retention horizon and not its history, E-126, and of the tuples before --start it keeps those the window's first bar can read, E-183) or all (the run receives and keeps every tuple up to its window's last decision bar); the history stays whole whatever H says for --ledger, --tables, a live run, --checkpoint-every and --resume (a checkpoint carries no horizon, E-135), and for every command above but run (query, table, verify, contract and show read or compare what a run derived over its whole history, E-180; abt kernel run and abt plan run take --history too, through the kernel service: a run of theirs asked for the window that halts stays halted, abt kernel run exiting 1 and the plan's outcome saying so, and only a plan given no --history makes it again whole). Both give the same bits: a window run that meets what it no longer holds (a read behind its horizon it cannot answer as its whole history would, E-180, E-184; a tuple before --start it did not keep, E-183; a tuple received too long after its bar to be derived again, E-181) halts there and is made again with its whole history under the same id, saying so on stderr and in the run's report (made_whole)\n  --halt-behind-window  a window run that halts so is not made again with its whole history: it exits 1 with the halt's words (for a benchmark of the window run, which must not turn into the whole run, E-184)\n  --threads N           the worker kernels a rule's body is cut across (default 1; 0 is the machine's cores, up to four); a test switch: every count gives the same bits\n  --start DATE, --end DATE  the run's window: the executor runs and the strategy decides only at bars within it; earlier bars stay data (warm-up), kept under --history window only as far back as the window's first bar can read, and nothing after the window's last decision bar is read whatever the history (ERRATA E-183)\n  --as-of DATE          the bundle date a ticker literal or a command-line name resolves at (default: the data's last bar)\n  --plan KIND           written (the written literal order, no rewrite) or optimised (default): the plan every run and report uses; the program's `numerics` field selects the aggregate implementation\n  --mode MODE           replay-sim (the default: the data layer's replay of what it holds), live-sim (--session S: a live session the data service at --data SOCKET records, its barriers emitted as its clock passes them, K-6.2) or live-broker (--deployment FILE: the orders go to the broker the deployment names, over the session --session or its recording stream names, or with neither a rehearsal over the data's replay; this build's one broker is `mock`, K-6.4)\n  --deployment FILE     a live run's deployment document (K-6.5): account, broker, session, routing, kill switch, reconciliation, deadlines, recording; hashed and logged with the run\n  --replay-of RUN       replay a live-sim run's recorded stream (its session's rows and the barriers its stream emitted, D-5.5); --paced at the data layer's clock's pace\n  --deadline S          how long after its barrier a live decision bar may be evaluated before its decisions are late (K-6.3; default one bar of the decision calendar; `none` measures nothing): the execution block's `late send|reject` decides what they become\n  --checkpoint-every P  write the fold's state at the end of every month (`month`) or every N bars: over --data STORE|SOCKET as a cache object of the data layer, its key printed; over --synthetic into --checkpoint-dir DIR as <bar>.json\n  --resume KEY|FILE     continue from a checkpoint (a cache key over --data STORE|SOCKET, else a file) of the same program, binding and window (the stream resumes at its cursor)\n  --data STORE|SOCKET   the data: a store directory, served in this process (the run's outputs written to it), or a data service's socket (abt data serve); a bundle or a directory of Parquet files is imported first (abt data ingest --adapter bundle_v2)\n  --nav FILE            write the book at every bar to FILE as Parquet: t,equity,cash,gross,net,leverage\n  --returns FILE        write the returns per reporting period (the report block's calendar) to FILE as Parquet: t,ret,pnl\n  --tables DIR          with `run`: write every state table of the run under DIR as Arrow IPC\n  --ledger R1,R2,...    with --ledger-out DIR: write the named relations' tuples at every bar of the run as Parquet\n  --stage STAGE         the stage `ir` prints (default normalised); --json prints a stage, a plan, a log or a report as JSON\n  --tier N              the last verification tier `verify` runs (0 checker, 1 abstract interpretation, 2 linear feasibility, 3 SMT, 4 CHC, 5 translation validation, 6 runtime; default 6)\n  --solver NAME         the SMT solver (z3, cvc5; a program on the PATH) tiers 3 and 4 drive as a subprocess; absent, they are undecided\n  --replay-dir DIR      keep every solver script as DIR/<strategy>-<obligation>.smt2 (and a CHC certificate as .model), so a verdict replays from the file alone\n  --table NAME          the state table `table` prints; --out FILE writes it (Arrow IPC, or Parquet for a .parquet name)\n  --rel RELATION        the relation `table` reads; --symbol SYM keeps one instrument's tuples\n  --text QUERY          a query of `abt query` (repeatable: one run answers them all)\n  --timing              print one stderr line: load_s (data), build_s (parse and check), run_s (kernel build and evaluation), total_s, bars, symbols, tuples, decisions, bars_per_s, peak_rss_mb, the resident memory at the stream's first barrier and the kernel's statistics (pushed_answers: the aggregates the data layer answered; horizon_reads and horizon_misses: under --history window, the reads of an entity's row behind the horizon, and those answered with nothing, E-134, a window run halting on the first of them; kept_entity_rows and kept_anchor_rows: the derived tuples and the stored rows kept of each entity behind the horizon, so that a name back after an absence reads what the whole run reads, E-184; made_whole: 1 when the window run halted and the run was made again with its whole history, whose counts these are)"
    );
    exit(code)
}

/// The value of `--name` parsed as `T`, or `default` when absent. A value
/// that does not parse is an input error (exit 2), never a silent default.
fn option<T: FromStr>(opts: &HashMap<String, String>, name: &str, what: &str, default: T) -> T {
    match opts.get(name) {
        None => default,
        Some(v) => v.parse().unwrap_or_else(|_| {
            eprintln!("--{}: `{}` is not {}", name, v, what);
            exit(2)
        }),
    }
}

fn workspace(files: &[PathBuf]) -> Workspace {
    let mut ws = Workspace::new();
    let mut paths = Vec::new();
    for f in files {
        if f.is_dir() {
            collect_dsl(f, &mut paths);
        } else {
            paths.push(f.clone());
        }
    }
    paths.sort();
    for p in paths {
        let src = std::fs::read_to_string(&p).unwrap_or_else(|e| {
            eprintln!("{}: {}", p.display(), e);
            exit(2)
        });
        if let Err(e) = ws.add_source(&src) {
            eprintln!("{}:{}: parse error: {}", p.display(), e.span, e.message);
            exit(2)
        }
    }
    ws
}

fn collect_dsl(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect_dsl(&p, out);
            } else if p.extension().map(|x| x == "dsl").unwrap_or(false) {
                out.push(p);
            }
        }
    }
}

fn synthetic_for(prog: &crate::check::Program, opts: &HashMap<String, String>) -> crate::kernel::Dataset {
    // The instruments table names the market when the program writes one.
    let symbols: Vec<String> = match opts.get("symbols") {
        None if !prog.instruments.is_empty() => prog.instruments.iter().map(|(n, _)| n.clone()).collect(),
        None => vec!["AAA".into(), "XYZ".into(), "BBB".into(), "SPY".into(), "DDD".into()],
        Some(s) => {
            let syms: Vec<String> = s.split(',').map(|x| x.trim().to_string()).collect();
            if syms.iter().any(|x| x.is_empty()) {
                eprintln!("--symbols: `{}` is not a comma-separated list of symbols", s);
                exit(2)
            }
            syms
        }
    };
    let syms: Vec<&str> = symbols.iter().map(|s| s.as_str()).collect();
    let seed: u64 = option(opts, "seed", "a non-negative integer", 7);
    // The market of the program's class and base: minute futures with
    // sessions, minute equities, or daily equities with the catalog.
    let days: usize = option(opts, "days", "a number of days", if prog.base.is_sub_daily() { 40 } else { 500 });
    let start = if prog.base.is_sub_daily() { (2024, 1, 2) } else { (2022, 1, 3) };
    data::synthetic_for_program(prog, &syms, start, days, seed)
}

/// The data a run reads, as the options say: a synthetic market (held in
/// memory, served in this process), a store directory or a data service's
/// socket (an empty dataset: the service holds the data). The label is
/// always `None` now that no bundle is read: the statistics' label is
/// `synthetic` or `data`.
fn load_dataset(args: &Args, prog: &crate::check::Program) -> (crate::kernel::Dataset, Option<String>) {
    let dataset = if args.flags.contains("synthetic") {
        synthetic_for(prog, &args.opts)
    } else if let Some(dir) = args.opts.get("data").filter(|d| is_socket(Path::new(d))) {
        // A data service already holds the data: the run reads it there.
        let _ = DATA_SOCKET.set(PathBuf::from(dir));
        crate::kernel::Dataset::new()
    } else if let Some(dir) = args.opts.get("data") {
        // A store: served in this process, the run's outputs written to it.
        let path = Path::new(dir);
        if !path.is_dir() {
            eprintln!("--data {}: directory not found", dir);
            exit(2)
        }
        if !path.join("registry").is_dir() {
            eprintln!(
                "--data {}: not a store (a directory with a registry) or a data service's socket; import a bundle or a directory of Parquet files first: abt data ingest --store STORE --adapter bundle_v2 --from {} --class CLASS <files...>",
                dir, dir
            );
            exit(2)
        }
        let _ = DATA_STORE.set(path.to_path_buf());
        crate::kernel::Dataset::new()
    } else {
        usage(1)
    };
    (dataset, None)
}

/// The executor configuration of a run: the program's `execution` block
/// (every field that changes the result is in the program, language-v2
/// 4.3), with what describes the run itself: its window, the bundle date a
/// ticker literal resolves at, and parameter overrides.
fn exec_config(args: &Args, prog: &crate::check::Program) -> ExecConfig {
    let mut cfg = ExecConfig::from_program(prog);
    cfg.pushdown = !args.flags.contains("no-pushdown");
    cfg.last_bar = cfg.pushdown;
    (cfg.set_eval, cfg.block_eval) = match args.opts.get("evaluator").map(|s| s.as_str()) {
        None | Some("set") => (true, false),
        Some("tuple") => (false, false),
        Some("block") => (true, true),
        Some(other) => {
            eprintln!("--evaluator: `{}` is not `set`, `tuple` or `block`", other);
            exit(2)
        }
    };
    cfg.threads = match args.opts.get("threads").map(|s| s.as_str()) {
        None => 1,
        Some(s) => s.parse::<usize>().unwrap_or_else(|_| {
            eprintln!("--threads: `{}` is not a count (0 is the machine's cores, up to four)", s);
            exit(2)
        }),
    };
    // The window is `abt run`'s (E-126): every other command that runs the
    // program reads the kernel after the run (`query`, `table`, `show plan
    // --observed`, `contract`) or holds runs against each other (`verify`),
    // over the whole history, as the kernel service refuses to answer a run
    // that kept only its window (ERRATA E-180). The run halts at a read
    // behind its window and is made again whole (`main_with`, E-184).
    let window = match args.opts.get("history").map(|s| s.as_str()) {
        None | Some("window") => true,
        Some("all") => false,
        Some(other) => {
            eprintln!("--history: `{}` is not `window` (the default: rows behind the lookback are dropped) or `all`", other);
            exit(2)
        }
    };
    cfg.trim_stores = window && args.cmd == "run";
    cfg.memory_budget = args.opts.get("memory-budget").map(|s| {
        s.parse::<u64>().unwrap_or_else(|_| {
            eprintln!("--memory-budget: `{}` is not a number of bytes", s);
            exit(2)
        })
    });
    cfg.as_of = args.opts.get("as-of").map(|s| {
        parse_timestamp(s).unwrap_or_else(|| {
            eprintln!("--as-of: `{}` is not a timestamp (YYYY-MM-DD)", s);
            exit(2)
        })
    });
    cfg.start = args.opts.get("start").map(|s| {
        parse_timestamp(s).unwrap_or_else(|| {
            eprintln!("--start: `{}` is not a timestamp (YYYY-MM-DD)", s);
            exit(2)
        })
    });
    cfg.end = args.opts.get("end").map(|s| {
        parse_timestamp(s).unwrap_or_else(|| {
            eprintln!("--end: `{}` is not a timestamp (YYYY-MM-DD)", s);
            exit(2)
        })
    });
    cfg.param_overrides = args
        .multi
        .get("param")
        .map(|ps| {
            ps.iter()
                .map(|p| {
                    let (name, raw) = p.split_once('=').unwrap_or_else(|| {
                        eprintln!("--param takes NAME=VALUE, not `{}`", p);
                        exit(1)
                    });
                    let (name, raw) = (name.trim(), raw.trim());
                    // A literal in the language's grammar; a bare identifier is an instrument.
                    let lit = crate::syntax::parse_lit(raw).unwrap_or_else(|e| {
                        if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_') && !raw.starts_with(|c: char| c.is_ascii_digit()) {
                            crate::Lit::Str(raw.to_string())
                        } else {
                            eprintln!("--param {}: `{}` is not a literal (such as 20d, 100 shares, 0.02 or \"SPY\"): {}", name, raw, e.message);
                            exit(1)
                        }
                    });
                    (name.to_string(), lit)
                })
                .collect()
        })
        .unwrap_or_default();
    cfg
}

/// What a run's options say of its mode (K-6.2, K-6.4): the mode, the
/// recorded run it replays, whether paced, the deadline, the deployment.
type ModeOptions = (crate::kernel::RunMode, Option<String>, bool, Option<i64>, Option<crate::live::Deployment>);

/// The executor mode a run's options name (K-6.2, K-6.4): `--mode
/// replay-sim` (the default), `live-sim` with `--session S` (a live session
/// of the data service at `--data SOCKET`), or `live-broker` with
/// `--deployment FILE`, the broker it names (over the live session `--session
/// S` or the deployment's recording stream names, else a rehearsal over the
/// data's replay); `--replay-of RUN` replays a live-sim run's recorded
/// stream, `--paced` at the data layer's clock's pace; `--deadline
/// SECONDS|none` overrides one bar of the decision calendar.
fn run_mode(args: &Args) -> ModeOptions {
    use crate::kernel::RunMode;
    let fail = |m: String| -> ! {
        eprintln!("{}", m);
        exit(2)
    };
    let deployment = args
        .opts
        .get("deployment")
        .map(|p| crate::live::Deployment::read(Path::new(p)).unwrap_or_else(|e| fail(format!("--deployment {}", e))));
    let mode = match args.opts.get("mode").map(String::as_str) {
        None | Some("replay-sim") => RunMode::ReplaySim,
        Some("live-sim") => {
            // The session: --session S, or the deployment document's
            // recording stream (K-6.5, taken in every live mode; A-D52).
            let named = args.opts.get("session").cloned();
            let session = match &deployment {
                Some(d) => crate::live::session_of(named, d).unwrap_or_else(|e| fail(format!("--session: {}", e))),
                None => named,
            };
            RunMode::LiveSim {
                session: session.unwrap_or_else(|| fail("--mode live-sim reads a live session: name it with --session S or a deployment document's `recording stream S`".into())),
            }
        }
        Some("live-broker") => {
            let Some(d) = &deployment else {
                fail("--mode live-broker takes its deployment document: --deployment FILE (K-6.5)".into())
            };
            let session = crate::live::session_of(args.opts.get("session").cloned(), d).unwrap_or_else(|e| fail(format!("--session: {}", e)));
            RunMode::LiveBroker { session }
        }
        Some(m) => fail(format!("--mode: `{}` is not replay-sim, live-sim or live-broker", m)),
    };
    if args.opts.contains_key("session") && mode == RunMode::ReplaySim {
        fail("--session names the live session of --mode live-sim or live-broker".into());
    }
    if deployment.is_some() && mode == RunMode::ReplaySim {
        fail("--deployment is a live run's (K-6.5): --mode live-sim or live-broker".into());
    }
    let live = mode.session().is_some() || args.opts.contains_key("replay-of");
    if live && DATA_SOCKET.get().is_none() {
        fail("a live session and its recording are the data service's: name it with --data SOCKET".into());
    }
    let deadline = args.opts.get("deadline").map(|s| match s.as_str() {
        "none" => i64::MAX,
        x => x
            .parse::<f64>()
            .ok()
            .filter(|v| *v >= 0.0)
            .map(|v| (v * 1e9).round() as i64)
            .unwrap_or_else(|| fail(format!("--deadline: `{}` is not a number of seconds or `none`", x))),
    });
    (mode, args.opts.get("replay-of").cloned(), args.flags.contains("paced"), deadline, deployment)
}

/// What runs the program, under a plan: the fold over the data layer's
/// stream is the only driver (M-2); `--checkpoint-every` writes its
/// checkpoints and `--resume` continues one.
fn make_runner_with(args: &Args, lowered: Option<crate::lower::Lowered>) -> Box<Runner> {
    let checkpoint_every = args.opts.get("checkpoint-every").map(|s| match s.as_str() {
        "month" => crate::kernel::CheckpointEvery::Month,
        n => crate::kernel::CheckpointEvery::Bars(n.parse().unwrap_or_else(|_| {
            eprintln!("--checkpoint-every: `{}` is not `month` or a number of bars", n);
            exit(2)
        })),
    });
    let checkpoint_dir = args.opts.get("checkpoint-dir").map(PathBuf::from);
    let resume = args.opts.get("resume").map(PathBuf::from);
    // A run writes its outputs to its data service (K-7.1, E-66).
    let writes = args.cmd == "run";
    let (mode, replay_of, paced, deadline, deployment) = run_mode(args);
    Box::new(move |prog, client, cfg, horizon| {
        let mut opts = crate::kernel::Replay {
            checkpoint_every,
            horizon,
            write_outputs: writes,
            mode: mode.clone(),
            replay_of: replay_of.clone(),
            paced,
            deadline,
            deployment: deployment.clone(),
            ..Default::default()
        };
        if let Some(path) = &resume {
            // Over a data service, a checkpoint is a cache object named by its
            // key (K-4.7); in process, a file.
            let key = path.to_string_lossy().to_string();
            let cp: crate::kernel::Checkpoint = if lasting_store() && key.len() == 64 && key.chars().all(|c| c.is_ascii_hexdigit()) {
                crate::kernel::checkpoints::read(client, &key)?
            } else {
                let text = std::fs::read_to_string(path).map_err(|e| RunError::Request(format!("{}: {}", path.display(), e)))?;
                serde_json::from_str(&text).map_err(|e| RunError::Request(format!("{}: {}", path.display(), e)))?
            };
            eprintln!("resuming from {} (checkpoint of {})", path.display(), format_timestamp(cp.last_bar));
            opts.from = Some(cp);
        }
        crate::kernel::on_kernel_thread(|| {
            // The simulation, or in live-broker the deployment's broker.
            let mut exec = crate::kernel::executor_for(&cfg, &opts)?;
            let mut written: Result<(), RunError> = Ok(());
            let mut save = |cp: crate::kernel::Checkpoint| {
                // Over a data service the checkpoint is a cache object (K-4.7).
                if lasting_store() {
                    match crate::kernel::checkpoints::write(client, &cp) {
                        Ok(key) => eprintln!("checkpoint {} of {} (seq {})", key, format_timestamp(cp.last_bar), cp.cursor),
                        Err(e) => {
                            if written.is_ok() {
                                written = Err(e);
                            }
                        }
                    }
                    return;
                }
                let Some(dir) = &checkpoint_dir else { return };
                let r = (|| {
                    std::fs::create_dir_all(dir).map_err(|e| RunError::Request(format!("{}: {}", dir.display(), e)))?;
                    let path = dir.join(format!("{}.json", format_timestamp(cp.last_bar)));
                    let text = serde_json::to_string(&cp).map_err(|e| RunError::Internal(e.to_string()))?;
                    std::fs::write(&path, text).map_err(|e| RunError::Request(format!("{}: {}", path.display(), e)))?;
                    eprintln!("checkpoint {} written", path.display());
                    Ok(())
                })();
                if r.is_err() && written.is_ok() {
                    written = r;
                }
            };
            let (r, k) = crate::kernel::replay(prog, lowered.as_ref(), client, cfg.clone(), exec.as_mut(), &opts, &mut save)?;
            std::mem::forget(k);
            written.map(|_| r)
        })
    })
}

/// The process's peak resident set in MB (`fold::resident_mb`), or `None`
/// where it is not read.
fn peak_rss_mb() -> Option<f64> {
    crate::kernel::fold::resident_mb().1
}

pub fn main() {
    main_with(std::env::args().skip(1).collect())
}

/// The commands, their arguments given (the front's `abt show plan` is the
/// compiler's `plan` here).
pub fn main_with(raw: Vec<String>) {
    let args = parse_args(raw);
    match args.cmd.as_str() {
        "check" => {
            let ws = workspace(&args.files);
            let diags = check_workspace(&ws);
            for d in &diags {
                println!("{}", d);
            }
            let errors = diags.iter().filter(|d| d.severity == Severity::Error).count();
            let warnings = diags.len() - errors;
            // Degrees of freedom per strategy (data-bundle doc, section 6):
            // what the study report counts, printed for every strategy that
            // checks.
            let mut names: Vec<&str> = ws.strategies().map(|s| s.name.as_str()).collect();
            names.sort_unstable();
            for name in names {
                if let (Some(p), _) = check_program(&ws, name) {
                    println!("{}: {}", name, p.degrees_of_freedom.summary());
                }
            }
            let strategies = ws.strategies().count();
            println!("{} strategies, {} libraries checked: {} error(s), {} warning(s)", strategies, ws.libraries().count(), errors, warnings);
            exit(if errors > 0 { 1 } else { 0 })
        }
        "ir" => {
            // abt ir --strategy NAME --stage parsed|checked|normalised [--json] <files...>
            let ws = workspace(&args.files);
            let stage = args.opts.get("stage").cloned().unwrap_or_else(|| "normalised".into());
            let json = args.flags.contains("json");
            if stage == "parsed" {
                if json {
                    println!("{}", serde_json::json!({"stage": "parsed", "source": crate::compiler::print::render_parsed(&ws.units)}));
                } else {
                    print!("{}", crate::compiler::print::render_parsed(&ws.units));
                }
                return;
            }
            let name = args.opts.get("strategy").cloned().unwrap_or_else(|| usage(1));
            let (prog, diags) = check_program(&ws, &name);
            for d in &diags {
                eprintln!("{}", d);
            }
            let Some(prog) = prog else {
                eprintln!("strategy `{}` does not check; fix the errors above", name);
                exit(1)
            };
            let text = stage_text(&args, &prog, &stage, json).unwrap_or_else(|e| {
                eprintln!("{}", e);
                exit(2)
            });
            print!("{}", text);
        }
        "hash" => {
            // abt hash --strategy NAME [--json | --show] <files...>: H(P), the
            // program's identity (V-8.4 form 3, A-6); --json adds the normal
            // form as source, --show prints the bytes hashed (P-2).
            let (prog, _) = checked_program(&args);
            let nir = crate::compiler::normalise(&prog);
            if args.flags.contains("show") {
                println!("{}", crate::compiler::normalise::hashed_text(&nir));
            } else if args.flags.contains("json") {
                println!("{}", serde_json::json!({"strategy": prog.strategy, "program_hash": nir.hash, "normal_form": nir.source(&prog)}));
            } else {
                println!("{}  {}", nir.hash, prog.strategy);
            }
        }
        "plan" => {
            // abt show plan --strategy NAME [--observed] [--json] [--plan written|optimised] [(--data STORE|SOCKET | --synthetic ...)] <files...>
            let ws = workspace(&args.files);
            let name = args.opts.get("strategy").cloned().unwrap_or_else(|| usage(1));
            let (prog, diags) = check_program(&ws, &name);
            for d in &diags {
                eprintln!("{}", d);
            }
            let Some(prog) = prog else {
                eprintln!("strategy `{}` does not check; fix the errors above", name);
                exit(1)
            };
            let has_data = args.flags.contains("synthetic") || args.opts.contains_key("data");
            let observed = args.flags.contains("observed");
            if observed && !has_data {
                eprintln!("--observed runs the strategy: name --data STORE|SOCKET or --synthetic");
                exit(2)
            }
            let loaded = if has_data { Some(load_dataset(&args, &prog)) } else { None };
            let opts = match &loaded {
                Some((ds, label)) => compile_options_with(
                    &args,
                    &prog,
                    Some((ds, label.as_deref().unwrap_or(if args.flags.contains("synthetic") { "synthetic" } else { "data" }))),
                ),
                None => compile_options(&args, &prog),
            };
            let compiled = crate::compiler::compile(&prog, &opts);
            let mut plan = compiled.plan.clone();
            if observed {
                let (ds, _) = loaded.as_ref().unwrap();
                let cfg = exec_config(&args, &prog);
                match crate::kernel::run_planned(&prog, &compiled.lowered, ds, cfg) {
                    Ok(r) => plan = plan.with_observed(&r.literal_counts),
                    Err(e) => {
                        eprintln!("run halted: {}", e);
                        exit(1)
                    }
                }
            }
            if args.flags.contains("json") {
                println!("{}", serde_json::to_string_pretty(&plan.json()).unwrap_or_default());
            } else {
                print!("{}", plan.text());
            }
        }
        "rewrite-log" => {
            // abt rewrite-log --strategy NAME [--json] <files...>
            let ws = workspace(&args.files);
            let name = args.opts.get("strategy").cloned().unwrap_or_else(|| usage(1));
            let (prog, diags) = check_program(&ws, &name);
            for d in &diags {
                eprintln!("{}", d);
            }
            let Some(prog) = prog else {
                eprintln!("strategy `{}` does not check; fix the errors above", name);
                exit(1)
            };
            let opts = compile_options(&args, &prog);
            let compiled = crate::compiler::compile(&prog, &opts);
            if args.flags.contains("json") {
                print!("{}", compiled.rewritten.log.json_lines());
            } else {
                print!("{}", compiled.rewritten.log.table());
            }
        }
        "contract" => {
            // abt contract --strategy NAME [--json] [(--data STORE|SOCKET | --synthetic ...)] <files...>
            let ws = workspace(&args.files);
            let name = args.opts.get("strategy").cloned().unwrap_or_else(|| usage(1));
            let (prog, diags) = check_program(&ws, &name);
            for d in &diags {
                eprintln!("{}", d);
            }
            let Some(prog) = prog else {
                eprintln!("strategy `{}` does not check; fix the errors above", name);
                exit(1)
            };
            // Without data, the contract of the program (K-3.7): its static
            // clauses proven, the others open; with data, a run's statuses.
            let has_data = args.flags.contains("synthetic") || args.opts.contains_key("data");
            let contract = if has_data {
                let (ds, _) = load_dataset(&args, &prog);
                let cfg = exec_config(&args, &prog);
                match crate::kernel::run(&prog, &ds, cfg) {
                    Ok(r) => r.contract,
                    Err(e) => {
                        eprintln!("run halted: {}", e);
                        exit(match e {
                            RunError::Unbound(_) | RunError::Precondition { .. } => 2,
                            _ => 1,
                        })
                    }
                }
            } else {
                crate::contract::contract(&prog)
            };
            if args.flags.contains("json") {
                println!("{}", serde_json::to_string_pretty(&contract).unwrap_or_default());
            } else {
                print!("{}", contract.table());
            }
        }
        "verify" => {
            // abt verify --strategy NAME [--tier N] [--solver z3|cvc5] [--replay-dir DIR] [--json] [(--data STORE|SOCKET | --synthetic ...)] <files...>
            let ws = workspace(&args.files);
            let name = args.opts.get("strategy").cloned().unwrap_or_else(|| usage(1));
            let (prog, diags) = check_program(&ws, &name);
            for d in &diags {
                eprintln!("{}", d);
            }
            let Some(prog) = prog else {
                eprintln!("strategy `{}` does not check; fix the errors above", name);
                exit(1)
            };
            let max_tier: u8 = option(&args.opts, "tier", "a tier from 0 to 6", 6);
            if max_tier > 6 {
                eprintln!("--tier: `{}` is not a tier from 0 to 6", max_tier);
                exit(2)
            }
            let has_data = args.flags.contains("synthetic") || args.opts.contains_key("data");
            let loaded = if has_data { Some(load_dataset(&args, &prog)) } else { None };
            let opts = match &loaded {
                Some((ds, label)) => compile_options_with(
                    &args,
                    &prog,
                    Some((ds, label.as_deref().unwrap_or(if args.flags.contains("synthetic") { "synthetic" } else { "data" }))),
                ),
                None => compile_options(&args, &prog),
            };
            let mut compiled = crate::compiler::compile(&prog, &opts);
            let cfg = exec_config(&args, &prog);
            let inputs = crate::verify::VerifyInputs {
                prog: &prog,
                diags: &diags,
                opts: &opts,
                max_tier,
                data: loaded.as_ref().map(|(ds, _)| (ds, cfg.clone())),
            };
            let report = crate::verify::verify(&inputs, &mut compiled);
            use crate::compiler::Stage;
            if args.flags.contains("json") {
                println!("{}", serde_json::to_string_pretty(&report.json()).unwrap_or_default());
            } else {
                print!("{}", report.text());
            }
            if report.refuted() {
                exit(1)
            }
        }
        "graph" => {
            // abt graph --strategy NAME [(--data STORE|SOCKET | --synthetic ...)] <files...>
            let (prog, _) = checked_program(&args);
            let opts = compile_options(&args, &prog);
            let compiled = crate::compiler::compile(&prog, &opts);
            print!("{}", observe::show_graph(&prog, &compiled));
        }
        "table" => {
            // abt table --strategy NAME --table coverage|plan|book|binding|summary|extension|carried|derivation|failure [--rel R] [--at T] [--symbol SYM] [--out FILE] [--json] (--data STORE|SOCKET | --synthetic ...) <files...>
            let (prog, _) = checked_program(&args);
            let which = args.opts.get("table").cloned().unwrap_or_else(|| {
                eprintln!("table needs --table NAME (coverage, plan, book, binding, summary, extension, carried, derivation, failure)");
                usage(1)
            });
            let (dataset, label) = load_dataset(&args, &prog);
            let opts = compile_options_with(
                &args,
                &prog,
                Some((&dataset, label.as_deref().unwrap_or(if args.flags.contains("synthetic") { "synthetic" } else { "data" }))),
            );
            let compiled = crate::compiler::compile(&prog, &opts);
            let cfg = exec_config(&args, &prog);
            let at = at_option(&args);
            let json = args.flags.contains("json");
            let out = args.opts.get("out").map(PathBuf::from);
            let needs_rel = matches!(which.as_str(), "extension" | "carried" | "derivation" | "failure");
            let rel = if needs_rel { Some(rel_option(&args, "this table")) } else { args.opts.get("rel").cloned() };
            let record = which == "summary";
            let client = data_client(&prog, &dataset).unwrap_or_else(|e| {
                eprintln!("{}", e);
                exit(2)
            });
            let text = with_kernel(&prog, &client, &compiled.lowered, cfg, record, rel.as_slice(), false, |result, k| {
                use crate::state::tables;
                let result = result.clone();
                let bars = result.bars.clone();
                let table = match which.as_str() {
                    "coverage" => tables::coverage(&result),
                    "plan" => tables::plan(&compiled.plan.clone().with_observed(k.literal_counts())),
                    "book" => tables::book(&result),
                    "binding" => tables::binding(&prog, &dataset),
                    "summary" => tables::summary(k, &prog),
                    "extension" | "carried" | "derivation" | "failure" => {
                        let rel = rel.clone().unwrap();
                        match which.as_str() {
                            "extension" => tables::extension(k, &prog, &rel, &bars, None)?,
                            "carried" => tables::carried(k, &prog, &rel, &bars, None)?,
                            "derivation" => {
                                let t = bar_for(k, &prog, &rel, at, &bars)?;
                                tables::derivation(k, &prog, &rel, t, None)?
                            }
                            _ => {
                                let t = bar_for(k, &prog, &rel, at, &bars)?;
                                let sym = symbol_for(k, &args)?;
                                tables::failure(k, &prog, &rel, t, None, sym)?
                            }
                        }
                    }
                    other => {
                        return Err(RunError::Request(format!(
                            "--table: `{}` is not one of coverage, plan, book, binding, summary, extension, carried, derivation, failure",
                            other
                        )))
                    }
                };
                if let Some(p) = &out {
                    table.write(p).map_err(RunError::Request)?;
                }
                Ok(if json {
                    format!("{}\n", serde_json::to_string_pretty(&table.json()).unwrap_or_default())
                } else {
                    table.text()
                })
            });
            match text {
                Ok(t) => print!("{}", t),
                Err(e) => {
                    eprintln!("{}", e);
                    exit(1)
                }
            }
        }
        "show" => {
            let ws = workspace(&args.files);
            let name = args.opts.get("strategy").cloned().unwrap_or_else(|| usage(1));
            let (prog, diags) = check_program(&ws, &name);
            for d in &diags {
                eprintln!("{}", d);
            }
            let Some(prog) = prog else {
                eprintln!("strategy `{}` does not check; fix the errors above", name);
                exit(1)
            };
            print!("{}", observe::show_program(&prog));
        }
        "query" => {
            // abt query --strategy NAME (--data STORE|SOCKET | --synthetic ...) --text QUERY [--text QUERY]... [--json] [--out FILE] <files...>
            let ws = workspace(&args.files);
            let name = args.opts.get("strategy").cloned().unwrap_or_else(|| usage(1));
            let (prog, diags) = check_program(&ws, &name);
            for d in &diags {
                eprintln!("{}", d);
            }
            let Some(prog) = prog else {
                eprintln!("strategy `{}` does not check; fix the errors above", name);
                exit(1)
            };
            let texts: Vec<String> = args.multi.get("text").cloned().unwrap_or_default();
            if texts.is_empty() {
                eprintln!("query needs --text QUERY (repeatable): ? R(A, T, X) at T = DATE, why R(...), why not R(...), trace decide at DATE, coverage over D1 .. D2, show program|plan|schedule|calendars|contract, ledger R into NAME");
                exit(2)
            }
            let queries: Vec<crate::query::Query> = texts
                .iter()
                .map(|t| {
                    crate::query::parse(t).unwrap_or_else(|e| {
                        eprintln!("{}", e);
                        exit(2)
                    })
                })
                .collect();
            // A `?` query is a rule the run holds beside the program's (V-8.1).
            let prepared = crate::query::prepare(&ws, &name, &prog, &queries).unwrap_or_else(|e| {
                eprintln!("{}", e);
                exit(2)
            });
            let prog = &prepared.program;
            let (dataset, label) = load_dataset(&args, prog);
            let cfg = exec_config(&args, prog);
            let opts = compile_options_with(
                &args,
                prog,
                Some((&dataset, label.as_deref().unwrap_or(if args.flags.contains("synthetic") { "synthetic" } else { "data" }))),
            );
            let compiled = crate::compiler::compile(prog, &opts);
            let json = args.flags.contains("json");
            let client = data_client(prog, &dataset).unwrap_or_else(|e| {
                eprintln!("{}", e);
                exit(2)
            });
            // The relations the forms other than `?` read after the run (a
            // `?` is a rule of the run).
            let read_after: Vec<String> = queries
                .iter()
                .filter_map(|q| match q {
                    crate::query::Query::Why { relation, .. }
                    | crate::query::Query::WhyNot { relation, .. }
                    | crate::query::Query::Trace { relation, .. }
                    | crate::query::Query::Ledger { relation, .. } => Some(relation.clone()),
                    _ => None,
                })
                .collect();
            // The coverage reads every relation at every bar.
            let read_after_any = queries.iter().any(|q| matches!(q, crate::query::Query::Coverage { .. }));
            let answers = with_kernel(prog, &client, &compiled.lowered, cfg, false, &read_after, read_after_any, |result, k| {
                // `ledger ... into` writes through the data service the run
                // read, when its store lasts.
                let cx = crate::query::Context {
                    prog,
                    result,
                    prepared: &prepared,
                    plan: Some(&compiled.plan),
                    out: lasting_store().then_some((&client, result.run_id.as_str())),
                };
                Ok(queries.iter().enumerate().map(|(i, q)| crate::query::answer(k, &cx, i, q)).collect::<Vec<_>>())
            })
            .unwrap_or_else(|e| {
                eprintln!("{}", e);
                exit(1)
            });
            let mut failed = false;
            for (text, a) in texts.iter().zip(answers) {
                match a {
                    Ok(a) => {
                        if json {
                            println!("{}", serde_json::json!({"query": text, "table": a.table.as_ref().map(|t| t.json()), "text": a.text}));
                        } else {
                            if texts.len() > 1 {
                                println!("{}", text);
                            }
                            print!("{}", a.text);
                        }
                        if let (Some(path), Some(t)) = (args.opts.get("out"), &a.table) {
                            if let Err(e) = t.write(Path::new(path)) {
                                eprintln!("--out {}: {}", path, e);
                                failed = true;
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("{}: {}", text, e);
                        failed = true;
                    }
                }
            }
            if failed {
                exit(1)
            }
        }
        "run" => {
            let started = std::time::Instant::now();
            let ws = workspace(&args.files);
            let name = args.opts.get("strategy").cloned().unwrap_or_else(|| usage(1));
            let (prog, diags) = check_program(&ws, &name);
            for d in &diags {
                eprintln!("{}", d);
            }
            let Some(prog) = prog else {
                eprintln!("strategy `{}` does not check; fix the errors above", name);
                exit(1)
            };
            let checked_at = started.elapsed().as_secs_f64();
            let (dataset, bundle_label) = load_dataset(&args, &prog);
            let loaded_at = started.elapsed().as_secs_f64();
            let cfg = exec_config(&args, &prog);
            let verify = args.flags.contains("verify-causality");
            // What the report needs from the data, read before a run may take it over.
            let tuple_count: usize = dataset.facts.values().map(|tus| tus.len()).sum();
            // The plan (compiler design, "Lower"): the optimised one unless
            // `--plan written` asks for the written order and no rewrite.
            let opts = compile_options_with(
                &args,
                &prog,
                Some((&dataset, bundle_label.as_deref().unwrap_or(if args.flags.contains("synthetic") { "synthetic" } else { "data" }))),
            );
            let compiled = crate::compiler::compile(&prog, &opts);
            // The levels this run reads in place of the base rows asked
            // (A012; 08-levels, section 11), said where the run starts as
            // the checker's warnings are. Not where the run's own options
            // keep the rows: no pushdown, a ledger or the state tables read
            // after it, a broker's executor, a replay of a recording (which
            // reads what the recorded stream made).
            let on_rows = args.flags.contains("no-pushdown")
                || args.opts.contains_key("ledger")
                || args.opts.contains_key("tables")
                || args.opts.contains_key("replay-of")
                || args.opts.get("mode").is_some_and(|m| m == "live-broker");
            if !on_rows {
                for w in compiled.analysis.warnings.iter().filter(|w| w.code == "A012" && !w.note) {
                    eprintln!("{}", w);
                }
            }
            // The universe's views read at their buckets' last bars (A013,
            // 08-levels L-9.3): whatever the run's mode, a session's too.
            if !args.flags.contains("no-pushdown") {
                for w in compiled.analysis.warnings.iter().filter(|w| w.code == "A013") {
                    eprintln!("{}", w);
                }
            }
            // A program that does not mean what it says (A014, A015; E-232,
            // E-236), said where the run starts whatever its options.
            for w in compiled.analysis.warnings.iter().filter(|w| w.code == "A014" || w.code == "A015") {
                eprintln!("{}", w);
            }
            let lowered = compiled.lowered.clone();
            // The batch kernel takes the facts over when nothing reads the
            // dataset after the run (one copy of the data in memory).
            let runner = make_runner_with(&args, Some(lowered.clone()));
            let ledger: Vec<String> = args
                .opts
                .get("ledger")
                .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
                .unwrap_or_default();
            let ledger_out = args.opts.get("ledger-out").map(PathBuf::from);
            if !ledger.is_empty() && ledger_out.is_none() {
                eprintln!("--ledger needs --ledger-out DIR");
                exit(2)
            }
            let tables_out = args.opts.get("tables").map(PathBuf::from);
            if let Some(dir) = &tables_out {
                // The binding table reads the dataset, which the kernel may
                // take over for the run: written first.
                std::fs::create_dir_all(dir).unwrap_or_else(|e| {
                    eprintln!("--tables {}: {}", dir.display(), e);
                    exit(2)
                });
                if let Err(e) = crate::state::tables::binding(&prog, &dataset).write(&dir.join("binding.arrow")) {
                    eprintln!("--tables: {}", e);
                    exit(2)
                }
            }
            // A live-sim run and a replay of one go through the runner, which
            // reads the mode's options.
            let live = ["mode", "session", "replay-of", "deadline", "deployment"].iter().any(|o| args.opts.contains_key(*o)) || args.flags.contains("paced");
            let keeps = !live && (!ledger.is_empty() || tables_out.is_some() || !args.opts.contains_key("checkpoint-every") && !args.opts.contains_key("resume"));
            // A ledger or the state tables read every bar after the run: the
            // history stays whole for them whatever --history says. So it
            // does for a run that writes checkpoints or resumes from one: a
            // checkpoint carries neither the horizon nor what the eviction
            // kept behind it (ERRATA E-135, E-180).
            let checkpoints = args.opts.contains_key("checkpoint-every") || args.opts.contains_key("resume");
            // A run that keeps only its window halts at the first read behind
            // it that it cannot answer as its whole history would, before the
            // answer is used (ERRATA E-180, E-184), as a run made through the
            // kernel service does: it never answers otherwise in silence.
            let window = cfg.trim_stores && ledger.is_empty() && tables_out.is_none() && !live && !checkpoints;
            let cfg = ExecConfig {
                trim_stores: window,
                halt_behind_window: window,
                ..cfg
            };
            let mut notes: Vec<String> = Vec::new();
            // The kernel is kept after the run for the coverage report's
            // explanations, the ledger and the state tables; a run that
            // writes or resumes checkpoints goes through the runner.
            // The data service the run reads and writes its outputs to; the
            // reporter reads them there after the run.
            let client = data_client(&prog, &dataset).unwrap_or_else(|e| {
                eprintln!("{}", e);
                exit(2)
            });
            // The data service holds the data now.
            drop(dataset);
            let keeping = |cfg: ExecConfig, made_whole: Option<&str>| {
                run_keeping(
                    &prog,
                    Some(&lowered),
                    &client,
                    cfg,
                    &ledger,
                    ledger_out.as_deref(),
                    tables_out.as_deref().map(|d| (d, &compiled.plan)),
                    made_whole,
                )
            };
            let outcome = if keeps {
                keeping(cfg.clone(), None).map(|(r, n)| {
                    notes = n;
                    r
                })
            } else {
                runner(&prog, &client, cfg.clone(), None)
            };
            // The window run halted on what is behind its window: a read
            // behind its horizon (E-180, E-184), a tuple before its window it
            // left out (E-183), a tuple received too long after its bar
            // (E-181). It is made again with its whole history, as the plan
            // executor makes it (`abt_query::plan::exec`), under the same id
            // and into the same store: the rows the halted run wrote are the
            // whole run's first rows. Said on stderr, and recorded in the
            // run's report (`made_whole`), in the halt's words without their
            // advice to make the run whole, which is followed here. That run
            // bounds nothing. (A run that keeps only its window is one whose
            // kernel is kept.) `--halt-behind-window` leaves it halted: the
            // halt's words, advice included, and exit 1.
            let remake = !args.flags.contains("halt-behind-window");
            let (outcome, cfg, made_whole) = match outcome {
                Err(RunError::BehindWindow(halt)) if cfg.trim_stores && keeps && remake => {
                    let why = halt.strip_suffix(crate::kernel::MAKE_IT_WHOLE).unwrap_or(&halt);
                    eprintln!("run made again with its whole history (--history all): keeping only its window, it halted ({})", why);
                    let whole = ExecConfig {
                        trim_stores: false,
                        halt_behind_window: false,
                        ..cfg
                    };
                    let again = keeping(whole.clone(), Some(why)).map(|(r, n)| {
                        notes = n;
                        r
                    });
                    (again, whole, true)
                }
                other => (other, cfg, false),
            };
            let result = outcome.unwrap_or_else(|e| {
                match e {
                    RunError::Request(m) => eprintln!("{}", m),
                    // Refused before the first barrier (K-3.2).
                    RunError::Unbound(_) | RunError::Precondition { .. } => {
                        eprintln!("{}", e);
                        exit(2)
                    }
                    // Refused by its configuration or its mode (a broker
                    // without an adapter, K-6.4).
                    RunError::Config(_) => eprintln!("run refused: {}", e),
                    e => eprintln!("run halted: {}", e),
                }
                exit(1)
            });
            if args.flags.contains("timing") {
                let total = started.elapsed().as_secs_f64();
                let run_s = total - loaded_at;
                let s = &result.stats;
                let mb = |m: Option<f64>| m.map(|m| format!("{:.1}", m)).unwrap_or_else(|| "unavailable".into());
                eprintln!(
                    "timing load_s={:.3} build_s={:.3} run_s={:.3} total_s={:.3} bars={} symbols={} tuples={} decisions={} bars_per_s={:.1} peak_rss_mb={} window_calls={} window_bars_solved={} window_groups={} window_rows_cached={} late_tuples={} memo_entries={} pushed_answers={} parallel_steps={} parallel_rows={} parallel_secs={:.3} rows_state_groups={} trimmed_rows={} warm_secs={:.3} trim_secs={:.3} evict_secs={:.3} rss_at_first_barrier_mb={} peak_rss_at_first_barrier_mb={} prefetch_skipped={} rows_walks={} rows_walked_bars={} horizon_reads={} horizon_misses={} kept_entity_rows={} kept_anchor_rows={} made_whole={}",
                    loaded_at - checked_at,
                    checked_at,
                    run_s,
                    total,
                    result.bars.len(),
                    result.symbols.len(),
                    // A served run holds no dataset: its tuples are the rows
                    // the stream delivered.
                    if tuple_count > 0 { tuple_count } else { s.received_rows },
                    result.decisions.len(),
                    if run_s > 0.0 { result.bars.len() as f64 / run_s } else { 0.0 },
                    mb(peak_rss_mb()),
                    s.window_calls,
                    s.window_bars_solved,
                    s.window_groups,
                    s.window_rows_cached,
                    s.late_tuples,
                    s.memo_entries,
                    s.pushed_answers,
                    s.parallel_steps,
                    s.parallel_rows,
                    s.parallel_secs,
                    s.rows_state_groups,
                    s.trimmed_rows,
                    s.warm_secs,
                    s.trim_secs,
                    s.evict_secs,
                    mb(s.rss_at_first_barrier_mb),
                    mb(s.peak_rss_at_first_barrier_mb),
                    s.prefetch_skipped,
                    s.rows_walks,
                    s.rows_walked_bars,
                    s.horizon_reads,
                    s.horizon_misses,
                    s.kept_entity_rows,
                    s.kept_anchor_rows,
                    // The run was made again whole after its window run
                    // halted: the counts above are the whole run's, and
                    // the seconds both runs'.
                    u8::from(made_whole)
                );
                // What the kernel adds between a bar's barrier and its
                // decisions (A-7.3): over every barrier of the run, and over
                // those a decision was scheduled at.
                eprintln!("barriers {}", latency_line(&s.barrier_secs));
                eprintln!("decision barriers {}", latency_line(&s.decision_barrier_secs));
            }
            println!(
                "strategy {} over {} bars ({} to {}), {} symbols",
                prog.strategy,
                result.bars.len(),
                format_timestamp(result.bars[0]),
                format_timestamp(*result.bars.last().unwrap()),
                result.symbols.len()
            );
            println!("decisions: {}   fills: {}   dropped: {}", result.decisions.len(), result.fills.len(), result.dropped.len());
            if let Some(hash) = &result.deployment_hash {
                let by_broker = result.fills.iter().filter(|f| f.broker.is_some()).count();
                println!("mode: {}   deployment {}   fills from the broker: {}", result.mode, hash, by_broker);
            }
            println!(
                "plan: {} ({} of {} rules reordered, {} infeasible, {} elided, {} rewrites; abt show plan --observed prints the estimates against this run)",
                lowered.label,
                compiled.plan.totals.reordered,
                compiled.plan.totals.rules,
                compiled.plan.totals.infeasible,
                compiled.plan.totals.elided,
                compiled.rewritten.log.entries.len()
            );
            for n in &lowered.notes {
                println!("plan note: {}", n);
            }
            // The metrics: the query layer's, over the tables the run wrote
            // (Q-3.1, E-66).
            let reported = match (REPORTER.get(), client.reconnect()) {
                (Some(report), Some(Ok(conn))) => Some(report(conn, &result.run_id, &prog.report.calendar)),
                (Some(_), Some(Err(e))) => Some(Err(e)),
                _ => None,
            };
            match &reported {
                Some(Ok((lines, _))) => {
                    for l in lines {
                        println!("{}", l);
                    }
                }
                Some(Err(e)) => println!("metrics: not computed ({})", e),
                None => println!("metrics: the query layer's (abt metrics --run {})", result.run_id),
            }
            if let Some(path) = args.opts.get("returns") {
                let Some(Ok((_, rows))) = &reported else {
                    eprintln!("error: --returns: the returns are the query layer's, which this run could not reach");
                    std::process::exit(1);
                };
                use crate::table::{write_table, Col};
                write_table(
                    Path::new(path),
                    vec![
                        ("t", Col::Time(rows.iter().map(|r| Some(r.0)).collect())),
                        ("ret", Col::Float(rows.iter().map(|r| Some(r.1)).collect())),
                        ("pnl", Col::Float(rows.iter().map(|r| Some(r.2)).collect())),
                    ],
                )
                .unwrap_or_else(|e| {
                    eprintln!("error: --returns: {}", e);
                    std::process::exit(1);
                });
            }
            println!(
                "costs: commissions {:.2}   fees {:.2}   slippage {:.2}   impact {:.2}   turnover {:.2}",
                result.costs.commissions, result.costs.fees, result.costs.slippage, result.costs.impact, result.costs.turnover
            );
            println!(
                "liquidity: fill ratio {:.3}   participation avg {:.2}%   max {:.2}%",
                result.liquidity.fill_ratio,
                result.liquidity.avg_participation * 100.0,
                result.liquidity.max_participation * 100.0
            );
            println!(
                "funding: cash interest {:.2}   margin interest {:.2}   borrow fees {:.2}   short rebate {:.2}",
                result.funding.cash_interest, result.funding.margin_interest, result.funding.borrow_fees, result.funding.short_rebate
            );
            let count = |f: &dyn Fn(&crate::kernel::Action) -> bool| result.actions.iter().filter(|a| f(&a.action)).count();
            println!(
                "actions: {} splits   {} dividends   {} delistings",
                count(&|a| matches!(a, crate::kernel::Action::Split { .. })),
                count(&|a| matches!(a, crate::kernel::Action::Dividend { .. })),
                count(&|a| matches!(a, crate::kernel::Action::Delisting { .. }))
            );
            let max_lev = result.exposure.iter().map(|e| e.leverage).fold(0.0, f64::max);
            let max_gross = result.exposure.iter().map(|e| e.gross).fold(0.0, f64::max);
            println!("exposure: max gross {:.2}   max leverage {:.3}", max_gross, max_lev);
            let (coverage_text, causes) = observe::coverage_report(&prog, &result.coverage, result.bars.len());
            print!("{}", coverage_text);
            for n in &notes {
                println!("  {}", n);
            }
            if !causes.is_empty() && notes.is_empty() {
                println!("  (abt query --text 'why not RELATION(A, BAR)' names the first literal with no solution)");
            }
            if let Some(dir) = &ledger_out {
                println!("ledger written to {}", dir.display());
            }
            if lasting_store() {
                let mut names: Vec<String> = crate::kernel::outputs::RELATIONS.iter().map(|r| r.to_string()).collect();
                names.extend(prog.observes.iter().map(|o| format!("ledger.{}", o.rel)));
                println!(
                    "run {}: the outputs are kernel.{}.{{{}}} in the data service's store (abt data query 'kernel.{}.book')",
                    result.run_id,
                    result.run_id,
                    names.join(", "),
                    result.run_id
                );
            }
            if let Some(path) = args.opts.get("nav") {
                // The book at every bar.
                use crate::table::{write_table, Col};
                let ex = &result.exposure;
                let nums = |f: fn(&crate::kernel::ExposureRecord) -> f64| Col::Float(ex.iter().map(|e| Some(f(e))).collect());
                write_table(
                    Path::new(path),
                    vec![
                        ("t", Col::Time(ex.iter().map(|e| Some(e.t)).collect())),
                        ("equity", nums(|e| e.equity)),
                        ("cash", nums(|e| e.cash)),
                        ("gross", nums(|e| e.gross)),
                        ("net", nums(|e| e.net)),
                        ("leverage", nums(|e| e.leverage)),
                    ],
                )
                .unwrap_or_else(|e| {
                    eprintln!("error: --nav: {}", e);
                    std::process::exit(1);
                });
            }
            for w in &result.warnings {
                println!("warning ({}): {}", w.bias, w.message);
            }
            if !args.flags.contains("quiet") {
                let shown = if args.flags.contains("all") { result.decisions.len() } else { 20 };
                for d in result.decisions.iter().take(shown) {
                    println!("  {} {} (rule {})", format_timestamp(d.t), result.describe_decision(&d.decision), prog.rule_label(d.rule));
                }
                if result.decisions.len() > shown {
                    println!("  ... {} more (--all prints every decision)", result.decisions.len() - shown);
                }
                if args.flags.contains("fills") {
                    for f in &result.fills {
                        println!(
                            "  fill {} {} {:+} @ {:.4}{}",
                            format_timestamp(f.t),
                            result.symbols[f.equity as usize],
                            f.quantity,
                            f.price,
                            match (f.forced, f.at_last_price, f.partial) {
                                (true, _, _) => " (forced: margin call or delisting)".to_string(),
                                (_, true, true) => format!(" (last price, partial at {:.1}% of volume)", f.participation * 100.0),
                                (_, true, false) => " (last price)".to_string(),
                                (_, false, true) => format!(" (partial at {:.1}% of volume)", f.participation * 100.0),
                                (_, false, false) => String::new(),
                            }
                        );
                    }
                }
                for (t, d, reason) in &result.dropped {
                    println!("  dropped {} {}: {}", format_timestamp(*t), result.describe_decision(d), reason);
                }
            }
            println!(
                "final cash {:.2}; positions: {}",
                result.final_cash,
                result
                    .final_positions
                    .iter()
                    .map(|(s, q)| format!("{}={}", result.symbols[*s as usize], q))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            // A run outside a plan is a trial of its program's lineage once its
            // outputs are in a store that lasts (Proposition Q-2.2).
            if lasting_store() {
                println!("warning (data-snooping): this run is a trial its program's lineage counts (abt lineage); a plan counts its own (abt plan run)");
            } else {
                println!("warning (data-snooping): this run's store is temporary, so nothing counts it; run it over a data service (--data SOCKET) for its lineage to, or in a plan (abt plan run)");
            }
            if verify {
                let n = result.bars.len();
                let samples: Vec<i64> = (1..=5).map(|i| result.bars[(n * i / 6).min(n - 1)]).collect();
                // Over the run's own data service: the stream truncated at
                // each sampled bar (G5), under the history the run was
                // finally made with, the whole one when it was made again
                // whole (E-184). The check's full run is that run and its
                // truncated runs are prefixes of it, so none halts behind a
                // window the run did not halt behind; one that did would
                // exit 1 below with the halt's words.
                match crate::kernel::verify_causality_on(&prog, &client, cfg, &samples) {
                    Ok(m) if m.is_empty() => println!("causality verified at {} sampled bars", samples.len()),
                    Ok(m) => {
                        for x in m {
                            println!("causality mismatch at {}: full {:?} vs truncated {:?}", format_timestamp(x.t), x.full, x.truncated);
                        }
                        exit(1)
                    }
                    Err(e) => {
                        eprintln!("{}", e);
                        exit(1)
                    }
                }
            }
        }
        _ => usage(1),
    }
}

/// The text or JSON of a compiler stage for `abt ir --stage`.
fn stage_text(args: &Args, prog: &crate::check::Program, stage: &str, json: bool) -> Result<String, String> {
    use crate::compiler::Stage;
    let render = |s: &dyn Stage| -> String {
        if json {
            format!("{}\n", serde_json::to_string_pretty(&s.json()).unwrap_or_default())
        } else {
            s.text()
        }
    };
    match stage {
        "checked" => Ok(if json {
            format!("{}\n", serde_json::to_string_pretty(&crate::compiler::print::checked_json(prog)).unwrap_or_default())
        } else {
            crate::compiler::print::render_checked(prog)
        }),
        "normalised" | "normalized" => {
            let nir = crate::compiler::normalise(prog);
            Ok(render(&crate::compiler::normalise::NirStage { nir: &nir, prog }))
        }
        "analysed" | "analyzed" => {
            let opts = compile_options(args, prog);
            let compiled = crate::compiler::compile(prog, &opts);
            Ok(render(&compiled.analysis))
        }
        "rewritten" => {
            let opts = compile_options(args, prog);
            let compiled = crate::compiler::compile(prog, &opts);
            Ok(render(&crate::rewrite::RewrittenStage { rewritten: &compiled.rewritten, prog }))
        }
        "planned" => {
            let opts = compile_options(args, prog);
            let compiled = crate::compiler::compile(prog, &opts);
            Ok(if json {
                format!("{}\n", serde_json::to_string_pretty(&compiled.plan.json()).unwrap_or_default())
            } else {
                compiled.plan.text()
            })
        }
        other => Err(format!("--stage: `{}` is not one of parsed, checked, normalised, analysed, rewritten, planned", other)),
    }
}

/// The compiler's options from the command line: the numerics setting
/// (`--numerics`, or `--window-sums`), whether to optimise (`--plan
/// written|optimised`), the statistics of the data when one is named, the
/// solver and its budgets.
fn compile_options(args: &Args, prog: &crate::check::Program) -> crate::compiler::CompileOptions {
    compile_options_with(args, prog, None)
}

/// `compile_options` with a dataset already loaded (its statistics feed the
/// planner and the bundle-relative verdicts).
fn compile_options_with(args: &Args, prog: &crate::check::Program, loaded: Option<(&crate::kernel::Dataset, &str)>) -> crate::compiler::CompileOptions {
    use crate::compiler::CompileOptions;
    // The execution block's `numerics` field selects the aggregate implementation.
    let numerics = crate::lower::Numerics::from_running_sums(exec_config(args, prog).running_sums);
    let optimise = match args.opts.get("plan").map(|s| s.as_str()) {
        None | Some("optimised") | Some("optimized") => true,
        Some("written") => false,
        Some(other) => {
            eprintln!("--plan: `{}` is not one of written, optimised", other);
            exit(2)
        }
    };
    let has_data = args.flags.contains("synthetic") || args.opts.contains_key("data");
    let stats = match loaded {
        Some((ds, label)) => Some(crate::plan::cost::Statistics::from_dataset(prog, ds, label).with_start(prog, ds, exec_config(args, prog).start)),
        None if has_data => {
            let (ds, label) = load_dataset(args, prog);
            let cfg = exec_config(args, prog);
            Some(
                crate::plan::cost::Statistics::from_dataset(prog, &ds, &label.unwrap_or_else(|| if args.flags.contains("synthetic") { "synthetic".into() } else { "data".into() }))
                    .with_start(prog, &ds, cfg.start),
            )
        }
        None => None,
    };
    CompileOptions {
        numerics,
        optimise,
        stats,
        solver: args.opts.get("solver").cloned(),
        replay_dir: args.opts.get("replay-dir").map(PathBuf::from),
        params: exec_config(args, prog).param_overrides,
        ..CompileOptions::default()
    }
}
