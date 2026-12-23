//! Deep comparison of sem trees, ignoring locations.
//!
//! Go: `compiler/semantic/compare.go`.  Go panics on ops it doesn't list
//! (count, infer, pass) and on function references, and indexes past the
//! end of the shorter of two map expressions; here those compare as their
//! fields say.

use super::sem::{ArrayElem, Assignment, Expr, Op, RecordElem, Seq, SortExpr};

/// eqSeq performs a deep-equal comparison of a and b.
pub fn eq_seq(a: &Seq, b: &Seq) -> bool {
    let (a, b) = (super::sem::flat(a), super::sem::flat(b));
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| eq_op(a, b))
}

fn eq_opt_seq(a: &Option<Seq>, b: &Option<Seq>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => eq_seq(a, b),
        // Go's nil and empty Seq compare equal.
        (Some(s), None) | (None, Some(s)) => s.is_empty(),
    }
}

pub fn eq_op(aop: &Op, bop: &Op) -> bool {
    super::grow(|| eq_op_inner(aop, bop))
}

fn eq_op_inner(aop: &Op, bop: &Op) -> bool {
    match (aop, bop) {
        (Op::CommitMetaScan(a), Op::CommitMetaScan(b)) => {
            a.table == b.table && a.commit == b.commit && a.meta == b.meta && a.tap == b.tap
        }
        (Op::DeleteScan(a), Op::DeleteScan(b)) => a.id == b.id && a.commit == b.commit,
        (Op::DBMetaScan(a), Op::DBMetaScan(b)) => a.meta == b.meta,
        (Op::FileScan(a), Op::FileScan(b)) => {
            a.paths == b.paths && a.formats == b.formats && a.delim == b.delim
        }
        (Op::HTTPScan(a), Op::HTTPScan(b)) => {
            a.url == b.url
                && a.format == b.format
                && a.delim == b.delim
                && a.method == b.method
                && a.body == b.body
                && eq_headers(&a.headers, &b.headers)
        }
        (Op::MaterializedScan(a), Op::MaterializedScan(b)) => a.tag == b.tag,
        (Op::NullScan(_), Op::NullScan(_)) => true,
        (Op::RobotScan(a), Op::RobotScan(b)) => {
            a.format == b.format
                && a.delim == b.delim
                && eq_opt_expr(a.method.as_ref(), b.method.as_ref())
                && eq_opt_expr(a.headers.as_ref(), b.headers.as_ref())
                && eq_opt_expr(a.body.as_ref(), b.body.as_ref())
                && eq_expr(&a.expr, &b.expr)
        }
        (Op::TableMetaScan(a), Op::TableMetaScan(b)) => a.id == b.id && a.meta == b.meta,
        (Op::TableScan(a), Op::TableScan(b)) => a.id == b.id && a.commit == b.commit,
        (Op::Aggregate(a), Op::Aggregate(b)) => {
            eq_assignments(&a.keys, &b.keys) && eq_assignments(&a.aggs, &b.aggs)
        }
        (Op::Bad(_), _) => false,
        (Op::Count(a), Op::Count(b)) => {
            a.alias == b.alias && eq_opt_expr(a.expr.as_ref(), b.expr.as_ref())
        }
        (Op::Cut(a), Op::Cut(b)) => eq_assignments(&a.args, &b.args),
        (Op::Debug(a), Op::Debug(b)) => eq_expr(&a.expr, &b.expr),
        (Op::Distinct(a), Op::Distinct(b)) => eq_expr(&a.expr, &b.expr) && a.tuple == b.tuple,
        (Op::Drop(a), Op::Drop(b)) => eq_exprs(&a.args, &b.args),
        (Op::Filter(a), Op::Filter(b)) => eq_expr(&a.expr, &b.expr),
        (Op::Fork(a), Op::Fork(b)) => {
            a.paths.len() == b.paths.len()
                && a.paths.iter().zip(&b.paths).all(|(a, b)| eq_seq(a, b))
        }
        (Op::Fuse(_), Op::Fuse(_)) => true,
        (Op::Head(a), Op::Head(b)) => a.count == b.count,
        (Op::Infer(a), Op::Infer(b)) => a.limit == b.limit,
        (Op::Join(a), Op::Join(b)) => {
            a.style == b.style
                && a.left_alias == b.left_alias
                && a.right_alias == b.right_alias
                && eq_opt_expr(a.cond.as_ref(), b.cond.as_ref())
        }
        (Op::Load(a), Op::Load(b)) => {
            a.table == b.table
                && a.branch == b.branch
                && a.author == b.author
                && a.message == b.message
                && a.meta == b.meta
        }
        (Op::Merge(a), Op::Merge(b)) => eq_sort_exprs(&a.exprs, &b.exprs),
        (Op::Output(a), Op::Output(b)) => a.name == b.name,
        (Op::Pass(_), Op::Pass(_)) => true,
        (Op::Put(a), Op::Put(b)) => eq_assignments(&a.args, &b.args),
        (Op::Rename(a), Op::Rename(b)) => eq_assignments(&a.args, &b.args),
        (Op::Skip(a), Op::Skip(b)) => a.count == b.count,
        (Op::Sort(a), Op::Sort(b)) => a.reverse == b.reverse && eq_sort_exprs(&a.exprs, &b.exprs),
        (Op::Switch(a), Op::Switch(b)) => {
            a.cases.len() == b.cases.len()
                && eq_opt_expr(a.expr.as_ref(), b.expr.as_ref())
                && a.cases.iter().zip(&b.cases).all(|(a, b)| {
                    eq_opt_expr(a.expr.as_ref(), b.expr.as_ref()) && eq_seq(&a.path, &b.path)
                })
        }
        (Op::Tail(a), Op::Tail(b)) => a.count == b.count,
        (Op::Top(a), Op::Top(b)) => a.limit == b.limit && eq_sort_exprs(&a.exprs, &b.exprs),
        (Op::Uniq(a), Op::Uniq(b)) => a.cflag == b.cflag,
        (Op::Unnest(a), Op::Unnest(b)) => {
            eq_expr(&a.expr, &b.expr) && a.field == b.field && eq_opt_seq(&a.body, &b.body)
        }
        (Op::Values(a), Op::Values(b)) => eq_exprs(&a.exprs, &b.exprs),
        _ => false,
    }
}

fn eq_assignments(a: &[Assignment], b: &[Assignment]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| eq_expr(&a.lhs, &b.lhs) && eq_expr(&a.rhs, &b.rhs))
}

fn eq_sort_exprs(a: &[SortExpr], b: &[SortExpr]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.nulls == b.nulls && a.order == b.order && eq_expr(&a.expr, &b.expr))
}

pub fn eq_exprs(a: &[Expr], b: &[Expr]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| eq_expr(a, b))
}

pub fn eq_opt_expr(a: Option<&Expr>, b: Option<&Expr>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => eq_expr(a, b),
        _ => false,
    }
}

fn eq_box(a: &Option<Box<Expr>>, b: &Option<Box<Expr>>) -> bool {
    eq_opt_expr(a.as_deref(), b.as_deref())
}

/// eqExpr performs a deep-equal comparison of expressions a and b.
pub fn eq_expr(a: &Expr, b: &Expr) -> bool {
    super::grow(|| eq_expr_inner(a, b))
}

fn eq_expr_inner(aexpr: &Expr, bexpr: &Expr) -> bool {
    match (aexpr, bexpr) {
        (Expr::AggFunc(a), Expr::AggFunc(b)) => {
            a.name == b.name
                && a.distinct == b.distinct
                && eq_box(&a.expr, &b.expr)
                && eq_exprs(&a.params, &b.params)
                && eq_box(&a.filter, &b.filter)
        }
        (Expr::AggRef(a), Expr::AggRef(b)) => a.index == b.index,
        (Expr::Array(a), Expr::Array(b)) => eq_array_elems(&a.elems, &b.elems),
        (Expr::Bad(_), _) => false,
        (Expr::Binary(a), Expr::Binary(b)) => {
            a.op == b.op && eq_expr(&a.lhs, &b.lhs) && eq_expr(&a.rhs, &b.rhs)
        }
        // XXX should calls with side-effects not be equal?
        (Expr::Call(a), Expr::Call(b)) => a.tag == b.tag && eq_exprs(&a.args, &b.args),
        (Expr::Cond(a), Expr::Cond(b)) => {
            eq_expr(&a.cond, &b.cond) && eq_expr(&a.then, &b.then) && eq_box(&a.else_, &b.else_)
        }
        (Expr::Dot(a), Expr::Dot(b)) => a.rhs == b.rhs && eq_expr(&a.lhs, &b.lhs),
        (Expr::Index(a), Expr::Index(b)) => {
            eq_expr(&a.expr, &b.expr) && eq_expr(&a.index, &b.index)
        }
        (Expr::IsNull(a), Expr::IsNull(b)) => eq_expr(&a.expr, &b.expr),
        (Expr::TypeAssert(a), Expr::TypeAssert(b)) => {
            eq_expr(&a.expr, &b.expr) && eq_expr(&a.typ, &b.typ)
        }
        (Expr::Match(a), Expr::Match(b)) => {
            eq_expr(&a.expr, &b.expr)
                && eq_box(&a.else_, &b.else_)
                && eq_box(&a.else_input, &b.else_input)
                && a.cases.len() == b.cases.len()
                && a.cases.iter().zip(&b.cases).all(|(a, b)| {
                    eq_expr(&a.typ, &b.typ)
                        && eq_expr(&a.input, &b.input)
                        && eq_expr(&a.expr, &b.expr)
                })
        }
        (Expr::MapCall(a), Expr::MapCall(b)) => {
            eq_expr(&a.expr, &b.expr)
                && a.lambda.tag == b.lambda.tag
                && eq_exprs(&a.lambda.args, &b.lambda.args)
        }
        (Expr::IterateCall(a), Expr::IterateCall(b)) => {
            eq_expr(&a.expr, &b.expr)
                && a.lambda.tag == b.lambda.tag
                && eq_exprs(&a.lambda.args, &b.lambda.args)
                && a.max == b.max
                && match (&a.done, &b.done) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.tag == b.tag && eq_exprs(&a.args, &b.args),
                    _ => false,
                }
        }
        (Expr::Map(a), Expr::Map(b)) => {
            a.entries.len() == b.entries.len()
                && a.entries
                    .iter()
                    .zip(&b.entries)
                    .all(|(a, b)| eq_expr(&a.key, &b.key) && eq_expr(&a.value, &b.value))
        }
        (Expr::Primitive(a), Expr::Primitive(b)) => a.value == b.value,
        (Expr::Record(a), Expr::Record(b)) => eq_record_elems(&a.elems, &b.elems),
        (Expr::RegexpMatch(a), Expr::RegexpMatch(b)) => {
            a.pattern == b.pattern && eq_expr(&a.expr, &b.expr)
        }
        (Expr::RegexpSearch(a), Expr::RegexpSearch(b)) => {
            a.pattern == b.pattern && eq_expr(&a.expr, &b.expr)
        }
        (Expr::SearchTerm(a), Expr::SearchTerm(b)) => {
            a.text == b.text && a.value == b.value && eq_expr(&a.expr, &b.expr)
        }
        (Expr::Set(a), Expr::Set(b)) => eq_array_elems(&a.elems, &b.elems),
        (Expr::Slice(a), Expr::Slice(b)) => {
            eq_expr(&a.expr, &b.expr) && eq_box(&a.from, &b.from) && eq_box(&a.to, &b.to)
        }
        (Expr::Subquery(a), Expr::Subquery(b)) => {
            a.array == b.array
                && a.materialized == b.materialized
                && a.sql == b.sql
                && eq_seq(&a.body, &b.body)
        }
        (Expr::This(a), Expr::This(b)) => a.chain == b.chain,
        (Expr::Type(a), Expr::Type(b)) => a.id == b.id,
        (Expr::Unary(a), Expr::Unary(b)) => a.op == b.op && eq_expr(&a.operand, &b.operand),
        (Expr::FuncRef(a), Expr::FuncRef(b)) => a.id == b.id,
        _ => false,
    }
}

fn eq_array_elems(a: &[ArrayElem], b: &[ArrayElem]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| match (a, b) {
            (ArrayElem::Spread(a), ArrayElem::Spread(b)) => eq_expr(&a.expr, &b.expr),
            (ArrayElem::Expr(a), ArrayElem::Expr(b)) => eq_expr(&a.expr, &b.expr),
            _ => false,
        })
}

fn eq_record_elems(a: &[RecordElem], b: &[RecordElem]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| match (a, b) {
            (RecordElem::Spread(a), RecordElem::Spread(b)) => eq_expr(&a.expr, &b.expr),
            (RecordElem::Field(a), RecordElem::Field(b)) => {
                a.name == b.name && eq_expr(&a.value, &b.value)
            }
            _ => false,
        })
}

fn eq_headers(
    a: &Option<std::collections::BTreeMap<String, Vec<String>>>,
    b: &Option<std::collections::BTreeMap<String, Vec<String>>>,
) -> bool {
    let empty = std::collections::BTreeMap::new();
    a.as_ref().unwrap_or(&empty) == b.as_ref().unwrap_or(&empty)
}
