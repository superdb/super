//! Query flags (Go's `cli/queryflags`): query text from `-c` and `-I`,
//! and `-stats`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use superdb_compiler::srcfiles::Input;

use crate::goflag::FlagSet;

/// The query text flags (Go's `QueryTextFlags`): each `-c` and `-I` adds
/// to the query's source, in order.
#[derive(Default)]
pub struct QueryTextFlags {
    pub query: Rc<RefCell<Vec<Input>>>,
}

impl QueryTextFlags {
    /// Defines `-c` and `-I`.
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        let q = self.query.clone();
        fs.var(
            Box::new(crate::goflag::FuncValue(Box::new(move |s: &str| {
                q.borrow_mut().push(Input::Plain {
                    name: String::new(),
                    text: s.to_string(),
                });
                Ok(())
            }))),
            "c",
            "query text (may be used multiple times)",
        );
        let q = self.query.clone();
        fs.var(
            Box::new(crate::goflag::FuncValue(Box::new(move |s: &str| {
                q.borrow_mut().push(Input::File {
                    name: s.to_string(),
                });
                Ok(())
            }))),
            "I",
            "source file containing query text (may be used multiple times)",
        );
    }

    /// The query's source inputs.
    pub fn inputs(&self) -> Vec<Input> {
        self.query.borrow().clone()
    }
}

/// The query flags of `super` and `super db` (Go's `Flags`).
#[derive(Default)]
pub struct Flags {
    pub stats: Rc<Cell<bool>>,
    pub text: QueryTextFlags,
}

impl Flags {
    /// Defines `-stats`, `-c` and `-I`.
    pub fn set_flags(&mut self, fs: &mut FlagSet) {
        self.stats = fs.bool_var("stats", false, "display query stats on stderr");
        self.text.set_flags(fs);
    }
}

/// Go's `Flags.PrintStats`, when `-stats` is set: `p` as a SUP record on
/// standard error.
pub fn print_stats(p: &superdb::progress::Progress) {
    let body: Vec<String> = p.fields().iter().map(|(k, v)| format!("{k}:{v}")).collect();
    eprintln!("{{{}}}", body.join(","));
}
