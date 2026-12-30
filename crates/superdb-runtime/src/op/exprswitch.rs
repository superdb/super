//! The switch operator on an expression's value (Go's
//! `runtime/op/exprswitch.go`).

use std::sync::Arc;

use superdb_vector::{APPLY_RIP_UNIONS, Any, Const, Kind};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::{BoxEval, Compare, Evaluator, SuperDefuse, apply_all};
use crate::op::aggregate::unwrap_options;
use crate::op::filter::bool_mask;
use crate::op::router::{Forwarder, Route, Router, Routes};
use crate::op::stream::StreamCount;
use crate::vio::BoxPuller;

/// Routes each value to the first case whose value equals the value's
/// switch expression, as the == operator compares them, except that a
/// value whose type can't be compared with a case's doesn't match it rather
/// than causing an error, and a null matches a case of a null (Go's
/// `ExprSwitch`).
pub struct ExprSwitch {
    router: Router<ExprSwitchForwarder>,
}

impl ExprSwitch {
    /// Go's `NewExprSwitch`.  `stream` counts the streams of the flowgraph
    /// the switch is in.
    pub fn new(
        rctx: &Arc<Context>,
        stream: &StreamCount,
        parent: BoxPuller,
        e: BoxEval,
    ) -> ExprSwitch {
        let forwarder = ExprSwitchForwarder {
            rctx: rctx.clone(),
            expr: e,
            defuse: SuperDefuse::new(rctx),
            eq: Compare::new_lenient(rctx, "=="),
            cases: Vec::new(),
            nroutes: 0,
            default_route: None,
            none_route: None,
            null_route: None,
        };
        ExprSwitch {
            router: Router::new(rctx, stream, parent, forwarder),
        }
    }

    /// Adds a case for `val`, or the default case if `val` is `None`, and
    /// returns its puller (Go's `AddCase`).
    pub fn add_case(&self, val: Option<&superdb::Value>) -> Result<Route> {
        self.router.with_forwarder(|s| s.add_case(val))?;
        Ok(self.router.add_route())
    }
}

/// A case other than a none or null case (Go's `exprCase`).
struct ExprCase {
    /// The case value as a vector of length one.
    val: Any,
    route: usize,
}

pub(crate) struct ExprSwitchForwarder {
    rctx: Arc<Context>,
    expr: BoxEval,
    defuse: SuperDefuse,
    eq: Compare,
    cases: Vec<ExprCase>,
    nroutes: usize,
    default_route: Option<usize>,
    none_route: Option<usize>,
    null_route: Option<usize>,
}

impl ExprSwitchForwarder {
    /// Go's `AddCase`, but for the route the router adds next.
    fn add_case(&mut self, val: Option<&superdb::Value>) -> Result<()> {
        let r = self.nroutes;
        self.nroutes += 1;
        let Some(val) = val else {
            self.default_route = Some(r);
            return Ok(());
        };
        // A case's value is unwrapped as values are (see forward), so a
        // case of a some matches its payload as a some value does.
        let v = value_under(val);
        if matches!(v, superdb::Value::None | superdb::Value::Option(_, None)) {
            // Any none, an option's or not, matches a case of a none, as
            // none equals only none.  Only the first such case receives
            // them.
            self.none_route.get_or_insert(r);
            return Ok(());
        }
        let v = match v {
            superdb::Value::Option(_, Some(v)) => value_under(v),
            v => v,
        };
        if matches!(v, superdb::Value::Null) {
            // Unlike with ==, under which null equals nothing, a null
            // matches a case of a null (as with SQL's IS NOT DISTINCT
            // FROM).  Only the first such case receives them.
            self.null_route.get_or_insert(r);
            return Ok(());
        }
        let sctx = &self.rctx.sctx;
        let typ = v
            .try_typ(sctx)
            .map_err(|e| Error::new(format!("switch case: {e}")))?;
        let body = superdb_vector::types::encode_value(v);
        let val = Const::from_value(sctx, &typ, &body, 1).any.clone();
        self.cases.push(ExprCase { val, route: r });
        Ok(())
    }

    /// Go's `specialRoute`: true if `vec` is a vector of nones, nulls or
    /// errors, with the route of the none or null case for its values,
    /// which is `None` if there's no such case.
    fn special_route(&self, vec: &Any) -> (Option<usize>, bool) {
        match vec.kind() {
            Kind::None => (self.none_route, true),
            Kind::Null => (self.null_route, true),
            Kind::Error => (None, true),
            _ => (None, false),
        }
    }
}

/// Go's `Value.Under`: `v` without its named, ref, union and super
/// wrappers.  (Options stay.)
fn value_under(mut v: &superdb::Value) -> &superdb::Value {
    use superdb::Value;
    loop {
        v = match v {
            Value::Union(_, x) | Value::Named(_, x) | Value::Ref(_, x) | Value::Super(_, x, _) => x,
            _ => return v,
        }
    }
}

impl Forwarder for ExprSwitchForwarder {
    fn forward(&mut self, vec: Any, routes: &mut Routes) -> bool {
        let n = vec.len();
        if n == 0 {
            return true;
        }
        // Super values (e.g., fused elements of an unnested array) are
        // defused, options are unwrapped to match cases of their payloads,
        // and unions are ripped to match cases of their underlying values.
        let e = self.expr.eval(&vec);
        let e = unwrap_options(&self.defuse.eval(&e));
        let expr_vec = apply_all(APPLY_RIP_UNIONS, |vecs| vecs[0].clone(), vec![e]);
        // The slots of each route.
        let mut indexes: Vec<Vec<u32>> = vec![Vec::new(); routes.len()];
        // Options have been unwrapped, so each none is in a none vector,
        // each null in a vector of kind null, and each error in a vector of
        // kind error, which is expr_vec or one of its values if it's a
        // Dynamic.  None of these equals any other case under ==, so
        // they're routed without comparing: a none or null to its own case
        // and otherwise to the default route.
        let mut skip = vec![false; n as usize];
        let mut nskip = 0usize;
        let mut routed = vec![false; n as usize];
        if let Any::Dynamic(d) = &expr_vec {
            let special: Vec<_> = d.values.iter().map(|v| self.special_route(v)).collect();
            if special.iter().any(|s| s.1) {
                for (i, &tag) in d.tags.iter().enumerate() {
                    let (route, is_special) = special[tag as usize];
                    if is_special {
                        skip[i] = true;
                        nskip += 1;
                        if let Some(r) = route {
                            indexes[r].push(i as u32);
                            routed[i] = true;
                        }
                    }
                }
            }
        } else if let (route, true) = self.special_route(&expr_vec) {
            skip.fill(true);
            nskip = n as usize;
            if let Some(r) = route {
                indexes[r] = (0..n).collect();
                routed.fill(true);
            }
        }
        // A value goes to the first case it equals, and to the default
        // route if it equals none of them.
        for c in &self.cases {
            if nskip == n as usize {
                break;
            }
            let case = Const::new(c.val.clone(), n).into();
            let eq = &mut self.eq;
            let eq = apply_all(
                APPLY_RIP_UNIONS,
                |vecs| eq.compare(&vecs[0], &vecs[1]),
                vec![expr_vec.clone(), case],
            );
            let trues: Vec<u32> = bool_mask(&eq)
                .into_iter()
                .filter(|&k| !skip[k as usize])
                .collect();
            if trues.is_empty() {
                continue;
            }
            for &k in &trues {
                skip[k as usize] = true;
                routed[k as usize] = true;
            }
            nskip += trues.len();
            indexes[c.route] = trues;
        }
        if let Some(r) = self.default_route {
            let rest: Vec<u32> = (0..n).filter(|&k| !routed[k as usize]).collect();
            if !rest.is_empty() {
                indexes[r] = rest;
            }
        }
        // Go sends in the random order of a map; here, in route order.
        for (r, index) in indexes.into_iter().enumerate() {
            if index.is_empty() {
                continue;
            }
            let out = if index.len() == n as usize {
                vec.clone()
            } else {
                superdb_vector::pick(&vec, &index)
            };
            if !routes.send(r, Ok(Some(out))) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use superdb::Value;
    use superdb_vector::{Dynamic, Null, stitch_vec};

    use super::*;
    use crate::expr::This;
    use crate::op::testing::*;
    use crate::vio::Puller;

    fn nullable(v: &[i64]) -> Any {
        let tags: Vec<u32> = v.iter().map(|&x| u32::from(x == i64::MIN)).collect();
        let vals: Vec<i64> = v.iter().copied().filter(|&x| x != i64::MIN).collect();
        let nulls = tags.iter().filter(|&&t| t == 1).count() as u32;
        stitch_vec(&Dynamic::new(tags, vec![ints(&vals), Null::new(nulls).into()]).into())
    }

    /// Runs a switch on `this` with `cases` over `input`, pulling every
    /// route at once, and returns each route's values.
    fn run(cases: &[Option<Value>], input: Vec<Any>) -> Vec<Vec<i64>> {
        let rctx = rctx();
        let s = ExprSwitch::new(
            &rctx,
            &StreamCount::new(),
            Streams::boxed(vec![input]),
            Box::new(This),
        );
        let routes: Vec<Route> = cases
            .iter()
            .map(|c| s.add_case(c.as_ref()).unwrap())
            .collect();
        let threads: Vec<_> = routes
            .into_iter()
            .map(|mut r| std::thread::spawn(move || drain(&mut r).unwrap()))
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    }

    /// Each value goes to the first case it equals, a null to the first
    /// null case, and the rest to the default.
    #[test]
    fn routes() {
        within(10, || {
            let n = i64::MIN;
            let got = run(
                &[
                    Some(Value::Int64(1)),
                    None,
                    Some(Value::Null),
                    Some(Value::Int64(1)),
                    Some(Value::Null),
                    Some(Value::Uint8(2)),
                ],
                vec![nullable(&[1, 2, n, 3, 1]), ints(&[4, 2])],
            );
            assert_eq!(
                got,
                [vec![1, 1], vec![3, 4], vec![n], vec![], vec![], vec![2, 2]]
            );
        });
    }

    /// Without a default, unmatched values go nowhere; without a null
    /// case, nulls go to the default.
    #[test]
    fn no_default() {
        within(10, || {
            let n = i64::MIN;
            let got = run(&[Some(Value::Int64(5))], vec![nullable(&[5, n, 6])]);
            assert_eq!(got, [vec![5]]);
            let got = run(&[Some(Value::Int64(5)), None], vec![nullable(&[5, n, 6])]);
            assert_eq!(got, [vec![5], vec![n, 6]]);
        });
    }

    /// A case value whose type can't be compared with the values matches
    /// none of them rather than failing.
    #[test]
    fn incomparable() {
        within(10, || {
            let got = run(
                &[Some(Value::String("a".into())), None],
                vec![ints(&[1, 2])],
            );
            assert_eq!(got, [vec![], vec![1, 2]]);
        });
    }

    #[test]
    fn case_errors() {
        let rctx = rctx();
        let s = ExprSwitch::new(
            &rctx,
            &StreamCount::new(),
            Streams::boxed(vec![]),
            Box::new(This),
        );
        let mut r = s.add_case(Some(&Value::Int64(1))).unwrap();
        assert!(r.pull(false).unwrap().is_none());
    }
}
