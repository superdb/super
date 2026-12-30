//! Helpers for the grammar's actions.
//!
//! Go: `compiler/parser/support.go`, and the `Pos`/`End` methods of the Go
//! AST nodes that the actions use (Go's `ast.Node`, which the Rust AST
//! doesn't have yet).  Go's `sliceOf`, `prepend` and `toAnySlice` convert
//! between `[]any` and typed slices, which typed Rust doesn't need.

use crate::ast::{
    BinaryExpr, Decl, Expr, Loc, Op, Primitive, SQLQueryBody, SQLTableExpr, ScopeOp, Script, Seq,
    Stmt,
};

use super::peg::Parser;

impl Parser<'_> {
    /// Go's `newPrimitive(c, typ, text)`.
    pub(super) fn new_primitive(&self, c: usize, typ: &str, text: impl Into<String>) -> Primitive {
        Primitive {
            typ: typ.to_string(),
            text: text.into(),
            loc: self.loc(c),
        }
    }

    /// Go's `makeBinaryExprChain(first, rest, c)`: every binary expression
    /// in the chain has the location of the whole chain.
    pub(super) fn make_binary_expr_chain(
        &self,
        first: Expr,
        rest: Vec<(String, Expr)>,
        c: usize,
    ) -> Expr {
        let mut ret = first;
        for (op, rhs) in rest {
            ret = BinaryExpr {
                op,
                lhs: ret,
                rhs,
                loc: self.loc(c),
            }
            .into();
        }
        ret
    }
}

/// Go's `makeArgMap`, for the only argument the grammar has (`-r` of sort
/// and top): returns whether it was given, or an error if it was given
/// twice.
pub(super) fn make_arg_map(args: &[&str]) -> Result<bool, String> {
    let mut seen: Vec<&str> = Vec::new();
    for name in args {
        if seen.contains(name) {
            return Err(format!("Duplicate argument -{name}"));
        }
        seen.push(name);
    }
    Ok(seen.contains(&"r"))
}

/// Go's `parseInt`: `None` (Go's nil) if `num` isn't an int.
pub(super) fn parse_int(num: &str) -> Option<i64> {
    num.parse().ok()
}

/// Go's `makeUnicodeChar`: the character with the hex digits `chars`.
/// Go's `string(rune)` writes an invalid code point as U+FFFD.
pub(super) fn make_unicode_char(chars: &[char]) -> String {
    char::from_u32(parse_hex(chars))
        .unwrap_or('\u{FFFD}')
        .to_string()
}

/// The character with the UTF-16 surrogates whose hex digits are `hi` and
/// `lo`, or `None` if they aren't a surrogate pair.
pub(super) fn decode_surrogate_pair(hi: &[char; 4], lo: &[char; 4]) -> Option<String> {
    let units = [parse_hex(hi) as u16, parse_hex(lo) as u16];
    // Two units decode as one character only if they're a surrogate pair.
    let mut chars = char::decode_utf16(units);
    match (chars.next(), chars.next()) {
        (Some(Ok(c)), None) => Some(c.to_string()),
        _ => None,
    }
}

fn parse_hex(chars: &[char]) -> u32 {
    chars.iter().fold(0, |r: u32, ch| {
        r.wrapping_mul(16).wrapping_add(ch.to_digit(16).unwrap())
    })
}

/// Go's `newScript(decls, first, rest)`: returns the top-level `Seq` of a
/// program comprising the declarations `decls` and the statements `stmts`.
/// A program with a single query statement is just that query (as a
/// `ScopeOp` if there are declarations) while any other program is a
/// `Script`.
pub(super) fn new_script(decls: Vec<Decl>, mut stmts: Vec<Stmt>) -> Seq {
    if stmts.len() == 1
        && let Stmt::QueryStmt(q) = &mut stmts[0]
    {
        let body = std::mem::take(&mut std::sync::Arc::make_mut(q).body);
        if decls.is_empty() {
            return body;
        }
        let loc = Loc::new(decl_loc(&decls[0]).pos(), seq_end(&body));
        return vec![ScopeOp { decls, body, loc }.into()];
    }
    let mut pos = stmt_loc(&stmts[0]).pos();
    if !decls.is_empty() {
        pos = decl_loc(&decls[0]).pos();
    }
    let end = stmt_loc(stmts.last().unwrap()).end();
    vec![
        Script {
            decls,
            stmts,
            loc: Loc::new(pos, end),
        }
        .into(),
    ]
}

/// Go's `Seq.End`.
pub(super) fn seq_end(seq: &Seq) -> i64 {
    match seq.last() {
        Some(op) => op_loc(op).end(),
        None => -1,
    }
}

/// Returns the location of a node of one of the AST's enum types, whose
/// variants all have a `loc` (Go's `Pos` and `End` of the embedded `Loc`).
macro_rules! loc_of {
    ($fn:ident, $ty:ident, $($v:ident),+ $(,)?) => {
        pub(super) fn $fn(x: &$ty) -> Loc {
            match x {
                $( $ty::$v(x) => x.loc, )+
            }
        }
    };
}

loc_of!(
    op_loc,
    Op,
    AggregateOp,
    AssertOp,
    AssignmentOp,
    CallOp,
    CountOp,
    CutOp,
    DebugOp,
    Delete,
    DistinctOp,
    DropOp,
    ExprOp,
    FileScan,
    ForkOp,
    FromOp,
    FuseOp,
    HeadOp,
    InferOp,
    JoinOp,
    LoadOp,
    MergeOp,
    OutputOp,
    PassOp,
    PutOp,
    RenameOp,
    ScopeOp,
    Script,
    SearchOp,
    ShapesOp,
    SkipOp,
    SortOp,
    SQLOp,
    SwitchOp,
    TailOp,
    TopOp,
    UniqOp,
    UnnestOp,
    ValuesOp,
    WhereOp,
);

loc_of!(
    decl_loc,
    Decl,
    ConstDecl,
    FuncDecl,
    OpDecl,
    PragmaDecl,
    QueryDecl,
    TypeDecl,
    TypeQueryDecl,
);

loc_of!(
    stmt_loc,
    Stmt,
    QueryStmt,
    CreateTableStmt,
    DropTableStmt,
    InsertStmt
);

loc_of!(
    sql_body_loc,
    SQLQueryBody,
    SQLQuery,
    SQLSelect,
    SQLUnion,
    SQLValues
);

loc_of!(
    sql_table_expr_loc,
    SQLTableExpr,
    SQLCrossJoin,
    SQLFromItem,
    SQLJoin
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arg_map() {
        assert_eq!(make_arg_map(&[]), Ok(false));
        assert_eq!(make_arg_map(&["r"]), Ok(true));
        assert!(make_arg_map(&["r", "r"]).is_err());
    }

    #[test]
    fn unicode_char() {
        assert_eq!(make_unicode_char(&['0', '0', '4', '1']), "A");
        assert_eq!(make_unicode_char(&['1', 'F', '6', '0', '0']), "\u{1F600}");
        assert_eq!(make_unicode_char(&['D', '8', '0', '0']), "\u{FFFD}");
    }

    #[test]
    fn surrogate_pair() {
        let decode = |hi: &str, lo: &str| {
            let digits = |s: &str| s.chars().collect::<Vec<_>>().try_into().unwrap();
            decode_surrogate_pair(&digits(hi), &digits(lo))
        };
        assert_eq!(decode("d83c", "DF89").as_deref(), Some("\u{1F389}"));
        assert_eq!(decode("d800", "dc00").as_deref(), Some("\u{10000}"));
        assert_eq!(decode("dbff", "dfff").as_deref(), Some("\u{10FFFF}"));
        assert_eq!(decode("df89", "d83c"), None);
        assert_eq!(decode("d83c", "d83c"), None);
        assert_eq!(decode("d83c", "0041"), None);
        assert_eq!(decode("0041", "df89"), None);
    }
}
