//! The commits that queries read a table at when its main branch moves
//! while they're compiled or before they run.  A semi-join that replaces a
//! filter on the row of a ref (see `semantic/semijoin.rs` in
//! superdb-compiler) scans the table at the commit the compiler finds, and
//! `deref` and `resolve` must read it at the same one.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use superdb::{Context, Type};
use superdb_compiler::compiler::{self as comp, Catalog, CatalogRef, TableInfo};
use superdb_compiler::optimizer::sortkey::SortKey;
use superdb_compiler::parser::parse_text;
use superdb_dag::{Uuid, Which};
use superdb_db::commits::View;
use superdb_db::exec::{Engine as Files, Environment, QueryCompiler};
use superdb_db::storage::{FileSystem, Uri};
use superdb_db::{Root, Table};
use superdb_runtime::context::Context as Rctx;
use superdb_runtime::vio::{Puller, VecPuller};
use superdb_vector::{from_values, to_values, unlabel};

const KEYS: usize = 40;

/// A table `t` of the rows `{k:"k<n>",on:<bool>}`, in which `on` is true
/// for the one row whose number is the table's version.
struct Lake {
    _dir: tempfile::TempDir,
    root: Arc<Root>,
    table: Table,
    version: AtomicUsize,
}

impl Lake {
    fn new() -> Lake {
        let dir = tempfile::tempdir().unwrap();
        let path = Uri::parse(dir.path().join("lake").to_str().unwrap()).unwrap();
        let root = Root::create(Arc::new(FileSystem::new()), path).unwrap();
        let keys = vec![SortKey::new(Which::Asc, vec!["k".to_string()])];
        let table = root.create_table("t", keys, 0, 0, None, false).unwrap();
        let lake = Lake {
            _dir: dir,
            root: Arc::new(root),
            table,
            version: AtomicUsize::new(0),
        };
        lake.commit();
        lake
    }

    /// Replaces the table's rows with those of the next version.
    fn commit(&self) {
        let version = self.version.fetch_add(1, Ordering::SeqCst);
        let rctx = Rctx::new(Context::new());
        let branch = self.table.open_branch_by_name("main").unwrap();
        if version > 0 {
            let head = self.table.lookup_branch_by_name("main").unwrap().commit;
            let objects = self.table.snapshot(head).unwrap().select_all();
            let ids: Vec<Uuid> = objects.iter().map(|o| o.id).collect();
            branch.delete(&rctx, &ids, "", "").unwrap();
        }
        let rows: Vec<_> = (0..KEYS)
            .map(|n| format!("{{k:\"k{n:02}\",on:{}}}", n == version))
            .map(|s| superdb::sup::parse_value(&rctx.sctx, &s).unwrap())
            .collect();
        let mut p = VecPuller::new(from_values(&rctx.sctx, &rows).into_iter().collect());
        branch.load(&rctx, &mut p, "", "", "").unwrap();
    }

    /// Compiles `query`, in which `REFS` is refs to all of the table's
    /// rows, using `catalog`, commits a new version and runs the query.
    fn run(&self, catalog: Arc<dyn Catalog>, query: &str, parallel: usize) -> Vec<String> {
        let id = self.table.id();
        let refs: Vec<String> = (0..KEYS)
            .map(|n| format!("'k{n:02}'::ref({id},string)"))
            .collect();
        let ast = parse_text(&query.replace("REFS", &refs.join(","))).unwrap();
        let env = Environment::new(Files::Remote, Some(self.root.clone()));
        let mut cenv = env.compiler_env();
        cenv.db = Some(CatalogRef(catalog));
        let mut main = comp::analyze(&ast, &cenv, false).unwrap();
        comp::optimize(&mut main, &cenv, parallel).unwrap();
        self.commit();
        let rctx = Rctx::new(Context::new());
        let mut q = QueryCompiler::new(env).build(&rctx, &main).unwrap();
        let mut out = Vec::new();
        while let Some(vec) = q.pull(false).unwrap() {
            for v in unlabel(&vec)
                .0
                .map(|v| to_values(v).unwrap())
                .unwrap_or_default()
            {
                out.push(superdb::sup::format_value(&v));
            }
        }
        out
    }
}

/// The lake's catalog, for which every lookup of a branch's commit is
/// followed by a commit.
struct Moving(Arc<Lake>);

impl Catalog for Moving {
    fn table_id(&self, name: &str) -> Result<Uuid, String> {
        Catalog::table_id(&*self.0.root, name)
    }

    fn table(&self, id: Uuid) -> Result<TableInfo, String> {
        Catalog::table(&*self.0.root, id)
    }

    fn commit_object(&self, table: Uuid, branch: &str) -> Result<Uuid, String> {
        let commit = Catalog::commit_object(&*self.0.root, table, branch);
        self.0.commit();
        commit
    }

    fn table_type(&self, sctx: &Context, id: Uuid, commit: Uuid) -> Result<Option<Type>, String> {
        Catalog::table_type(&*self.0.root, sctx, id, commit)
    }

    fn list_tables(&self) -> Result<Vec<String>, String> {
        Catalog::list_tables(&*self.0.root)
    }
}

/// Queries whose results are all the row of the ref that a filter keeps.
const QUERIES: &[&str] = &[
    "values REFS | where deref(this)?.on | values deref(this)",
    "values REFS | where resolve(this).on | values resolve(this)",
    // Refs in containers.
    "values REFS | where deref(this)?.on | values {a:[this]} | values resolve(this).a[0]",
    // In a function, a subquery, and a named query.
    "fn f(r): (deref(r)) values REFS | where deref(this)?.on | values f(this)",
    "values [values REFS | where deref(this)?.on | values deref(this)] | unnest this",
    "let q = (values REFS | where deref(this)?.on) from q | values deref(this)",
    // More than one semi-join, and other reads of the table's main branch.
    "values REFS | fork (where deref(this)?.on | values deref(this)) \
     (where resolve(this).on | values deref(this)) \
     (where deref(this)?.on | values get(t,this))",
    "values REFS | where deref(this)?.on | values 1 | fork (unnest [from t | where on]) (unnest [from t | where on])",
];

fn check(lake: &Lake, catalog: Arc<dyn Catalog>) {
    for query in QUERIES {
        for parallel in [0, 4] {
            let first = lake.version.load(Ordering::SeqCst) - 1;
            let out = lake.run(catalog.clone(), query, parallel);
            let want = format!("{{k:\"k{first:02}\",on:true}}");
            assert!(
                !out.is_empty() && out.iter().all(|row| *row == want),
                "{query}: {out:?} where {want} was expected"
            );
        }
        // Start again before the versions run out of rows.
        lake.version.store(1, Ordering::SeqCst);
        lake.commit();
    }
}

#[test]
fn deref_reads_the_commit_that_the_filter_read() {
    let lake = Lake::new();
    check(&lake, lake.root.clone());
}

#[test]
fn a_query_reads_one_commit_even_if_main_moves_during_the_compile() {
    let lake = Arc::new(Lake::new());
    check(&lake, Arc::new(Moving(lake.clone())));
}
