//! `super db manage` (Go's `cmd/super/db/manage` and
//! `cmd/super/db/internal/dbmanage`): compact the data objects of a
//! database's tables, once or, with `-monitor`, every `-interval`.
//!
//! Each compaction is a commit of its own, so stopping `manage` (SIGINT
//! or SIGTERM) between or during compactions leaves every table at a
//! commit: a compaction in progress is abandoned without a commit.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use superdb_compiler::srcfiles::plain;
use superdb_dag::{Nulls, Uuid, Which};
use superdb_db::data::Object;
use superdb_db::database::{CommitMessage, Database};
use superdb_db::extent::{Span, ValueCompare};
use superdb_db::tables;
use superdb_runtime::context::Context;

use super::cmds::{Sub, sub_spec};
use super::flags::ERR_LOCAL_DB;
use super::logger::{F, LogFlags, Logger};
use super::{Db, new_context};
use crate::charm::{Error, Spec};
use crate::goflag::{FlagSet, Value as FlagValue};

/// Go's `dbmanage.DefaultInterval`: a minute.
const DEFAULT_INTERVAL: i64 = 60_000_000_000;

pub fn spec() -> Spec {
    sub_spec::<Manage>(
        "manage",
        "manage",
        "run compaction and other maintenance tasks on a database",
        "\nSee https://superdb.org/command/db.html#super-db-manage\n",
    )
}

/// Go's `dbmanage.TableConfig`.
#[derive(Clone, Debug, Default)]
struct TableConfig {
    table: String,
    branch: String,
}

/// Go's `dbmanage.Config`.  The interval is shared with the `-interval`
/// flag, which, as in Go, either may set.
#[derive(Clone, Debug)]
struct Config {
    interval: Rc<std::cell::Cell<i64>>,
    tables: Vec<TableConfig>,
}

impl Config {
    /// Go's `tableConfig`: the configuration of table `t` (its main branch
    /// if the configuration doesn't name it).
    fn table_config(&self, t: &tables::Config) -> TableConfig {
        for c in &self.tables {
            if t.name != c.table && t.id.to_string() != c.table {
                continue;
            }
            let mut c = c.clone();
            if c.branch.is_empty() {
                c.branch = "main".into();
            }
            return c;
        }
        TableConfig {
            table: t.name.clone(),
            branch: "main".into(),
        }
    }
}

struct Manage {
    log: LogFlags,
    config: Rc<RefCell<Config>>,
    monitor: Rc<std::cell::Cell<bool>>,
}

/// A Go `time.Duration` flag.
struct DurationValue(Rc<std::cell::Cell<i64>>);

impl FlagValue for DurationValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        // Go's flag.Duration hides ParseDuration's error.
        self.0
            .set(crate::gotime::parse_duration(s).map_err(|_| "parse error")?);
        Ok(())
    }
    fn string(&self) -> String {
        crate::gotime::format_duration(self.0.get())
    }
}

impl Sub for Manage {
    fn new(fs: &mut FlagSet) -> Manage {
        let mut log = LogFlags::default();
        log.set_flags(fs);
        let config = Rc::new(RefCell::new(Config {
            interval: Rc::new(std::cell::Cell::new(DEFAULT_INTERVAL)),
            tables: Vec::new(),
        }));
        let c = config.clone();
        fs.func("config", "path of manage YAML config file", move |s| {
            let b = std::fs::read(s).map_err(|e| crate::goerr::path_error("open", s, &e))?;
            parse_config(&String::from_utf8_lossy(&b), &mut c.borrow_mut())
        });
        let c = config.clone();
        fs.func(
            "table",
            "table to manage (all if unset, can be specified multiple times)",
            move |s| {
                c.borrow_mut().tables.push(TableConfig {
                    table: s.into(),
                    branch: "main".into(),
                });
                Ok(())
            },
        );
        let interval = config.borrow().interval.clone();
        fs.var(
            Box::new(DurationValue(interval)),
            "interval",
            "interval between updates (only applicable with -monitor",
        );
        let monitor = fs.bool_var(
            "monitor",
            false,
            "continuously monitor the database for updates",
        );
        Manage {
            log,
            config,
            monitor,
        }
    }

    fn run(&self, d: &Db, _args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let logger = if d.flags.quiet() {
            Logger::nop()
        } else {
            self.log.open()?
        };
        let config = self.config.borrow().clone();
        if self.monitor.get() {
            let conn = match d.flags.connection() {
                Ok(c) => c,
                Err(e) if e == ERR_LOCAL_DB => {
                    return Err("monitor on local database not supported".into());
                }
                Err(e) => return Err(e.into()),
            };
            return monitor(&new_context(), &conn, &config, &logger).map_err(Error::Msg);
        }
        let db = d.flags.open()?;
        update(&new_context(), &*db, &config, &logger).map_err(Error::Msg)
    }
}

/// A YAML node and where it starts, for errors that say where, as Go's
/// goccy/go-yaml does.
enum Node {
    Scalar(String, yaml_rust2::scanner::TScalarStyle, Mark),
    Seq(Vec<Node>, Mark),
    Map(Vec<(Node, Node)>, Mark),
}

/// A line and column, both from 1.
#[derive(Clone, Copy)]
struct Mark(usize, usize);

impl std::fmt::Display for Mark {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "[{}:{}]", self.0, self.1)
    }
}

impl Node {
    fn mark(&self) -> Mark {
        match self {
            Node::Scalar(_, _, m) | Node::Seq(_, m) | Node::Map(_, m) => *m,
        }
    }

    /// The plain scalar's YAML value (a quoted one is a string).
    fn resolve(&self) -> Option<yaml_rust2::Yaml> {
        use yaml_rust2::{Yaml, scanner::TScalarStyle};
        match self {
            Node::Scalar(s, TScalarStyle::Plain, _) => Some(Yaml::from_str(s)),
            Node::Scalar(s, _, _) => Some(Yaml::String(s.clone())),
            _ => None,
        }
    }

    /// The text of a scalar for a string field ("" for null).
    fn string(&self) -> Result<String, String> {
        match self.resolve() {
            Some(yaml_rust2::Yaml::Null) => Ok(String::new()),
            Some(_) => match self {
                Node::Scalar(s, _, _) => Ok(s.clone()),
                _ => unreachable!(),
            },
            None => Err(format!(
                "{} cannot unmarshal {} into Go struct field Config.Tables of type string",
                self.mark(),
                self.go_type()
            )),
        }
    }

    /// The Go type goccy/go-yaml decodes the node into.
    fn go_type(&self) -> &'static str {
        use yaml_rust2::Yaml;
        match (self, self.resolve()) {
            (Node::Seq(..), _) => "[]interface {}",
            (Node::Map(..), _) => "map[string]interface {}",
            (_, Some(Yaml::Integer(n))) if n < 0 => "int64",
            (_, Some(Yaml::Integer(_))) => "uint64",
            (_, Some(Yaml::Real(_))) => "float64",
            (_, Some(Yaml::Boolean(_))) => "bool",
            _ => "string",
        }
    }

    /// The node's kind in goccy/go-yaml's "X was used where Y is
    /// expected".
    fn kind(&self) -> &'static str {
        match self {
            Node::Seq(..) => "sequence",
            Node::Map(..) => "mapping",
            Node::Scalar(..) => "string",
        }
    }

    fn is_null(&self) -> bool {
        matches!(self.resolve(), Some(yaml_rust2::Yaml::Null))
    }

    /// The entries of a mapping, after checking that no key repeats (Go's
    /// "mapping key ... already defined").
    fn entries(&self) -> Result<Vec<(String, &Node, &Node)>, String> {
        let Node::Map(entries, _) = self else {
            return Err(format!(
                "{} {} was used where mapping is expected",
                self.mark(),
                self.kind()
            ));
        };
        let mut out: Vec<(String, &Node, &Node)> = Vec::new();
        for (k, v) in entries {
            let key = match k {
                Node::Scalar(s, _, _) => s.clone(),
                _ => return Err(format!("{} unsupported map key", k.mark())),
            };
            if let Some((_, prev, _)) = out.iter().find(|(name, _, _)| *name == key) {
                return Err(format!(
                    "{} mapping key {} already defined at {}",
                    k.mark(),
                    superdb_sio::go_quote(key.as_bytes()),
                    prev.mark()
                ));
            }
            out.push((key, k, v));
        }
        Ok(out)
    }
}

/// Builds the [`Node`] tree of the first document from the parser's
/// events.
#[derive(Default)]
struct Builder {
    stack: Vec<Node>,
    keys: Vec<Option<Node>>,
    root: Option<Node>,
}

impl Builder {
    fn push(&mut self, node: Node) {
        match self.stack.last_mut() {
            Some(Node::Seq(items, _)) => items.push(node),
            Some(Node::Map(entries, _)) => {
                let key = self.keys.last_mut().expect("a key slot per mapping");
                match key.take() {
                    Some(k) => entries.push((k, node)),
                    None => *key = Some(node),
                }
            }
            _ => {
                if self.root.is_none() {
                    self.root = Some(node);
                }
            }
        }
    }
}

impl yaml_rust2::parser::MarkedEventReceiver for Builder {
    fn on_event(&mut self, ev: yaml_rust2::Event, m: yaml_rust2::scanner::Marker) {
        use yaml_rust2::Event;
        let mark = Mark(m.line(), m.col() + 1);
        match ev {
            Event::Scalar(s, style, _, _) => self.push(Node::Scalar(s, style, mark)),
            Event::Alias(_) => self.push(Node::Scalar(
                String::new(),
                yaml_rust2::scanner::TScalarStyle::Plain,
                mark,
            )),
            Event::SequenceStart(..) => self.stack.push(Node::Seq(Vec::new(), mark)),
            Event::MappingStart(..) => {
                self.stack.push(Node::Map(Vec::new(), mark));
                self.keys.push(None);
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some(node) = self.stack.pop() {
                    if matches!(node, Node::Map(..)) {
                        self.keys.pop();
                    }
                    self.push(node);
                }
            }
            _ => {}
        }
    }
}

/// Parses a YAML configuration into `c` as Go's goccy/go-yaml
/// `Unmarshal` with `DisallowUnknownField` does, with its error texts
/// (less the source excerpt Go adds).
fn parse_config(text: &str, c: &mut Config) -> Result<(), String> {
    let mut b = Builder::default();
    yaml_rust2::parser::Parser::new_from_str(text)
        .load(&mut b, false)
        .map_err(|e| {
            let m = e.marker();
            format!("{} {}", Mark(m.line(), m.col() + 1), e.info())
        })?;
    let Some(root) = b.root else {
        return Ok(());
    };
    if root.is_null() {
        return Ok(());
    }
    for (key, k, v) in root.entries()? {
        match key.as_str() {
            "interval" => {
                if v.is_null() {
                    continue;
                }
                match (v, v.resolve()) {
                    (Node::Scalar(s, ..), Some(yaml_rust2::Yaml::String(_))) => {
                        c.interval.set(crate::gotime::parse_duration(s)?)
                    }
                    _ => {
                        return Err(format!(
                            "{} cannot unmarshal {} into Go struct field Config.Interval of type time.Duration",
                            v.mark(),
                            v.go_type()
                        ));
                    }
                }
            }
            "tables" => {
                c.tables.clear();
                if v.is_null() {
                    continue;
                }
                let Node::Seq(items, _) = v else {
                    return Err(format!(
                        "{} {} was used where sequence is expected",
                        v.mark(),
                        v.kind()
                    ));
                };
                for t in items {
                    let mut tc = TableConfig::default();
                    for (key, k, v) in t.entries()? {
                        match key.as_str() {
                            "table" => tc.table = v.string()?,
                            "branch" => tc.branch = v.string()?,
                            f => {
                                return Err(format!(
                                    "{} unknown field {}",
                                    k.mark(),
                                    superdb_sio::go_quote(f.as_bytes())
                                ));
                            }
                        }
                    }
                    c.tables.push(tc);
                }
            }
            f => {
                return Err(format!(
                    "{} unknown field {}",
                    k.mark(),
                    superdb_sio::go_quote(f.as_bytes())
                ));
            }
        }
    }
    Ok(())
}

/// Go's `Update`: one pass over the configured tables.  A failure on one
/// table doesn't stop the others; the failures are returned together.
fn update(
    ctx: &Arc<Context>,
    db: &dyn Database,
    conf: &Config,
    logger: &Logger,
) -> Result<(), String> {
    let branches = get_branches(db, conf, logger)?;
    let mut errs = Vec::new();
    for b in branches {
        b.logger.info("updating table", &[]);
        if let Err(e) = b.run(ctx, db) {
            b.logger
                .error("update error", &[("error", F::Str(e.clone()))]);
            errs.push(format!(
                "table {}: {e}",
                superdb_sio::go_quote(b.table.name.as_bytes())
            ));
        }
        ctx.err().map_err(|e| e.to_string())?;
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("\n"))
    }
}

/// Whether `e` is a refused connection (Go's `syscall.ECONNREFUSED`).
fn is_conn_refused(e: &str) -> bool {
    e.to_lowercase().contains("connection refused")
}

/// Sleeps for `d` nanoseconds, or until `ctx` is canceled (then its
/// error).
fn sleep(ctx: &Context, d: i64) -> Result<(), String> {
    let end = std::time::Instant::now() + Duration::from_nanos(d.max(0) as u64);
    loop {
        ctx.err().map_err(|e| e.to_string())?;
        let now = std::time::Instant::now();
        if now >= end {
            return Ok(());
        }
        std::thread::sleep((end - now).min(Duration::from_millis(50)));
    }
}

/// Go's `Monitor`.
fn monitor(
    ctx: &Arc<Context>,
    db: &dyn Database,
    conf: &Config,
    logger: &Logger,
) -> Result<(), String> {
    logger.info("monitoring", &[]);
    loop {
        match monitor_loop(ctx, db, conf, logger) {
            Err(e) if is_conn_refused(&e) && ctx.err().is_ok() => {
                logger.info("cannot connect to database, retrying in 5 seconds", &[]);
            }
            Err(e) => return Err(e),
            Ok(()) => {}
        }
        sleep(ctx, 5_000_000_000)?;
    }
}

fn monitor_loop(
    ctx: &Arc<Context>,
    db: &dyn Database,
    conf: &Config,
    logger: &Logger,
) -> Result<(), String> {
    loop {
        sleep(ctx, conf.interval.get())?;
        if let Err(e) = update(ctx, db, conf, logger) {
            // Let monitor handle a lost connection.  Otherwise keep
            // monitoring, since a later pass may succeed; update has
            // already logged the error.
            if is_conn_refused(&e) || ctx.err().is_err() {
                return Err(e);
            }
        }
    }
}

struct Branch {
    config: TableConfig,
    table: tables::Config,
    logger: Logger,
}

fn get_branches(db: &dyn Database, conf: &Config, logger: &Logger) -> Result<Vec<Branch>, String> {
    Ok(get_tables(db, conf)?
        .into_iter()
        .map(|table| {
            let config = conf.table_config(&table);
            let logger = logger.named("table").with(&[
                ("name", F::Str(table.name.clone())),
                ("id", F::Str(table.id.to_string())),
                ("branch", F::Str(config.branch.clone())),
            ]);
            Branch {
                config,
                table,
                logger,
            }
        })
        .collect())
}

fn get_tables(db: &dyn Database, conf: &Config) -> Result<Vec<tables::Config>, String> {
    let tabs = superdb_db::api::get_tables(db).map_err(|e| e.to_string())?;
    if conf.tables.is_empty() {
        return Ok(tabs);
    }
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for c in &conf.tables {
        let id = superdb_db::dbid::parse_id(&c.table).ok();
        let Some(t) = tabs.iter().find(|t| Some(t.id) == id || c.table == t.name) else {
            return Err(format!(
                "table {} not found",
                superdb_sio::go_quote(c.table.as_bytes())
            ));
        };
        if seen.contains(&t.id) {
            return Err(format!(
                "duplicate table in configuration: {}",
                superdb_sio::go_quote(c.table.as_bytes())
            ));
        }
        seen.push(t.id);
        out.push(t.clone());
    }
    Ok(out)
}

impl Branch {
    /// Go's `branch.run`.
    fn run(&self, ctx: &Arc<Context>, db: &dyn Database) -> Result<(), String> {
        self.logger.debug("compaction started", &[]);
        let objects = list_objects(ctx, db, &self.table.name, &self.config.branch)?;
        let runs = scan(&objects, &self.table);
        let (mut found, mut compacted) = (0i64, 0i64);
        let mut res = Ok(());
        for run in runs {
            match db.compact(
                ctx,
                self.table.id,
                &self.config.branch,
                &run,
                &CommitMessage::default(),
            ) {
                Ok(commit) => {
                    found += 1;
                    compacted += run.len() as i64;
                    self.logger.debug(
                        "compacted",
                        &[
                            ("commit", F::Str(commit.to_string())),
                            ("objects_compacted", F::Int(run.len() as i64)),
                        ],
                    );
                }
                Err(e) => {
                    res = Err(e.to_string());
                    break;
                }
            }
        }
        self.logger.info(
            "compaction completed",
            &[
                ("runs_found", F::Int(found)),
                ("objects_compacted", F::Int(compacted)),
            ],
        );
        res
    }
}

/// Go's `iteratorQuery` and `objectIterator`: a branch's data objects in
/// order of their least key.
fn list_objects(
    ctx: &Arc<Context>,
    db: &dyn Database,
    table: &str,
    branch: &str,
) -> Result<Vec<Object>, String> {
    let query = format!(
        "\nfrom {}@{}:objects\n| sort defuse(min)\n",
        superdb_sio::go_quote(table.as_bytes()),
        superdb_sio::go_quote(branch.as_bytes())
    );
    let mut q = db.query(ctx, &plain(&query)).map_err(|e| e.to_string())?;
    let mut objects = Vec::new();
    let res = (|| loop {
        let Some(vec) = q.pull(false).map_err(|e| e.to_string())? else {
            return Ok(());
        };
        if matches!(vec, superdb_vector::Any::Control(_)) {
            continue;
        }
        for v in superdb_vector::to_values(&vec).map_err(|e| e.to_string())? {
            objects.push(Object::from_value(&v).map_err(|e| e.to_string())?);
        }
    })();
    let _ = q.pull(true);
    let _ = q.close();
    res.map(|()| objects)
}

/// Go's `scan`: runs of two or more objects to compact.
fn scan(objects: &[Object], config: &tables::Config) -> Vec<Vec<Uuid>> {
    let mut runs = Vec::new();
    let mut send = |run: &[&Object]| {
        // Compacting a lone object would just rewrite it.
        if run.len() >= 2 {
            runs.push(run.iter().map(|o| o.id).collect());
        }
    };
    if config.sort_keys.is_empty() {
        scan_unsorted(objects, config.object_cap, &mut send);
    } else {
        scan_sorted(objects, config.object_cap, &mut send);
    }
    runs
}

/// Go's `scanSorted`: objects whose key ranges overlap are always
/// compacted together, and consecutive objects that don't are compacted
/// when their combined count fits in `object_cap`.
fn scan_sorted(objects: &[Object], object_cap: u64, send: &mut dyn FnMut(&[&Object])) {
    let mut run: Vec<&Object> = Vec::new();
    let mut span: Option<Span> = None;
    let mut len = 0u64;
    for o in objects {
        let overlaps = span
            .as_ref()
            .is_some_and(|s| s.overlaps_range(&o.min, &o.max));
        if overlaps || len + o.count <= object_cap {
            add(&mut run, &mut span, &mut len, o);
            continue;
        }
        send(&run);
        run.clear();
        span = None;
        len = 0;
        add(&mut run, &mut span, &mut len, o);
    }
    send(&run);
}

/// Go's `runBuilder.add`.
fn add<'a>(run: &mut Vec<&'a Object>, span: &mut Option<Span>, len: &mut u64, o: &'a Object) {
    run.push(o);
    *len += o.count;
    match span {
        None => {
            *span = Some(Span::new(
                o.min.clone(),
                o.max.clone(),
                ValueCompare::new(Which::Asc, Nulls::Last),
            ))
        }
        Some(s) => {
            s.extend(&o.min);
            s.extend(&o.max);
        }
    }
}

/// Go's `smallObjectFraction`.
const SMALL_OBJECT_FRACTION: u64 = 2;

/// Go's `scanUnsorted`: objects smaller than `object_cap /
/// SMALL_OBJECT_FRACTION` packed, smallest first, into runs whose
/// combined count fits in `object_cap`.
fn scan_unsorted(objects: &[Object], object_cap: u64, send: &mut dyn FnMut(&[&Object])) {
    let threshold = object_cap / SMALL_OBJECT_FRACTION;
    let mut small: Vec<&Object> = objects.iter().filter(|o| o.count < threshold).collect();
    small.sort_by_key(|o| o.count);
    let mut run: Vec<&Object> = Vec::new();
    let mut n = 0u64;
    for o in small {
        if !run.is_empty() && n + o.count > object_cap {
            send(&run);
            run.clear();
            n = 0;
        }
        run.push(o);
        n += o.count;
    }
    send(&run);
}
