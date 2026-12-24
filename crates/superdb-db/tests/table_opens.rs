//! How often a query looks up its tables in the lake's tables journal, which
//! takes two requests on S3, and that it sees a table that was renamed or
//! dropped before it runs.

use std::sync::Arc;

use superdb::Context;
use superdb_compiler::compiler as comp;
use superdb_compiler::optimizer::sortkey::SortKey;
use superdb_compiler::parser::parse_text;
use superdb_dag::{Main, Uuid, Which};
use superdb_db::Root;
use superdb_db::exec::{Engine as Files, Environment, QueryCompiler};
use superdb_db::storage::{MockEngine, Op, Uri};
use superdb_runtime::context::Context as Rctx;
use superdb_runtime::vio::{Puller, VecPuller};
use superdb_vector::{from_values, to_values, unlabel};

struct Lake {
    mock: MockEngine,
    root: Arc<Root>,
    table: Uuid,
}

impl Lake {
    /// A lake with a table `t` of the rows `{k:<n>,s:"s<n>"}` for n under 40.
    fn new() -> Lake {
        let mock = MockEngine::new();
        let root = Root::create(Arc::new(mock.clone()), Uri::parse("/lake").unwrap()).unwrap();
        let keys = vec![SortKey::new(Which::Asc, vec!["k".to_string()])];
        let table = root.create_table("t", keys, 0, 0, None, false).unwrap();
        let rctx = Rctx::new(Context::new());
        let rows: Vec<_> = (0..40)
            .map(|n| format!("{{k:{n},s:\"s{n}\"}}"))
            .map(|s| superdb::sup::parse_value(&rctx.sctx, &s).unwrap())
            .collect();
        let mut p = VecPuller::new(from_values(&rctx.sctx, &rows).into_iter().collect());
        let branch = table.open_branch_by_name("main").unwrap();
        branch.load(&rctx, &mut p, "", "", "").unwrap();
        Lake {
            mock,
            table: table.id(),
            root: Arc::new(root),
        }
    }

    fn env(&self) -> Environment {
        Environment::new(Files::Remote, Some(self.root.clone()))
    }

    /// Compiles `query`, in which `REFS` is `refs` refs to rows of `t`.
    fn compile(&self, query: &str, refs: usize, parallel: usize) -> Main {
        let refs: Vec<String> = (0..refs)
            .map(|n| format!("{}::ref({},int64)", n % 40, self.table))
            .collect();
        let ast = parse_text(&query.replace("REFS", &refs.join(","))).unwrap();
        let env = self.env().compiler_env();
        let mut main = comp::analyze(&ast, &env, false).unwrap();
        comp::optimize(&mut main, &env, parallel).unwrap();
        main
    }

    fn run(&self, main: &Main) -> Result<Vec<String>, String> {
        let rctx = Rctx::new(Context::new());
        let mut q = QueryCompiler::new(self.env())
            .build(&rctx, main)
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        while let Some(vec) = q.pull(false).map_err(|e| e.to_string())? {
            let vals = unlabel(&vec).0.map(|v| to_values(v).unwrap());
            out.extend(vals.iter().flatten().map(superdb::sup::format_value));
        }
        out.sort();
        Ok(out)
    }

    /// The number of times that running `query` looks up a table, and its
    /// result.
    fn lookups(&self, query: &str, refs: usize, parallel: usize) -> (usize, Vec<String>) {
        let count = || {
            let calls = self.mock.calls();
            let head = |(op, uri): &&(Op, String)| *op == Op::Get && uri.ends_with("/tables/HEAD");
            calls.iter().filter(head).count()
        };
        let before = count();
        let out = self.run(&self.compile(query, refs, parallel)).unwrap();
        (count() - before, out)
    }
}

const SEMI_JOIN: &str = "values REFS | where deref(this)?.s=='s1' | values deref(this)?.k";
/// The same test in a form that isn't rewritten.
const PLAIN: &str = "values REFS | values {v:this,p:(deref(this)?.s=='s1')} \
     | where p | values deref(v)?.k";

#[test]
fn a_query_looks_up_a_table_a_few_times_however_many_threads_scan_it() {
    let lake = Lake::new();
    for refs in [2, 2000] {
        let (plain, want) = lake.lookups(PLAIN, refs, 16);
        assert_eq!(want.len(), refs.div_ceil(40));
        for parallel in [1, 4, 16] {
            let (n, out) = lake.lookups(SEMI_JOIN, refs, parallel);
            assert_eq!(out, want);
            assert!(n <= plain + 1, "{n} lookups and {plain} without a scan");
        }
    }
    let scan = "from t | where s=='s1' | values k";
    let (n, out) = lake.lookups(scan, 0, 1);
    assert_eq!(out, ["1"]);
    assert_eq!(lake.lookups(scan, 0, 16).0, n);
}

#[test]
fn a_table_may_be_renamed_or_dropped_before_the_query_runs() {
    let lake = Lake::new();
    let main = lake.compile(SEMI_JOIN, 2000, 4);
    let want = lake.run(&main).unwrap();
    assert_eq!(want.len(), 50);
    lake.root.rename_table(lake.table, "u").unwrap();
    assert_eq!(lake.run(&main).unwrap(), want);
    assert_eq!(lake.run(&lake.compile(SEMI_JOIN, 2000, 4)).unwrap(), want);
    lake.root.remove_table(lake.table).unwrap();
    let err = lake.run(&main).unwrap_err();
    assert!(err.contains("table not found"), "{err}");
}
