//! An estimate of the memory a vector holds.

use std::mem::size_of;

use crate::Any;

impl Any {
    /// An estimate of the bytes of memory `self` holds: the elements of
    /// its buffers and of those of the vectors in it.  It doesn't count a
    /// buffer's spare capacity, the vectors' own small structs, or type
    /// values' tables, and it counts a vector that is shared, in an `Arc`,
    /// each time it appears.  The BSUP reader uses it to bound the memory
    /// of the frames it has decoded ahead of the query.
    pub fn heap_size(&self) -> usize {
        fn vec<T>(v: &[T]) -> usize {
            size_of_val(v)
        }
        let mut size = 0;
        // A stack, not recursion, as vectors may nest deeply.
        let mut todo = vec![self];
        while let Some(any) = todo.pop() {
            size += match any {
                Any::Int(v) => vec(&v.values),
                Any::Uint(v) => vec(&v.values),
                Any::Float(v) => vec(&v.values),
                Any::Bool(v) => v.bits.heap_size(),
                Any::Bytes(v) => v.table.heap_size(),
                Any::String(v) => v.table.heap_size(),
                Any::Ip(v) => vec(&v.values),
                Any::Net(v) => vec(&v.values),
                Any::Uuid(v) => vec(&v.values),
                Any::TypeValue(v) => v.len() as usize * size_of::<u32>(),
                Any::Enum(v) => vec(&v.uint.values),
                Any::Null(_)
                | Any::Missing(_)
                | Any::None(_)
                | Any::Empty(_)
                | Any::TypeOnly(_) => 0,
                Any::Record(v) => {
                    todo.extend(&v.fields);
                    0
                }
                Any::Array(v) => {
                    todo.push(&v.values);
                    vec(&v.offsets)
                }
                Any::Set(v) => {
                    todo.push(&v.values);
                    vec(&v.offsets)
                }
                Any::Map(v) => {
                    todo.push(&v.keys);
                    todo.push(&v.values);
                    vec(&v.offsets)
                }
                Any::Union(v) => {
                    todo.extend(v.values());
                    v.len() as usize * size_of::<u32>()
                }
                Any::Dynamic(v) => {
                    todo.extend(&v.values);
                    vec(&v.tags)
                }
                Any::Error(v) => {
                    todo.push(&v.vals);
                    0
                }
                Any::Named(v) => {
                    todo.push(&v.any);
                    0
                }
                Any::Super(v) => {
                    todo.push(&v.values);
                    0
                }
                Any::Option(v) => {
                    todo.push(&v.any);
                    0
                }
                Any::Const(v) => {
                    todo.push(&v.any);
                    0
                }
                Any::Dict(v) => {
                    todo.push(&v.any);
                    vec(&v.index) + vec(&v.counts)
                }
                Any::View(v) => {
                    todo.push(&v.any);
                    vec(&v.index)
                }
                Any::NoRip(v) => {
                    todo.push(&v.any);
                    0
                }
                Any::Labeled(v) => {
                    todo.extend(&v.any);
                    0
                }
                Any::Control(v) => {
                    todo.push(&v.any);
                    0
                }
            };
        }
        size
    }
}
