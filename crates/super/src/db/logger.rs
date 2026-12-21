//! The log flags and a JSON logger in the format of Go's zap production
//! encoder (Go's `cli/logflags` and `service/logger`), for `super db
//! manage`.  A line is `{"level":"info","ts":<seconds>,"logger":<name>,
//! "msg":<msg>,<fields>...}`.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use crate::goflag::{FlagSet, Value as FlagValue};

/// zap's levels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug = -1,
    #[default]
    Info = 0,
    Warn = 1,
    Error = 2,
    DPanic = 3,
    Panic = 4,
    Fatal = 5,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
            Level::DPanic => "dpanic",
            Level::Panic => "panic",
            Level::Fatal => "fatal",
        }
    }

    /// zapcore's `Level.UnmarshalText`.
    fn parse(s: &str) -> Option<Level> {
        Some(match s.to_lowercase().as_str() {
            "debug" => Level::Debug,
            "info" | "" => Level::Info,
            "warn" => Level::Warn,
            "error" => Level::Error,
            "dpanic" => Level::DPanic,
            "panic" => Level::Panic,
            "fatal" => Level::Fatal,
            _ => return None,
        })
    }
}

struct LevelValue(Rc<Cell<Level>>);

impl FlagValue for LevelValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        match Level::parse(s) {
            Some(l) => {
                self.0.set(l);
                Ok(())
            }
            None => Err(format!(
                "unrecognized level: {}",
                superdb_sio::go_quote(s.as_bytes())
            )),
        }
    }
    fn string(&self) -> String {
        self.0.get().name().into()
    }
}

/// Go's `logger.FileMode`.
struct ModeValue(Rc<RefCell<String>>);

impl FlagValue for ModeValue {
    fn set(&mut self, s: &str) -> Result<(), String> {
        let m = match s {
            "append" | "" => "append",
            "truncate" => "truncate",
            "rotate" => "rotate",
            _ => return Err(format!("invalid FileMode type: {s}")),
        };
        *self.0.borrow_mut() = m.into();
        Ok(())
    }
    fn string(&self) -> String {
        self.0.borrow().clone()
    }
}

/// Go's `logflags.Flags`.
#[derive(Default)]
pub struct LogFlags {
    dev_mode: Rc<Cell<bool>>,
    level: Rc<Cell<Level>>,
    path: Rc<RefCell<String>>,
    mode: Rc<RefCell<String>>,
}

impl LogFlags {
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        self.dev_mode = fs.bool_var(
            "log.devmode",
            false,
            "development mode (if enabled dpanic level logs will cause a panic)",
        );
        fs.var(
            Box::new(LevelValue(self.level.clone())),
            "log.level",
            "logging level",
        );
        self.path = fs.string_var(
            "log.path",
            "stderr",
            "path to send logs (values: stderr, stdout, path in file system)",
        );
        *self.mode.borrow_mut() = "truncate".into();
        fs.var(
            Box::new(ModeValue(self.mode.clone())),
            "log.filemode",
            "logger file write mode (values: append, truncate, rotate)",
        );
    }

    /// Go's `Open` (`logger.New`).  Rotation isn't ported: "rotate"
    /// appends (port/DIVERGENCES.md).
    pub fn open(&self) -> Result<Logger, String> {
        let path = self.path.borrow().clone();
        let out: Box<dyn Write + Send> = match path.as_str() {
            "stdout" => Box::new(std::io::stdout()),
            "stderr" => Box::new(std::io::stderr()),
            "/dev/null" => Box::new(std::io::sink()),
            p => {
                let mut o = std::fs::OpenOptions::new();
                o.write(true).create(true);
                if self.mode.borrow().as_str() == "truncate" {
                    o.truncate(true);
                } else {
                    o.append(true);
                }
                Box::new(
                    o.open(p)
                        .map_err(|e| crate::goerr::path_error("open", p, &e))?,
                )
            }
        };
        Ok(Logger {
            out: Some(Arc::new(Mutex::new(out))),
            level: self.level.get(),
            name: String::new(),
            fields: String::new(),
        })
    }
}

/// A field's value.
pub enum F {
    Str(String),
    Int(i64),
}

/// A logger (Go's `*zap.Logger`).  Each line is written whole.
#[derive(Clone)]
pub struct Logger {
    out: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
    level: Level,
    name: String,
    /// The fields added with [`Logger::with`], encoded.
    fields: String,
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

fn encode(fields: &[(&str, F)]) -> String {
    let mut s = String::new();
    for (k, v) in fields {
        s.push(',');
        s.push_str(&json_str(k));
        s.push(':');
        match v {
            F::Str(v) => s.push_str(&json_str(v)),
            F::Int(n) => s.push_str(&n.to_string()),
        }
    }
    s
}

impl Logger {
    /// Go's `zap.NewNop`.
    pub fn nop() -> Logger {
        Logger {
            out: None,
            level: Level::Fatal,
            name: String::new(),
            fields: String::new(),
        }
    }

    /// Go's `Named`.
    pub fn named(&self, name: &str) -> Logger {
        let mut l = self.clone();
        l.name = if l.name.is_empty() {
            name.into()
        } else {
            format!("{}.{name}", l.name)
        };
        l
    }

    /// Go's `With`.
    pub fn with(&self, fields: &[(&str, F)]) -> Logger {
        let mut l = self.clone();
        l.fields.push_str(&encode(fields));
        l
    }

    fn log(&self, level: Level, msg: &str, fields: &[(&str, F)]) {
        let Some(out) = &self.out else {
            return;
        };
        if level < self.level {
            return;
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or_default();
        let mut line = format!("{{\"level\":\"{}\",\"ts\":{ts}", level.name());
        if !self.name.is_empty() {
            line.push_str(&format!(",\"logger\":{}", json_str(&self.name)));
        }
        line.push_str(&format!(",\"msg\":{}", json_str(msg)));
        line.push_str(&self.fields);
        line.push_str(&encode(fields));
        line.push_str("}\n");
        let mut out = out.lock().unwrap();
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }

    pub fn debug(&self, msg: &str, fields: &[(&str, F)]) {
        self.log(Level::Debug, msg, fields);
    }

    pub fn info(&self, msg: &str, fields: &[(&str, F)]) {
        self.log(Level::Info, msg, fields);
    }

    pub fn error(&self, msg: &str, fields: &[(&str, F)]) {
        self.log(Level::Error, msg, fields);
    }
}
