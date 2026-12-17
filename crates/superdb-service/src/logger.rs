//! The service's log (Go's `service/logger` and `cli/logflags`, which
//! log with zap's JSON encoder).
//!
//! Each entry is a line of JSON, as zap's production encoder writes it:
//! `level`, `ts` (seconds since the epoch), `logger` (the dotted name),
//! `msg`, then the entry's fields.  No ztest reads the log except for
//! `level`, `msg` and `error`, so the rest only needs to be close to Go's.
//! Go's zap adds a `stacktrace` to warnings and errors; this log doesn't.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A log level (zap's `zapcore.Level`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    #[default]
    Info,
    Warn,
    Error,
    DPanic,
    Panic,
    Fatal,
}

impl Level {
    /// zap's `Level.UnmarshalText`.
    pub fn parse(s: &str) -> Result<Level, String> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "debug" => Level::Debug,
            "info" | "" => Level::Info,
            "warn" => Level::Warn,
            "error" => Level::Error,
            "dpanic" => Level::DPanic,
            "panic" => Level::Panic,
            "fatal" => Level::Fatal,
            _ => return Err(format!("unrecognized level: {s:?}")),
        })
    }

    pub fn as_str(self) -> &'static str {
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
}

/// How a log file is opened (Go's `logger.FileMode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FileMode {
    Append,
    #[default]
    Truncate,
    /// Go rotates the file with lumberjack (5 MB, 3 backups); here the
    /// file is appended to without rotation (port/DIVERGENCES.md).
    Rotate,
}

impl FileMode {
    /// Go's `FileMode.Set`.
    pub fn parse(s: &str) -> Result<FileMode, String> {
        match s {
            "append" | "" => Ok(FileMode::Append),
            "truncate" => Ok(FileMode::Truncate),
            "rotate" => Ok(FileMode::Rotate),
            _ => Err(format!("invalid FileMode type: {s}")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            FileMode::Append => "append",
            FileMode::Truncate => "truncate",
            FileMode::Rotate => "rotate",
        }
    }
}

/// The log's configuration (Go's `logger.Config`).
#[derive(Clone, Debug)]
pub struct Config {
    /// "stderr", "stdout", "/dev/null" or a file's path.
    pub path: String,
    pub mode: FileMode,
    pub level: Level,
    /// Go's `DevMode`: a DPanic entry panics.
    pub dev_mode: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            path: "stderr".into(),
            mode: FileMode::Truncate,
            level: Level::Info,
            dev_mode: false,
        }
    }
}

/// A field's value.
#[derive(Clone, Debug)]
pub enum Field {
    Str(String),
    Bool(bool),
    Int(i64),
    /// A duration, written in seconds as zap's production encoder does.
    Duration(Duration),
}

impl From<&str> for Field {
    fn from(s: &str) -> Field {
        Field::Str(s.to_string())
    }
}

impl From<String> for Field {
    fn from(s: String) -> Field {
        Field::Str(s)
    }
}

impl From<bool> for Field {
    fn from(b: bool) -> Field {
        Field::Bool(b)
    }
}

impl From<i64> for Field {
    fn from(i: i64) -> Field {
        Field::Int(i)
    }
}

impl From<Duration> for Field {
    fn from(d: Duration) -> Field {
        Field::Duration(d)
    }
}

struct Sink {
    level: Level,
    dev_mode: bool,
    out: Mutex<Box<dyn Write + Send>>,
}

/// A named logger with fields (Go's `*zap.Logger`).  The default logger
/// discards everything (Go's `zap.NewNop`).
#[derive(Clone, Default)]
pub struct Logger {
    sink: Option<Arc<Sink>>,
    name: String,
    fields: Vec<(String, Field)>,
}

impl Logger {
    /// Go's `logger.New`: opens the log as `conf` says.
    pub fn new(conf: &Config) -> std::io::Result<Logger> {
        let out: Box<dyn Write + Send> = match conf.path.as_str() {
            "stdout" => Box::new(std::io::stdout()),
            "stderr" => Box::new(std::io::stderr()),
            "/dev/null" => Box::new(std::io::sink()),
            path => {
                let mut o = OpenOptions::new();
                o.write(true).create(true);
                match conf.mode {
                    FileMode::Truncate => o.truncate(true),
                    FileMode::Append | FileMode::Rotate => o.append(true),
                };
                Box::new(o.open(path)?)
            }
        };
        Ok(Logger::to_writer(out, conf.level, conf.dev_mode))
    }

    /// A logger writing entries of `level` and above to `out`.
    pub fn to_writer(out: Box<dyn Write + Send>, level: Level, dev_mode: bool) -> Logger {
        Logger {
            sink: Some(Arc::new(Sink {
                level,
                dev_mode,
                out: Mutex::new(out),
            })),
            name: String::new(),
            fields: Vec::new(),
        }
    }

    /// Go's `Named`: a child logger whose name has `name` appended.
    pub fn named(&self, name: &str) -> Logger {
        let mut l = self.clone();
        l.name = if l.name.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", l.name)
        };
        l
    }

    /// Go's `With`: a child logger whose entries carry the field.
    pub fn with(&self, key: &str, val: impl Into<Field>) -> Logger {
        let mut l = self.clone();
        l.fields.push((key.to_string(), val.into()));
        l
    }

    /// Whether entries of `level` are written.
    pub fn enabled(&self, level: Level) -> bool {
        self.sink.as_ref().is_some_and(|s| level >= s.level)
    }

    pub fn debug(&self, msg: &str, fields: &[(&str, Field)]) {
        self.log(Level::Debug, msg, fields);
    }

    pub fn info(&self, msg: &str, fields: &[(&str, Field)]) {
        self.log(Level::Info, msg, fields);
    }

    pub fn warn(&self, msg: &str, fields: &[(&str, Field)]) {
        self.log(Level::Warn, msg, fields);
    }

    pub fn error(&self, msg: &str, fields: &[(&str, Field)]) {
        self.log(Level::Error, msg, fields);
    }

    /// Go's `DPanic`: an error, or a panic in development mode.
    pub fn dpanic(&self, msg: &str, fields: &[(&str, Field)]) {
        self.log(Level::DPanic, msg, fields);
        if self.sink.as_ref().is_some_and(|s| s.dev_mode) {
            panic!("{msg}");
        }
    }

    fn log(&self, level: Level, msg: &str, fields: &[(&str, Field)]) {
        let Some(sink) = &self.sink else {
            return;
        };
        if level < sink.level {
            return;
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        // Keys in zap's order (a serde_json map would sort them).
        let mut line = String::from("{");
        let mut put = |k: &str, v: serde_json::Value| {
            if line.len() > 1 {
                line.push(',');
            }
            line.push_str(&serde_json::Value::from(k).to_string());
            line.push(':');
            line.push_str(&v.to_string());
        };
        put("level", level.as_str().into());
        put("ts", ts.into());
        if !self.name.is_empty() {
            put("logger", self.name.clone().into());
        }
        put("msg", msg.into());
        let all = self
            .fields
            .iter()
            .map(|(k, v)| (k.as_str(), v))
            .chain(fields.iter().map(|(k, v)| (*k, v)));
        for (k, v) in all {
            let v = match v {
                Field::Str(s) => s.clone().into(),
                Field::Bool(b) => (*b).into(),
                Field::Int(i) => (*i).into(),
                Field::Duration(d) => d.as_secs_f64().into(),
            };
            put(k, v);
        }
        line.push_str("}\n");
        let mut out = sink.out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn levels_names_and_fields() {
        let buf = Buf::default();
        let l = Logger::to_writer(Box::new(buf.clone()), Level::Warn, false);
        let l = l.named("core").named("http").with("request_id", "x");
        l.info("hidden", &[]);
        l.warn(
            "Error",
            &[("status", 500i64.into()), ("error", "bad".into())],
        );
        let s = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let v: serde_json::Value = serde_json::from_str(s.trim()).unwrap();
        assert_eq!(v["level"], "warn");
        assert_eq!(v["logger"], "core.http");
        assert_eq!(v["msg"], "Error");
        assert_eq!(v["request_id"], "x");
        assert_eq!(v["status"], 500);
        assert_eq!(v["error"], "bad");
        assert_eq!(s.lines().count(), 1);
        assert!(Level::parse("bogus").is_err());
        assert_eq!(Level::parse("WARN").unwrap(), Level::Warn);
    }
}
