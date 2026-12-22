//! The parts of Go's `pkg/field` that the DAG holds.
//!
//! Go: `pkg/field/chain.go` (`ChainElem`, `Chain`), `pkg/field/field.go`
//! (`Path`), and `pkg/field/projection.go` (`AssertPath`).  Only the types
//! are ported here; their methods come with the code that needs them.

use crate::marshal::go_struct;

go_struct! {
    /// One step of a [`Chain`].  Go's struct has no JSON tags, so its
    /// fields are named as in Go (`ID`, `Noneish`, `Nullish`).
    pub struct ChainElem {
        pub id: String => "ID",
        pub noneish: bool => "Noneish",
        pub nullish: bool => "Nullish",
    }
}

/// A path of field names with how each step treats none and null.
pub type Chain = Vec<ChainElem>;

/// A path of field names.  An empty path is `this`.
pub type Path = Vec<String>;

go_struct! {
    /// A node of a projection tree flattened for the DAG: a path from the
    /// node `Parent` (or the root if -1) to a type assertion whose type ID
    /// is `TypeID`.
    pub struct AssertPath {
        pub parent: i64 => "parent",
        pub path: Path => "path",
        pub type_id: i64 => "type_id",
        pub has_projection: bool => "has_projection",
        pub projection: Vec<Path> => "projection",
        pub type_projection: Vec<Path> => "type_projection",
    }
}

/// How much of a value's type is needed.  Each need includes the ones
/// before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TypeNeed {
    /// The type as typeof gives it.
    Shallow,
    /// Also the types of the values in its unions and options, as under
    /// reveals them.
    Tags,
    /// Also whatever a field of the value may be, e.g., a key of a map.
    Deep,
}

/// How much is needed of the type of the value at `path`, which Go doesn't
/// have.
#[derive(Clone, Debug, PartialEq)]
pub struct TypePath {
    pub path: Path,
    pub need: TypeNeed,
}

/// A guard of a projection, which Go doesn't have: the value at `path`
/// is needed in full if `non_record` is set and it isn't a record, or if
/// it's a record that may have any of the paths in `has`.  Otherwise the
/// projection at `path` applies.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GuardPath {
    pub path: Path,
    pub non_record: bool,
    pub has: Vec<Path>,
}
