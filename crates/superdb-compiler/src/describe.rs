//! What a query reads and writes: its sources and output channels, as the
//! service's `/query/describe` endpoint and `super db compile -describe`
//! report them.
//!
//! Go: `compiler/describe/analyze.go`.

use superdb::marshal::{Marshal, Marshaler};
use superdb::{Type, Value};
use superdb_dag::{self as dag, Op, Seq, Uuid, Which};

use crate::compiler::Environment;
use crate::optimizer::Optimizer;
use crate::optimizer::sortkey::{SortKey, SortKeys};
use crate::parser::AST;
use crate::semantic;

/// Go's `describe.Info`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub sources: Vec<Source>,
    pub channels: Vec<Channel>,
}

/// Go's `describe.Source`: one of `DBMeta`, `Table`, `Path` and `Null`,
/// each with its `kind`.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    DBMeta { meta: String },
    Table { name: String, id: Uuid },
    Path { uri: String },
    Null,
}

/// Go's `describe.Channel`.
#[derive(Clone, Debug, PartialEq)]
pub struct Channel {
    pub name: String,
    pub aggregation_keys: Vec<Vec<String>>,
    pub sort: SortKeys,
}

/// Go's `describe.Analyze`.
pub fn analyze(ast: &AST, env: &Environment) -> Result<Info, String> {
    let main = semantic::analyze(ast, env, false).map_err(|e| e.to_string())?;
    analyze_dag(&main, env)
}

/// Go's `describe.AnalyzeDAG`.
pub fn analyze_dag(main: &dag::Main, env: &Environment) -> Result<Info, String> {
    let mut info = Info {
        sources: describe_sources(env, &main.materialized_defs, &main.body[0])?,
        channels: Vec::new(),
    };
    // Each case of a switch ends in an output, as each path of a fork
    // does, so switches are described as forks.  (Go walks only forks and
    // scatters for outputs and panics on a query that ends in a switch.)
    let entry = &switches_to_forks(&main.body);
    let sort_keys = Optimizer::new(env).sort_keys(entry)?;
    let agg_keys = describe_aggs(entry, vec![None]);
    let outputs = collect_outputs(entry);
    if outputs.len() != sort_keys.len() || agg_keys.len() != sort_keys.len() {
        return Err(format!(
            "internal error: describe found {} outputs, {} sort keys and {} aggregation keys",
            outputs.len(),
            sort_keys.len(),
            agg_keys.len()
        ));
    }
    let mut seen = std::collections::HashMap::new();
    for (i, s) in sort_keys.into_iter().enumerate() {
        let name = outputs[i].clone();
        if let Some(&k) = seen.get(&name) {
            // If output already exists, this means the outputs will be
            // combined so nil everything out.
            // XXX This is currently what happens but is this right?
            let c: &mut Channel = &mut info.channels[k];
            c.sort = Vec::new();
            c.aggregation_keys = Vec::new();
            continue;
        }
        info.channels.push(Channel {
            name: name.clone(),
            sort: s,
            aggregation_keys: agg_keys[i].clone().unwrap_or_default(),
        });
        // An index into the channels, which skip repeated names (Go
        // stores i, an index into the outputs, and so clears the wrong
        // channel or panics).
        seen.insert(name, info.channels.len() - 1);
    }
    Ok(info)
}

/// A copy of `seq` with each switch replaced by a fork of its cases.
fn switches_to_forks(seq: &[Op]) -> Seq {
    seq.iter()
        .map(|op| match op {
            Op::SwitchOp(o) => dag::ForkOp {
                paths: o.cases.iter().map(|c| switches_to_forks(&c.path)).collect(),
            }
            .into(),
            Op::ForkOp(o) => dag::ForkOp {
                paths: o.paths.iter().map(|p| switches_to_forks(p)).collect(),
            }
            .into(),
            Op::ScatterOp(o) => dag::ScatterOp {
                paths: o.paths.iter().map(|p| switches_to_forks(p)).collect(),
            }
            .into(),
            op => op.clone(),
        })
        .collect()
}

fn describe_sources(
    env: &Environment,
    m: &[dag::MaterializedDef],
    o: &Op,
) -> Result<Vec<Source>, String> {
    Ok(match o {
        Op::ForkOp(o) => {
            let mut s = Vec::new();
            for p in &o.paths {
                s.extend(describe_sources(env, m, &p[0])?);
            }
            s
        }
        Op::MaterializedScan(o) => describe_sources(env, m, &m[o.tag as usize].body[0])?,
        Op::NullScan(_) => vec![Source::Null],
        Op::FileScan(o) => o
            .paths
            .iter()
            .map(|p| Source::Path { uri: p.clone() })
            .collect(),
        Op::HTTPScan(o) => vec![Source::Path { uri: o.url.clone() }],
        Op::TableScan(o) => source_of_table(env, o.id)?,
        Op::ListerScan(o) => source_of_table(env, o.table)?,
        Op::SeqScan(o) => source_of_table(env, o.table)?,
        Op::CommitMetaScan(o) => source_of_table(env, o.table)?,
        Op::DBMetaScan(o) => vec![Source::DBMeta {
            meta: o.meta.clone(),
        }],
        o => return Err(format!("unsupported source type *dag.{}", o.kind())),
    })
}

fn source_of_table(env: &Environment, id: Uuid) -> Result<Vec<Source>, String> {
    let table = env.table(id)?;
    Ok(vec![Source::Table {
        name: table.name,
        id,
    }])
}

/// Go's `describeAggs`.  `None` is Go's nil `field.List` and `Some` of an
/// empty list its empty one (an aggregation with no keys); both marshal
/// as an empty array.
fn describe_aggs(
    seq: &[Op],
    mut parents: Vec<Option<Vec<Vec<String>>>>,
) -> Vec<Option<Vec<Vec<String>>>> {
    for op in seq {
        parents = describe_op_aggs(op, parents);
    }
    parents
}

fn describe_op_aggs(
    op: &Op,
    parents: Vec<Option<Vec<Vec<String>>>>,
) -> Vec<Option<Vec<Vec<String>>>> {
    match op {
        Op::AggregateOp(o) => {
            // A key is the field it groups by or, for a computed key
            // (Go panics), the field it's put in.
            let keys = o
                .keys
                .iter()
                .map(|k| match (&k.rhs, &k.lhs) {
                    (Some(dag::Expr::ThisExpr(this)), _) | (_, Some(dag::Expr::ThisExpr(this))) => {
                        this.chain.iter().map(|e| e.id.clone()).collect()
                    }
                    _ => Vec::new(),
                })
                .collect();
            vec![Some(keys)]
        }
        Op::ForkOp(o) => o
            .paths
            .iter()
            .flat_map(|p| describe_aggs(p, vec![None]))
            .collect(),
        Op::ScatterOp(o) => o
            .paths
            .iter()
            .flat_map(|p| describe_aggs(p, vec![None]))
            .collect(),
        // If more than one parent reset to nil aggregation.
        _ if parents.len() > 1 => vec![None],
        _ => parents,
    }
}

/// Go's `collectOutputs`: the names of the outputs at the ends of `seq`
/// and its parallel paths, in Go's `optimizer.Walk` order.
fn collect_outputs(seq: &Seq) -> Vec<String> {
    fn walk(seq: &[Op], out: &mut Vec<String>) {
        for op in seq {
            match op {
                Op::ForkOp(o) => o.paths.iter().for_each(|p| walk(p, out)),
                Op::ScatterOp(o) => o.paths.iter().for_each(|p| walk(p, out)),
                _ => {}
            }
        }
        if let Some(Op::OutputOp(o)) = seq.last() {
            out.push(o.name.clone());
        }
    }
    let mut out = Vec::new();
    walk(seq, &mut out);
    out
}

impl Marshal for Info {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("sources", m.lookup_type::<Vec<Source>>()?),
            ("channels", m.lookup_type::<Vec<Channel>>()?),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("sources", m.encode_value(&self.sources)?),
            ("channels", m.encode_value(&self.channels)?),
        ])
    }
}

/// An interface, so its static type is null and each value is a record
/// of its own type.
impl Marshal for Source {
    fn lookup_type(_: &Marshaler) -> superdb::Result<Type> {
        Ok(Type::NULL)
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        let kind = |k: &str| Value::String(k.to_string());
        match self {
            Source::DBMeta { meta } => m.encode_record(vec![
                ("kind", kind("DBMeta")),
                ("meta", Value::String(meta.clone())),
            ]),
            Source::Table { name, id } => m.encode_record(vec![
                ("kind", kind("Table")),
                ("name", Value::String(name.clone())),
                ("id", m.encode_value(id)?),
            ]),
            Source::Path { uri } => m.encode_record(vec![
                ("kind", kind("Path")),
                ("uri", Value::String(uri.clone())),
            ]),
            Source::Null => m.encode_record(vec![("kind", kind("Null"))]),
        }
    }
}

impl Marshal for Channel {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("name", Type::STRING),
            ("aggregation_keys", m.lookup_type::<Vec<Vec<String>>>()?),
            ("sort", m.lookup_type::<Vec<SortKey>>()?),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("name", Value::String(self.name.clone())),
            ("aggregation_keys", m.encode_value(&self.aggregation_keys)?),
            ("sort", m.encode_value(&self.sort)?),
        ])
    }
}

/// Go's `order.SortKey`, marshaled as `{order,path}`.
impl Marshal for SortKey {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("order", m.lookup_type::<Which>()?),
            ("path", m.lookup_type::<Vec<String>>()?),
        ])
    }
    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("order", m.encode_value(&self.order)?),
            ("path", m.encode_value(&self.path)?),
        ])
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::compiler::{Catalog, CatalogRef, TableInfo};
    use crate::parser;

    /// One table, `t`, sorted by `ts` descending, with one commit.
    struct OneTable;

    const T: Uuid = Uuid([1; 16]);
    const C: Uuid = Uuid([2; 16]);

    impl Catalog for OneTable {
        fn table_id(&self, name: &str) -> Result<Uuid, String> {
            match name {
                "t" => Ok(T),
                _ => Err(format!("{name}: table not found")),
            }
        }
        fn table(&self, id: Uuid) -> Result<TableInfo, String> {
            match id {
                T => Ok(TableInfo {
                    id,
                    name: "t".into(),
                    sort_keys: vec![SortKey::new(Which::Desc, vec!["ts".into()])],
                }),
                _ => Err(format!("{id}: table not found")),
            }
        }
        fn commit_object(&self, _: Uuid, branch: &str) -> Result<Uuid, String> {
            match branch {
                "main" => Ok(C),
                _ => Err(format!("{branch:?}: branch not found")),
            }
        }
        fn table_type(
            &self,
            _: &superdb::Context,
            _: Uuid,
            _: Uuid,
        ) -> Result<Option<Type>, String> {
            Ok(None)
        }
        fn list_tables(&self) -> Result<Vec<String>, String> {
            Ok(vec!["t".into()])
        }
    }

    fn env() -> Environment {
        Environment {
            db: Some(CatalogRef(Arc::new(OneTable))),
            ..Default::default()
        }
    }

    fn describe(q: &str) -> Result<Info, String> {
        analyze(&parser::parse_text(q).unwrap(), &env())
    }

    #[test]
    fn table_sources_and_sort_keys() {
        let info = describe("from t | where ts > 1").unwrap();
        assert_eq!(
            info.sources,
            vec![Source::Table {
                name: "t".into(),
                id: T
            }]
        );
        assert_eq!(info.channels.len(), 1);
        assert_eq!(info.channels[0].name, "main");
        assert_eq!(
            info.channels[0].sort,
            vec![SortKey::new(Which::Desc, vec!["ts".into()])]
        );
        let info = describe("from t* | count() by k:=v, n:=len(s)").unwrap();
        assert_eq!(
            info.channels[0].aggregation_keys,
            vec![vec!["v".to_string()], vec!["n".to_string()]]
        );
        assert!(info.channels[0].sort.is_empty());
    }

    #[test]
    fn errors_and_no_database() {
        let err = describe("from nosuch").unwrap_err();
        assert!(err.starts_with("nosuch: table not found"), "{err}");
        let err = describe("from t@dev").unwrap_err();
        assert!(err.starts_with("\"dev\": branch not found"), "{err}");
        let err = describe("").unwrap_err();
        assert_eq!(err, "query text is missing");
        // Without a database, a name is a file.
        let ast = parser::parse_text("values 1").unwrap();
        let info = analyze(&ast, &Environment::default()).unwrap();
        assert_eq!(info.sources, vec![Source::Null]);
    }

    fn channels(q: &str) -> Vec<(String, Vec<Vec<String>>, usize)> {
        describe(q)
            .unwrap()
            .channels
            .into_iter()
            .map(|c| (c.name, c.aggregation_keys, c.sort.len()))
            .collect()
    }

    fn keys(ks: &[&str]) -> Vec<Vec<String>> {
        ks.iter().map(|k| vec![k.to_string()]).collect()
    }

    /// A query ending in a switch has an output at the end of each case
    /// (Go panics: index out of range).
    #[test]
    fn switch_outputs() {
        assert_eq!(
            channels("from t | switch ts case 1 (pass) case 2 (pass)"),
            vec![("main".into(), vec![], 0)]
        );
        assert_eq!(
            channels(
                "from t | switch ts case 1 (count() by k | output a) case 2 (sort ts desc | output b)"
            ),
            vec![("a".into(), keys(&["k"]), 0), ("b".into(), vec![], 1)]
        );
        assert_eq!(
            channels(
                "values {x:1} | switch case true (output a) case false (count() by x | output b)"
            ),
            vec![("a".into(), vec![], 0), ("b".into(), keys(&["x"]), 0)]
        );
    }

    /// A repeated output name clears its channel, and the channels after
    /// it keep theirs (Go clears the wrong one or panics).
    #[test]
    fn repeated_outputs() {
        assert_eq!(
            channels(
                "fork (values 1 | output a) (values 2 | output a) (values 3 | output b) (values 4 | output b)"
            ),
            vec![("a".into(), vec![], 0), ("b".into(), vec![], 0)]
        );
        assert_eq!(
            channels(
                "fork (values 1 | output a) (values 2 | output a) (values {x:3} | count() by x | output b) (values {y:4} | count() by y | output c) (values {z:5} | count() by z | output b)"
            ),
            vec![
                ("a".into(), vec![], 0),
                ("b".into(), vec![], 0),
                ("c".into(), keys(&["y"]), 0)
            ]
        );
    }
}
