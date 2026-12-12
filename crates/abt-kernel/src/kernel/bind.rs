//! The Bind stage (K-4.1) and the kernel's client of the data layer: the
//! one place the kernel talks to another layer, through the protocol (A-D3).
//! Bind sends the program's demand and receives the binding, then reads
//! what the kernel needs before the stream: the binding's instruments with
//! their keys, ticker spans and contract terms (E-34), the labels its
//! relations hold, and its calendars' sources (the keys of the relations
//! read at their own bars, the sessions, the prints a session-offset clock
//! is placed on). The kernel then puts its calendars' labels and barrier
//! instants as `kernel.<run>.calendar_label` (E-32) and subscribes; the
//! fold consumes the stream's event batches.
//!
//! A caller holding a dataset in memory (the command line on a bundle, a
//! study, a test) reaches a data service through the provider the front
//! registers, which links the data layer the kernel may not depend on
//! (ERRATA E-36).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use abt_wire::generated::abt::wire::{
    AggregateCall, AggregateRequest, AggregateResponse, Attribute, Binding, Budget, Catalog, ChainFilters, ColumnSpec, ColumnType, Demand, Distinct, DynamicNeed, Layer, Message, Need, ParamValue,
    PlanStep, Preference, PreferenceKind, PutRequest, QueryForm, QueryRequest, RelationSchema, ResolveRequest, Role, Scan, SchemaRequest, StatsRequest, StreamIndexRequest, StreamSpec,
    SubscribeRequest, VersionRef, View,
};
use abt_wire::generated::abt::wire::{Constant, ConstantKind, Identity, Series};
use abt_wire::rpc::{Client, Reply, WireError};
use abt_wire::transport::Connection;
use arrow::array::{Array, ArrayRef, AsArray, Float64Array, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit, UInt32Type};

use super::{time, Contract, Dataset, Kernel, RunError, RunWarning, Security, Sym, Symbols, Tuple, Value};
use crate::check::Program;
use crate::ir::{Cal, Kind, Lit, Literal, Rule, Term, Ty};

fn wire(e: WireError) -> RunError {
    RunError::Config(format!("the data service: {}", e))
}

/// The kernel's client of a data service.
pub struct DataClient {
    client: Client,
    /// How to open another connection to the same service, when the client
    /// knows (what reads a run's outputs beside the run, E-66).
    connector: Option<Connector>,
    /// The calls made on the service, the last `CALLS_KEPT` of them: the
    /// clock of what a run asks of the data layer before its stream. It is
    /// the client's own; nothing stored or sent carries it (E-133).
    calls: Mutex<CallLog>,
}

/// The calls a client's log keeps: a bind makes some tens, and a client
/// that serves many runs must not grow with them.
const CALLS_KEPT: usize = 4096;

/// One call the kernel made on the data layer: what it was, the relation it
/// named, what it asked of it, the rows of its answer (of what it sent, for
/// a put) and the seconds until the answer was whole, the transport and
/// the decoding of its batches included.
#[derive(Clone, Debug, PartialEq)]
pub struct DataCall {
    /// `resolve`, `schemas`, `stats`, `query`, `aggregate`, `put`, `get`,
    /// `index` or `subscribe`.
    pub call: &'static str,
    /// The relation named, `-` when the call names none.
    pub relation: String,
    /// A query's form with its window, predicate and projection, an
    /// aggregate's function and window; one word, `-` when there is none.
    pub detail: String,
    pub rows: u64,
    pub secs: f64,
    /// The thread that made the call: a run's preconditions are asked on
    /// one of their own (ERRATA E-168).
    pub thread: std::thread::ThreadId,
}

impl DataCall {
    /// The call as `ABT_TIMING_RELS` prints it.
    pub fn line(&self) -> String {
        format!("data {} {} {} rows={} secs={:.3}", self.call, self.relation, self.detail, self.rows, self.secs)
    }
}

#[derive(Default)]
struct CallLog {
    kept: VecDeque<DataCall>,
    /// The calls made so far, those no longer kept included.
    made: u64,
}

/// A window as a call's detail writes it: nothing for the whole history.
fn window_detail(t0: i64, t1: i64) -> String {
    if t0 == i64::MIN && t1 == i64::MAX {
        return String::new();
    }
    let end = |t: i64| if t == i64::MIN || t == i64::MAX { "*".to_string() } else { time::format_timestamp(t) };
    format!("@{}..{}", end(t0), end(t1))
}

/// A predicate as a call's detail writes it: each atom's column, operator
/// and number of constants, `|` within a disjunction and `&` between them.
fn predicate_detail(p: Option<&abt_wire::generated::abt::wire::Predicate>) -> String {
    use abt_wire::generated::abt::wire::Op;
    let Some(p) = p else { return String::new() };
    let op = |o: Op| match o {
        Op::Eq => "eq",
        Op::Ne => "ne",
        Op::Lt => "lt",
        Op::Le => "le",
        Op::Gt => "gt",
        Op::Ge => "ge",
        Op::In => "in",
        Op::IsNull => "null",
    };
    p.all
        .iter()
        .flatten()
        .map(|d| {
            d.atoms
                .iter()
                .map(|a| format!("{}.{}({})", a.column, op(a.op), a.values.as_ref().map_or(0, |v| v.len())))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// An identity as a call's detail writes it: the instrument's id, or the
/// label; `*` for every identity.
fn identity_detail(id: Option<&Identity>) -> String {
    match id.and_then(|i| i.values.first()) {
        Some(c) if c.kind == ConstantKind::Label => c.text.clone().unwrap_or_default(),
        Some(c) => c.int.to_string(),
        None => "*".to_string(),
    }
}

/// The relation a query form names and the form as one word: its kind, what
/// it selects, its predicate and its window.
fn form_detail(form: &QueryForm) -> (String, String) {
    let filtered = |kind: &str, what: String, p: Option<&abt_wire::generated::abt::wire::Predicate>, t0: i64, t1: i64| {
        let p = predicate_detail(p);
        let inner = match (what.is_empty(), p.is_empty()) {
            (true, true) => String::new(),
            (false, true) => format!("({})", what),
            (true, false) => format!("(where={})", p),
            (false, false) => format!("({};where={})", what, p),
        };
        format!("{}{}{}", kind, inner, window_detail(t0, t1))
    };
    match form {
        QueryForm::Point(p) => (p.relation.clone(), format!("point({})@{}", identity_detail(p.identity.as_deref()), time::format_timestamp(p.t))),
        QueryForm::Latest(p) => (p.relation.clone(), format!("latest({}){}", identity_detail(p.identity.as_deref()), window_detail(i64::MIN, p.t_max))),
        QueryForm::Series(p) => (p.relation.clone(), format!("series({}){}", identity_detail(p.identity.as_deref()), window_detail(p.t0, p.t1))),
        QueryForm::Section(p) => (p.relation.clone(), format!("section@{}", time::format_timestamp(p.t))),
        QueryForm::Scan(p) => (
            p.relation.clone(),
            filtered("scan", p.columns.as_ref().map(|c| c.join(",")).unwrap_or_default(), p.predicate.as_deref(), p.t0, p.t1),
        ),
        QueryForm::Exists(p) => (p.relation.clone(), filtered("exists", String::new(), p.predicate.as_deref(), p.t0, p.t1)),
        QueryForm::CountRows(p) => (p.relation.clone(), filtered("count", String::new(), p.predicate.as_deref(), p.t0, p.t1)),
        QueryForm::Distinct(p) => (p.relation.clone(), filtered("distinct", p.column.clone(), None, p.t0, p.t1)),
        QueryForm::Catalog(p) => (p.relation.clone(), filtered("catalog", String::new(), p.predicate.as_deref(), i64::MIN, i64::MAX)),
        QueryForm::Chain(p) => ("-".to_string(), format!("chain({})@{}", p.underlying, time::format_timestamp(p.t))),
    }
}

/// An aggregate request as a call's detail writes it: the function over its
/// columns, the window and the calendar its labels are walked on.
fn aggregate_detail(r: &AggregateRequest) -> String {
    use abt_wire::generated::abt::wire::WindowKind as W;
    let columns = match &r.second_column {
        Some(second) => format!("{},{}", r.column, second),
        None => r.column.clone(),
    };
    let window = match r.window {
        W::Rows => format!("rows:{}", r.n),
        W::PriorRows => format!("prior_rows:{}", r.n),
        W::Span | W::PriorSpan => {
            let d = r.span.as_deref().map(|d| format!("{}m{}d{}ns", d.months, d.days, d.nanos)).unwrap_or_default();
            format!("{}:{}", if r.window == W::Span { "span" } else { "prior_span" }, d)
        }
        W::Bucket => format!("bucket:{}", r.bucket.as_deref().unwrap_or("")),
    };
    format!("{}({})/{}@{}", r.function, columns, window, r.calendar.as_deref().unwrap_or("-")).replace(' ', "")
}

fn batch_rows(batches: &[RecordBatch]) -> u64 {
    batches.iter().map(|b| b.num_rows() as u64).sum()
}

/// Under `ABT_TIMING_RELS`, the calls a stage of a run made on the data
/// layer since `mark` (the client's `calls_made` when the stage began), on
/// standard error: one line each, `data <call> <relation> <detail>
/// rows=<n> secs=<s>`, then the stage's total. The stage's own seconds less
/// that total are the kernel's.
pub fn print_calls(client: &DataClient, mark: u64, stage: &str) {
    if std::env::var_os("ABT_TIMING_RELS").is_none() {
        return;
    }
    // A stage's calls are its thread's: the preconditions run beside the
    // pushed aggregates (ERRATA E-168).
    let here = std::thread::current().id();
    let calls: Vec<DataCall> = client.calls_since(mark).into_iter().filter(|c| c.thread == here).collect();
    for c in &calls {
        eprintln!("{}", c.line());
    }
    eprintln!(
        "data total {} calls={} rows={} secs={:.3}",
        stage,
        calls.len(),
        calls.iter().map(|c| c.rows).sum::<u64>(),
        calls.iter().map(|c| c.secs).sum::<f64>()
    );
}

/// One barrier of a stream's index: its calendar, label, instant and seq.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexRow {
    pub calendar: String,
    pub label: i64,
    pub at: i64,
    pub seq: u64,
}

/// A subscription being read.
pub struct Subscription {
    reply: Reply,
    pub stream: String,
}

impl Subscription {
    pub fn next_batch(&mut self) -> Result<Option<RecordBatch>, RunError> {
        self.reply.next_batch().map_err(wire)
    }
}

impl DataClient {
    pub fn connect(conn: Connection) -> Result<DataClient, RunError> {
        Ok(DataClient {
            client: Client::connect(conn, Layer::Kernel, "abt-kernel").map_err(wire)?,
            connector: None,
            calls: Mutex::new(CallLog::default()),
        })
    }

    /// One call on the service, noted in the log with the seconds it took
    /// and the rows `rows` counts in its answer (none when it failed).
    fn timed<T>(&self, call: &'static str, relation: &str, detail: String, rows: impl Fn(&T) -> u64, f: impl FnOnce() -> Result<T, RunError>) -> Result<T, RunError> {
        let started = std::time::Instant::now();
        let out = f();
        let entry = DataCall {
            call,
            relation: if relation.is_empty() { "-".to_string() } else { relation.to_string() },
            // One word, whatever a label holds: a line of the log is read by its fields.
            detail: if detail.is_empty() { "-".to_string() } else { detail.replace(char::is_whitespace, "_") },
            rows: out.as_ref().map(&rows).unwrap_or(0),
            secs: started.elapsed().as_secs_f64(),
            thread: std::thread::current().id(),
        };
        let mut log = self.calls.lock().unwrap_or_else(|p| p.into_inner());
        if log.kept.len() >= CALLS_KEPT {
            log.kept.pop_front();
        }
        log.kept.push_back(entry);
        log.made += 1;
        out
    }

    /// The calls made on the service so far: a mark for `calls_since`.
    pub fn calls_made(&self) -> u64 {
        self.calls.lock().unwrap_or_else(|p| p.into_inner()).made
    }

    /// The calls the log keeps, oldest first.
    pub fn calls(&self) -> Vec<DataCall> {
        self.calls.lock().unwrap_or_else(|p| p.into_inner()).kept.iter().cloned().collect()
    }

    /// The calls made after the first `mark` (`calls_made` at an earlier
    /// moment) that the log still keeps, oldest first.
    pub fn calls_since(&self, mark: u64) -> Vec<DataCall> {
        let log = self.calls.lock().unwrap_or_else(|p| p.into_inner());
        let after = log.made.saturating_sub(mark).min(log.kept.len() as u64) as usize;
        log.kept.iter().skip(log.kept.len() - after).cloned().collect()
    }

    /// A client over a connection `connector` opens, which can open more.
    pub fn connect_with(connector: Connector) -> Result<DataClient, RunError> {
        let mut c = DataClient::connect(connector().map_err(RunError::Config)?)?;
        c.connector = Some(connector);
        Ok(c)
    }

    /// Another connection to the service this client reads, when it knows
    /// how to open one.
    pub fn reconnect(&self) -> Option<Result<Connection, String>> {
        self.connector.as_ref().map(|c| c())
    }

    pub fn request(&self, m: Message) -> Result<Message, RunError> {
        self.client.request(m).map_err(wire)
    }

    pub fn table(&self, m: Message) -> Result<Vec<RecordBatch>, RunError> {
        self.client.request_table(m).map(|(_, b)| b).map_err(wire)
    }

    pub fn schemas(&self, class: Option<&str>) -> Result<Vec<RelationSchema>, RunError> {
        self.timed(
            "schemas",
            "",
            class.unwrap_or_default().to_string(),
            |s: &Vec<RelationSchema>| s.len() as u64,
            || match self.request(Message::SchemaRequest(Box::new(SchemaRequest {
                class: class.map(str::to_string),
                relation: None,
            })))? {
                Message::SchemaResponse(r) => Ok(r.schemas.unwrap_or_default()),
                _ => Err(RunError::Config("the data service answered a schema request with another message".into())),
            },
        )
    }

    /// The binding of a demand (D-7.2), with the plan's steps (the version
    /// each need's relations are bound at, its span and its attributes)
    /// and the resolver's notes (what it bought, what it could not cover).
    pub fn resolve(&self, demand: Demand) -> Result<(Binding, Vec<PlanStep>, Vec<String>), RunError> {
        let detail = format!("needs={}", demand.needs.as_ref().map_or(0, |n| n.len()));
        self.timed(
            "resolve",
            "",
            detail,
            |(b, _, _): &(Binding, Vec<PlanStep>, Vec<String>)| b.pairs.as_ref().map_or(0, |p| p.len() as u64),
            || self.resolve_untimed(demand),
        )
    }

    fn resolve_untimed(&self, demand: Demand) -> Result<(Binding, Vec<PlanStep>, Vec<String>), RunError> {
        let answer = self.client.request(Message::ResolveRequest(Box::new(ResolveRequest {
            demand: Box::new(demand),
            dry_run: false,
        })));
        let answer = match answer {
            Err(WireError::Remote(e)) if matches!(e.code, abt_wire::ErrorCode::Unresolved | abt_wire::ErrorCode::OutOfBudget) => return Err(RunError::Unbound(e.message.unwrap_or_default())),
            other => other.map_err(wire)?,
        };
        match answer {
            Message::ResolveResponse(r) => {
                let steps = r.plan.and_then(|p| p.steps).unwrap_or_default();
                let binding = r.binding.map(|b| *b).ok_or_else(|| RunError::Config("the data service resolved no binding".into()))?;
                Ok((binding, steps, r.notes.unwrap_or_default()))
            }
            _ => Err(RunError::Config("the data service answered a resolve with another message".into())),
        }
    }

    /// An aggregate the data layer's pass computes (D-6) over a view: the
    /// cache key and the answer's rows.
    pub fn aggregate(&self, view: &View, request: AggregateRequest) -> Result<(String, Vec<RecordBatch>), RunError> {
        let (relation, detail) = (request.relation.clone(), aggregate_detail(&request));
        self.timed(
            "aggregate",
            &relation,
            detail,
            |(_, b): &(String, Vec<RecordBatch>)| batch_rows(b),
            || self.aggregate_untimed(view, request),
        )
    }

    /// An aggregate's answer as the cache object holding it, without its
    /// rows (protocol 1.3, `answer` false): the object a stream can name,
    /// its rows and its inexact rows (ERRATA E-156).
    pub fn aggregate_meta(&self, view: &View, request: AggregateRequest) -> Result<AggregateResponse, RunError> {
        let (relation, detail) = (request.relation.clone(), aggregate_detail(&request));
        self.timed(
            "aggregate",
            &relation,
            format!("{}_meta", detail),
            |r: &AggregateResponse| r.rows.unwrap_or(0),
            || match self.request(Message::AggregateCall(Box::new(AggregateCall {
                view: Some(Box::new(view.clone())),
                request: Box::new(request),
                answer: false,
            })))? {
                Message::AggregateResponse(r) => Ok(*r),
                _ => Err(RunError::Config("the data service answered an aggregate with another message".into())),
            },
        )
    }

    fn aggregate_untimed(&self, view: &View, request: AggregateRequest) -> Result<(String, Vec<RecordBatch>), RunError> {
        let mut reply = self
            .client
            .call(Message::AggregateCall(Box::new(AggregateCall {
                view: Some(Box::new(view.clone())),
                request: Box::new(request),
                answer: true,
            })))
            .map_err(wire)?;
        let key = match reply.message().map_err(wire)? {
            Message::AggregateResponse(r) => r.cache_key,
            _ => return Err(RunError::Config("the data service answered an aggregate with another message".into())),
        };
        let Message::TableFollows(_) = reply.message().map_err(wire)? else {
            return Err(RunError::Config("the data service sent an aggregate's key without its answer".into()));
        };
        let (_, batches) = reply.table().map_err(wire)?;
        Ok((key, batches))
    }

    pub fn query(&self, view: &View, form: QueryForm) -> Result<Vec<RecordBatch>, RunError> {
        self.ask(view, form, false)
    }

    /// A `series`, a `scan` or a `catalog` asked for the rows at which each
    /// instrument's values change (08-levels L-7.7): the data layer may
    /// leave out a row that repeats the row before it. A service that does
    /// not know the field answers every row, and the reader, which keeps
    /// the changes alone (`Roll::changes`), reads the same from both.
    pub fn query_changes(&self, view: &View, form: QueryForm) -> Result<Vec<RecordBatch>, RunError> {
        self.ask(view, form, true)
    }

    fn ask(&self, view: &View, form: QueryForm, changes: bool) -> Result<Vec<RecordBatch>, RunError> {
        let (relation, detail) = form_detail(&form);
        let detail = if changes { format!("changes:{}", detail) } else { detail };
        self.timed(
            "query",
            &relation,
            detail,
            |b: &Vec<RecordBatch>| batch_rows(b),
            || {
                self.table(Message::QueryRequest(Box::new(QueryRequest {
                    view: Some(Box::new(view.clone())),
                    form,
                    receipt_filter: None,
                    with_seq: false,
                    explain: false,
                    ticks: false,
                    changes,
                })))
            },
        )
    }

    /// Stores rows as a cache object under `key` (D-3.5); returns the version.
    pub fn put_cache(&self, key: &str, schema: RelationSchema, rows: &[RecordBatch]) -> Result<String, RunError> {
        self.put_as(schema, rows, Some(key.to_string()), false)
    }

    /// A cache object's rows, by its key (none when the data layer has no
    /// object under it, or evicted it).
    pub fn get_cache(&self, key: &str) -> Result<Option<Vec<RecordBatch>>, RunError> {
        let m = Message::GetRequest(Box::new(abt_wire::generated::abt::wire::GetRequest {
            cache_key: Some(key.to_string()),
            version: None,
            relation: None,
        }));
        self.timed(
            "get",
            "",
            "cache".to_string(),
            |b: &Option<Vec<RecordBatch>>| b.as_deref().map_or(0, batch_rows),
            || match self.client.request_table(m) {
                Ok((_, b)) => Ok(Some(b)),
                Err(WireError::Remote(e)) if e.code == abt_wire::ErrorCode::NotFound => Ok(None),
                Err(e) => Err(wire(e)),
            },
        )
    }

    /// Writes rows under the kernel's namespace (D-3.6), added to the
    /// relation's; returns the version.
    pub fn put(&self, schema: RelationSchema, rows: &[RecordBatch]) -> Result<String, RunError> {
        self.put_as(schema, rows, None, false)
    }

    /// Writes rows under the kernel's namespace as the relation's next
    /// version whole (E-56); returns the version.
    pub fn replace(&self, schema: RelationSchema, rows: &[RecordBatch]) -> Result<String, RunError> {
        self.put_as(schema, rows, None, true)
    }

    fn put_as(&self, schema: RelationSchema, rows: &[RecordBatch], cache_key: Option<String>, replace: bool) -> Result<String, RunError> {
        let detail = match (&cache_key, replace) {
            (Some(_), _) => "cache",
            (None, true) => "replace",
            (None, false) => "add",
        };
        let (relation, sent) = (schema.name.clone(), batch_rows(rows));
        self.timed("put", &relation, detail.to_string(), |_: &String| sent, || self.put_untimed(schema, rows, cache_key, replace))
    }

    fn put_untimed(&self, schema: RelationSchema, rows: &[RecordBatch], cache_key: Option<String>, replace: bool) -> Result<String, RunError> {
        let arrow_schema = rows.first().map(|b| b.schema()).ok_or_else(|| RunError::Internal("a put of no batch".into()))?;
        let relation = schema.name.clone();
        let mut reply = self
            .client
            .call_with_table(
                Message::PutRequest(Box::new(PutRequest {
                    relation,
                    schema: Box::new(schema),
                    attributes: None,
                    cache_key,
                    replace,
                })),
                &arrow_schema,
                rows,
            )
            .map_err(wire)?;
        match reply.message().map_err(wire)? {
            Message::PutResponse(p) => Ok(p.version),
            _ => Err(RunError::Config("the data service answered a put with another message".into())),
        }
    }

    pub fn subscribe(&self, spec: StreamSpec, from: u64, to: Option<u64>) -> Result<Subscription, RunError> {
        self.subscribe_paced(spec, from, to, false)
    }

    /// A subscription; `paced`, a replay sent at the data layer's clock's
    /// pace (D-5.5).
    pub fn subscribe_paced(&self, spec: StreamSpec, from: u64, to: Option<u64>, paced: bool) -> Result<Subscription, RunError> {
        let detail = format!("relations={}", spec.relations.as_ref().map_or(0, |r| r.len()));
        self.timed("subscribe", "", detail, |_: &Subscription| 0, || self.subscribe_untimed(spec, from, to, paced))
    }

    fn subscribe_untimed(&self, spec: StreamSpec, from: u64, to: Option<u64>, paced: bool) -> Result<Subscription, RunError> {
        let mut reply = self
            .client
            .call(Message::SubscribeRequest(Box::new(SubscribeRequest {
                spec: Box::new(spec),
                from_seq: from,
                paced,
                to_seq: to,
                with_index: false,
            })))
            .map_err(wire)?;
        let stream = match reply.message().map_err(wire)? {
            Message::SubscribeResponse(r) => r.stream,
            _ => return Err(RunError::Config("the data service answered a subscription with another message".into())),
        };
        match reply.message().map_err(wire)? {
            Message::TableFollows(_) => Ok(Subscription { reply, stream }),
            _ => Err(RunError::Config("a subscription's events did not follow".into())),
        }
    }

    pub fn stream_index(&self, spec: StreamSpec) -> Result<Vec<IndexRow>, RunError> {
        let detail = format!("relations={}", spec.relations.as_ref().map_or(0, |r| r.len()));
        self.timed("index", "", detail, |rows: &Vec<IndexRow>| rows.len() as u64, || self.stream_index_untimed(spec))
    }

    fn stream_index_untimed(&self, spec: StreamSpec) -> Result<Vec<IndexRow>, RunError> {
        let mut out = Vec::new();
        for b in self.table(Message::StreamIndexRequest(Box::new(StreamIndexRequest { spec: Box::new(spec) })))? {
            let cal = b.column(0).as_dictionary::<UInt32Type>();
            let names = cal.values().as_string::<i32>();
            let label = b.column(1).as_primitive::<arrow::datatypes::TimestampNanosecondType>();
            let at = b.column(2).as_primitive::<arrow::datatypes::TimestampNanosecondType>();
            let seq = b.column(3).as_primitive::<arrow::datatypes::UInt64Type>();
            for i in 0..b.num_rows() {
                out.push(IndexRow {
                    calendar: names.value(cal.keys().value(i) as usize).to_string(),
                    label: label.value(i),
                    at: at.value(i),
                    seq: seq.value(i),
                });
            }
        }
        Ok(out)
    }

    /// Every version's row count and span (the `stats` table).
    pub fn stats(&self) -> Result<Vec<RecordBatch>, RunError> {
        self.timed(
            "stats",
            "",
            String::new(),
            |b: &Vec<RecordBatch>| batch_rows(b),
            || self.table(Message::StatsRequest(Box::new(StatsRequest { relation: None }))),
        )
    }
}

/// Opens a connection to one data service.
pub type Connector = std::sync::Arc<dyn Fn() -> Result<Connection, String> + Send + Sync>;

/// How a caller holding a dataset in memory reaches a data service holding
/// it: the front registers the data layer's in-process service (E-36),
/// which a connector reaches as often as asked.
pub type Provider = dyn Fn(&Dataset, &Program) -> Result<Connector, String> + Send + Sync;

static PROVIDER: OnceLock<Box<Provider>> = OnceLock::new();

/// Registers the provider; the first registration wins.
pub fn install_provider(p: Box<Provider>) -> bool {
    PROVIDER.set(p).is_ok()
}

/// A client of a data service holding `ds`.
pub fn connect_dataset(ds: &Dataset, prog: &Program) -> Result<DataClient, RunError> {
    let p = PROVIDER
        .get()
        .ok_or_else(|| RunError::Config("no data service: the kernel reads its data through the data layer, and no in-process service is registered (abt::install, or --data SOCKET)".into()))?;
    DataClient::connect_with(p(ds, prog).map_err(RunError::Config)?)
}

/// Who serves a store directory in this process (`abt run --data DIR`):
/// the front, which links the data layer.
pub type StoreProvider = dyn Fn(&std::path::Path) -> Result<Connector, String> + Send + Sync;

static STORE_PROVIDER: OnceLock<Box<StoreProvider>> = OnceLock::new();

/// Registers the store provider; the first registration wins.
pub fn install_store_provider(p: Box<StoreProvider>) -> bool {
    STORE_PROVIDER.set(p).is_ok()
}

/// A client of a data service over the store at `dir`, in this process.
pub fn connect_store(dir: &std::path::Path) -> Result<DataClient, RunError> {
    let p = STORE_PROVIDER
        .get()
        .ok_or_else(|| RunError::Config("no data service: no in-process service over a store is registered (abt::install, or --data SOCKET)".into()))?;
    DataClient::connect_with(p(dir).map_err(RunError::Config)?)
}

/// The short name of a stored relation (`equity.close` is `close`).
fn short(stored: &str) -> &str {
    stored.rsplit_once('.').map(|(_, s)| s).unwrap_or(stored)
}

/// The column of a schema with a role.
fn column_of(s: &RelationSchema, role: Role) -> Option<&ColumnSpec> {
    s.columns.iter().find(|c| c.role == role)
}

/// What the kernel holds of the data layer before the stream (K-4.1).
#[derive(Clone, Debug)]
pub struct Bound {
    pub binding: Binding,
    pub view: View,
    pub class: String,
    /// The program's primitive relations bound, by name, with the store's
    /// name and schema.
    pub stored: BTreeMap<String, (String, RelationSchema)>,
    /// Every relation of the program's class the binding holds (what the
    /// data has, whether or not the program reads it).
    pub present: BTreeSet<String>,
    /// The instruments, a symbol for each registry id, named by their keys
    /// (a key several instruments share names the lowest id, and the others
    /// are `KEY@VENDOR` or `KEY#ID`, ERRATA E-188), and by symbol the data
    /// layer's ids.
    pub symbols: Symbols,
    pub ids: Vec<u64>,
    pub labels: Symbols,
    pub securities: Vec<Security>,
    pub contracts: BTreeMap<Sym, Contract>,
    /// The last time any bound relation holds (the bundle date).
    pub last_time: Option<i64>,
    /// The keys of the relations read at their own bars (the base calendar),
    /// the sessions by instrument, and the prints a session-offset clock is
    /// placed on.
    pub base_bars: BTreeSet<i64>,
    pub sessions: Vec<(Sym, i64, i64)>,
    pub prints: BTreeMap<Sym, BTreeSet<i64>>,
    /// What the binding's preconditions warn of (K-3.2): versions no
    /// reviewer vouched for under `allow unreviewed`, a span that starts
    /// after the need's `from`.
    pub warnings: Vec<RunWarning>,
    /// Each underlying's chain snapshots (D-2.4 `chain_index`): the
    /// contracts known at each instant, with the instant each row was
    /// received.
    pub chains: BTreeMap<Sym, BTreeMap<i64, Vec<(Sym, i64)>>>,
    /// Each futures root's contracts (D-2.4 `continuous`): from each bar
    /// on, the contract its series holds and the series' additive
    /// adjustment, with the bar's receipt.
    pub rolls: BTreeMap<Sym, Vec<Roll>>,
    /// Each futures root's point value by day (the class's `point_value`,
    /// currency per point per contract): `(t, r, value)` in the order of
    /// `t`, read for the simulator whether or not the program's rules read
    /// the relation (ERRATA E-240).
    pub point_values: BTreeMap<Sym, Vec<(i64, i64, f64)>>,
    /// Under `greeks data`, the binding's `greeks` rows by contract: `(t,
    /// r, [iv, delta, gamma, theta, vega, rho])`, admitted at a barrier by
    /// their receipt as the stream admits its rows (ERRATA E-71).
    pub greeks: BTreeMap<Sym, Vec<(i64, i64, [f64; 6])>>,
    /// The data layer's ids of the instruments the program names, each
    /// futures root with its contracts (E-99); `None` when it names none.
    pub scope: Option<Vec<u64>>,
}

/// A bar of a futures root's continuous series and the contract it holds.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Roll {
    pub t: i64,
    pub r: i64,
    pub contract: Sym,
    pub adjustment: f64,
}

impl Roll {
    /// The entry of a root's table (sorted by bar) that holds at `t` as the
    /// barrier `now` has received it: of the entries at or before `t`, the
    /// last received. A search, not a scan, over a minute store's table.
    pub fn at(rolls: &[Roll], t: i64, now: i64) -> Option<(usize, &Roll)> {
        let end = rolls.partition_point(|r| r.t <= t);
        rolls[..end].iter().enumerate().rev().find(|(_, r)| r.r <= now)
    }

    /// A root's table (sorted by bar) kept at its changes (08-levels
    /// L-7.7): an entry is left out when the entry before it has its
    /// contract and its adjustment (the same bits), was received no later
    /// and is of an earlier bar. `at` then finds, at every bar and every
    /// barrier, an entry of the same contract and adjustment as in the
    /// whole table, at the bar itself only where the whole table's is, and
    /// before it an entry of the values of the one before in the whole
    /// (Theorem L-7.7): the simulator's rolls and the `contract` relation
    /// are those of the whole table. The three conditions are each needed:
    /// an entry received before its predecessor holds at a barrier the
    /// predecessor does not, and an entry at its predecessor's bar is the
    /// one a run's first barrier measures a roll against.
    pub fn changes(rolls: &mut Vec<Roll>) {
        let mut before: Option<Roll> = None;
        rolls.retain(|x| {
            let repeats = before
                .as_ref()
                .is_some_and(|b| b.contract == x.contract && b.adjustment.to_bits() == x.adjustment.to_bits() && x.r >= b.r && x.t > b.t);
            before = Some(x.clone());
            !repeats
        });
    }
}

impl Bound {
    /// The security carrying `ticker` at `as_of` (the ticker is the key when
    /// the data has no security table).
    pub fn has_relation(&self, name: &str) -> bool {
        self.present.contains(name)
    }

    pub fn bundle_date(&self) -> Option<i64> {
        self.last_time
    }

    pub fn resolve_ticker(&self, ticker: &str, as_of: Option<i64>) -> Result<Sym, String> {
        let at = as_of.or(self.last_time).unwrap_or(0);
        super::resolve_ticker(&self.securities, ticker, at)
    }
}

/// One row of a bound stored relation read back through the data layer:
/// its instrument, its time, and its value columns after the time in the
/// schema's order, the numeric ones (a count as a number), the times and
/// the labels.
#[derive(Clone, Debug)]
pub struct ScanRow {
    pub sym: Option<Sym>,
    pub t: i64,
    pub nums: Vec<Option<f64>>,
    pub times: Vec<Option<i64>>,
    pub labels: Vec<Option<String>>,
}

/// How many of a relation's value columns after its time a column scan
/// reads, by `ScanRow`'s numbering: the first `nums` numeric ones (a count
/// as a number) and the first `times` times.
#[derive(Clone, Copy, Debug, Default)]
pub struct ScanWant {
    pub nums: usize,
    pub times: usize,
}

/// What a column scan hands over per row: its instrument, its time, and
/// the numbers and times asked for (fewer when the relation has fewer).
pub type ScanVisitor<'a> = dyn FnMut(Option<Sym>, i64, &[Option<f64>], &[Option<i64>]) + 'a;

/// A numeric value column of an answer, as it is stored.
enum Numbers<'a> {
    Num(&'a Float64Array),
    Count(&'a Int64Array),
}

impl Bound {
    /// A scan's predicate with the binding's scope: a scoped binding's
    /// rows are its instruments' (E-120).
    fn scoped(&self, schema: &RelationSchema, predicate: Option<abt_wire::generated::abt::wire::Predicate>) -> Option<abt_wire::generated::abt::wire::Predicate> {
        match (predicate, self.scope.as_ref().and_then(|ids| entity_in(schema, ids))) {
            (Some(mut p), Some(s)) => {
                let mut all = p.all.take().unwrap_or_default();
                all.extend(s.all.unwrap_or_default());
                p.all = Some(all);
                Some(p)
            }
            (p, s) => p.or(s),
        }
    }

    /// `scan` read as columns (E-139): the same rows in the same order,
    /// each handed to `each` instead of made a `ScanRow`. The query names
    /// the instrument, the time and the value columns `want` counts, so the
    /// data layer reads and sends those alone, and a row costs no
    /// allocation here. A check over a relation of fifteen million rows
    /// made that many `ScanRow`s, three vectors each, to read two columns.
    pub fn scan_columns(&self, client: &DataClient, relation: &str, predicate: Option<abt_wire::generated::abt::wire::Predicate>, want: ScanWant, each: &mut ScanVisitor<'_>) -> Result<(), RunError> {
        let Some((stored_rel, schema)) = self.stored.get(relation) else { return Ok(()) };
        let by_id: super::hash::FxHashMap<u64, Sym> = self.ids.iter().enumerate().map(|(s, &id)| (id, s as Sym)).collect();
        let entity = column_of(schema, Role::Entity).map(|c| c.name.clone());
        let time = column_of(schema, Role::EventTime).map(|c| c.name.clone()).unwrap_or_default();
        let values = || schema.columns.iter().filter(|c| c.role == Role::Value);
        let nums: Vec<&ColumnSpec> = values().filter(|c| matches!(c.ty, ColumnType::Num | ColumnType::Count)).take(want.nums).collect();
        let tcols: Vec<&ColumnSpec> = values().filter(|c| c.ty == ColumnType::Time).take(want.times).collect();
        let columns: Vec<String> = entity.iter().chain([&time]).chain(nums.iter().chain(&tcols).map(|c| &c.name)).cloned().collect();
        let batches = client.query(
            &self.view,
            QueryForm::Scan(Box::new(Scan {
                relation: stored_rel.clone(),
                t0: i64::MIN,
                t1: i64::MAX,
                predicate: self.scoped(schema, predicate).map(Box::new),
                columns: Some(columns),
            })),
        )?;
        let mut num_row: Vec<Option<f64>> = vec![None; nums.len()];
        let mut time_row: Vec<Option<i64>> = vec![None; tcols.len()];
        for b in &batches {
            let ts = col(b, &time)?.as_primitive::<arrow::datatypes::TimestampNanosecondType>();
            let ids = entity.as_ref().and_then(|e| b.column_by_name(e)).and_then(|c| c.as_primitive_opt::<arrow::datatypes::UInt64Type>());
            let mut num_cols: Vec<Numbers<'_>> = Vec::with_capacity(nums.len());
            for c in &nums {
                let a = col(b, &c.name)?;
                num_cols.push(match c.ty {
                    ColumnType::Count => Numbers::Count(a.as_primitive::<arrow::datatypes::Int64Type>()),
                    _ => Numbers::Num(a.as_primitive::<arrow::datatypes::Float64Type>()),
                });
            }
            let mut time_cols = Vec::with_capacity(tcols.len());
            for c in &tcols {
                time_cols.push(col(b, &c.name)?.as_primitive::<arrow::datatypes::TimestampNanosecondType>());
            }
            for i in 0..ts.len() {
                if ts.is_null(i) {
                    continue;
                }
                for (x, c) in num_row.iter_mut().zip(&num_cols) {
                    *x = match c {
                        Numbers::Num(a) => (!a.is_null(i)).then(|| a.value(i)),
                        Numbers::Count(a) => (!a.is_null(i)).then(|| a.value(i) as f64),
                    };
                }
                for (x, a) in time_row.iter_mut().zip(&time_cols) {
                    *x = (!a.is_null(i)).then(|| a.value(i));
                }
                each(ids.and_then(|c| by_id.get(&c.value(i)).copied()), ts.value(i), &num_row, &time_row);
            }
        }
        Ok(())
    }

    /// The rows of a program relation as the binding holds it (a `scan`,
    /// filtered by `predicate` when one is given); none when the relation
    /// is not bound.
    pub fn scan(&self, client: &DataClient, relation: &str, predicate: Option<abt_wire::generated::abt::wire::Predicate>) -> Result<Vec<ScanRow>, RunError> {
        let Some((stored_rel, schema)) = self.stored.get(relation) else { return Ok(Vec::new()) };
        let by_id: HashMap<u64, Sym> = self.ids.iter().enumerate().map(|(s, &id)| (id, s as Sym)).collect();
        let entity = column_of(schema, Role::Entity).map(|c| c.name.clone());
        let time = column_of(schema, Role::EventTime).map(|c| c.name.clone()).unwrap_or_default();
        let values: Vec<&ColumnSpec> = schema.columns.iter().filter(|c| c.role == Role::Value).collect();
        let predicate = self.scoped(schema, predicate);
        let batches = client.query(
            &self.view,
            QueryForm::Scan(Box::new(Scan {
                relation: stored_rel.clone(),
                t0: i64::MIN,
                t1: i64::MAX,
                predicate: predicate.map(Box::new),
                columns: None,
            })),
        )?;
        let mut out = Vec::new();
        for b in batches {
            let ts = times(col(&b, &time)?);
            let ids = entity
                .as_ref()
                .and_then(|e| b.column_by_name(e))
                .and_then(|c| c.as_primitive_opt::<arrow::datatypes::UInt64Type>().cloned());
            let mut nums: Vec<Vec<Option<f64>>> = Vec::new();
            let mut tcols: Vec<Vec<Option<i64>>> = Vec::new();
            let mut lcols: Vec<Vec<Option<String>>> = Vec::new();
            for c in &values {
                let a = col(&b, &c.name)?;
                match c.ty {
                    ColumnType::Num => {
                        let x = a.as_primitive::<arrow::datatypes::Float64Type>();
                        nums.push((0..x.len()).map(|i| (!x.is_null(i)).then(|| x.value(i))).collect());
                    }
                    ColumnType::Count => {
                        let x = a.as_primitive::<arrow::datatypes::Int64Type>();
                        nums.push((0..x.len()).map(|i| (!x.is_null(i)).then(|| x.value(i) as f64)).collect());
                    }
                    ColumnType::Time => tcols.push(times(a)),
                    ColumnType::Label => lcols.push(strings(a)?),
                    _ => {}
                }
            }
            for (i, t) in ts.into_iter().enumerate() {
                let Some(t) = t else { continue };
                out.push(ScanRow {
                    sym: ids.as_ref().and_then(|c| by_id.get(&c.value(i)).copied()),
                    t,
                    nums: nums.iter().map(|c| c[i]).collect(),
                    times: tcols.iter().map(|c| c[i]).collect(),
                    labels: lcols.iter().map(|c| c[i].clone()).collect(),
                });
            }
        }
        Ok(out)
    }
}

/// A column of a batch as the strings it holds (a dictionary decoded).
fn strings(c: &ArrayRef) -> Result<Vec<Option<String>>, RunError> {
    let s = arrow::compute::cast(c, &DataType::Utf8).map_err(|e| RunError::Internal(e.to_string()))?;
    let s = s.as_string::<i32>();
    Ok((0..s.len()).map(|i| (!s.is_null(i)).then(|| s.value(i).to_string())).collect())
}

fn times(c: &ArrayRef) -> Vec<Option<i64>> {
    let t = c.as_primitive::<arrow::datatypes::TimestampNanosecondType>();
    (0..t.len()).map(|i| (!t.is_null(i)).then(|| t.value(i))).collect()
}

fn col<'b>(b: &'b RecordBatch, name: &str) -> Result<&'b ArrayRef, RunError> {
    b.column_by_name(name).ok_or_else(|| RunError::Internal(format!("the data service's answer has no column `{}`", name)))
}

/// The names of a binding's instruments, the registry ids `instruments`,
/// in their order, one each (ERRATA E-188). An instrument is named by its
/// key, the first `vendor_id` row's (its id without one), as before. Two
/// sources' keys can be one string (a Norgate asset and a Databento
/// contract both `127575`): such a key names the instrument registered
/// first (the lowest id: an instrument keeps its name when another source
/// is added), and each other one is named `KEY@VENDOR`, or `KEY#ID` when
/// it has no vendor or that name is another instrument's key or name, with
/// a `#` more until it is neither. `keys` holds each id's key and its
/// vendor as an index of `vendors`; an instrument that owns its key
/// borrows it as its name, so a registry of no shared key is not copied.
fn instrument_names<'k>(instruments: &[u64], keys: &'k BTreeMap<u64, (String, u32)>, vendors: &[String]) -> Vec<Cow<'k, str>> {
    let key_of = |id: u64| -> Cow<'k, str> {
        match keys.get(&id) {
            Some((k, _)) => Cow::Borrowed(k.as_str()),
            None => Cow::Owned(id.to_string()),
        }
    };
    // The instrument each key names: the one registered first.
    let mut owner: HashMap<Cow<'k, str>, u64> = HashMap::with_capacity(instruments.len());
    for &id in instruments {
        owner.entry(key_of(id)).and_modify(|o| *o = (*o).min(id)).or_insert(id);
    }
    // The names made for the others, each free of every key and of the
    // names made before it.
    let mut made: HashSet<String> = HashSet::new();
    let mut names = Vec::with_capacity(instruments.len());
    for &id in instruments {
        let key = key_of(id);
        if owner[key.as_ref()] == id {
            names.push(key);
            continue;
        }
        let free = |n: &str| !owner.contains_key(n) && !made.contains(n);
        let vendor = keys.get(&id).map(|(_, v)| vendors[*v as usize].as_str()).unwrap_or("");
        let mut name = format!("{}@{}", key, vendor);
        if vendor.is_empty() || !free(&name) {
            name = format!("{}#{}", key, id);
            while !free(&name) {
                name.push('#');
            }
        }
        made.insert(name.clone());
        names.push(Cow::Owned(name));
    }
    names
}

/// The Bind stage: the binding of the program's demand and what the kernel
/// reads before the stream.
pub fn bind(prog: &Program, client: &DataClient) -> Result<Bound, RunError> {
    bind_at(prog, client, &point_of(prog, &[]), None)
}

/// The parameter point of a run (D-7.5): every parameter of the program at
/// its value, the run's override or the declared default, as its literal's
/// text, by name (`unit::name` for a library's), in name order.
pub fn point_of(prog: &Program, overrides: &[(String, crate::Lit)]) -> Vec<ParamValue> {
    let mut out = Vec::new();
    for (unit, ps) in &prog.params {
        for (name, p) in ps {
            let key = if *unit == prog.strategy { name.clone() } else { format!("{}::{}", unit, name) };
            let value = overrides.iter().rev().find(|(n, _)| *n == key).map(|(_, l)| l).unwrap_or(&p.value);
            out.push(ParamValue { name: key, value: value.to_string() });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// `bind` at a parameter point: the binding carries it (D-7.5), so two
/// points are two bindings.
/// `source` names the versions bound first where it holds the relation
/// (a live run's session, a replay's recording: A-D56).
pub fn bind_at(prog: &Program, client: &DataClient, point: &[ParamValue], source: Option<&str>) -> Result<Bound, RunError> {
    let mark = client.calls_made();
    let all = client.schemas(None)?;
    let by_name: BTreeMap<String, RelationSchema> = all.iter().map(|s| (s.name.clone(), s.clone())).collect();
    // The store's name of a relation: the program's class's, else the one
    // class that has it (the series class's `value`).
    let stored_name = |name: &str| -> Option<String> {
        let own = format!("{}.{}", prog.class, name);
        if by_name.contains_key(&own) {
            return Some(own);
        }
        if let Some(b) = borrowed(&prog.class, name).filter(|b| by_name.contains_key(b)) {
            return Some(b);
        }
        let mut others = by_name
            .keys()
            .filter(|n| short(n) == name && n.contains('.') && !n.starts_with("kernel.") && !n.starts_with("query.") && !n.starts_with("cache."));
        let first = others.next().cloned();
        first.filter(|_| others.next().is_none())
    };
    let primitives: Vec<&str> = prog.relations.iter().filter(|(_, s)| matches!(s.kind, Kind::Primitive { .. })).map(|(n, _)| n.as_str()).collect();
    let mut demand = demand_of(prog, &stored_name, source);
    demand.point = Some(point.to_vec());
    let (binding, steps, notes) = client.resolve(demand)?;
    let mut warnings = binding_warnings(prog, &steps);
    // What the resolver bought, or could not cover, is stated with the run.
    warnings.extend(notes.into_iter().map(|message| RunWarning { bias: "binding".into(), message }));
    let view = View {
        versions: None,
        binding: binding.id.clone(),
        as_of_seq: None,
    };
    let pairs: BTreeMap<String, String> = binding.pairs.clone().unwrap_or_default().into_iter().map(|p| (p.relation, p.version)).collect();
    // What the data holds of the class, bound or not: the relations whose
    // current version has rows (a run warns of actions it holds and does
    // not load).
    let mut present: BTreeSet<String> = BTreeSet::new();
    // The store's versions, asked once: what the class holds here, and the
    // bound versions' last times below. The binding only reads in between.
    let versions = client.stats()?;
    for b in &versions {
        let rel = strings(col(b, "relation")?)?;
        let current = col(b, "current")?.as_boolean().clone();
        let rows = col(b, "rows")?.as_primitive::<arrow::datatypes::UInt64Type>().clone();
        for (i, r) in rel.iter().enumerate() {
            if let Some(r) = r {
                if current.value(i) && rows.value(i) > 0 && r.starts_with(&format!("{}.", prog.class)) {
                    present.insert(short(r).to_string());
                }
            }
        }
    }
    let mut stored = BTreeMap::new();
    for p in &primitives {
        if let Some(n) = stored_name(p) {
            if pairs.contains_key(&n) {
                stored.insert(p.to_string(), (n.clone(), by_name[&n].clone()));
            }
        }
    }
    // Instruments: their keys (vendor_id) with the vendor naming each (an
    // index of the few `vendors`), class and contract terms.
    let mut keys: BTreeMap<u64, (String, u32)> = BTreeMap::new();
    let mut vendors: Vec<String> = Vec::new();
    if pairs.contains_key("vendor_id") {
        for b in client.query(
            &view,
            QueryForm::Catalog(Box::new(Catalog {
                relation: "vendor_id".into(),
                predicate: None,
            })),
        )? {
            let ids = col(&b, "id")?.as_primitive::<arrow::datatypes::UInt64Type>().clone();
            let k = strings(col(&b, "key")?)?;
            let vendor = match b.column_by_name("vendor") {
                Some(c) => strings(c)?,
                None => vec![None; b.num_rows()],
            };
            for i in 0..b.num_rows() {
                if let Some(k) = &k[i] {
                    keys.entry(ids.value(i)).or_insert_with(|| {
                        let v = vendor[i].as_deref().unwrap_or("");
                        let at = vendors.iter().position(|x| x == v).unwrap_or_else(|| {
                            vendors.push(v.to_string());
                            vendors.len() - 1
                        });
                        (k.clone(), at as u32)
                    });
                }
            }
        }
    }
    let mut symbols = Symbols::new();
    let mut ids: Vec<u64> = Vec::new();
    let mut by_id: HashMap<u64, Sym> = HashMap::new();
    let mut contracts = BTreeMap::new();
    let mut class_of: HashMap<Sym, String> = HashMap::new();
    if pairs.contains_key("instrument") {
        // The registry's instruments, each id once, in the catalog's order,
        // with their class and declared terms.
        let mut registered: Vec<(u64, String, Option<Contract>)> = Vec::new();
        let mut seen: BTreeSet<u64> = BTreeSet::new();
        for b in client.query(
            &view,
            QueryForm::Catalog(Box::new(Catalog {
                relation: "instrument".into(),
                predicate: None,
            })),
        )? {
            let id_col = col(&b, "id")?.as_primitive::<arrow::datatypes::UInt64Type>().clone();
            let class = strings(col(&b, "class")?)?;
            let mult = col(&b, "multiplier")?.as_primitive::<arrow::datatypes::Float64Type>().clone();
            let comm = col(&b, "commission_per_contract")?.as_primitive::<arrow::datatypes::Float64Type>().clone();
            for (i, class) in class.into_iter().enumerate() {
                let id = id_col.value(i);
                if !seen.insert(id) {
                    continue;
                }
                let terms = (!mult.is_null(i)).then(|| Contract {
                    multiplier: mult.value(i),
                    future: class.as_deref() == Some("future"),
                    commission_per_contract: (!comm.is_null(i)).then(|| comm.value(i)),
                    ..Contract::default()
                });
                registered.push((id, class.unwrap_or_default(), terms));
            }
        }
        // An instrument is its registry id (Definition D-2.3), a symbol of
        // its own, named by its key (ERRATA E-188).
        let names = instrument_names(&registered.iter().map(|r| r.0).collect::<Vec<_>>(), &keys, &vendors);
        for ((id, class, terms), name) in registered.into_iter().zip(names) {
            let sym = symbols.intern(&name);
            by_id.insert(id, sym);
            if ids.len() <= sym as usize {
                ids.resize(sym as usize + 1, 0);
            }
            ids[sym as usize] = id;
            class_of.insert(sym, class);
            if let Some(c) = terms {
                contracts.insert(sym, c);
            }
        }
    }
    // The security table, as ticker spans.
    let mut securities = Vec::new();
    if pairs.contains_key("ticker") {
        for b in client.query(
            &view,
            QueryForm::Catalog(Box::new(Catalog {
                relation: "ticker".into(),
                predicate: None,
            })),
        )? {
            let id_col = col(&b, "id")?.as_primitive::<arrow::datatypes::UInt64Type>().clone();
            let from = times(col(&b, "t")?);
            let to = times(col(&b, "to")?);
            let sym = strings(col(&b, "symbol")?)?;
            for i in 0..b.num_rows() {
                let Some(&s) = by_id.get(&id_col.value(i)) else { continue };
                securities.push(Security {
                    id: s,
                    ticker: sym[i].clone().unwrap_or_default(),
                    from: from[i].unwrap_or(i64::MIN),
                    to: to[i],
                });
            }
        }
        securities.sort_by_key(|s| (s.id, s.from));
    }
    // The labels the bound relations hold.
    let mut labels = Symbols::new();
    for (stored_rel, version) in &pairs {
        let Some(s) = by_name.get(stored_rel) else { continue };
        if !(stored_rel.starts_with(&format!("{}.", prog.class)) || stored.values().any(|(n, _)| n == stored_rel)) {
            continue;
        }
        let _ = version;
        for c in s.columns.iter().filter(|c| c.ty == ColumnType::Label) {
            let form = QueryForm::Distinct(Box::new(Distinct {
                relation: stored_rel.clone(),
                column: c.name.clone(),
                t0: i64::MIN,
                t1: i64::MAX,
            }));
            for b in client.query(&view, form)? {
                for l in strings(b.column(0))?.into_iter().flatten() {
                    labels.intern(&l);
                }
            }
        }
    }
    // The bundle date: the last time of any bound relation of the data.
    let bound_versions: BTreeSet<&String> = pairs.iter().filter(|(r, _)| !matches!(r.as_str(), "instrument" | "vendor_id" | "ticker")).map(|(_, v)| v).collect();
    let mut last_time: Option<i64> = None;
    for b in &versions {
        let v = strings(col(b, "version")?)?;
        let to = times(col(b, "to")?);
        for i in 0..b.num_rows() {
            if v[i].as_ref().is_some_and(|v| bound_versions.contains(v)) {
                if let Some(t) = to[i] {
                    last_time = Some(last_time.map_or(t, |l: i64| l.max(t)));
                }
            }
        }
    }
    // The calendars' sources.
    let entity_sym = |b: &RecordBatch, name: &str, i: usize| -> Option<Sym> {
        b.column_by_name(name)
            .and_then(|c| c.as_primitive_opt::<arrow::datatypes::UInt64Type>())
            .and_then(|c| by_id.get(&c.value(i)).copied())
    };
    // The instruments the program names (E-99), resolved within its class
    // (a futures root and a stock may share a ticker): the binding's
    // per-instrument reads below cover them only, and so does the stream.
    let named: Option<Vec<u64>> = named_instruments(prog).map(|names| {
        let at = last_time.unwrap_or(0);
        let mut out = BTreeSet::new();
        for n in names {
            let live = |s: &&Security| s.ticker == n && s.from <= at && s.to.is_none_or(|to| at < to);
            let sym = securities
                .iter()
                .filter(live)
                .find(|s| class_of.get(&s.id).is_some_and(|c| *c == prog.class))
                .or_else(|| securities.iter().find(live))
                .map(|s| s.id)
                .or_else(|| symbols.get(n));
            if let Some(&id) = sym.and_then(|s| ids.get(s as usize)) {
                out.insert(id);
            }
        }
        out.into_iter().collect()
    });
    // A universe its lists gate (E-120): the instruments those lists ever
    // held, with those the program names by ticker, are every instrument it
    // can hold; the binding reads and streams them alone. Read whole, a
    // store of every US equity took the data service past 16 GB at one
    // run's binding.
    let named: Option<Vec<u64>> = match (named, universe_lists(prog), stored.get("member")) {
        (Some(n), _, _) => Some(n),
        (None, Some(lists), Some((member_rel, member_schema))) => {
            let mut out: BTreeSet<u64> = list_members(client, &view, member_rel, member_schema, &lists)?;
            let at = last_time.unwrap_or(0);
            let mut tickers: BTreeSet<String> = BTreeSet::new();
            for rule in &prog.rules {
                super::for_each_lit(rule, &mut |l| {
                    if let Lit::Entity(t) = l {
                        tickers.insert(t.clone());
                    }
                });
            }
            for unit in prog.params.values() {
                for p in unit.values() {
                    if let Lit::Entity(t) | Lit::Str(t) = &p.value {
                        if p.ty.is_entity() || matches!(p.value, Lit::Entity(_)) {
                            tickers.insert(t.clone());
                        }
                    }
                }
            }
            for n in &tickers {
                let live = |s: &&Security| &s.ticker == n && s.from <= at && s.to.is_none_or(|to| at < to);
                if let Some(&id) = securities.iter().find(live).map(|s| s.id).or_else(|| symbols.get(n)).and_then(|s| ids.get(s as usize)) {
                    out.insert(id);
                }
            }
            Some(out.into_iter().collect())
        }
        (None, _, _) => None,
    };
    // A relation's rows: every instrument's, or the named ones' (one series
    // each, which a hot version reads from their blocks only).
    // Asked for its changes (L-7.7), a row that repeats the one before it
    // may be left out.
    let rows_as = |stored_rel: &str, changes: bool| -> Result<Vec<RecordBatch>, RunError> {
        let ask = |form: QueryForm| if changes { client.query_changes(&view, form) } else { client.query(&view, form) };
        match &named {
            None => ask(QueryForm::Scan(Box::new(Scan {
                relation: stored_rel.to_string(),
                t0: i64::MIN,
                t1: i64::MAX,
                predicate: None,
                columns: None,
            }))),
            // Many instruments (a list's members): one scan, its entity
            // predicate the store's identity filter (E-120).
            Some(ids) if ids.len() > NAMED_SERIES => ask(QueryForm::Scan(Box::new(Scan {
                relation: stored_rel.to_string(),
                t0: i64::MIN,
                t1: i64::MAX,
                predicate: by_name.get(stored_rel).and_then(|s| entity_in(s, ids)).map(Box::new),
                columns: None,
            }))),
            Some(ids) => {
                let mut out = Vec::new();
                for &id in ids {
                    out.extend(ask(QueryForm::Series(Box::new(Series {
                        relation: stored_rel.to_string(),
                        identity: Some(Box::new(Identity {
                            values: vec![Constant {
                                kind: ConstantKind::Entity,
                                num: 0.0,
                                int: id as i64,
                                text: None,
                            }],
                        })),
                        t0: i64::MIN,
                        t1: i64::MAX,
                    })))?);
                }
                Ok(out)
            }
        }
    };
    let rows_of = |stored_rel: &str| -> Result<Vec<RecordBatch>, RunError> { rows_as(stored_rel, false) };
    // The base calendar's labels: the event times of the relations read at
    // their own bars. Only the times are asked: of a few named instruments
    // as a scan of their rows that names the time column, which the data
    // layer answers from that column and the key's without reading a bar's
    // value (08-levels, L-7.5); of any others as the relation's distinct
    // times. The labels of one relation are mostly another's, so each
    // answer is sorted and made a set as it comes, and the sets merged.
    // The relations are asked together, each on a thread as the pushed
    // aggregates are (E-168): the answers are put together in the order of
    // the relations' names, whatever order they came in (E-231). Where the
    // clock is at an offset in the session, the answer for `close` names
    // the instrument too and is the clock's prints, the bars each
    // instrument printed at, which were a second read of `close` whole.
    let base_asks: Vec<(&String, &String, &RelationSchema)> = stored
        .iter()
        .filter(|(name, _)| {
            let sig = &prog.relations[*name];
            sig.cal == Cal::Base && sig.native.is_none()
        })
        .map(|(name, (stored_rel, s))| (name, stored_rel, s))
        .collect();
    type BaseTimes = (Vec<i64>, Option<Vec<(Sym, i64)>>);
    let ask_times = |name: &str, stored_rel: &str, s: &RelationSchema| -> Result<BaseTimes, RunError> {
        let t = column_of(s, Role::EventTime).map(|c| c.name.clone()).unwrap_or_default();
        let e = column_of(s, Role::Entity).map(|c| c.name.clone()).unwrap_or_default();
        let mut out: Vec<i64> = Vec::new();
        let mut printed: Option<Vec<(Sym, i64)>> = (prog.clock.offset.is_some() && name == "close").then(Vec::new);
        if let Some(ids) = named.as_ref().filter(|n| n.len() <= NAMED_SERIES) {
            let batches = match entity_in(s, ids) {
                Some(p) => client.query(
                    &view,
                    QueryForm::Scan(Box::new(Scan {
                        relation: stored_rel.to_string(),
                        t0: i64::MIN,
                        t1: i64::MAX,
                        predicate: Some(Box::new(p)),
                        columns: Some(if printed.is_some() { vec![e.clone(), t.clone()] } else { vec![t.clone()] }),
                    })),
                )?,
                None => rows_of(stored_rel)?,
            };
            for b in batches {
                let ts = times(col(&b, &t)?);
                if let Some(printed) = printed.as_mut() {
                    for (i, x) in ts.iter().enumerate() {
                        if let (Some(sym), Some(x)) = (entity_sym(&b, &e, i), *x) {
                            printed.push((sym, x));
                        }
                    }
                }
                out.extend(ts.into_iter().flatten());
            }
        } else {
            // The distinct times name no instrument: the prints are read
            // of the rows below.
            printed = None;
            let form = QueryForm::Distinct(Box::new(Distinct {
                relation: stored_rel.to_string(),
                column: t,
                t0: i64::MIN,
                t1: i64::MAX,
            }));
            for b in client.query(&view, form)? {
                out.extend(times(b.column(0)).into_iter().flatten());
            }
        }
        out.sort_unstable();
        out.dedup();
        if let Some(printed) = printed.as_mut() {
            printed.sort_unstable();
            printed.dedup();
        }
        Ok((out, printed))
    };
    let mut answers: Vec<Option<Result<BaseTimes, RunError>>> = Vec::new();
    answers.resize_with(base_asks.len(), || None);
    if base_asks.len() > 1 {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let slots = std::sync::Mutex::new(&mut answers);
        std::thread::scope(|sc| {
            for _ in 0..base_asks.len().min(BASE_THREADS) {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(&(name, stored_rel, schema)) = base_asks.get(i) else { break };
                    let answer = ask_times(name, stored_rel, schema);
                    slots.lock().unwrap_or_else(|p| p.into_inner())[i] = Some(answer);
                });
            }
        });
    } else {
        for (i, &(name, stored_rel, schema)) in base_asks.iter().enumerate() {
            answers[i] = Some(ask_times(name, stored_rel, schema));
        }
    }
    let mut base_times: Vec<i64> = Vec::new();
    let mut printed: Option<Vec<(Sym, i64)>> = None;
    // The first refusal in the relations' order is the bind's, as when they
    // were asked in turn.
    for answer in answers {
        let (times_of, prints_of) = answer.ok_or_else(|| RunError::Internal("a relation's times were not asked".into()))??;
        base_times.extend(times_of);
        if prints_of.is_some() {
            printed = prints_of;
        }
    }
    base_times.sort_unstable();
    base_times.dedup();
    let base_bars: BTreeSet<i64> = base_times.into_iter().collect();
    let scan = |stored_rel: &str| -> Result<Vec<RecordBatch>, RunError> { rows_of(stored_rel) };
    let mut sessions = Vec::new();
    if let Some((stored_rel, s)) = stored.get("session") {
        let e = column_of(s, Role::Entity).map(|c| c.name.clone()).unwrap_or_default();
        let t = column_of(s, Role::EventTime).map(|c| c.name.clone()).unwrap_or_default();
        let t_pos = s.columns.iter().position(|c| c.role == Role::EventTime).unwrap_or(0);
        let open = s
            .columns
            .iter()
            .skip(t_pos + 1)
            .find(|c| c.ty == ColumnType::Time && c.role != Role::ReceiptTime)
            .map(|c| c.name.clone());
        for b in scan(stored_rel)? {
            let labels_t = times(col(&b, &t)?);
            let opens = match &open {
                Some(o) => times(col(&b, o)?),
                None => vec![None; b.num_rows()],
            };
            for i in 0..b.num_rows() {
                if let (Some(sym), Some(open), Some(label)) = (entity_sym(&b, &e, i), opens[i], labels_t[i]) {
                    sessions.push((sym, open, label));
                }
            }
        }
    }
    // The clock's prints (a clock at an offset in the session): the bars
    // each instrument has a `close` at. From the answer that gave the base
    // calendar its labels where that named the instrument (above), else
    // read of the rows.
    let prints_of_rows = || -> Result<BTreeMap<Sym, BTreeSet<i64>>, RunError> {
        let mut prints: BTreeMap<Sym, BTreeSet<i64>> = BTreeMap::new();
        if let Some((stored_rel, s)) = stored.get("close") {
            let e = column_of(s, Role::Entity).map(|c| c.name.clone()).unwrap_or_default();
            let t = column_of(s, Role::EventTime).map(|c| c.name.clone()).unwrap_or_default();
            for b in scan(stored_rel)? {
                let ts = times(col(&b, &t)?);
                for (i, t) in ts.into_iter().enumerate() {
                    if let (Some(sym), Some(t)) = (entity_sym(&b, &e, i), t) {
                        prints.entry(sym).or_default().insert(t);
                    }
                }
            }
        }
        Ok(prints)
    };
    let mut prints: BTreeMap<Sym, BTreeSet<i64>> = BTreeMap::new();
    if prog.clock.offset.is_some() {
        match printed {
            Some(pairs) => {
                // Sorted by instrument, then bar: each instrument's set is
                // built of its run.
                for run in pairs.chunk_by(|a, b| a.0 == b.0) {
                    prints.insert(run[0].0, run.iter().map(|(_, t)| *t).collect());
                }
                // Debug builds (the tests) read the rows too.
                debug_assert_eq!(prints, prints_of_rows()?, "the prints of the scan of `close`'s times are not those of its rows");
            }
            None => prints = prints_of_rows()?,
        }
    }
    // The registry's contract terms (D-2.4): an option's from
    // `option_spec`, its underlying's chains from `chain_index`, a futures
    // contract's from `future_spec`, a root's contracts from `continuous`.
    let catalog = |relation: &str| -> Result<Vec<RecordBatch>, RunError> {
        if !pairs.contains_key(relation) {
            return Ok(Vec::new());
        }
        client.query(
            &view,
            QueryForm::Catalog(Box::new(Catalog {
                relation: relation.into(),
                predicate: None,
            })),
        )
    };
    let ids_of = |b: &RecordBatch, name: &str| -> Result<Vec<Option<Sym>>, RunError> {
        let a = col(b, name)?.as_primitive::<arrow::datatypes::UInt64Type>().clone();
        Ok((0..a.len()).map(|i| (!a.is_null(i)).then(|| by_id.get(&a.value(i)).copied()).flatten()).collect())
    };
    let floats = |b: &RecordBatch, name: &str| -> Result<Vec<Option<f64>>, RunError> {
        let a = arrow::compute::cast(col(b, name)?, &DataType::Float64).map_err(|e| RunError::Internal(e.to_string()))?;
        let a = a.as_primitive::<arrow::datatypes::Float64Type>();
        Ok((0..a.len()).map(|i| (!a.is_null(i)).then(|| a.value(i))).collect())
    };
    for b in catalog("option_spec")? {
        let (syms, unds) = (ids_of(&b, "id")?, ids_of(&b, "underlying")?);
        let (listed, expiry) = (times(col(&b, "listed")?), times(col(&b, "expiry")?));
        let (strike, mult) = (floats(&b, "strike")?, floats(&b, "multiplier")?);
        let (right, style, settlement, occ, stime) = (
            strings(col(&b, "right")?)?,
            strings(col(&b, "style")?)?,
            strings(col(&b, "settlement")?)?,
            strings(col(&b, "occ")?)?,
            strings(col(&b, "settlement_time")?)?,
        );
        for i in 0..b.num_rows() {
            let (Some(sym), Some(underlying), Some(expiry), Some(strike)) = (syms[i], unds[i], expiry[i], strike[i]) else {
                continue;
            };
            let Some(right) = right[i].as_deref().and_then(crate::functions::Right::parse) else { continue };
            let multiplier = mult[i].unwrap_or(100.0);
            let terms = super::OptionTerms {
                underlying,
                right,
                strike,
                expiry,
                style: style[i].as_deref().and_then(crate::functions::Style::parse).unwrap_or(crate::functions::Style::American),
                cash: settlement[i].as_deref() == Some("cash"),
                am: stime[i].as_deref() == Some("am"),
                multiplier,
                occ: occ[i].clone().unwrap_or_default(),
                listed: listed[i].unwrap_or(i64::MIN),
            };
            let c = contracts.entry(sym).or_insert_with(|| Contract { multiplier, ..Contract::default() });
            c.multiplier = multiplier;
            c.option = Some(terms);
        }
    }
    let mut chains: BTreeMap<Sym, BTreeMap<i64, Vec<(Sym, i64)>>> = BTreeMap::new();
    for b in catalog("chain_index")? {
        let (unds, syms) = (ids_of(&b, "underlying")?, ids_of(&b, "id")?);
        let (ts, rs) = (times(col(&b, "t")?), times(col(&b, "r")?));
        for i in 0..b.num_rows() {
            if let (Some(u), Some(sym), Some(t)) = (unds[i], syms[i], ts[i]) {
                chains.entry(u).or_default().entry(t).or_default().push((sym, rs[i].unwrap_or(t)));
            }
        }
    }
    for b in catalog("future_spec")? {
        let syms = ids_of(&b, "id")?;
        let (expiry, last_trade) = (times(col(&b, "expiry")?), times(col(&b, "last_trade")?));
        let pv = floats(&b, "point_value")?;
        let (root, settlement) = (strings(col(&b, "root")?)?, strings(col(&b, "settlement")?)?);
        for i in 0..b.num_rows() {
            let (Some(sym), Some(expiry)) = (syms[i], expiry[i]) else { continue };
            let point_value = pv[i].filter(|x| x.is_finite()).unwrap_or(1.0);
            let c = contracts.entry(sym).or_insert_with(|| Contract {
                multiplier: point_value,
                future: true,
                ..Contract::default()
            });
            c.future_spec = Some(super::FutureSpec {
                root: root[i].clone().unwrap_or_default(),
                expiry,
                last_trade: last_trade[i],
                point_value,
                cash: settlement[i].as_deref() == Some("cash"),
            });
        }
    }
    // A root's contracts, asked as the rows at which they change (08-levels
    // L-7.7): `continuous` holds a row a bar of the series and its contract
    // changes at a roll, some seventy times in the sixteen years of a
    // minute store's 1.6 million bars.
    let mut rolls: BTreeMap<Sym, Vec<Roll>> = BTreeMap::new();
    let continuous = match &named {
        _ if !pairs.contains_key("continuous") => Vec::new(),
        Some(_) => rows_as("continuous", true)?,
        None => client.query_changes(
            &view,
            QueryForm::Catalog(Box::new(Catalog {
                relation: "continuous".into(),
                predicate: None,
            })),
        )?,
    };
    for b in continuous {
        let (roots, cons) = (ids_of(&b, "root_id")?, ids_of(&b, "contract_id")?);
        let (ts, rs) = (times(col(&b, "t")?), times(col(&b, "r")?));
        let adj = floats(&b, "adjustment")?;
        for i in 0..b.num_rows() {
            if let (Some(root), Some(contract), Some(t)) = (roots[i], cons[i], ts[i]) {
                rolls.entry(root).or_default().push(Roll {
                    t,
                    r: rs[i].unwrap_or(t),
                    contract,
                    adjustment: adj[i].unwrap_or(0.0),
                });
            }
        }
    }
    for v in rolls.values_mut() {
        v.sort_by_key(|r| r.t);
        Roll::changes(v);
    }
    // A futures root's point value by day, which the simulator values its
    // positions at (ERRATA E-240): the binding's `point_value` rows, read
    // here whether or not the rules read the relation (the demand asks for
    // it where held, `demand_of`) and whatever levels the rules are served.
    // A value that is not a positive number is no value.
    let mut point_values: BTreeMap<Sym, Vec<(i64, i64, f64)>> = BTreeMap::new();
    if prog.class == "future" {
        if let Some(stored_rel) = stored_name("point_value").filter(|n| pairs.contains_key(n)) {
            let s = &by_name[&stored_rel];
            let e = column_of(s, Role::Entity).map(|c| c.name.clone()).unwrap_or_default();
            let t = column_of(s, Role::EventTime).map(|c| c.name.clone()).unwrap_or_default();
            let r = column_of(s, Role::ReceiptTime).map(|c| c.name.clone());
            if let Some(v) = s.columns.iter().find(|c| c.role == Role::Value).map(|c| c.name.clone()) {
                for b in rows_of(&stored_rel)? {
                    let ts = times(col(&b, &t)?);
                    let rs = match &r {
                        Some(r) => times(col(&b, r)?),
                        None => ts.clone(),
                    };
                    let vs = floats(&b, &v)?;
                    for i in 0..b.num_rows() {
                        if let (Some(sym), Some(t), Some(x)) = (entity_sym(&b, &e, i), ts[i], vs[i]) {
                            if x.is_finite() && x > 0.0 {
                                point_values.entry(sym).or_default().push((t, rs[i].unwrap_or(t), x));
                            }
                        }
                    }
                }
            }
            for v in point_values.values_mut() {
                v.sort_by_key(|x| (x.0, x.1));
            }
        }
    }
    // `greeks data` (K-5.5.6): the binding's rows, read whole.
    let mut greeks: BTreeMap<Sym, Vec<(i64, i64, [f64; 6])>> = BTreeMap::new();
    if prog.exec.greeks.as_deref() == Some("data") {
        if let Some(stored_rel) = pairs.keys().find(|r| r.as_str() == "option.greeks").cloned() {
            for b in scan(&stored_rel)? {
                let syms = ids_of(&b, "A")?;
                let (ts, rs) = (times(col(&b, "T")?), times(col(&b, "r")?));
                let cols: Vec<Vec<Option<f64>>> = ["IV", "Delta", "Gamma", "Theta", "Vega", "Rho"].iter().map(|c| floats(&b, c)).collect::<Result<_, _>>()?;
                for i in 0..b.num_rows() {
                    let (Some(sym), Some(t)) = (syms[i], ts[i]) else { continue };
                    // A value the source does not carry reads as NaN (E-71).
                    let v: Vec<f64> = cols.iter().map(|c| c[i].unwrap_or(f64::NAN)).collect();
                    greeks.entry(sym).or_default().push((t, rs[i].unwrap_or(t), [v[0], v[1], v[2], v[3], v[4], v[5]]));
                }
            }
        }
        for v in greeks.values_mut() {
            v.sort_by_key(|x| (x.0, x.1));
        }
    }
    // The scope: the named instruments and, for a futures root, the
    // contracts its series holds.
    let scope = named.map(|named| {
        let mut out: BTreeSet<u64> = named.iter().copied().collect();
        for &id in &named {
            let Some(&root) = by_id.get(&id) else { continue };
            for r in rolls.get(&root).into_iter().flatten() {
                if let Some(&c) = ids.get(r.contract as usize) {
                    out.insert(c);
                }
            }
        }
        out.into_iter().collect()
    });
    print_calls(client, mark, "bind");
    Ok(Bound {
        binding,
        view,
        class: prog.class.clone(),
        stored,
        present,
        symbols,
        ids,
        labels,
        securities,
        contracts,
        last_time,
        base_bars,
        sessions,
        prints,
        warnings,
        chains,
        rolls,
        point_values,
        greeks,
        scope,
    })
}

/// Pushes a kernel's eligible aggregate literals down to the data layer
/// (K-4.5): one request each over the binding and the kernel's calendars,
/// walking the labels of the window variable's calendar with the program's
/// numerics; its answer is held by (instrument, label) for the evaluator. A
/// literal the layer cannot answer is evaluated here; the result says which
/// and why.
/// Up to this many named instruments a relation is read one series each
/// (E-99); past it, one scan with an entity predicate (E-120).
const NAMED_SERIES: usize = 64;

/// A predicate keeping the rows of `ids` in a relation keyed by an entity.
pub(crate) fn entity_in(schema: &RelationSchema, ids: &[u64]) -> Option<abt_wire::generated::abt::wire::Predicate> {
    use abt_wire::generated::abt::wire::{Atom, Disjunction, Op, Predicate};
    let entity = column_of(schema, Role::Entity)?;
    Some(Predicate {
        all: Some(vec![Disjunction {
            atoms: vec![Atom {
                column: entity.name.clone(),
                op: Op::In,
                values: Some(
                    ids.iter()
                        .map(|&id| Constant {
                            kind: ConstantKind::Entity,
                            num: 0.0,
                            int: id as i64,
                            text: None,
                        })
                        .collect(),
                ),
            }],
        }]),
    })
}

/// The lists a universe draws its instruments from (E-120): when every
/// rule of `universe` reads `member(A, T, "L")` of its instrument, or keeps
/// one the book holds (`position`, `held`, `in_book`), those lists; none
/// otherwise, the universe ranging over every instrument the data holds.
fn universe_lists(prog: &Program) -> Option<Vec<String>> {
    let rules: Vec<&Rule> = prog.rules.iter().filter(|r| r.head.name == "universe").collect();
    if rules.is_empty() {
        return None;
    }
    let mut lists = BTreeSet::new();
    for r in rules {
        let Some(Term::Var(a, _)) = r.head.terms.first() else { return None };
        let mut gated = false;
        for l in &r.body {
            let Literal::Atom(at) = l else { continue };
            if !matches!(at.terms.first(), Some(Term::Var(v, _)) if v == a) {
                continue;
            }
            match at.name.as_str() {
                "member" => {
                    if let Some(Term::Lit(Lit::Label(s) | Lit::Str(s), _)) = at.terms.get(2) {
                        lists.insert(s.clone());
                        gated = true;
                    }
                }
                "position" | "held" | "in_book" => gated = true,
                _ => {}
            }
        }
        if !gated {
            return None;
        }
    }
    (!lists.is_empty()).then(|| lists.into_iter().collect())
}

/// The instruments a membership relation ever lists under `lists`.
fn list_members(client: &DataClient, view: &View, member_rel: &str, schema: &RelationSchema, lists: &[String]) -> Result<BTreeSet<u64>, RunError> {
    use abt_wire::generated::abt::wire::{Atom, Disjunction, Op, Predicate};
    let entity = column_of(schema, Role::Entity).map(|c| c.name.clone()).unwrap_or_default();
    let label = schema.columns.iter().find(|c| c.ty == ColumnType::Label).map(|c| c.name.clone()).unwrap_or_default();
    let predicate = Predicate {
        all: Some(vec![Disjunction {
            atoms: vec![Atom {
                column: label,
                op: Op::In,
                values: Some(
                    lists
                        .iter()
                        .map(|l| Constant {
                            kind: ConstantKind::Label,
                            num: 0.0,
                            int: 0,
                            text: Some(l.clone()),
                        })
                        .collect(),
                ),
            }],
        }]),
    };
    let mut out = BTreeSet::new();
    for b in client.query(
        view,
        QueryForm::Scan(Box::new(Scan {
            relation: member_rel.to_string(),
            t0: i64::MIN,
            t1: i64::MAX,
            predicate: Some(Box::new(predicate)),
            columns: Some(vec![entity.clone()]),
        })),
    )? {
        if let Some(c) = b.column_by_name(&entity).and_then(|c| c.as_primitive_opt::<arrow::datatypes::UInt64Type>()) {
            out.extend(c.iter().flatten());
        }
    }
    Ok(out)
}

/// The instruments a program names (ERRATA E-99): the rows of its
/// universe's `instruments` table and the values of its `need instruments
/// where root | symbol | ticker = "…"`, as the data layer's ids, each
/// futures root with the contracts its continuous series holds. `None`
/// when it names none: the run reads every instrument the binding holds.
/// A named instrument the data does not hold names nothing.
pub fn scope_entities(_prog: &Program, bound: &Bound) -> Option<Vec<u64>> {
    bound.scope.clone()
}

/// The names a program gives its instruments: its universe's `instruments`
/// table and its `need instruments where root | symbol | ticker = "…"`.
fn named_instruments(prog: &Program) -> Option<Vec<&str>> {
    let mut names: Vec<&str> = prog.instruments.iter().map(|(s, _)| s.as_str()).collect();
    for (attr, value) in &prog.demand.instruments_where {
        if matches!(attr.as_str(), "root" | "symbol" | "ticker") {
            names.push(value.as_str());
        }
    }
    (!names.is_empty()).then_some(names)
}

/// One pushed literal as `push_down` asks it: its shape and slots, its
/// request, its window's minimum, and the kernel's store for its answers
/// when the stream can deliver them.
struct Ask {
    at: (usize, usize),
    shape: super::pushdown::Shape,
    entity_slot: usize,
    base_slot: usize,
    request: AggregateRequest,
    min: Option<u64>,
    store: Option<usize>,
}

/// The sibling whose answer a deliverable `count` shares (ERRATA E-159):
/// a deliverable literal of another function asking what the count asks
/// but for the function (the relation, its column, the window, the
/// calendars, the instruments), of one relation, not a product, at a
/// minimum no greater than the count's. Its answer has a row at every
/// label where its window has a value and carries the window's row count
/// there; with no inexact row there is no null, so the rows with a value
/// are the rows, and the count's answer is that count at the count's own
/// minimum.
fn shared_answer(asks: &[Ask], a: &Ask) -> Option<usize> {
    if a.shape.function != "count" || a.store.is_none() || a.request.factor.is_some() {
        return None;
    }
    let bare = |r: &AggregateRequest| AggregateRequest {
        function: String::new(),
        level: None,
        min: None,
        ..r.clone()
    };
    asks.iter()
        .position(|b| b.store.is_some() && b.shape.function != "count" && b.request.factor.is_none() && b.min <= a.min && bare(&b.request) == bare(&a.request))
}

/// The pushed aggregates a run asks of the data layer at once.
const PUSH_THREADS: usize = 4;

/// How many of the relations read at their own bars are asked their times
/// at once at bind.
const BASE_THREADS: usize = 4;

/// The pushed aggregate literals (K-4.5) asked of the data layer's pass. A
/// literal the stream can deliver (`pushdown::deliverable`) is asked for
/// its cache object first: when the pass proves no input row late, the
/// object joins the stream (`spec`) and the literal reads its rows from the
/// kernel's store the stream fills, with no receipt test and no local
/// window (ERRATA E-157); a `count` that asks a delivered sibling's request
/// but for the function reads the sibling's rows' count instead of an
/// answer of its own (E-159). Any other answer arrives as a table, read
/// where its rows were received by the barrier (E-47), but for a product
/// the pass found inexact, which is evaluated here (a pair holding a null
/// is not in its answer). `k.cfg.deliver` is off for a run with a cut, a
/// live run and a replay of a recording. Last,
/// the stored relations only delivered literals read are dropped at the
/// fold's door (`Kernel::unread_after_delivery`, E-158); `keep` names those
/// read by name outside the rules.
///
/// The executor's bar levels are asked with the literals (08-levels, L-5;
/// ERRATA E-222): for each bar relation of `bars` (`Executor::reads_bars`)
/// the summary of its decision buckets the accessors fold, delivered where
/// the pass proves its guards and read at the bar in place of the bucket's
/// rows. A relation whose every reader then reads a level is dropped, and
/// the stream counts its tuples without carrying them (`StreamSpec.counted`,
/// E-220): every event the run receives keeps its seq.
pub fn push_down(k: &mut Kernel, bound: &Bound, client: &DataClient, spec: &mut StreamSpec, keep: &[String], bars: &[String], session: Option<&SessionLevels>) -> Result<Vec<String>, RunError> {
    let mut notes = Vec::new();
    k.left = vec![false; k.rels.len()];
    k.bar_levels = [None; 5];
    k.level_objects.clear();
    k.session_levels = false;
    k.covered = vec![false; k.rels.len()];
    k.covered_stored.clear();
    k.rows_objects.clear();
    k.level_gone.clear();
    k.session_extra = 0;
    // A session's run asks no answer of the pass: its stream makes the
    // levels of the decision calendar's buckets as their barriers are
    // emitted, and every other window is solved here (08-levels, L-10;
    // ERRATA E-69, E-226). Each instrument's own sessions are no calendar
    // a session's stream closes buckets of.
    let session = session.filter(|_| k.cfg.session_levels && !k.prog.decision_cal.per_entity());
    let delivering = k.cfg.deliver || session.is_some();
    // A scoped run keeps the answers of its instruments only, as its stream
    // carries their tuples only (E-99).
    let scope: Option<BTreeSet<u64>> = spec.entities.as_ref().map(|e| e.iter().copied().collect());
    if !k.cfg.pushdown && session.is_none() {
        return Ok(notes);
    }
    let clock = spec.relations.iter().flatten().find(|v| v.relation.ends_with(".calendar_label")).cloned();
    if clock.is_none() && session.is_none() {
        return Ok(notes);
    }
    let mut view = View {
        versions: clock.map(|c| vec![c]),
        binding: bound.binding.id.clone(),
        as_of_seq: None,
    };
    // The kernel's symbols, in its own order (as the stream's decoder maps them).
    let by_id: HashMap<u64, Sym> = bound.ids.iter().enumerate().map(|(s, &id)| (id, k.remap_syms[s])).collect();
    let numerics = if k.cfg.running_sums {
        abt_wire::generated::abt::wire::Numerics::Running
    } else {
        abt_wire::generated::abt::wire::Numerics::TwoPass
    };
    // The sessions calendar's labels, every instrument's together, which the
    // pass walks for every instrument; and whether every session of every
    // instrument is the pass's bucket at its label (ERRATA E-177).
    let session_labels: BTreeSet<i64> = k.schedule.get(&Cal::Sessions).cloned().unwrap_or_default();
    let sessions_whole = k.sessions.values().all(|own| own.iter().all(|&s| super::pushdown::whole_session(s, &session_labels)));
    let eligibilities = super::pushdown::eligibilities(k.prog);
    // Where a label of one instrument's cuts another's session the pass
    // is asked each instrument's own buckets (protocol 1.5, ERRATA E-221):
    // the sessions are put under the run's namespace for it to read, and a
    // bucket of the sessions calendar is then the session whatever the
    // other instruments' labels (E-223).
    let own_buckets = session.is_none()
        && !sessions_whole
        && eligibilities
            .iter()
            .any(|(_, e)| matches!(e, Ok(s) if matches!(&s.window, crate::ir::WindowKind::Bucket(c) if c.per_entity())));
    if own_buckets {
        let labels = own_labels(k, bound, client)?;
        view.versions.get_or_insert_with(Vec::new).push(labels);
    }
    let view = view;
    // Every pushed literal's request, in the program's order.
    let mut asks: Vec<Ask> = Vec::new();
    for ((ri, li), e) in eligibilities {
        let Ok(shape) = e else { continue };
        let Some((stored_rel, schema)) = bound.stored.get(&shape.relation) else { continue };
        // A stored relation's column at an argument position.
        let column_at = |schema: &RelationSchema, p: usize| schema.columns.iter().filter(|c| c.role != Role::ReceiptTime).nth(p).map(|c| c.name.clone());
        let cols: Vec<String> = shape.columns.iter().filter_map(|&p| column_at(schema, p)).collect();
        if cols.len() != shape.columns.len() {
            continue;
        }
        // A product's second factor, read at the same instruments and times.
        let factor = match &shape.factor {
            Some(f) => match bound.stored.get(&f.relation).and_then(|(rel, schema)| column_at(schema, f.column).map(|c| (rel.clone(), c))) {
                Some((relation, column)) => Some(Box::new(abt_wire::generated::abt::wire::Factor { relation, column })),
                None => continue,
            },
            None => None,
        };
        let cr = k.compiled[ri].clone();
        let (Some(&entity_slot), Some(&base_slot)) = (cr.slots.get(&shape.entity_var), cr.slots.get(&shape.base_var)) else {
            continue;
        };
        // A length or minimum that does not evaluate leaves the window here,
        // to fail as the rule does.
        let (Ok(dur), Ok(min)) = (k.static_value(ri, &shape.dur), k.static_value(ri, &shape.min)) else {
            continue;
        };
        let min = min.as_f64().map(|m| m.max(0.0) as u64);
        let wcal = k.prog.var_cals[ri].get(&shape.window_var).cloned().unwrap_or(Cal::Base);
        use abt_wire::generated::abt::wire::WindowKind as W;
        let as_count = |v: &Value| v.as_f64().map(|x| x.max(0.0) as u64).unwrap_or(0);
        let as_span = |v: &Value| match v {
            Value::Dur(d) => Some(Box::new(abt_wire::generated::abt::wire::Duration {
                months: d.months,
                days: d.days,
                nanos: d.nanos,
            })),
            _ => None,
        };
        let (window, n, span, bucket) = match &shape.window {
            crate::ir::WindowKind::Rows => (W::Rows, as_count(&dur), None, None),
            crate::ir::WindowKind::PriorRows => (W::PriorRows, as_count(&dur), None, None),
            crate::ir::WindowKind::Window => (W::Span, 0, as_span(&dur), None),
            crate::ir::WindowKind::Prior => (W::PriorSpan, 0, as_span(&dur), None),
            crate::ir::WindowKind::Bucket(c) => (W::Bucket, 0, None, Some(c.to_string())),
            crate::ir::WindowKind::Session => continue,
        };
        if matches!(window, W::Span | W::PriorSpan) && span.is_none() {
            continue;
        }
        let request = AggregateRequest {
            relation: stored_rel.clone(),
            column: cols[0].clone(),
            second_column: cols.get(1).cloned(),
            function: shape.function.clone(),
            level: shape.level,
            window,
            n,
            min,
            span,
            bucket,
            group: abt_wire::generated::abt::wire::Grouping::PerEntity,
            group_column: None,
            receipt_filter: None,
            numerics,
            calendar: Some(wcal.to_string()),
            t0: None,
            t1: None,
            output: None,
            factor,
            entities: spec.entities.clone(),
            ordered: None,
            own_buckets: (own_buckets && matches!(&shape.window, crate::ir::WindowKind::Bucket(c) if c.per_entity())).then_some(true),
        };
        // Delivered: the pass proved every answer row at a label computed
        // from rows received by that label's barrier, so the stream merges
        // it before that barrier. The kernel's store for it exists for
        // every deliverable literal (`Kernel::build`). An empty window has
        // no value, the pass's no row, only when the minimum is at least 1
        // (a bucket's always is).
        let hidden = super::pushdown::delivered_name(k.prog, ri, li);
        // A bucket of the sessions calendar is delivered when every session
        // is the pass's bucket, as it is of each instrument's own buckets
        // or where no label cuts a session: a delivered answer is read
        // with no test.
        // A finer calendar's answers are delivered where the bound labels
        // nest as its periods do (`pushdown::closed_at_decisions`): every
        // decision bar a label of it. Where they do not, the window is
        // answered from the table.
        let nested = shape.cal == k.prog.decision_cal
            || match (k.schedule.get(&k.prog.decision_cal), k.schedule.get(&shape.cal)) {
                (Some(decisions), Some(labels)) => decisions.is_subset(labels),
                _ => false,
            };
        let store = (delivering && nested && min.is_some_and(|m| m >= 1) && super::pushdown::deliverable(&shape, k.prog).is_ok())
            .then(|| (k.prog.relations.len()..k.rels.len()).find(|&r| k.rels[r].name == hidden))
            .flatten();
        asks.push(Ask {
            at: (ri, li),
            shape,
            entity_slot,
            base_slot,
            request,
            min,
            store,
        });
    }
    // The executor's bar levels (08-levels, L-5; ERRATA E-222): the role's
    // function over the decision calendar's buckets of the relation's
    // column, per instrument, as a rule's view of the bucket asks it, so
    // that the two share one answer. A maximum or a minimum is asked over
    // ordered values (L-3, G5).
    let mut level_asks: Vec<(super::levels::Role, usize, AggregateRequest)> = Vec::new();
    if delivering && !k.has_options {
        // The companions are read by an order at the open or on a limit or
        // stop, and by a contract's settlement (`Kernel::relations_read`).
        let companions = k.orders_read_companions() || !k.contracts.is_empty();
        for &(role, rel, store) in &k.level_stores {
            let name = k.rels[rel].name.as_str();
            if !bars.iter().any(|b| b == name) || !k.read_rels[rel] {
                continue;
            }
            if !companions && matches!(role, super::levels::Role::Open | super::levels::Role::High | super::levels::Role::Low) {
                continue;
            }
            let Some((stored_rel, schema)) = bound.stored.get(name) else { continue };
            let position = match role {
                super::levels::Role::Price => k.price_rel.filter(|&id| id == rel).map(|_| k.price_col),
                super::levels::Role::Volume => k.volume_rel.filter(|&id| id == rel).map(|_| k.volume_col),
                super::levels::Role::Open => k.open_rel.filter(|&(id, _)| id == rel).map(|(_, c)| c),
                super::levels::Role::High => k.high_rel.filter(|&(id, _)| id == rel).map(|(_, c)| c),
                super::levels::Role::Low => k.low_rel.filter(|&(id, _)| id == rel).map(|(_, c)| c),
            };
            let Some(column) = position.and_then(|p| schema.columns.iter().filter(|c| c.role != Role::ReceiptTime).nth(p)).map(|c| c.name.clone()) else {
                continue;
            };
            level_asks.push((
                role,
                store,
                AggregateRequest {
                    relation: stored_rel.clone(),
                    column,
                    second_column: None,
                    function: role.function().to_string(),
                    level: None,
                    window: abt_wire::generated::abt::wire::WindowKind::Bucket,
                    n: 0,
                    min: Some(1),
                    span: None,
                    bucket: Some(k.prog.decision_cal.to_string()),
                    group: abt_wire::generated::abt::wire::Grouping::PerEntity,
                    group_column: None,
                    receipt_filter: None,
                    numerics,
                    calendar: Some(Cal::Base.to_string()),
                    t0: None,
                    t1: None,
                    output: None,
                    factor: None,
                    entities: spec.entities.clone(),
                    ordered: role.ordered().then_some(true),
                    own_buckets: None,
                },
            ));
        }
    }
    // A count that shares a sibling's answer is asked after the others,
    // and only if the sibling's answer is not delivered.
    let sibling: Vec<Option<usize>> = asks.iter().map(|a| shared_answer(&asks, a)).collect();
    let order: Vec<usize> = (0..asks.len()).filter(|&i| sibling[i].is_none()).chain((0..asks.len()).filter(|&i| sibling[i].is_some())).collect();
    // The distinct requests are asked together first, on a few threads: the
    // data layer computes each on a thread of its own and keeps the answer
    // (ERRATA E-168), so the loop below, which asks them one by one in an
    // order the answers decide, reads each from the data layer's cache. A
    // request that fails here fails again there, where it is told.
    let mut together: Vec<&AggregateRequest> = Vec::new();
    for &ix in &order {
        if sibling[ix].is_none() && !together.iter().any(|r| **r == asks[ix].request) {
            together.push(&asks[ix].request);
        }
    }
    for (_, _, request) in &level_asks {
        if !together.contains(&request) {
            together.push(request);
        }
    }
    if together.len() > 1 && session.is_none() {
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..together.len().min(PUSH_THREADS) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(r) = together.get(i) else { break };
                    let _ = client.aggregate_meta(&view, (*r).clone());
                });
            }
        });
    }
    // What the run is told, by literal, so that the order of the program
    // stands whatever the order asked.
    let mut noted: Vec<((usize, usize), String)> = Vec::new();
    // The cache objects the stream carries, each with the kernel's store
    // its rows go to: two literals asking one request read one object.
    let mut carried: BTreeMap<String, usize> = BTreeMap::new();
    // The delivered answers, by ask: their store and object.
    let mut delivered: BTreeMap<usize, (usize, String)> = BTreeMap::new();
    // A session's levels: each request, the relation its stream puts the
    // level's rows in, and the kernel's store they go to.
    let mut made: Vec<(AggregateRequest, String, usize)> = Vec::new();
    for ix in order {
        let a = &asks[ix];
        let label = k.prog.rule_label(a.at.0);
        let count = a.shape.function == "count";
        let at_least = a.min.unwrap_or(0) as i64;
        let entry = |by_time, delivered| {
            Arc::new(super::pushdown::Pushed {
                shape: a.shape.clone(),
                entity_slot: a.entity_slot,
                base_slot: a.base_slot,
                count,
                by_time,
                delivered,
            })
        };
        // The sibling's rows carry the count as their fourth argument.
        if let Some((rel, relation)) = sibling[ix].and_then(|s| delivered.get(&s)).cloned() {
            k.pushed.insert(
                a.at,
                entry(
                    Default::default(),
                    Some(super::pushdown::Delivered {
                        rel,
                        relation,
                        column: 3,
                        min: at_least,
                    }),
                ),
            );
            continue;
        }
        if let Some(mode) = session {
            // A bucket of the decision calendar over one relation is a
            // level the session's stream makes (L-10.1); any other window
            // is solved here.
            if let Some(rel) = a
                .store
                .filter(|_| a.shape.cal == k.prog.decision_cal && a.request.factor.is_none() && a.request.own_buckets != Some(true))
            {
                let (rel, relation) = session_level(&mut made, &a.request, rel, mode);
                k.read_rels[rel] = true;
                delivered.insert(ix, (rel, relation.clone()));
                k.pushed.insert(
                    a.at,
                    entry(
                        Default::default(),
                        Some(super::pushdown::Delivered {
                            rel,
                            relation,
                            column: 2,
                            min: at_least,
                        }),
                    ),
                );
            }
            continue;
        }
        if let Some(rel) = a.store {
            let meta = match client.aggregate_meta(&view, a.request.clone()) {
                Ok(m) => m,
                Err(e) => {
                    noted.push((a.at, format!("rule {}: the aggregate is evaluated here: {}", label, e)));
                    continue;
                }
            };
            if let (Some(0), Some(relation), Some(version)) = (meta.inexact_rows, meta.relation, meta.version) {
                let rel = match carried.get(&relation) {
                    Some(&first) => first,
                    None => {
                        spec.relations.get_or_insert_with(Vec::new).push(VersionRef { relation: relation.clone(), version });
                        carried.insert(relation.clone(), rel);
                        k.read_rels[rel] = true;
                        rel
                    }
                };
                delivered.insert(ix, (rel, relation.clone()));
                k.pushed.insert(
                    a.at,
                    entry(
                        Default::default(),
                        Some(super::pushdown::Delivered {
                            rel,
                            relation,
                            column: 2,
                            min: at_least,
                        }),
                    ),
                );
                continue;
            }
        }
        // A product the pass found inexact is evaluated here, as before
        // E-156: the pass leaves out a pair holding a null, which the kernel
        // reads as NaN (E-71), so its answer is not the window's even where
        // its rows were received by the barrier.
        if a.request.factor.is_some() && !matches!(client.aggregate_meta(&view, a.request.clone()), Ok(m) if m.inexact_rows == Some(0)) {
            continue;
        }
        let batches = match client.aggregate(&view, a.request.clone()) {
            Ok((_, b)) => b,
            Err(e) => {
                noted.push((a.at, format!("rule {}: the aggregate is evaluated here: {}", label, e)));
                continue;
            }
        };
        let mut by_time: super::hash::FxHashMap<i64, Vec<(Sym, super::pushdown::Answer)>> = super::hash::FxHashMap::default();
        let mut unmapped = false;
        for b in &batches {
            let ids = col(b, "entity")?.as_primitive::<arrow::datatypes::UInt64Type>().clone();
            let ts = times(
                b.column_by_name("t")
                    .or_else(|| b.column_by_name("label"))
                    .ok_or_else(|| RunError::Internal("an aggregate answer without its time".into()))?,
            );
            let rs = times(col(b, "r")?);
            let value = col(b, "value")?.as_primitive::<arrow::datatypes::Float64Type>().clone();
            let count = col(b, "count")?.as_primitive::<arrow::datatypes::Int64Type>().clone();
            let error = col(b, "error")?.clone();
            for i in 0..b.num_rows() {
                let (Some(t), Some(r)) = (ts[i], rs[i]) else { continue };
                if scope.as_ref().is_some_and(|s| !s.contains(&ids.value(i))) {
                    continue;
                }
                let Some(&sym) = by_id.get(&ids.value(i)) else {
                    unmapped = true;
                    continue;
                };
                by_time.entry(t).or_default().push((
                    sym,
                    super::pushdown::Answer {
                        value: (!value.is_null(i)).then(|| value.value(i)),
                        count: count.value(i),
                        error: !error.is_null(i),
                        r,
                    },
                ));
            }
        }
        // An instrument of the answer the binding does not name would be
        // missing from a section: the window is evaluated here.
        if unmapped {
            noted.push((a.at, format!("rule {}: the aggregate is evaluated here: its answer names an instrument the binding does not", label)));
            continue;
        }
        for section in by_time.values_mut() {
            section.sort_by_key(|(s, _)| *s);
        }
        // A session is its instrument's own (ERRATA E-177), and the pass
        // closed a bucket at every label of the calendar, every
        // instrument's together. Its answer at a label that is no session
        // of the instrument's is no answer; one at a session's label is the
        // session only where no other label cut it, and is otherwise marked
        // as one the pass could not give: its window is evaluated here.
        if matches!(&a.shape.window, crate::ir::WindowKind::Bucket(c) if c.per_entity()) {
            for (t, section) in by_time.iter_mut() {
                section.retain_mut(|(sym, answer)| {
                    let Some(session) = k.sessions.get(sym).and_then(|own| super::pushdown::own_session(own, *t)) else {
                        return false;
                    };
                    // The pass over each instrument's own buckets answered
                    // the session itself.
                    answer.error |= a.request.own_buckets != Some(true) && !super::pushdown::whole_session(session, &session_labels);
                    true
                });
            }
            by_time.retain(|_, section| !section.is_empty());
        }
        k.pushed.insert(a.at, entry(by_time, None));
    }
    noted.sort_by_key(|(at, _)| *at);
    notes.extend(noted.into_iter().map(|(_, m)| m));
    // The executor's bar levels: delivered where the pass found no inexact
    // row, into the store of a literal that asked the same request or the
    // role's own. Any other is left to the accessor's fold of the rows.
    for (role, store, request) in level_asks {
        if let Some(mode) = session {
            let shared = made.iter().any(|(r, _, _)| *r == request);
            let (rel, into) = session_level(&mut made, &request, store, mode);
            if !shared {
                k.read_rels[rel] = true;
                k.level_objects.push((into, rel));
            }
            k.bar_levels[role.index()] = Some(rel);
            continue;
        }
        let Ok(meta) = client.aggregate_meta(&view, request) else { continue };
        let (Some(0), Some(relation), Some(version)) = (meta.inexact_rows, meta.relation, meta.version) else {
            continue;
        };
        let rel = match carried.get(&relation) {
            Some(&first) => first,
            None => {
                spec.relations.get_or_insert_with(Vec::new).push(VersionRef { relation: relation.clone(), version });
                carried.insert(relation.clone(), store);
                k.read_rels[store] = true;
                k.level_objects.push((relation, store));
                store
            }
        };
        k.bar_levels[role.index()] = Some(rel);
    }
    if let Some(mode) = session {
        session_spec(k, bound, client, spec, keep, bars, mode, made)?;
        return Ok(notes);
    }
    // The stored relations only the delivered literals and the levels read
    // are dropped at the fold's door (ERRATA E-158), and the stream counts
    // them without carrying them (E-220): a seq of the stream, which a late
    // record and a checkpoint's cursor hold, is then the one the run
    // without delivery gives the same event but for the answers' rows. A
    // stored relation another relation of the program is read from stays.
    for r in k.unread_after_delivery(keep, bars) {
        k.read_rels[r] = false;
        k.left[r] = true;
    }
    let counted: Vec<String> = (0..k.prog.relations.len())
        .filter(|&r| k.left[r])
        .filter_map(|r| bound.stored.get(&k.rels[r].name).map(|(stored_rel, _)| stored_rel.clone()))
        .filter(|stored_rel| {
            bound
                .stored
                .iter()
                .filter(|(_, (s, _))| s == stored_rel)
                .all(|(name, _)| k.rel_ids.get(name).is_some_and(|&id| k.left[id]))
        })
        .collect();
    if let Some(relations) = spec.relations.as_mut() {
        let mut moved = Vec::new();
        relations.retain(|v| {
            let counts = counted.contains(&v.relation);
            if counts {
                moved.push(v.clone());
            }
            !counts
        });
        if !moved.is_empty() {
            spec.counted.get_or_insert_with(Vec::new).extend(moved);
        }
    }
    Ok(notes)
}

/// The relation a session's stream puts a level's rows in and the store
/// they go to: one a request, whoever asks it (08-levels, L-10.1).
fn session_level(made: &mut Vec<(AggregateRequest, String, usize)>, request: &AggregateRequest, store: usize, mode: &SessionLevels) -> (usize, String) {
    if let Some((_, into, first)) = made.iter().find(|(r, _, _)| r == request) {
        return (*first, into.clone());
    }
    let into = format!("kernel.{}.level.{}", mode.run(), made.len());
    made.push((request.clone(), into.clone(), store));
    (store, into)
}

/// What a session's run names in its stream's spec for the levels it reads
/// (08-levels, L-10; ERRATA E-226). A relation is covered when its only
/// readers are its levels: the delivered literals that aggregate it and
/// the executor's accessors. Its rows are then counted, the stream
/// answering each instrument's bucket with the levels or with the rows
/// (L-10.3), which the fold keeps apart: a literal reads a level's row and
/// solves its window over the rows the stream sent, and the two never hold
/// one bucket. A relation with another reader keeps its rows, and its
/// levels are not asked: the window over the whole rows would answer every
/// bucket a second time. So does a relation a delivered literal's window
/// reads beside the one it aggregates, which the window solved here joins.
/// A live run asks its stream to make the levels; a replay of a recording
/// names the relations that stream put, and reads rows where the recorded
/// run made none.
#[allow(clippy::too_many_arguments)]
fn session_spec(
    k: &mut Kernel,
    bound: &Bound,
    client: &DataClient,
    spec: &mut StreamSpec,
    keep: &[String],
    bars: &[String],
    mode: &SessionLevels,
    mut made: Vec<(AggregateRequest, String, usize)>,
) -> Result<(), RunError> {
    use abt_wire::generated::abt::wire::{LiveCover, LiveLevel};
    let withdraw = |k: &mut Kernel| {
        k.pushed.clear();
        k.bar_levels = [None; 5];
        k.level_objects.clear();
    };
    // The relations a delivered literal's window reads beside its own.
    let mut beside: BTreeSet<usize> = BTreeSet::new();
    for (&(ri, li), p) in k.pushed.iter().filter(|(_, p)| p.delivered.is_some()) {
        let mut stack: Vec<&Literal> = k.prog.rules.get(ri).and_then(|r| r.body.get(li)).into_iter().collect();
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
            if let Some(id) = atom.filter(|a| a.name != p.shape.relation).and_then(|a| k.rel_ids.get(&a.name)) {
                beside.insert(*id);
            }
        }
    }
    let unread: Vec<usize> = k.unread_after_delivery(keep, bars).into_iter().filter(|r| !beside.contains(r)).collect();
    let stored_of = |k: &Kernel, r: usize| bound.stored.get(&k.rels[r].name).map(|(stored_rel, _)| stored_rel.clone());
    // A stored relation bound to several of the program's is covered when
    // every one of them is, and when a level of it is asked.
    let mut counted: Vec<(String, String)> = Vec::new();
    for &r in &unread {
        let Some(stored_rel) = stored_of(k, r) else { continue };
        let every = bound
            .stored
            .iter()
            .filter(|(_, (s, _))| *s == stored_rel)
            .all(|(name, _)| k.rel_ids.get(name).is_some_and(|id| unread.contains(id)));
        if every && made.iter().any(|(request, _, _)| request.relation == stored_rel) && !counted.iter().any(|(s, _)| *s == stored_rel) {
            counted.push((stored_rel, k.rels[r].name.clone()));
        }
    }
    // The levels of a relation that keeps its rows are not asked.
    let dropped: Vec<String> = made
        .iter()
        .filter(|(request, _, _)| !counted.iter().any(|(s, _)| *s == request.relation))
        .map(|(_, into, _)| into.clone())
        .collect();
    if !dropped.is_empty() {
        let stores: Vec<usize> = made.iter().filter(|(_, into, _)| dropped.contains(into)).map(|(_, _, store)| *store).collect();
        k.pushed.retain(|_, p| !p.delivered.as_ref().is_some_and(|d| dropped.contains(&d.relation)));
        k.level_objects.retain(|(object, _)| !dropped.contains(object));
        for level in k.bar_levels.iter_mut() {
            if level.is_some_and(|store| stores.contains(&store)) {
                *level = None;
            }
        }
        made.retain(|(_, into, _)| !dropped.contains(into));
    }
    if made.is_empty() {
        withdraw(k);
        return Ok(());
    }
    let rows_name = |i: usize| format!("kernel.{}.rows.{}", mode.run(), i);
    // A replay reads what the recorded run's stream put: a recording made
    // on rows holds no level, and is replayed on rows.
    let mut versions: BTreeMap<String, String> = BTreeMap::new();
    if matches!(mode, SessionLevels::Recorded(_)) {
        let names = made.iter().map(|(_, into, _)| into.clone()).chain((0..counted.len()).map(rows_name));
        for name in names {
            match current_version(client, &name)? {
                Some(version) => {
                    versions.insert(name, version);
                }
                None => {
                    withdraw(k);
                    return Ok(());
                }
            }
        }
    }
    let version_of = |name: &str| versions.get(name).cloned().unwrap_or_default();
    let relations = spec.relations.get_or_insert_with(Vec::new);
    let mut moved = Vec::new();
    relations.retain(|v| {
        let counts = counted.iter().any(|(s, _)| *s == v.relation);
        if counts {
            moved.push(v.clone());
        }
        !counts
    });
    spec.counted.get_or_insert_with(Vec::new).extend(moved);
    for (_, into, _) in &made {
        relations.push(VersionRef {
            relation: into.clone(),
            version: version_of(into),
        });
    }
    let mut covers = Vec::new();
    for (i, (stored_rel, name)) in counted.iter().enumerate() {
        let rows = rows_name(i);
        relations.push(VersionRef {
            relation: rows.clone(),
            version: version_of(&rows),
        });
        k.rows_objects.push((rows.clone(), name.clone()));
        covers.push(LiveCover {
            relation: stored_rel.clone(),
            calendar: k.prog.decision_cal.to_string(),
            rows,
        });
    }
    spec.covers = Some(covers);
    if matches!(mode, SessionLevels::Live(_)) {
        spec.levels = Some(
            made.iter()
                .map(|(request, into, _)| LiveLevel {
                    request: Box::new(request.clone()),
                    into: into.clone(),
                })
                .collect(),
        );
    }
    for (stored_rel, _) in &counted {
        for (name, _) in bound.stored.iter().filter(|(_, (s, _))| s == stored_rel) {
            if let Some(&id) = k.rel_ids.get(name) {
                k.covered[id] = true;
            }
        }
    }
    k.covered_stored = counted.into_iter().map(|(stored_rel, _)| stored_rel).collect();
    k.session_levels = true;
    Ok(())
}

/// Each instrument's sessions put under the run's namespace as
/// `kernel.<run>.own_label` (calendar, entity, label, open): what the pass
/// over each entity's own buckets reads (protocol 1.5, ERRATA E-221,
/// E-223), named in its view beside the calendars' labels.
fn own_labels(k: &Kernel, bound: &Bound, client: &DataClient) -> Result<VersionRef, RunError> {
    let col = |name: &str, ty: ColumnType, role: Role| ColumnSpec {
        name: name.to_string(),
        ty,
        role,
        dimension: None,
    };
    let schema = RelationSchema {
        name: format!("kernel.{}.own_label", k.identity.run_id),
        class: "kernel".to_string(),
        columns: vec![
            col("calendar", ColumnType::Label, Role::Entity),
            col("entity", ColumnType::Entity, Role::Entity),
            col("label", ColumnType::Time, Role::EventTime),
            col("open", ColumnType::Time, Role::Value),
            col("r", ColumnType::Time, Role::ReceiptTime),
        ],
        calendar: None,
        constraints: None,
        attributes: None,
        schema_version: Some("1.0".to_string()),
    };
    let name = Cal::Sessions.to_string();
    let (mut c_col, mut e_col, mut l_col, mut o_col) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (bound_sym, &id) in bound.ids.iter().enumerate() {
        let Some(own) = k.remap_syms.get(bound_sym).and_then(|sym| k.sessions.get(sym)) else { continue };
        for &(open, label) in own.iter() {
            c_col.push(name.clone());
            e_col.push(id);
            l_col.push(label);
            o_col.push(open);
        }
    }
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("calendar", DataType::Utf8, false),
            Field::new("entity", DataType::UInt64, false),
            Field::new("label", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
            Field::new("open", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
        ])),
        vec![
            Arc::new(StringArray::from(c_col)) as ArrayRef,
            Arc::new(arrow::array::UInt64Array::from(e_col)),
            Arc::new(TimestampNanosecondArray::from(l_col)),
            Arc::new(TimestampNanosecondArray::from(o_col)),
        ],
    )
    .map_err(|e| RunError::Internal(e.to_string()))?;
    let version = client.put(schema.clone(), &[batch])?;
    Ok(VersionRef { relation: schema.name, version })
}

/// The store's name of a relation a class reads from another class (D-2.3,
/// ERRATA E-70): the option class's underlyings are the equity class's
/// bars and actions.
pub fn borrowed(class: &str, name: &str) -> Option<String> {
    let equity = ["open", "high", "low", "close", "volume", "split", "dividend", "special_dividend", "delisted"];
    (class == "option" && equity.contains(&name)).then(|| format!("equity.{}", name))
}

/// The relations of a class each need of a data block admits (Definition
/// 3.11; `Demand::need_for`).
fn need_relations(word: &str) -> &'static [&'static str] {
    match word {
        "bars" => &["open", "high", "low", "close", "volume"],
        "actions" => &["split", "dividend", "special_dividend", "delisted"],
        "listing" => &["listed", "ticker", "usable"],
        "lists" => &["member", "classification"],
        "series" => &["value"],
        "sessions" => &["session"],
        "point_value" => &["point_value"],
        "tick" => &["tick"],
        "industry" => &["industry"],
        "commission" => &["commission"],
        _ => &[],
    }
}

/// The program's demand as the kernel sends it (D-7.1). One need per need
/// its data block writes, naming the stored relations the need admits that
/// the program holds as primitives, with the calendar and first time it
/// asks for and the attributes their versions must carry (K-3.2:
/// `reviewed = complete` for a `complete` need); `require reviewed` asks
/// every version for a `reviewed` attribute (an empty value: any). A
/// relation the store has no schema for is named in the program's class,
/// so that the resolver refuses it by name.
pub fn demand_of(prog: &Program, stored_name: &dyn Fn(&str) -> Option<String>, source: Option<&str>) -> Demand {
    let d = &prog.demand;
    let mut needs = Vec::new();
    let mut need = |word: &str, label: String, calendar: Option<String>, from: Option<i64>, complete: bool| {
        let relations: Vec<String> = need_relations(word)
            .iter()
            .filter(|n| matches!(prog.relations.get(**n).map(|s| &s.kind), Some(Kind::Primitive { .. })))
            .map(|n| stored_name(n).unwrap_or_else(|| format!("{}.{}", prog.class, n)))
            .collect();
        if relations.is_empty() {
            return;
        }
        needs.push(Need {
            relations,
            calendar,
            from,
            to: None,
            scope: None,
            attributes: complete.then(|| {
                vec![Attribute {
                    key: "reviewed".into(),
                    value: "complete".into(),
                }]
            }),
            label: Some(label),
            optional: false,
        });
    };
    let done = |complete: bool| if complete { " complete" } else { "" };
    if let Some(r) = d.bars {
        let label = format!(
            "bars {}{}{}",
            r,
            d.bars_from.map(|t| format!(" from {}", time::format_timestamp(t))).unwrap_or_default(),
            done(d.bars_complete)
        );
        need("bars", label, Some(r.to_string().trim_start_matches('@').to_string()), d.bars_from, d.bars_complete);
    }
    if d.actions {
        need("actions", "actions".into(), None, None, false);
    }
    if d.listing {
        need("listing", "listing".into(), None, None, false);
    }
    if !d.lists.is_empty() {
        let names: Vec<String> = d.lists.iter().map(|l| format!("\"{}\"", l)).collect();
        need("lists", format!("lists {}", names.join(", ")), None, None, false);
    }
    if !d.series.is_empty() {
        let names: Vec<String> = d.series.iter().map(|(n, r)| format!("\"{}\"{}", n, r.map(|r| format!(" {}", r)).unwrap_or_default())).collect();
        need("series", format!("series {}{}", names.join(", "), done(d.series_complete)), None, None, d.series_complete);
    }
    if d.sessions {
        need("sessions", "sessions".into(), None, None, false);
    }
    if d.point_value {
        need("point_value", "point_value".into(), None, None, false);
    }
    if d.tick {
        need("tick", "tick".into(), None, None, false);
    }
    if d.industry {
        need("industry", "industry".into(), None, None, false);
    }
    if d.commission {
        need("commission", "commission".into(), None, None, false);
    }
    // What the executor reads where the store holds it (K-5.4, K-5.6): a
    // future's settlement prices, a source's published margins.
    for rel in ["settlement", "margin"] {
        if matches!(prog.relations.get(rel).map(|s| &s.kind), Some(Kind::Primitive { .. })) {
            needs.push(Need {
                relations: vec![stored_name(rel).unwrap_or_else(|| format!("{}.{}", prog.class, rel))],
                calendar: None,
                from: None,
                to: None,
                scope: None,
                attributes: None,
                label: Some(format!("{} where held", rel)),
                optional: true,
            });
        }
    }
    // A future's point value by day, which the simulator values a position
    // at (ERRATA E-240): asked where held when the data block does not ask
    // for it, and not in scope for the rules.
    if prog.class == "future" && !d.point_value {
        if let Some(rel) = stored_name("point_value") {
            needs.push(Need {
                relations: vec![rel],
                calendar: None,
                from: None,
                to: None,
                scope: None,
                attributes: None,
                label: Some("point_value where held".into()),
                optional: true,
            });
        }
    }
    let prefer = match d.prefer.as_str() {
        "base finest" => Preference {
            kind: PreferenceKind::Finest,
            version: None,
        },
        p if p.starts_with("version ") => Preference {
            kind: PreferenceKind::Version,
            version: Some(p["version ".len()..].to_string()),
        },
        _ => Preference {
            kind: PreferenceKind::Latest,
            version: None,
        },
    };
    // A chain's quotes, and its greeks under `greeks data` (K-5.5.6).
    let mut chain_relations = vec!["quote"];
    if prog.exec.greeks.as_deref() == Some("data") {
        chain_relations.push("greeks");
    }
    let dynamic: Vec<DynamicNeed> = d
        .chains
        .iter()
        .flat_map(|c| chain_relations.iter().map(move |r| (c, *r)))
        .map(|(c, r)| DynamicNeed {
            relation: stored_name(r).unwrap_or_else(|| format!("option.{}", r)),
            underlying: 0,
            underlying_symbol: Some(c.underlying.clone()),
            filters: Some(Box::new(chain_filters(c))),
            spot_relation: Some(stored_name(&c.spot).unwrap_or_else(|| c.spot.clone())),
            // The spot is the relation's price: its first value argument.
            spot_column: prog
                .relations
                .get(&c.spot)
                .and_then(|s| s.args.iter().find(|a| matches!(a.ty, crate::ir::Ty::Quantity(_))).map(|a| a.name.clone())),
            horizon: None,
        })
        .collect();
    Demand {
        class: prog.class.clone(),
        needs: Some(needs),
        require: d.require_reviewed.then(|| {
            vec![Attribute {
                key: "reviewed".into(),
                value: String::new(),
            }]
        }),
        prefer: Some(
            std::iter::once(prefer)
                .chain(source.map(|s| Preference {
                    kind: PreferenceKind::Source,
                    version: Some(s.to_string()),
                }))
                .collect(),
        ),
        budget: Some(Box::new(Budget {
            money: d.budget.as_ref().and_then(|b| b.money).unwrap_or(0.0),
            bytes: d.budget.as_ref().and_then(|b| b.bytes).map(|x| x as i64),
            requests: d.budget.as_ref().and_then(|b| b.requests).map(|x| x as i64),
            seconds: d.budget.as_ref().and_then(|b| b.seconds),
        })),
        dynamic: (!dynamic.is_empty()).then_some(dynamic),
        point: None,
    }
}

/// A chain need's filters as the data layer's chain query takes them.
pub fn chain_filters(c: &crate::check::ChainSpec) -> ChainFilters {
    ChainFilters {
        expiry_from: Some(Box::new(wire_duration(&c.expiry.0))),
        expiry_to: Some(Box::new(wire_duration(&c.expiry.1))),
        moneyness_lo: Some(c.moneyness.0),
        moneyness_hi: Some(c.moneyness.1),
        right: c.right.clone(),
        style: None,
        strike_lo: None,
        strike_hi: None,
        min_open_interest: None,
    }
}

fn wire_duration(d: &crate::ir::Duration) -> abt_wire::generated::abt::wire::Duration {
    abt_wire::generated::abt::wire::Duration {
        months: d.months,
        days: d.days,
        nanos: d.nanos,
    }
}

/// The preconditions on a binding that warn (K-3.2): a version no reviewer
/// vouched for, admitted by `allow unreviewed` (warned on every run, V-3.11);
/// a span that starts after the need's `from`, so the first decisions read
/// less history than the program asked for.
fn binding_warnings(prog: &Program, steps: &[PlanStep]) -> Vec<RunWarning> {
    let mut out = Vec::new();
    let reviewed = |s: &PlanStep| s.attributes.iter().flatten().any(|a| a.key == "reviewed");
    let unreviewed: Vec<String> = steps.iter().filter(|s| !reviewed(s)).map(|s| format!("{} ({})", s.relation, s.source)).collect();
    if !prog.demand.require_reviewed && !unreviewed.is_empty() {
        out.push(RunWarning {
            bias: "unreviewed data".into(),
            message: format!(
                "the program allows unreviewed data, and no reviewer vouched for {}: a gap in them may be missing data rather than an instrument that did not trade",
                unreviewed.join(", ")
            ),
        });
    }
    if let Some(from) = prog.demand.bars_from {
        let late: Vec<String> = steps
            .iter()
            .filter(|s| matches!(short(&s.relation), "open" | "high" | "low" | "close" | "volume"))
            .filter_map(|s| s.from.filter(|f| *f > from).map(|f| (s.relation.clone(), f)))
            .map(|(r, f)| format!("{} from {}", r, time::format_timestamp(f)))
            .collect();
        if !late.is_empty() {
            out.push(RunWarning {
                bias: "warm-up".into(),
                message: format!(
                    "the data block needs bars from {}, and the binding holds {}: the first decisions read less history than the program asks for",
                    time::format_timestamp(from),
                    late.join(", ")
                ),
            });
        }
    }
    out
}

/// The instant a calendar label's bucket closes (E-13): the base bar's
/// close, the label itself on a calendar labelled at its close.
pub fn barrier_at(prog: &Program, label: i64) -> i64 {
    time::bucket_range(prog.base, label).1.max(label)
}

/// The calendars the fold receives barriers on, finer first and the decision
/// calendar last (E-13), with every label and its instant.
pub fn calendars(k: &Kernel) -> Vec<(Cal, Vec<i64>)> {
    let mut needed: Vec<Cal> = k.schedule.keys().cloned().collect();
    for c in [Cal::Base, k.prog.decision_cal.clone()] {
        if !needed.contains(&c) {
            needed.push(c);
        }
    }
    needed.sort();
    let d = k.prog.decision_cal.clone();
    needed.retain(|c| *c != d);
    needed.push(d);
    needed
        .into_iter()
        .map(|c| (c.clone(), k.schedule.get(&c).map(|s| s.iter().copied().collect()).unwrap_or_default()))
        .collect()
}

/// The schema of the kernel's calendar labels under its namespace.
fn calendar_schema(run: &str) -> RelationSchema {
    let col = |name: &str, ty: ColumnType, role: Role| ColumnSpec {
        name: name.to_string(),
        ty,
        role,
        dimension: None,
    };
    RelationSchema {
        name: format!("kernel.{}.calendar_label", run),
        class: "kernel".to_string(),
        columns: vec![
            col("calendar", ColumnType::Label, Role::Entity),
            col("label", ColumnType::Time, Role::EventTime),
            col("at", ColumnType::Time, Role::Value),
            col("r", ColumnType::Time, Role::ReceiptTime),
        ],
        calendar: None,
        constraints: None,
        attributes: None,
        schema_version: Some("1.0".to_string()),
    }
}

/// The stream a kernel folds over: its relations, its calendars' labels put
/// under the run's namespace, its calendars in barrier order.
pub fn stream_spec(k: &Kernel, bound: &Bound, client: &DataClient, run: &str) -> Result<(StreamSpec, BTreeMap<String, Cal>), RunError> {
    let cals = calendars(k);
    let mut names = Vec::new();
    let mut cal_of = BTreeMap::new();
    let (mut c_col, mut l_col, mut a_col) = (Vec::new(), Vec::new(), Vec::new());
    for (cal, labels) in &cals {
        let name = cal.to_string();
        for &l in labels {
            c_col.push(name.clone());
            l_col.push(l);
            a_col.push(barrier_at(k.prog, l));
        }
        cal_of.insert(name.clone(), cal.clone());
        names.push(name);
    }
    let mut relations: Vec<VersionRef> = Vec::new();
    let pairs: BTreeMap<String, String> = bound.binding.pairs.clone().unwrap_or_default().into_iter().map(|p| (p.relation, p.version)).collect();
    // The stream carries the primitives the run reads and no other
    // (06-performance 3.3, E-127): a bound relation nothing names is left
    // in the data layer.
    let read = k.read_relations();
    for (name, (stored_rel, _)) in &bound.stored {
        if k.relation_id(name).is_some_and(|r| k.is_primitive(r) && read.contains(&r)) {
            relations.push(VersionRef {
                relation: stored_rel.clone(),
                version: pairs[stored_rel].clone(),
            });
        }
    }
    if !c_col.is_empty() {
        let schema = calendar_schema(run);
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("calendar", DataType::Utf8, false),
                Field::new("label", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
                Field::new("at", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
            ])),
            vec![
                Arc::new(StringArray::from(c_col)) as ArrayRef,
                Arc::new(TimestampNanosecondArray::from(l_col)),
                Arc::new(TimestampNanosecondArray::from(a_col)),
            ],
        )
        .map_err(|e| RunError::Internal(e.to_string()))?;
        let version = client.put(schema.clone(), &[batch])?;
        relations.push(VersionRef { relation: schema.name, version });
    }
    Ok((
        StreamSpec {
            relations: Some(relations),
            binding: None,
            calendars: Some(names),
            receipt_filter: None,
            clock: abt_wire::generated::abt::wire::ClockSource::Replay,
            session: None,
            entities: scope_entities(k.prog, bound),
            from: None,
            whole: None,
            counted: None,
            levels: None,
            covers: None,
        },
        cal_of,
    ))
}

/// The current version of a relation, from the data layer's statistics.
fn current_version(client: &DataClient, relation: &str) -> Result<Option<String>, RunError> {
    Ok(current_version_source(client, relation)?.map(|(v, _)| v))
}

/// A relation's current version and the source it was put under.
fn current_version_source(client: &DataClient, relation: &str) -> Result<Option<(String, String)>, RunError> {
    for b in client.stats()? {
        let (rel, version, source, current) = (
            strings(col(&b, "relation")?)?,
            strings(col(&b, "version")?)?,
            strings(col(&b, "source")?)?,
            col(&b, "current")?.as_boolean().clone(),
        );
        for i in 0..b.num_rows() {
            if rel[i].as_deref() == Some(relation) && current.value(i) {
                return Ok(version[i].clone().map(|v| (v, source[i].clone().unwrap_or_default())));
            }
        }
    }
    Ok(None)
}

/// The session a recorded run read: the source its recorded clock
/// (`kernel.<run>.clock`) was put under (A-D56); `None` for a run that
/// recorded no stream (`recorded_clock` refuses it, after the mode checks).
pub fn recorded_session(client: &DataClient, run: &str) -> Result<Option<String>, RunError> {
    Ok(current_version_source(client, &format!("kernel.{}.clock", run))?.map(|(_, source)| source).filter(|s| !s.is_empty()))
}

/// The labels of a clock relation's calendar (`base`), read at its current
/// version.
fn clock_labels(client: &DataClient, relation: &str, calendar: &str) -> Result<BTreeSet<i64>, RunError> {
    let view = View {
        versions: None,
        binding: None,
        as_of_seq: None,
    };
    let mut out = BTreeSet::new();
    let form = QueryForm::Scan(Box::new(Scan {
        relation: relation.to_string(),
        t0: i64::MIN,
        t1: i64::MAX,
        predicate: None,
        columns: None,
    }));
    for b in client.query(&view, form)? {
        let cals = strings(col(&b, "calendar")?)?;
        let labels = times(col(&b, "label")?);
        for i in 0..b.num_rows() {
            if cals[i].as_deref() == Some(calendar) {
                out.extend(labels[i]);
            }
        }
    }
    Ok(out)
}

/// The bars a live session plans (`live.<session>.plan`, D-5.2 live): a
/// live-sim run's base bars, which its data does not hold yet.
pub fn session_bars(client: &DataClient, session: &str) -> Result<BTreeSet<i64>, RunError> {
    let bars = clock_labels(client, &format!("live.{}.plan", session), "base")?;
    if bars.is_empty() {
        return Err(RunError::Config(format!("the live session `{}` plans no bar (live.{}.plan)", session, session)));
    }
    Ok(bars)
}

/// The clock a live-sim run's stream recorded (`kernel.<run>.clock`, D-5.5)
/// and its base bars: what a replay of that run reads.
pub fn recorded_clock(client: &DataClient, run: &str) -> Result<(VersionRef, BTreeSet<i64>), RunError> {
    let relation = format!("kernel.{}.clock", run);
    let version = current_version(client, &relation)?.ok_or_else(|| RunError::Config(format!("the run `{}` recorded no live stream ({})", run, relation)))?;
    let bars = clock_labels(client, &relation, "base")?;
    Ok((VersionRef { relation, version }, bars))
}

/// A stream spec reading a recorded clock in place of the run's own.
pub fn with_recorded_clock(spec: &mut StreamSpec, clock: VersionRef) {
    let mut relations: Vec<VersionRef> = spec.relations.take().unwrap_or_default().into_iter().filter(|v| !v.relation.ends_with(".calendar_label")).collect();
    relations.push(clock);
    spec.relations = Some(relations);
}

/// How an event batch's columns become a kernel tuple of one relation.
struct Converter {
    rel: usize,
    /// Per argument: the key, or a column of the batch with its kind.
    args: Vec<Option<(usize, Ty)>>,
    /// A column whose null leaves the row out: a delivered answer's value,
    /// null where the window has no value (ERRATA E-157).
    required: Option<usize>,
}

/// An event of the stream, as the fold takes it: a barrier with the instant
/// it was emitted at (its bucket's end in replay, D-5.1; the clock's instant
/// in a live stream, after the grace).
#[derive(Clone, Debug)]
pub enum StreamEvent {
    Tuple {
        seq: u64,
        rel: usize,
        key: i64,
        r: i64,
        tuple: Tuple,
    },
    Barrier {
        seq: u64,
        cal: Cal,
        label: i64,
        at: i64,
    },
    /// A tuple only the stream of a session on levels carries (08-levels,
    /// L-10; ERRATA E-226), of the relation `rel` it belongs to.
    Session {
        seq: u64,
        rel: usize,
        key: i64,
        r: i64,
        kind: SessionTuple,
        tuple: Tuple,
    },
}

/// What a session's stream carries besides a relation's own tuples and
/// its levels' rows (08-levels, L-10.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionTuple {
    /// A covered relation's row received after its bucket's barrier: the
    /// late row itself, where it stands in the order. It is logged and
    /// what was derived from its bar on is made again; the fold keeps it
    /// not, its bucket's level or rows following it.
    Late,
    /// A row of a bucket the stream answers with its rows, no level being
    /// exact for it: kept as the relation's own.
    Row,
    /// A level's row without a value: the level of that instrument's
    /// bucket is withdrawn (`tuple` holds the instrument), its rows
    /// following.
    Gone,
}

/// The levels a session's run reads (08-levels, L-10): those its live
/// stream makes under the run's namespace, or those the stream of the run
/// it replays made, under that run's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionLevels {
    Live(String),
    Recorded(String),
}

impl SessionLevels {
    fn run(&self) -> &str {
        match self {
            SessionLevels::Live(run) | SessionLevels::Recorded(run) => run,
        }
    }
}

/// Turns event batches into the fold's events: relation columns into the
/// kernel's tuples, instrument ids into the kernel's symbols, label codes
/// into its labels.
pub struct Decoder {
    converters: HashMap<String, Converter>,
    cal_of: BTreeMap<String, Cal>,
    entity_syms: super::hash::FxHashMap<u64, Sym>,
    label_syms: HashMap<String, Sym>,
}

/// An argument of a relation's tuples in one event batch: the tuple's key,
/// or the batch's column as the type the argument reads it at, found once
/// for the batch.
enum Cell<'a> {
    Key,
    Entity(&'a arrow::array::UInt64Array),
    /// A label column: its codes, their texts, and the kernel's label of
    /// each code met in the batch (a text is looked up once a batch, not
    /// once a row).
    Label {
        codes: &'a arrow::array::UInt32Array,
        texts: &'a StringArray,
        syms: super::hash::FxHashMap<u32, Sym>,
    },
    Time(&'a TimestampNanosecondArray),
    Count(&'a Int64Array),
    CountOfNumber(&'a Float64Array),
    /// A number, a null one read as NaN when `nan` (E-71).
    Number {
        values: &'a Float64Array,
        nan: bool,
    },
    NumberOfCount {
        values: &'a Int64Array,
        nan: bool,
    },
    /// A column stored as another type than its argument's readers know:
    /// read a cell at a time, as `Decoder::value` reads it.
    Other(&'a ArrayRef, Ty),
}

impl<'a> Cell<'a> {
    fn of(column: &'a ArrayRef, ty: &Ty) -> Cell<'a> {
        let nan = matches!(ty, Ty::Quantity(_) | Ty::IntLit);
        let typed = match ty {
            Ty::Entity => column.as_primitive_opt::<arrow::datatypes::UInt64Type>().map(Cell::Entity),
            Ty::Label => column.as_dictionary_opt::<UInt32Type>().and_then(|d| {
                d.values().as_string_opt::<i32>().map(|texts| Cell::Label {
                    codes: d.keys(),
                    texts,
                    syms: Default::default(),
                })
            }),
            Ty::Timestamp => column.as_primitive_opt::<arrow::datatypes::TimestampNanosecondType>().map(Cell::Time),
            Ty::Count => match column.data_type() {
                DataType::Int64 => column.as_primitive_opt::<arrow::datatypes::Int64Type>().map(Cell::Count),
                _ => column.as_primitive_opt::<arrow::datatypes::Float64Type>().map(Cell::CountOfNumber),
            },
            _ => match column.data_type() {
                DataType::Int64 => column.as_primitive_opt::<arrow::datatypes::Int64Type>().map(|values| Cell::NumberOfCount { values, nan }),
                _ => column.as_primitive_opt::<arrow::datatypes::Float64Type>().map(|values| Cell::Number { values, nan }),
            },
        };
        typed.unwrap_or_else(|| Cell::Other(column, ty.clone()))
    }
}

/// What one batch's rows of a relation become: the kernel's relation and
/// its arguments' cells, and the column whose null leaves a row out.
struct Tuples<'a> {
    rel: usize,
    cells: Vec<Cell<'a>>,
    required: Option<&'a ArrayRef>,
}

impl Decoder {
    pub fn new(k: &Kernel, bound: &Bound, cal_of: BTreeMap<String, Cal>) -> Decoder {
        let mut entity_syms = super::hash::FxHashMap::default();
        for (bound_sym, id) in bound.ids.iter().enumerate() {
            entity_syms.insert(*id, k.remap_syms[bound_sym]);
        }
        let label_syms = k.labels.names().iter().enumerate().map(|(i, n)| (n.clone(), i as Sym)).collect();
        Decoder {
            converters: HashMap::new(),
            cal_of,
            entity_syms,
            label_syms,
        }
    }

    fn converter(&mut self, k: &Kernel, bound: &Bound, batch: &RecordBatch, stored_rel: &str) -> Option<&Converter> {
        if !self.converters.contains_key(stored_rel) {
            // A delivered answer (ERRATA E-157): its instrument, its label
            // as the key, and its value, a count's as the count it is; then,
            // when a count shares the answer (E-159), the window's row count.
            let readers: Vec<&super::pushdown::Pushed> = k
                .pushed
                .values()
                .filter(|p| p.delivered.as_ref().is_some_and(|d| d.relation == stored_rel))
                .map(|p| p.as_ref())
                .collect();
            if let Some(d) = readers.first().and_then(|p| p.delivered.as_ref()) {
                let reads = |column: usize, count: bool| readers.iter().any(|p| p.count == count && p.delivered.as_ref().is_some_and(|d| d.column == column));
                let schema = batch.schema();
                let index = |column: &str| schema.index_of(&format!("{}.{}", stored_rel, column)).ok();
                let entity = index("entity")?;
                let (value, ty) = if reads(2, true) { (index("count")?, Ty::Count) } else { (index("value")?, Ty::scalar()) };
                let mut args = vec![Some((entity, Ty::Entity)), None, Some((value, ty))];
                if reads(3, true) {
                    args.push(Some((index("count")?, Ty::Count)));
                }
                self.converters.insert(
                    stored_rel.to_string(),
                    Converter {
                        rel: d.rel,
                        args,
                        required: Some(value),
                    },
                );
                return self.converters.get(stored_rel);
            }
            // A bar level's answer no literal reads (ERRATA E-222): its
            // instrument, its label as the key, and its value.
            if let Some(&(_, rel)) = k.level_objects.iter().find(|(object, _)| object == stored_rel) {
                let schema = batch.schema();
                let index = |column: &str| schema.index_of(&format!("{}.{}", stored_rel, column)).ok();
                let (entity, value) = (index("entity")?, index("value")?);
                self.converters.insert(
                    stored_rel.to_string(),
                    Converter {
                        rel,
                        args: vec![Some((entity, Ty::Entity)), None, Some((value, Ty::scalar()))],
                        required: Some(value),
                    },
                );
                return self.converters.get(stored_rel);
            }
            // The rows of a session's bucket without a level are the
            // covered relation's own, under the name the stream put them
            // (08-levels, L-10.3).
            let name = match k.rows_objects.iter().find(|(object, _)| object == stored_rel) {
                Some((_, name)) => name.clone(),
                None => bound.stored.iter().find(|(_, (s, _))| s == stored_rel).map(|(n, _)| n.clone())?,
            };
            let rel = k.relation_id(&name)?;
            let sig = &k.prog.relations[&name];
            let key = sig.key_pos()?;
            let schema = batch.schema();
            let args = sig
                .args
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    if i == key {
                        None
                    } else {
                        schema.index_of(&format!("{}.{}", stored_rel, a.name)).ok().map(|c| (c, a.ty.clone()))
                    }
                })
                .collect();
            self.converters.insert(stored_rel.to_string(), Converter { rel, args, required: None });
        }
        self.converters.get(stored_rel)
    }

    /// The events of a batch, in order. A relation's converter and its
    /// columns' types are found once for the batch (at its first tuple, as
    /// the converter always was), so a tuple costs neither a copy of its
    /// relation's name nor a lookup by it nor a copy of its arguments' plan
    /// (E-139): the stream of a book run carries some sixty million.
    pub fn events(&mut self, k: &mut Kernel, bound: &Bound, b: &RecordBatch) -> Result<Vec<StreamEvent>, RunError> {
        let bad = |m: &str| RunError::Internal(format!("an event batch {}", m));
        let stamps = |name: &str, missing: &str| {
            b.column_by_name(name)
                .map(|c| c.as_primitive::<arrow::datatypes::TimestampNanosecondType>())
                .ok_or_else(|| bad(missing))
        };
        let seq = b.column_by_name("seq").ok_or_else(|| bad("without seq"))?.as_primitive::<arrow::datatypes::UInt64Type>();
        let kind = b.column_by_name("kind").ok_or_else(|| bad("without kind"))?.as_dictionary::<arrow::datatypes::UInt8Type>();
        // Per kind of the batch's dictionary: a tuple, a barrier, or an
        // event the fold does not read.
        let kinds: Vec<Option<bool>> = strings(kind.values())?
            .iter()
            .map(|name| match name.as_deref() {
                Some("tuple") => Some(true),
                Some("barrier") => Some(false),
                _ => None,
            })
            .collect();
        let relation = b.column_by_name("relation").ok_or_else(|| bad("without relation"))?.as_dictionary::<UInt32Type>();
        let rel_names = strings(relation.values())?;
        let (t, r) = (stamps("t", "without t")?, stamps("r", "without r")?);
        let calendar = b.column_by_name("calendar").ok_or_else(|| bad("without calendar"))?.as_dictionary::<UInt32Type>();
        let cal_names = strings(calendar.values())?;
        let (label, at) = (stamps("label", "without label")?, stamps("at", "without at")?);
        let stamp = |a: &TimestampNanosecondArray, i: usize| (!a.is_null(i)).then(|| a.value(i));
        // Per relation of the batch's dictionary: not met yet, not a
        // relation the kernel reads, or its tuples' plan.
        let mut tuples: Vec<Option<Option<Tuples<'_>>>> = rel_names.iter().map(|_| None).collect();
        let mut out = Vec::with_capacity(b.num_rows());
        for i in 0..b.num_rows() {
            let s = seq.value(i);
            match kinds[kind.keys().value(i) as usize] {
                Some(true) => {
                    let code = relation.keys().value(i) as usize;
                    let Some(stored_rel) = rel_names.get(code).and_then(|n| n.as_deref()) else { continue };
                    let (key, rt) = (stamp(t, i).ok_or_else(|| bad("tuple without t"))?, stamp(r, i).unwrap_or(i64::MIN));
                    let plan = match &mut tuples[code] {
                        Some(plan) => plan,
                        unmet => unmet.insert(self.converter(k, bound, b, stored_rel).map(|conv| Tuples {
                            rel: conv.rel,
                            cells: conv.args.iter().map(|a| a.as_ref().map_or(Cell::Key, |(c, ty)| Cell::of(b.column(*c), ty))).collect(),
                            required: conv.required.map(|c| b.column(c)),
                        })),
                    };
                    let Some(plan) = plan else { continue };
                    if plan.required.is_some_and(|c| c.is_null(i)) {
                        // A session's level row without a value withdraws
                        // the level of its instrument's bucket (L-10.3).
                        if k.session_levels {
                            let mut tuple: Tuple = smallvec::SmallVec::with_capacity(1);
                            if let Some(cell) = plan.cells.first_mut() {
                                tuple.push(self.cell(k, cell, i, key)?);
                            }
                            out.push(StreamEvent::Session {
                                seq: s,
                                rel: plan.rel,
                                key,
                                r: rt,
                                kind: SessionTuple::Gone,
                                tuple,
                            });
                        }
                        continue;
                    }
                    let mut tuple: Tuple = smallvec::SmallVec::with_capacity(plan.cells.len());
                    for cell in &mut plan.cells {
                        tuple.push(self.cell(k, cell, i, key)?);
                    }
                    let rel = plan.rel;
                    out.push(match k.session_levels.then(|| k.session_kind(stored_rel)).flatten() {
                        Some(kind) => StreamEvent::Session { seq: s, rel, key, r: rt, kind, tuple },
                        None => StreamEvent::Tuple { seq: s, rel, key, r: rt, tuple },
                    });
                }
                Some(false) => {
                    let name = cal_names
                        .get(calendar.keys().value(i) as usize)
                        .and_then(|n| n.as_deref())
                        .ok_or_else(|| bad("barrier without a calendar"))?;
                    let cal = self.cal_of.get(name).cloned().ok_or_else(|| bad("barrier of an unknown calendar"))?;
                    let l = stamp(label, i).ok_or_else(|| bad("barrier without a label"))?;
                    out.push(StreamEvent::Barrier {
                        seq: s,
                        cal,
                        label: l,
                        at: stamp(at, i).unwrap_or(l),
                    });
                }
                None => {}
            }
        }
        Ok(out)
    }

    /// Row `i` of an argument's cell as the kernel's value: what `value`
    /// gives for the column and the argument's type.
    fn cell(&mut self, k: &mut Kernel, cell: &mut Cell<'_>, i: usize, key: i64) -> Result<Value, RunError> {
        let null = || RunError::Internal("a null in a stored relation's column the kernel reads".into());
        Ok(match cell {
            Cell::Key => Value::Time(key),
            Cell::Entity(ids) => {
                if ids.is_null(i) {
                    return Err(null());
                }
                let id = ids.value(i);
                Value::Equity(*self.entity_syms.get(&id).ok_or_else(|| RunError::Internal(format!("instrument {} is not in the binding", id)))?)
            }
            Cell::Label { codes, texts, syms } => {
                if codes.is_null(i) {
                    return Err(null());
                }
                let code = codes.value(i);
                let sym = match syms.get(&code) {
                    Some(&s) => s,
                    None => {
                        let text = texts.value(code as usize);
                        let s = match self.label_syms.get(text) {
                            Some(&s) => s,
                            None => {
                                let s = k.labels.intern(text);
                                self.label_syms.insert(text.to_string(), s);
                                s
                            }
                        };
                        syms.insert(code, s);
                        s
                    }
                };
                Value::Label(sym)
            }
            Cell::Time(times) => {
                if times.is_null(i) {
                    return Err(null());
                }
                Value::Time(times.value(i))
            }
            Cell::Count(counts) => {
                if counts.is_null(i) {
                    return Err(null());
                }
                Value::Count(counts.value(i))
            }
            Cell::CountOfNumber(numbers) => {
                if numbers.is_null(i) {
                    return Err(null());
                }
                Value::Count(numbers.value(i) as i64)
            }
            Cell::Number { values, nan } => match (values.is_null(i), *nan) {
                (false, _) => Value::Num(values.value(i)),
                (true, true) => Value::Num(f64::NAN),
                (true, false) => return Err(null()),
            },
            Cell::NumberOfCount { values, nan } => match (values.is_null(i), *nan) {
                (false, _) => Value::Num(values.value(i) as f64),
                (true, true) => Value::Num(f64::NAN),
                (true, false) => return Err(null()),
            },
            Cell::Other(column, ty) => self.value(k, column, i, ty)?,
        })
    }

    /// `events` with every tuple's relation looked up by its name and every
    /// cell's type found at the cell, as before E-139: what `events` is
    /// held equal to (`tests/fold.rs`).
    pub fn events_by_cell(&mut self, k: &mut Kernel, bound: &Bound, b: &RecordBatch) -> Result<Vec<StreamEvent>, RunError> {
        let bad = |m: &str| RunError::Internal(format!("an event batch {}", m));
        let seq = b.column_by_name("seq").ok_or_else(|| bad("without seq"))?.as_primitive::<arrow::datatypes::UInt64Type>().clone();
        let kind = b.column_by_name("kind").ok_or_else(|| bad("without kind"))?.as_dictionary::<arrow::datatypes::UInt8Type>().clone();
        let kinds = strings(kind.values())?;
        let relation = b.column_by_name("relation").ok_or_else(|| bad("without relation"))?.as_dictionary::<UInt32Type>().clone();
        let rel_names = strings(relation.values())?;
        let t = times(b.column_by_name("t").ok_or_else(|| bad("without t"))?);
        let r = times(b.column_by_name("r").ok_or_else(|| bad("without r"))?);
        let calendar = b.column_by_name("calendar").ok_or_else(|| bad("without calendar"))?.as_dictionary::<UInt32Type>().clone();
        let cal_names = strings(calendar.values())?;
        let label = times(b.column_by_name("label").ok_or_else(|| bad("without label"))?);
        let at = times(b.column_by_name("at").ok_or_else(|| bad("without at"))?);
        let mut out = Vec::with_capacity(b.num_rows());
        for i in 0..b.num_rows() {
            let s = seq.value(i);
            match kinds[kind.keys().value(i) as usize].as_deref() {
                Some("tuple") => {
                    let Some(stored_rel) = rel_names.get(relation.keys().value(i) as usize).cloned().flatten() else {
                        continue;
                    };
                    let (key, rt) = (t[i].ok_or_else(|| bad("tuple without t"))?, r[i].unwrap_or(i64::MIN));
                    let Some(conv) = self.converter(k, bound, b, &stored_rel) else { continue };
                    let withdrawn = conv.required.is_some_and(|c| b.column(c).is_null(i));
                    if withdrawn && !k.session_levels {
                        continue;
                    }
                    let rel = conv.rel;
                    let args = conv.args.clone();
                    if withdrawn {
                        let mut tuple: Tuple = smallvec::SmallVec::with_capacity(1);
                        if let Some(Some((c, ty))) = args.first() {
                            tuple.push(self.value(k, b.column(*c), i, ty)?);
                        }
                        out.push(StreamEvent::Session {
                            seq: s,
                            rel,
                            key,
                            r: rt,
                            kind: SessionTuple::Gone,
                            tuple,
                        });
                        continue;
                    }
                    let mut tuple: Tuple = smallvec::SmallVec::with_capacity(args.len());
                    for a in &args {
                        let v = match a {
                            None => Value::Time(key),
                            Some((c, ty)) => self.value(k, b.column(*c), i, ty)?,
                        };
                        tuple.push(v);
                    }
                    out.push(match k.session_levels.then(|| k.session_kind(&stored_rel)).flatten() {
                        Some(kind) => StreamEvent::Session { seq: s, rel, key, r: rt, kind, tuple },
                        None => StreamEvent::Tuple { seq: s, rel, key, r: rt, tuple },
                    });
                }
                Some("barrier") => {
                    let name = cal_names.get(calendar.keys().value(i) as usize).cloned().flatten().ok_or_else(|| bad("barrier without a calendar"))?;
                    let cal = self.cal_of.get(&name).cloned().ok_or_else(|| bad("barrier of an unknown calendar"))?;
                    let l = label[i].ok_or_else(|| bad("barrier without a label"))?;
                    out.push(StreamEvent::Barrier {
                        seq: s,
                        cal,
                        label: l,
                        at: at[i].unwrap_or(l),
                    });
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn value(&mut self, k: &mut Kernel, c: &ArrayRef, i: usize, ty: &Ty) -> Result<Value, RunError> {
        let null = || RunError::Internal("a null in a stored relation's column the kernel reads".into());
        if c.is_null(i) {
            // A number the source does not carry reads as NaN (an ORATS
            // quote's last trade, a put's theta): ERRATA E-71.
            return match ty {
                Ty::Quantity(_) | Ty::IntLit => Ok(Value::Num(f64::NAN)),
                _ => Err(null()),
            };
        }
        Ok(match ty {
            Ty::Entity => {
                let id = c.as_primitive::<arrow::datatypes::UInt64Type>().value(i);
                Value::Equity(*self.entity_syms.get(&id).ok_or_else(|| RunError::Internal(format!("instrument {} is not in the binding", id)))?)
            }
            Ty::Label => {
                let d = c.as_dictionary::<UInt32Type>();
                let text = d.values().as_string::<i32>().value(d.keys().value(i) as usize);
                let sym = match self.label_syms.get(text) {
                    Some(&s) => s,
                    None => {
                        let s = k.labels.intern(text);
                        self.label_syms.insert(text.to_string(), s);
                        s
                    }
                };
                Value::Label(sym)
            }
            Ty::Timestamp => Value::Time(c.as_primitive::<arrow::datatypes::TimestampNanosecondType>().value(i)),
            Ty::Count => match c.data_type() {
                DataType::Int64 => Value::Count(c.as_primitive::<arrow::datatypes::Int64Type>().value(i)),
                _ => Value::Count(c.as_primitive::<arrow::datatypes::Float64Type>().value(i) as i64),
            },
            _ => match c.data_type() {
                DataType::Int64 => Value::Num(c.as_primitive::<arrow::datatypes::Int64Type>().value(i) as f64),
                _ => Value::Num(c.as_primitive::<arrow::datatypes::Float64Type>().value(i)),
            },
        })
    }
}

/// The run's id (Definition A-4.1, A-6): BLAKE3 over the canonical form of
/// (H(P), β, π, mode), 64 hex digits. π is the plan step that asked for the
/// run; a run outside a plan has none, and its window, truncation and
/// bundle date stand in its place (ERRATA E-56).
pub fn run_id(program_hash: &str, binding_id: &str, step: &serde_json::Value, mode: &str) -> String {
    let v = serde_json::json!({"program": program_hash, "binding": binding_id, "step": step, "mode": mode});
    abt_wire::Hash::of(abt_wire::to_canonical_json(&v).expect("an identity is JSON").as_bytes()).hex()
}

/// π of a run outside a plan: what of its request, beyond the program and
/// the binding, changes what it decides: its window, truncation and bundle
/// date (E-56), the live session it reads or the recording it replays
/// (A-D55); none for a run over the whole stream.
pub fn run_step(cfg: &super::ExecConfig, to_seq: Option<u64>, horizon: Option<i64>, received_by: Option<i64>, session: Option<&str>, replay_of: Option<&str>) -> serde_json::Value {
    let fields = [
        ("start", cfg.start.map(|t| serde_json::json!(t))),
        ("end", cfg.end.map(|t| serde_json::json!(t))),
        ("as_of", cfg.as_of.map(|t| serde_json::json!(t))),
        ("to_seq", to_seq.map(|s| serde_json::json!(s))),
        ("horizon", horizon.map(|t| serde_json::json!(t))),
        ("received_by", received_by.map(|t| serde_json::json!(t))),
        ("fault", cfg.inject.as_ref().map(|(c, t)| serde_json::json!([c, t]))),
        ("mask", (!cfg.embargo_mask.is_empty()).then(|| serde_json::json!(cfg.embargo_mask))),
        ("session", session.map(|s| serde_json::json!(s))),
        ("replay_of", replay_of.map(|r| serde_json::json!(r))),
    ];
    let set: serde_json::Map<String, serde_json::Value> = fields.into_iter().filter_map(|(k, v)| v.map(|v| (k.to_string(), v))).collect();
    if set.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::Object(set)
    }
}

/// π of a run (Q-2.5): the plan step that asked for it, with what of the
/// request beyond the step changes what it decides; a run outside a plan
/// has `run_step`'s alone.
pub fn plan_step(
    step: Option<&serde_json::Value>,
    cfg: &super::ExecConfig,
    to_seq: Option<u64>,
    horizon: Option<i64>,
    received_by: Option<i64>,
    session: Option<&str>,
    replay_of: Option<&str>,
) -> serde_json::Value {
    let own = run_step(cfg, to_seq, horizon, received_by, session, replay_of);
    match (step, own) {
        (None, own) => own,
        (Some(pi), serde_json::Value::Object(extra)) => {
            let mut v = serde_json::Map::new();
            v.insert("plan_step".into(), pi.clone());
            v.extend(extra);
            serde_json::Value::Object(v)
        }
        (Some(pi), _) => serde_json::json!({ "plan_step": pi }),
    }
}

/// A dataset in memory as an adapter's keyed tables (E-34): its security
/// table, its contract terms, and each relation's rows with instruments
/// named by their keys and labels by their text, columns named as the
/// store's schema names them; a relation the store has no schema of is
/// refused.
#[allow(clippy::type_complexity)]
pub fn keyed_tables(ds: &Dataset, schema_of: &dyn Fn(&str) -> Option<RelationSchema>) -> Result<(RecordBatch, RecordBatch, Vec<(String, RecordBatch)>), String> {
    let ns = DataType::Timestamp(TimeUnit::Nanosecond, None);
    let securities = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("ticker", DataType::Utf8, false),
            Field::new("from", ns.clone(), false),
            Field::new("to", ns.clone(), true),
        ])),
        vec![
            Arc::new(StringArray::from(ds.securities.iter().map(|s| ds.symbols.name(s.id).to_string()).collect::<Vec<_>>())) as ArrayRef,
            Arc::new(StringArray::from(ds.securities.iter().map(|s| s.ticker.clone()).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(ds.securities.iter().map(|s| s.from).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(ds.securities.iter().map(|s| s.to).collect::<Vec<_>>())),
        ],
    )
    .map_err(|e| e.to_string())?;
    let contracts: Vec<(&Sym, &Contract)> = ds.contracts.iter().collect();
    let terms = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("class", DataType::Utf8, false),
            Field::new("multiplier", DataType::Float64, true),
            Field::new("commission_per_contract", DataType::Float64, true),
        ])),
        vec![
            Arc::new(StringArray::from(contracts.iter().map(|(s, _)| ds.symbols.name(**s).to_string()).collect::<Vec<_>>())) as ArrayRef,
            Arc::new(StringArray::from(contracts.iter().map(|(_, c)| if c.future { "future" } else { "equity" }).collect::<Vec<_>>())),
            Arc::new(Float64Array::from(contracts.iter().map(|(_, c)| Some(c.multiplier)).collect::<Vec<_>>())),
            Arc::new(Float64Array::from(contracts.iter().map(|(_, c)| c.commission_per_contract).collect::<Vec<_>>())),
        ],
    )
    .map_err(|e| e.to_string())?;
    let mut relations = Vec::new();
    for (name, tuples) in &ds.facts {
        let schema = schema_of(name).ok_or_else(|| format!("the data layer has no relation `{}` in the dataset's classes", name))?;
        let cols: Vec<&ColumnSpec> = schema.columns.iter().filter(|c| c.role != Role::ReceiptTime).collect();
        if let Some(tu) = tuples.iter().find(|tu| tu.len() != cols.len()) {
            return Err(format!("`{}` has {} columns in the data layer and a tuple of {} values", schema.name, cols.len(), tu.len()));
        }
        let mut fields = Vec::new();
        let mut arrays: Vec<ArrayRef> = Vec::new();
        for (i, c) in cols.iter().enumerate() {
            let (field, array): (Field, ArrayRef) = match c.ty {
                ColumnType::Entity => (
                    Field::new(&c.name, DataType::Utf8, true),
                    Arc::new(StringArray::from(tuples.iter().map(|tu| tu[i].as_equity().map(|s| ds.symbols.name(s).to_string())).collect::<Vec<_>>())),
                ),
                ColumnType::Label => (
                    Field::new(&c.name, DataType::Utf8, true),
                    Arc::new(StringArray::from(tuples.iter().map(|tu| ds.label_name(&tu[i]).map(str::to_string)).collect::<Vec<_>>())),
                ),
                ColumnType::Time => (
                    Field::new(&c.name, ns.clone(), true),
                    Arc::new(TimestampNanosecondArray::from(tuples.iter().map(|tu| tu[i].as_time()).collect::<Vec<_>>())),
                ),
                ColumnType::Count => (
                    Field::new(&c.name, DataType::Int64, true),
                    Arc::new(Int64Array::from(
                        tuples
                            .iter()
                            .map(|tu| match &tu[i] {
                                Value::Count(n) => Some(*n),
                                v => v.as_f64().map(|x| x as i64),
                            })
                            .collect::<Vec<_>>(),
                    )),
                ),
                _ => (
                    Field::new(&c.name, DataType::Float64, true),
                    Arc::new(Float64Array::from(
                        tuples
                            .iter()
                            .map(|tu| match &tu[i] {
                                Value::Count(n) => Some(*n as f64),
                                v => v.as_f64(),
                            })
                            .collect::<Vec<_>>(),
                    )),
                ),
            };
            fields.push(field);
            arrays.push(array);
        }
        // The receipt time: what the dataset records, else the event time.
        if let (Some(avail), Some(rc)) = (ds.availability_of(name), schema.columns.iter().find(|c| c.role == Role::ReceiptTime)) {
            let key = cols.iter().position(|c| c.role == Role::EventTime).unwrap_or(0);
            fields.push(Field::new(&rc.name, ns.clone(), false));
            arrays.push(Arc::new(TimestampNanosecondArray::from(
                tuples
                    .iter()
                    .enumerate()
                    .map(|(i, tu)| {
                        let t = tu[key].as_time().unwrap_or(i64::MIN);
                        avail.get(i).copied().filter(|a| *a != i64::MIN).unwrap_or(t).max(t)
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).map_err(|e| e.to_string())?;
        relations.push((schema.name.clone(), batch));
    }
    Ok((securities, terms, relations))
}

/// The store's schema of a dataset relation of `class`: the class's own,
/// else the one class that has it (the series class's `value`).
pub fn schema_in(schemas: &[RelationSchema], class: &str, name: &str) -> Option<RelationSchema> {
    let own = format!("{}.{}", class, name);
    if let Some(s) = schemas.iter().find(|s| s.name == own) {
        return Some(s.clone());
    }
    if let Some(s) = borrowed(class, name).and_then(|b| schemas.iter().find(|s| s.name == b)) {
        return Some(s.clone());
    }
    let mut others = schemas
        .iter()
        .filter(|s| short(&s.name) == name && s.name.contains('.') && matches!(s.class.as_str(), "equity" | "future" | "option" | "series"));
    let first = others.next().cloned();
    first.filter(|_| others.next().is_none())
}
