//! The matcher: which positions of `T` the JSON value being read can be,
//! as a state per open object or array, with transitions cached like a
//! regular expression's DFA.
//!
//! A *candidate* is a record, map or array position of `T` (a plan) that
//! the open object or array may be a value of, with the *path* to it from
//! the position its value goes in (the steps through named types, options
//! and union members, which is how the union is an alternation) and the
//! index of its parent: the candidate of the enclosing object or array
//! whose field, entry or element it is.  A record candidate also counts
//! the required fields seen.  A *state* is the list of candidates of an
//! object or array, interned, so a transition is computed once per state
//! and event and then looked up:
//!
//! * a key moves an object's candidates to the state after it, dropping
//!   the records that don't have the field (see [`Matcher::key`]); the
//!   value that follows goes in each candidate's field or map value;
//! * a value's first event (a scalar, or the start of an object or array)
//!   drops the candidates whose position can't take it and, for a scalar,
//!   gives the path to the leaf it goes in, or, for an object or array,
//!   the state of its candidates (see [`Matcher::val`]);
//! * the end of an object drops the records missing a required field
//!   (see [`Matcher::end`]), and the end of an object or array drops the
//!   candidates of the enclosing one that it has no candidate for (see
//!   [`Matcher::mask`]).
//!
//! If a state has no candidates, the value fits nowhere in `T`.

use std::collections::HashMap;
use std::rc::Rc;

use super::plan::{E_NULL, E_OBJ, EVENTS, NONE, Plan, PlanId, Plans};

/// A state's index in [`Matcher::states`].
pub(super) type StateId = u32;

/// A path's index in [`Matcher::paths`].
pub(super) type PathId = u32;

/// The state of the root, whose one candidate is `T`'s position.
pub(super) const ROOT: StateId = 0;

/// No state: the value fits nowhere.
pub(super) const DEAD: u32 = u32::MAX - 1;

/// The field of a map candidate's key (whose value is the map's value).
pub(super) const MAP_ENTRY: u32 = u32::MAX;

/// The most states the matcher keeps between rows: on input whose keys
/// keep changing order it would otherwise grow without bound.
const MAX_STATES: usize = 1 << 16;

/// A step of a path from a position to the position a value goes in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Step {
    /// Into a named type.
    Named,
    /// Into an option's some.
    Some,
    /// An option's none (the last step).
    None,
    /// Into a union's member of this tag.
    Member(u32),
}

/// A candidate position of an object or array.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Cand {
    /// The record, map or array plan, or [`NONE`] for the root.
    pub pos: PlanId,
    pub path: PathId,
    /// The index of the parent candidate in its state.
    pub parent: u16,
    /// The required fields seen (of a record).
    pub nreq: u16,
}

pub(super) struct State {
    pub cands: Box<[Cand]>,
    pub obj: bool,
    /// The last key's symbol and transition, which predict the next key.
    pred: (u32, u32),
    keys: HashMap<u32, u32>,
    /// The transitions of an element of an array, or of the root's value.
    vals: [u32; EVENTS],
    end: u32,
    /// The state after the end of a child whose end state is the first.
    masks: Vec<(StateId, StateId)>,
}

/// The transition of a key.
pub(super) struct KeyT {
    pub next: StateId,
    /// The position of the key's value and the record field (or
    /// [`MAP_ENTRY`]) of each candidate of `next`.
    slots: Box<[PlanId]>,
    pub fields: Box<[u32]>,
    vals: [u32; EVENTS],
}

/// The transition of a value's first event.
pub(super) struct ValT {
    /// The candidates of the enclosing object or array that can take the
    /// value.
    pub next: StateId,
    /// For a scalar, the path from each candidate's position for the value
    /// to the leaf (or none) it goes in.
    pub acts: Box<[(PathId, PlanId)]>,
    /// For an object or array, the state of its candidates.
    pub child: StateId,
}

pub(super) struct Matcher {
    pub states: Vec<State>,
    keyts: Vec<KeyT>,
    valts: Vec<ValT>,
    intern: HashMap<(bool, Box<[Cand]>), StateId>,
    pub paths: Vec<Box<[Step]>>,
    path_ids: HashMap<Box<[Step]>, PathId>,
    exps: HashMap<(PlanId, u8), Expansion>,
}

/// The positions a value whose first event is a given one can take from a
/// position: the path to each and its plan.
type Expansion = Rc<[(PathId, PlanId)]>;

impl Matcher {
    pub(super) fn new() -> Matcher {
        let mut m = Matcher {
            states: Vec::new(),
            keyts: Vec::new(),
            valts: Vec::new(),
            intern: HashMap::new(),
            paths: Vec::new(),
            path_ids: HashMap::new(),
            exps: HashMap::new(),
        };
        m.reset();
        m
    }

    /// Forgets the states and transitions, if there are too many.  Called
    /// between rows, when no state is in use.
    pub(super) fn trim(&mut self) {
        if self.states.len() > MAX_STATES {
            self.reset();
        }
    }

    fn reset(&mut self) {
        self.states.clear();
        self.keyts.clear();
        self.valts.clear();
        self.intern.clear();
        let root = Cand {
            pos: NONE,
            path: 0,
            parent: 0,
            nreq: 0,
        };
        self.state(false, vec![root]);
        if self.paths.is_empty() {
            self.path(&[]);
        }
    }

    #[inline]
    pub(super) fn get(&self, s: StateId) -> &State {
        &self.states[s as usize]
    }

    #[inline]
    pub(super) fn keyt(&self, k: u32) -> &KeyT {
        &self.keyts[k as usize]
    }

    #[inline]
    pub(super) fn valt(&self, v: u32) -> &ValT {
        &self.valts[v as usize]
    }

    fn path(&mut self, steps: &[Step]) -> PathId {
        if let Some(&p) = self.path_ids.get(steps) {
            return p;
        }
        let p = self.paths.len() as PathId;
        self.paths.push(steps.into());
        self.path_ids.insert(steps.into(), p);
        p
    }

    /// The state of `cands` (of an object if `obj`), or [`DEAD`] if there
    /// are none.
    fn state(&mut self, obj: bool, cands: Vec<Cand>) -> StateId {
        if cands.is_empty() {
            return DEAD;
        }
        let key = (obj, cands.into_boxed_slice());
        if let Some(&s) = self.intern.get(&key) {
            return s;
        }
        let s = self.states.len() as StateId;
        self.states.push(State {
            cands: key.1.clone(),
            obj,
            pred: (NONE, NONE),
            keys: HashMap::new(),
            vals: [NONE; EVENTS],
            end: NONE,
            masks: Vec::new(),
        });
        self.intern.insert(key, s);
        s
    }

    /// The state of the one candidate `pos` with path `path` (of an
    /// object if `obj`), whose parent is the first candidate.
    pub(super) fn single(&mut self, obj: bool, pos: PlanId, path: PathId) -> StateId {
        self.state(
            obj,
            vec![Cand {
                pos,
                path,
                parent: 0,
                nreq: 0,
            }],
        )
    }

    /// The positions a value whose first event is `e` goes in from the
    /// position `slot`, and the path to each: a leaf of `e`'s kind (or
    /// [`NONE`], for null as an option's none), or a record, map or array
    /// for an object or array.
    pub(super) fn expand(&mut self, plans: &Plans, slot: PlanId, e: u8) -> Rc<[(PathId, PlanId)]> {
        if let Some(x) = self.exps.get(&(slot, e)) {
            return x.clone();
        }
        let mut out = Vec::new();
        let mut steps = Vec::new();
        let mut chain = Vec::new();
        self.walk(plans, slot, e, &mut steps, &mut chain, &mut out);
        let x: Rc<[(PathId, PlanId)]> = out.into();
        self.exps.insert((slot, e), x.clone());
        x
    }

    fn walk(
        &mut self,
        plans: &Plans,
        p: PlanId,
        e: u8,
        steps: &mut Vec<Step>,
        chain: &mut Vec<PlanId>,
        out: &mut Vec<(PathId, PlanId)>,
    ) {
        // A cycle of named types, options and unions with no container in
        // it has no values.
        if chain.contains(&p) {
            return;
        }
        chain.push(p);
        match plans.get(p) {
            Plan::Named { inner, .. } => {
                if e != E_NULL {
                    steps.push(Step::Named);
                    self.walk(plans, *inner, e, steps, chain, out);
                    steps.pop();
                }
            }
            Plan::Option {
                inner,
                null_is_none,
                ..
            } => {
                if e == E_NULL && *null_is_none {
                    steps.push(Step::None);
                    out.push((self.path(steps), NONE));
                    steps.pop();
                } else {
                    steps.push(Step::Some);
                    self.walk(plans, *inner, e, steps, chain, out);
                    steps.pop();
                }
            }
            Plan::Union {
                members,
                null_member,
                closed,
                ..
            } => {
                for (i, &m) in members.iter().enumerate() {
                    let ok = if e == E_NULL {
                        *null_member == Some(i as u32)
                    } else {
                        !closed[i]
                    };
                    if ok {
                        steps.push(Step::Member(i as u32));
                        self.walk(plans, m, e, steps, chain, out);
                        steps.pop();
                    }
                }
            }
            Plan::Leaf { kind, .. } => {
                if *kind == Some(e) {
                    out.push((self.path(steps), p));
                }
            }
            Plan::Record { .. } => {
                if e == E_OBJ {
                    out.push((self.path(steps), p));
                }
            }
            Plan::Map { string_keys, .. } => {
                if e == E_OBJ && *string_keys {
                    out.push((self.path(steps), p));
                }
            }
            Plan::Array { .. } => {
                if e == super::plan::E_ARR {
                    out.push((self.path(steps), p));
                }
            }
        }
        chain.pop();
    }

    /// The transition of the key `raw` in state `s`: its symbol and the
    /// [`KeyT`] (or [`DEAD`]).  The key that followed last time in `s` is
    /// tried first, which spares the hash of the key.
    #[inline]
    pub(super) fn key_raw(&mut self, plans: &Plans, s: StateId, raw: &[u8]) -> (u32, u32) {
        let (sym, k) = self.states[s as usize].pred;
        if sym != NONE && *plans.names[sym as usize] == *raw {
            return (sym, k);
        }
        let sym = plans.sym(raw);
        (sym, self.key(plans, s, sym))
    }

    /// The transition of the key of symbol `sym` (or [`NONE`]) in state
    /// `s`.
    pub(super) fn key(&mut self, plans: &Plans, s: StateId, sym: u32) -> u32 {
        let state = &self.states[s as usize];
        if state.pred.0 == sym && sym != NONE {
            return state.pred.1;
        }
        let k = match state.keys.get(&sym) {
            Some(&k) => k,
            None => {
                let k = self.make_key(plans, s, sym);
                self.states[s as usize].keys.insert(sym, k);
                k
            }
        };
        if sym != NONE {
            self.states[s as usize].pred = (sym, k);
        }
        k
    }

    fn make_key(&mut self, plans: &Plans, s: StateId, sym: u32) -> u32 {
        let mut cands = Vec::new();
        let mut slots = Vec::new();
        let mut fields = Vec::new();
        for c in self.states[s as usize].cands.iter() {
            match plans.get(c.pos) {
                Plan::Record {
                    fields: fs,
                    by_sym,
                    optional,
                    ..
                } => {
                    let Some(&f) = by_sym.get(&sym) else {
                        continue;
                    };
                    cands.push(Cand {
                        nreq: c.nreq + u16::from(!optional[f as usize]),
                        ..*c
                    });
                    slots.push(fs[f as usize]);
                    fields.push(f);
                }
                Plan::Map { val, .. } => {
                    cands.push(*c);
                    slots.push(*val);
                    fields.push(MAP_ENTRY);
                }
                _ => unreachable!("a key of an array"),
            }
        }
        let next = self.state(true, cands);
        if next == DEAD {
            return DEAD;
        }
        self.keyts.push(KeyT {
            next,
            slots: slots.into(),
            fields: fields.into(),
            vals: [NONE; EVENTS],
        });
        (self.keyts.len() - 1) as u32
    }

    /// The transition of a value whose first event is `e` after the key
    /// transition `k`.
    #[inline]
    pub(super) fn val_after_key(&mut self, plans: &Plans, k: u32, e: u8) -> u32 {
        let v = self.keyts[k as usize].vals[e as usize];
        if v != NONE {
            return v;
        }
        let kt = &self.keyts[k as usize];
        let (next, slots) = (kt.next, kt.slots.clone());
        let v = self.make_val(plans, next, &slots, e);
        self.keyts[k as usize].vals[e as usize] = v;
        v
    }

    /// The transition of an element of the array (or the value of the
    /// root) of state `s` whose first event is `e`.
    #[inline]
    pub(super) fn val_in(&mut self, plans: &Plans, s: StateId, e: u8) -> u32 {
        let v = self.states[s as usize].vals[e as usize];
        if v != NONE {
            return v;
        }
        let slots: Box<[PlanId]> = self.states[s as usize]
            .cands
            .iter()
            .map(|c| match c.pos {
                NONE => 0,
                pos => match plans.get(pos) {
                    Plan::Array { elem, .. } => *elem,
                    _ => unreachable!("an element of an object"),
                },
            })
            .collect();
        let v = self.make_val(plans, s, &slots, e);
        self.states[s as usize].vals[e as usize] = v;
        v
    }

    fn make_val(&mut self, plans: &Plans, s: StateId, slots: &[PlanId], e: u8) -> u32 {
        let scalar = e < E_OBJ;
        let mut keep = Vec::new();
        let mut acts = Vec::new();
        let mut child = Vec::new();
        for (i, &slot) in slots.iter().enumerate() {
            let x = self.expand(plans, slot, e);
            if x.is_empty() {
                continue;
            }
            let parent = keep.len() as u16;
            keep.push(self.states[s as usize].cands[i]);
            if scalar {
                // At most one, since the type isn't ambiguous.
                acts.push(x[0]);
            } else {
                child.extend(x.iter().map(|&(path, pos)| Cand {
                    pos,
                    path,
                    parent,
                    nreq: 0,
                }));
            }
        }
        let obj = self.states[s as usize].obj;
        let next = self.state(obj, keep);
        if next == DEAD {
            return DEAD;
        }
        let child = if scalar {
            NONE
        } else {
            self.state(e == E_OBJ, child)
        };
        self.valts.push(ValT {
            next,
            acts: acts.into(),
            child,
        });
        (self.valts.len() - 1) as u32
    }

    /// The candidates of the object or array of state `s` that its end
    /// leaves: the records with all their required fields (or [`DEAD`]).
    #[inline]
    pub(super) fn end(&mut self, plans: &Plans, s: StateId) -> StateId {
        let e = self.states[s as usize].end;
        if e != NONE {
            return e;
        }
        let state = &self.states[s as usize];
        let obj = state.obj;
        let cands: Vec<Cand> = state
            .cands
            .iter()
            .filter(|c| match plans.get(c.pos) {
                Plan::Record { required, .. } => c.nreq == *required,
                _ => true,
            })
            .copied()
            .collect();
        let e = self.state(obj, cands);
        self.states[s as usize].end = e;
        e
    }

    /// The candidates of state `s` that the end state `child` of the object
    /// or array that is their value has candidates for.
    #[inline]
    pub(super) fn mask(&mut self, s: StateId, child: StateId) -> StateId {
        let state = &self.states[s as usize];
        let n = state.cands.len();
        if n == 1 {
            return s;
        }
        if let Some(&(_, m)) = state.masks.iter().find(|(c, _)| *c == child) {
            return m;
        }
        let mut live = vec![false; n];
        for c in self.states[child as usize].cands.iter() {
            live[c.parent as usize] = true;
        }
        let state = &self.states[s as usize];
        let obj = state.obj;
        let cands: Vec<Cand> = state
            .cands
            .iter()
            .zip(&live)
            .filter(|(_, l)| **l)
            .map(|(c, _)| *c)
            .collect();
        let m = if cands.len() == n {
            s
        } else {
            self.state(obj, cands)
        };
        self.states[s as usize].masks.push((child, m));
        m
    }
}
