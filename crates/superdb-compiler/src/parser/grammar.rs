//! The SuperSQL grammar: one method of [`Parser`] per rule of Go's
//! `parser.peg`, with the same name and in the same order, each preceded by
//! the rule's expression (without its Go action code).  Each method's
//! action builds the AST nodes that Go's action does, with the same
//! locations.
//!
//! Go: `compiler/parser/parser.peg`.
//!
//! Rule `_` is [`Parser::ws`] (Rust has no method `_`); `__` is
//! [`Parser::__`].  The keyword rules (`AND`, `SELECT`, ...) are defined by
//! the `keywords!` macro at the end.  See `peg.rs` for how the methods
//! match and backtrack.
//!
//! Where Go's action would panic (a failed type assertion), the method
//! records an error instead (see [`Parser::go_panic`] and
//! port/DIVERGENCES.md).

#![allow(non_snake_case)]

use crate::ast::*;

use super::peg::{DEPTH_ERROR, DerefEntry, MAX_DEPTH, Parser, Rule, choice, lower};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use super::peg::{MAX_SEQ, SEQ_ERROR};
use super::support::{
    make_arg_map, make_unicode_char, new_script, parse_int, sql_body_loc, sql_table_expr_loc,
};
use super::unicode;

/// A piece of a string from an escape or character rule, and whether Go's
/// value for it is a `[]byte` (a matched literal) rather than a `string`,
/// which matters only where Go asserts that it's a string.
type Chunk = (String, bool);

fn join_chars(v: Vec<Chunk>) -> String {
    v.into_iter().map(|(s, _)| s).collect()
}

/// A join operation of a SQL FROM clause before `JoinedTable` gives it its
/// left side.  (Go builds the `SQLCrossJoin` or `SQLJoin` with a nil
/// `Left`.)
enum JoinOperation {
    Cross {
        right: SQLTableExpr,
        loc: Loc,
    },
    Cond {
        style: String,
        right: SQLTableExpr,
        cond: JoinCond,
        loc: Loc,
    },
}

impl Parser<'_> {
    // start
    //   = __ decls:ScriptDecl* first:Stmt rest:StmtTail* EndQuery
    pub(super) fn start(&mut self) -> Option<Seq> {
        self.seq(|p| {
            p.__()?;
            let decls = p.star(|p| p.ScriptDecl());
            let first = p.Stmt()?;
            let rest = p.star(|p| p.StmtTail());
            p.EndQuery()?;
            let mut stmts = vec![first];
            stmts.extend(rest);
            Some(new_script(decls, stmts))
        })
    }

    // ScriptDecl
    //   = v:AnyDecl (__ ";" __ / _)
    fn ScriptDecl(&mut self) -> Option<Decl> {
        self.seq(|p| {
            let v = p.AnyDecl()?;
            choice!(
                p.seq(|p| {
                    p.__()?;
                    p.lit(";")?;
                    p.__()
                }),
                p.ws()
            )?;
            Some(v)
        })
    }

    // Package is the entry point for a script of a package, which may contain
    // only declarations.
    //
    // Package
    //   = __ decls:PackageDecl* __ EOF
    pub(super) fn Package(&mut self) -> Option<Vec<Decl>> {
        self.seq(|p| {
            p.__()?;
            let decls = p.star(|p| p.PackageDecl());
            p.__()?;
            p.EOF()?;
            Some(decls)
        })
    }

    // PackageDecl
    //   = v:AnyDecl (__ ";" __ / _ / &EOF)
    fn PackageDecl(&mut self) -> Option<Decl> {
        self.seq(|p| {
            let v = p.AnyDecl()?;
            choice!(
                p.seq(|p| {
                    p.__()?;
                    p.lit(";")?;
                    p.__()
                }),
                p.ws(),
                p.and(|p| p.EOF())
            )?;
            Some(v)
        })
    }

    // StmtTail = __ ";" __ s:Stmt
    fn StmtTail(&mut self) -> Option<Stmt> {
        self.seq(|p| {
            p.__()?;
            p.lit(";")?;
            p.__()?;
            p.Stmt()
        })
    }

    // Stmt
    //   = CreateTableStmt
    //   / DropTableStmt
    //   / InsertStmt
    //   / q:Query
    fn Stmt(&mut self) -> Option<Stmt> {
        choice!(
            self.CreateTableStmt(),
            self.DropTableStmt(),
            self.InsertStmt(),
            self.act(|p, c| {
                let body = p.Query()?;
                Some(
                    QueryStmt {
                        body,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // CreateTableStmt
    //   = CREATE _ TABLE _ ine:IfNotExists? name:Text cols:TableColumns? orderBy:OptOrderByClause
    //   / CREATE _ SUPER _ TABLE _ ine:IfNotExists? name:Text _ typ:Type orderBy:OptOrderByClause
    fn CreateTableStmt(&mut self) -> Option<Stmt> {
        choice!(
            self.act(|p, c| {
                p.CREATE()?;
                p.ws()?;
                p.TABLE()?;
                p.ws()?;
                let ine = p.IfNotExists();
                let name = p.Text()?;
                let cols = p.TableColumns();
                let order_by = p.OptOrderByClause()?;
                Some(
                    CreateTableStmt {
                        name,
                        if_not_exists: ine.is_some(),
                        columns: cols.unwrap_or_default(),
                        typ: None,
                        order_by,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.CREATE()?;
                p.ws()?;
                p.SUPER()?;
                p.ws()?;
                p.TABLE()?;
                p.ws()?;
                let ine = p.IfNotExists();
                let name = p.Text()?;
                p.ws()?;
                let typ = p.Type()?;
                let order_by = p.OptOrderByClause()?;
                Some(
                    CreateTableStmt {
                        name,
                        if_not_exists: ine.is_some(),
                        columns: Vec::new(),
                        typ: Some(typ),
                        order_by,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // IfNotExists = IF _ NOT _ EXISTS _
    fn IfNotExists(&mut self) -> Option<bool> {
        self.seq(|p| {
            p.IF()?;
            p.ws()?;
            p.NOT()?;
            p.ws()?;
            p.EXISTS()?;
            p.ws()?;
            Some(true)
        })
    }

    // TableColumns
    //   = __ "(" __ first:ColumnDef rest:(__ "," __ col:ColumnDef)* __ ")"
    fn TableColumns(&mut self) -> Option<Vec<ColumnDef>> {
        self.seq(|p| {
            p.__()?;
            p.lit("(")?;
            p.__()?;
            let first = p.ColumnDef()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.ColumnDef()
            });
            p.__()?;
            p.lit(")")?;
            Some(prepend(first, rest))
        })
    }

    // ColumnDef
    //   = name:Identifier _ typ:Type OptTypeLength notNull:(_ NOT _ NULL / _ NULL)?
    fn ColumnDef(&mut self) -> Option<ColumnDef> {
        self.act(|p, c| {
            let name = p.Identifier()?;
            p.ws()?;
            let typ = p.Type()?;
            p.OptTypeLength()?;
            let not_null = choice!(
                p.seq(|p| {
                    p.ws()?;
                    p.NOT()?;
                    p.ws()?;
                    p.NULL()?;
                    Some(true)
                }),
                p.seq(|p| {
                    p.ws()?;
                    p.NULL()?;
                    Some(false)
                })
            );
            Some(ColumnDef {
                name,
                typ,
                not_null: not_null.unwrap_or(false),
                loc: p.loc(c),
            })
        })
    }

    // OptTypeLength = (__ "(" __ Digits __ ")")?
    fn OptTypeLength(&mut self) -> Option<()> {
        self.seq(|p| {
            p.__()?;
            p.lit("(")?;
            p.__()?;
            p.Digits()?;
            p.__()?;
            p.lit(")")
        });
        Some(())
    }

    // InsertBody
    //   = "(" __ q:Query __ ")" &(__ (";" / EOF))
    //   / Query
    fn InsertBody(&mut self) -> Option<Seq> {
        choice!(
            self.seq(|p| {
                p.lit("(")?;
                p.__()?;
                let q = p.Query()?;
                p.__()?;
                p.lit(")")?;
                p.and(|p| {
                    p.__()?;
                    choice!(p.lit(";"), p.EOF())
                })?;
                Some(q)
            }),
            self.Query()
        )
    }

    // DropTableStmt
    //   = DROP _ TABLE _ ie:(IF _ EXISTS _)? name:Text
    fn DropTableStmt(&mut self) -> Option<Stmt> {
        self.act(|p, c| {
            p.DROP()?;
            p.ws()?;
            p.TABLE()?;
            p.ws()?;
            let ie = p.seq(|p| {
                p.IF()?;
                p.ws()?;
                p.EXISTS()?;
                p.ws()
            });
            let name = p.Text()?;
            Some(
                DropTableStmt {
                    name,
                    if_exists: ie.is_some(),
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // InsertStmt
    //   = INSERT _ INTO _ table:Text cols:(__ "(" __ ids:Identifiers __ ")")? __ body:InsertBody
    fn InsertStmt(&mut self) -> Option<Stmt> {
        self.act(|p, c| {
            p.INSERT()?;
            p.ws()?;
            p.INTO()?;
            p.ws()?;
            let table = p.Text()?;
            let cols = p.seq(|p| {
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let ids = p.Identifiers()?;
                p.__()?;
                p.lit(")")?;
                Some(ids)
            });
            p.__()?;
            let body = p.InsertBody()?;
            Some(
                InsertStmt {
                    table,
                    columns: cols.unwrap_or_default(),
                    body,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // EndQuery = __ ";"? __ EOF
    fn EndQuery(&mut self) -> Option<()> {
        self.seq(|p| {
            p.__()?;
            p.lit(";");
            p.__()?;
            p.EOF()
        })
    }

    // Query
    //   = scope:Scope
    //   / Seq
    fn Query(&mut self) -> Option<Seq> {
        self.nest(|p| choice!(p.Scope().map(|s| vec![s.into()]), p.Seq()))
    }

    // Scope
    //   = decls:Decl+ body:Seq
    fn Scope(&mut self) -> Option<ScopeOp> {
        self.act(|p, c| {
            let decls = p.plus(|p| p.Decl())?;
            let body = p.Seq()?;
            Some(ScopeOp {
                decls,
                body,
                loc: p.loc(c),
            })
        })
    }

    // Seq
    //   = first:PipeOp rest:SeqTail*
    fn Seq(&mut self) -> Option<Seq> {
        self.seq(|p| {
            let first = p.PipeOp()?;
            let rest = p.star(|p| p.SeqTail());
            // MAX_SEQ is usize::MAX but in a browser.
            #[cfg(all(target_family = "wasm", target_os = "unknown"))]
            if rest.len() >= MAX_SEQ {
                p.stop(SEQ_ERROR);
                return None;
            }
            Some(prepend(first, rest))
        })
    }

    // SeqTail = __ Pipe __ o:PipeOp
    fn SeqTail(&mut self) -> Option<Op> {
        self.seq(|p| {
            p.__()?;
            p.Pipe()?;
            p.__()?;
            p.PipeOp()
        })
    }

    // Decl
    //   = v:AnyDecl _
    fn Decl(&mut self) -> Option<Decl> {
        self.seq(|p| {
            let v = p.AnyDecl()?;
            p.ws()?;
            Some(v)
        })
    }

    // AnyDecl = ImportDecl / ConstDecl / FuncDecl / OpDecl / PragmaDecl / QueryDecl / TypeDecl
    fn AnyDecl(&mut self) -> Option<Decl> {
        choice!(
            self.ImportDecl(),
            self.ConstDecl(),
            self.FuncDecl(),
            self.OpDecl(),
            self.PragmaDecl(),
            self.QueryDecl(),
            self.TypeDecl()
        )
    }

    // ImportDecl
    //   = IMPORT _ path:(SingleQuotedString / DoubleQuotedString) alias:ImportAlias?
    //   / IMPORT _ name:IdentifierName version:("@" v:ImportVersion)? alias:ImportAlias?
    //
    // The two are folded into one, since they begin and end the same.
    fn ImportDecl(&mut self) -> Option<Decl> {
        self.act(|p, c| {
            p.IMPORT()?;
            p.ws()?;
            let path = choice!(p.SingleQuotedString(), p.DoubleQuotedString());
            let (mut name, mut version) = (String::new(), String::new());
            if path.is_none() {
                name = p.IdentifierName()?;
                let v = p.seq(|p| {
                    p.lit("@")?;
                    p.ImportVersion()
                });
                version = v.unwrap_or_default();
            }
            let alias = p.ImportAlias();
            Some(
                ImportDecl {
                    name,
                    version,
                    path: path.unwrap_or_default(),
                    alias,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // ImportVersion = [0-9]+ ("." [0-9]+)*
    fn ImportVersion(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.plus(|p| p.class(|c| c.is_ascii_digit()))?;
            p.star(|p| {
                p.lit(".")?;
                p.plus(|p| p.class(|c| c.is_ascii_digit()))
            });
            Some(p.text(c))
        })
    }

    // ImportAlias = _ AS _ id:Identifier
    fn ImportAlias(&mut self) -> Option<ID> {
        self.seq(|p| {
            p.ws()?;
            p.AS()?;
            p.ws()?;
            p.Identifier()
        })
    }

    // ConstDecl
    //   = CONST _ name:Identifier __ "=" __ expr:Expr
    fn ConstDecl(&mut self) -> Option<Decl> {
        self.act(|p, c| {
            p.CONST()?;
            p.ws()?;
            let name = p.Identifier()?;
            p.__()?;
            p.lit("=")?;
            p.__()?;
            let expr = p.Expr()?;
            Some(
                ConstDecl {
                    name,
                    expr,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // FuncDecl
    //   = FN _ name:Identifier __ "(" __ params:Identifiers? __ ")" __ ":" __ expr:Expr
    fn FuncDecl(&mut self) -> Option<Decl> {
        self.act(|p, c| {
            p.FN()?;
            p.ws()?;
            let name = p.Identifier()?;
            p.__()?;
            p.lit("(")?;
            p.__()?;
            let params = p.Identifiers();
            p.__()?;
            p.lit(")")?;
            p.__()?;
            p.lit(":")?;
            p.__()?;
            let expr = p.Expr()?;
            Some(
                FuncDecl {
                    name,
                    lambda: LambdaExpr {
                        params: params.unwrap_or_default(),
                        expr,
                        loc: p.loc(c),
                    },
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // QueryDecl
    //   = LET _ name:Identifier __ "=" __ m:(MATERIALIZED __)? "(" __ body:Query __ ")"
    fn QueryDecl(&mut self) -> Option<Decl> {
        self.act(|p, c| {
            p.LET()?;
            p.ws()?;
            let name = p.Identifier()?;
            p.__()?;
            p.lit("=")?;
            p.__()?;
            let m = p.seq(|p| {
                p.MATERIALIZED()?;
                p.__()
            });
            p.lit("(")?;
            p.__()?;
            let body = p.Query()?;
            p.__()?;
            p.lit(")")?;
            Some(
                QueryDecl {
                    name,
                    materialized: m.is_some(),
                    body,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // LambdaExpr
    //   = LAMBDA params:(_ ids:Identifiers)? __ ":" __ expr:Expr
    //   / "(" __ lambda:LambdaExpr __ ")"
    //
    // Memoized: Function tries it at each parenthesis of nested ones, where
    // it reads ahead through all of them, which takes time quadratic in the
    // nesting (as in Go).
    fn LambdaExpr(&mut self) -> Option<LambdaExpr> {
        self.memo(Rule::LambdaExpr, |p| p.lambda_expr())
    }

    fn lambda_expr(&mut self) -> Option<LambdaExpr> {
        choice!(
            self.act(|p, c| {
                p.LAMBDA()?;
                let params = p.seq(|p| {
                    p.ws()?;
                    p.Identifiers()
                });
                p.__()?;
                p.lit(":")?;
                p.__()?;
                let expr = p.Expr()?;
                Some(LambdaExpr {
                    params: params.unwrap_or_default(),
                    expr,
                    loc: p.loc(c),
                })
            }),
            self.seq(|p| {
                p.lit("(")?;
                p.__()?;
                let lambda = p.nest(|p| p.LambdaExpr())?;
                p.__()?;
                p.lit(")")?;
                Some(lambda)
            })
        )
    }

    // FuncOrExprs
    //   = first:FuncOrExpr rest:(__ "," __ f:FuncOrExpr)*
    fn FuncOrExprs(&mut self) -> Option<Vec<Expr>> {
        self.seq(|p| {
            let first = p.FuncOrExpr()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.FuncOrExpr()
            });
            Some(prepend(first, rest))
        })
    }

    // FuncOrExpr = FuncValue / Expr
    fn FuncOrExpr(&mut self) -> Option<Expr> {
        choice!(self.FuncValue(), self.Expr())
    }

    // OpDecl
    //   = OP _ name:Identifier params:(_ ids:Identifiers)? __ ":" __ body:ScopeBody
    fn OpDecl(&mut self) -> Option<Decl> {
        self.act(|p, c| {
            p.OP()?;
            p.ws()?;
            let name = p.Identifier()?;
            let params = p.seq(|p| {
                p.ws()?;
                p.Identifiers()
            });
            p.__()?;
            p.lit(":")?;
            p.__()?;
            let body = p.ScopeBody()?;
            Some(
                OpDecl {
                    name,
                    params: params.unwrap_or_default(),
                    body,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // ScopeBody
    //   = "(" __ scope:Scope __ ")"
    //   / "(" __ seq:Seq __ ")"
    fn ScopeBody(&mut self) -> Option<Seq> {
        choice!(
            self.seq(|p| {
                p.lit("(")?;
                p.__()?;
                let scope = p.nest(|p| p.Scope())?;
                p.__()?;
                p.lit(")")?;
                Some(vec![scope.into()])
            }),
            self.seq(|p| {
                p.lit("(")?;
                p.__()?;
                let seq = p.nest(|p| p.Seq())?;
                p.__()?;
                p.lit(")")?;
                Some(seq)
            })
        )
    }

    // PragmaDecl
    //   = PRAGMA _ name:Identifier expr:(__ "=" __ e:Expr)?
    fn PragmaDecl(&mut self) -> Option<Decl> {
        self.act(|p, c| {
            p.PRAGMA()?;
            p.ws()?;
            let name = p.Identifier()?;
            let expr = p.seq(|p| {
                p.__()?;
                p.lit("=")?;
                p.__()?;
                p.Expr()
            });
            Some(
                PragmaDecl {
                    name,
                    expr,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // TypeDecl
    //   = TYPE _ name:Identifier __ "=" __ typ:Type
    //   / TYPE _ name:Identifier __ "=" __ "(" __ body:Query __ ")"
    fn TypeDecl(&mut self) -> Option<Decl> {
        choice!(
            self.act(|p, c| {
                p.TYPE()?;
                p.ws()?;
                let name = p.Identifier()?;
                p.__()?;
                p.lit("=")?;
                p.__()?;
                let typ = p.Type()?;
                Some(
                    TypeDecl {
                        name,
                        typ,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.TYPE()?;
                p.ws()?;
                let name = p.Identifier()?;
                p.__()?;
                p.lit("=")?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let body = p.Query()?;
                p.__()?;
                p.lit(")")?;
                Some(
                    TypeQueryDecl {
                        name,
                        body,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // PipeOp
    //   = Operator
    //   / "(" __ scope:Scope __ ")"
    //   / a:AssignmentOp &EndOfOp
    //   / !(Function EndOfOp) a:Aggregation &EndOfOp
    //   / !CallIDGuard name:Identifier _ !CallExprGuard args:FuncOrExprs
    //   / !CallIDGuard package:Identifier "." name:Identifier _ !CallExprGuard !BetweenGuard !("-" / "+") args:FuncOrExprs &EndOfOp
    //   / !CallIDGuard name:Identifier &EndOfOp
    //   / !((Identifier / Literal) __ (Pipe/EOF)) e:Expr
    fn PipeOp(&mut self) -> Option<Op> {
        choice!(
            self.Operator(),
            self.seq(|p| {
                p.lit("(")?;
                p.__()?;
                let scope = p.nest(|p| p.Scope())?;
                p.__()?;
                p.lit(")")?;
                Some(scope.into())
            }),
            self.seq(|p| {
                let a = p.AssignmentOp()?;
                p.and(|p| p.EndOfOp())?;
                Some(a)
            }),
            self.seq(|p| {
                p.not(|p| {
                    p.Function()?;
                    p.EndOfOp()
                })?;
                let a = p.Aggregation()?;
                p.and(|p| p.EndOfOp())?;
                Some(a)
            }),
            self.act(|p, c| {
                p.not(|p| p.CallIDGuard())?;
                let name = p.Identifier()?;
                p.ws()?;
                p.not(|p| p.CallExprGuard())?;
                let args = p.FuncOrExprs()?;
                Some(
                    CallOp {
                        package: None,
                        name,
                        args,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.not(|p| p.CallIDGuard())?;
                let package = p.Identifier()?;
                p.lit(".")?;
                let name = p.Identifier()?;
                p.ws()?;
                p.not(|p| p.CallExprGuard())?;
                p.not(|p| p.BetweenGuard())?;
                p.not(|p| choice!(p.lit("-"), p.lit("+")))?;
                let args = p.FuncOrExprs()?;
                p.and(|p| p.EndOfOp())?;
                Some(
                    CallOp {
                        package: Some(package),
                        name,
                        args,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.not(|p| p.CallIDGuard())?;
                let name = p.Identifier()?;
                p.and(|p| p.EndOfOp())?;
                Some(
                    CallOp {
                        package: None,
                        name,
                        args: Vec::new(),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.not(|p| {
                    choice!(p.Identifier().map(|_| ()), p.Literal().map(|_| ()))?;
                    p.__()?;
                    choice!(p.Pipe(), p.EOF())
                })?;
                let expr = p.Expr()?;
                Some(
                    ExprOp {
                        expr,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // EndOfOp = __ (Pipe / ")" / "]" / ";" / EOF)
    fn EndOfOp(&mut self) -> Option<()> {
        self.seq(|p| {
            p.__()?;
            choice!(p.Pipe(), p.lit(")"), p.lit("]"), p.lit(";"), p.EOF())
        })
    }

    // Pipe = "|>" / "|"
    fn Pipe(&mut self) -> Option<()> {
        choice!(self.lit("|>"), self.lit("|"))
    }

    // CallExprGuard = IN / LIKE / IS / OR / AND
    fn CallExprGuard(&mut self) -> Option<()> {
        choice!(
            self.IN(),
            self.LIKE(),
            self.IS(),
            self.OR().map(|_| ()),
            self.AND().map(|_| ())
        )
    }

    // BetweenGuard = BETWEEN / NOT _ (IN / LIKE / BETWEEN)
    fn BetweenGuard(&mut self) -> Option<()> {
        choice!(
            self.BETWEEN(),
            self.seq(|p| {
                p.NOT()?;
                p.ws()?;
                choice!(p.IN(), p.LIKE(), p.BETWEEN())
            })
        )
    }

    // CallIDGuard = NOT / SQLGuard / PRAGMA
    fn CallIDGuard(&mut self) -> Option<()> {
        choice!(self.NOT(), self.SQLGuard(), self.PRAGMA())
    }

    // ExprGuard = __ (Comparator / AdditiveOperator / MultiplicativeOperator / ":" / "(" / "[" / "~")
    fn ExprGuard(&mut self) -> Option<()> {
        self.seq(|p| {
            p.__()?;
            choice!(
                p.Comparator().map(|_| ()),
                p.AdditiveOperator().map(|_| ()),
                p.MultiplicativeOperator().map(|_| ()),
                p.lit(":"),
                p.lit("("),
                p.lit("["),
                p.lit("~")
            )
        })
    }

    // Comparator
    //   = ("==" / "=" / "!=" / "<>" / IN / LIKE / "<=" / "<" / ">=" / ">")
    //   / NOT _ LIKE
    //   / NOT _ IN
    fn Comparator(&mut self) -> Option<String> {
        choice!(
            self.act(|p, c| {
                choice!(
                    p.lit("=="),
                    p.lit("="),
                    p.lit("!="),
                    p.lit("<>"),
                    p.IN(),
                    p.LIKE(),
                    p.lit("<="),
                    p.lit("<"),
                    p.lit(">="),
                    p.lit(">")
                )?;
                Some(p.text(c))
            }),
            self.seq(|p| {
                p.NOT()?;
                p.ws()?;
                p.LIKE()?;
                Some("not like".to_string())
            }),
            self.seq(|p| {
                p.NOT()?;
                p.ws()?;
                p.IN()?;
                Some("not in".to_string())
            })
        )
    }

    // SearchBoolean
    //   = first:SearchAnd rest:SearchOrTerm*
    fn SearchBoolean(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.chain(|p| {
                let first = p.SearchAnd()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    let term = p.SearchOrTerm()?;
                    p.link(link)?;
                    Some(term)
                });
                Some(p.make_binary_expr_chain(first, rest, c))
            })
        })
    }

    // SearchOrTerm = _ OR _ t:SearchAnd
    fn SearchOrTerm(&mut self) -> Option<(String, Expr)> {
        self.seq(|p| {
            p.ws()?;
            p.OR()?;
            p.ws()?;
            let t = p.SearchAnd()?;
            Some(("or".to_string(), t))
        })
    }

    // SearchAnd
    //   = first:SearchFactor
    //     rest:((_ AND)? _ !OR expr:SearchFactor)*
    fn SearchAnd(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.chain(|p| {
                let first = p.SearchFactor()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    p.seq(|p| {
                        p.ws()?;
                        p.AND()
                    });
                    p.ws()?;
                    p.not(|p| p.OR())?;
                    let expr = p.SearchFactor()?;
                    p.link(link)?;
                    Some(("and".to_string(), expr))
                });
                Some(p.make_binary_expr_chain(first, rest, c))
            })
        })
    }

    // SearchFactor
    //   = (NOT _ / "!" __) e:SearchFactor
    //   / "(" __ expr:SearchBoolean __ ")"
    //   / SearchExpr
    fn SearchFactor(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                choice!(
                    p.seq(|p| {
                        p.NOT()?;
                        p.ws()
                    }),
                    p.seq(|p| {
                        p.lit("!")?;
                        p.__()
                    })
                )?;
                let operand = p.nest(|p| p.SearchFactor())?;
                Some(
                    UnaryExpr {
                        op: "!".into(),
                        operand,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.seq(|p| {
                p.lit("(")?;
                p.__()?;
                let expr = p.nest(|p| p.SearchBoolean())?;
                p.__()?;
                p.lit(")")?;
                Some(expr)
            }),
            self.SearchExpr()
        )
    }

    // SearchExpr
    //   = Regexp
    //   / g:Glob !ExprGuard
    //   / v:SearchValue (!ExprGuard / &(_ Glob))
    //   / SearchPredicate
    fn SearchExpr(&mut self) -> Option<Expr> {
        choice!(
            self.Regexp().map(Expr::from),
            self.seq(|p| {
                let g = p.Glob()?;
                p.not(|p| p.ExprGuard())?;
                Some(g.into())
            }),
            self.act(|p, c| {
                let v = p.SearchValue()?;
                choice!(
                    p.not(|p| p.ExprGuard()),
                    p.and(|p| {
                        p.ws()?;
                        p.Glob()
                    })
                )?;
                // The AST's enums implement Drop (see ast/deep.rs), so
                // nothing moves out of them: the value is cloned.
                let value = match &v {
                    Expr::Primitive(x) => Value::Primitive(x.clone()),
                    Expr::DoubleQuoteExpr(x) => Value::DoubleQuoteExpr(x.clone()),
                    Expr::TypeValue(x) => Value::TypeValue(x.clone()),
                    _ => {
                        p.go_panic(c, "search value is not an ast.Value");
                        return Some(p.new_primitive(c, "string", "").into());
                    }
                };
                Some(
                    SearchTermExpr {
                        text: p.text(c),
                        value,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.SearchPredicate()
        )
    }

    // SearchPredicate
    //   = lhs:AdditiveExpr __ op:Comparator __ rhs:AdditiveExpr
    //   / f:Function
    fn SearchPredicate(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                let lhs = p.AdditiveExpr()?;
                p.__()?;
                let op = p.Comparator()?;
                p.__()?;
                let rhs = p.AdditiveExpr()?;
                Some(
                    BinaryExpr {
                        op,
                        lhs,
                        rhs,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.Function()
        )
    }

    // SearchValue
    //   = Literal
    //   / !Regexp v:KeyWord
    fn SearchValue(&mut self) -> Option<Expr> {
        choice!(
            self.Literal(),
            self.act(|p, c| {
                p.not(|p| p.Regexp())?;
                let v = p.KeyWord()?;
                Some(p.new_primitive(c, "string", v).into())
            })
        )
    }

    // Glob
    //   = pattern:GlobPattern
    fn Glob(&mut self) -> Option<GlobExpr> {
        self.act(|p, c| {
            let pattern = p.GlobPattern()?;
            Some(GlobExpr {
                pattern,
                loc: p.loc(c),
            })
        })
    }

    // Regexp
    //   = "/" pattern:RegexpBody "/" !KeyWordStart
    fn Regexp(&mut self) -> Option<RegexpExpr> {
        self.act(|p, c| {
            p.lit("/")?;
            let pattern = p.RegexpBody()?;
            p.lit("/")?;
            p.not(|p| p.KeyWordStart())?;
            Some(RegexpExpr {
                pattern,
                loc: p.loc(c),
            })
        })
    }

    // RegexpBody
    //   = ([^/\\] / "\\" .)+
    fn RegexpBody(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.plus(|p| {
                choice!(
                    p.class(|ch| ch != '/' && ch != '\\').map(|_| ()),
                    p.seq(|p| {
                        p.lit("\\")?;
                        p.any().map(|_| ())
                    })
                )
            })?;
            Some(p.text(c))
        })
    }

    // === Aggregations ===

    // Aggregation
    //   = Aggregate? keys:AggregateKeys limit:LimitArg
    //   / Aggregate? aggs:AggAssignments keys:(_ AggregateKeys)? limit:LimitArg &EndOfOp
    //   / Aggregate aggs:Assignments keys:(_ AggregateKeys)? limit:LimitArg
    fn Aggregation(&mut self) -> Option<Op> {
        choice!(
            self.act(|p, c| {
                p.Aggregate();
                let keys = p.AggregateKeys()?;
                let limit = p.LimitArg()?;
                let limit = p.limit_int(c, limit);
                Some(
                    AggregateOp {
                        limit,
                        keys,
                        aggs: Vec::new(),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.Aggregate();
                let aggs = p.AggAssignments()?;
                let keys = p.seq(|p| {
                    p.ws()?;
                    p.AggregateKeys()
                });
                let limit = p.LimitArg()?;
                p.and(|p| p.EndOfOp())?;
                let limit = p.limit_int(c, limit);
                Some(
                    AggregateOp {
                        limit,
                        keys: keys.unwrap_or_default(),
                        aggs,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.Aggregate()?;
                let aggs = p.Assignments()?;
                let keys = p.seq(|p| {
                    p.ws()?;
                    p.AggregateKeys()
                });
                let limit = p.LimitArg()?;
                let limit = p.limit_int(c, limit);
                Some(
                    AggregateOp {
                        limit,
                        keys: keys.unwrap_or_default(),
                        aggs,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    /// Go's `limit.(int)` in the actions of Aggregation, which panics if
    /// `LimitArg`'s `UInt` was too big for an int (Go's `nil`).
    fn limit_int(&mut self, c: usize, limit: Option<i64>) -> i64 {
        limit.unwrap_or_else(|| {
            self.go_panic(c, "limit is nil, not int");
            0
        })
    }

    // Aggregate = (AGGREGATE / SUMMARIZE) _
    fn Aggregate(&mut self) -> Option<()> {
        self.seq(|p| {
            choice!(p.AGGREGATE(), p.SUMMARIZE())?;
            p.ws()
        })
    }

    // AggregateKeys
    //   = (GROUP _)? BY _ columns:Assignments
    fn AggregateKeys(&mut self) -> Option<Assignments> {
        self.seq(|p| {
            p.seq(|p| {
                p.GROUP()?;
                p.ws()
            });
            p.BY()?;
            p.ws()?;
            p.Assignments()
        })
    }

    // LimitArg
    //   = _ WITH _ "-limit" _ limit:UInt
    //   / ""
    fn LimitArg(&mut self) -> Option<Option<i64>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.WITH()?;
                p.ws()?;
                p.lit("-limit")?;
                p.ws()?;
                p.UInt()
            }),
            self.lit("").map(|_| Some(0))
        )
    }

    // AggAssignment
    //   = lval:Lval __ ":=" __ agg:AggFunc
    //   / agg:AggFunc
    fn AggAssignment(&mut self) -> Option<Assignment> {
        choice!(
            self.act(|p, c| {
                let lval = p.Lval()?;
                p.__()?;
                p.lit(":=")?;
                p.__()?;
                let agg = p.AggFunc()?;
                Some(Assignment {
                    lhs: Some(lval),
                    rhs: agg,
                    loc: p.loc(c),
                })
            }),
            self.act(|p, c| {
                let agg = p.AggFunc()?;
                Some(Assignment {
                    lhs: None,
                    rhs: agg,
                    loc: p.loc(c),
                })
            })
        )
    }

    // AggFunc
    //   = name:AggName __ "(" __ q:(ALL / DISTINCT) _ expr:Expr __ ")" filter:FilterClause?
    //   / name:AggName __ "(" __ expr:Expr params:AggParam* __ ")" filter:FilterClause?
    //   / name:AggName __ "(" __ ")" filter:FilterClause?
    //   / cs:CountStar filter:FilterClause?
    fn AggFunc(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                let name = p.AggName()?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                // Go tests the matched text with strings.EqualFold, which
                // doesn't fold U+0130 as the keyword's match does, so Go
                // takes "dİstinct" as false (see port/DIVERGENCES.md).
                let distinct = choice!(p.ALL().map(|_| false), p.DISTINCT().map(|_| true))?;
                p.ws()?;
                let expr = p.Expr()?;
                p.__()?;
                p.lit(")")?;
                let filter = p.FilterClause();
                Some(
                    AggFuncExpr {
                        name,
                        distinct,
                        expr: Some(expr),
                        params: Vec::new(),
                        filter,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let name = p.AggName()?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let expr = p.Expr()?;
                let params = p.star(|p| p.AggParam());
                p.__()?;
                p.lit(")")?;
                let filter = p.FilterClause();
                Some(
                    AggFuncExpr {
                        name,
                        distinct: false,
                        expr: Some(expr),
                        params,
                        filter,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let name = p.AggName()?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                p.lit(")")?;
                let filter = p.FilterClause();
                Some(
                    AggFuncExpr {
                        name,
                        distinct: false,
                        expr: None,
                        params: Vec::new(),
                        filter,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.CountStar()?;
                let filter = p.FilterClause();
                Some(
                    AggFuncExpr {
                        name: "count".into(),
                        distinct: false,
                        expr: None,
                        params: Vec::new(),
                        filter,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // AggParam = __ "," __ expr:Expr
    fn AggParam(&mut self) -> Option<Expr> {
        self.seq(|p| {
            p.__()?;
            p.lit(",")?;
            p.__()?;
            p.Expr()
        })
    }

    // AggName
    //   = IdentifierName
    //   / AND
    //   / OR
    fn AggName(&mut self) -> Option<String> {
        choice!(
            self.IdentifierName(),
            self.AND().map(String::from),
            self.OR().map(String::from)
        )
    }

    // FilterClause = _ FILTER __ "(" __ (WHERE _)? expr:Expr __ ")"
    fn FilterClause(&mut self) -> Option<Expr> {
        self.seq(|p| {
            p.ws()?;
            p.FILTER()?;
            p.__()?;
            p.lit("(")?;
            p.__()?;
            p.seq(|p| {
                p.WHERE()?;
                p.ws()
            });
            let expr = p.Expr()?;
            p.__()?;
            p.lit(")")?;
            Some(expr)
        })
    }

    // AggAssignments
    //   = first:AggAssignment rest:(__ "," __ AggAssignment)*
    fn AggAssignments(&mut self) -> Option<Vec<Assignment>> {
        self.seq(|p| {
            let first = p.AggAssignment()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.AggAssignment()
            });
            Some(prepend(first, rest))
        })
    }

    // CountStar = COUNT __ "(" __ "*" __ ")"
    fn CountStar(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.COUNT()?;
            p.__()?;
            p.lit("(")?;
            p.__()?;
            p.lit("*")?;
            p.__()?;
            p.lit(")")?;
            Some(
                CallExpr {
                    func: FuncNameExpr {
                        package: String::new(),
                        name: "count".into(),
                        loc: p.loc(c),
                    }
                    .into(),
                    args: Vec::new(),
                    method: false,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // === Operators ===

    // Operator
    //   = op:SQLOp &EndOfOp
    //   / ForkOp / SwitchOp / SearchOp / AssertOp / SortOp / TopOp / CallOp
    //   / CountOp / CutOp / DistinctOp / DropOp / HeadOp / TailOp / SkipOp
    //   / WhereOp / UniqOp / PutOp / RenameOp / FuseOp / JoinOp / ShapesOp
    //   / FromOp / PassOp / MergeOp / UnnestOp / ValuesOp / LoadOp
    //   / OutputOp / DebugOp / InferOp
    fn Operator(&mut self) -> Option<Op> {
        choice!(
            self.seq(|p| {
                let op = p.SQLOp()?;
                p.and(|p| p.EndOfOp())?;
                Some(op)
            }),
            self.ForkOp(),
            self.SwitchOp(),
            self.SearchOp(),
            self.AssertOp(),
            self.SortOp(),
            self.TopOp(),
            self.CallOp(),
            self.CountOp(),
            self.CutOp(),
            self.DistinctOp(),
            self.DropOp(),
            self.HeadOp(),
            self.TailOp(),
            self.SkipOp(),
            self.WhereOp(),
            self.UniqOp(),
            self.PutOp(),
            self.RenameOp(),
            self.FuseOp(),
            self.JoinOp(),
            self.ShapesOp(),
            self.FromOp(),
            self.PassOp(),
            self.MergeOp(),
            self.UnnestOp(),
            self.ValuesOp(),
            self.LoadOp(),
            self.OutputOp(),
            self.DebugOp(),
            self.InferOp()
        )
    }

    // ForkOp =
    //   FORK paths:( __ path:ScopeBody)+
    fn ForkOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.FORK()?;
            let paths = p.plus(|p| {
                p.__()?;
                p.ScopeBody()
            })?;
            Some(
                ForkOp {
                    paths,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // SwitchOp
    //   = SWITCH _ cases:SwitchPath+
    //   / SWITCH _ expr:Expr _ cases:SwitchPath+
    fn SwitchOp(&mut self) -> Option<Op> {
        choice!(
            self.act(|p, c| {
                p.SWITCH()?;
                p.ws()?;
                let cases = p.plus(|p| p.SwitchPath())?;
                Some(
                    SwitchOp {
                        expr: None,
                        cases,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.SWITCH()?;
                p.ws()?;
                let expr = p.Expr()?;
                p.ws()?;
                let cases = p.plus(|p| p.SwitchPath())?;
                Some(
                    SwitchOp {
                        expr: Some(expr),
                        cases,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // SwitchPath
    //   = __ expr:Case __ path:ScopeBody
    fn SwitchPath(&mut self) -> Option<Case> {
        self.seq(|p| {
            p.__()?;
            let expr = p.Case()?;
            p.__()?;
            let path = p.ScopeBody()?;
            Some(Case { expr, path })
        })
    }

    // Case
    //   = CASE _ expr:Expr
    //   / DEFAULT
    fn Case(&mut self) -> Option<Option<Expr>> {
        choice!(
            self.seq(|p| {
                p.CASE()?;
                p.ws()?;
                Some(Some(p.Expr()?))
            }),
            self.DEFAULT().map(|_| None)
        )
    }

    // SearchOp
    //   = (SEARCH _ / "?" __) expr:SearchBoolean
    fn SearchOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            choice!(
                p.seq(|p| {
                    p.SEARCH()?;
                    p.ws()
                }),
                p.seq(|p| {
                    p.lit("?")?;
                    p.__()
                })
            )?;
            let expr = p.SearchBoolean()?;
            Some(
                SearchOp {
                    expr,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // AssertOp
    //   = ASSERT _ expr:(e:Expr)
    fn AssertOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.ASSERT()?;
            p.ws()?;
            let (expr, text) = p.act(|p, c| {
                let e = p.Expr()?;
                Some((e, p.text(c)))
            })?;
            Some(
                AssertOp {
                    expr,
                    text,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // SortOp
    //   = (SORT / ORDER _ BY) args:SortArgs exprs:(__ e:OrderByList)?
    fn SortOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            choice!(
                p.SORT(),
                p.seq(|p| {
                    p.ORDER()?;
                    p.ws()?;
                    p.BY()
                })
            )?;
            let args = p.SortArgs()?;
            let exprs = p.seq(|p| {
                p.__()?;
                p.OrderByList()
            });
            // Go's args.(map[string]any) panics on the nil of a duplicate
            // argument, which SortArgs has reported.
            Some(
                SortOp {
                    exprs: exprs.unwrap_or_default(),
                    reverse: args.unwrap_or(false),
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // SortArgs = args:(_ a:SortArg)*
    fn SortArgs(&mut self) -> Option<Option<bool>> {
        self.act(|p, c| {
            let args = p.star(|p| {
                p.ws()?;
                p.SortArg()
            });
            match make_arg_map(&args) {
                Ok(r) => Some(Some(r)),
                Err(e) => {
                    p.add_err_at(c, e);
                    Some(None)
                }
            }
        })
    }

    // SortArg
    //   = "-r"
    fn SortArg(&mut self) -> Option<&'static str> {
        self.lit("-r").map(|_| "r")
    }

    // TopOp
    //   = TOP args:SortArgs limit:(_ e:Expr)? exprs:(_ e:OrderByList)?
    fn TopOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.TOP()?;
            let args = p.SortArgs()?;
            let limit = p.seq(|p| {
                p.ws()?;
                p.Expr()
            });
            let exprs = p.seq(|p| {
                p.ws()?;
                p.OrderByList()
            });
            Some(
                TopOp {
                    limit,
                    exprs: exprs.unwrap_or_default(),
                    reverse: args.unwrap_or(false),
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // CallOp
    //   = CALL _ package:Identifier "." name:Identifier args:((_ args:FuncOrExprs))?
    //   / CALL _ name:Identifier args:((_ args:FuncOrExprs))?
    //
    // The two are folded into one, since the second matches exactly when
    // the first fails and begins the same.
    fn CallOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.CALL()?;
            p.ws()?;
            let mut name = p.Identifier()?;
            let member = p.seq(|p| {
                p.lit(".")?;
                p.Identifier()
            });
            let package = member.map(|m| std::mem::replace(&mut name, m));
            let args = p.seq(|p| {
                p.ws()?;
                p.FuncOrExprs()
            });
            Some(
                CallOp {
                    package,
                    name,
                    args: args.unwrap_or_default(),
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // CountOp
    //   = COUNT _ rec:Record
    //   / COUNT &EndOfOp
    fn CountOp(&mut self) -> Option<Op> {
        choice!(
            self.act(|p, c| {
                p.COUNT()?;
                p.ws()?;
                let rec = p.Record()?;
                Some(
                    CountOp {
                        expr: Some(rec),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.COUNT()?;
                p.and(|p| p.EndOfOp())?;
                Some(
                    CountOp {
                        expr: None,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // CutOp
    //   = CUT _ args:Assignments
    fn CutOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.CUT()?;
            p.ws()?;
            let args = p.Assignments()?;
            Some(
                CutOp {
                    args,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // DistinctOp
    //   = DISTINCT _ e:Expr
    fn DistinctOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.DISTINCT()?;
            p.ws()?;
            let expr = p.Expr()?;
            Some(
                DistinctOp {
                    expr,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // DropOp
    //   = DROP _ args:Lvals
    fn DropOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.DROP()?;
            p.ws()?;
            let args = p.Lvals()?;
            Some(
                DropOp {
                    args,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // HeadOp
    //   = (HEAD / LIMIT) _ count:Expr
    //   / HEAD &EndOfOp
    fn HeadOp(&mut self) -> Option<Op> {
        choice!(
            self.act(|p, c| {
                choice!(p.HEAD(), p.LIMIT())?;
                p.ws()?;
                let count = p.Expr()?;
                Some(
                    HeadOp {
                        count: Some(count),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.HEAD()?;
                p.and(|p| p.EndOfOp())?;
                Some(
                    HeadOp {
                        count: None,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // TailOp
    //   = TAIL _ count:Expr
    //   / TAIL &EndOfOp
    fn TailOp(&mut self) -> Option<Op> {
        choice!(
            self.act(|p, c| {
                p.TAIL()?;
                p.ws()?;
                let count = p.Expr()?;
                Some(
                    TailOp {
                        count: Some(count),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.TAIL()?;
                p.and(|p| p.EndOfOp())?;
                Some(
                    TailOp {
                        count: None,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // SkipOp
    //   = SKIP _ count:Expr
    fn SkipOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.SKIP()?;
            p.ws()?;
            let count = p.Expr()?;
            Some(
                SkipOp {
                    count,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // WhereOp
    //   = WHERE _ expr:Expr
    fn WhereOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.WHERE()?;
            p.ws()?;
            let expr = p.Expr()?;
            Some(
                WhereOp {
                    expr,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // UniqOp
    //   = UNIQ _ "-c"
    //   / UNIQ &EndOfOp
    fn UniqOp(&mut self) -> Option<Op> {
        choice!(
            self.act(|p, c| {
                p.UNIQ()?;
                p.ws()?;
                p.lit("-c")?;
                Some(
                    UniqOp {
                        cflag: true,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.UNIQ()?;
                p.and(|p| p.EndOfOp())?;
                Some(
                    UniqOp {
                        cflag: false,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // PutOp
    //   = PUT _ args:Assignments
    fn PutOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.PUT()?;
            p.ws()?;
            let args = p.Assignments()?;
            Some(
                PutOp {
                    args,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // RenameOp
    //   = RENAME _ first:Assignment rest:(__ "," __ cl:Assignment)*
    fn RenameOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.RENAME()?;
            p.ws()?;
            let first = p.Assignment()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.Assignment()
            });
            Some(
                RenameOp {
                    args: prepend(first, rest),
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // FuseOp
    //   = FUSE &EndOfOp
    //   / SUPERFUSE &EndOfOp
    fn FuseOp(&mut self) -> Option<Op> {
        choice!(
            self.act(|p, c| {
                p.FUSE()?;
                p.and(|p| p.EndOfOp())?;
                Some(
                    FuseOp {
                        complete: false,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.SUPERFUSE()?;
                p.and(|p| p.EndOfOp())?;
                Some(
                    FuseOp {
                        complete: true,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // JoinOp
    //   = CROSS _ JOIN rightInput:JoinRightInput alias:OptJoinAlias
    //   / style:JoinStyle JOIN rightInput:JoinRightInput alias:OptJoinAlias _ e:JoinCond
    fn JoinOp(&mut self) -> Option<Op> {
        choice!(
            self.act(|p, c| {
                p.CROSS()?;
                p.ws()?;
                p.JOIN()?;
                let right_input = p.JoinRightInput()?;
                let alias = p.OptJoinAlias()?;
                Some(
                    JoinOp {
                        style: "cross".into(),
                        right_input,
                        alias,
                        cond: None,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let style = p.JoinStyle()?;
                p.JOIN()?;
                let right_input = p.JoinRightInput()?;
                let alias = p.OptJoinAlias()?;
                p.ws()?;
                let cond = p.JoinCond()?;
                Some(
                    JoinOp {
                        style,
                        right_input,
                        alias,
                        cond: Some(cond),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // JoinStyle
    //   = ANTI _
    //   / INNER _
    //   / LEFT  _
    //   / RIGHT _
    //   / ""
    fn JoinStyle(&mut self) -> Option<String> {
        choice!(
            self.seq(|p| {
                p.ANTI()?;
                p.ws()?;
                Some("anti".to_string())
            }),
            self.seq(|p| {
                p.INNER()?;
                p.ws()?;
                Some("inner".to_string())
            }),
            self.seq(|p| {
                p.LEFT()?;
                p.ws()?;
                Some("left".to_string())
            }),
            self.seq(|p| {
                p.RIGHT()?;
                p.ws()?;
                Some("right".to_string())
            }),
            self.lit("").map(|_| String::new())
        )
    }

    // OptJoinAlias
    //   = _ AS _ a:JoinAlias
    //   / ""
    fn OptJoinAlias(&mut self) -> Option<Option<JoinAlias>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.AS()?;
                p.ws()?;
                Some(Some(p.JoinAlias()?))
            }),
            self.lit("").map(|_| None)
        )
    }

    // JoinAlias
    //   = "{" __ left:Identifier __ "," __ right:Identifier __ "}"
    fn JoinAlias(&mut self) -> Option<JoinAlias> {
        self.act(|p, c| {
            p.lit("{")?;
            p.__()?;
            let left = p.Identifier()?;
            p.__()?;
            p.lit(",")?;
            p.__()?;
            let right = p.Identifier()?;
            p.__()?;
            p.lit("}")?;
            Some(JoinAlias {
                left,
                right,
                loc: p.loc(c),
            })
        })
    }

    // JoinRightInput
    //   = __ "(" __ s:Seq __ ")"
    //   / ""
    fn JoinRightInput(&mut self) -> Option<Seq> {
        choice!(
            self.seq(|p| {
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let s = p.nest(|p| p.Seq())?;
                p.__()?;
                p.lit(")")?;
                Some(s)
            }),
            self.lit("").map(|_| Vec::new())
        )
    }

    // ShapesOp
    //   = SHAPES expr:(_ e:Lval)?
    fn ShapesOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.SHAPES()?;
            let expr = p.seq(|p| {
                p.ws()?;
                p.Lval()
            });
            Some(
                ShapesOp {
                    expr,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // AssignmentOp
    //   = &(Lval __ ":=") a:Assignments
    fn AssignmentOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.and(|p| {
                p.Lval()?;
                p.__()?;
                p.lit(":=")
            })?;
            let assignments = p.Assignments()?;
            Some(
                AssignmentOp {
                    assignments,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // LoadOp
    //   = LOAD _ table:Text args:CommittishOpArgs?
    fn LoadOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.LOAD()?;
            p.ws()?;
            let table = p.Text()?;
            let args = p.CommittishOpArgs();
            Some(
                LoadOp {
                    table,
                    args: args.unwrap_or_default(),
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // OutputOp
    //   = OUTPUT _ name:Identifier
    fn OutputOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.OUTPUT()?;
            p.ws()?;
            let name = p.Identifier()?;
            Some(
                OutputOp {
                    name,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // DebugOp
    //   = DEBUG expr:(!FilterClause _ e:Expr)? filter:FilterClause?
    fn DebugOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.DEBUG()?;
            let expr = p.seq(|p| {
                p.not(|p| p.FilterClause())?;
                p.ws()?;
                p.Expr()
            });
            let filter = p.FilterClause();
            Some(
                DebugOp {
                    expr,
                    filter,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // InferOp
    //   = INFER limit:(_ e:Expr)?
    fn InferOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.INFER()?;
            let limit = p.seq(|p| {
                p.ws()?;
                p.Expr()
            });
            Some(
                InferOp {
                    limit,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // FromOp
    //   = FROM _ item:FromItem
    fn FromOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.FROM()?;
            p.ws()?;
            let item = p.FromItem()?;
            Some(
                FromOp {
                    item,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // JoinedTable
    //   = first:SQLTableExpr rest:(JoinOperation)*
    fn JoinedTable(&mut self) -> Option<SQLTableExpr> {
        self.nest(|p| {
            p.seq(|p| {
                p.chain(|p| {
                    let first = p.SQLTableExpr()?;
                    let rest = p.star(|p| {
                        let link = p.pos;
                        let join = p.JoinOperation()?;
                        p.link(link)?;
                        Some(join)
                    });
                    let mut out = first;
                    for join in rest {
                        let first = sql_table_expr_loc(&out).pos();
                        out = match join {
                            JoinOperation::Cross { right, mut loc } => {
                                loc.first = first;
                                SQLCrossJoin {
                                    left: out,
                                    right,
                                    loc,
                                }
                                .into()
                            }
                            JoinOperation::Cond {
                                style,
                                right,
                                cond,
                                mut loc,
                            } => {
                                loc.first = first;
                                SQLJoin {
                                    style,
                                    left: out,
                                    right,
                                    cond,
                                    loc,
                                }
                                .into()
                            }
                        };
                    }
                    Some(out)
                })
            })
        })
    }

    // SQLTableExpr
    //   = "(" __ table:JoinedTable __ ")"
    //   / "(" __ pipe:SQLPipe __ ")" o:OptOrdinality alias:OptAlias
    //   / f:FromItem o:OptOrdinality alias:OptAlias
    fn SQLTableExpr(&mut self) -> Option<SQLTableExpr> {
        choice!(
            self.seq(|p| {
                p.lit("(")?;
                p.__()?;
                let table = p.JoinedTable()?;
                p.__()?;
                p.lit(")")?;
                Some(table)
            }),
            self.act(|p, c| {
                p.lit("(")?;
                p.__()?;
                let pipe = p.SQLPipe()?;
                p.__()?;
                p.lit(")")?;
                let ordinality = p.OptOrdinality()?;
                let alias = p.OptAlias()?;
                Some(
                    SQLFromItem {
                        input: pipe.into(),
                        ordinality,
                        alias,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let f = p.FromItem()?;
                let ordinality = p.OptOrdinality()?;
                let alias = p.OptAlias()?;
                Some(
                    SQLFromItem {
                        input: f.into(),
                        ordinality,
                        alias,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // FromItem
    //   = source:FromSource args:CommittishOpArgs?
    fn FromItem(&mut self) -> Option<FromItem> {
        self.act(|p, c| {
            let source = p.FromSource()?;
            let args = p.CommittishOpArgs();
            Some(FromItem {
                source,
                args: args.unwrap_or_default(),
                loc: p.loc(c),
            })
        })
    }

    // FromSource
    //   = Regexp
    //   / Glob
    //   / "*" !ExprGuard
    //   / e:FString
    //   / meta:ColonName
    //   / Text
    fn FromSource(&mut self) -> Option<FromSource> {
        choice!(
            self.Regexp().map(FromSource::from),
            self.Glob().map(FromSource::from),
            self.act(|p, c| {
                p.lit("*")?;
                p.not(|p| p.ExprGuard())?;
                Some(
                    GlobExpr {
                        pattern: "*".into(),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let expr = p.FString()?;
                Some(
                    FromEval {
                        expr,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let meta = p.ColonName()?;
                Some(
                    DBMeta {
                        meta,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.Text().map(FromSource::from)
        )
    }

    // Text
    //  = s:(SimpleURL / TextChars / DoubleQuotedString / SingleQuotedString / RString)
    fn Text(&mut self) -> Option<Text> {
        self.act(|p, c| {
            let text = choice!(
                p.SimpleURL(),
                p.TextChars(),
                p.DoubleQuotedString(),
                p.SingleQuotedString(),
                p.RString()
            )?;
            Some(Text {
                text,
                loc: p.loc(c),
            })
        })
    }

    // SimpleURL =
    //   ("http" "s"? / "s3") "://"
    //   ([a-zA-Z0-9_-]+) ( "." [a-zA-Z0-9_-]+)*
    //   ("/" TextChars?)?
    fn SimpleURL(&mut self) -> Option<String> {
        fn url_char(c: char) -> bool {
            c.is_ascii_alphanumeric() || c == '_' || c == '-'
        }
        self.act(|p, c| {
            choice!(
                p.seq(|p| {
                    p.lit("http")?;
                    p.lit("s");
                    Some(())
                }),
                p.lit("s3")
            )?;
            p.lit("://")?;
            p.plus(|p| p.class(url_char))?;
            p.star(|p| {
                p.lit(".")?;
                p.plus(|p| p.class(url_char))
            });
            p.seq(|p| {
                p.lit("/")?;
                p.TextChars();
                Some(())
            });
            Some(p.text(c))
        })
    }

    // TextChars
    //   = (IdentifierRest / "." / "/")+
    fn TextChars(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.plus(|p| choice!(p.IdentifierRest(), p.lit("."), p.lit("/")))?;
            Some(p.text(c))
        })
    }

    // CommittishOpArgs
    //   = __ commit:MetaCommittish? __ args:OpArgs
    //   / __ commit:MetaCommittish
    fn CommittishOpArgs(&mut self) -> Option<Vec<OpArg>> {
        choice!(
            self.seq(|p| {
                p.__()?;
                let commit = p.MetaCommittish();
                p.__()?;
                let args = p.OpArgs()?;
                let mut out = commit.unwrap_or_default();
                out.extend(args);
                Some(out)
            }),
            self.seq(|p| {
                p.__()?;
                p.MetaCommittish()
            })
        )
    }

    // MetaCommittish
    //   = commit:Committish meta:ColonName?
    //   / meta:ColonName
    fn MetaCommittish(&mut self) -> Option<Vec<OpArg>> {
        choice!(
            self.seq(|p| {
                let commit = p.Committish()?;
                let meta = p.ColonName();
                let mut out = vec![commit];
                if let Some(meta) = meta {
                    let loc = meta.loc;
                    out.push(
                        ArgText {
                            key: "meta".into(),
                            value: meta,
                            loc,
                        }
                        .into(),
                    );
                }
                Some(out)
            }),
            self.act(|p, c| {
                let meta = p.ColonName()?;
                Some(vec![
                    ArgText {
                        key: "meta".into(),
                        value: meta,
                        loc: p.loc(c),
                    }
                    .into(),
                ])
            })
        )
    }

    // Committish
    //   = "@" text:CommitText
    fn Committish(&mut self) -> Option<OpArg> {
        self.seq(|p| {
            p.lit("@")?;
            let text = p.CommitText()?;
            let loc = text.loc;
            Some(
                ArgText {
                    key: "commit".into(),
                    value: text,
                    loc,
                }
                .into(),
            )
        })
    }

    // CommitText
    //   = Name
    //   / UUID
    fn CommitText(&mut self) -> Option<Text> {
        choice!(
            self.Name(),
            self.act(|p, c| {
                p.UUID()?;
                Some(Text {
                    text: p.text(c),
                    loc: p.loc(c),
                })
            })
        )
    }

    // UUID = [-0-9a-zA-Z]+
    fn UUID(&mut self) -> Option<()> {
        self.plus(|p| p.class(|c| c == '-' || c.is_ascii_alphanumeric()))
            .map(|_| ())
    }

    // OpArg
    //   = &ArgNameExpr key:ArgName _ e:Expr
    //   / &ArgNameFString key:ArgName _ e:FString
    //   / key:ArgName _ t:Text
    fn OpArg(&mut self) -> Option<OpArg> {
        choice!(
            self.act(|p, c| {
                p.and(|p| p.ArgNameExpr())?;
                let key = p.ArgName()?;
                p.ws()?;
                let value = p.Expr()?;
                Some(
                    ArgExpr {
                        key,
                        value,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.and(|p| p.ArgNameFString())?;
                let key = p.ArgName()?;
                p.ws()?;
                let value = p.FString()?;
                Some(
                    ArgExpr {
                        key,
                        value: value.into(),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let key = p.ArgName()?;
                p.ws()?;
                let value = p.Text()?;
                Some(
                    ArgText {
                        key,
                        value,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // OpArgs
    //   = "(" __ first:OpArg rest:(_ a:OpArg)* __ ")"
    fn OpArgs(&mut self) -> Option<Vec<OpArg>> {
        self.seq(|p| {
            p.lit("(")?;
            p.__()?;
            let first = p.OpArg()?;
            let rest = p.star(|p| {
                p.ws()?;
                p.OpArg()
            });
            p.__()?;
            p.lit(")")?;
            Some(prepend(first, rest))
        })
    }

    // ArgName = UnicodeLetter+
    fn ArgName(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.plus(|p| p.UnicodeLetter())?;
            Some(p.text(c))
        })
    }

    // ArgNameExpr
    //   = ("headers"i / "body"i) !UnicodeLetter
    fn ArgNameExpr(&mut self) -> Option<()> {
        self.seq(|p| {
            choice!(p.lit_i("headers"), p.lit_i("body"))?;
            p.not(|p| p.UnicodeLetter())
        })
    }

    // ArgNameFString
    //   = "method"i !UnicodeLetter
    fn ArgNameFString(&mut self) -> Option<()> {
        self.seq(|p| {
            p.lit_i("method")?;
            p.not(|p| p.UnicodeLetter())
        })
    }

    // ColonName
    //   = ":" n:Name
    fn ColonName(&mut self) -> Option<Text> {
        self.seq(|p| {
            p.lit(":")?;
            p.Name()
        })
    }

    // PassOp
    //   = PASS &EndOfOp
    fn PassOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.PASS()?;
            p.and(|p| p.EndOfOp())?;
            Some(PassOp { loc: p.loc(c) }.into())
        })
    }

    // MergeOp
    //   = MERGE _ exprs:OrderByList
    fn MergeOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.MERGE()?;
            p.ws()?;
            let exprs = p.OrderByList()?;
            Some(
                MergeOp {
                    exprs,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // UnnestOp
    //    = UNNEST _ a:Assignment with:(_ WITH _ w:Assignments)? body:(_ "into"i _ body:ScopeBody)?
    fn UnnestOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.UNNEST()?;
            p.ws()?;
            let a = p.Assignment()?;
            let with = p.seq(|p| {
                p.ws()?;
                p.WITH()?;
                p.ws()?;
                p.Assignments()
            });
            let body = p.seq(|p| {
                p.ws()?;
                p.lit_i("into")?;
                p.ws()?;
                p.ScopeBody()
            });
            Some(
                UnnestOp {
                    name: a.lhs,
                    expr: a.rhs,
                    with: with.unwrap_or_default(),
                    body: body.unwrap_or_default(),
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // AsArg
    //   = _ AS _ lhs:Lval
    #[allow(dead_code)] // Unused in Go's grammar too.
    fn AsArg(&mut self) -> Option<Expr> {
        self.seq(|p| {
            p.ws()?;
            p.AS()?;
            p.ws()?;
            p.Lval()
        })
    }

    // === Expressions ===

    // Lval = DerefExpr
    fn Lval(&mut self) -> Option<Expr> {
        self.nest(|p| p.DerefExpr())
    }

    // Lvals
    //   = first:Lval rest:(__ "," __ lval:Lval)*
    fn Lvals(&mut self) -> Option<Vec<Expr>> {
        self.seq(|p| {
            let first = p.Lval()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.Lval()
            });
            Some(prepend(first, rest))
        })
    }

    // Assignments
    //   = first:Assignment rest:(__ "," __ a:Assignment)*
    fn Assignments(&mut self) -> Option<Assignments> {
        self.seq(|p| {
            let first = p.Assignment()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.Assignment()
            });
            Some(prepend(first, rest))
        })
    }

    // Assignment
    //   = lhs:(lval:Lval __ ":=")? __ rhs:Expr
    fn Assignment(&mut self) -> Option<Assignment> {
        self.act(|p, c| {
            let lhs = p.seq(|p| {
                let lval = p.Lval()?;
                p.__()?;
                p.lit(":=")?;
                Some(lval)
            });
            p.__()?;
            let rhs = p.Expr()?;
            Some(Assignment {
                lhs,
                rhs,
                loc: p.loc(c),
            })
        })
    }

    // Expr = CondExpr
    pub(super) fn Expr(&mut self) -> Option<Expr> {
        self.nest(|p| p.CondExpr())
    }

    // CondExpr
    //   = cond:NoneishExpr opt:(__ "?" !"?" __ Expr __ ":" __ Expr)?
    fn CondExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            let cond = p.NoneishExpr()?;
            let opt = p.seq(|p| {
                p.__()?;
                p.lit("?")?;
                p.not(|p| p.lit("?"))?;
                p.__()?;
                let then = p.Expr()?;
                p.__()?;
                p.lit(":")?;
                p.__()?;
                let else_ = p.Expr()?;
                Some((then, else_))
            });
            Some(match opt {
                Some((then, else_)) => CondExpr {
                    cond,
                    then,
                    else_,
                    loc: p.loc(c),
                }
                .into(),
                None => cond,
            })
        })
    }

    // NoneishExpr
    //   = first:LogicalOrExpr
    //     rest:(__ "??" __ expr:LogicalOrExpr)*
    fn NoneishExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.chain(|p| {
                let first = p.LogicalOrExpr()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    p.__()?;
                    p.lit("??")?;
                    p.__()?;
                    let expr = p.LogicalOrExpr()?;
                    p.link(link)?;
                    Some(("??".to_string(), expr))
                });
                Some(p.make_binary_expr_chain(first, rest, c))
            })
        })
    }

    // LogicalOrExpr
    //   = first:LogicalAndExpr
    //     rest:(__ op:OR __ expr:LogicalAndExpr)*
    fn LogicalOrExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.chain(|p| {
                let first = p.LogicalAndExpr()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    p.__()?;
                    let op = p.OR()?;
                    p.__()?;
                    let expr = p.LogicalAndExpr()?;
                    p.link(link)?;
                    Some((op.to_string(), expr))
                });
                Some(p.make_binary_expr_chain(first, rest, c))
            })
        })
    }

    // LogicalAndExpr
    //   = first:NotExpr
    //     rest:(__ op:AND __ expr:NotExpr)*
    fn LogicalAndExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.chain(|p| {
                let first = p.NotExpr()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    p.__()?;
                    let op = p.AND()?;
                    p.__()?;
                    let expr = p.NotExpr()?;
                    p.link(link)?;
                    Some((op.to_string(), expr))
                });
                Some(p.make_binary_expr_chain(first, rest, c))
            })
        })
    }

    // NotExpr
    //   = (NOT __ / "!" __) e:NotExpr
    //   / BetweenExpr
    fn NotExpr(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                choice!(
                    p.seq(|p| {
                        p.NOT()?;
                        p.__()
                    }),
                    p.seq(|p| {
                        p.lit("!")?;
                        p.__()
                    })
                )?;
                let operand = p.nest(|p| p.NotExpr())?;
                Some(
                    UnaryExpr {
                        op: "!".into(),
                        operand,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.BetweenExpr()
        )
    }

    // BetweenExpr
    //   = expr:ComparisonExpr _ not:(NOT _)? BETWEEN _ lower:BetweenExpr _ AND _ upper:BetweenExpr
    //   / ComparisonExpr
    //
    // Both alternatives begin with ComparisonExpr, which Go parses again
    // when the first fails after it: the same match with the same failures
    // (and the same errors, which pigeon dedupes), but deeply nested
    // expressions take time exponential in their nesting.  So
    // ComparisonExpr is parsed once.
    fn BetweenExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            let expr = p.ComparisonExpr()?;
            let between = p.seq(|p| {
                p.ws()?;
                let not = p.seq(|p| {
                    p.NOT()?;
                    p.ws()
                });
                p.BETWEEN()?;
                p.ws()?;
                let lower = p.nest(|p| p.BetweenExpr())?;
                p.ws()?;
                p.AND()?;
                p.ws()?;
                let upper = p.nest(|p| p.BetweenExpr())?;
                Some((not, lower, upper))
            });
            Some(match between {
                Some((not, lower, upper)) => BetweenExpr {
                    not: not.is_some(),
                    expr,
                    lower,
                    upper,
                    loc: p.loc(c),
                }
                .into(),
                None => expr,
            })
        })
    }

    // ComparisonExpr
    //   = expr:AdditiveExpr _ IS not:(_ NOT)? _ NULL
    //   / lhs:AdditiveExpr opAndRHS:(__ Comparator __ AdditiveExpr / __ ("~") __ AdditiveExpr)?
    //
    // AdditiveExpr is parsed once, as in BetweenExpr.
    fn ComparisonExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            let lhs = p.AdditiveExpr()?;
            let is_null = p.seq(|p| {
                p.ws()?;
                p.IS()?;
                let not = p.seq(|p| {
                    p.ws()?;
                    p.NOT()
                });
                p.ws()?;
                p.NULL()?;
                Some(not)
            });
            if let Some(not) = is_null {
                return Some(
                    IsNullExpr {
                        expr: lhs,
                        not: not.is_some(),
                        loc: p.loc(c),
                    }
                    .into(),
                );
            }
            let op_and_rhs = choice!(
                p.seq(|p| {
                    p.__()?;
                    let op = p.Comparator()?;
                    p.__()?;
                    let rhs = p.AdditiveExpr()?;
                    Some((op, rhs))
                }),
                p.seq(|p| {
                    p.__()?;
                    p.lit("~")?;
                    p.__()?;
                    let rhs = p.AdditiveExpr()?;
                    Some(("~".to_string(), rhs))
                })
            );
            Some(match op_and_rhs {
                None => lhs,
                Some((op, rhs)) => BinaryExpr {
                    op,
                    lhs,
                    rhs,
                    loc: p.loc(c),
                }
                .into(),
            })
        })
    }

    // AdditiveExpr
    //   = first:MultiplicativeExpr
    //     rest:(__ op:AdditiveOperator __ expr:MultiplicativeExpr)*
    fn AdditiveExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.chain(|p| {
                let first = p.MultiplicativeExpr()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    p.__()?;
                    let op = p.AdditiveOperator()?;
                    p.__()?;
                    let expr = p.MultiplicativeExpr()?;
                    p.link(link)?;
                    Some((op, expr))
                });
                Some(p.make_binary_expr_chain(first, rest, c))
            })
        })
    }

    // AdditiveOperator = ("+" / "-")
    fn AdditiveOperator(&mut self) -> Option<String> {
        self.act(|p, c| {
            choice!(p.lit("+"), p.lit("-"))?;
            Some(p.text(c))
        })
    }

    // MultiplicativeExpr
    //   = first:ConcatExpr
    //     rest:(__ op:MultiplicativeOperator __ expr:ConcatExpr)*
    fn MultiplicativeExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.chain(|p| {
                let first = p.ConcatExpr()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    p.__()?;
                    let op = p.MultiplicativeOperator()?;
                    p.__()?;
                    let expr = p.ConcatExpr()?;
                    p.link(link)?;
                    Some((op, expr))
                });
                Some(p.make_binary_expr_chain(first, rest, c))
            })
        })
    }

    // MultiplicativeOperator = ("*" / "/" / "%")
    fn MultiplicativeOperator(&mut self) -> Option<String> {
        self.act(|p, c| {
            choice!(p.lit("*"), p.lit("/"), p.lit("%"))?;
            Some(p.text(c))
        })
    }

    // ConcatExpr
    //   = first:UnaryPlusOrMinus
    //     rest:(__ "||" __ expr:UnaryPlusOrMinus)*
    fn ConcatExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.chain(|p| {
                let first = p.UnaryPlusOrMinus()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    p.__()?;
                    p.lit("||")?;
                    p.__()?;
                    let expr = p.UnaryPlusOrMinus()?;
                    p.link(link)?;
                    Some(("||".to_string(), expr))
                });
                Some(p.make_binary_expr_chain(first, rest, c))
            })
        })
    }

    // UnaryPlusOrMinus
    //   = !Literal op:PlusOrMinusOp __ e:UnaryPlusOrMinus
    //   / ColonCast
    //
    // The !Literal is memoized: at each level of nested f-strings, it
    // parses all the levels inside, which takes time cubic in the
    // nesting (exponential in Go).
    fn UnaryPlusOrMinus(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                p.not(|p| p.memo(Rule::NotLiteral, |p| p.Literal().map(|_| ())))?;
                let op = p.PlusOrMinusOp()?;
                p.__()?;
                let operand = p.nest(|p| p.UnaryPlusOrMinus())?;
                Some(
                    UnaryExpr {
                        op,
                        operand,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.ColonCast()
        )
    }

    // PlusOrMinusOp = ("+" / "-")
    fn PlusOrMinusOp(&mut self) -> Option<String> {
        self.act(|p, c| {
            choice!(p.lit("+"), p.lit("-"))?;
            Some(p.text(c))
        })
    }

    // ColonCast
    //   = first:DerefExpr
    //     rest:(__ "::" __ expr:(TypeAsValue / IDExpr))*
    fn ColonCast(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.chain(|p| {
                let first = p.DerefExpr()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    p.__()?;
                    p.lit("::")?;
                    p.__()?;
                    let expr = choice!(p.TypeAsValue().map(Expr::from), p.IDExpr())?;
                    p.link(link)?;
                    Some(("::".to_string(), expr))
                });
                Some(p.make_binary_expr_chain(first, rest, c))
            })
        })
    }

    // IDExpr = id:Identifier
    fn IDExpr(&mut self) -> Option<Expr> {
        self.Identifier().map(|id| IDExpr { id }.into())
    }

    // DerefExpr is left-recursive, so it's pigeon's "leader": it grows a
    // seed by reparsing until the match stops getting longer, memoizing
    // its result at each offset for the rest of the parse
    // (parseRuleRecursiveLeader).
    fn DerefExpr(&mut self) -> Option<Expr> {
        if self.fatal.is_some() {
            return None;
        }
        let start = self.pos;
        if let Some(e) = self.deref_memo.get(&start) {
            if !e.ok {
                return None;
            }
            let (end, depth) = (e.end, e.depth);
            if !self.reuse(depth) {
                return None;
            }
            // As for Parser::memo, a clone shares the tree.
            let v = self.deref_memo[&start].val.clone();
            self.pos = end;
            return v;
        }
        self.deref_effects(|p| p.grow_deref())
    }

    /// Parses `DerefExpr` at the current position, growing the seed, and
    /// memoizes the result.
    fn grow_deref(&mut self) -> Option<Expr> {
        let start = self.pos;
        let saved_high = self.high;
        self.high = self.depth;
        let mut last_end = start;
        let mut last_errs = self.errs.len();
        let mut iter = 0;
        // The height of the result, as for Parser::chain: each iteration
        // after the first nests the last result a level deeper, beside what
        // the iteration parsed after it.
        let mut height = 0;
        // The memo entry holds the last result.  Rather than clone it into
        // each iteration's parse, as Go shares its pointer, the
        // left-recursive alternatives take it (deref_left and take_deref),
        // and only when they succeed, which ends the iteration.
        self.deref_memo.insert(
            start,
            DerefEntry {
                val: None,
                end: start,
                ok: false,
                depth: 0,
            },
        );
        // The height of what the last iteration, which failed, parsed.
        let tail = loop {
            self.high = self.depth;
            let v = self.deref_expr(iter);
            let end = self.pos;
            let h = self.high - self.depth;
            if v.is_none() || (end <= last_end && iter != 0) {
                self.errs.truncate(last_errs);
                break h;
            }
            height = if iter == 0 { h } else { height.max(h) + 1 };
            if self.depth + height > MAX_DEPTH {
                self.pos = last_end;
                self.stop(DEPTH_ERROR);
                return None;
            }
            last_end = end;
            last_errs = self.errs.len();
            let e = self.deref_memo.get_mut(&start).unwrap();
            e.val = v;
            e.end = end;
            e.ok = true;
            self.pos = start;
            iter += 1;
        };
        let high = self.depth + height.max(tail);
        self.high = saved_high.max(high);
        let depth = self.depth;
        let e = self.deref_memo.get_mut(&start).unwrap();
        e.depth = high - depth;
        self.pos = e.end;
        e.val.clone()
    }

    /// The left-recursive reference to `DerefExpr` that begins the first
    /// six alternatives of `DerefExpr`, which always finds the memo entry
    /// that `DerefExpr` is growing.  Returns the entry's key for
    /// [`Parser::take_deref`].
    fn deref_left(&mut self) -> Option<usize> {
        let start = self.pos;
        let e = &self.deref_memo[&start];
        e.val.as_ref()?;
        self.pos = e.end;
        Some(start)
    }

    /// Takes the value of the memo entry from [`Parser::deref_left`] for
    /// an alternative that has matched.
    fn take_deref(&mut self, key: usize) -> Expr {
        self.deref_memo.get_mut(&key).unwrap().val.take().unwrap()
    }

    // DerefExpr
    //   = expr:DerefExpr "[" __ from:AdditiveExpr __ ":" __ to:AdditiveExpr? __ "]"
    //   / expr:DerefExpr "[" __ ":" __ to:AdditiveExpr "]"
    //   / expr:DerefExpr "[" index:Expr "]"
    //   / expr:DerefExpr "." "(" __ typ:Type __ ")"
    //   / expr:DerefExpr "."  name:FuncNameExpr "("__ args:FunctionArgs __ ")"
    //   / expr:DerefExpr op:DotOp id:DerefKey
    //   / MatchExpr
    //   / CaseExpr
    //   / Function
    //   / Primary
    //
    // In the seed-growing iterations after the first (depth > 0), the
    // last four alternatives, which don't recur, are skipped: they would
    // match exactly what they matched in the first iteration, which can't
    // be longer than the last result, so Go's loop would stop just as it
    // does when they fail.  (Rerunning them records no failure or error
    // that the first iteration didn't, so skipping them changes nothing
    // but the time spent.)
    fn deref_expr(&mut self, depth: usize) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                let left = p.deref_left()?;
                p.lit("[")?;
                p.__()?;
                let from = p.nest(|p| p.AdditiveExpr())?;
                p.__()?;
                p.lit(":")?;
                p.__()?;
                let to = p.nest(|p| p.AdditiveExpr());
                p.__()?;
                p.lit("]")?;
                Some(
                    SliceExpr {
                        expr: p.take_deref(left),
                        from: Some(from),
                        to,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let left = p.deref_left()?;
                p.lit("[")?;
                p.__()?;
                p.lit(":")?;
                p.__()?;
                let to = p.nest(|p| p.AdditiveExpr())?;
                p.lit("]")?;
                Some(
                    SliceExpr {
                        expr: p.take_deref(left),
                        from: None,
                        to: Some(to),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let left = p.deref_left()?;
                p.lit("[")?;
                let index = p.Expr()?;
                p.lit("]")?;
                Some(
                    IndexExpr {
                        expr: p.take_deref(left),
                        index,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let left = p.deref_left()?;
                p.lit(".")?;
                p.lit("(")?;
                p.__()?;
                let typ = p.Type()?;
                p.__()?;
                p.lit(")")?;
                Some(
                    TypeAssertExpr {
                        expr: p.take_deref(left),
                        typ,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let left = p.deref_left()?;
                p.lit(".")?;
                let name = p.FuncNameExpr()?;
                p.lit("(")?;
                p.__()?;
                let args = p.FunctionArgs()?;
                p.__()?;
                p.lit(")")?;
                Some(
                    CallExpr {
                        func: name,
                        args: prepend(p.take_deref(left), args),
                        method: true,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let left = p.deref_left()?;
                let op = p.DotOp()?;
                let id = p.DerefKey()?;
                Some(
                    BinaryExpr {
                        op,
                        lhs: p.take_deref(left),
                        rhs: id,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            if depth == 0 { self.MatchExpr() } else { None },
            if depth == 0 { self.CaseExpr() } else { None },
            if depth == 0 { self.Function() } else { None },
            if depth == 0 { self.Primary() } else { None }
        )
    }

    // DotOp
    //   = "."
    //   / "?."
    fn DotOp(&mut self) -> Option<String> {
        choice!(
            self.lit(".").map(|_| ".".to_string()),
            self.lit("?.").map(|_| "?.".to_string())
        )
    }

    // DerefKey
    //   = id:Identifier
    //   / s:DoubleQuotedString
    //   / s:BacktickString
    fn DerefKey(&mut self) -> Option<Expr> {
        choice!(
            self.IDExpr(),
            self.act(|p, c| {
                let name = p.DoubleQuotedString()?;
                Some(
                    IDExpr {
                        id: ID {
                            name,
                            loc: p.loc(c),
                        },
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let name = p.BacktickString()?;
                Some(
                    IDExpr {
                        id: ID {
                            name,
                            loc: p.loc(c),
                        },
                    }
                    .into(),
                )
            })
        )
    }

    // Function
    //   = EXTRACT __ "(" __ part:Expr _ FROM _ e:Expr __ ")"
    //   / EXISTS __ "(" __ body:Seq __ ")"
    //   / CAST __ "(" __ e:Expr _ AS _ typ:(DateTypeHack / Type) __ ")"
    //   / SUBSTRING __ "(" __ expr:Expr from:(_ FROM _ e:Expr)? for_:(_ FOR _ e:Expr)? ")"
    //   / f:Callable __ "(" !AggArgGuard __ args:FunctionArgs __ ")" !FilterClause
    //   / AggFunc
    fn Function(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                p.EXTRACT()?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let part = p.Expr()?;
                p.ws()?;
                p.FROM()?;
                p.ws()?;
                let expr = p.Expr()?;
                p.__()?;
                p.lit(")")?;
                Some(
                    ExtractExpr {
                        part,
                        expr,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.EXISTS()?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let body = p.nest(|p| p.Seq())?;
                p.__()?;
                p.lit(")")?;
                Some(
                    ExistsExpr {
                        body,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.CAST()?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let expr = p.Expr()?;
                p.ws()?;
                p.AS()?;
                p.ws()?;
                let typ = choice!(p.DateTypeHack(), p.Type())?;
                p.__()?;
                p.lit(")")?;
                Some(
                    CastExpr {
                        expr,
                        typ,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.SUBSTRING()?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let expr = p.Expr()?;
                let from = p.seq(|p| {
                    p.ws()?;
                    p.FROM()?;
                    p.ws()?;
                    p.Expr()
                });
                let for_ = p.seq(|p| {
                    p.ws()?;
                    p.FOR()?;
                    p.ws()?;
                    p.Expr()
                });
                p.lit(")")?;
                Some(
                    SubstringExpr {
                        expr,
                        from,
                        for_,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let f = p.Callable()?;
                p.__()?;
                p.lit("(")?;
                p.not(|p| p.AggArgGuard())?;
                p.__()?;
                let args = p.FunctionArgs()?;
                p.__()?;
                p.lit(")")?;
                p.not(|p| p.FilterClause())?;
                Some(
                    CallExpr {
                        func: f,
                        args,
                        method: false,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.AggFunc()
        )
    }

    // AggArgGuard = __ (ALL / DISTINCT) _ Expr
    fn AggArgGuard(&mut self) -> Option<()> {
        self.seq(|p| {
            p.__()?;
            choice!(p.ALL(), p.DISTINCT())?;
            p.ws()?;
            p.Expr().map(|_| ())
        })
    }

    // Callable = LambdaExpr / FuncNameExpr
    fn Callable(&mut self) -> Option<Expr> {
        choice!(self.LambdaExpr().map(Expr::from), self.FuncNameExpr())
    }

    // FuncNameExpr
    //   = id:FuncIdentifier
    fn FuncNameExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            let name = p.FuncIdentifier()?;
            Some(
                FuncNameExpr {
                    package: String::new(),
                    name,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // FuncIdentifier = IdentifierName / BacktickString
    fn FuncIdentifier(&mut self) -> Option<String> {
        choice!(self.IdentifierName(), self.BacktickString())
    }

    // FuncValue
    //   = "&" package:IdentifierName "." id:IdentifierName
    //   / "&" id:IdentifierName
    //   / LambdaExpr
    fn FuncValue(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                p.lit("&")?;
                let mut name = p.IdentifierName()?;
                // The first two alternatives, folded into one.
                let member = p.seq(|p| {
                    p.lit(".")?;
                    p.IdentifierName()
                });
                let package = match member {
                    Some(m) => std::mem::replace(&mut name, m),
                    None => String::new(),
                };
                Some(
                    FuncNameExpr {
                        package,
                        name,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.LambdaExpr().map(Expr::from)
        )
    }

    // DateTypeHack
    //   = "date"i
    fn DateTypeHack(&mut self) -> Option<Type> {
        self.act(|p, c| {
            p.lit_i("date")?;
            Some(DateTypeHack { loc: p.loc(c) }.into())
        })
    }

    // FunctionArgs
    //   = FuncOrExprs
    //   / __
    fn FunctionArgs(&mut self) -> Option<Vec<Expr>> {
        choice!(self.FuncOrExprs(), self.__().map(|_| Vec::new()))
    }

    // Exprs
    //   = first:Expr rest:(__ "," __ e:Expr)*
    fn Exprs(&mut self) -> Option<Vec<Expr>> {
        self.seq(|p| {
            let first = p.Expr()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.Expr()
            });
            Some(prepend(first, rest))
        })
    }

    // Primary
    //   = Record
    //   / Array
    //   / Set
    //   / Map
    //   / SQLTimeExpr
    //   / Literal
    //   / Tuple
    //   / "(" __ expr:Expr __ ")"
    //   / m:(MATERIALIZED __)? "(" __ expr:SubqueryExpr __ ")"
    //   / m:(MATERIALIZED __)? "[" __ !(Expr __ "]") expr:SubqueryExpr __ "]"
    //   / id:Identifier
    fn Primary(&mut self) -> Option<Expr> {
        choice!(
            self.Record().map(Expr::from),
            self.Array(),
            self.Set(),
            self.Map(),
            self.SQLTimeExpr(),
            self.Literal(),
            // Tuple and the next alternative, '"(" __ expr:Expr __ ")"'.
            self.Tuple(),
            self.seq(|p| {
                let m = p.seq(|p| {
                    p.MATERIALIZED()?;
                    p.__()
                });
                p.lit("(")?;
                p.__()?;
                let mut expr = p.SubqueryExpr()?;
                p.__()?;
                p.lit(")")?;
                expr.materialized = m.is_some();
                Some(expr.into())
            }),
            self.seq(|p| {
                let m = p.seq(|p| {
                    p.MATERIALIZED()?;
                    p.__()
                });
                p.lit("[")?;
                p.__()?;
                p.not(|p| {
                    p.Expr()?;
                    p.__()?;
                    p.lit("]")
                })?;
                let mut expr = p.SubqueryExpr()?;
                p.__()?;
                p.lit("]")?;
                expr.array = true;
                expr.materialized = m.is_some();
                Some(expr.into())
            }),
            self.IDExpr()
        )
    }

    // MatchExpr
    //   = MATCH _ match:Assignment with:(_ WITH _ a:Assignments)? cases:MatchCase+ else_:(_ ELSE _ Expr)? (_ END)?
    fn MatchExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.MATCH()?;
            p.ws()?;
            let a = p.Assignment()?;
            let with = p.seq(|p| {
                p.ws()?;
                p.WITH()?;
                p.ws()?;
                p.Assignments()
            });
            let cases = p.plus(|p| p.MatchCase())?;
            let else_ = p.seq(|p| {
                p.ws()?;
                p.ELSE()?;
                p.ws()?;
                p.Expr()
            });
            p.seq(|p| {
                p.ws()?;
                p.END()
            });
            Some(
                MatchExpr {
                    name: a.lhs,
                    expr: a.rhs,
                    with: with.unwrap_or_default(),
                    cases,
                    else_,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // MatchCase
    //   = _ WHEN _ typ:Type (_ THEN)? _ expr:Expr
    fn MatchCase(&mut self) -> Option<MatchCase> {
        self.act(|p, c| {
            p.ws()?;
            p.WHEN()?;
            p.ws()?;
            let typ = p.Type()?;
            p.seq(|p| {
                p.ws()?;
                p.THEN()
            });
            p.ws()?;
            let expr = p.Expr()?;
            Some(MatchCase {
                typ,
                expr,
                loc: p.loc(c),
            })
        })
    }

    // CaseExpr
    //   = CASE whens:When+ else_:(_ ELSE _ Expr)? _ END (_ CASE)?
    //   / CASE _ expr:Expr whens:When+ else_:(_ ELSE _ Expr)? _ END (_ CASE)?
    fn CaseExpr(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                p.CASE()?;
                let whens = p.plus(|p| p.When())?;
                let else_ = p.seq(|p| {
                    p.ws()?;
                    p.ELSE()?;
                    p.ws()?;
                    p.Expr()
                });
                p.ws()?;
                p.END()?;
                p.seq(|p| {
                    p.ws()?;
                    p.CASE()
                });
                Some(
                    CaseExpr {
                        expr: None,
                        whens,
                        else_,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.CASE()?;
                p.ws()?;
                let expr = p.Expr()?;
                let whens = p.plus(|p| p.When())?;
                let else_ = p.seq(|p| {
                    p.ws()?;
                    p.ELSE()?;
                    p.ws()?;
                    p.Expr()
                });
                p.ws()?;
                p.END()?;
                p.seq(|p| {
                    p.ws()?;
                    p.CASE()
                });
                Some(
                    CaseExpr {
                        expr: Some(expr),
                        whens,
                        else_,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // When
    //   = _ WHEN _ cond:Expr _ THEN _ then:Expr
    fn When(&mut self) -> Option<When> {
        self.act(|p, c| {
            p.ws()?;
            p.WHEN()?;
            p.ws()?;
            let cond = p.Expr()?;
            p.ws()?;
            p.THEN()?;
            p.ws()?;
            let then = p.Expr()?;
            Some(When {
                cond,
                then,
                loc: p.loc(c),
            })
        })
    }

    // SubqueryExpr
    //   = body:Query
    fn SubqueryExpr(&mut self) -> Option<SubqueryExpr> {
        self.act(|p, c| {
            let body = p.Query()?;
            Some(SubqueryExpr {
                materialized: false,
                body,
                array: false,
                loc: p.loc(c),
            })
        })
    }

    // Record
    //   = "{" __ elems:RecordElems __ "}"
    fn Record(&mut self) -> Option<RecordExpr> {
        self.act(|p, c| {
            p.lit("{")?;
            p.__()?;
            let elems = p.RecordElems()?;
            p.__()?;
            p.lit("}")?;
            Some(RecordExpr {
                elems,
                loc: p.loc(c),
            })
        })
    }

    // RecordElems
    //   = first:RecordElem rest:RecordElemTail*
    //   / __
    fn RecordElems(&mut self) -> Option<Vec<RecordElem>> {
        choice!(
            self.seq(|p| {
                let first = p.RecordElem()?;
                let rest = p.star(|p| p.RecordElemTail());
                Some(prepend(first, rest))
            }),
            self.__().map(|_| Vec::new())
        )
    }

    // RecordElemTail = __ "," __ elem:RecordElem
    fn RecordElemTail(&mut self) -> Option<RecordElem> {
        self.seq(|p| {
            p.__()?;
            p.lit(",")?;
            p.__()?;
            p.RecordElem()
        })
    }

    // RecordElem = SpreadElem / FieldElem / ExprElem
    fn RecordElem(&mut self) -> Option<RecordElem> {
        choice!(
            self.SpreadElem().map(RecordElem::from),
            self.FieldElem(),
            self.ExprElem().map(RecordElem::from)
        )
    }

    // SpreadElem
    //   = "..." __ expr:Expr
    fn SpreadElem(&mut self) -> Option<SpreadElem> {
        self.act(|p, c| {
            p.lit("...")?;
            p.__()?;
            let expr = p.Expr()?;
            Some(SpreadElem {
                expr,
                loc: p.loc(c),
            })
        })
    }

    // FieldElem
    //   = name:Name __ opt:OptToken __ ":" __ value:Expr
    fn FieldElem(&mut self) -> Option<RecordElem> {
        self.act(|p, c| {
            let name = p.Name()?;
            p.__()?;
            let opt = p.OptToken()?;
            p.__()?;
            p.lit(":")?;
            p.__()?;
            let value = p.Expr()?;
            Some(
                FieldElem {
                    name,
                    value,
                    opt,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // ExprElem
    //   = opt:OptToken __ expr:Expr
    fn ExprElem(&mut self) -> Option<ExprElem> {
        self.act(|p, c| {
            let opt = p.OptToken()?;
            p.__()?;
            let expr = p.Expr()?;
            Some(ExprElem {
                expr,
                opt,
                loc: p.loc(c),
            })
        })
    }

    // Array
    //   = "[" __ elems:ArrayElems __ "]"
    fn Array(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.lit("[")?;
            p.__()?;
            let elems = p.ArrayElems()?;
            p.__()?;
            p.lit("]")?;
            Some(
                ArrayExpr {
                    elems,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // Set
    //   = "set[" __ elems:ArrayElems __ "]"
    fn Set(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.lit("set[")?;
            p.__()?;
            let elems = p.ArrayElems()?;
            p.__()?;
            p.lit("]")?;
            Some(
                SetExpr {
                    elems,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // ArrayElems
    //   = first:ArrayElem rest:(__ "," __ e:ArrayElem)*
    //   / __
    fn ArrayElems(&mut self) -> Option<Vec<ArrayElem>> {
        choice!(
            self.seq(|p| {
                let first = p.ArrayElem()?;
                let rest = p.star(|p| {
                    p.__()?;
                    p.lit(",")?;
                    p.__()?;
                    p.ArrayElem()
                });
                Some(prepend(first, rest))
            }),
            self.__().map(|_| Vec::new())
        )
    }

    // ArrayElem = SpreadElem / ExprElem
    fn ArrayElem(&mut self) -> Option<ArrayElem> {
        choice!(
            self.SpreadElem().map(ArrayElem::from),
            self.ExprElem().map(ArrayElem::from)
        )
    }

    // Map
    //   = "map{" __ exprs:Entries __ "}"
    fn Map(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.lit("map{")?;
            p.__()?;
            let entries = p.Entries()?;
            p.__()?;
            p.lit("}")?;
            Some(
                MapExpr {
                    entries,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // Entries
    //   = first:Entry rest:EntryTail*
    //   / __
    fn Entries(&mut self) -> Option<Vec<MapEntry>> {
        choice!(
            self.seq(|p| {
                let first = p.Entry()?;
                let rest = p.star(|p| p.EntryTail());
                Some(prepend(first, rest))
            }),
            self.__().map(|_| Vec::new())
        )
    }

    // EntryTail = __ "," __ e:Entry
    fn EntryTail(&mut self) -> Option<MapEntry> {
        self.seq(|p| {
            p.__()?;
            p.lit(",")?;
            p.__()?;
            p.Entry()
        })
    }

    // Entry
    //   = key:Expr __ ":" __ value:Expr
    fn Entry(&mut self) -> Option<MapEntry> {
        self.act(|p, c| {
            let key = p.Expr()?;
            p.__()?;
            p.lit(":")?;
            p.__()?;
            let value = p.Expr()?;
            Some(MapEntry {
                key,
                value,
                loc: p.loc(c),
            })
        })
    }

    // Tuple
    //   = "(" __ first:Expr rest:(__ "," __ e:Expr)+ __ ")"
    //
    // This also parses the alternative of Primary that follows Tuple,
    //   / "(" __ expr:Expr __ ")"
    // which begins as Tuple does.  Go parses the Expr again when Tuple
    // fails (the same match with the same failures), which takes time
    // quadratic in the nesting of parentheses.  So it's parsed once.
    fn Tuple(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.lit("(")?;
            p.__()?;
            let first = p.Expr()?;
            let rest = p.seq(|p| {
                let rest = p.plus(|p| {
                    p.__()?;
                    p.lit(",")?;
                    p.__()?;
                    p.Expr()
                })?;
                p.__()?;
                p.lit(")")?;
                Some(rest)
            });
            if let Some(rest) = rest {
                return Some(
                    TupleExpr {
                        elems: prepend(first, rest),
                        loc: p.loc(c),
                    }
                    .into(),
                );
            }
            p.__()?;
            p.lit(")")?;
            Some(first)
        })
    }

    // SQLTimeExpr
    //   = typ:(DATE / TIMESTAMP) _ s:StringLiteral
    fn SQLTimeExpr(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            let typ = choice!(p.DATE(), p.TIMESTAMP())?;
            p.ws()?;
            let s = p.StringLiteral()?;
            let value = match &s {
                Expr::Primitive(x) => (**x).clone(),
                _ => {
                    p.go_panic(c, "SQLTimeExpr value is not *ast.Primitive");
                    Primitive {
                        typ: String::new(),
                        text: String::new(),
                        loc: Loc::default(),
                    }
                }
            };
            Some(
                SQLTimeExpr {
                    typ: typ.to_string(),
                    value,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // === Literals ===

    // Literal
    //   = TypeLiteral
    //   / StringLiteral
    //   / FString
    //   / UUIDLiteral
    //   / SubnetLiteral
    //   / AddressLiteral
    //   / BytesLiteral
    //   / Duration
    //   / Time
    //   / FloatLiteral
    //   / IntegerLiteral
    //   / BooleanLiteral
    //   / NullLiteral
    //   / NoneLiteral
    //   / MissingLiteral
    fn Literal(&mut self) -> Option<Expr> {
        choice!(
            self.TypeLiteral().map(Expr::from),
            self.StringLiteral(),
            self.FString().map(Expr::from),
            self.UUIDLiteral().map(Expr::from),
            self.SubnetLiteral().map(Expr::from),
            self.AddressLiteral().map(Expr::from),
            self.BytesLiteral().map(Expr::from),
            self.Duration().map(Expr::from),
            self.Time().map(Expr::from),
            self.FloatLiteral().map(Expr::from),
            self.IntegerLiteral().map(Expr::from),
            self.BooleanLiteral().map(Expr::from),
            self.NullLiteral().map(Expr::from),
            self.NoneLiteral().map(Expr::from),
            self.MissingLiteral().map(Expr::from)
        )
    }

    // SubnetLiteral
    //   = v:IP6Net !IdentifierRest
    //   / v:IP4Net
    fn SubnetLiteral(&mut self) -> Option<Primitive> {
        choice!(
            self.act(|p, c| {
                let v = p.IP6Net()?;
                p.not(|p| p.IdentifierRest())?;
                Some(p.new_primitive(c, "net", v))
            }),
            self.act(|p, c| {
                let v = p.IP4Net()?;
                Some(p.new_primitive(c, "net", v))
            })
        )
    }

    // AddressLiteral
    //   = v:IP6 !(IdentifierRest / TypeLiteral)
    //   / v:IP
    fn AddressLiteral(&mut self) -> Option<Primitive> {
        choice!(
            self.act(|p, c| {
                let v = p.IP6()?;
                p.not(|p| choice!(p.IdentifierRest(), p.TypeLiteral().map(|_| ())))?;
                Some(p.new_primitive(c, "ip", v))
            }),
            self.act(|p, c| {
                let v = p.IP()?;
                Some(p.new_primitive(c, "ip", v))
            })
        )
    }

    // FloatLiteral
    //   = v:FloatString
    fn FloatLiteral(&mut self) -> Option<Primitive> {
        self.act(|p, c| {
            let v = p.FloatString()?;
            Some(p.new_primitive(c, "float64", v))
        })
    }

    // IntegerLiteral
    //   = v:IntString
    fn IntegerLiteral(&mut self) -> Option<Primitive> {
        self.act(|p, c| {
            let v = p.IntString()?;
            Some(p.new_primitive(c, "int64", v))
        })
    }

    // BooleanLiteral
    //   = TRUE
    //   / FALSE
    fn BooleanLiteral(&mut self) -> Option<Primitive> {
        choice!(
            self.act(|p, c| {
                p.TRUE()?;
                Some(p.new_primitive(c, "bool", "true"))
            }),
            self.act(|p, c| {
                p.FALSE()?;
                Some(p.new_primitive(c, "bool", "false"))
            })
        )
    }

    // NullLiteral
    //   = NULL
    fn NullLiteral(&mut self) -> Option<Primitive> {
        self.act(|p, c| {
            p.NULL()?;
            Some(p.new_primitive(c, "null", ""))
        })
    }

    // NoneLiteral
    //   = NONE
    fn NoneLiteral(&mut self) -> Option<Primitive> {
        self.act(|p, c| {
            p.NONE()?;
            Some(p.new_primitive(c, "none", ""))
        })
    }

    // MissingLiteral
    //   = MISSING
    fn MissingLiteral(&mut self) -> Option<Primitive> {
        self.act(|p, c| {
            p.MISSING()?;
            Some(p.new_primitive(c, "missing", ""))
        })
    }

    // UUIDLiteral
    //   = H4 H4 "-" H4 "-" H4 "-" H4 "-" H4 H4 H4 !IdentifierRest
    fn UUIDLiteral(&mut self) -> Option<Primitive> {
        self.act(|p, c| {
            p.H4()?;
            p.H4()?;
            p.lit("-")?;
            p.H4()?;
            p.lit("-")?;
            p.H4()?;
            p.lit("-")?;
            p.H4()?;
            p.lit("-")?;
            p.H4()?;
            p.H4()?;
            p.H4()?;
            p.not(|p| p.IdentifierRest())?;
            Some(p.new_primitive(c, "uuid", p.text(c)))
        })
    }

    // H4 = HexDigit HexDigit HexDigit HexDigit
    fn H4(&mut self) -> Option<()> {
        self.seq(|p| {
            p.HexDigit()?;
            p.HexDigit()?;
            p.HexDigit()?;
            p.HexDigit()?;
            Some(())
        })
    }

    // BytesLiteral
    //   = "0x" HexDigit*
    fn BytesLiteral(&mut self) -> Option<Primitive> {
        self.act(|p, c| {
            p.lit("0x")?;
            p.star(|p| p.HexDigit());
            Some(p.new_primitive(c, "bytes", p.text(c)))
        })
    }

    // TypeLiteral
    //   = "<" typ:Type ">"
    fn TypeLiteral(&mut self) -> Option<TypeValue> {
        self.act(|p, c| {
            p.lit("<")?;
            let value = p.Type()?;
            p.lit(">")?;
            Some(TypeValue {
                value,
                loc: p.loc(c),
            })
        })
    }

    // TypeAsValue
    //   = t:ComponentType
    fn TypeAsValue(&mut self) -> Option<TypeValue> {
        self.act(|p, c| {
            let value = p.ComponentType()?;
            Some(TypeValue {
                value,
                loc: p.loc(c),
            })
        })
    }

    // Type
    //   = TypeUnion
    //   / ComponentType
    //
    // TypeUnion (types:TypeList) and TypeList (first:ComponentType
    // rest:TypeListTail+) are folded in here.  Both alternatives begin
    // with ComponentType, which Go parses again when TypeListTail+ fails:
    // the same match with the same failures, but nested types take time
    // exponential in their nesting.  So ComponentType is parsed once.
    fn Type(&mut self) -> Option<Type> {
        self.act(|p, c| {
            let first = p.ComponentType()?;
            Some(match p.plus(|p| p.TypeListTail()) {
                Some(rest) => TypeUnion {
                    types: prepend(first, rest),
                    loc: p.loc(c),
                }
                .into(),
                None => first,
            })
        })
    }

    // ComponentType
    //   = package:IdentifierName "." name:IdentifierName
    //   / EasyType
    //   / name:Name
    //
    // The first comes before EasyType so that a package named like a
    // primitive type (e.g., time) can qualify its type names.
    fn ComponentType(&mut self) -> Option<Type> {
        self.nest(|p| {
            choice!(
                p.act(|p, c| {
                    let package = p.IdentifierName()?;
                    p.lit(".")?;
                    let name = p.IdentifierName()?;
                    Some(
                        TypeRef {
                            name: format!("{package}.{name}"),
                            loc: p.loc(c),
                        }
                        .into(),
                    )
                }),
                p.EasyType(),
                p.act(|p, c| {
                    let name = p.Name()?;
                    Some(
                        TypeRef {
                            name: name.text,
                            loc: p.loc(c),
                        }
                        .into(),
                    )
                })
            )
        })
    }

    // EasyType
    //   = "(" __ typ:Type __ ")"
    //   / PrecisionType
    //   / DecimalType
    //   / name:PrimitiveType !IdentifierRest
    //   / ERROR __ "(" __ t:Type __ ")"
    //   / ENUM __ "(" __ names:Names __ ")"
    //   / ANY
    //   / SUPER __ "(" __ t:Type __ ")"
    //   / OPTION __ "(" __ t:Type __ ")"
    //   / "ref" __ "(" __ table:UUIDLiteral __ "," __ t:Type __ ")"
    //   / "{" __ fields:TypeFieldList __ "}"
    //   / "[" __ typ:Type __ "]"
    //   / "set[" __ typ:Type __ "]"
    //   / "map{" __ keyType:Type __ ":" __ valType:Type __ "}"
    fn EasyType(&mut self) -> Option<Type> {
        choice!(
            self.seq(|p| {
                p.lit("(")?;
                p.__()?;
                let typ = p.Type()?;
                p.__()?;
                p.lit(")")?;
                Some(typ)
            }),
            self.PrecisionType(),
            self.DecimalType(),
            self.seq(|p| {
                let name = p.PrimitiveType()?;
                p.not(|p| p.IdentifierRest())?;
                Some(name)
            }),
            self.act(|p, c| {
                p.ERROR()?;
                let typ = p.paren_type()?;
                Some(TypeError { typ, loc: p.loc(c) }.into())
            }),
            self.act(|p, c| {
                p.ENUM()?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let symbols = p.Names()?;
                p.__()?;
                p.lit(")")?;
                Some(
                    TypeEnum {
                        symbols,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.ANY()?;
                Some(
                    TypePrimitive {
                        name: "any".into(),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.SUPER()?;
                let typ = p.paren_type()?;
                Some(TypeSuper { typ, loc: p.loc(c) }.into())
            }),
            self.act(|p, c| {
                p.OPTION()?;
                let typ = p.paren_type()?;
                Some(TypeOption { typ, loc: p.loc(c) }.into())
            }),
            self.act(|p, c| {
                p.lit("ref")?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let table = p.UUIDLiteral()?;
                p.__()?;
                p.lit(",")?;
                p.__()?;
                let typ = p.Type()?;
                p.__()?;
                p.lit(")")?;
                Some(
                    TypeTableRef {
                        table: table.text,
                        typ,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.lit("{")?;
                p.__()?;
                let fields = p.TypeFieldList()?;
                p.__()?;
                p.lit("}")?;
                Some(
                    TypeRecord {
                        fields,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.lit("[")?;
                p.__()?;
                let typ = p.Type()?;
                p.__()?;
                p.lit("]")?;
                Some(TypeArray { typ, loc: p.loc(c) }.into())
            }),
            self.act(|p, c| {
                p.lit("set[")?;
                p.__()?;
                let typ = p.Type()?;
                p.__()?;
                p.lit("]")?;
                Some(TypeSet { typ, loc: p.loc(c) }.into())
            }),
            self.act(|p, c| {
                p.lit("map{")?;
                p.__()?;
                let key_type = p.Type()?;
                p.__()?;
                p.lit(":")?;
                p.__()?;
                let val_type = p.Type()?;
                p.__()?;
                p.lit("}")?;
                Some(
                    TypeMap {
                        key_type,
                        val_type,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    /// `__ "(" __ t:Type __ ")"`, which several of `EasyType`'s
    /// alternatives share.
    fn paren_type(&mut self) -> Option<Type> {
        self.seq(|p| {
            p.__()?;
            p.lit("(")?;
            p.__()?;
            let t = p.Type()?;
            p.__()?;
            p.lit(")")?;
            Some(t)
        })
    }

    // TypeListTail = __ "|" __ typ:ComponentType
    fn TypeListTail(&mut self) -> Option<Type> {
        self.seq(|p| {
            p.__()?;
            p.lit("|")?;
            p.__()?;
            p.ComponentType()
        })
    }

    // StringLiteral
    //   = s:DoubleQuotedString
    //   / s:SingleQuotedString
    //   / s:RString
    fn StringLiteral(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                let text = p.DoubleQuotedString()?;
                Some(
                    DoubleQuoteExpr {
                        text,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                let s = p.SingleQuotedString()?;
                Some(p.new_primitive(c, "string", s).into())
            }),
            self.act(|p, c| {
                let s = p.RString()?;
                Some(p.new_primitive(c, "string", s).into())
            })
        )
    }

    // FString
    //   = "f\"" v:FStringDoubleQuotedElem* '"'
    //   / "f'" v:FStringSingleQuotedElem* "'"
    fn FString(&mut self) -> Option<FStringExpr> {
        choice!(
            self.act(|p, c| {
                p.lit("f\"")?;
                let elems = p.star(|p| p.FStringDoubleQuotedElem());
                p.lit("\"")?;
                Some(FStringExpr {
                    elems,
                    loc: p.loc(c),
                })
            }),
            self.act(|p, c| {
                p.lit("f'")?;
                let elems = p.star(|p| p.FStringSingleQuotedElem());
                p.lit("'")?;
                Some(FStringExpr {
                    elems,
                    loc: p.loc(c),
                })
            })
        )
    }

    // FStringDoubleQuotedElem
    //   = FStringExprElem
    //   / v:FStringDoubleQuotedChar+
    fn FStringDoubleQuotedElem(&mut self) -> Option<FStringElem> {
        choice!(
            self.FStringExprElem(),
            self.act(|p, c| {
                let v = p.plus(|p| p.FStringDoubleQuotedChar())?;
                Some(
                    FStringTextElem {
                        text: join_chars(v),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // FStringDoubleQuotedChar
    //   = "\\" v:"{"
    //   / !("{") v:DoubleQuotedChar
    fn FStringDoubleQuotedChar(&mut self) -> Option<Chunk> {
        choice!(
            self.seq(|p| {
                p.lit("\\")?;
                p.lit("{")?;
                Some(("{".to_string(), true))
            }),
            self.seq(|p| {
                p.not(|p| p.lit("{"))?;
                p.DoubleQuotedChar()
            })
        )
    }

    // FStringSingleQuotedElem
    //   = FStringExprElem
    //   / v:FStringSingleQuotedChar+
    fn FStringSingleQuotedElem(&mut self) -> Option<FStringElem> {
        choice!(
            self.FStringExprElem(),
            self.act(|p, c| {
                let v = p.plus(|p| p.FStringSingleQuotedChar())?;
                Some(
                    FStringTextElem {
                        text: join_chars(v),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // FStringSingleQuotedChar
    //   = "\\" v:"{"
    //   / !("{") v:SingleQuotedChar
    fn FStringSingleQuotedChar(&mut self) -> Option<Chunk> {
        choice!(
            self.seq(|p| {
                p.lit("\\")?;
                p.lit("{")?;
                Some(("{".to_string(), true))
            }),
            self.seq(|p| {
                p.not(|p| p.lit("{"))?;
                p.SingleQuotedChar()
            })
        )
    }

    // FStringExprElem
    //   = "{" __ e:Expr __ "}"
    fn FStringExprElem(&mut self) -> Option<FStringElem> {
        self.act(|p, c| {
            p.lit("{")?;
            p.__()?;
            let expr = p.Expr()?;
            p.__()?;
            p.lit("}")?;
            Some(
                FStringExprElem {
                    expr,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // PrecisionType
    //   = name:("timestamp_ntz" / "timestamp" / "time") __ "(" __ p:([0-9]+) __ ")"
    fn PrecisionType(&mut self) -> Option<Type> {
        self.act(|p, c| {
            let name = choice!(
                p.lit("timestamp_ntz").map(|_| "timestamp_ntz"),
                p.lit("timestamp").map(|_| "timestamp"),
                p.lit("time").map(|_| "time")
            )?;
            p.__()?;
            p.lit("(")?;
            p.__()?;
            let prec = p.act(|p, c| {
                p.plus(|p| p.class(|ch| ch.is_ascii_digit()))?;
                Some(p.text(c))
            })?;
            p.__()?;
            p.lit(")")?;
            let mut name = name.to_string();
            if prec != "9" {
                name += &format!("({prec})");
            }
            Some(
                TypePrimitive {
                    name,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // DecimalType
    //   = ("decimal"i / "numeric"i) __ "(" __ p:Digits __ s:("," __ s:Digits)? __ ")"
    fn DecimalType(&mut self) -> Option<Type> {
        self.act(|p, c| {
            choice!(p.lit_i("decimal"), p.lit_i("numeric"))?;
            p.__()?;
            p.lit("(")?;
            p.__()?;
            let precision = p.Digits()?;
            p.__()?;
            let scale = p.seq(|p| {
                p.lit(",")?;
                p.__()?;
                p.Digits()
            });
            p.__()?;
            p.lit(")")?;
            Some(
                TypeDecimal {
                    precision,
                    scale: scale.unwrap_or(0),
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // Digits = [0-9]+
    fn Digits(&mut self) -> Option<i64> {
        self.act(|p, c| {
            p.plus(|p| p.class(|ch| ch.is_ascii_digit()))?;
            // Go's strconv.Atoi, whose error becomes a parse error.
            let text = p.text(c);
            match text.parse::<i64>() {
                Ok(n) => Some(n),
                Err(_) => {
                    p.add_err_at(
                        c,
                        format!("strconv.Atoi: parsing {text:?}: value out of range"),
                    );
                    Some(if text.is_empty() { 0 } else { i64::MAX })
                }
            }
        })
    }

    // PrimitiveType
    //   = name:PostgreSQLPrimitiveType
    //   / (   "uint8" / "uint16" / "uint32" / "uint64"
    //       / "int8" / "int16" / "int32" / "int64"
    //       / "float16" / "float32" / "float64"
    //       / "bool" / "string"
    //       / "uint128" / "int128"
    //       / "duration"
    //       / "timestamp_ntz" / "timestamp" / "time" / "date" / "interval"
    //       / "uuid" / "geometry" / "geography"
    //       / "bytes"
    //       / "ip" / "net"
    //       / "type" / "null" / "missing" / "none" / "all" )
    fn PrimitiveType(&mut self) -> Option<Type> {
        const NAMES: &[&str] = &[
            "uint8",
            "uint16",
            "uint32",
            "uint64",
            "int8",
            "int16",
            "int32",
            "int64",
            "float16",
            "float32",
            "float64",
            "bool",
            "string",
            "uint128",
            "int128",
            "duration",
            "timestamp_ntz",
            "timestamp",
            "time",
            "date",
            "interval",
            "uuid",
            "geometry",
            "geography",
            "bytes",
            "ip",
            "net",
            "type",
            "null",
            "missing",
            "none",
            "all",
        ];
        choice!(
            self.act(|p, c| {
                let name = p.PostgreSQLPrimitiveType()?;
                Some(
                    TypePrimitive {
                        name: name.to_string(),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.first_lit(NAMES)?;
                Some(
                    TypePrimitive {
                        name: p.text(c),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    /// The ordered choice of the literals in `lits`.
    fn first_lit(&mut self, lits: &[&str]) -> Option<()> {
        for lit in lits {
            if self.lit(lit).is_some() {
                return Some(());
            }
        }
        None
    }

    // https://www.postgresql.org/docs/current/datatype.html#DATATYPE-TABLE
    // PostgreSQLPrimitiveType
    //   = "timestamp with time zone"i    { return "timestamp", nil }
    //   / "timestamp without time zone"i { return "timestamp_ntz", nil }
    //   / "timestamptz"i                 { return "timestamp", nil }
    //   / "timestamp"i !IdentifierRest   { return "timestamp", nil }
    //   / "bigint"i            { return "int64", nil }
    //   / "boolean"i           { return "bool", nil }
    //   / "bytea"i             { return "bytes", nil }
    //   / "char"i !"a"i        { return "string", nil }
    //   / "character varying"i { return "string", nil }
    //   / "character"i         { return "string", nil }
    //   / "cidr"i              { return "net", nil }
    //   / "double precision"i  { return "float64", nil }
    //   / "float"i ![136]      { return "float64", nil }
    //   / "inet"i              { return "ip", nil }
    //   / "int"i ![1368e]i     { return "int32", nil }
    //   / "integer"i           { return "int32", nil }
    //   / "real"i              { return "float32", nil }
    //   / "smallint"i          { return "int16", nil }
    //   / "text"i              { return "string", nil }
    //   / "varchar"i           { return "string", nil }
    fn PostgreSQLPrimitiveType(&mut self) -> Option<&'static str> {
        fn simple(p: &mut Parser, lit: &str, name: &'static str) -> Option<&'static str> {
            p.lit_i(lit).map(|_| name)
        }
        choice!(
            simple(self, "timestamp with time zone", "timestamp"),
            simple(self, "timestamp without time zone", "timestamp_ntz"),
            simple(self, "timestamptz", "timestamp"),
            self.seq(|p| {
                p.lit_i("timestamp")?;
                p.not(|p| p.IdentifierRest())?;
                Some("timestamp")
            }),
            simple(self, "bigint", "int64"),
            simple(self, "boolean", "bool"),
            simple(self, "bytea", "bytes"),
            self.seq(|p| {
                p.lit_i("char")?;
                p.not(|p| p.lit_i("a"))?;
                Some("string")
            }),
            simple(self, "character varying", "string"),
            simple(self, "character", "string"),
            simple(self, "cidr", "net"),
            simple(self, "double precision", "float64"),
            self.seq(|p| {
                p.lit_i("float")?;
                p.not(|p| p.class(|ch| matches!(ch, '1' | '3' | '6')))?;
                Some("float64")
            }),
            simple(self, "inet", "ip"),
            self.seq(|p| {
                p.lit_i("int")?;
                p.not(|p| p.class(|ch| matches!(lower(ch), '1' | '3' | '6' | '8' | 'e')))?;
                Some("int32")
            }),
            simple(self, "integer", "int32"),
            simple(self, "real", "float32"),
            simple(self, "smallint", "int16"),
            simple(self, "text", "string"),
            simple(self, "varchar", "string")
        )
    }

    // TypeFieldList
    //   = first:TypeField rest:TypeFieldListTail*
    //   / ""
    fn TypeFieldList(&mut self) -> Option<Vec<TypeField>> {
        choice!(
            self.seq(|p| {
                let first = p.TypeField()?;
                let rest = p.star(|p| p.TypeFieldListTail());
                Some(prepend(first, rest))
            }),
            self.lit("").map(|_| Vec::new())
        )
    }

    // TypeFieldListTail = __ "," __ typ:TypeField
    fn TypeFieldListTail(&mut self) -> Option<TypeField> {
        self.seq(|p| {
            p.__()?;
            p.lit(",")?;
            p.__()?;
            p.TypeField()
        })
    }

    // TypeField
    //   = name:Name opt:OptToken __ ":" __ typ:Type
    fn TypeField(&mut self) -> Option<TypeField> {
        self.act(|p, c| {
            let name = p.Name()?;
            let opt = p.OptToken()?;
            p.__()?;
            p.lit(":")?;
            p.__()?;
            let typ = p.Type()?;
            Some(TypeField {
                name: name.text,
                typ,
                opt,
                loc: p.loc(c),
            })
        })
    }

    // OptToken
    //   = "?"
    //   / ""
    fn OptToken(&mut self) -> Option<bool> {
        choice!(self.lit("?").map(|_| true), self.lit("").map(|_| false))
    }

    // Name
    //  = s:(IdentifierName / DoubleQuotedString / SingleQuotedString)
    fn Name(&mut self) -> Option<Text> {
        self.act(|p, c| {
            let text = choice!(
                p.IdentifierName(),
                p.DoubleQuotedString(),
                p.SingleQuotedString()
            )?;
            Some(Text {
                text,
                loc: p.loc(c),
            })
        })
    }

    // Names
    //   = first:Name rest:(__ "," __ name:Name)*
    fn Names(&mut self) -> Option<Vec<Text>> {
        self.seq(|p| {
            let first = p.Name()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.Name()
            });
            Some(prepend(first, rest))
        })
    }

    // Identifier
    //   = id:IdentifierName
    fn Identifier(&mut self) -> Option<ID> {
        self.act(|p, c| {
            let name = p.IdentifierName()?;
            Some(ID {
                name,
                loc: p.loc(c),
            })
        })
    }

    // Identifiers
    //   = first:Identifier rest:(__ "," __ name:Identifier)*
    fn Identifiers(&mut self) -> Option<Vec<ID>> {
        self.seq(|p| {
            let first = p.Identifier()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.Identifier()
            });
            Some(prepend(first, rest))
        })
    }

    // SQLIdentifier
    //   = Identifier
    //   / s:DoubleQuotedString
    fn SQLIdentifier(&mut self) -> Option<ID> {
        choice!(
            self.Identifier(),
            self.act(|p, c| {
                let name = p.DoubleQuotedString()?;
                Some(ID {
                    name,
                    loc: p.loc(c),
                })
            })
        )
    }

    // IdentifierName
    //   = !(IDGuard !IdentifierRest) IdentifierStart IdentifierRest*
    //   / BacktickString
    fn IdentifierName(&mut self) -> Option<String> {
        choice!(
            self.act(|p, c| {
                p.not(|p| {
                    p.IDGuard()?;
                    p.not(|p| p.IdentifierRest())
                })?;
                p.IdentifierStart()?;
                p.star(|p| p.IdentifierRest());
                Some(p.text(c))
            }),
            self.BacktickString()
        )
    }

    // IdentifierStart
    //   = UnicodeLetter
    //   / "$"
    //   / "_"
    fn IdentifierStart(&mut self) -> Option<()> {
        choice!(self.UnicodeLetter(), self.lit("$"), self.lit("_"))
    }

    // IdentifierRest
    //   = IdentifierStart
    //   / UnicodeCombiningMark
    //   / UnicodeDigit
    //   / UnicodeConnectorPunctuation
    fn IdentifierRest(&mut self) -> Option<()> {
        choice!(
            self.IdentifierStart(),
            self.UnicodeCombiningMark(),
            self.UnicodeDigit(),
            self.UnicodeConnectorPunctuation()
        )
    }

    // IDGuard
    //   = BooleanLiteral
    //   / NONE
    //   / MISSING
    //   / NullLiteral
    //   / NaN
    //   / Infinity
    fn IDGuard(&mut self) -> Option<()> {
        choice!(
            self.BooleanLiteral().map(|_| ()),
            self.NONE(),
            self.MISSING(),
            self.NullLiteral().map(|_| ()),
            self.NaN(),
            self.Infinity()
        )
    }

    // Time
    //   = FullDate "T" FullTime
    fn Time(&mut self) -> Option<Primitive> {
        self.act(|p, c| {
            p.FullDate()?;
            p.lit("T")?;
            p.FullTime()?;
            Some(p.new_primitive(c, "timestamp", p.text(c)))
        })
    }

    // FullDate = D4 "-" D2 "-" D2
    fn FullDate(&mut self) -> Option<()> {
        self.seq(|p| {
            p.D4()?;
            p.lit("-")?;
            p.D2()?;
            p.lit("-")?;
            p.D2()
        })
    }

    // D4 = [0-9][0-9][0-9][0-9]
    fn D4(&mut self) -> Option<()> {
        self.seq(|p| {
            for _ in 0..4 {
                p.digit()?;
            }
            Some(())
        })
    }

    // D2 = [0-9][0-9]
    fn D2(&mut self) -> Option<()> {
        self.seq(|p| {
            p.digit()?;
            p.digit()?;
            Some(())
        })
    }

    /// `[0-9]`
    fn digit(&mut self) -> Option<char> {
        self.class(|c| c.is_ascii_digit())
    }

    // FullTime = PartialTime TimeOffset
    fn FullTime(&mut self) -> Option<()> {
        self.seq(|p| {
            p.PartialTime()?;
            p.TimeOffset()
        })
    }

    // PartialTime = D2 ":" D2 ":" D2 ("." [0-9]+)?
    fn PartialTime(&mut self) -> Option<()> {
        self.seq(|p| {
            p.D2()?;
            p.lit(":")?;
            p.D2()?;
            p.lit(":")?;
            p.D2()?;
            p.seq(|p| {
                p.lit(".")?;
                p.plus(|p| p.digit())
            });
            Some(())
        })
    }

    // TimeOffset
    //   = "Z"
    //   / ("+" / "-") D2 ":" D2 ("." [0-9]+)?
    fn TimeOffset(&mut self) -> Option<()> {
        choice!(
            self.lit("Z"),
            self.seq(|p| {
                choice!(p.lit("+"), p.lit("-"))?;
                p.D2()?;
                p.lit(":")?;
                p.D2()?;
                p.seq(|p| {
                    p.lit(".")?;
                    p.plus(|p| p.digit())
                });
                Some(())
            })
        )
    }

    // Duration
    //   = "-"? (Decimal TimeUnit)+
    fn Duration(&mut self) -> Option<Primitive> {
        self.act(|p, c| {
            p.lit("-");
            p.plus(|p| {
                p.Decimal()?;
                p.TimeUnit()
            })?;
            Some(p.new_primitive(c, "duration", p.text(c)))
        })
    }

    // Decimal = UInt ("." UInt)?
    fn Decimal(&mut self) -> Option<()> {
        self.seq(|p| {
            p.UInt()?;
            p.seq(|p| {
                p.lit(".")?;
                p.UInt()
            });
            Some(())
        })
    }

    // TimeUnit
    //   = "ns" / "us" / "ms" / "s" / "m" / "h" / "d" / "w" / "y"
    fn TimeUnit(&mut self) -> Option<()> {
        self.first_lit(&["ns", "us", "ms", "s", "m", "h", "d", "w", "y"])
    }

    // IP
    //   = UInt "." UInt "." UInt "." UInt
    fn IP(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.UInt()?;
            p.lit(".")?;
            p.UInt()?;
            p.lit(".")?;
            p.UInt()?;
            p.lit(".")?;
            p.UInt()?;
            Some(p.text(c))
        })
    }

    // IP6
    //   = !(Hex ":" Hex !(HexDigit / ":")) v:IP6Variations
    fn IP6(&mut self) -> Option<String> {
        self.seq(|p| {
            p.not(|p| {
                p.Hex()?;
                p.lit(":")?;
                p.Hex()?;
                p.not(|p| choice!(p.HexDigit().map(|_| ()), p.lit(":")))
            })?;
            p.IP6Variations()
        })
    }

    // this matches a superset of legal syntax for ip6 addresses but the compiler
    // will catch any errors when translating the filter
    // IP6Variations
    //   = a:HexColon+ b:IP6Tail
    //   / a:Hex b:ColonHex* "::" d:HexColon* e:IP6Tail
    //   / "::" a:HexColon* b:IP6Tail
    //   / a:Hex b:ColonHex* "::" !TypeAsValue
    //   / "::"
    fn IP6Variations(&mut self) -> Option<String> {
        choice!(
            self.seq(|p| {
                let a = p.plus(|p| p.HexColon())?;
                let b = p.IP6Tail()?;
                Some(a.concat() + &b)
            }),
            self.seq(|p| {
                let a = p.Hex()?;
                let b = p.star(|p| p.ColonHex());
                p.lit("::")?;
                let d = p.star(|p| p.HexColon());
                let e = p.IP6Tail()?;
                Some(a + &b.concat() + "::" + &d.concat() + &e)
            }),
            self.seq(|p| {
                p.lit("::")?;
                let a = p.star(|p| p.HexColon());
                let b = p.IP6Tail()?;
                Some("::".to_string() + &a.concat() + &b)
            }),
            self.seq(|p| {
                let a = p.Hex()?;
                let b = p.star(|p| p.ColonHex());
                p.lit("::")?;
                p.not(|p| p.TypeAsValue())?;
                Some(a + &b.concat() + "::")
            }),
            self.lit("::").map(|_| "::".to_string())
        )
    }

    // IP6Tail
    //   = IP
    //   / Hex
    fn IP6Tail(&mut self) -> Option<String> {
        choice!(self.IP(), self.Hex())
    }

    // ColonHex = ":" v:Hex
    fn ColonHex(&mut self) -> Option<String> {
        self.seq(|p| {
            p.lit(":")?;
            Some(":".to_string() + &p.Hex()?)
        })
    }

    // HexColon = v:Hex ":"
    fn HexColon(&mut self) -> Option<String> {
        self.seq(|p| {
            let v = p.Hex()?;
            p.lit(":")?;
            Some(v + ":")
        })
    }

    // IP4Net
    //   = a:IP '/' m:UIntString
    fn IP4Net(&mut self) -> Option<String> {
        self.seq(|p| {
            let a = p.IP()?;
            p.lit("/")?;
            let m = p.UIntString()?;
            Some(a + "/" + &m)
        })
    }

    // IP6Net
    //   = a:IP6 '/' m:UIntString
    fn IP6Net(&mut self) -> Option<String> {
        self.seq(|p| {
            let a = p.IP6()?;
            p.lit("/")?;
            let m = p.UIntString()?;
            Some(a + "/" + &m)
        })
    }

    // UInt
    //  = s:UIntString
    fn UInt(&mut self) -> Option<Option<i64>> {
        self.UIntString().map(|s| parse_int(&s))
    }

    // IntString
    //   = UIntString
    //   / MinusIntString
    fn IntString(&mut self) -> Option<String> {
        choice!(self.UIntString(), self.MinusIntString())
    }

    // UIntString = [0-9]+
    fn UIntString(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.plus(|p| p.digit())?;
            Some(p.text(c))
        })
    }

    // MinusIntString
    //   = "-" UIntString
    fn MinusIntString(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.lit("-")?;
            p.UIntString()?;
            Some(p.text(c))
        })
    }

    // FloatString
    //   = "-"? [0-9]+ ("." [0-9]* ExponentPart? / ExponentPart)
    //   / "-"? "." [0-9]+ ExponentPart?
    //   / (NaN / Infinity)
    fn FloatString(&mut self) -> Option<String> {
        choice!(
            self.act(|p, c| {
                p.lit("-");
                p.plus(|p| p.digit())?;
                choice!(
                    p.seq(|p| {
                        p.lit(".")?;
                        p.star(|p| p.digit());
                        p.ExponentPart();
                        Some(())
                    }),
                    p.ExponentPart()
                )?;
                Some(p.text(c))
            }),
            self.act(|p, c| {
                p.lit("-");
                p.lit(".")?;
                p.plus(|p| p.digit())?;
                p.ExponentPart();
                Some(p.text(c))
            }),
            self.act(|p, c| {
                choice!(p.NaN(), p.Infinity())?;
                Some(p.text(c))
            })
        )
    }

    // ExponentPart = "e"i [+-]? UIntString
    fn ExponentPart(&mut self) -> Option<()> {
        self.seq(|p| {
            p.lit_i("e")?;
            p.class(|c| c == '+' || c == '-');
            p.UIntString()?;
            Some(())
        })
    }

    // NaN = "NaN"
    fn NaN(&mut self) -> Option<()> {
        self.lit("NaN")
    }

    // Infinity = ("-" / "+")? "Inf"
    fn Infinity(&mut self) -> Option<()> {
        self.seq(|p| {
            choice!(p.lit("-"), p.lit("+"));
            p.lit("Inf")
        })
    }

    // Hex = HexDigit+
    fn Hex(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.plus(|p| p.HexDigit())?;
            Some(p.text(c))
        })
    }

    // HexDigit = [0-9a-fA-F]
    fn HexDigit(&mut self) -> Option<char> {
        self.class(|c| c.is_ascii_hexdigit())
    }

    // SingleQuotedString
    //   = "'" v:SingleQuotedChar* "'"
    fn SingleQuotedString(&mut self) -> Option<String> {
        self.seq(|p| {
            p.lit("'")?;
            let v = p.star(|p| p.SingleQuotedChar());
            p.lit("'")?;
            Some(join_chars(v))
        })
    }

    // DoubleQuotedString
    //   = '"' v:DoubleQuotedChar* '"'
    fn DoubleQuotedString(&mut self) -> Option<String> {
        self.seq(|p| {
            p.lit("\"")?;
            let v = p.star(|p| p.DoubleQuotedChar());
            p.lit("\"")?;
            Some(join_chars(v))
        })
    }

    // DoubleQuotedChar
    //   = !('"' / EscapedChar) .
    //   / "\\" s:EscapeSequence
    fn DoubleQuotedChar(&mut self) -> Option<Chunk> {
        choice!(
            self.act(|p, c| {
                p.not(|p| choice!(p.lit("\""), p.EscapedChar()))?;
                p.any()?;
                Some((p.text(c), false))
            }),
            self.seq(|p| {
                p.lit("\\")?;
                p.EscapeSequence()
            })
        )
    }

    // RString
    //   = "r'" s:NoSingleQuotes "'"
    //   / "r" '"' s:NoDoubleQuotes '"'
    fn RString(&mut self) -> Option<String> {
        choice!(
            self.seq(|p| {
                p.lit("r'")?;
                let s = p.NoSingleQuotes()?;
                p.lit("'")?;
                Some(s)
            }),
            self.seq(|p| {
                p.lit("r")?;
                p.lit("\"")?;
                let s = p.NoDoubleQuotes()?;
                p.lit("\"")?;
                Some(s)
            })
        )
    }

    // NoSingleQuotes
    //   = (!"'" .)*
    fn NoSingleQuotes(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.star(|p| {
                p.not(|p| p.lit("'"))?;
                p.any()
            });
            Some(p.text(c))
        })
    }

    // NoDoubleQuotes
    //   = (!'"' .)*
    fn NoDoubleQuotes(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.star(|p| {
                p.not(|p| p.lit("\""))?;
                p.any()
            });
            Some(p.text(c))
        })
    }

    // BacktickString
    //   = '`' v:BacktickChar* '`'
    fn BacktickString(&mut self) -> Option<String> {
        self.seq(|p| {
            p.lit("`")?;
            let v = p.star(|p| p.BacktickChar());
            p.lit("`")?;
            Some(join_chars(v))
        })
    }

    // BacktickChar
    //   = !('`' / EscapedChar) .
    //   / "\\" s:EscapeSequence
    fn BacktickChar(&mut self) -> Option<Chunk> {
        choice!(
            self.act(|p, c| {
                p.not(|p| choice!(p.lit("`"), p.EscapedChar()))?;
                p.any()?;
                Some((p.text(c), false))
            }),
            self.seq(|p| {
                p.lit("\\")?;
                p.EscapeSequence()
            })
        )
    }

    // KeyWord
    //   = head:KeyWordStart tail:KeyWordRest*
    fn KeyWord(&mut self) -> Option<String> {
        self.act(|p, c| {
            let (head, bytes) = p.KeyWordStart()?;
            let tail = p.star(|p| p.KeyWordRest());
            if bytes {
                p.go_panic(c, "head of KeyWord is []uint8, not string");
            }
            Some(head + &join_chars(tail))
        })
    }

    // KeyWordStart
    //   = KeyWordChars
    //   / KeyWordEsc
    fn KeyWordStart(&mut self) -> Option<Chunk> {
        choice!(self.KeyWordChars().map(|s| (s, false)), self.KeyWordEsc())
    }

    // KeyWordRest
    //   = KeyWordStart
    //   / [0-9]
    fn KeyWordRest(&mut self) -> Option<Chunk> {
        choice!(
            self.KeyWordStart(),
            self.digit().map(|c| (c.to_string(), true))
        )
    }

    // KeyWordChars = (UnicodeLetter / [_.:/%#@~])
    fn KeyWordChars(&mut self) -> Option<String> {
        self.act(|p, c| {
            choice!(
                p.UnicodeLetter(),
                p.class(|ch| matches!(ch, '_' | '.' | ':' | '/' | '%' | '#' | '@' | '~'))
                    .map(|_| ())
            )?;
            Some(p.text(c))
        })
    }

    // KeyWordEsc = "\\" s:(KeywordEscape / EscapeSequence)
    fn KeyWordEsc(&mut self) -> Option<Chunk> {
        self.seq(|p| {
            p.lit("\\")?;
            choice!(p.KeywordEscape(), p.EscapeSequence())
        })
    }

    // GlobPattern
    //   = &GlobProperStart &GlobHasStar head:GlobStart tail:GlobRest*
    fn GlobPattern(&mut self) -> Option<String> {
        self.act(|p, c| {
            p.and(|p| p.GlobProperStart())?;
            p.and(|p| p.GlobHasStar())?;
            let (head, bytes) = p.GlobStart()?;
            let tail = p.star(|p| p.GlobRest());
            if bytes {
                p.go_panic(c, "head of GlobPattern is []uint8, not string");
            }
            Some(head + &join_chars(tail))
        })
    }

    // GlobProperStart = KeyWordStart / "*"+ KeyWordRest
    fn GlobProperStart(&mut self) -> Option<()> {
        choice!(
            self.KeyWordStart().map(|_| ()),
            self.seq(|p| {
                p.plus(|p| p.lit("*"))?;
                p.KeyWordRest().map(|_| ())
            })
        )
    }

    // GlobHasStar = KeyWordRest* "*"
    fn GlobHasStar(&mut self) -> Option<()> {
        self.seq(|p| {
            p.star(|p| p.KeyWordRest());
            p.lit("*")
        })
    }

    // GlobStart
    //   = KeyWordChars
    //   / GlobEsc
    //   / "*"
    fn GlobStart(&mut self) -> Option<Chunk> {
        choice!(
            self.KeyWordChars().map(|s| (s, false)),
            self.GlobEsc(),
            self.lit("*").map(|_| ("*".to_string(), false))
        )
    }

    // GlobRest
    //   = GlobStart
    //   / [0-9]
    fn GlobRest(&mut self) -> Option<Chunk> {
        choice!(
            self.GlobStart(),
            self.digit().map(|c| (c.to_string(), true))
        )
    }

    // GlobEsc = "\\" s:(GlobEscape / EscapeSequence)
    fn GlobEsc(&mut self) -> Option<Chunk> {
        self.seq(|p| {
            p.lit("\\")?;
            choice!(p.GlobEscape(), p.EscapeSequence())
        })
    }

    // GlobEscape
    //   = "="
    //   / "*"
    //   / [+-]
    fn GlobEscape(&mut self) -> Option<Chunk> {
        choice!(
            self.lit("=").map(|_| ("=".to_string(), false)),
            self.lit("*").map(|_| ("\\*".to_string(), false)),
            self.class(|c| c == '+' || c == '-')
                .map(|c| (c.to_string(), true))
        )
    }

    // SingleQuotedChar
    //   = !("'" / EscapedChar) .
    //   / "\\" s:EscapeSequence
    fn SingleQuotedChar(&mut self) -> Option<Chunk> {
        choice!(
            self.act(|p, c| {
                p.not(|p| choice!(p.lit("'"), p.EscapedChar()))?;
                p.any()?;
                Some((p.text(c), false))
            }),
            self.seq(|p| {
                p.lit("\\")?;
                p.EscapeSequence()
            })
        )
    }

    // EscapeSequence
    //   = SingleCharEscape
    //   / UnicodeEscape
    fn EscapeSequence(&mut self) -> Option<Chunk> {
        choice!(
            self.SingleCharEscape(),
            self.UnicodeEscape().map(|s| (s, false))
        )
    }

    // SingleCharEscape
    //   = "'"
    //   / "\"" { return string(c.text), nil }
    //   / "\\"
    //   / "b" { return "\b", nil }
    //   / "f" { return "\f", nil }
    //   / "n" { return "\n", nil }
    //   / "r" { return "\r", nil }
    //   / "t" { return "\t", nil }
    //   / "v" { return "\v", nil }
    fn SingleCharEscape(&mut self) -> Option<Chunk> {
        fn esc(p: &mut Parser, lit: &str, s: &str) -> Option<Chunk> {
            p.lit(lit).map(|_| (s.to_string(), false))
        }
        choice!(
            self.lit("'").map(|_| ("'".to_string(), true)),
            esc(self, "\"", "\""),
            self.lit("\\").map(|_| ("\\".to_string(), true)),
            esc(self, "b", "\u{08}"),
            esc(self, "f", "\u{0C}"),
            esc(self, "n", "\n"),
            esc(self, "r", "\r"),
            esc(self, "t", "\t"),
            esc(self, "v", "\u{0B}")
        )
    }

    // KeywordEscape
    //   = "="
    //   / "*"
    //   / [+-]
    fn KeywordEscape(&mut self) -> Option<Chunk> {
        choice!(
            self.lit("=").map(|_| ("=".to_string(), false)),
            self.lit("*").map(|_| ("*".to_string(), false)),
            self.class(|c| c == '+' || c == '-')
                .map(|c| (c.to_string(), true))
        )
    }

    // UnicodeEscape
    //   = "u" chars:(HexDigit HexDigit HexDigit HexDigit)
    //   / "u" "{" chars:(HexDigit HexDigit? HexDigit? HexDigit? HexDigit? HexDigit?) "}"
    fn UnicodeEscape(&mut self) -> Option<String> {
        choice!(
            self.seq(|p| {
                p.lit("u")?;
                let mut chars = Vec::new();
                for _ in 0..4 {
                    chars.push(p.HexDigit()?);
                }
                Some(make_unicode_char(&chars))
            }),
            self.seq(|p| {
                p.lit("u")?;
                p.lit("{")?;
                let mut chars = vec![p.HexDigit()?];
                for _ in 0..5 {
                    if let Some(ch) = p.HexDigit() {
                        chars.push(ch);
                    }
                }
                p.lit("}")?;
                Some(make_unicode_char(&chars))
            })
        )
    }

    // EscapedChar
    //   = [\x00-\x1f\\]
    fn EscapedChar(&mut self) -> Option<()> {
        self.class(|c| c <= '\u{1f}' || c == '\\').map(|_| ())
    }

    // _ = AnySpace+
    pub(super) fn ws(&mut self) -> Option<()> {
        self.plus(|p| p.AnySpace()).map(|_| ())
    }

    // __ = AnySpace*
    pub(super) fn __(&mut self) -> Option<()> {
        self.star(|p| p.AnySpace());
        Some(())
    }

    // AnySpace
    //   = WhiteSpace
    //   / LineTerminator
    //   / Comment
    fn AnySpace(&mut self) -> Option<()> {
        choice!(self.WhiteSpace(), self.LineTerminator(), self.Comment())
    }

    // UnicodeLetter
    //   = Lu
    //   / Ll
    //   / Lt
    //   / Lm
    //   / Lo
    //   / Nl
    fn UnicodeLetter(&mut self) -> Option<()> {
        choice!(
            self.ranges(unicode::LU),
            self.ranges(unicode::LL),
            self.ranges(unicode::LT),
            self.ranges(unicode::LM),
            self.ranges(unicode::LO),
            self.ranges(unicode::NL)
        )
        .map(|_| ())
    }

    // UnicodeCombiningMark
    //   = Mn
    //   / Mc
    fn UnicodeCombiningMark(&mut self) -> Option<()> {
        choice!(self.ranges(unicode::MN), self.ranges(unicode::MC)).map(|_| ())
    }

    // UnicodeDigit
    //   = Nd
    fn UnicodeDigit(&mut self) -> Option<()> {
        self.ranges(unicode::ND).map(|_| ())
    }

    // UnicodeConnectorPunctuation
    //   = Pc
    fn UnicodeConnectorPunctuation(&mut self) -> Option<()> {
        self.ranges(unicode::PC).map(|_| ())
    }

    // (The Unicode character classes Ll, Lm, Lo, Lt, Lu, Mc, Mn, Nd, Nl, Pc
    // and Zs are in unicode.rs.)

    // SourceCharacter
    //   = .
    fn SourceCharacter(&mut self) -> Option<()> {
        self.any().map(|_| ())
    }

    // WhiteSpace "whitespace"
    //   = "\t"
    //   / "\v"
    //   / "\f"
    //   / " "
    //   / " "
    //   / "﻿"
    //   / Zs
    fn WhiteSpace(&mut self) -> Option<()> {
        choice!(
            self.lit("\t"),
            self.lit("\u{0B}"),
            self.lit("\u{0C}"),
            self.lit(" "),
            self.lit("\u{A0}"),
            self.lit("\u{FEFF}"),
            self.ranges(unicode::ZS).map(|_| ())
        )
    }

    // LineTerminator
    //   = [\n\r  ]
    fn LineTerminator(&mut self) -> Option<()> {
        self.class(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
            .map(|_| ())
    }

    // Comment "comment"
    //   = MultiLineComment
    //   / SingleLineComment
    fn Comment(&mut self) -> Option<()> {
        choice!(self.MultiLineComment(), self.SingleLineComment())
    }

    // MultiLineComment
    //   = "/*" (!"*/" SourceCharacter)* "*/"
    fn MultiLineComment(&mut self) -> Option<()> {
        self.seq(|p| {
            p.lit("/*")?;
            p.star(|p| {
                p.not(|p| p.lit("*/"))?;
                p.SourceCharacter()
            });
            p.lit("*/")
        })
    }

    // SingleLineComment
    //   = "--" (!LineTerminator SourceCharacter)*
    fn SingleLineComment(&mut self) -> Option<()> {
        self.seq(|p| {
            p.lit("--")?;
            p.star(|p| {
                p.not(|p| p.LineTerminator())?;
                p.SourceCharacter()
            });
            Some(())
        })
    }

    // EOL = WhiteSpace* LineTerminator
    #[allow(dead_code)] // Unused in Go's grammar too.
    fn EOL(&mut self) -> Option<()> {
        self.seq(|p| {
            p.star(|p| p.WhiteSpace());
            p.LineTerminator()
        })
    }

    // EOT = _ / EOF
    #[allow(dead_code)] // Unused in Go's grammar too.
    fn EOT(&mut self) -> Option<()> {
        choice!(self.ws(), self.EOF())
    }

    // EOF = !.
    fn EOF(&mut self) -> Option<()> {
        self.not(|p| p.any())
    }

    // === SuperSQL ===

    // SQLPipe
    //   = s:Seq
    fn SQLPipe(&mut self) -> Option<SQLPipe> {
        self.act(|p, c| {
            let body = p.nest(|p| p.Seq())?;
            Some(SQLPipe {
                body,
                loc: p.loc(c),
            })
        })
    }

    // SQLOp
    //   = query:SQLQuery
    fn SQLOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            let query = p.SQLQuery()?;
            Some(
                SQLOp {
                    body: query.into(),
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // SQLQuery
    //   = with:OptWithClause
    //     body:SQLBodySetOp
    //     orderby:OptOrderByClause
    //     loff:OptSQLLimitOffset
    //
    // Memoized: an expression, a pipe operator and a table expression try
    // a query at each parenthesis of nested ones, where it reads ahead
    // through all of them, which takes time quadratic in the nesting
    // (exponential in Go, where several of a pipe operator's alternatives
    // parse it).
    fn SQLQuery(&mut self) -> Option<SQLQuery> {
        self.memo(Rule::SQLQuery, |p| p.sql_query())
    }

    fn sql_query(&mut self) -> Option<SQLQuery> {
        self.act(|p, c| {
            let with = p.OptWithClause()?;
            let body = p.SQLBodySetOp()?;
            let order_by = p.OptOrderByClause()?;
            let limit = p.OptSQLLimitOffset()?;
            Some(SQLQuery {
                with,
                body,
                order_by,
                limit,
                loc: p.loc(c),
            })
        })
    }

    // SQLBodySetOp
    //   = first:SQLQueryBody rest:(SetOp _ SQLQueryBody)*
    fn SQLBodySetOp(&mut self) -> Option<SQLQueryBody> {
        self.seq(|p| {
            p.chain(|p| {
                let first = p.SQLQueryBody()?;
                let rest = p.star(|p| {
                    let link = p.pos;
                    let distinct = p.SetOp()?;
                    p.ws()?;
                    let right = p.SQLQueryBody()?;
                    p.link(link)?;
                    Some((distinct, right))
                });
                let mut out = first;
                for (distinct, right) in rest {
                    let loc = Loc::new(sql_body_loc(&out).pos(), sql_body_loc(&right).end());
                    out = SQLUnion {
                        distinct,
                        left: out,
                        right,
                        loc,
                    }
                    .into();
                }
                Some(out)
            })
        })
    }

    // SQLQueryBody
    //   = Select
    //   / FromSelect
    //   / SQLValues
    //   / "(" __ s:SQLQueryOrSetExpr __")"
    fn SQLQueryBody(&mut self) -> Option<SQLQueryBody> {
        choice!(
            self.Select(),
            self.FromSelect(),
            self.SQLValues(),
            self.seq(|p| {
                p.lit("(")?;
                p.__()?;
                let s = p.SQLQueryOrSetExpr()?;
                p.__()?;
                p.lit(")")?;
                Some(s)
            })
        )
    }

    // SQLQueryOrSetExpr = SQLQuery / SQLBodySetOp
    //
    // The second alternative is dead: SQLQuery is an optional WITH clause,
    // SQLBodySetOp and optional clauses, so when SQLQuery fails, either
    // SQLBodySetOp fails here too, or the text begins with WITH, where it
    // fails at once.  Reparsing it records no failure that SQLQuery didn't
    // and runs no action, so it's left out: it made parenthesized queries
    // take time exponential in their nesting, as they do in Go.
    fn SQLQueryOrSetExpr(&mut self) -> Option<SQLQueryBody> {
        self.nest(|p| p.SQLQuery().map(SQLQueryBody::from))
    }

    // Select
    //   = SELECT
    //     distinct:OptDistinct
    //     _ selection:Selection
    //     from:OptFromClause
    //     where:WhereClause?
    //     group:OptGroupClause
    //     having:OptHavingClause
    fn Select(&mut self) -> Option<SQLQueryBody> {
        self.act(|p, c| {
            p.SELECT()?;
            let distinct = p.OptDistinct()?;
            p.ws()?;
            let selection = p.Selection()?;
            let from = p.OptFromClause()?;
            let where_ = p.WhereClause();
            let group = p.OptGroupClause()?;
            let having = p.OptHavingClause()?;
            Some(
                SQLSelect {
                    distinct,
                    selection,
                    from,
                    where_,
                    group_by: group.unwrap_or_default(),
                    having,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // FromSelect
    //   = FROM _ from:JoinedTable _ SELECT
    //     distinct:OptDistinct
    //     _ selection:Selection
    //     where:WhereClause?
    //     group:OptGroupClause
    //     having:OptHavingClause
    fn FromSelect(&mut self) -> Option<SQLQueryBody> {
        self.act(|p, c| {
            p.FROM()?;
            p.ws()?;
            let from = p.JoinedTable()?;
            p.ws()?;
            p.SELECT()?;
            let distinct = p.OptDistinct()?;
            p.ws()?;
            let selection = p.Selection()?;
            let where_ = p.WhereClause();
            let group = p.OptGroupClause()?;
            let having = p.OptHavingClause()?;
            Some(
                SQLSelect {
                    distinct,
                    selection,
                    from: Some(from),
                    where_,
                    group_by: group.unwrap_or_default(),
                    having,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // WhereClause = _ WHERE _ expr:LogicalOrExpr
    fn WhereClause(&mut self) -> Option<Expr> {
        self.seq(|p| {
            p.ws()?;
            p.WHERE()?;
            p.ws()?;
            p.LogicalOrExpr()
        })
    }

    // SQLValues
    //   = VALUES __ tuples:SQLTuples
    fn SQLValues(&mut self) -> Option<SQLQueryBody> {
        self.act(|p, c| {
            p.VALUES()?;
            p.__()?;
            let exprs = p.SQLTuples()?;
            Some(
                SQLValues {
                    exprs,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // ValuesOp
    //   = VALUES _ exprs:Exprs
    fn ValuesOp(&mut self) -> Option<Op> {
        self.act(|p, c| {
            p.VALUES()?;
            p.ws()?;
            let exprs = p.Exprs()?;
            Some(
                ValuesOp {
                    exprs,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // SQLTuples
    //   = first:SQLTuple rest:(__ "," __ t:SQLTuple)*
    fn SQLTuples(&mut self) -> Option<Vec<Expr>> {
        self.seq(|p| {
            let first = p.SQLTuple()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.SQLTuple()
            });
            Some(prepend(first, rest))
        })
    }

    // SQLTuple
    //   = "(" __ exprs:Exprs __ ")"
    fn SQLTuple(&mut self) -> Option<Expr> {
        self.act(|p, c| {
            p.lit("(")?;
            p.__()?;
            let elems = p.Exprs()?;
            p.__()?;
            p.lit(")")?;
            Some(
                TupleExpr {
                    elems,
                    loc: p.loc(c),
                }
                .into(),
            )
        })
    }

    // OptDistinct
    //   = _ ALL
    //   / _ DISTINCT
    //   / ""
    fn OptDistinct(&mut self) -> Option<bool> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.ALL()?;
                Some(false)
            }),
            self.seq(|p| {
                p.ws()?;
                p.DISTINCT()?;
                Some(true)
            }),
            self.lit("").map(|_| false)
        )
    }

    // OptWithClause
    //   = WithClause
    //   / ""
    fn OptWithClause(&mut self) -> Option<Option<SQLWith>> {
        choice!(self.WithClause().map(Some), self.lit("").map(|_| None))
    }

    // WithClause
    //   = WITH r:OptRecursive _ ctes:CteList __
    fn WithClause(&mut self) -> Option<SQLWith> {
        self.act(|p, c| {
            p.WITH()?;
            let recursive = p.OptRecursive()?;
            p.ws()?;
            let ctes = p.CteList()?;
            p.__()?;
            Some(SQLWith {
                recursive,
                ctes,
                loc: p.loc(c),
            })
        })
    }

    // OptRecursive
    //   = _ RECURSIVE
    //   / ""
    fn OptRecursive(&mut self) -> Option<bool> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.RECURSIVE()?;
                Some(true)
            }),
            self.lit("").map(|_| false)
        )
    }

    // CteList = first:Cte rest:( __ "," __ cte:Cte)*
    fn CteList(&mut self) -> Option<Vec<SQLCTE>> {
        self.seq(|p| {
            let first = p.Cte()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.Cte()
            });
            Some(prepend(first, rest))
        })
    }

    // Cte
    //   = name:TableAlias _ AS m:OptMaterialized __ "(" __ s:SQLQueryOrSetExpr __ ")"
    fn Cte(&mut self) -> Option<SQLCTE> {
        self.act(|p, c| {
            let name = p.TableAlias()?;
            p.ws()?;
            p.AS()?;
            let materialized = p.OptMaterialized()?;
            p.__()?;
            p.lit("(")?;
            p.__()?;
            let body = p.SQLQueryOrSetExpr()?;
            p.__()?;
            p.lit(")")?;
            Some(SQLCTE {
                name,
                materialized,
                body,
                loc: p.loc(c),
            })
        })
    }

    // OptMaterialized
    //   = _ MATERIALIZED _
    //   / _ NOT _ MATERIALIZED _
    //   / ""
    fn OptMaterialized(&mut self) -> Option<bool> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.MATERIALIZED()?;
                p.ws()?;
                Some(true)
            }),
            self.seq(|p| {
                p.ws()?;
                p.NOT()?;
                p.ws()?;
                p.MATERIALIZED()?;
                p.ws()?;
                Some(false)
            }),
            self.lit("").map(|_| false)
        )
    }

    // OptAllClause
    //   = _ ALL
    //   / ""
    #[allow(dead_code)] // Unused in Go's grammar too.
    fn OptAllClause(&mut self) -> Option<()> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.ALL()
            }),
            self.lit("")
        )
    }

    // OptFromClause
    //   = _ FROM _ expr:JoinedTable
    //   / ""
    fn OptFromClause(&mut self) -> Option<Option<SQLTableExpr>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.FROM()?;
                p.ws()?;
                Some(Some(p.JoinedTable()?))
            }),
            self.lit("").map(|_| None)
        )
    }

    // OptGroupClause
    //   = _ group:GroupClause
    //   / ""
    fn OptGroupClause(&mut self) -> Option<Option<Vec<Expr>>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                Some(Some(p.GroupClause()?))
            }),
            self.lit("").map(|_| None)
        )
    }

    // GroupClause
    //   = GROUP _ BY _ list:GroupByList
    fn GroupClause(&mut self) -> Option<Vec<Expr>> {
        self.seq(|p| {
            p.GROUP()?;
            p.ws()?;
            p.BY()?;
            p.ws()?;
            p.GroupByList()
        })
    }

    // GroupByList
    //   = first:GroupByItem rest:( __ "," __ g:GroupByItem )*
    fn GroupByList(&mut self) -> Option<Vec<Expr>> {
        self.seq(|p| {
            let first = p.GroupByItem()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.GroupByItem()
            });
            Some(prepend(first, rest))
        })
    }

    // GroupByItem = Expr
    fn GroupByItem(&mut self) -> Option<Expr> {
        self.Expr()
    }

    // OptHavingClause
    //   = _ h:HavingClause
    //   / ""
    fn OptHavingClause(&mut self) -> Option<Option<Expr>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                Some(Some(p.HavingClause()?))
            }),
            self.lit("").map(|_| None)
        )
    }

    // HavingClause
    //   = HAVING _ e:Expr
    fn HavingClause(&mut self) -> Option<Expr> {
        self.seq(|p| {
            p.HAVING()?;
            p.ws()?;
            p.Expr()
        })
    }

    // JoinOperation
    //   = CrossJoin
    //   / ConditionJoin
    fn JoinOperation(&mut self) -> Option<JoinOperation> {
        choice!(self.CrossJoin(), self.ConditionJoin())
    }

    // CrossJoin
    //   = (_ CROSS _ JOIN _ / __ "," __) right:SQLTableExpr
    fn CrossJoin(&mut self) -> Option<JoinOperation> {
        self.act(|p, c| {
            choice!(
                p.seq(|p| {
                    p.ws()?;
                    p.CROSS()?;
                    p.ws()?;
                    p.JOIN()?;
                    p.ws()
                }),
                p.seq(|p| {
                    p.__()?;
                    p.lit(",")?;
                    p.__()
                })
            )?;
            let right = p.SQLTableExpr()?;
            Some(JoinOperation::Cross {
                right,
                loc: p.loc(c),
            })
        })
    }

    // ConditionJoin
    //   = style:SQLJoinStyle _ right:SQLTableExpr _ e:JoinCond
    fn ConditionJoin(&mut self) -> Option<JoinOperation> {
        self.act(|p, c| {
            let style = p.SQLJoinStyle()?;
            p.ws()?;
            let right = p.SQLTableExpr()?;
            p.ws()?;
            let cond = p.JoinCond()?;
            Some(JoinOperation::Cond {
                style: style.to_string(),
                right,
                cond,
                loc: p.loc(c),
            })
        })
    }

    // SQLJoinStyle
    //   = (_ INNER)? _ JOIN
    //   / _ ANTI _ JOIN
    //   / _ FULL (_ OUTER)? _ JOIN
    //   / _ LEFT (_ OUTER)? _ JOIN
    //   / _ RIGHT (_ OUTER)? _ JOIN
    fn SQLJoinStyle(&mut self) -> Option<&'static str> {
        choice!(
            self.seq(|p| {
                p.seq(|p| {
                    p.ws()?;
                    p.INNER()
                });
                p.ws()?;
                p.JOIN()?;
                Some("inner")
            }),
            self.seq(|p| {
                p.ws()?;
                p.ANTI()?;
                p.ws()?;
                p.JOIN()?;
                Some("anti")
            }),
            self.seq(|p| {
                p.ws()?;
                p.FULL()?;
                p.opt_outer_join()?;
                Some("full")
            }),
            self.seq(|p| {
                p.ws()?;
                p.LEFT()?;
                p.opt_outer_join()?;
                Some("left")
            }),
            self.seq(|p| {
                p.ws()?;
                p.RIGHT()?;
                p.opt_outer_join()?;
                Some("right")
            })
        )
    }

    /// `(_ OUTER)? _ JOIN`, which several of `SQLJoinStyle`'s alternatives
    /// share.
    fn opt_outer_join(&mut self) -> Option<()> {
        self.seq(|p| {
            p.seq(|p| {
                p.ws()?;
                p.OUTER()
            });
            p.ws()?;
            p.JOIN()
        })
    }

    // JoinCond
    //   = ON _ e:Expr
    //   / USING __ "(" __ fields:Identifiers __ ")"
    fn JoinCond(&mut self) -> Option<JoinCond> {
        choice!(
            self.act(|p, c| {
                p.ON()?;
                p.ws()?;
                let expr = p.Expr()?;
                Some(
                    JoinOnCond {
                        expr,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.USING()?;
                p.__()?;
                p.lit("(")?;
                p.__()?;
                let fields = p.Identifiers()?;
                p.__()?;
                p.lit(")")?;
                Some(
                    JoinUsingCond {
                        fields,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            })
        )
    }

    // OptOrdinality
    //   = _ WITH _ ORDINALITY
    //   / ""
    fn OptOrdinality(&mut self) -> Option<Option<Ordinality>> {
        choice!(
            self.act(|p, c| {
                p.ws()?;
                p.WITH()?;
                p.ws()?;
                p.ORDINALITY()?;
                Some(Some(Ordinality { loc: p.loc(c) }))
            }),
            self.lit("").map(|_| None)
        )
    }

    // OptAlias
    //   = _ a:AliasClause
    //   / ""
    fn OptAlias(&mut self) -> Option<Option<TableAlias>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                Some(Some(p.AliasClause()?))
            }),
            self.lit("").map(|_| None)
        )
    }

    // AliasClause
    //  = (AS _)? !SQLGuard alias:TableAlias
    fn AliasClause(&mut self) -> Option<TableAlias> {
        self.seq(|p| {
            p.seq(|p| {
                p.AS()?;
                p.ws()
            });
            p.not(|p| p.SQLGuard())?;
            p.TableAlias()
        })
    }

    // TableAlias
    //  = name:SQLIdentifier cols:Columns?
    fn TableAlias(&mut self) -> Option<TableAlias> {
        self.act(|p, c| {
            let name = p.SQLIdentifier()?;
            let cols = p.Columns();
            Some(TableAlias {
                name: name.name,
                columns: cols.unwrap_or_default(),
                loc: p.loc(c),
            })
        })
    }

    // Columns
    //   = __ "(" __ first:SQLIdentifier rest:( __ "," __ s:SQLIdentifier)* __ ")"
    fn Columns(&mut self) -> Option<Vec<ID>> {
        self.seq(|p| {
            p.__()?;
            p.lit("(")?;
            p.__()?;
            let first = p.SQLIdentifier()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.SQLIdentifier()
            });
            p.__()?;
            p.lit(")")?;
            Some(prepend(first, rest))
        })
    }

    // Selection
    //   = first:SelectElem rest:( __ "," __ s:SelectElem)*
    fn Selection(&mut self) -> Option<SQLSelection> {
        self.act(|p, c| {
            let first = p.SelectElem()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.SelectElem()
            });
            Some(SQLSelection {
                args: prepend(first, rest),
                loc: p.loc(c),
            })
        })
    }

    // SelectElem
    //   = expr:ColumnExpr as:OptAsClause
    fn SelectElem(&mut self) -> Option<SQLAsExpr> {
        self.act(|p, c| {
            let expr = p.ColumnExpr()?;
            let label = p.OptAsClause()?;
            Some(SQLAsExpr {
                label,
                expr,
                loc: p.loc(c),
            })
        })
    }

    // ColumnExpr
    //   = table:SQLIdentifier __ "." __ "*"
    //   / "*"
    //   / Expr
    fn ColumnExpr(&mut self) -> Option<Expr> {
        choice!(
            self.act(|p, c| {
                let table = p.SQLIdentifier()?;
                p.__()?;
                p.lit(".")?;
                p.__()?;
                p.lit("*")?;
                Some(
                    StarExpr {
                        table: table.name,
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.act(|p, c| {
                p.lit("*")?;
                Some(
                    StarExpr {
                        table: String::new(),
                        loc: p.loc(c),
                    }
                    .into(),
                )
            }),
            self.Expr()
        )
    }

    // OptAsClause
    //   = _ AS _ id:SQLIdentifier
    //   / _ !SQLGuard id:SQLIdentifier
    //   / ""
    fn OptAsClause(&mut self) -> Option<Option<ID>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.AS()?;
                p.ws()?;
                Some(Some(p.SQLIdentifier()?))
            }),
            self.seq(|p| {
                p.ws()?;
                p.not(|p| p.SQLGuard())?;
                Some(Some(p.SQLIdentifier()?))
            }),
            self.lit("").map(|_| None)
        )
    }

    // OptOrderByClause
    //   = _ ORDER _ BY _ list:OrderByList
    //   / ""
    fn OptOrderByClause(&mut self) -> Option<Option<SQLOrderBy>> {
        choice!(
            self.act(|p, c| {
                p.ws()?;
                p.ORDER()?;
                p.ws()?;
                p.BY()?;
                p.ws()?;
                let exprs = p.OrderByList()?;
                Some(Some(SQLOrderBy {
                    exprs,
                    loc: p.loc(c),
                }))
            }),
            self.lit("").map(|_| None)
        )
    }

    // OrderByList
    //   = first:OrderByItem rest:( __ "," __ o:OrderByItem)*
    fn OrderByList(&mut self) -> Option<Vec<SortExpr>> {
        self.seq(|p| {
            let first = p.OrderByItem()?;
            let rest = p.star(|p| {
                p.__()?;
                p.lit(",")?;
                p.__()?;
                p.OrderByItem()
            });
            Some(prepend(first, rest))
        })
    }

    // OrderByItem
    //   = e:Expr order:OptAscDesc nulls:OptNullsOrder
    fn OrderByItem(&mut self) -> Option<SortExpr> {
        self.act(|p, c| {
            let expr = p.Expr()?;
            let order = p.OptAscDesc()?;
            let nulls = p.OptNullsOrder()?;
            Some(SortExpr {
                expr,
                order,
                nulls,
                loc: p.loc(c),
            })
        })
    }

    // OptAscDesc
    //   = _ ASC
    //   / _ DESC
    //   / ""
    fn OptAscDesc(&mut self) -> Option<Option<ID>> {
        choice!(
            self.act(|p, c| {
                p.ws()?;
                p.ASC()?;
                Some(Some(ID {
                    name: "asc".into(),
                    loc: p.loc(c),
                }))
            }),
            self.act(|p, c| {
                p.ws()?;
                p.DESC()?;
                Some(Some(ID {
                    name: "desc".into(),
                    loc: p.loc(c),
                }))
            }),
            self.lit("").map(|_| None)
        )
    }

    // OptNullsOrder
    //   = _ NULLS _ FIRST
    //   / _ NULLS _ LAST
    //   / ""
    fn OptNullsOrder(&mut self) -> Option<Option<ID>> {
        choice!(
            self.act(|p, c| {
                p.ws()?;
                p.NULLS()?;
                p.ws()?;
                p.FIRST()?;
                Some(Some(ID {
                    name: "first".into(),
                    loc: p.loc(c),
                }))
            }),
            self.act(|p, c| {
                p.ws()?;
                p.NULLS()?;
                p.ws()?;
                p.LAST()?;
                Some(Some(ID {
                    name: "last".into(),
                    loc: p.loc(c),
                }))
            }),
            self.lit("").map(|_| None)
        )
    }

    // OptSQLLimitOffset
    //   = _ op:SQLLimitOffset
    //   / ""
    fn OptSQLLimitOffset(&mut self) -> Option<Option<SQLLimitOffset>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                Some(Some(p.SQLLimitOffset()?))
            }),
            self.lit("").map(|_| None)
        )
    }

    // SQLLimitOffset
    //   = l:LimitClause o:OptOffsetClause
    //   / o:OffsetClause l:OptLimitClause
    fn SQLLimitOffset(&mut self) -> Option<SQLLimitOffset> {
        choice!(
            self.act(|p, c| {
                let limit = p.LimitClause()?;
                let offset = p.OptOffsetClause()?;
                Some(SQLLimitOffset {
                    limit,
                    offset,
                    loc: p.loc(c),
                })
            }),
            self.act(|p, c| {
                let offset = p.OffsetClause()?;
                let limit = p.OptLimitClause()?;
                Some(SQLLimitOffset {
                    limit,
                    offset: Some(offset),
                    loc: p.loc(c),
                })
            })
        )
    }

    // OptLimitClause
    //   = _ l:LimitClause
    //   / ""
    fn OptLimitClause(&mut self) -> Option<Option<Expr>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.LimitClause()
            }),
            self.lit("").map(|_| None)
        )
    }

    // LimitClause
    //   = LIMIT _ ALL
    //   / LIMIT _ e:Expr
    fn LimitClause(&mut self) -> Option<Option<Expr>> {
        choice!(
            self.seq(|p| {
                p.LIMIT()?;
                p.ws()?;
                p.ALL()?;
                Some(None)
            }),
            self.seq(|p| {
                p.LIMIT()?;
                p.ws()?;
                Some(Some(p.Expr()?))
            })
        )
    }

    // OptOffsetClause
    //   = _ o:OffsetClause
    //   / ""
    fn OptOffsetClause(&mut self) -> Option<Option<Expr>> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                Some(Some(p.OffsetClause()?))
            }),
            self.lit("").map(|_| None)
        )
    }

    // OffsetClause
    //   = OFFSET _ e:Expr
    fn OffsetClause(&mut self) -> Option<Expr> {
        self.seq(|p| {
            p.OFFSET()?;
            p.ws()?;
            p.Expr()
        })
    }

    // SetOp
    //   = _ UNION _ ALL
    //   / _ UNION (_ DISTINCT)?
    fn SetOp(&mut self) -> Option<bool> {
        choice!(
            self.seq(|p| {
                p.ws()?;
                p.UNION()?;
                p.ws()?;
                p.ALL()?;
                Some(false)
            }),
            self.seq(|p| {
                p.ws()?;
                p.UNION()?;
                p.seq(|p| {
                    p.ws()?;
                    p.DISTINCT()
                });
                Some(true)
            })
        )
    }

    // SQLGuard =
    //     FROM / GROUP / HAVING / SELECT / RECURSIVE
    //   / ANTI / INNER / LEFT / RIGHT / OUTER / CROSS / JOIN
    //   / UNION
    //   / ORDER
    //   / OFFSET
    //   / LIMIT
    //   / WHERE
    //   / WITH
    //   / USING
    //   / ON
    fn SQLGuard(&mut self) -> Option<()> {
        choice!(
            self.FROM(),
            self.GROUP(),
            self.HAVING(),
            self.SELECT(),
            self.RECURSIVE(),
            self.ANTI(),
            self.INNER(),
            self.LEFT(),
            self.RIGHT(),
            self.OUTER(),
            self.CROSS(),
            self.JOIN(),
            self.UNION(),
            self.ORDER(),
            self.OFFSET(),
            self.LIMIT(),
            self.WHERE(),
            self.WITH(),
            self.USING(),
            self.ON()
        )
    }

    /// A keyword: `"KEYWORD"i !IdentifierRest`.
    fn kw(&mut self, lower: &str) -> Option<()> {
        self.seq(|p| {
            p.lit_i(lower)?;
            p.not(|p| p.IdentifierRest())
        })
    }
}

/// Go's `prepend(first, rest)`.
fn prepend<T>(first: T, rest: Vec<T>) -> Vec<T> {
    let mut out = Vec::with_capacity(rest.len() + 1);
    out.push(first);
    out.extend(rest);
    out
}

/// Defines the keyword rules, `NAME = "NAME"i !IdentifierRest`, which
/// return `()` or, as in Go, a string.
macro_rules! keywords {
    (@type) => { () };
    (@type $val:literal) => { &'static str };
    (@val) => { () };
    (@val $val:literal) => { $val };
    ($($(#[$attr:meta])* $name:ident = $lower:literal $(=> $val:literal)?;)*) => {
        impl Parser<'_> {
            $(
                $(#[$attr])*
                fn $name(&mut self) -> Option<keywords!(@type $($val)?)> {
                    self.kw($lower).map(|_| keywords!(@val $($val)?))
                }
            )*
        }
    };
}

keywords! {
    AGGREGATE = "aggregate";
    ALL = "all";
    AND = "and" => "and";
    ANTI = "anti";
    ANY = "any";
    AS = "as";
    ASC = "asc" => "asc";
    ASSERT = "assert";
    #[allow(dead_code)] // Unused in Go's grammar too.
    AT = "at";
    BETWEEN = "between";
    BY = "by";
    CALL = "call";
    IMPORT = "import";
    CASE = "case";
    MATCH = "match";
    CAST = "cast";
    CONST = "const";
    COUNT = "count";
    CREATE = "create";
    CROSS = "cross";
    CUT = "cut";
    DATE = "date" => "date";
    DEBUG = "debug";
    DEFAULT = "default";
    DESC = "desc" => "desc";
    DISTINCT = "distinct";
    DROP = "drop";
    ELSE = "else";
    END = "end";
    ENUM = "enum";
    ERROR = "error";
    EXISTS = "exists";
    EXTRACT = "extract";
    FALSE = "false";
    FILTER = "filter";
    FIRST = "first";
    FN = "fn";
    FOR = "for";
    FORK = "fork";
    FROM = "from";
    FULL = "full";
    FUSE = "fuse";
    GROUP = "group";
    HAVING = "having";
    HEAD = "head";
    IF = "if";
    IN = "in";
    INFER = "infer";
    INNER = "inner";
    INSERT = "insert";
    INTO = "into";
    IS = "is";
    JOIN = "join";
    LAMBDA = "lambda";
    LAST = "last";
    LEFT = "left";
    LET = "let";
    LIKE = "like";
    LIMIT = "limit";
    LOAD = "load";
    MATERIALIZED = "materialized";
    #[allow(dead_code)] // Unused in Go's grammar too.
    MAP = "map";
    MERGE = "merge";
    MISSING = "missing";
    NONE = "none";
    NOT = "not";
    NULL = "null";
    NULLS = "nulls";
    #[allow(dead_code)] // Unused in Go's grammar too.
    OF = "of";
    OFFSET = "offset";
    ON = "on";
    OP = "op";
    OPTION = "option";
    OR = "or" => "or";
    ORDER = "order";
    ORDINALITY = "ordinality";
    OUTER = "outer";
    OUTPUT = "output";
    PASS = "pass";
    PUT = "put";
    PRAGMA = "pragma";
    RECURSIVE = "recursive";
    RENAME = "rename";
    RIGHT = "right";
    SHAPES = "shapes";
    SEARCH = "search";
    SELECT = "select";
    #[allow(dead_code)] // Unused in Go's grammar too.
    SHAPE = "shape";
    SKIP = "skip";
    SORT = "sort";
    SUBSTRING = "substring";
    SUMMARIZE = "summarize";
    SUPER = "super";
    SUPERFUSE = "superfuse";
    SWITCH = "switch";
    TABLE = "table";
    TAIL = "tail";
    THEN = "then";
    TIMESTAMP = "timestamp" => "timestamp";
    TOP = "top";
    TRUE = "true";
    TYPE = "type";
    UNION = "union";
    UNIQ = "uniq";
    UNNEST = "unnest";
    USING = "using";
    #[allow(dead_code)] // Unused in Go's grammar too.
    VALUE = "value";
    VALUES = "values";
    WHEN = "when";
    WHERE = "where";
    WITH = "with";
}
