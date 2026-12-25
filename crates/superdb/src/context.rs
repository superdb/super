//! The type context, which interns types and gives them type IDs.
//!
//! Go source: `context.go` in the root package (`Context` and the methods
//! that look up, translate, and decode types).  The typedefs tables it
//! builds and maps are in `typedefs.rs`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockWriteGuard};
use std::thread::ThreadId;

use crate::error::{Error, Result};
use crate::identity::Identity;
use crate::typedefs::{
    CompId, TypeDefs, TypeDefsBuilder, MAX_ENUM_SYMBOLS, MAX_FUSED_TYPE_DEPTH, MAX_RECORD_FIELDS,
    MAX_UNION_TYPES, TYPEDEF_ARRAY, TYPEDEF_ERROR, TYPEDEF_OPTION, TYPEDEF_RECORD, TYPEDEF_SET,
    TYPEDEF_SUPER,
};
use crate::types::{
    compare_types, flatten, hash_parts, Field, Interned, Kind, NamedType, Primitive, Type,
    FIRST_COMPLEX_ID,
};
use crate::typevalue::{
    encode_type_value, may_have_scopes, TV_ARRAY, TV_DECIMAL, TV_ENUM, TV_ERROR, TV_MAP,
    TV_NAME_DEF, TV_NAME_REF, TV_OPTION, TV_RECORD, TV_REF, TV_SET, TV_SUPER, TV_UNION,
};
use crate::varint::Cursor;

/// The error for a type value nested more than `MAX_FUSED_TYPE_DEPTH` deep.
pub const TYPE_TOO_DEEP: &str = "type value nested too deeply";

/// The most translations a context caches (see [`Context::translate_type`]).
pub(crate) const MAX_TRANSLATED: usize = 4096;

/// Go's `MaxDecimalPrecision`.
pub const MAX_DECIMAL_PRECISION: u64 = 38;

/// The serial number of the next context (or of a context after a reset),
/// which identifies the context of a type.  Serial numbers aren't reused.
static NEXT_SERIAL: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
thread_local! {
    /// The number of contexts the thread has created.
    static CREATED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Returns the number of contexts the calling thread has created.
#[cfg(test)]
pub(crate) fn contexts_created() -> u64 {
    CREATED.with(|n| n.get())
}

fn next_serial() -> u64 {
    NEXT_SERIAL.fetch_add(1, Ordering::Relaxed)
}

/// A check that a thread may bind a new name (see [`with_declare_check`]).
pub type DeclareCheck = std::rc::Rc<dyn Fn() -> Result<()>>;

thread_local! {
    /// The calling thread's [`DeclareCheck`], if any, and its context.
    static DECLARE_CHECK: std::cell::RefCell<Option<(Context, DeclareCheck)>> =
        const { std::cell::RefCell::new(None) };
}

/// Calls `f` with `check` called each time the calling thread is about to
/// declare a named type in `sctx` whose name isn't bound there (see
/// [`Context::declare_type_named`]): if the check fails, the declaration
/// fails with its error, before anything is declared.  Binding a name is
/// the one thing a context does whose order matters to what readers of it
/// see, since a name's first binding stands and a different one is an
/// error, so threads that decode the parts of one input into a context at
/// once can use this to bind names in the input's order.  The check is
/// called while the thread holds the context's binder, so it must not use
/// the context or wait for other threads that may.
pub fn with_declare_check<R>(sctx: &Context, check: DeclareCheck, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<(Context, DeclareCheck)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let old = self.0.take();
            DECLARE_CHECK.with(|c| *c.borrow_mut() = old);
        }
    }
    let new = Some((sctx.clone(), check));
    let _restore = Restore(DECLARE_CHECK.with(|c| c.replace(new)));
    f()
}

/// Runs the calling thread's [`DeclareCheck`] for `sctx`, if it has one.
fn declare_check(sctx: &Context) -> Result<()> {
    let check = DECLARE_CHECK.with(|c| match &*c.borrow() {
        Some((ctx, check)) if Context::ptr_eq(ctx, sctx) => Some(check.clone()),
        _ => None,
    });
    match check {
        Some(check) => check(),
        None => Ok(()),
    }
}

/// A type context (Go's `super.Context`), which manages the transitive
/// closure of a set of types so that each distinct type is one [`Type`]
/// with one type ID.  Types of one context are compared by their IDs.
///
/// A complex type's ID is its ID in the context's typedefs table (see
/// [`Context::type_defs_snapshot`]), so IDs are assigned from
/// [`FIRST_COMPLEX_ID`] up in the order the types are first looked up, and
/// looking up a type looks up the types it refers to first.  A name is bound
/// to one type in a context (see [`Context::lookup_type_named`]).
///
/// The lookup methods accept types from other contexts (e.g., the field
/// types of a record from another context), which they translate into this
/// one (see [`Context::translate_type`]) so a type refers only to types of
/// its own context.
///
/// Cloning a context clones a reference to it (Go's `*super.Context`).  A
/// context is safe for concurrent use.  Types outlive their context.
///
/// A thread declares and binds named types while it holds the context's
/// *binder*, a reentrant lock that other threads defining or looking up
/// named types wait for, so a thread never sees another thread's unbound
/// named type.  A thread holds the binder from when it declares a named
/// type (see [`Context::declare_type_named`]) until it binds it or drops
/// its [`NamedPatch`].  If defining a named type fails (e.g., decoding a
/// malformed or conflicting type value), the names declared for it are
/// forgotten, so a later valid definition of the same names succeeds.  (Go lets threads interleave, so concurrent
/// definitions of mutually recursive types from different roots can fail
/// spuriously or deadlock, and binds the names of a failed definition to
/// `missing` for good; see port/DIVERGENCES.md.)
#[derive(Clone)]
pub struct Context(Arc<Inner>);

struct Inner {
    /// The serial number of the types of the context since its last reset.
    serial: AtomicU64,
    state: RwLock<State>,
    binder: Mutex<Binder>,
    binder_free: Condvar,
}

/// The state of a context's binder (see [`Context`]).
#[derive(Default)]
struct Binder {
    /// The thread holding the binder.
    owner: Option<ThreadId>,
    /// The number of scopes the owner has entered plus the number of named
    /// types it has declared and not bound.
    depth: usize,
    /// The named types the owner has declared, and the positions of their
    /// typedefs' inner type IDs, since it took the binder.
    declared: Vec<(Arc<NamedType>, usize)>,
}

/// A named type declared with [`Context::declare_type_named`] and not yet
/// bound, which [`Context::bind_type_named`] binds.  The thread that
/// declared it holds its context's binder until it's bound (see
/// [`Context`]), so it can't be sent to another thread.  Dropping it
/// unbound forgets the name, and those declared after it, and frees the
/// binder.
pub struct NamedPatch {
    sctx: Context,
    named: Arc<NamedType>,
    off: usize,
    /// The position of the named type among those the thread declared
    /// (see [`Context::declared_at`]).
    at: usize,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl NamedPatch {
    /// Returns the declared named type.
    pub fn named(&self) -> &Arc<NamedType> {
        &self.named
    }
}

impl fmt::Debug for NamedPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NamedPatch")
            .field("name", &self.named.name())
            .finish()
    }
}

impl Drop for NamedPatch {
    fn drop(&mut self) {
        if self.named.try_inner().is_some() {
            // Bound, or forgotten already.
            return;
        }
        if let Some(at) = self.sctx.declared_at(&self.named, self.at) {
            self.sctx.retract_from(at);
        }
    }
}

/// A scope in which the calling thread holds its context's binder (see
/// [`Context::binder_scope`]).
pub(crate) struct BinderScope<'a> {
    sctx: &'a Context,
}

impl Drop for BinderScope<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Forget the names declared since the binder was taken and free
            // it, so other threads don't wait forever.  (An outer scope of
            // the same panic finds it freed already.)
            if self.sctx.binder().owner != Some(std::thread::current().id()) {
                return;
            }
            self.sctx.retract_from(0);
            let mut b = self.sctx.binder();
            *b = Binder::default();
            self.sctx.0.binder_free.notify_all();
        } else {
            self.sctx.leave_binder();
        }
    }
}

#[derive(Default)]
struct State {
    /// The type with each complex type ID, or `None` for a typedef that has
    /// no type (e.g., a record type with duplicate fields).
    by_id: Vec<Option<Type>>,
    typedefs: TypeDefsBuilder,
    /// The global named types.
    named: HashMap<String, Arc<NamedType>>,
    /// The other named types, by scope.
    scopes: HashMap<Arc<str>, Scope>,
    string_err: Option<Type>,
    /// The translation of each type of another context that's been
    /// translated, by the other context's serial number and the type's ID
    /// there.  (Go doesn't cache translations; see translate_type.)
    translated: HashMap<(u64, u32), Type>,
    /// The types of type values decoded that contain types in scopes, which
    /// may take hashing to decode.
    scoped_values: HashMap<Vec<u8>, Type>,
}

/// The types of a scope.
struct Scope {
    /// The ID of the scope's entry in the typedefs table.
    id: u32,
    families: HashMap<String, Family>,
}

/// The types with one scope and name.
#[derive(Default)]
struct Family {
    /// The bound types, by the type IDs of their inner types.
    by_inner: HashMap<u32, Arc<NamedType>>,
    /// The types, bound or not.
    by_identity: HashMap<Identity, Arc<NamedType>>,
}

impl State {
    fn family(&self, scope: &str, name: &str) -> Option<&Family> {
        self.scopes.get(scope)?.families.get(name)
    }

    fn family_mut(&mut self, scope: &str, name: &str) -> Option<&mut Family> {
        self.scopes.get_mut(scope)?.families.get_mut(name)
    }

    fn get(&self, id: u32) -> Option<&Type> {
        self.by_id
            .get((id - FIRST_COMPLEX_ID) as usize)
            .and_then(|t| t.as_ref())
    }

    fn put(&mut self, id: u32, t: Type) {
        let k = (id - FIRST_COMPLEX_ID) as usize;
        if self.by_id.len() <= k {
            self.by_id.resize(k + 1, None);
        }
        self.by_id[k] = Some(t);
    }
}

impl Default for Context {
    fn default() -> Self {
        Context::new()
    }
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Context({} types)", self.n_types())
    }
}

/// The hash of a complex type of kind `kind` whose parts `f` hashes.
fn kind_hash(kind: Kind, f: impl FnOnce(&mut std::collections::hash_map::DefaultHasher)) -> u64 {
    hash_parts(|h| {
        h.write_u8(kind as u8);
        f(h);
    })
}

/// Go's `CheckDecimal`.
pub fn check_decimal(precision: u64, scale: u64) -> Result<()> {
    if !(1..=MAX_DECIMAL_PRECISION).contains(&precision) {
        return Err(Error::msg(format!(
            "decimal precision {precision} out of range [1,{MAX_DECIMAL_PRECISION}]"
        )));
    }
    if scale > precision {
        return Err(Error::msg(format!(
            "decimal scale {scale} out of range [0,{precision}]"
        )));
    }
    Ok(())
}

/// Go's `HasAny`: true if `t` contains `any` outside the body of a named
/// type.  Each part of `t` is walked once, since types share their parts
/// (a type whose parts are shared at each level has exponentially many
/// paths through it).
pub fn has_any(t: &Type) -> bool {
    some_part(t, &mut HashSet::new(), &|t| match t {
        Type::Primitive(p) => Some(*p == Primitive::Any),
        Type::Enum(_) | Type::Named(_) | Type::Decimal(_) => Some(false),
        _ => None,
    })
}

/// Go's `containsSuper`.  (See [`has_any`].)
fn contains_super(t: &Type) -> bool {
    some_part(t, &mut HashSet::new(), &|t| match t {
        // super(all) is the any type: each value carries its own type, so
        // it doesn't describe structure that the named barrier protects.
        Type::Super(t) => Some(**t != Type::ALL),
        Type::Record(_)
        | Type::Union(_)
        | Type::Array(_)
        | Type::Set(_)
        | Type::Error(_)
        | Type::Option(_)
        | Type::Map(_) => None,
        _ => Some(false),
    })
}

/// True if `leaf` is true for a part of `t`, walking each part once: `leaf`
/// returns whether a part is true, or `None` to look at the part's own
/// parts.  `seen` holds the parts already walked, which weren't true.
fn some_part(
    t: &Type,
    seen: &mut HashSet<(Option<u64>, u32)>,
    leaf: &dyn Fn(&Type) -> Option<bool>,
) -> bool {
    if let Some(b) = leaf(t) {
        return b;
    }
    if !seen.insert((t.ctx(), t.type_id())) {
        return false;
    }
    crate::stack::grow(|| match t {
        Type::Record(fields) => fields.iter().any(|f| some_part(&f.ty, seen, leaf)),
        Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Option(t) | Type::Super(t) => {
            some_part(t, seen, leaf)
        }
        Type::Map(kv) => some_part(&kv.0, seen, leaf) || some_part(&kv.1, seen, leaf),
        Type::Union(types) => types.iter().any(|t| some_part(t, seen, leaf)),
        Type::Ref(r) => some_part(&r.1, seen, leaf),
        _ => false,
    })
}

/// Go's `namedCycle`: true if binding `named` to `inner` would make a cycle
/// of named types with no other type between them.
fn named_cycle(named: &NamedType, inner: &Type) -> bool {
    let mut inner = inner;
    loop {
        let Type::Named(next) = inner else {
            return false;
        };
        if std::ptr::eq(&**next, named) {
            return true;
        }
        // The chain ends in a type that isn't named.  (Following it would
        // take time quadratic in the length of a chain of named types bound
        // one by one.)
        if next.is_grounded() {
            return false;
        }
        match next.try_inner() {
            None => return false,
            Some(t) => inner = t,
        }
    }
}

impl Context {
    /// Returns a new, empty context (Go's `NewContext`).
    pub fn new() -> Context {
        #[cfg(test)]
        CREATED.with(|n| n.set(n.get() + 1));
        Context(Arc::new(Inner {
            serial: AtomicU64::new(next_serial()),
            state: RwLock::new(State::default()),
            binder: Mutex::new(Binder::default()),
            binder_free: Condvar::new(),
        }))
    }

    fn binder(&self) -> MutexGuard<'_, Binder> {
        self.0.binder.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes the binder for the calling thread, waiting for another thread
    /// to free it, or enters another scope of it.
    fn enter_binder(&self) {
        let me = std::thread::current().id();
        let mut b = self.binder();
        loop {
            match b.owner {
                None => {
                    b.owner = Some(me);
                    b.depth = 1;
                    return;
                }
                Some(owner) if owner == me => {
                    b.depth += 1;
                    return;
                }
                Some(_) => {
                    b = self
                        .0
                        .binder_free
                        .wait(b)
                        .unwrap_or_else(|e| e.into_inner())
                }
            }
        }
    }

    /// Leaves a scope of the binder, freeing it after the last one.
    fn leave_binder(&self) {
        let mut b = self.binder();
        if b.owner != Some(std::thread::current().id()) {
            panic!("type binding protocol violation: a named type is bound by another thread than the one that declared it");
        }
        b.depth -= 1;
        if b.depth == 0 {
            *b = Binder::default();
            self.0.binder_free.notify_all();
        }
    }

    /// Returns a scope in which the calling thread holds the binder.
    pub(crate) fn binder_scope(&self) -> BinderScope<'_> {
        self.enter_binder();
        BinderScope { sctx: self }
    }

    /// Returns the position of `named` among the named types the calling
    /// thread has declared since it took the binder, which is `at` if it's
    /// one of them, or `None` if it isn't.  (Names are forgotten from the
    /// end of the list, so `named` is at the position where it was
    /// declared until it's forgotten.  Searching the list would take time
    /// quadratic in the number of names declared while the binder is held,
    /// as when reading a long chain of named types.)
    fn declared_at(&self, named: &NamedType, at: usize) -> Option<usize> {
        let b = self.binder();
        if b.owner != Some(std::thread::current().id()) {
            return None;
        }
        match b.declared.get(at) {
            Some((n, _)) if std::ptr::eq(&**n, named) => Some(at),
            _ => None,
        }
    }

    /// Returns the number of named types the calling thread, which holds
    /// the binder, has declared since it took it, for
    /// [`Context::retract_from`].
    pub(crate) fn declared_mark(&self) -> usize {
        self.binder().declared.len()
    }

    /// Forgets the names of the named types the calling thread, which holds
    /// the binder, declared after `mark` (see [`Context::declared_mark`]),
    /// since defining them failed.  A named type that isn't bound is bound
    /// to `missing` (so its typedef and anything that refers to it stay
    /// well-formed), but the names are no longer bound in the context.
    pub(crate) fn retract_from(&self, mark: usize) {
        let retracted: Vec<(Arc<NamedType>, usize)> = {
            let mut b = self.binder();
            if mark >= b.declared.len() {
                return;
            }
            b.declared.drain(mark..).collect()
        };
        let mut unbound = 0;
        {
            let mut st = self.write();
            for (named, off) in &retracted {
                if let Some(f) = st.family_mut(named.scope(), named.name()) {
                    f.by_inner.retain(|_, n| !Arc::ptr_eq(n, named));
                    f.by_identity.retain(|_, n| !Arc::ptr_eq(n, named));
                    st.typedefs.forget_scoped(named.id());
                } else if st
                    .named
                    .get(named.name())
                    .is_some_and(|n| Arc::ptr_eq(n, named))
                {
                    st.named.remove(named.name());
                    st.typedefs.forget_name(named.name());
                }
                if named.try_inner().is_none() {
                    st.typedefs.bind_type_named(*off, Type::MISSING.type_id());
                    named.bind(Type::MISSING);
                    unbound += 1;
                }
            }
        }
        for _ in 0..unbound {
            self.leave_binder();
        }
    }

    /// Returns true if `a` and `b` are the same context.
    pub fn ptr_eq(a: &Context, b: &Context) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }

    fn serial(&self) -> u64 {
        self.0.serial.load(Ordering::Acquire)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.0.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, State> {
        self.0.state.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Go's `Reset`: empties the context.  Its types become types of
    /// another context.
    ///
    /// It waits for any thread binding named types to finish (see
    /// [`Context`]).
    ///
    /// # Panics
    ///
    /// Panics if the calling thread is binding named types.
    pub fn reset(&self) {
        if self.binder().owner == Some(std::thread::current().id()) {
            panic!("context reset while binding named types");
        }
        let _scope = self.binder_scope();
        let mut st = self.write();
        *st = State::default();
        self.0.serial.store(next_serial(), Ordering::Release);
    }

    /// Returns the number of complex types in the context (Go's
    /// `TypeDefs().NTypes()`).
    pub fn n_types(&self) -> usize {
        self.read().typedefs.n_types()
    }

    /// Go's `TypeDefsSnapshot`: a table of the types of the context so far,
    /// in which each type has its ID.  (Go shares the context's storage;
    /// this copies it.)
    pub fn type_defs_snapshot(&self) -> TypeDefs {
        self.read().typedefs.snapshot()
    }

    /// Go's `isLocal`: true if `t` is a type of the context or a primitive
    /// type.
    pub fn is_local(&self, t: &Type) -> bool {
        match t.ctx() {
            None => true,
            Some(ctx) => ctx == self.serial(),
        }
    }

    /// Returns `t` if it's a type of the context and its translation into
    /// the context otherwise.
    fn local(&self, t: &Type) -> Result<Type> {
        if self.is_local(t) {
            Ok(t.clone())
        } else {
            self.translate_type(t)
        }
    }

    /// Go's `mustTranslate`.
    fn must_local(&self, t: &Type) -> Type {
        self.local(t).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Returns the type with ID `id` in the typedefs table, creating it with
    /// `make` (given its ID and the context's serial number) if it's new.
    fn intern(
        &self,
        st: &mut State,
        at: usize,
        make: impl FnOnce(u32, u64) -> Result<Type>,
    ) -> Result<Type> {
        let id = st.typedefs.lookup(at);
        if let Some(t) = st.get(id) {
            return Ok(t.clone());
        }
        let t = make(id, self.serial())?;
        st.put(id, t.clone());
        Ok(t)
    }

    /// Go's `LookupType`: the type with ID `id`.
    pub fn lookup_type(&self, id: u32) -> Result<Type> {
        if id < FIRST_COMPLEX_ID {
            return Primitive::from_id(id)
                .map(Type::Primitive)
                .ok_or_else(|| Error::msg(format!("primitive type ID {id} not implemented")));
        }
        self.read()
            .get(id)
            .cloned()
            .ok_or_else(|| Error::msg(format!("no type found for type id {id}")))
    }

    /// Go's `LookupTypeRecord`: the record type with `fields`.  It fails if
    /// two fields have the same name.
    pub fn lookup_type_record(&self, mut fields: Vec<Field>) -> Result<Type> {
        let mut st = loop {
            for f in fields.iter_mut() {
                if !self.is_local(&f.ty) {
                    f.ty = self.translate_type(&f.ty)?;
                }
            }
            // As in Go, the types are checked under the lock, since the
            // context may have been reset since they were translated.
            let st = self.write();
            if fields.iter().all(|f| self.is_local(&f.ty)) {
                break st;
            }
        };
        let b = &mut st.typedefs;
        let at = b.begin(TYPEDEF_RECORD);
        b.append_uvarint(fields.len() as u64);
        for f in &fields {
            b.append_name(&f.name);
            b.append_uvarint(u64::from(f.ty.type_id()));
        }
        self.intern(&mut st, at, |id, ctx| {
            if let Some(name) = duplicate_field(&fields) {
                return Err(Error::msg(format!("duplicate field: {name:?}")));
            }
            let hash = kind_hash(Kind::Record, |h| {
                for f in &fields {
                    f.name.hash(h);
                    h.write_u64(f.ty.hash_value());
                }
            });
            Ok(Type::Record(Interned::new(id, ctx, hash, fields)))
        })
    }

    /// Go's `MustLookupTypeRecord`.
    ///
    /// # Panics
    ///
    /// Panics if two fields have the same name.
    pub fn must_lookup_type_record(&self, fields: Vec<Field>) -> Type {
        self.lookup_type_record(fields)
            .unwrap_or_else(|err| panic!("{err}"))
    }

    fn lookup_wrapped(
        &self,
        typedef: u8,
        kind: Kind,
        inner: &Type,
        make: fn(Arc<Interned<Type>>) -> Type,
    ) -> Type {
        let (inner, mut st) = loop {
            let inner = self.must_local(inner);
            let st = self.write();
            if self.is_local(&inner) {
                break (inner, st);
            }
        };
        let at = st.typedefs.begin(typedef);
        st.typedefs.append_uvarint(u64::from(inner.type_id()));
        self.intern(&mut st, at, |id, ctx| {
            let hash = kind_hash(kind, |h| h.write_u64(inner.hash_value()));
            Ok(make(Interned::new(id, ctx, hash, inner)))
        })
        .expect("wrapped type")
    }

    /// Go's `LookupTypeArray`.
    pub fn lookup_type_array(&self, inner: &Type) -> Type {
        self.lookup_wrapped(TYPEDEF_ARRAY, Kind::Array, inner, Type::Array)
    }

    /// Go's `LookupTypeSet`.
    pub fn lookup_type_set(&self, inner: &Type) -> Type {
        self.lookup_wrapped(TYPEDEF_SET, Kind::Set, inner, Type::Set)
    }

    /// Go's `LookupTypeMap`.
    pub fn lookup_type_map(&self, key: &Type, val: &Type) -> Type {
        let (key, val, mut st) = loop {
            let key = self.must_local(key);
            let val = self.must_local(val);
            let st = self.write();
            if self.is_local(&key) && self.is_local(&val) {
                break (key, val, st);
            }
        };
        let at = st.typedefs.begin(crate::typedefs::TYPEDEF_MAP);
        st.typedefs.append_uvarint(u64::from(key.type_id()));
        st.typedefs.append_uvarint(u64::from(val.type_id()));
        self.intern(&mut st, at, |id, ctx| {
            let hash = kind_hash(Kind::Map, |h| {
                h.write_u64(key.hash_value());
                h.write_u64(val.hash_value());
            });
            Ok(Type::Map(Interned::new(id, ctx, hash, (key, val))))
        })
        .expect("map type")
    }

    /// Go's `LookupTypeRef`: the type of refs to the rows of the table with
    /// ID `table`, whose primary key has type `key`.
    pub fn lookup_type_ref(&self, table: &[u8; 16], key: &Type) -> Type {
        let (key, mut st) = loop {
            let key = self.must_local(key);
            let st = self.write();
            if self.is_local(&key) {
                break (key, st);
            }
        };
        let at = st.typedefs.begin(crate::typedefs::TYPEDEF_REF);
        st.typedefs.append_bytes(table);
        st.typedefs.append_uvarint(u64::from(key.type_id()));
        self.intern(&mut st, at, |id, ctx| {
            let hash = hash_parts(|h| {
                h.write_u8(Kind::Decimal as u8 + 2);
                h.write(table);
                h.write_u64(key.hash_value());
            });
            Ok(Type::Ref(Interned::new(id, ctx, hash, (*table, key))))
        })
        .expect("ref type")
    }

    /// Go's `LookupTypeUnion`: the union of `types` in canonical order, or
    /// `None` if one of them is a union.  As in Go, the types aren't
    /// deduplicated, and a union may have one type (see
    /// [`Context::unique_union`]).
    pub fn lookup_type_union(&self, types: &[Type]) -> Option<Type> {
        if types.iter().any(|t| matches!(t, Type::Union(_))) {
            return None;
        }
        let (types, mut st) = loop {
            let mut types = types
                .iter()
                .map(|t| self.local(t))
                .collect::<Result<Vec<Type>>>()
                .ok()?;
            types.sort_by(compare_types);
            let st = self.write();
            if types.iter().all(|t| self.is_local(t)) {
                break (types, st);
            }
        };
        let b = &mut st.typedefs;
        let at = b.begin(crate::typedefs::TYPEDEF_UNION);
        b.append_uvarint(types.len() as u64);
        for t in &types {
            b.append_uvarint(u64::from(t.type_id()));
        }
        self.intern(&mut st, at, |id, ctx| {
            let hash = kind_hash(Kind::Union, |h| {
                for t in &types {
                    h.write_u64(t.hash_value());
                }
            });
            Ok(Type::Union(Interned::new(id, ctx, hash, types)))
        })
        .ok()
    }

    /// Go's `MustLookupTypeUnion`.
    ///
    /// # Panics
    ///
    /// Panics if one of `types` is a union.
    pub fn must_lookup_type_union(&self, types: &[Type]) -> Type {
        self.lookup_type_union(types)
            .unwrap_or_else(|| panic!("bad union types: {types:?}"))
    }

    /// Returns the union of `types`, which is flattened (a member that's a
    /// union contributes its members), deduplicated, and sorted in canonical
    /// order (Go's `UniqueTypes` then `LookupTypeUnion`).  If a single type
    /// remains, that type is returned.  It fails if `types` is empty.
    pub fn unique_union(&self, types: impl IntoIterator<Item = Type>) -> Result<Type> {
        let types = flatten(types)
            .into_iter()
            .map(|t| self.local(&t))
            .collect::<Result<Vec<Type>>>()?;
        let types = crate::types::unique_types(types);
        match types.len() {
            0 => Err(Error::msg("union of no types")),
            1 => Ok(types.into_iter().next().unwrap()),
            _ => Ok(self.must_lookup_type_union(&types)),
        }
    }

    /// Go's `UnionMissing`: the union of `t` (or the members of union `t`)
    /// and `missing`.
    ///
    /// # Panics
    ///
    /// Panics if `t` is `missing`.
    pub fn union_missing(&self, t: &Type) -> Type {
        if *t == Type::MISSING {
            panic!("cannot create none-only union");
        }
        self.union_with(t, Type::MISSING)
    }

    /// Go's `Nullable`: the union of `t` (or the members of union `t`) and
    /// `null`.
    pub fn nullable(&self, t: &Type) -> Type {
        self.union_with(t, Type::NULL)
    }

    fn union_with(&self, t: &Type, extra: Type) -> Type {
        let mut types = match t {
            Type::Union(members) => {
                if members.contains(&extra) {
                    return t.clone();
                }
                members.to_vec()
            }
            _ => vec![t.clone()],
        };
        types.push(extra);
        self.must_lookup_type_union(&types)
    }

    /// Go's `LookupTypeEnum`.
    pub fn lookup_type_enum(&self, symbols: Vec<String>) -> Type {
        let mut st = self.write();
        let id = st.typedefs.bind_type_enum(&symbols);
        if let Some(t) = st.get(id) {
            return t.clone();
        }
        let hash = kind_hash(Kind::Enum, |h| symbols.hash(h));
        let t = Type::Enum(Interned::new(id, self.serial(), hash, symbols));
        st.put(id, t.clone());
        t
    }

    /// Go's `LookupTypeDecimal`.  The caller must check the parameters (see
    /// [`check_decimal`]).
    pub fn lookup_type_decimal(&self, precision: u32, scale: u32) -> Type {
        let mut st = self.write();
        let id = st.typedefs.bind_type_decimal(precision, scale);
        if let Some(t) = st.get(id) {
            return t.clone();
        }
        let hash = kind_hash(Kind::Decimal, |h| {
            h.write_u32(precision);
            h.write_u32(scale);
        });
        let t = Type::Decimal(Interned::new(id, self.serial(), hash, (precision, scale)));
        st.put(id, t.clone());
        t
    }

    /// Go's `LookupByName`: the named type bound to `name`, or `None` if
    /// it's unbound.  It waits for any other thread defining named types to
    /// finish (see [`Context`]), so the type is unbound only if the calling
    /// thread declared it and hasn't bound it.
    pub fn lookup_by_name(&self, name: &str) -> Option<Type> {
        // Holding the lock on the binder without taking the binder is enough
        // here and is cheaper when many threads look up names at once.
        let me = std::thread::current().id();
        let b = self
            .0
            .binder_free
            .wait_while(self.binder(), |b| b.owner.is_some_and(|o| o != me))
            .unwrap_or_else(|e| e.into_inner());
        let named = self.read().named.get(name).cloned();
        drop(b);
        named.map(Type::Named)
    }

    /// Go's `LookupTypeNamed`: the named type binding `name` to `inner`,
    /// which binds the name in the context.  It fails if the name is a
    /// primitive type's or is bound to another type.
    pub fn lookup_type_named(&self, name: &str, inner: &Type) -> Result<Type> {
        let _scope = self.binder_scope();
        // Any in the body of a named type is super(all), and a type of
        // another context is translated so it can be compared with an
        // existing binding.
        let inner = self.translate_type(&self.any_to_super(inner))?;
        let (named, patch) = self.declare_type_named(name)?;
        match patch {
            None => {
                if *named.inner() != inner {
                    return Err(Error::Redefined(name.to_string()));
                }
            }
            Some(patch) => self.bind_type_named(patch, &inner)?,
        }
        Ok(Type::Named(named))
    }

    /// Go's `DeclareTypeNamed`: the named type with `name` and, if it's new,
    /// the patch with which [`Context::bind_type_named`] binds it.  A new
    /// named type can be referred to but not used until it's bound.  If the
    /// name is bound, this returns its named type.
    ///
    /// The calling thread holds the context's binder (see [`Context`]) from
    /// declaring a new named type until it binds it or drops its patch, and
    /// other threads defining named types wait until it does.  It fails if
    /// the calling thread declared the name and hasn't bound it, or if the
    /// name is new and the thread's check refuses it (see
    /// [`with_declare_check`]).
    pub fn declare_type_named(&self, name: &str) -> Result<(Arc<NamedType>, Option<NamedPatch>)> {
        crate::scope::check_type_name(name)?;
        self.enter_binder();
        let st = self.write();
        if let Some(named) = st.named.get(name).cloned() {
            drop(st);
            self.leave_binder();
            named.wait()?;
            return Ok((named, None));
        }
        // The name is new, and no other thread can declare it while this
        // one holds the binder.
        drop(st);
        if let Err(e) = declare_check(self) {
            self.leave_binder();
            return Err(e);
        }
        let mut st = self.write();
        let (id, patch) = st
            .typedefs
            .declare_type_named(name)
            .expect("name isn't declared");
        let named = NamedType::declare(id, self.serial(), name.to_string());
        st.put(id, Type::Named(named.clone()));
        st.named.insert(name.to_string(), named.clone());
        drop(st);
        let at = {
            let mut b = self.binder();
            b.declared.push((named.clone(), patch));
            b.declared.len() - 1
        };
        let patch = NamedPatch {
            sctx: self.clone(),
            named: named.clone(),
            off: patch,
            at,
            _not_send: std::marker::PhantomData,
        };
        Ok((named, Some(patch)))
    }

    /// Returns the named type with `scope` and `name` whose definition is
    /// `inner`.  In a scope, a name may have any number of types, which have
    /// different definitions.  If `scope` is empty, this is
    /// [`Context::lookup_type_named`].
    pub fn lookup_type_scoped(&self, scope: &str, name: &str, inner: &Type) -> Result<Type> {
        if scope.is_empty() {
            return self.lookup_type_named(name, inner);
        }
        let inner = self.translate_type(&self.any_to_super(inner))?;
        let known = || {
            let st = self.read();
            let named = st.family(scope, name)?.by_inner.get(&inner.type_id())?;
            Some(Type::Named(named.clone()))
        };
        if let Some(t) = known() {
            return Ok(t);
        }
        let _binder = self.binder_scope();
        if let Some(t) = known() {
            return Ok(t);
        }
        let identity = crate::identity::identity(self, scope, name, &inner)?;
        let (named, patch) = self.declare_scoped(scope, name, identity)?;
        self.bind_type_named(patch, &inner)?;
        Ok(Type::Named(named))
    }

    /// Returns the type with `scope`, which isn't empty, `name` and
    /// `identity`.  The calling thread holds the binder.
    pub(crate) fn scoped_with(
        &self,
        scope: &str,
        name: &str,
        identity: &Identity,
    ) -> Option<Arc<NamedType>> {
        let st = self.read();
        st.family(scope, name)?.by_identity.get(identity).cloned()
    }

    /// Like [`Context::declare_type_named`], for a type in a scope that
    /// isn't in the context.  The calling thread holds the binder.
    pub(crate) fn declare_scoped(
        &self,
        scope: &str,
        name: &str,
        identity: Identity,
    ) -> Result<(Arc<NamedType>, NamedPatch)> {
        crate::scope::check_scope(scope)?;
        crate::scope::check_type_name(name)?;
        if self.scoped_with(scope, name, &identity).is_some() {
            return Err(Error::msg(format!(
                "two definitions of type {} have one hash",
                crate::identity::family_name(scope, name)
            )));
        }
        self.enter_binder();
        let (named, off) = {
            let mut st = self.write();
            let st = &mut *st;
            let scope_id = match st.scopes.get(scope) {
                Some(s) => s.id,
                None => {
                    let id = st.typedefs.bind_scope(scope);
                    let families = HashMap::new();
                    st.scopes.insert(scope.into(), Scope { id, families });
                    id
                }
            };
            let (id, off) = st.typedefs.declare_type_scoped(scope_id, name, &identity);
            let shared = st.scopes.get_key_value(scope).expect("scope").0.clone();
            let named =
                NamedType::declare_scoped(id, self.serial(), shared, name.to_string(), identity);
            st.put(id, Type::Named(named.clone()));
            let s = st.scopes.get_mut(scope).expect("scope");
            let family = s.families.entry(name.to_string()).or_default();
            family.by_identity.insert(identity, named.clone());
            (named, off.expect("new type"))
        };
        let at = {
            let mut b = self.binder();
            b.declared.push((named.clone(), off));
            b.declared.len() - 1
        };
        let patch = NamedPatch {
            sctx: self.clone(),
            named: named.clone(),
            off,
            at,
            _not_send: std::marker::PhantomData,
        };
        Ok((named, patch))
    }

    /// Returns the identity of `named`, a type of the context, computing it
    /// if it's a global type's that hasn't been needed.
    pub(crate) fn identity_of(&self, named: &Arc<NamedType>) -> Result<Identity> {
        if named.identity().is_none() {
            crate::identity::identify(self, named)?;
        }
        Ok(*named.identity().expect("identity"))
    }

    /// Adds `labels` to the labels of `named`, a type of the context in a
    /// scope.  A type may have any number of labels, and types with one
    /// scope and name may share them: a label is what some input called a
    /// version of the type.
    pub fn add_labels(&self, named: &NamedType, labels: &[u32]) {
        for &label in labels {
            if label == 0 || !named.add_label(label) {
                continue;
            }
            let mut st = self.write();
            if named.ctx() != self.serial() {
                continue;
            }
            if let Some(id) = st.typedefs.add_label(named.id(), label) {
                let t = st.get(named.id()).cloned();
                if let Some(t) = t {
                    st.put(id, t);
                }
            }
        }
    }

    /// Go's `declareBlock`: declares the named types of a block of mutually
    /// recursive types that aren't declared yet, returning their patches
    /// and the IDs of their inner types.  The caller holds the binder (see
    /// [`Context`]), so no other thread is binding the others.
    pub(crate) fn declare_block(&self, comps: &[CompId]) -> Result<Vec<(NamedPatch, u32)>> {
        let mut patches = Vec::new();
        for comp in comps {
            let (_, patch) = self.declare_type_named(&comp.name)?;
            if let Some(patch) = patch {
                patches.push((patch, comp.inner));
            }
        }
        Ok(patches)
    }

    /// Go's `BindTypeNamed`: binds the named type declared with `patch` to
    /// `inner`.  It fails if the binding makes a cycle of named types or if
    /// `inner` contains a super type other than `super(all)`; then the
    /// named type, and those the calling thread declared after it, are
    /// forgotten (see [`Context`]).  (Go binds the named type to `missing`.)
    /// It fails too if the named type was forgotten already, since a
    /// definition it's part of failed.
    pub fn bind_type_named(&self, patch: NamedPatch, inner: &Type) -> Result<()> {
        let named = patch.named.clone();
        let checked = self
            .translate_type(&self.any_to_super(inner))
            .and_then(|inner| {
                if named_cycle(&named, &inner) {
                    return Err(Error::msg(format!(
                        "named type {:?} is bound to itself",
                        named.name()
                    )));
                }
                if contains_super(&inner) {
                    return Err(Error::msg(format!(
                        "named type {:?} cannot contain a super type",
                        named.name()
                    )));
                }
                Ok(inner)
            });
        let Some(at) = self.declared_at(&named, patch.at) else {
            // A failed definition forgot it (and bound it to missing).
            return Err(Error::msg(format!(
                "named type {:?} was forgotten since its definition failed",
                named.name()
            )));
        };
        let inner = match checked {
            Ok(inner) => inner,
            Err(err) => {
                self.retract_from(at);
                return Err(err);
            }
        };
        let mut st = self.write();
        if named.try_inner().is_some() || !self.is_local(&inner) {
            panic!("type binding protocol violation");
        }
        st.typedefs.bind_type_named(patch.off, inner.type_id());
        if let Some(f) = st.family_mut(named.scope(), named.name()) {
            f.by_inner.insert(inner.type_id(), named.clone());
        }
        named.bind(inner);
        drop(st);
        self.leave_binder();
        Ok(())
    }

    /// Go's `LookupTypeError`.
    pub fn lookup_type_error(&self, inner: &Type) -> Type {
        let t = self.lookup_wrapped(TYPEDEF_ERROR, Kind::Error, inner, Type::Error);
        if *inner == Type::STRING {
            self.write().string_err = Some(t.clone());
        }
        t
    }

    /// Go's `StringTypeError`: the type `error(string)`.
    pub fn string_type_error(&self) -> Type {
        if let Some(t) = &self.read().string_err {
            return t.clone();
        }
        self.lookup_type_error(&Type::STRING)
    }

    /// Go's `LookupTypeSuper`.
    pub fn lookup_type_super(&self, inner: &Type) -> Result<Type> {
        let inner = self.local(inner)?;
        Ok(self.lookup_wrapped(TYPEDEF_SUPER, Kind::Super, &inner, Type::Super))
    }

    /// Go's `MustLookupTypeSuper`.
    ///
    /// # Panics
    ///
    /// Panics if `inner` can't be translated into the context.
    pub fn must_lookup_type_super(&self, inner: &Type) -> Type {
        self.lookup_type_super(inner)
            .unwrap_or_else(|err| panic!("{err}"))
    }

    /// Go's `SuperAll`: `super(all)`, the type of a value of any type, which
    /// carries the value's own type.
    pub fn super_all(&self) -> Type {
        self.must_lookup_type_super(&Type::ALL)
    }

    /// Go's `AnyToSuper`: `t` with each `any` replaced by `super(all)`, so
    /// the result is a type of the data model.  A union with `any` as a
    /// member is replaced by `super(all)`.
    pub fn any_to_super(&self, t: &Type) -> Type {
        crate::stack::grow(|| {
            if !has_any(t) {
                return t.clone();
            }
            match t {
                Type::Primitive(Primitive::Any) => self.super_all(),
                Type::Record(fields) => self.must_lookup_type_record(
                    fields
                        .iter()
                        .map(|f| Field::new(f.name.clone(), self.any_to_super(&f.ty)))
                        .collect(),
                ),
                Type::Array(t) => self.lookup_type_array(&self.any_to_super(t)),
                Type::Set(t) => self.lookup_type_set(&self.any_to_super(t)),
                Type::Map(kv) => {
                    self.lookup_type_map(&self.any_to_super(&kv.0), &self.any_to_super(&kv.1))
                }
                Type::Union(types) => {
                    let mut out = Vec::with_capacity(types.len());
                    for t in types.iter() {
                        if *t == Type::ANY {
                            return self.super_all();
                        }
                        out.push(self.any_to_super(t));
                    }
                    self.must_lookup_type_union(&out)
                }
                Type::Error(t) => self.lookup_type_error(&self.any_to_super(t)),
                Type::Option(t) => self.lookup_type_option(&self.any_to_super(t)),
                Type::Super(t) => {
                    let inner = self.any_to_super(t);
                    if inner.is_super_all() {
                        return inner;
                    }
                    self.must_lookup_type_super(&inner)
                }
                t => t.clone(),
            }
        })
    }

    /// Go's `LookupTypeOption`.
    ///
    /// # Panics
    ///
    /// Panics if `inner` is an option type, `missing`, or `none` (see
    /// [`Context::try_lookup_type_option`]).
    pub fn lookup_type_option(&self, inner: &Type) -> Type {
        self.try_lookup_type_option(inner)
            .unwrap_or_else(|err| panic!("{err}"))
    }

    /// Like [`Context::lookup_type_option`] but fails instead of panicking.
    pub fn try_lookup_type_option(&self, inner: &Type) -> Result<Type> {
        if matches!(inner, Type::Option(_)) || *inner == Type::MISSING || *inner == Type::NONE {
            return Err(Error::msg(format!("bad option type: option({inner})")));
        }
        Ok(self.lookup_wrapped(TYPEDEF_OPTION, Kind::Option, inner, Type::Option))
    }

    /// Go's `Optionize`: `t` if it's an option type, named or not, and
    /// `option(t)` otherwise.
    pub fn optionize(&self, t: &Type) -> Type {
        if t.is_option_type() {
            return t.clone();
        }
        self.lookup_type_option(t)
    }

    /// Go's `LookupByValue`: the type whose type value is `tv`.  (As in Go,
    /// bytes after the type value are ignored.)  A malformed type value is
    /// Go's error "bad type value encoding", and a name bound to another
    /// type is [`Error::Redefined`] (Go gives the same error for both).
    pub fn lookup_by_value(&self, tv: &[u8]) -> Result<Type> {
        // Go's error, but for a type nested too deeply to decode, which
        // Go doesn't bound.
        self.decode_type_value(tv)
            .map(|(t, _)| t)
            .map_err(|e| match e {
                Error::Malformed(m) if m == TYPE_TOO_DEEP => Error::msg(TYPE_TOO_DEEP),
                Error::Redefined(_) => e,
                Error::Message(m) if m.starts_with("type name ") => Error::Message(m),
                _ => Error::msg("bad type value encoding"),
            })
    }

    /// Like [`Context::lookup_by_value`], for the fused type of a super
    /// footer, which may have labels.
    pub fn lookup_fused_type(&self, tv: &[u8]) -> Result<Type> {
        if may_have_scopes(tv) {
            return Ok(crate::typevalue::decode_scoped(self, tv, true)?.0);
        }
        self.lookup_by_value(tv)
    }

    /// Go's `TranslateType`: `ext`, a type of another context, as a type of
    /// this context.  It fails if `ext` binds a name that the context binds
    /// to another type.
    ///
    /// Go encodes the type as a type value and decodes it in the context.
    /// Since `superdb` values hold their parts' types, translation is more
    /// common here, so translations are cached.
    pub fn translate_type(&self, ext: &Type) -> Result<Type> {
        let Some(ctx) = ext.ctx() else {
            return Ok(ext.clone());
        };
        if ctx == self.serial() {
            return Ok(ext.clone());
        }
        let key = (ctx, ext.type_id());
        if let Some(t) = self.read().translated.get(&key) {
            return Ok(t.clone());
        }
        let (tv, scoped) = crate::typevalue::encode_scoped(ext, MAX_FUSED_TYPE_DEPTH)?;
        let (t, _) = self.decode_type_value(&tv)?;
        // A type value has no labels.
        for named in scoped {
            let labels = named.labels();
            if labels.is_empty() {
                continue;
            }
            let identity = named.identity().expect("identity");
            if let Some(n) = self.scoped_with(named.scope(), named.name(), identity) {
                self.add_labels(&n, &labels);
            }
        }
        // A translation made while this thread holds the binder isn't
        // cached: it may refer to named types the thread declared, which
        // are forgotten if their definition fails (see Context), and other
        // threads mustn't see them before they're bound.
        let binding = self.binder().owner == Some(std::thread::current().id());
        let mut st = self.write();
        // Cache the translation unless the context was reset meanwhile.  The
        // cache is bounded, since a type from a context that's gone is never
        // translated again but its entry would stay.
        if !binding && self.is_local(&t) {
            // The whole cache is cleared when it's full, so a workload that
            // keeps translating more than MAX_TRANSLATED distinct types
            // thrashes (each translation is redone, which is correct but
            // slower).  An LRU would fix that if it matters.
            if st.translated.len() >= MAX_TRANSLATED {
                st.translated.clear();
            }
            st.translated.insert(key, t.clone());
        }
        Ok(t)
    }

    /// Returns the number of cached translations.
    #[cfg(test)]
    pub(crate) fn n_translated(&self) -> usize {
        self.read().translated.len()
    }

    /// Go's `LocalTypeID`: the ID of `t` in the context, translating it if
    /// it's from another context.
    pub fn local_type_id(&self, t: &Type) -> Result<u32> {
        Ok(self.local(t)?.type_id())
    }

    /// Go's `LookupTypeValue`: the type value (the body of a value of type
    /// `type`) of `t`, which is translated into the context if it's from
    /// another context.
    pub fn lookup_type_value(&self, t: &Type) -> Result<Vec<u8>> {
        encode_type_value(&self.local(t)?)
    }

    /// Go's `DecodeTypeValue`: decodes the type value at the start of `tv`
    /// into a type of the context and returns it and the bytes after it.
    /// A named type defined in the type value is bound in the context, so
    /// it fails if the context binds the name to another type.
    pub fn decode_type_value<'a>(&self, tv: &'a [u8]) -> Result<(Type, &'a [u8])> {
        if may_have_scopes(tv) {
            if let Some(t) = self.read().scoped_values.get(tv) {
                return Ok((t.clone(), &tv[tv.len()..]));
            }
            let (t, rest) = crate::typevalue::decode_scoped(self, tv, false)?;
            // As for a translation (see translate_type).
            let binding = self.binder().owner == Some(std::thread::current().id());
            if rest.is_empty() && !binding {
                let mut st = self.write();
                if self.is_local(&t) {
                    if st.scoped_values.len() >= MAX_TRANSLATED {
                        st.scoped_values.clear();
                    }
                    st.scoped_values.insert(tv.to_vec(), t.clone());
                }
            }
            return Ok((t, rest));
        }
        let mut c = Cursor::new(tv);
        // The binder is taken at the first named type, if any (see Context).
        let mut scope = None;
        let t = self.decode(&mut c, 0, &mut scope)?;
        Ok((t, c.buf))
    }

    fn decode<'s>(
        &'s self,
        c: &mut Cursor,
        depth: usize,
        scope: &mut Option<BinderScope<'s>>,
    ) -> Result<Type> {
        crate::stack::grow(|| {
            let bad = || Error::malformed("bad type value encoding");
            if depth > MAX_FUSED_TYPE_DEPTH {
                return Err(Error::malformed(TYPE_TOO_DEEP));
            }
            let depth = depth + 1;
            let code = c.byte()?;
            let t = match code {
                TV_NAME_DEF => {
                    let name = c.name()?;
                    if scope.is_none() {
                        *scope = Some(self.binder_scope());
                    }
                    if let Some(named) = self.lookup_by_name(&name) {
                        // The name exists in the context, so the inner type must
                        // be the one it's bound to.  (No other thread is binding
                        // it, since this thread holds the binder.)
                        let Type::Named(n) = &named else {
                            unreachable!()
                        };
                        n.wait()?;
                        let inner = self.decode(c, depth, scope)?;
                        if inner != *n.inner() {
                            return Err(Error::Redefined(name));
                        }
                        return Ok(named);
                    }
                    let mark = self.declared_mark();
                    let (named, patch) = self.declare_type_named(&name)?;
                    let Some(patch) = patch else {
                        unreachable!("the name isn't declared")
                    };
                    match self.decode(c, depth, scope) {
                        Ok(inner) => self.bind_type_named(patch, &inner)?,
                        Err(err) => {
                            // Forget this name and those defined in its
                            // definition (see Context).
                            self.retract_from(mark);
                            return Err(err);
                        }
                    }
                    Type::Named(named)
                }
                TV_NAME_REF => {
                    let name = c.name()?;
                    if scope.is_none() {
                        *scope = Some(self.binder_scope());
                    }
                    self.lookup_by_name(&name).ok_or_else(|| {
                        Error::malformed(format!("reference to undefined type name {name:?}"))
                    })?
                }
                TV_RECORD => {
                    let n = c.len()?;
                    if n > MAX_RECORD_FIELDS {
                        return Err(bad());
                    }
                    let mut fields = Vec::with_capacity(n.min(1024));
                    for _ in 0..n {
                        let name = c.name()?;
                        fields.push(Field::new(name, self.decode(c, depth, scope)?));
                    }
                    self.lookup_type_record(fields)
                        .map_err(|e| Error::malformed(e.to_string()))?
                }
                TV_ARRAY => self.lookup_type_array(&self.decode(c, depth, scope)?),
                TV_SET => self.lookup_type_set(&self.decode(c, depth, scope)?),
                TV_MAP => {
                    let key = self.decode(c, depth, scope)?;
                    let val = self.decode(c, depth, scope)?;
                    self.lookup_type_map(&key, &val)
                }
                TV_UNION => {
                    let n = c.len()?;
                    if n > MAX_UNION_TYPES {
                        return Err(bad());
                    }
                    let mut types = Vec::with_capacity(n.min(1024));
                    for _ in 0..n {
                        types.push(self.decode(c, depth, scope)?);
                    }
                    if crate::types::has_duplicates(&types) {
                        return Err(Error::malformed("union has a member twice"));
                    }
                    self.lookup_type_union(&types)
                        .ok_or_else(|| Error::malformed("union member is a union"))?
                }
                TV_ENUM => {
                    let n = c.len()?;
                    if n > MAX_ENUM_SYMBOLS {
                        return Err(bad());
                    }
                    let mut symbols = Vec::new();
                    for _ in 0..n {
                        symbols.push(c.name()?);
                    }
                    self.lookup_type_enum(symbols)
                }
                TV_DECIMAL => {
                    let precision = c.uvarint()?;
                    let scale = c.uvarint()?;
                    check_decimal(precision, scale).map_err(|_| bad())?;
                    self.lookup_type_decimal(precision as u32, scale as u32)
                }
                TV_ERROR => self.lookup_type_error(&self.decode(c, depth, scope)?),
                TV_REF => {
                    let table: [u8; 16] = c.bytes(16)?.try_into().map_err(|_| bad())?;
                    self.lookup_type_ref(&table, &self.decode(c, depth, scope)?)
                }
                TV_SUPER => self
                    .lookup_type_super(&self.decode(c, depth, scope)?)
                    .map_err(|_| bad())?,
                // Go's LookupTypeOption panics on a bad inner type; see
                // port/DIVERGENCES.md.
                TV_OPTION => self
                    .try_lookup_type_option(&self.decode(c, depth, scope)?)
                    .map_err(|e| Error::malformed(e.to_string()))?,
                id => Type::Primitive(
                    Primitive::from_id(u32::from(id))
                        .ok_or_else(|| Error::malformed(format!("bad type value code {id}")))?,
                ),
            };
            Ok(t)
        })
    }

    /// Go's `OptionizeMissing`: `t` with every union with a `missing` member
    /// replaced by an option type, and a record field of type `null|T`
    /// treated like `missing|T` (see Go's documentation).
    pub fn optionize_missing(&self, t: &Type) -> Type {
        crate::stack::grow(|| self.optionize_missing_grown(t))
    }

    fn optionize_missing_grown(&self, t: &Type) -> Type {
        match t {
            Type::Record(rec) => {
                let mut fields: Option<Vec<Field>> = None;
                for (k, f) in rec.iter().enumerate() {
                    let u = self.optionize_null_field(&self.optionize_missing(&f.ty));
                    if u != f.ty {
                        fields.get_or_insert_with(|| rec.to_vec())[k].ty = u;
                    }
                }
                match fields {
                    None => t.clone(),
                    Some(fields) => self.must_lookup_type_record(fields),
                }
            }
            Type::Array(inner) => {
                let u = self.optionize_missing(inner);
                if u != **inner {
                    return self.lookup_type_array(&u);
                }
                t.clone()
            }
            Type::Set(inner) => {
                let u = self.optionize_missing(inner);
                if u != **inner {
                    return self.lookup_type_set(&u);
                }
                t.clone()
            }
            Type::Map(kv) => {
                let (key, val) = (self.optionize_missing(&kv.0), self.optionize_missing(&kv.1));
                if key != kv.0 || val != kv.1 {
                    return self.lookup_type_map(&key, &val);
                }
                t.clone()
            }
            Type::Error(inner) => {
                let u = self.optionize_missing(inner);
                if u != **inner {
                    return self.lookup_type_error(&u);
                }
                t.clone()
            }
            Type::Option(inner) => {
                let u = self.optionize_missing(inner);
                if u != **inner {
                    if matches!(u, Type::Option(_)) {
                        return u;
                    }
                    return self.lookup_type_option(&u);
                }
                t.clone()
            }
            Type::Super(inner) => {
                let u = self.optionize_missing(inner);
                if u != **inner {
                    return self.must_lookup_type_super(&u);
                }
                t.clone()
            }
            Type::Union(_) => self.optionize_union(t),
            _ => t.clone(),
        }
    }

    fn optionize_null_field(&self, t: &Type) -> Type {
        let union = match t {
            Type::Union(_) => t,
            Type::Option(inner) if matches!(***inner, Type::Union(_)) => &***inner,
            _ => return t.clone(),
        };
        let Type::Union(members) = union else {
            unreachable!()
        };
        if !members.contains(&Type::NULL) {
            return t.clone();
        }
        let inner: Vec<Type> = members
            .iter()
            .filter(|t| **t != Type::NULL)
            .cloned()
            .collect();
        match inner.len() {
            0 => t.clone(),
            1 => {
                if matches!(inner[0], Type::Option(_)) {
                    return inner[0].clone();
                }
                self.lookup_type_option(&inner[0])
            }
            _ => self.lookup_type_option(&self.must_lookup_type_union(&inner)),
        }
    }

    fn optionize_union(&self, union: &Type) -> Type {
        let Type::Union(members) = union else {
            unreachable!()
        };
        let mut changed = false;
        let mut types = Vec::with_capacity(members.len());
        for t in members.iter() {
            let u = self.optionize_missing(t);
            changed = changed || u != *t;
            types.push(u);
        }
        if !types.contains(&Type::MISSING) {
            if !changed {
                return union.clone();
            }
            return self.must_lookup_type_union(&types);
        }
        let mut inner = Vec::new();
        for t in types {
            match &t {
                Type::Option(o) => match &***o {
                    Type::Union(u) => inner.extend(u.iter().cloned()),
                    o => inner.push(o.clone()),
                },
                _ => {
                    if t != Type::MISSING && t != Type::NONE {
                        inner.push(t);
                    }
                }
            }
        }
        let inner = crate::types::unique_types(inner);
        match inner.len() {
            // The union has only missing and none, so leave it as is.
            0 => union.clone(),
            1 => self.lookup_type_option(&inner[0]),
            _ => self.lookup_type_option(&self.must_lookup_type_union(&inner)),
        }
    }

    /// Go's `NewUnimplemented`: the type and body of the value used in place
    /// of a value of type `t` whose type is reserved but not implemented
    /// yet, an error wrapping `{unimplemented:<t>,bytes:<bytes>}`.
    pub fn new_unimplemented(&self, t: &Type, bytes: &[u8]) -> (Type, Vec<u8>) {
        let rec = self.must_lookup_type_record(vec![
            Field::new("unimplemented", Type::TYPE),
            Field::new("bytes", Type::BYTES),
        ]);
        let err = self.lookup_type_error(&rec);
        let mut b = Vec::new();
        let tv = self
            .lookup_type_value(t)
            .unwrap_or_else(|err| panic!("{err}"));
        crate::varint::put_body(&mut b, &tv);
        crate::varint::put_body(&mut b, bytes);
        (err, b)
    }
}

/// Go's `duplicateField`.
fn duplicate_field(fields: &[Field]) -> Option<&str> {
    if fields.len() < 2 {
        return None;
    }
    let mut names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    names.sort_unstable();
    names.windows(2).find(|w| w[0] == w[1]).map(|w| w[0])
}

/// Go's `TypeCache`: an unsynchronized cache of a context's
/// [`Context::lookup_type`].
#[derive(Default)]
pub struct TypeCache {
    cache: Vec<Option<Type>>,
}

impl TypeCache {
    /// Returns an empty cache.
    pub fn new() -> TypeCache {
        TypeCache::default()
    }

    /// Empties the cache.
    pub fn reset(&mut self) {
        self.cache.clear();
    }

    /// Returns `sctx.lookup_type(id)`, caching it.
    pub fn lookup_type(&mut self, sctx: &Context, id: u32) -> Result<Type> {
        if let Some(Some(t)) = self.cache.get(id as usize) {
            return Ok(t.clone());
        }
        let t = sctx.lookup_type(id)?;
        if self.cache.len() <= id as usize {
            self.cache.resize(id as usize + 1, None);
        }
        self.cache[id as usize] = Some(t.clone());
        Ok(t)
    }
}

#[cfg(test)]
mod tests;
