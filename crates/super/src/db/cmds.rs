//! The small subcommands of `super db`, each a port of the Go package of
//! its name under `cmd/super/db`.  `load`, `manage` and `compile` have
//! modules of their own; `serve` is `crate::dbserve` (P4-8) and `mcp`
//! (P4-10) is a stub.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use superdb_client::Connection;
use superdb_client::api::{AUTH_METHOD_AUTH0, AUTH_METHOD_NONE, AuthMethodAuth0Details};
use superdb_client::auth0::{self, Store};
use superdb_db::api::is_remote;
use superdb_db::database::Database;
use superdb_db::dbid::{self, Committish};
use superdb_sio::uri::Uri;

use super::flags::{self, CommitFlags, ERR_NO_HEAD, TableFlags};
use super::{Db, confirm, new_context, plural, query_to_output, say};
use crate::charm::{Command, CommandRef, Error, Spec};
use crate::cli::outputflags;
use crate::goflag::FlagSet;

/// A subcommand's flags and run method.
pub trait Sub: 'static {
    /// Defines the subcommand's flags.
    fn new(fs: &mut FlagSet) -> Self;
    /// Runs the subcommand with its parent `db`.
    fn run(&self, db: &Db, args: &[String]) -> Result<(), Error>;
}

/// A subcommand of `super db`.
pub struct SubCommand<S> {
    parent: CommandRef,
    sub: S,
}

/// The constructor of subcommand `S`.
pub fn construct<S: Sub>(
    parent: Option<&CommandRef>,
    fs: &mut FlagSet,
) -> Result<CommandRef, Error> {
    Ok(Rc::new(SubCommand {
        parent: parent.expect("a db subcommand has a parent").clone(),
        sub: S::new(fs),
    }))
}

impl<S: Sub> Command for SubCommand<S> {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn run(&self, args: &[String]) -> Result<(), Error> {
        self.sub.run(Db::of(&self.parent), args)
    }
}

/// A spec for subcommand `S`.
pub fn sub_spec<S: Sub>(
    name: &'static str,
    usage: &'static str,
    short: &'static str,
    long: &'static str,
) -> Spec {
    let mut s = Spec::new(name, construct::<S>);
    s.usage = usage;
    s.short = short;
    s.long = long;
    s
}

fn err(e: impl std::fmt::Display) -> Error {
    Error::Msg(e.to_string())
}

/// The ID of the table named `name`.
fn table_id(db: &dyn Database, name: &str) -> Result<superdb_dag::Uuid, Error> {
    db.table_id(&new_context(), name).map_err(err)
}

// ---- attach -------------------------------------------------------------

pub fn attach_spec() -> Spec {
    sub_spec::<Attach>(
        "attach",
        "attach [options] [location]",
        "attach a database or show the current attachment",
        "\n   The location may be a directory, an s3:// URL, or an http(s) URL of a\n   SuperDB service. With no argument, attach shows the current attachment.\n   See https://superdb.org/command/db.html#super-db-attach\n   ",
    )
}

struct Attach {
    launch_browser: Rc<Cell<bool>>,
    login: Rc<Cell<bool>>,
    token: Rc<RefCell<String>>,
}

impl Sub for Attach {
    fn new(fs: &mut FlagSet) -> Attach {
        Attach {
            launch_browser: fs.bool_var(
                "launchbrowser",
                true,
                "launch a browser for service login",
            ),
            login: fs.bool_var(
                "login",
                false,
                "log in even if credentials are already stored",
            ),
            token: fs.string_var(
                "token",
                "",
                "store this raw access token instead of prompting for login",
            ),
        }
    }

    fn run(&self, db: &Db, args: &[String]) -> Result<(), Error> {
        db.init(&[])?;
        let loc = match args {
            [] => return self.status(db),
            [loc] => loc,
            _ => return Err("attach takes at most one location".into()),
        };
        let u = Uri::parse(loc.trim_end_matches('/'))?.to_string();
        if is_remote(&u) {
            self.attach_service(db, &u)?;
        } else if let Err(e) =
            superdb_db::api::open_local_db(&u, &superdb_db::exec::new_compiler_for_db)
        {
            if e.kind() == superdb_db::ErrorKind::DatabaseNotExist {
                return Err(format!("{e}\n(hint: run 'super db init {u}' first)").into());
            }
            return Err(err(e));
        }
        flags::write_attach(&u)?;
        flags::clear_head()?;
        say(db.flags.quiet(), format!("Attached to {u}"));
        Ok(())
    }
}

impl Attach {
    fn attach_service(&self, db: &Db, url: &str) -> Result<(), Error> {
        let conn = Connection::new(url);
        conn.ping()
            .map_err(|e| format!("cannot reach {url}: {e}"))?;
        let credentials = db.flags.auth_store();
        let key = conn.host_url().to_string();
        let token = self.token.borrow().clone();
        if !token.is_empty() {
            // With -token, just store the token.
            let mut tokens = credentials.tokens(&key).map_err(err)?.unwrap_or_default();
            tokens.access = token;
            return credentials.set_tokens(&key, tokens).map_err(err);
        }
        let tokens = credentials.tokens(&key).map_err(err)?;
        if tokens.is_some() && !self.login.get() {
            return Ok(());
        }
        let method = conn
            .auth_method()
            .map_err(|e| format!("failed to obtain authentication method: {e}"))?;
        match method.kind.as_str() {
            AUTH_METHOD_NONE => Ok(()),
            AUTH_METHOD_AUTH0 => {
                let details = method.auth0.unwrap_or_default();
                self.login_auth0(details, &credentials, &key)
            }
            k => Err(format!("service at {key} requires unknown authentication method {k}").into()),
        }
    }

    /// Go's `loginAuth0`: the device code flow.
    fn login_auth0(
        &self,
        m: AuthMethodAuth0Details,
        secrets: &Store,
        key: &str,
    ) -> Result<(), Error> {
        println!("method {}", m.client_id);
        println!("domain {}", m.domain);
        println!("audience {}", m.audience);
        let client = auth0::Client::new(m).map_err(err)?;
        let dcr = client
            .get_device_code("openid email profile offline_access")
            .map_err(err)?;
        println!(
            "Complete authentication at {}",
            dcr.verification_uri_complete
        );
        println!("Verification code: {}", dcr.user_code);
        if self.launch_browser.get() {
            open_browser(&dcr.verification_uri_complete);
        }
        let tokens = client
            .poll_device_code_tokens(&new_context(), &dcr)
            .map_err(err)?;
        secrets
            .set_tokens(key, tokens)
            .map_err(|e| format!("failed to save credentials file: {e}"))?;
        println!("Login successful, stored credentials for {key}");
        Ok(())
    }

    /// Go's `status`: the attachment and, for a service, how it
    /// authenticates.
    fn status(&self, db: &Db) -> Result<(), Error> {
        let u = db.flags.uri()?.to_string();
        println!("Attached to {u}");
        if !is_remote(&u) {
            return Ok(());
        }
        let conn = db.flags.connection()?;
        let method = conn.auth_method().map_err(err)?;
        let kind = if method.kind.is_empty() {
            "none"
        } else {
            method.kind.as_str()
        };
        println!("Auth method: {kind}");
        if method.kind == AUTH_METHOD_AUTH0 {
            let Ok(id) = conn.auth_identity() else {
                println!("Not logged in (run \"super db attach -login\")");
                return Ok(());
            };
            // Go's json.MarshalIndent(id, "", "\t").
            let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
            println!(
                "{{\n\t\"tenant_id\": {},\n\t\"user_id\": {}\n}}",
                q(&id.tenant_id),
                q(&id.user_id)
            );
        }
        Ok(())
    }
}

/// Go's `browser.OpenURL`, whose errors Go ignores.
fn open_browser(url: &str) {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(cmd)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

// ---- branch -------------------------------------------------------------

pub fn branch_spec() -> Spec {
    sub_spec::<BranchCmd>(
        "branch",
        "branch new-branch [base]",
        "create a new branch",
        "\nSee https://superdb.org/command/db.html#super-db-branch\n",
    )
}

struct BranchCmd {
    delete: Rc<Cell<bool>>,
    output: outputflags::Flags,
    table: TableFlags,
}

impl Sub for BranchCmd {
    fn new(fs: &mut FlagSet) -> BranchCmd {
        let delete = fs.bool_var("d", false, "delete the branch instead of creating it");
        let mut output = outputflags::Flags::default();
        *output.format.borrow_mut() = "db".into();
        output.set_flags(fs);
        let mut table = TableFlags::default();
        table.set_flags(fs);
        BranchCmd {
            delete,
            output,
            table,
        }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[&|| self.output.init()])?;
        if args.len() > 1 {
            return Err("too many arguments".into());
        }
        let db = d.flags.open()?;
        let Some(branch_name) = args.first() else {
            return self.list(&*db);
        };
        let head = self.table.head()?;
        if head.table.is_empty() {
            return Err("a table name must be included: table@branch".into());
        }
        let ctx = new_context();
        let table_id = match dbid::parse_id(&head.table) {
            Ok(id) => id,
            Err(_) => db.table_id(&ctx, &head.table).map_err(err)?,
        };
        let parent = match dbid::parse_id(&head.branch) {
            Ok(id) => id,
            Err(_) => db
                .commit_object(&ctx, table_id, &head.branch)
                .map_err(err)?,
        };
        if self.delete.get() {
            db.remove_branch(&ctx, table_id, branch_name).map_err(err)?;
            say(d.flags.quiet(), format!("branch deleted: {branch_name}"));
            return Ok(());
        }
        db.create_branch(&ctx, table_id, branch_name, parent)
            .map_err(err)?;
        say(
            d.flags.quiet(),
            format!(
                "{}: branch created",
                superdb_sio::go_quote(branch_name.as_bytes())
            ),
        );
        Ok(())
    }
}

impl BranchCmd {
    fn list(&self, db: &dyn Database) -> Result<(), Error> {
        let head = self.table.head()?;
        if head.table.is_empty() {
            return Err(
                "must be on a checked out branch to list the branches in the same table".into(),
            );
        }
        let query = format!("from '{}':branches", head.table);
        if self.output.opts().format == "db" {
            *self.output.db_head.borrow_mut() = head.branch.clone();
        }
        query_to_output(db, &self.output, &query)
    }
}

// ---- compact ------------------------------------------------------------

pub fn compact_spec() -> Spec {
    sub_spec::<Compact>(
        "compact",
        "compact id id [id ...]",
        "compact data objects on a table branch",
        "\nSee https://superdb.org/command/db.html#super-db-compact\n",
    )
}

struct Compact {
    commit: CommitFlags,
    table: TableFlags,
}

impl Sub for Compact {
    fn new(fs: &mut FlagSet) -> Compact {
        let mut commit = CommitFlags::default();
        commit.set_flags(fs);
        let mut table = TableFlags::default();
        table.set_flags(fs);
        Compact { commit, table }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let ids = dbid::parse_ids(args).map_err(err)?;
        let db = d.flags.open()?;
        let head = self.table.head()?;
        let table = table_id(&*db, &head.table)?;
        let commit = db
            .compact(
                &new_context(),
                table,
                &head.branch,
                &ids,
                &self.commit.commit_message(),
            )
            .map_err(err)?;
        say(d.flags.quiet(), format!("{commit} compaction committed"));
        Ok(())
    }
}

// ---- create -------------------------------------------------------------

pub fn create_spec() -> Spec {
    sub_spec::<Create>(
        "create",
        "create [-orderby key[:asc|:desc][,key[:asc|:desc]...]] [-type type] name",
        "create a new data table",
        "\nSee https://superdb.org/command/db.html#super-db-create\n",
    )
}

struct Create {
    sort_key: Rc<RefCell<String>>,
    typ: Rc<RefCell<String>>,
    frame_cap: Rc<Cell<u64>>,
    object_cap: Rc<Cell<u64>>,
    use_: Rc<Cell<bool>>,
}

/// Go's `bsup.DefaultFrameCap`.
const DEFAULT_FRAME_CAP: u64 = 20_000;

impl Sub for Create {
    fn new(fs: &mut FlagSet) -> Create {
        Create {
            frame_cap: fs.uint64_var(
                "framecap",
                DEFAULT_FRAME_CAP,
                "target number of values BSUP frames",
            ),
            object_cap: fs.uint64_var(
                "objectcap",
                superdb_db::data::DEFAULT_OBJECT_CAP,
                "target number of values in table data objects",
            ),
            use_: fs.bool_var("use", false, "configure new table as the current table"),
            sort_key: fs.string_var(
                "orderby",
                "",
                "comma-separated sort keys, primary first, each with optional :asc or :desc suffix, to organize data in a table (cannot be changed)",
            ),
            typ: fs.string_var(
                "type",
                "",
                "SUP type to which all values loaded into the table are cast (cannot be changed)",
            ),
        }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let [name] = args else {
            return Err("create requires one argument".into());
        };
        let db = d.flags.open()?;
        let sort_keys = parse_sort_keys(&self.sort_key.borrow())?;
        let sctx = superdb::Context::new();
        let typ = match self.typ.borrow().as_str() {
            "" => None,
            t => Some(superdb::sup::parse_type(&sctx, t).map_err(err)?),
        };
        let id = db
            .create_table(
                &new_context(),
                name,
                &sort_keys,
                self.object_cap.get(),
                self.frame_cap.get(),
                typ.as_ref(),
                false,
            )
            .map_err(err)?;
        say(d.flags.quiet(), format!("table created: {name} {id}"));
        if self.use_.get() {
            flags::write_head(name, "main")?;
            say(
                d.flags.quiet(),
                format!(
                    "Switched to branch \"main\" on table {}",
                    superdb_sio::go_quote(name.as_bytes())
                ),
            );
        }
        Ok(())
    }
}

/// Go's `order.ParseSortKeys`.
fn parse_sort_keys(s: &str) -> Result<superdb_compiler::optimizer::sortkey::SortKeys, String> {
    use superdb_compiler::optimizer::sortkey::SortKey;
    use superdb_dag::Which;
    if s.is_empty() {
        return Ok(Vec::new());
    }
    let mut keys = Vec::new();
    for part in s.split(',') {
        let mut which = Which::Asc;
        let (key, suffix) = match part.split_once(':') {
            Some((k, suf)) => (k, Some(suf)),
            None => (part, None),
        };
        if let Some(suffix) = suffix {
            if suffix.contains(':') {
                return Err(format!(
                    "only one order allowed for sort key {}",
                    superdb_sio::go_quote(part.as_bytes())
                ));
            }
            which = match suffix.to_lowercase().as_str() {
                "asc" => Which::Asc,
                "desc" => Which::Desc,
                _ => return Err(format!("unknown order: {suffix}")),
            };
        }
        if key.is_empty() {
            return Err(format!(
                "missing field in sort key {}",
                superdb_sio::go_quote(s.as_bytes())
            ));
        }
        let mut path: Vec<String> = key.split('.').map(String::from).collect();
        if path.len() == 1 && path[0] == "this" {
            path.clear();
        }
        keys.push(SortKey::new(which, path));
    }
    Ok(keys)
}

// ---- delete -------------------------------------------------------------

pub fn delete_spec() -> Spec {
    sub_spec::<Delete>(
        "delete",
        "delete id [id ...]",
        "delete data objects from a table branch",
        "\nSee https://superdb.org/command/db.html#super-db-delete\n",
    )
}

struct Delete {
    commit: CommitFlags,
    table: TableFlags,
    where_: Rc<RefCell<String>>,
}

impl Sub for Delete {
    fn new(fs: &mut FlagSet) -> Delete {
        let mut commit = CommitFlags::default();
        commit.set_flags(fs);
        let mut table = TableFlags::default();
        table.set_flags(fs);
        let where_ = fs.string_var("where", "", "delete according to a where-style expression");
        Delete {
            commit,
            table,
            where_,
        }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let db = d.flags.open()?;
        let head = self.table.head()?;
        if head.table.is_empty() {
            return Err(ERR_NO_HEAD.into());
        }
        let table = table_id(&*db, &head.table)?;
        let ctx = new_context();
        let msg = self.commit.commit_message();
        let where_ = self.where_.borrow().clone();
        let commit = if !where_.is_empty() {
            if !args.is_empty() {
                return Err("too many arguments".into());
            }
            db.delete_where(&ctx, table, &head.branch, &where_, &msg)
                .map_err(err)?
        } else {
            let ids = dbid::parse_ids(args).map_err(err)?;
            if ids.is_empty() {
                return Err("no data object IDs specified".into());
            }
            db.delete(&ctx, table, &head.branch, &ids, &msg)
                .map_err(err)?
        };
        say(d.flags.quiet(), format!("{commit} delete committed"));
        Ok(())
    }
}

// ---- detach -------------------------------------------------------------

pub fn detach_spec() -> Spec {
    sub_spec::<Detach>(
        "detach",
        "detach",
        "detach the attached database and remove any saved service credentials",
        "\nSee https://superdb.org/command/db.html#super-db-detach\n",
    )
}

struct Detach;

impl Sub for Detach {
    fn new(_fs: &mut FlagSet) -> Detach {
        Detach
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        if !args.is_empty() {
            return Err("detach takes no arguments".into());
        }
        let loc = flags::read_attach()?;
        if loc.is_empty() {
            return Err("no database attached".into());
        }
        if is_remote(&loc) {
            let key = Connection::new(&loc).host_url().to_string();
            d.flags
                .auth_store()
                .remove_tokens(&key)
                .map_err(|e| format!("failed to remove credentials: {e}"))?;
        }
        flags::remove_attach()?;
        flags::clear_head()?;
        Ok(())
    }
}

// ---- drop ---------------------------------------------------------------

pub fn drop_spec() -> Spec {
    sub_spec::<Drop>(
        "drop",
        "drop table",
        "delete a table from a database",
        "\nSee https://superdb.org/command/db.html#super-db-drop\n",
    )
}

struct Drop {
    force: Rc<Cell<bool>>,
}

impl Sub for Drop {
    fn new(fs: &mut FlagSet) -> Drop {
        Drop {
            force: fs.bool_var("f", false, "do not prompt for confirmation"),
        }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let [name] = args else {
            return Err("a single table name must be specified".into());
        };
        let db = d.flags.open()?;
        let id = table_id(&*db, name)?;
        if !self.force.get() {
            confirm(&format!(
                "Are you sure you want to delete table {}? There is no going back... [y|n]",
                superdb_sio::go_quote(name.as_bytes())
            ))?;
        }
        db.remove_table(&new_context(), id).map_err(err)?;
        say(d.flags.quiet(), format!("table deleted: {name}"));
        Ok(())
    }
}

// ---- init ---------------------------------------------------------------

pub fn init_spec() -> Spec {
    sub_spec::<Init>(
        "init",
        "create and initialize a new, empty database",
        "init <path>",
        "\nSee https://superdb.org/command/db.html#super-db-init\n",
    )
}

struct Init;

impl Sub for Init {
    fn new(_fs: &mut FlagSet) -> Init {
        Init
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        // The root is always given, so init never reads the attach state.
        let path = match args {
            [p] if !p.trim_end_matches('/').is_empty() => p.trim_end_matches('/'),
            _ => return Err("init requires one argument: the path to the database root".into()),
        };
        let uri = Uri::parse(path)?;
        let u = uri.to_string();
        if is_remote(&u) {
            return Err("init command not valid on remote database".into());
        }
        if let Uri::File(p) = &uri {
            check_not_under_file(p)?;
        }
        superdb_db::api::create_local_db(&u, &superdb_db::exec::new_compiler_for_db)
            .map_err(err)?;
        say(d.flags.quiet(), format!("database created: {u}"));
        Ok(())
    }
}

/// Fails as Go's `os.MkdirAll` would (`mkdir f: not a directory`) if
/// `path` or one of its ancestors is a file.  Go's init gets that error
/// making the database's directories; Rust's would fail first reading the
/// magic file under the file, with a less useful error.
fn check_not_under_file(path: &std::path::Path) -> Result<(), String> {
    for a in path.ancestors() {
        match std::fs::metadata(a) {
            Ok(m) if m.is_dir() => return Ok(()),
            Ok(_) => {
                return Err(crate::goerr::path_error(
                    "mkdir",
                    a,
                    &std::io::Error::from_raw_os_error(libc::ENOTDIR),
                ));
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ENOTDIR) => {}
            Err(_) => return Ok(()),
        }
    }
    Ok(())
}

// ---- log ----------------------------------------------------------------

pub fn log_spec() -> Spec {
    sub_spec::<Log>(
        "log",
        "log [options]",
        "display the commit log history starting at any commit",
        "\nSee https://superdb.org/command/db.html#super-db-log\n",
    )
}

struct Log {
    output: outputflags::Flags,
    table: TableFlags,
}

impl Sub for Log {
    fn new(fs: &mut FlagSet) -> Log {
        let mut output = outputflags::Flags::default();
        *output.format.borrow_mut() = "db".into();
        output.set_flags(fs);
        let mut table = TableFlags::default();
        table.set_flags(fs);
        Log { output, table }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[&|| self.output.init()])?;
        if !args.is_empty() {
            return Err("no arguments allowed".into());
        }
        let db = d.flags.open()?;
        let head = self.table.head()?;
        let query = head.from_spec("log").map_err(err)?;
        if self.output.opts().format == "db" {
            *self.output.db_head.borrow_mut() = head.branch.clone();
        }
        query_to_output(&*db, &self.output, &query)
    }
}

// ---- ls -----------------------------------------------------------------

pub fn ls_spec() -> Spec {
    sub_spec::<Ls>(
        "ls",
        "ls [options] [table]",
        "list tables in a database or branches in a table",
        "\nSee https://superdb.org/command/db.html#super-db-ls\n",
    )
}

struct Ls {
    output: outputflags::Flags,
}

impl Sub for Ls {
    fn new(fs: &mut FlagSet) -> Ls {
        let mut output = outputflags::Flags::default();
        *output.format.borrow_mut() = "db".into();
        output.set_flags(fs);
        Ls { output }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        let table = match args {
            [] => None,
            [t] => Some(t),
            _ => return Err("too many arguments".into()),
        };
        d.init(&[&|| self.output.init()])?;
        let db = d.flags.open()?;
        let query = match table {
            None => "from :tables".to_string(),
            Some(t) if t.contains('\'') => {
                return Err("table name may not contain quote characters".into());
            }
            Some(t) => format!("from '{t}':branches"),
        };
        query_to_output(&*db, &self.output, &query)
    }
}

// ---- mcp (P4-10) --------------------------------------------------------

pub fn mcp_spec() -> Spec {
    sub_spec::<Stub<'m'>>(
        "mcp",
        "mcp [options] <path>",
        "run a Model Context Protocol (MCP) server for a database",
        "\nSee https://superdb.org/command/db.html#super-db-mcp\n",
    )
}

/// A subcommand that isn't ported yet: `mcp` (P4-10).
struct Stub<const C: char>;

impl<const C: char> Sub for Stub<C> {
    fn new(_fs: &mut FlagSet) -> Stub<C> {
        Stub
    }

    fn run(&self, _d: &Db, _args: &[String]) -> Result<(), Error> {
        Err(crate::unsupported("super db mcp").into())
    }
}

// ---- merge --------------------------------------------------------------

pub fn merge_spec() -> Spec {
    sub_spec::<Merge>(
        "merge",
        "merge branch",
        "merge current branch into another",
        "\nSee https://superdb.org/command/db.html#super-db-merge\n",
    )
}

struct Merge {
    commit: CommitFlags,
    table: TableFlags,
    force: Rc<Cell<bool>>,
}

impl Sub for Merge {
    fn new(fs: &mut FlagSet) -> Merge {
        let mut commit = CommitFlags::default();
        commit.set_flags(fs);
        let mut table = TableFlags::default();
        table.set_flags(fs);
        let force = fs.bool_var("f", false, "force merge of main into a target");
        Merge {
            commit,
            table,
            force,
        }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let target = match args {
            [] => return Err("merge target branch must be given".into()),
            [t] => t,
            _ => return Err("too many arguments".into()),
        };
        let db = d.flags.open()?;
        let head = self.table.head()?;
        if head.table.is_empty() {
            return Err(ERR_NO_HEAD.into());
        }
        if head.branch.is_empty() || target.is_empty() {
            return Err("both a child and a parent branch name must be specified".into());
        }
        if head.branch == "main" && !self.force.get() {
            return Err(
                "merging the main branch into another branch is unusual; use -f to force".into(),
            );
        }
        let table = table_id(&*db, &head.table)?;
        db.merge_branch(
            &new_context(),
            table,
            &head.branch,
            target,
            &self.commit.commit_message(),
        )
        .map_err(err)?;
        say(
            d.flags.quiet(),
            format!(
                "{}: merged into branch {}",
                superdb_sio::go_quote(head.branch.as_bytes()),
                superdb_sio::go_quote(target.as_bytes())
            ),
        );
        Ok(())
    }
}

// ---- rename -------------------------------------------------------------

pub fn rename_spec() -> Spec {
    sub_spec::<Rename>(
        "rename",
        "rename old-name new-name",
        "rename a table",
        "\nSee https://superdb.org/command/db.html#super-db-rename\n",
    )
}

struct Rename;

impl Sub for Rename {
    fn new(_fs: &mut FlagSet) -> Rename {
        Rename
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let [old, new] = args else {
            return Err("two tables must be provided".into());
        };
        let db = d.flags.open()?;
        let id = table_id(&*db, old)?;
        db.rename_table(&new_context(), id, new).map_err(err)?;
        say(
            d.flags.quiet(),
            format!("table {id} renamed from {old} to {new}"),
        );
        Ok(())
    }
}

// ---- revert -------------------------------------------------------------

pub fn revert_spec() -> Spec {
    sub_spec::<Revert>(
        "revert",
        "revert commit",
        "revert reverses an old commit",
        "\nSee https://superdb.org/command/db.html#super-db-revert\n",
    )
}

struct Revert {
    commit: CommitFlags,
    table: TableFlags,
}

impl Sub for Revert {
    fn new(fs: &mut FlagSet) -> Revert {
        let mut commit = CommitFlags::default();
        commit.set_flags(fs);
        let mut table = TableFlags::default();
        table.set_flags(fs);
        Revert { commit, table }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let [arg] = args else {
            return Err("commit ID must be specified".into());
        };
        let db = d.flags.open()?;
        let head = self.table.head()?;
        if head.table.is_empty() {
            return Err(ERR_NO_HEAD.into());
        }
        let table = table_id(&*db, &head.table)?;
        if dbid::parse_id(&head.branch).is_ok() {
            return Err("branch must be named".into());
        }
        let commit = dbid::parse_id(arg).map_err(err)?;
        let revert = db
            .revert(
                &new_context(),
                table,
                &head.branch,
                commit,
                &self.commit.commit_message(),
            )
            .map_err(err)?;
        say(
            d.flags.quiet(),
            format!(
                "{}: {commit} reverted in {revert}",
                superdb_sio::go_quote(head.branch.as_bytes())
            ),
        );
        Ok(())
    }
}

// ---- use ----------------------------------------------------------------

pub fn use_spec() -> Spec {
    sub_spec::<Use>(
        "use",
        "use [table][@branch]",
        "use a branch or print current branch and database",
        "\nSee https://superdb.org/command/db.html#super-db-use\n",
    )
}

struct Use {
    table: TableFlags,
}

impl Sub for Use {
    fn new(fs: &mut FlagSet) -> Use {
        let mut table = TableFlags::default();
        table.set_flags(fs);
        Use { table }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        if args.len() > 1 {
            return Err("too many arguments".into());
        }
        let Some(arg) = args.first() else {
            let head = self
                .table
                .head()
                .map_err(|_| "default table and branch unset")?;
            println!("HEAD at {head}");
            if let Ok(u) = d.flags.uri() {
                println!("Attached to {u}");
            }
            return Ok(());
        };
        let mut c = Committish::parse(arg).map_err(err)?;
        if c.table.is_empty() {
            let head = self.table.head().map_err(|_| "default table unset")?;
            c.table = head.table;
        }
        if c.branch.is_empty() {
            c.branch = "main".into();
        }
        let db = d.flags.open()?;
        let ctx = new_context();
        let id = db.table_id(&ctx, &c.table).map_err(err)?;
        db.commit_object(&ctx, id, &c.branch).map_err(err)?;
        flags::write_head(&c.table, &c.branch)?;
        say(
            d.flags.quiet(),
            format!(
                "Switched to branch {} on table {}",
                superdb_sio::go_quote(c.branch.as_bytes()),
                superdb_sio::go_quote(c.table.as_bytes())
            ),
        );
        Ok(())
    }
}

// ---- vacate -------------------------------------------------------------

pub fn vacate_spec() -> Spec {
    sub_spec::<Vacate>(
        "vacate",
        "vacate [options] [timestamp]",
        "truncate a table's commit history by removing old commits",
        "\nSee https://superdb.org/command/db.html#super-db-vacate\n",
    )
}

struct Vacate {
    table: TableFlags,
    dryrun: Rc<Cell<bool>>,
    force: Rc<Cell<bool>>,
}

impl Sub for Vacate {
    fn new(fs: &mut FlagSet) -> Vacate {
        let mut table = TableFlags::default();
        table.set_flags(fs);
        Vacate {
            table,
            dryrun: fs.bool_var("dryrun", false, "view the number of commits to be deleted"),
            force: fs.bool_var("f", false, "do not prompt for confirmation"),
        }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let db = d.flags.open()?;
        let at = self.table.head()?;
        let ts = match args.first() {
            Some(s) => crate::gotime::parse_rfc3339_nano(s)?,
            None => {
                superdb_db::api::get_commit(&*db, &at.table, &at.branch)
                    .map_err(err)?
                    .date
            }
        };
        let mut verb = "would vacate";
        if !self.dryrun.get() {
            verb = "vacated";
            if !self.force.get() {
                confirm(&format!(
                    "Are you sure you want to vacate history order than {}? There is no going back... [y|n]",
                    superdb_client::dbio::format_rfc3339(ts)
                ))?;
            }
        }
        let cids = db
            .vacate(&new_context(), &at.table, ts, self.dryrun.get())
            .map_err(err)?;
        say(
            d.flags.quiet(),
            format!("{verb} {} commit{}", cids.len(), plural(cids.len())),
        );
        Ok(())
    }
}

// ---- vacuum -------------------------------------------------------------

pub fn vacuum_spec() -> Spec {
    sub_spec::<Vacuum>(
        "vacuum",
        "vacuum [options]",
        "clear space by removing unreferenced objects",
        "\nSee https://superdb.org/command/db.html#super-db-vacuum\n",
    )
}

struct Vacuum {
    table: TableFlags,
    dryrun: Rc<Cell<bool>>,
    force: Rc<Cell<bool>>,
}

impl Sub for Vacuum {
    fn new(fs: &mut FlagSet) -> Vacuum {
        let mut table = TableFlags::default();
        table.set_flags(fs);
        Vacuum {
            table,
            dryrun: fs.bool_var("dryrun", false, "vacuum without deleting objects"),
            force: fs.bool_var("f", false, "do not prompt for confirmation"),
        }
    }

    fn run(&self, d: &Db, _args: &[String]) -> Result<(), Error> {
        d.init(&[])?;
        let at = self.table.head()?;
        let db = d.flags.open()?;
        let mut verb = "would vacuum";
        if !self.dryrun.get() {
            verb = "vacuumed";
            if !self.force.get() {
                confirm(&format!(
                    "Are you sure you want to vacuum data objects from {}? There is no going back... [y|n]",
                    superdb_sio::go_quote(at.to_string().as_bytes())
                ))?;
            }
        }
        let oids = db
            .vacuum(&new_context(), &at.table, &at.branch, self.dryrun.get())
            .map_err(err)?;
        say(
            d.flags.quiet(),
            format!("{verb} {} object{}", oids.len(), plural(oids.len())),
        );
        Ok(())
    }
}
