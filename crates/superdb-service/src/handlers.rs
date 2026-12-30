//! The API's handlers but queries and events (Go's `service/handlers.go`).
//!
//! Each handler does its lake work on a thread of its own
//! ([`Core::run_blocking`]), in the request's context, so that shutdown
//! or a client going away cancels it.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use superdb::Value;
use superdb_client::api;
use superdb_compiler::ast::Marshal as AstMarshal;
use superdb_compiler::parser;
use superdb_dag::Uuid;
use superdb_db::database::CommitMessage;
use superdb_db::{ErrorKind, Table};
use superdb_runtime::vio::Puller;
use superdb_sio::anyio;

use crate::Core;
use crate::body::BodyReader;
use crate::events::publish_event;
use crate::request::{Reply, Request, Writer};
use crate::srverr::{Error, Kind};

/// Unwraps a step's result or returns its reply.
macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(reply) => return reply,
        }
    };
}
pub(crate) use tri;

/// Runs `f` on a thread of its own and maps a panic to Go's recovered
/// panic: logged, and the response left empty.
async fn blocking<T: Send + 'static>(
    c: &Arc<Core>,
    w: &Writer,
    id: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Reply> {
    match c.run_blocking(f).await {
        Ok(v) => Ok(v),
        Err(p) => {
            crate::router::log_panic(&c.logger, id, &p);
            Err(w.empty(StatusCode::OK))
        }
    }
}

/// Go's `Request.TableID`: the path's table, by ID or name.  Like all of
/// the lake's I/O, the lookup runs off the runtime's worker threads.
/// (It takes what it needs of `r` before it waits, since a `&Request`
/// can't be held across an await: its body isn't `Sync`.)
fn table_id(
    c: &Arc<Core>,
    r: &Request,
    w: &Writer,
) -> impl Future<Output = Result<Uuid, Reply>> + Send + use<> {
    let s = r.string_from_path(w, "table");
    let (c, w, id) = (c.clone(), w.clone(), r.id.clone());
    async move { table_id_of(&c, &w, &id, s?).await }
}

async fn table_id_of(c: &Arc<Core>, w: &Writer, rid: &str, s: String) -> Result<Uuid, Reply> {
    let (cc, name) = (c.clone(), s.clone());
    let res = blocking(c, w, rid, move || {
        if let Ok(id) = superdb_db::dbid::parse_id(&name)
            && cc.root.open_table(id).is_ok()
        {
            return Ok(id);
        }
        cc.root.table_id(&name)
    })
    .await?;
    match res {
        Ok(id) => Ok(id),
        Err(e) if e.kind() == ErrorKind::TableNotFound => Err(w.error(e.into())),
        Err(e) => Err(w.error(Error::invalid(format!("invalid path param {s:?}: {e}")))),
    }
}

/// Go's `Request.openTable`.
fn open_table(
    c: &Arc<Core>,
    r: &Request,
    w: &Writer,
) -> impl Future<Output = Result<Table, Reply>> + Send + use<> {
    let table = table_id(c, r, w);
    let (c, w, rid) = (c.clone(), w.clone(), r.id.clone());
    async move {
        let id = table.await?;
        let cc = c.clone();
        lake(&c, &w, &rid, move || cc.root.open_table(id)).await
    }
}

/// Runs `f`, some of the lake's I/O, off the runtime's worker threads
/// (see [`blocking`]), with its error as the response.
async fn lake<T: Send + 'static>(
    c: &Arc<Core>,
    w: &Writer,
    id: &str,
    f: impl FnOnce() -> Result<T, superdb_db::Error> + Send + 'static,
) -> Result<T, Reply> {
    blocking(c, w, id, f).await?.map_err(|e| w.error(e.into()))
}

pub(crate) async fn auth_identity(_c: Arc<Core>, w: Writer, r: Request) -> Response {
    w.respond(
        StatusCode::OK,
        &api::AuthIdentityResponse {
            tenant_id: r.identity.tenant_id.clone(),
            user_id: r.identity.user_id.clone(),
        },
    )
}

pub(crate) async fn auth_method(c: Arc<Core>, w: Writer, _r: Request) -> Response {
    match &c.auth {
        None => w.respond(
            StatusCode::OK,
            &api::AuthMethodResponse {
                kind: api::AUTH_METHOD_NONE.into(),
                auth0: None,
            },
        ),
        Some(a) => w.respond(StatusCode::OK, a.method_response()),
    }
}

/// Parses query text as Go's `parser.ParseText`, with its compilation
/// errors as an invalid request's.
pub(crate) fn parse(text: &str) -> Result<parser::AST, Error> {
    parser::parse_text(text).map_err(parser_error)
}

pub(crate) fn parse_query(req: &api::QueryRequest) -> Result<parser::AST, Error> {
    let mut ast = parse(&req.query)?;
    // Without packages from the client, imports are reported as unavailable
    // when the query is compiled.
    if !req.packages.is_empty() {
        parser::link(&mut ast, &req.bundle()).map_err(parser_error)?;
    }
    Ok(ast)
}

fn parser_error(e: parser::Error) -> Error {
    match e {
        parser::Error::Parse(list) => Error::from(list).with_kind(Kind::Invalid),
        e => Error::invalid(e.to_string()),
    }
}

pub(crate) async fn compile(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let req: api::QueryRequest = tri!(r.unmarshal(&w).await);
    let id = r.id.clone();
    let w2 = w.clone();
    // The AST is marshaled without type names, as by `super compile`.
    let res = tri!(
        blocking(&c, &w, &id, move || {
            let ast = parse(&req.query)?;
            Ok::<Value, Error>(ast.parsed().marshal())
        })
        .await
    );
    match res {
        Ok(v) => w2.respond_value(StatusCode::OK, &superdb::Context::new(), &v),
        Err(e) => w2.error(e),
    }
}

pub(crate) async fn query_describe(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let req: api::QueryRequest = tri!(r.unmarshal(&w).await);
    let id = r.id.clone();
    let root = c.root.clone();
    let res = tri!(
        blocking(&c, &w, &id, move || {
            let env =
                superdb_db::exec::Environment::new(superdb_db::exec::Engine::Remote, Some(root))
                    .compiler_env();
            // Go's describe.Analyze parses the text and analyzes it, with
            // any error as an invalid request.
            let ast = parse_query(&req)?;
            // describe::analyze without losing the semantic pass's error
            // list, which the response gives as compilation_errors.
            let main = superdb_compiler::semantic::analyze(&ast, &env, false)
                .map_err(|list| Error::from(list).with_kind(Kind::Invalid))?;
            superdb_compiler::describe::analyze_dag(&main, &env).map_err(Error::invalid)
        })
        .await
    );
    match res {
        Ok(info) => w.respond(StatusCode::OK, &info),
        Err(e) => w.error(e.with_kind(Kind::Invalid)),
    }
}

pub(crate) async fn branch_get(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let branch = tri!(r.string_from_path(&w, "branch"));
    let table = tri!(open_table(&c, &r, &w).await);
    if !branch.is_empty() {
        let b = tri!(lake(&c, &w, &r.id, move || table.lookup_branch_by_name(&branch)).await);
        return w.respond(
            StatusCode::OK,
            &api::CommitResponse {
                commit: b.commit,
                warnings: Vec::new(),
            },
        );
    }
    let cc = c.clone();
    let config = tri!(blocking(&c, &w, &r.id, move || table_config(&cc, &table)).await);
    w.respond(StatusCode::OK, &config)
}

fn table_config(c: &Core, table: &Table) -> superdb_db::tables::Config {
    c.root
        .tables()
        .lookup_by_id(table.id())
        .unwrap_or_else(|_| superdb_db::tables::Config::new(table.name(), Vec::new(), 0, 0))
}

pub(crate) async fn table_stats(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let table = tri!(open_table(&c, &r, &w).await);
    let id = r.id.clone();
    let res = tri!(
        blocking(&c, &w, &id, move || {
            let branch = table.open_branch_by_name("main")?;
            match table.snapshot(branch.commit()) {
                Ok(snap) => Ok(Some(superdb_db::exec::stats::table_stats(&table, &*snap))),
                // Go answers 204 for a table with no commits
                // (journal.ErrEmpty).
                Err(_) if branch.commit() == Uuid::default() => Ok(None),
                Err(e) => Err(e),
            }
        })
        .await
    );
    match res {
        Ok(Some(stats)) => w.respond(StatusCode::OK, &stats),
        Ok(None) => w.empty(StatusCode::NO_CONTENT),
        Err(e) => w.error(e.into()),
    }
}

pub(crate) async fn table_post(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let req: api::TablePostRequest = tri!(r.unmarshal(&w).await);
    let mut typ = None;
    let sctx = superdb::Context::new();
    if !req.typ.is_empty() {
        let v = tri!(
            superdb::sup::parse_value(&sctx, &req.typ)
                .map_err(|e| w.error(Error::invalid(e.to_string())))
        );
        match &v {
            Value::Type(t) => typ = Some(t.clone()),
            other => {
                return w.error(Error::invalid(format!(
                    "bad type: {}",
                    superdb::sup::format_value(other)
                )));
            }
        }
    }
    let id = r.id.clone();
    let root = c.root.clone();
    let res = tri!(
        blocking(&c, &w, &id, move || {
            let t = root.create_table(
                &req.name,
                req.sort_keys,
                req.object_cap,
                req.frame_cap,
                typ.as_ref(),
                req.sql,
            )?;
            Ok::<_, superdb_db::Error>((t.id(), t.main()?))
        })
        .await
    );
    match res {
        Ok((table_id, meta)) => {
            let res = w.respond(StatusCode::OK, &meta);
            publish_event(&c, &w, "table-new", &api::EventTable { table_id });
            res
        }
        Err(e) => w.error(e.into()),
    }
}

pub(crate) async fn table_put(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let req: api::TablePutRequest = tri!(r.unmarshal(&w).await);
    let id = tri!(table_id(&c, &r, &w).await);
    let cc = c.clone();
    tri!(lake(&c, &w, &r.id, move || cc.root.rename_table(id, &req.name)).await);
    let res = w.empty(StatusCode::NO_CONTENT);
    publish_event(&c, &w, "table-update", &api::EventTable { table_id: id });
    res
}

pub(crate) async fn branch_post(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let req: api::BranchPostRequest = tri!(r.unmarshal(&w).await);
    let table_id = tri!(table_id(&c, &r, &w).await);
    let Ok(commit) = superdb_db::dbid::parse_id(&req.commit) else {
        return w.error(Error::invalid(format!(
            "invalid commit object: {}",
            req.commit
        )));
    };
    let cc = c.clone();
    let res = tri!(
        blocking(&c, &w, &r.id, move || {
            cc.root.create_branch(table_id, &req.name, commit)
        })
        .await
    );
    match res {
        Ok(branch) => {
            let res = w.respond(StatusCode::OK, &branch);
            publish_event(
                &c,
                &w,
                "branch-update",
                &api::EventBranch {
                    table_id,
                    branch: branch.name.clone(),
                },
            );
            res
        }
        Err(e) => w.error(e.into()),
    }
}

fn commit_event(
    commit_id: Uuid,
    table_id: Uuid,
    branch: &str,
    parent: &str,
) -> api::EventBranchCommit {
    api::EventBranchCommit {
        commit_id,
        table_id,
        branch: branch.into(),
        parent: parent.into(),
    }
}

/// The response to a commit, and its event.
fn committed(
    c: &Core,
    w: &Writer,
    commit: Uuid,
    table_id: Uuid,
    branch: &str,
    parent: &str,
) -> Response {
    let res = w.respond(
        StatusCode::OK,
        &api::CommitResponse {
            commit,
            warnings: Vec::new(),
        },
    );
    publish_event(
        c,
        w,
        "branch-commit",
        &commit_event(commit, table_id, branch, parent),
    );
    res
}

pub(crate) async fn revert(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let table_id = tri!(table_id(&c, &r, &w).await);
    let branch = tri!(r.string_from_path(&w, "branch"));
    let commit = tri!(r.id_from_path(&w, "commit"));
    let message = tri!(r.commit_message(&w));
    let (root, rctx, b) = (c.root.clone(), w.rctx().clone(), branch.clone());
    let res = tri!(
        blocking(&c, &w, &r.id, move || {
            root.revert(&rctx, table_id, &b, commit, &message.author, &message.body)
        })
        .await
    );
    match res {
        Ok(commit) => committed(&c, &w, commit, table_id, &branch, ""),
        Err(e) => w.error(e.into()),
    }
}

pub(crate) async fn branch_merge(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let table_id = tri!(table_id(&c, &r, &w).await);
    let parent = tri!(r.string_from_path(&w, "branch"));
    let child = tri!(r.string_from_path(&w, "child"));
    let message = tri!(r.commit_message(&w));
    let (root, rctx) = (c.root.clone(), w.rctx().clone());
    let (p, ch) = (parent.clone(), child.clone());
    let res = tri!(
        blocking(&c, &w, &r.id, move || {
            root.merge_branch(&rctx, table_id, &ch, &p, &message.author, &message.body)
        })
        .await
    );
    match res {
        Ok(commit) => committed(&c, &w, commit, table_id, &child, &parent),
        Err(e) => w.error(e.into()),
    }
}

pub(crate) async fn table_delete(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let name = tri!(r.optional_query_param(&w, "name"));
    let id = tri!(table_id(&c, &r, &w).await);
    let root = c.root.clone();
    let res = tri!(
        blocking(&c, &w, &r.id, move || {
            match name {
                None => root.remove_table(id),
                Some(name) => root.remove_table_named(id, &name),
            }
        })
        .await
    );
    if let Err(e) = res {
        return w.error(e.into());
    }
    let res = w.empty(StatusCode::NO_CONTENT);
    publish_event(&c, &w, "table-delete", &api::EventTable { table_id: id });
    res
}

pub(crate) async fn branch_delete(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let table_id = tri!(table_id(&c, &r, &w).await);
    let branch = tri!(r.string_from_path(&w, "branch"));
    let (cc, b) = (c.clone(), branch.clone());
    tri!(lake(&c, &w, &r.id, move || cc.root.remove_branch(table_id, &b)).await);
    let res = w.empty(StatusCode::NO_CONTENT);
    publish_event(
        &c,
        &w,
        "branch-delete",
        &api::EventBranch { table_id, branch },
    );
    res
}

/// The errors of a load that Go reports as invalid requests, with Go's
/// messages.
fn load_error(e: superdb_db::Error) -> Error {
    let msg = e.message();
    if e.kind() == ErrorKind::EmptyTransaction {
        return Error::invalid("no records in request");
    }
    if msg.starts_with("cannot parse SUP string") {
        return Error::invalid("invalid commit metadata in request");
    }
    let err = Error::from(e.clone());
    if msg.contains(superdb_db::cast::CAST_FAILED) {
        return err.with_kind(Kind::Invalid);
    }
    err
}

pub(crate) async fn branch_load(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let branch_name = tri!(r.string_from_path(&w, "branch"));
    let format = tri!(r.format(&w, "auto"));
    let mut delim = None;
    let s = r.query_param("csv.delim");
    if !s.is_empty() {
        if s.len() != 1 {
            return w.error(Error::invalid(
                r#"invalid query param "csv.delim": must be exactly one character"#,
            ));
        }
        delim = Some(char::from(s.as_bytes()[0]));
    }
    let message = tri!(r.commit_message(&w));
    let table = tri!(open_table(&c, &r, &w).await);
    let (t, bn) = (table.clone(), branch_name.clone());
    let branch = tri!(lake(&c, &w, &r.id, move || t.open_branch_by_name(&bn)).await);
    let (body, task) = BodyReader::new(std::mem::take(&mut r.body), c.shutdown.subscribe());
    let rctx = w.rctx().clone();
    let res = blocking(&c, &w, &r.id, move || {
        load(&rctx, &branch, body, &format, delim, &message)
    })
    .await;
    // The load has dropped the body's reader; the server gets back what's
    // left of the body once the forwarding task ends (see BodyReader).
    task.done().await;
    let res = tri!(res);
    match res {
        Ok((commit, warnings)) => {
            let res = w.respond(StatusCode::OK, &api::CommitResponse { commit, warnings });
            publish_event(
                &c,
                &w,
                "branch-commit",
                &commit_event(commit, table.id(), &branch_name, ""),
            );
            res
        }
        Err(e) => w.error(e),
    }
}

/// The work of [`branch_load`]: reads the body in `format` and loads its
/// values, with the read errors as warnings (Go's `warningsReader`).
fn load(
    rctx: &Arc<superdb_runtime::context::Context>,
    branch: &superdb_db::Branch,
    body: BodyReader,
    format: &str,
    delim: Option<char>,
    message: &CommitMessage,
) -> Result<(Uuid, Vec<String>), Error> {
    let input = anyio::gunzip(anyio::Input::from_reader(body))?;
    let input = if format == "parquet" {
        // Parquet needs to seek: copy the body to a temporary file.
        let mut f = tempfile::tempfile().map_err(|e| Error::other(e.to_string()))?;
        let mut src: Box<dyn std::io::Read> = match input.into_source() {
            anyio::Source::Seek(r) => Box::new(r),
            anyio::Source::Stream(r) => r,
        };
        std::io::copy(&mut src, &mut f).map_err(|e| Error::other(e.to_string()))?;
        std::io::Seek::rewind(&mut f).map_err(|e| Error::other(e.to_string()))?;
        anyio::Input::from_seekable(f)
    } else {
        input
    };
    let mut opts = anyio::ReaderOpts {
        format: format.to_string(),
        ..Default::default()
    };
    if let Some(d) = delim {
        opts.csv.delim = d;
    }
    let reader =
        anyio::new_reader(&rctx.sctx, input, &opts).map_err(|e| Error::invalid(e.to_string()))?;
    let mut puller = crate::body::WarningsReader::new(rctx, reader);
    let res = branch.load(
        rctx,
        &mut puller,
        &message.author,
        &message.body,
        &message.meta,
    );
    let _ = puller.pull(true);
    let commit = res.map_err(load_error)?;
    Ok((commit, puller.warnings))
}

pub(crate) async fn compact(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let req: api::CompactRequest = tri!(r.unmarshal(&w).await);
    let branch_name = tri!(r.string_from_path(&w, "branch"));
    let message = tri!(r.commit_message(&w));
    let table = tri!(open_table(&c, &r, &w).await);
    let (rctx, compiler, cc) = (w.rctx().clone(), c.compiler.clone(), c.clone());
    let bn = branch_name.clone();
    let res = tri!(
        blocking(&c, &w, &r.id, move || {
            let _ = &cc;
            let branch = table.open_branch_by_name(&bn)?;
            let commit = branch.compact(
                &rctx,
                &*compiler,
                &req.object_ids,
                &message.author,
                &message.body,
                &message.meta,
            )?;
            Ok::<_, superdb_db::Error>((commit, table.id()))
        })
        .await
    );
    match res {
        Ok((commit, table_id)) => committed(&c, &w, commit, table_id, &branch_name, ""),
        Err(e) => w.error(e.into()),
    }
}

pub(crate) async fn delete(c: Arc<Core>, w: Writer, mut r: Request) -> Response {
    let branch_name = tri!(r.string_from_path(&w, "branch"));
    let message = tri!(r.commit_message(&w));
    let payload: api::DeleteRequest = tri!(r.unmarshal(&w).await);
    let table = tri!(open_table(&c, &r, &w).await);
    let (t, bn) = (table.clone(), branch_name.clone());
    let branch = tri!(lake(&c, &w, &r.id, move || t.open_branch_by_name(&bn)).await);
    let table_id = table.id();
    let (rctx, compiler) = (w.rctx().clone(), c.compiler.clone());
    let res = if !payload.object_ids.is_empty() {
        if !payload.where_.is_empty() {
            return w.error(Error::invalid("object_ids and where cannot both be set"));
        }
        let ids = tri!(
            superdb_db::dbid::parse_ids(&payload.object_ids)
                .map_err(|e| w.error(Error::invalid(e.to_string())))
        );
        tri!(
            blocking(&c, &w, &r.id, move || {
                branch
                    .delete(&rctx, &ids, &message.author, &message.body)
                    .map_err(Error::from)
            })
            .await
        )
    } else {
        if payload.where_.is_empty() {
            return w.error(Error::invalid("either object_ids or where must be set"));
        }
        let ast = match parse(&payload.where_) {
            Ok(ast) => ast,
            Err(e) => return w.error(e),
        };
        tri!(
            blocking(&c, &w, &r.id, move || {
                branch
                    .delete_where(
                        &rctx,
                        &*compiler,
                        &ast,
                        &message.author,
                        &message.body,
                        &message.meta,
                    )
                    .map_err(|e| {
                        let invalid = e.kind() == ErrorKind::EmptyTransaction
                            || e.message() == INVALID_DELETE_WHERE;
                        let err = Error::from(e);
                        if invalid {
                            err.with_kind(Kind::Invalid)
                        } else {
                            err
                        }
                    })
            })
            .await
        )
    };
    match res {
        Ok(commit) => committed(&c, &w, commit, table_id, &branch_name, ""),
        Err(e) => w.error(e),
    }
}

/// Go's `compiler.InvalidDeleteWhereQuery`.
const INVALID_DELETE_WHERE: &str = "invalid delete where query: must be a single filter operation";

/// The table of a vacate or vacuum, by name or ID (Go's `db/api` local
/// `lookupTable`).
fn lookup_table(c: &Core, name: &str) -> Result<Table, superdb_db::Error> {
    if name.is_empty() {
        return Err(superdb_db::Error::other("no table name provided"));
    }
    if let Ok(id) = superdb_db::dbid::parse_id(name)
        && let Ok(t) = c.root.open_table(id)
    {
        return Ok(t);
    }
    c.root.open_table(c.root.table_id(name)?)
}

pub(crate) async fn vacate(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let table = tri!(r.string_from_path(&w, "table"));
    let dryrun = tri!(r.bool_from_query(&w, "dryrun"));
    let s = r.query_param("ts");
    if s.is_empty() {
        return w.error(Error::invalid("missing required query param: ts"));
    }
    let ts = match superdb::sup::parse_primitive("timestamp", &s) {
        Ok(Value::Timestamp(ts)) => ts,
        Ok(_) => return w.error(Error::invalid(format!("invalid timestamp value {s:?}"))),
        Err(e) => {
            return w.error(Error::invalid(format!(
                "invalid timestamp value {s:?}: {e}"
            )));
        }
    };
    let cc = c.clone();
    let res = tri!(
        blocking(&c, &w, &r.id, move || lookup_table(&cc, &table)?
            .vacate(ts, dryrun))
        .await
    );
    match res {
        Ok(commit_ids) => w.respond(StatusCode::OK, &api::VacateResponse { commit_ids }),
        Err(e) => w.error(e.into()),
    }
}

pub(crate) async fn vacuum(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let table = tri!(r.string_from_path(&w, "table"));
    let revision = tri!(r.string_from_path(&w, "revision"));
    let dryrun = tri!(r.bool_from_query(&w, "dryrun"));
    let cc = c.clone();
    let res = tri!(
        blocking(&c, &w, &r.id, move || {
            let t = lookup_table(&cc, &table)?;
            let commit = t.resolve_revision(&revision)?;
            t.vacuum(commit, dryrun)
        })
        .await
    );
    match res {
        Ok(object_ids) => w.respond(StatusCode::OK, &api::VacuumResponse { object_ids }),
        Err(e) => w.error(e.into()),
    }
}
