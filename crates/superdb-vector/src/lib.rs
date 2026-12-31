//! Vectors of super-structured data: the columnar values of SuperDB's
//! vectorized runtime.
//!
//! This crate is a port of Go's `vector` package
//! (`github.com/superdb/super/vector` and `vector/bitvec`).  Each module
//! names its Go source.  See [`Any`] for the representation of vectors,
//! [`types`] for how the crate depends on `superdb`'s types, and [`scode`]
//! for the serialized value encoding.
//!
//! # Gaps
//!
//! * Go's `Ref` vector (`vector/ref.go`), the vector of a ref type
//!   (`superdb::Type::Ref`), is a [`Named`] vector of the ref type.
//! * The query context is a stand-in until P0-3 (see [`types::Context`]).
//! * Go's `vector_test.go` has a fuzz test and benchmarks that run queries
//!   and read BSUP, which need the runtime and the BSUP vector reader.

#![warn(missing_docs)]

mod any;
mod apply;
mod array;
pub mod bitvec;
mod bool;
pub mod bsup;
mod bytes;
mod combine;
mod constant;
mod debug;
mod dict;
mod dynamic;
mod empty;
mod enums;
mod equal;
mod error;
mod float;
mod int;
mod ip;
mod kind;
mod labeled;
pub mod loader;
mod map;
mod memsize;
mod merge;
mod missing;
mod named;
mod net;
mod none;
mod null;
mod option;
mod pick;
pub mod projection;
mod record;
mod recordbuilder;
pub mod scode;
mod set;
pub mod stack;
mod string;
mod super_vec;
mod typeonly;
pub mod types;
mod typevalue;
mod uint;
mod union;
mod uuid;
mod valuebuilder;
pub mod vbuild;
pub mod vcache;
mod view;

#[cfg(test)]
mod tests;

pub(crate) use any::types_in_type_values;
pub use any::{
    Any, from_values, to_value, to_values, type_at, type_at_is_dynamic, value_at, value_context,
};
pub(crate) use apply::stitch;
pub use apply::{
    APPLY_DEFUSE_MISSINGS, APPLY_NONE, APPLY_RIP_OPTIONS, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS,
    ApplyOpt, NoRip, add_no_rip, apply, apply_ripping, rip_fused, stitch_vec,
};
pub use array::{Array, container_offset, inner};
pub use bool::{Bool, bool_value, not, or};
pub use bytes::{Bytes, BytesTable, bytes_value};
pub use combine::{Combiner, combine};
pub use constant::Const;
pub use debug::{format, format_values, print_slot};
pub use dict::Dict;
pub use dynamic::{Dynamic, is_dynamic};
pub use empty::{Empty, fill_empty, kind_of};
pub use enums::Enum;
pub use equal::equal_values;
pub use error::{Error, new_combined_error};
pub use float::{Float, float_value};
pub use int::{Int, int_value};
pub use ip::{Ip, ip_value};
pub use kind::*;
pub use labeled::{Control, Labeled, unlabel};
pub use map::Map;
pub use merge::{merge, merge_same_types};
pub use missing::Missing;
pub use named::{Named, under};
pub use net::{Net, net_value};
pub use none::NoneVec;
pub use null::Null;
pub use option::{OptionVec, under_option};
pub use pick::{pick, reverse_pick};
pub use record::Record;
pub use recordbuilder::RecordBuilder;
pub use set::{Set, normalize_set};
pub use string::{StringVec, string_value};
pub use super_vec::{Super, fused, is_super_all};
pub use typeonly::TypeOnly;
pub use typevalue::{TypeValue, TypesLoader, type_value_value};
pub use uint::{Uint, uint_value};
pub use union::{Rle, Union, deunion, flatten_unions, tags_from_rle};
pub use uuid::{Uuid, uuid_value};
pub use valuebuilder::{
    DynamicValueBuilder, ValueBuilder, defuse_any, new_value_builder, unbuildable,
};
pub use view::{View, flatten_view, push_view_or_const, unwrap_view, unwrap_view_or_const};
