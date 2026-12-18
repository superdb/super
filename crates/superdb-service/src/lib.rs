//! SuperDB's HTTP service (P4-8 in port/P4-PLAN.md): the port of Go's
//! `service`, `service/auth`, `service/srverr`, `service/logger` and
//! `pkg/httpd`, behind `super db serve`, and the MCP server ([`mcp`], Go's
//! `service/mcp`, P4-10), behind `super db mcp` and the `/mcp` endpoint.
//!
//! * [`Core`] (Go's `service.Core`) holds the lake, the query compiler,
//!   the running queries and the event subscriptions.  [`router`] routes
//!   requests as Go's gorilla/mux routers do and applies Go's middleware:
//!   request IDs, the access log, CORS ([`cors`]) and authentication
//!   ([`auth`]).
//! * [`handlers`] has Go's handlers, [`query`] the streaming of query
//!   results with control messages, and [`events`] the SSE event stream.
//! * [`server`] (Go's `pkg/httpd`) listens, writes the portfile and shuts
//!   down gracefully.
//!
//! The server runs on axum and tokio (P4-PLAN.md, decision 1), but no
//! query or lake operation runs in a tokio task: each runs on a thread of
//! its own ([`Core::run_blocking`]), and query results reach the response
//! through a channel.  The lake (`superdb-db`) stays synchronous.
//!
//! # Shutdown
//!
//! On [`Core::shutdown`] (SIGINT or SIGTERM in `super db serve`), every
//! request's context is canceled, as Go cancels its server's base
//! context: running queries stop with "context canceled", and writes in
//! progress abort and leave the lake as it was (see
//! `superdb_db::database`).  The server stops accepting connections and
//! waits for its requests to end, then for every lake operation's thread
//! to finish, so that nothing is left half-written when the process
//! exits.

pub mod auth;
mod body;
pub mod cors;
mod events;
mod handlers;
pub mod logger;
pub mod mcp;
mod query;
mod request;
pub mod router;
pub mod server;
pub mod srverr;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};

use superdb_client::api;
use superdb_db::Root;
use superdb_db::compiler::Compiler;
use superdb_db::exec::QueryCompiler;
use superdb_db::storage::{Uri, new_local_engine};
use superdb_runtime::context::Context;

pub use auth::AuthConfig;
pub use logger::Logger;
pub use server::Server;

/// The format of responses when a request's `Accept` header doesn't
/// name one (Go's `DefaultFormat`).
pub const DEFAULT_FORMAT: &str = "sup";

/// The page served at `/` (Go's `indexPage`).
const INDEX_PAGE: &str = r#"
<!DOCTYPE html>
<html>
  <title>SuperDB database service</title>
  <body style="padding:10px">
    <h2>super db serve</h2>
    <p>A <a href="https://superdb.org/book/command/db-serve.html">SuperDB database service</a> is listening on this host/port.</p>
    <p>If you're a <a href="https://zui.brimdata.io/">Zui</a> user, connect to this host/port from Zui app in the graphical desktop interface in your operating system (not a web browser).</p>
    <p>If your goal is to perform command line operations against this database, use the <a href="https://superdb.org/book/command/db.html"><code>super db</code></a> command.</p>
  </body>
</html>"#;

/// The service's configuration (Go's `service.Config`).
#[derive(Clone, Default)]
pub struct Config {
    pub auth: AuthConfig,
    pub cors_allowed_origins: Vec<String>,
    /// The format of responses to requests without an `Accept` header
    /// (default [`DEFAULT_FORMAT`]).
    pub default_response_format: String,
    /// The lake's path or URI.
    pub root: String,
    /// What `GET /` serves (default: a page about the service).
    pub root_content: Option<Vec<u8>>,
    /// What `/version` reports (default "unknown").
    pub version: String,
    pub logger: Logger,
    /// Enables the Model Context Protocol (MCP) endpoint at `/mcp`.
    pub mcp: bool,
    /// Makes the MCP endpoint read-only (see [`mcp::Options`]).
    pub mcp_read_only: bool,
    /// The MCP endpoint's include directory (see [`mcp::Options`]).
    pub mcp_include: String,
}

/// Go's `newMCPServer`: the MCP server for the `/mcp` endpoint.  A
/// request from a web page (i.e., with an `Origin` header) is allowed
/// only from an origin allowed by `-cors.origin`, which MCP requires to
/// prevent DNS rebinding attacks.
fn new_mcp_server(root: &Arc<Root>, conf: &Config) -> Arc<mcp::Server> {
    let allowed = conf.cors_allowed_origins.clone();
    let origins = cors::Cors::new(&allowed);
    let allow_origin: mcp::AllowOrigin = Arc::new(move |h: &axum::http::HeaderMap| {
        let origin = h
            .get("origin")
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default();
        !allowed.is_empty() && origins.origin_allowed(&origin)
    });
    Arc::new(mcp::Server::new(
        root.clone(),
        if conf.version.is_empty() {
            "unknown"
        } else {
            &conf.version
        },
        mcp::Options {
            read_only: conf.mcp_read_only,
            include_dir: conf.mcp_include.clone(),
            commit: superdb_db::database::CommitMessage {
                author: "mcp".into(),
                ..Default::default()
            },
            allow_origin: Some(allow_origin),
            local_files: false,
        },
    ))
}

/// The service (Go's `service.Core`).
pub struct Core {
    auth: Option<auth::Authenticator>,
    compiler: Arc<QueryCompiler>,
    cors: cors::Cors,
    default_format: String,
    /// The service's logger, and its "core" logger (Go's).
    root_logger: Logger,
    logger: Logger,
    root: Arc<Root>,
    root_content: Vec<u8>,
    version: String,
    running_queries: Mutex<HashMap<String, Arc<query::QueryStatus>>>,
    subscriptions: Mutex<Vec<tokio::sync::mpsc::Sender<events::Event>>>,
    /// The contexts of the requests in progress, canceled at shutdown.
    contexts: Mutex<HashMap<u64, Weak<Context>>>,
    next_context: AtomicU64,
    shutting_down: AtomicBool,
    /// Set at shutdown, which ends event streams.
    shutdown: tokio::sync::watch::Sender<bool>,
    /// The number of threads running lake operations and queries.
    jobs: Arc<(Mutex<usize>, Condvar)>,
    /// The MCP server of the `/mcp` endpoint, if enabled.
    mcp: Option<Arc<mcp::Server>>,
}

/// The stack of each thread running a query or lake operation: the
/// compiler and the runtime recurse on a query's structure, so they get
/// the `super` command's large stack (address space, not memory, until
/// it's used).
pub(crate) const STACK_SIZE: usize = 512 << 20;

impl Core {
    /// Go's `NewCore`: opens (or creates) the lake and sets up the
    /// service.
    pub fn new(conf: Config) -> Result<Arc<Core>, String> {
        let default_format = if conf.default_response_format.is_empty() {
            DEFAULT_FORMAT.to_string()
        } else {
            conf.default_response_format.clone()
        };
        api::format_to_media_type(&default_format)
            .map_err(|e| format!("invalid default response format: {e}"))?;
        let auth = if conf.auth.enabled {
            Some(auth::Authenticator::new(&conf.auth)?)
        } else {
            None
        };
        if conf.root.is_empty() {
            return Err("root path cannot have scheme \"\"".into());
        }
        let uri = Uri::parse(&conf.root).map_err(|e| e.to_string())?;
        let engine = match &uri {
            Uri::File(_) => Arc::new(new_local_engine()),
            // S3 comes with P4-11.
            Uri::Remote(r) if r.scheme == "s3" => {
                return Err(format!(
                    "not yet supported by the Rust port: {} root",
                    r.scheme
                ));
            }
            Uri::Remote(r) => return Err(format!("root path cannot have scheme {:?}", r.scheme)),
            Uri::Stdio { .. } => return Err("root path cannot have scheme \"stdio\"".into()),
        };
        let root = Root::create_or_open(engine, uri.clone()).map_err(|e| e.to_string())?;
        let root = Arc::new(root);
        let root_for_mcp = root.clone();
        let compiler = Arc::new(QueryCompiler::new(superdb_db::exec::Environment::new(
            superdb_db::exec::Engine::Remote,
            Some(root.clone()),
        )));
        let logger = conf.logger.named("core");
        let core = Arc::new(Core {
            auth,
            compiler,
            cors: cors::Cors::new(&conf.cors_allowed_origins),
            default_format,
            root_logger: conf.logger.clone(),
            logger: logger.clone(),
            root,
            root_content: conf
                .root_content
                .clone()
                .unwrap_or_else(|| INDEX_PAGE.as_bytes().to_vec()),
            version: if conf.version.is_empty() {
                "unknown".into()
            } else {
                conf.version.clone()
            },
            running_queries: Mutex::new(HashMap::new()),
            subscriptions: Mutex::new(Vec::new()),
            contexts: Mutex::new(HashMap::new()),
            next_context: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            shutdown: tokio::sync::watch::channel(false).0,
            jobs: Arc::new((Mutex::new(0), Condvar::new())),
            mcp: conf.mcp.then(|| new_mcp_server(&root_for_mcp, &conf)),
        });
        logger.info(
            "Started",
            &[
                ("auth_enabled", conf.auth.enabled.into()),
                ("mcp_enabled", conf.mcp.into()),
                ("root", uri.to_string().into()),
                ("version", core.version.clone().into()),
            ],
        );
        Ok(core)
    }

    /// The lake.
    pub fn root(&self) -> &Arc<Root> {
        &self.root
    }

    /// The compiler of the lake's queries and writes.
    fn compiler(&self) -> &dyn Compiler {
        &*self.compiler
    }

    /// A context for one request, with a type context of its own, which
    /// shutdown cancels.  Dropping the returned guard cancels it too, so a
    /// request whose client goes away stops its work.
    pub(crate) fn request_context(self: &Arc<Core>) -> RequestContext {
        let ctx = Context::new(superdb::Context::new());
        let id = self.next_context.fetch_add(1, Ordering::Relaxed);
        self.contexts
            .lock()
            .unwrap()
            .insert(id, Arc::downgrade(&ctx));
        // Checked after the insert, so shutdown cancels it either way.
        if self.shutting_down.load(Ordering::SeqCst) {
            ctx.cancel();
        }
        RequestContext {
            ctx,
            id,
            core: Arc::downgrade(self),
        }
    }

    /// Starts shutting down: cancels every request's context and ends the
    /// event streams (Go cancels its server's base context).
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let contexts: Vec<_> = self.contexts.lock().unwrap().values().cloned().collect();
        for c in contexts {
            if let Some(c) = c.upgrade() {
                c.cancel();
            }
        }
        self.shutdown.send_replace(true);
    }

    /// Whether [`Core::shutdown`] was called.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Waits until no lake operation is running: no thread started by
    /// [`Core::run_blocking`] and no query that writes (see
    /// [`Core::job_guard`]).  Read-only queries aren't waited for: shutdown
    /// cancels them, and they have nothing to roll back.
    pub fn wait_jobs(&self) {
        let (n, cv) = &*self.jobs;
        let mut n = n.lock().unwrap();
        while *n > 0 {
            n = cv.wait(n).unwrap();
        }
    }

    /// The number of lake operations running.
    pub fn running_jobs(&self) -> usize {
        *self.jobs.0.lock().unwrap()
    }

    /// Counts a lake operation until the returned guard drops, so that
    /// [`Core::wait_jobs`] waits for it.
    pub(crate) fn job_guard(&self) -> JobGuard {
        *self.jobs.0.lock().unwrap() += 1;
        JobGuard(self.jobs.clone())
    }

    /// Starts `f` on a thread of its own, counted as a lake operation
    /// until it returns.
    pub(crate) fn spawn_job(&self, name: &str, f: impl FnOnce() + Send + 'static) {
        let guard = self.job_guard();
        self.spawn_thread(name, move || {
            let _guard = guard;
            f()
        });
    }

    /// Starts `f` on a thread of its own, uncounted.
    pub(crate) fn spawn_thread(&self, name: &str, f: impl FnOnce() + Send + 'static) {
        let res = std::thread::Builder::new()
            .name(name.into())
            .stack_size(STACK_SIZE)
            .spawn(f);
        if res.is_err() {
            // A guard the closure held was dropped with it, so the count
            // is right; the caller sees its result channel closed.
            self.logger.error("Cannot start a thread", &[]);
        }
    }

    /// Runs `f` on a thread of its own (never in a tokio task) and returns
    /// its result, or its panic.
    pub(crate) async fn run_blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, router::Panic> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.spawn_job("super-service", move || {
            let _ = tx.send(router::catch_panic(f));
        });
        rx.await.unwrap_or_else(|_| {
            Err(router::Panic {
                value: "cannot start a thread".into(),
                stack: String::new(),
            })
        })
    }
}

pub(crate) struct JobGuard(Arc<(Mutex<usize>, Condvar)>);

impl Drop for JobGuard {
    fn drop(&mut self) {
        let (n, cv) = &*self.0;
        *n.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        cv.notify_all();
    }
}

/// A request's context (see [`Core::request_context`]).
pub(crate) struct RequestContext {
    ctx: Arc<Context>,
    id: u64,
    pub(crate) core: Weak<Core>,
}

impl RequestContext {
    pub(crate) fn ctx(&self) -> &Arc<Context> {
        &self.ctx
    }
}

impl Drop for RequestContext {
    fn drop(&mut self) {
        self.ctx.cancel();
        if let Some(core) = self.core.upgrade() {
            core.contexts.lock().unwrap().remove(&self.id);
        }
    }
}
