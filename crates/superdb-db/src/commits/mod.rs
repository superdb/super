//! A table's commits: commit objects and their actions, snapshots of the
//! data objects at a commit, patches between snapshots, and the store
//! that keeps them (Go: `db/commits`).

mod actions;
mod object;
mod patch;
mod snapshot;
mod store;

#[cfg(test)]
mod tests;

pub use actions::{Action, Add, Commit, Delete};
pub(crate) use object::sup_error;
pub use object::{DataObject, Object, empty_transaction};
pub use patch::{Patch, diff};
pub use snapshot::{Snapshot, View, Writeable, play, play_action, to_objects};
pub use store::{LogReader, Store};
