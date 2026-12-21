//! Source locations.
//!
//! Go: `compiler/ast/loc.go`.

node! {
    /// The location of a node in the query text: the offsets of its first
    /// and last characters.
    #[derive(Copy, Default, Eq)]
    struct Loc {
        pub first: i64,
        pub last: i64,
    }
}

impl Loc {
    pub fn new(pos: i64, end: i64) -> Loc {
        Loc {
            first: pos,
            last: end,
        }
    }

    /// Returns the position of the node's first character.
    pub fn pos(&self) -> i64 {
        self.first
    }

    /// Returns the position of the node's last character.  (Go's `Node`
    /// interface says `End` is the position after the last, but `Loc`
    /// returns `Last`.)
    pub fn end(&self) -> i64 {
        self.last
    }
}
