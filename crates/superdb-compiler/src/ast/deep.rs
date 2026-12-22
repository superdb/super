//! Handling trees of any depth.
//!
//! The AST's nodes nest through its enums, whose variants hold them in
//! `Arc`s, so a derived `Drop`, `PartialEq` or `Debug`, or [`Marshal`],
//! recurses once or more per level of a tree.  (`Clone` doesn't: it
//! shares the node.)  A tree as deep as the parser allows
//! (`parser::MAX_DEPTH`) overflows an ordinary thread's stack that way.
//! So each enum's `PartialEq`, `Debug` and `Marshal` (see `stack_safe!`
//! and `node_enum!` in `mod.rs`) run with stack to spare, moving to a new
//! stack segment when the stack runs low, and its `Drop` then moves a
//! value to a new segment to drop it there.  Every cycle in the AST's
//! types passes through an enum, so no recursion goes unchecked.
//!
//! Two recursions remain: reading an AST with serde, and the alternate
//! form of `Debug` (`{:#?}`), whose nested `PadAdapter`s overflow a 2 MB
//! stack at about a thousand levels in a debug build, as a derived
//! `Debug` does.  `{:?}` handles any depth.
//!
//! Because the enums implement `Drop`, a node can't be moved out of one:
//! match a reference and clone it (which is cheap), or swap in a
//! [`Placeholder`].

use super::*;

/// When less stack than this remains, handling an enum moves to a new
/// segment.  It's enough for the frames between one enum and the
/// next one in a tree.
const RED_ZONE: usize = 64 << 10;
/// The size of a new stack segment.
const SEGMENT: usize = 8 << 20;

/// Runs `f` with at least [`RED_ZONE`] of stack.
pub(super) fn grow<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(RED_ZONE, SEGMENT, f)
}

/// Whether less than [`RED_ZONE`] of stack remains.
pub(super) fn low() -> bool {
    stacker::remaining_stack().is_none_or(|r| r < RED_ZONE)
}

/// Drops `v` on a new stack segment.
pub(super) fn drop_on_new_stack<T>(v: T) {
    stacker::grow(SEGMENT, move || drop(v));
}

/// A cheap value of an enum, which `Drop` leaves in place of the value it
/// moves to a new stack.
pub(crate) trait Placeholder {
    fn placeholder() -> Self;
}

fn loc() -> Loc {
    Loc::default()
}

fn text() -> Text {
    Text {
        text: String::new(),
        loc: loc(),
    }
}

fn primitive() -> Primitive {
    Primitive {
        typ: String::new(),
        text: String::new(),
        loc: loc(),
    }
}

impl Placeholder for Decl {
    fn placeholder() -> Self {
        PragmaDecl {
            name: ID {
                name: String::new(),
                loc: loc(),
            },
            expr: None,
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for Expr {
    fn placeholder() -> Self {
        primitive().into()
    }
}

impl Placeholder for ArrayElem {
    fn placeholder() -> Self {
        ExprElem {
            expr: Expr::placeholder(),
            opt: false,
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for RecordElem {
    fn placeholder() -> Self {
        ExprElem {
            expr: Expr::placeholder(),
            opt: false,
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for FStringElem {
    fn placeholder() -> Self {
        FStringTextElem {
            text: String::new(),
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for Stmt {
    fn placeholder() -> Self {
        DropTableStmt {
            name: text(),
            if_exists: false,
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for SQLQueryBody {
    fn placeholder() -> Self {
        SQLValues {
            exprs: Vec::new(),
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for SQLTableExpr {
    fn placeholder() -> Self {
        SQLFromItem {
            input: SQLTableInput::placeholder(),
            ordinality: None,
            alias: None,
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for SQLTableInput {
    fn placeholder() -> Self {
        SQLTableInput::FromItem(std::sync::Arc::new(FromItem {
            source: FromSource::placeholder(),
            args: Vec::new(),
            loc: loc(),
        }))
    }
}

impl Placeholder for JoinCond {
    fn placeholder() -> Self {
        JoinUsingCond {
            fields: Vec::new(),
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for Op {
    fn placeholder() -> Self {
        PassOp { loc: loc() }.into()
    }
}

impl Placeholder for FromSource {
    fn placeholder() -> Self {
        text().into()
    }
}

impl Placeholder for OpArg {
    fn placeholder() -> Self {
        ArgText {
            key: String::new(),
            value: text(),
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for Type {
    fn placeholder() -> Self {
        TypePrimitive {
            name: String::new(),
            loc: loc(),
        }
        .into()
    }
}

impl Placeholder for Value {
    fn placeholder() -> Self {
        primitive().into()
    }
}
