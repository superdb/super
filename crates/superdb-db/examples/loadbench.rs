//! Times loads of a BSUP file into a new table through `Branch::load`,
//! as `super db load` does, for comparing the writer with Go's.
//!
//!     cargo run --release -p superdb-db --example loadbench -- \
//!         LAKE_DIR FILE.bsup [ORDERBY [LOADS]]
//!
//! ORDERBY is `none`, `key` or `key:desc` (a dotted path).  LAKE_DIR is
//! created; it must not exist.

use std::sync::Arc;
use std::time::Instant;

use superdb_compiler::optimizer::sortkey::SortKey;
use superdb_dag::Which;
use superdb_db::root::Root;
use superdb_db::storage::{Engine, FileSystem};
use superdb_runtime::bsupio::{Pushdown, Reader};
use superdb_runtime::context::Context;
use superdb_sio::anyio::Input;
use superdb_sio::uri::Uri;

/// The allocator the `super` command uses, so loads take the time
/// they take there.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (lake, file) = (&args[1], &args[2]);
    let orderby = args.get(3).map(String::as_str).unwrap_or("none");
    let loads: usize = args.get(4).map(|s| s.parse().unwrap()).unwrap_or(1);
    let sort_keys = match orderby {
        "none" => vec![],
        k => {
            let (path, order) = match k.strip_suffix(":desc") {
                Some(p) => (p, Which::Desc),
                None => (k.strip_suffix(":asc").unwrap_or(k), Which::Asc),
            };
            vec![SortKey::new(
                order,
                path.split('.').map(String::from).collect(),
            )]
        }
    };
    let engine: Arc<dyn Engine> = Arc::new(FileSystem::new());
    let root = Root::create(engine, Uri::parse(lake).unwrap()).unwrap();
    let table = root
        .create_table("t", sort_keys, 0, 0, None, false)
        .unwrap();
    let branch = table.open_branch_by_name("main").unwrap();
    let start = Instant::now();
    for _ in 0..loads {
        let rctx = Context::new(superdb::Context::new());
        let f = std::fs::File::open(file).unwrap();
        let mut r = Reader::new(&rctx, Input::from_seekable(f), Pushdown::default()).unwrap();
        branch.load(&rctx, &mut r, "bench", "", "").unwrap();
    }
    println!("{:.3}", start.elapsed().as_secs_f64());
}
