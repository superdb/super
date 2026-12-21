//! The read-only check of queries (Go's `readonly.go`).

use superdb::Value;
use superdb_compiler::ast::Marshal;

/// The description of an AST node kind that modifies the database (Go's
/// `writeKinds`).
fn write_kind(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "CreateTableStmt" => "CREATE TABLE",
        "DropTableStmt" => "DROP TABLE",
        "InsertStmt" => "INSERT INTO",
        "LoadOp" => "load",
        "Delete" => "delete",
        _ => return None,
    })
}

/// Returns an error if `query` modifies the database.  The check looks for
/// a node that modifies the database anywhere in the query's AST
/// (including in declarations and subqueries).  A query that doesn't parse
/// isn't rejected here so running it reports the parse error.
pub(super) fn check_read_only(query: &str) -> Result<(), String> {
    let Ok(ast) = superdb_compiler::parser::parse_text(query) else {
        return Ok(());
    };
    // Every AST node has a kind in its marshaled form, so walk that form
    // rather than every node type.
    if let Some(what) = find_write(&ast.parsed().marshal()) {
        return Err(format!(
            "the server is read-only but the query modifies the database ({what})"
        ));
    }
    Ok(())
}

/// Go's `findWrite`, walking depth first in field order.  (Go walks a
/// map's fields in random order, so for a query with more than one kind
/// of write, which one Go names varies from run to run; see
/// DIVERGENCES.md.)
fn find_write(v: &Value) -> Option<&'static str> {
    // Walk with a stack rather than recursion since a query may nest
    // deeply.
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        match v.under() {
            Value::Record(fields) => {
                if let Some((_, kind)) = fields.iter().find(|(n, _)| n == "kind")
                    && let Value::String(kind) = kind.under()
                    && let Some(what) = write_kind(kind)
                {
                    return Some(what);
                }
                stack.extend(fields.iter().rev().map(|(_, v)| v));
            }
            Value::Array(_, elems) | Value::Set(_, elems) => stack.extend(elems.iter().rev()),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::check_read_only;

    #[test]
    fn writes() {
        let msg = |w: &str| {
            Err(format!(
                "the server is read-only but the query modifies the database ({w})"
            ))
        };
        assert_eq!(check_read_only("from t | count()"), Ok(()));
        assert_eq!(check_read_only("CREATE TABLE x"), msg("CREATE TABLE"));
        assert_eq!(check_read_only("DROP TABLE x"), msg("DROP TABLE"));
        assert_eq!(check_read_only("values 1 | load t"), msg("load"));
        assert_eq!(check_read_only("from ("), Ok(()));
    }
}
