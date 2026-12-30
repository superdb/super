//! The filter that the compiler makes of a test of the row of a ref.

use std::sync::Arc;

use superdb_dag::Uuid;
use superdb_vector::{Any, Bool, pick, to_values};

use crate::error::Result;
use crate::expr::deref::{Resolve, ref_key};
use crate::expr::{BoxEval, Evaluator};
use crate::op::filter::{bool_mask, bool_mask_with_errors};

/// A test of the row that a ref refers to, made in one of two ways that
/// agree on when it's true: `pred` looks up the rows of the refs, and `join`
/// scans their table for the keys of the rows that pass the test and finds
/// each ref among them.  It uses `pred` while [`Resolve::is_cheap`] says so
/// and `join`, whose scan starts when it's first evaluated, from then on.
///
/// The value is true or false (false where the test is null or an error), so
/// it doesn't depend on which was used, even for an expression that has
/// copies of the test, each of which decides for itself.
pub struct SemiJoin {
    resolve: Arc<dyn Resolve>,
    table: Uuid,
    ref_: BoxEval,
    pred: BoxEval,
    join: BoxEval,
    /// The number of refs tested so far.
    refs: u64,
    joined: bool,
}

impl SemiJoin {
    /// A test of the row that `ref_` refers to in `table`.
    pub fn new(
        resolve: Arc<dyn Resolve>,
        table: Uuid,
        ref_: BoxEval,
        pred: BoxEval,
        join: BoxEval,
    ) -> SemiJoin {
        SemiJoin {
            resolve,
            table,
            ref_,
            pred,
            join,
            refs: 0,
            joined: false,
        }
    }

    fn is_cheap(&mut self, this: &Any) -> Result<bool> {
        self.refs += u64::from(this.len());
        if !self.resolve.is_cheap(self.table, &[], self.refs)? {
            return Ok(false);
        }
        let refs = to_values(&self.ref_.eval(this))?;
        let keys: Vec<_> = refs.iter().filter_map(ref_key).cloned().collect();
        self.resolve.is_cheap(self.table, &keys, self.refs)
    }
}

impl Evaluator for SemiJoin {
    fn eval(&mut self, this: &Any) -> Any {
        // If the cost can't be told since reading the table failed, a scan
        // would likely fail too, and pred gives what lookups can.
        self.joined = self.joined || !self.is_cheap(this).unwrap_or(true);
        let trues = match self.joined {
            true => {
                let (mut trues, errs) = bool_mask_with_errors(&self.join.eval(this));
                // Join is an error for every ref if the scan failed, though
                // the rows of some may still be found.
                if !errs.is_empty() {
                    let mask = self.pred.eval(&pick(this, &errs));
                    trues.extend(bool_mask(&mask).into_iter().map(|k| errs[k as usize]));
                }
                trues
            }
            false => bool_mask(&self.pred.eval(this)),
        };
        let mut out = Bool::new_false(this.len());
        for slot in trues {
            out.bits.set(slot);
        }
        out.into()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use superdb::{Context, Value};
    use superdb_vector::{DynamicValueBuilder, Null, from_values};

    use super::*;
    use crate::error::Error;
    use crate::expr::{EvalFn, This};

    const TABLE: Uuid = Uuid([7; 16]);

    /// Looking up a key costs little until 4 refs or an odd key, and fails
    /// for a negative key.
    struct Table(Mutex<Vec<(usize, u64)>>);

    impl Resolve for Table {
        fn get(&self, _: Uuid, _: &[Value]) -> Result<Vec<Option<Value>>> {
            unreachable!()
        }

        fn is_cheap(&self, table: Uuid, keys: &[Value], refs: u64) -> Result<bool> {
            assert_eq!(table, TABLE);
            self.0.lock().unwrap().push((keys.len(), refs));
            if keys.iter().any(|k| matches!(k, Value::Int64(n) if *n < 0)) {
                return Err(Error::new("read failed"));
            }
            Ok(refs <= 4
                && keys
                    .iter()
                    .all(|k| matches!(k, Value::Int64(n) if n % 2 == 0)))
        }
    }

    fn refs(keys: &[i64]) -> Any {
        let sctx = Context::new();
        let refs: Vec<_> = keys
            .iter()
            .map(|k| format!("{k}::ref(07070707-0707-0707-0707-070707070707,int64)"))
            .map(|s| superdb::sup::parse_value(&sctx, &s).unwrap())
            .collect();
        from_values(&sctx, &refs).into_iter().next().unwrap()
    }

    /// Evaluates a test on each of `batches` and returns which way each one
    /// was tested and the arguments of the calls of `is_cheap`.
    fn run(batches: &[&[i64]]) -> (String, Vec<(usize, u64)>) {
        let table = Arc::new(Table(Mutex::default()));
        let ways = Arc::new(Mutex::new(String::new()));
        let way = |c: char| -> BoxEval {
            let ways = ways.clone();
            Box::new(EvalFn(move |this: &Any| {
                ways.lock().unwrap().push(c);
                // Neither a null nor a false is a match.
                match c {
                    'p' => Null::new(this.len()).into(),
                    _ => Bool::new_false(this.len()).into(),
                }
            }))
        };
        let mut e = SemiJoin::new(table.clone(), TABLE, Box::new(This), way('p'), way('j'));
        for keys in batches {
            let out = e.eval(&refs(keys));
            assert_eq!(
                to_values(&out).unwrap(),
                vec![Value::Bool(false); keys.len()]
            );
        }
        let calls = table.0.lock().unwrap().clone();
        (ways.lock().unwrap().clone(), calls)
    }

    #[test]
    fn joins_from_the_first_batch_whose_lookups_cost_too_much() {
        // The second batch has too many refs, so its keys aren't looked at.
        let (ways, calls) = run(&[&[2, 4], &[2, 2, 2], &[2]]);
        assert_eq!(ways, "pjj");
        assert_eq!(calls, [(0, 2), (2, 2), (0, 5)]);
        // The second batch has a key that costs too much.
        assert_eq!(run(&[&[2], &[3], &[2]]).0, "pjj");
        assert_eq!(run(&[&[3]]).0, "j");
        assert_eq!(run(&[&[2], &[2], &[2], &[2]]).0, "pppp");
    }

    #[test]
    fn looks_up_refs_if_the_cost_is_unknown() {
        assert_eq!(run(&[&[-1], &[2], &[3], &[2]]).0, "ppjj");
    }

    #[test]
    fn looks_up_refs_that_the_join_gives_errors_for() {
        // The join is true for 2, false for 3 and an error for the rest, and
        // the lookups are true for 3 and up.
        let of_keys = |f: fn(i64) -> Value| -> BoxEval {
            Box::new(EvalFn(move |this: &Any| {
                let vals: Vec<_> = to_values(this)
                    .unwrap()
                    .iter()
                    .map(|v| match ref_key(v) {
                        Some(Value::Int64(n)) => f(*n),
                        k => panic!("{k:?}"),
                    })
                    .collect();
                let mut b = DynamicValueBuilder::new();
                let sctx = Context::new();
                vals.iter().for_each(|v| b.write_value(&sctx, v));
                b.build(&sctx)
            }))
        };
        let pred = of_keys(|n| Value::Bool(n >= 3));
        let join = of_keys(|n| match n {
            2 | 3 => Value::Bool(n == 2),
            _ => Value::Error(Box::new(Value::String("scan failed".into()))),
        });
        let table = Arc::new(Table(Mutex::default()));
        let mut e = SemiJoin::new(table, TABLE, Box::new(This), pred, join);
        let out = to_values(&e.eval(&refs(&[1, 5, 3, 2, 4]))).unwrap();
        assert_eq!(out, [false, true, false, true, true].map(Value::Bool));
    }
}
