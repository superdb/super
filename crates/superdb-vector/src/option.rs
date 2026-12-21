//! Vectors of option values.
//!
//! Go source: `vector/option.go`.

use crate::scode::{self, Builder};
use crate::types::{Context, OPTION_NONE_TAG, OPTION_SOME_TAG, Type};
use crate::{Any, Dynamic, NoneVec, pick, push_view_or_const, tags_from_rle, under};

/// A vector of option values of type `typ` (Go's `Option`, which embeds
/// `any`, renamed so as not to shadow Rust's).
///
/// `any` is a [`NoneVec`] for none values and any other vector for some
/// values.  When somes and nones are mixed, `any` is a two-vector
/// [`Dynamic`] of the somes (tag [`OPTION_SOME_TAG`]) and the nones (tag
/// [`OPTION_NONE_TAG`]).  Since none can't be the type of an option's
/// value, the flavor of an option vector (some, none or both) is determined
/// by the vector type of `any`.
#[derive(Clone)]
pub struct OptionVec {
    /// The option type.
    pub typ: Type,
    /// The values (see above).
    pub any: Any,
}

impl OptionVec {
    /// Go's `NewOptionSome`.
    pub fn new_some(typ: Type, vec: Any) -> OptionVec {
        OptionVec { typ, any: vec }
    }

    /// Go's `NewOptionNone`.
    pub fn new_none(typ: Type, none_len: u32) -> OptionVec {
        OptionVec {
            typ,
            any: NoneVec::new(none_len).into(),
        }
    }

    /// Go's `NewOption`: somes and nones in the order of `tags`.
    pub fn new(typ: Type, tags: Vec<u32>, some: Any, none: NoneVec) -> OptionVec {
        OptionVec {
            typ,
            any: Dynamic::new(tags, vec![some, none.into()]).into(),
        }
    }

    /// Go's `NewOptionFromRLE`: the option of `some`'s type whose `n` tags
    /// are encoded by `rle` (see [`tags_from_rle`]).  It fails if `rle`
    /// runs past `n` tags.
    ///
    /// # Panics
    ///
    /// Panics if `rle` encodes no nones.
    pub fn from_rle(sctx: &Context, some: Any, n: u32, rle: &[u32]) -> superdb::Result<OptionVec> {
        let (tags, none_len) = tags_from_rle(rle, n)?;
        let option_type = sctx.lookup_type_option(&some.typ());
        if none_len == 0 {
            panic!("can't be zero");
        }
        Ok(OptionVec::new(
            option_type,
            tags,
            some,
            NoneVec::new(none_len),
        ))
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        self.any.len()
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Go's `SomeLen`: the number of some values.
    pub fn some_len(&self) -> u32 {
        match &self.any {
            Any::None(_) => 0,
            Any::Dynamic(d) => d.values[0].len(),
            vec => vec.len(),
        }
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        let tag = match &self.any {
            Any::None(_) => OPTION_NONE_TAG,
            Any::Dynamic(d) if d.type_of(slot) == Type::NONE => OPTION_NONE_TAG,
            _ => OPTION_SOME_TAG,
        };
        b.begin_container();
        b.append(&scode::encode_uint(u64::from(tag)));
        if tag == OPTION_SOME_TAG {
            self.any.serialize(b, slot);
        }
        b.end_container();
    }

    /// Go's `Apply`: calls `f` with the tags (empty unless both flavors are
    /// present), the somes, and the nones.
    pub fn apply<R>(&self, f: impl FnOnce(&[u32], Option<&Any>, Option<NoneVec>) -> R) -> R {
        match &self.any {
            Any::None(n) => f(&[], None, Some(*n)),
            Any::Dynamic(d) => match &d.values[1] {
                Any::None(n) => f(&d.tags, Some(&d.values[0]), Some(*n)),
                _ => panic!("option's second vector isn't a none vector"),
            },
            vec => f(&[], Some(vec), None),
        }
    }

    /// Go's `Coaelesce`: the values with each none replaced by the value of
    /// `defaults` at its slot.
    pub fn coalesce(&self, defaults: &Any) -> Any {
        match &self.any {
            Any::None(_) => defaults.clone(),
            Any::Dynamic(d) => {
                let defaults = pick(defaults, &none_index(&d.tags));
                Dynamic::new(d.tags.clone(), vec![d.values[0].clone(), defaults]).into()
            }
            vec => vec.clone(),
        }
    }
}

fn none_index(tags: &[u32]) -> Vec<u32> {
    tags.iter()
        .enumerate()
        .filter(|&(_, &t)| t == OPTION_NONE_TAG)
        .map(|(slot, _)| slot as u32)
        .collect()
}

/// Go's `UnderOption`: the option vector of a vector of kind
/// [`Kind::Option`](crate::Kind::Option) (which doesn't reach through super
/// vectors).
///
/// # Panics
///
/// Panics if `vec` isn't an option vector under named vectors, views and
/// constants.
pub fn under_option(vec: &Any) -> std::sync::Arc<OptionVec> {
    match push_view_or_const(under(vec)) {
        Any::Option(o) => o,
        _ => panic!("under_option: not an option vector"),
    }
}

impl Drop for OptionVec {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| std::mem::replace(&mut self.any, crate::stack::placeholder()));
    }
}
