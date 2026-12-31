//! Evaluating an expression on a vector a chunk of slots at a time, so
//! the intermediate values of one chunk are freed before the next is
//! evaluated.
//!
//! An expression that is evaluated row by row anyway (a call of a user
//! function whose body is a query) gives the same result on a vector and
//! on its pieces, put back together.  Its arguments, though, are
//! evaluated for the whole vector before the body runs on any row, so a
//! large argument (an array of records per row, say) is held for every
//! row at once (#7877).  [`Chunked`] evaluates the call, arguments
//! included, on [`CHUNK_ROWS`] slots at a time.

use superdb_vector::{Any, Dynamic, merge_same_types, pick, stitch_vec};

use super::{BoxEval, Evaluator};

/// The slots of a chunk of rows for a call whose body is a query.  The
/// body runs once per row, so the chunk only bounds how many rows'
/// arguments are held at once.
pub const CHUNK_ROWS: u32 = 64;

/// Evaluates `expr` on chunks of at most `chunk` slots (see the module
/// comment).
pub struct Chunked {
    expr: BoxEval,
    chunk: u32,
}

impl Chunked {
    pub fn new(expr: BoxEval, chunk: u32) -> Chunked {
        Chunked {
            expr,
            chunk: chunk.max(1),
        }
    }
}

impl Evaluator for Chunked {
    fn eval(&mut self, this: &Any) -> Any {
        let expr = &mut self.expr;
        eval_chunks(this, self.chunk, |v| expr.eval(v))
    }
}

/// `f` of `vec`, evaluated on chunks of at most `chunk` slots of `vec`
/// and put back together in order.
pub fn eval_chunks(vec: &Any, chunk: u32, mut f: impl FnMut(&Any) -> Any) -> Any {
    let n = vec.len();
    if n <= chunk {
        return f(vec);
    }
    let mut outs = Vec::with_capacity(n.div_ceil(chunk) as usize);
    let mut start = 0;
    while start < n {
        let end = (start + chunk).min(n);
        let index: Vec<u32> = (start..end).collect();
        outs.push(f(&pick(vec, &index)));
        start = end;
    }
    concat(outs)
}

/// The vectors `vecs`, one after the other, as one vector (a Dynamic if
/// their types differ).
pub fn concat(vecs: Vec<Any>) -> Any {
    if vecs.len() == 1 {
        return vecs.into_iter().next().expect("one vector");
    }
    let mut tags = Vec::with_capacity(vecs.iter().map(|v| v.len() as usize).sum());
    for (k, v) in vecs.iter().enumerate() {
        tags.extend(std::iter::repeat_n(k as u32, v.len() as usize));
    }
    let d: Any = Dynamic::new(tags, vecs).into();
    merge_same_types(&stitch_vec(&d))
}
