//! `super db serve` (Go's `cmd/super/db/serve`): serves a lake over HTTP
//! with superdb-service.
//!
//! The service runs on a tokio runtime started here, while its queries
//! and lake operations run on threads of their own.  SIGINT and SIGTERM
//! cancel the context this command registers with [`crate::signals`],
//! which shuts the service down gracefully: requests in progress are
//! canceled, writes in progress finish or roll back, and the command
//! returns once every one of them has ended.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use superdb_service::logger::{self, FileMode, Level};
use superdb_service::{AuthConfig, Config, Core, Logger, Server};

use crate::charm::{Command, CommandRef, Error, Spec};
use crate::goflag::{FlagSet, Value as FlagValue};

/// The spec of `super db serve`.
pub fn spec() -> Spec {
    let mut s = Spec::new("serve", Serve::construct);
    s.usage = "serve [options] <path>";
    s.short = "service requests to a database";
    s.long = "\nSee https://superdb.org/command/db.html#super-db-serve\n";
    s.hidden_flags = "brimfd,portfile";
    s
}

#[derive(Default)]
struct Serve {
    auth_enabled: Rc<Cell<bool>>,
    auth_audience: Rc<RefCell<String>>,
    auth_clientid: Rc<RefCell<String>>,
    auth_domain: Rc<RefCell<String>>,
    auth_jwkspath: Rc<RefCell<String>>,
    log_devmode: Rc<Cell<bool>>,
    log_level: Rc<Cell<Level>>,
    log_path: Rc<RefCell<String>>,
    log_filemode: Rc<Cell<FileMode>>,
    brimfd: Rc<Cell<i64>>,
    cors_origins: Rc<RefCell<Vec<String>>>,
    defaultfmt: Rc<RefCell<String>>,
    listen: Rc<RefCell<String>>,
    manage: Rc<Cell<i64>>,
    mcp: Rc<Cell<bool>>,
    mcp_include: Rc<RefCell<String>>,
    mcp_readonly: Rc<Cell<bool>>,
    portfile: Rc<RefCell<String>>,
    rootcontentfile: Rc<RefCell<String>>,
}

/// A flag whose text zap's level parses (Go's `zapcore.Level` flag).
pub(crate) struct LevelFlag(pub(crate) Rc<Cell<Level>>);

impl FlagValue for LevelFlag {
    fn set(&mut self, s: &str) -> Result<(), String> {
        self.0.set(Level::parse(s)?);
        Ok(())
    }
    fn string(&self) -> String {
        self.0.get().as_str().into()
    }
}

/// Go's `logger.FileMode` flag.
pub(crate) struct FileModeFlag(pub(crate) Rc<Cell<FileMode>>);

impl FlagValue for FileModeFlag {
    fn set(&mut self, s: &str) -> Result<(), String> {
        self.0.set(FileMode::parse(s)?);
        Ok(())
    }
    fn string(&self) -> String {
        self.0.get().as_str().into()
    }
}

/// A Go `time.Duration` flag, in nanoseconds.
struct DurationFlag(Rc<Cell<i64>>);

impl FlagValue for DurationFlag {
    fn set(&mut self, s: &str) -> Result<(), String> {
        // Go's flag package reports any ParseDuration failure this way.
        self.0.set(parse_go_duration(s).ok_or("parse error")?);
        Ok(())
    }
    fn string(&self) -> String {
        if self.0.get() == 0 {
            "0s".into()
        } else {
            format!("{}ns", self.0.get())
        }
    }
}

/// Go's `time.ParseDuration`, in nanoseconds.
fn parse_go_duration(s: &str) -> Option<i64> {
    let (neg, mut rest) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if rest == "0" {
        return Some(0);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total = 0f64;
    while !rest.is_empty() {
        let n = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let num: f64 = rest[..n].parse().ok()?;
        rest = &rest[n..];
        let u = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let unit = match &rest[..u] {
            "ns" => 1.0,
            "us" | "\u{b5}s" | "\u{3bc}s" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        rest = &rest[u..];
        total += num * unit;
    }
    if total > i64::MAX as f64 {
        return None;
    }
    Some(if neg { -(total as i64) } else { total as i64 })
}

impl Serve {
    fn construct(_parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        let mut c = Serve {
            auth_enabled: fs.bool_var("auth.enabled", false, "enable authentication checks"),
            auth_audience: fs.string_var(
                "auth.audience",
                "",
                "Auth0 audience for API clients (will be publicly accessible)",
            ),
            auth_clientid: fs.string_var(
                "auth.clientid",
                "",
                "Auth0 client ID for API clients (will be publicly accessible)",
            ),
            auth_domain: fs.string_var(
                "auth.domain",
                "",
                "Auth0 domain (as a URL) for API clients (will be publicly accessible)",
            ),
            auth_jwkspath: fs.string_var("auth.jwkspath", "", "path to JSON Web Key Set file"),
            log_devmode: fs.bool_var(
                "log.devmode",
                false,
                "development mode (if enabled dpanic level logs will cause a panic)",
            ),
            ..Default::default()
        };
        c.log_level.set(Level::Info);
        fs.var(
            Box::new(LevelFlag(c.log_level.clone())),
            "log.level",
            "logging level",
        );
        c.log_path = fs.string_var(
            "log.path",
            "stderr",
            "path to send logs (values: stderr, stdout, path in file system)",
        );
        c.log_filemode.set(FileMode::Truncate);
        fs.var(
            Box::new(FileModeFlag(c.log_filemode.clone())),
            "log.filemode",
            "logger file write mode (values: append, truncate, rotate)",
        );
        c.brimfd = fs.int_var(
            "brimfd",
            -1,
            "pipe read fd passed by Zui to signal Zui closure",
        );
        let origins = c.cors_origins.clone();
        fs.func(
            "cors.origin",
            "CORS allowed origin (may be repeated)",
            move |s| {
                origins.borrow_mut().push(s.to_string());
                Ok(())
            },
        );
        c.defaultfmt = fs.string_var(
            "defaultfmt",
            superdb_service::DEFAULT_FORMAT,
            "default response format",
        );
        c.listen = fs.string_var("l", ":9867", "[addr]:port to listen on");
        fs.var(
            Box::new(DurationFlag(c.manage.clone())),
            "manage",
            "when positive, run database maintenance tasks at this interval",
        );
        c.mcp = fs.bool_var(
            "mcp",
            false,
            "serve the Model Context Protocol (MCP) for AI agents at /mcp",
        );
        c.mcp_include = fs.string_var(
            "mcp.include",
            "",
            "directory of SuperSQL source files that /mcp queries may include (implies -mcp)",
        );
        c.mcp_readonly = fs.bool_var(
            "mcp.readonly",
            false,
            "make the /mcp endpoint read-only (implies -mcp)",
        );
        c.portfile = fs.string_var("portfile", "", "write listen port to file");
        c.rootcontentfile = fs.string_var("rootcontentfile", "", "file to serve for GET /");
        Ok(Rc::new(c))
    }
}

impl Command for Serve {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// Go's `serve.Command.Run`.
    fn run(&self, args: &[String]) -> Result<(), Error> {
        crate::signals::install();
        if args.len() != 1 {
            return Err("serve requires one argument: the path to the database root".into());
        }
        let root = args[0].trim_end_matches('/').to_string();
        let mcp_include = self.mcp_include.borrow().clone();
        let mcp = self.mcp.get() || self.mcp_readonly.get() || !mcp_include.is_empty();
        superdb_service::mcp::check_include_dir(&mcp_include)?;
        if superdb_db::api::is_remote(&root) {
            return Err("serve command available for local databases only".into());
        }
        if self.manage.get() > 0 {
            return Err(crate::unsupported("super db serve -manage").into());
        }
        let root_content = match self.rootcontentfile.borrow().as_str() {
            "" => None,
            path => {
                Some(std::fs::read(path).map_err(|e| crate::goerr::path_error("open", path, &e))?)
            }
        };
        let path = self.log_path.borrow().clone();
        let logger = Logger::new(&logger::Config {
            path: path.clone(),
            mode: self.log_filemode.get(),
            level: self.log_level.get(),
            dev_mode: self.log_devmode.get(),
        })
        .map_err(|e| crate::goerr::path_error("open", &path, &e))?;
        let conf = Config {
            auth: AuthConfig {
                enabled: self.auth_enabled.get(),
                jwks_path: self.auth_jwkspath.borrow().clone(),
                audience: self.auth_audience.borrow().clone(),
                client_id: self.auth_clientid.borrow().clone(),
                domain: self.auth_domain.borrow().clone(),
            },
            cors_allowed_origins: self.cors_origins.borrow().clone(),
            default_response_format: self.defaultfmt.borrow().clone(),
            root,
            root_content,
            version: crate::cli::version().to_string(),
            logger: logger.clone(),
            mcp,
            mcp_read_only: self.mcp_readonly.get(),
            mcp_include,
        };
        let listen = self.listen.borrow().clone();
        let portfile = self.portfile.borrow().clone();
        serve(conf, &listen, &portfile, self.brimfd.get(), logger).map_err(Error::from)
    }
}

/// Starts the service and runs it until SIGINT or SIGTERM (or, with
/// `-brimfd`, the closing of Zui's pipe) shuts it down.
fn serve(
    conf: Config,
    listen: &str,
    portfile: &str,
    brimfd: i64,
    logger: Logger,
) -> Result<(), String> {
    // A write to a connection its client has reset fails with EPIPE, and
    // must not kill the service.  main leaves SIGPIPE at its default
    // action, and hyper writes with writev(2), which can't pass
    // MSG_NOSIGNAL, so the service ignores SIGPIPE, as Go's does: Go's
    // signal.Notify for SIGPIPE turns every broken pipe into an error.
    // SAFETY: setting a signal's disposition is thread-safe, and nothing
    // in super relies on SIGPIPE's default action while serving.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    // Why the service shuts down: Go's context cause, such as "received
    // terminated signal" for SIGTERM and "Zui pipe closed" for -brimfd.
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<String>();
    // A context the signals cancel, as Go's InitWithSignals.
    let signaled = superdb_runtime::Context::new(superdb::Context::new());
    crate::signals::watch(&signaled);
    {
        let done = signaled.done().clone();
        let tx = stop_tx.clone();
        std::thread::Builder::new()
            .name("super-serve-signal".into())
            .spawn(move || {
                let _ = done.recv();
                // Go's signal context's cause.
                let reason = match crate::signals::signal_name() {
                    Some(name) => format!("received {name} signal"),
                    None => "context closed".into(),
                };
                let _ = tx.send(reason);
            })
            .map_err(|e| e.to_string())?;
    }
    if brimfd != -1 {
        watch_brimfd(brimfd, &logger, stop_tx)?;
    }
    let core = Core::new(conf)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("super-serve")
        .build()
        .map_err(|e| e.to_string())?;
    // Go listens on port 0 for an address with an empty port.
    let addr = if listen.ends_with(':') {
        format!("{listen}0")
    } else {
        listen.to_string()
    };
    let server = rt
        .block_on(Server::bind(&addr, logger.named("httpd")))
        .map_err(|e| {
            format!(
                "listen tcp {listen}: bind: {}",
                crate::goerr::errno_text(&e)
            )
        })?;
    if !portfile.is_empty() {
        let port = server.addr().port().to_string();
        superdb_db::storage::replace_file(portfile, 0o644, |w| {
            w.write_all(port.as_bytes())
                .map_err(|e| superdb_db::Error::other(e.to_string()))
        })
        .map_err(|e| e.to_string())?;
    }
    let shutdown = async move {
        tokio::task::spawn_blocking(move || stop_rx.recv().unwrap_or_default())
            .await
            .unwrap_or_default()
    };
    rt.block_on(server.serve(core, shutdown))
        .map_err(|e| e.to_string())
}

/// Go's `watchBrimFd`: shuts the service down when Zui's end of the pipe
/// `fd` closes.
fn watch_brimfd(
    fd: i64,
    logger: &Logger,
    stop: std::sync::mpsc::Sender<String>,
) -> Result<(), String> {
    logger.info("Listening to Zui process pipe", &[("fd", "brimfd".into())]);
    // SAFETY: Zui passes its pipe's read end as fd, which nothing else in
    // this process uses, so the file can own it.
    #[cfg(unix)]
    let mut f = {
        use std::os::fd::FromRawFd;
        let fd = i32::try_from(fd).map_err(|_| format!("bad file descriptor: {fd}"))?;
        unsafe { std::fs::File::from_raw_fd(fd) }
    };
    // On Windows the descriptor is a handle, as Go's os.NewFile takes it.
    #[cfg(windows)]
    let mut f = {
        use std::os::windows::io::FromRawHandle;
        unsafe { std::fs::File::from_raw_handle(fd as isize as std::os::windows::io::RawHandle) }
    };
    std::thread::Builder::new()
        .name("super-serve-brimfd".into())
        .spawn(move || {
            let _ = std::io::copy(&mut f, &mut std::io::sink());
            let _ = stop.send("Zui pipe closed".into());
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_go_duration;

    #[test]
    fn durations() {
        assert_eq!(parse_go_duration("0"), Some(0));
        assert_eq!(parse_go_duration("1s"), Some(1_000_000_000));
        assert_eq!(parse_go_duration("1h30m"), Some(5_400_000_000_000));
        assert_eq!(parse_go_duration("1.5ms"), Some(1_500_000));
        assert_eq!(parse_go_duration("-2us"), Some(-2000));
        assert_eq!(parse_go_duration("1"), None);
        assert_eq!(parse_go_duration(""), None);
        assert_eq!(parse_go_duration("1x"), None);
    }
}
