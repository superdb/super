//! Vectors of type values.
//!
//! Go source: `vector/type.go`, `vector/type_test.go`.

use std::sync::{Arc, Mutex};

use crate::scode::Builder;
use crate::types::{Context, Type, TypeDefs, TypeIdMap};
use crate::{Any, format};

/// A vector of type values (Go's `TypeValue`).
///
/// A `TypeValue` is either local, where each type value is its type ID in
/// the query context `sctx`, or foreign, where each type value is a type ID
/// in a foreign [`TypeDefs`] table (e.g., from BSUP) that's mapped to a type
/// ID in `sctx` on demand (see [`TypeValue::id`]), so only the types that
/// are used are created in `sctx`.  A foreign `TypeValue` created with a
/// [`TypesLoader`] loads its table and IDs only when needed.
pub struct TypeValue {
    sctx: Context,
    inner: Mutex<Inner>,
}

struct Inner {
    /// Provides the foreign table and IDs of a foreign TypeValue, which are
    /// loaded into tmap and ids when needed.
    loader: Option<Arc<dyn TypesLoader>>,
    /// The mapping of a foreign TypeValue's table (None if local).
    tmap: Option<Arc<TypeIdMap>>,
    /// The type IDs of the type values: foreign IDs if tmap is set and
    /// otherwise type IDs in sctx.
    ids: Arc<Vec<u32>>,
    /// The type IDs in sctx of a foreign TypeValue's values (see ids()).
    local: Option<Arc<Vec<u32>>>,
}

impl Inner {
    /// Loads a foreign TypeValue's table and IDs from its loader, if any.
    fn load(&mut self) {
        if let Some(loader) = self.loader.take() {
            let (tmap, ids) = loader.load();
            self.tmap = Some(tmap);
            self.ids = Arc::new(ids);
        }
    }
}

/// Loads types as IDs in a [`TypeDefs`] table, along with the mapping of
/// the table's IDs to the query context, so they don't pollute the query
/// context and are converted only when needed (Go's `TypesLoader`).  For
/// example, the BSUP reader reads the typedefs table only when the runtime
/// needs it.  The users of a table (e.g., the type vectors of a BSUP frame)
/// should share its [`TypeIdMap`] so each type is mapped once.
pub trait TypesLoader: Send + Sync {
    /// Returns the table's mapping and the IDs.
    fn load(&self) -> (Arc<TypeIdMap>, Vec<u32>);
}

impl TypeValue {
    fn with_inner(sctx: &Context, inner: Inner) -> TypeValue {
        TypeValue {
            sctx: sctx.clone(),
            inner: Mutex::new(inner),
        }
    }

    fn local(sctx: &Context, ids: Arc<Vec<u32>>) -> TypeValue {
        TypeValue::with_inner(
            sctx,
            Inner {
                loader: None,
                tmap: None,
                ids,
                local: None,
            },
        )
    }

    /// Go's `NewTypeValue`: a local vector of `types`, which are entered in
    /// `sctx`.
    pub fn new(sctx: &Context, types: &[Type]) -> TypeValue {
        let mut t = TypeValue::local(sctx, Arc::new(Vec::with_capacity(types.len())));
        for typ in types {
            t.append(typ);
        }
        t
    }

    /// Go's `NewTypeValueFromIDs`: a local vector of the types in `sctx`
    /// with type IDs `ids`.
    pub fn from_ids(sctx: &Context, ids: Vec<u32>) -> TypeValue {
        TypeValue::local(sctx, Arc::new(ids))
    }

    /// Go's `NewTypeValueWithLoader`: a foreign vector whose table and IDs
    /// `loader` provides.
    pub fn with_loader(sctx: &Context, loader: Arc<dyn TypesLoader>) -> TypeValue {
        TypeValue::with_inner(
            sctx,
            Inner {
                loader: Some(loader),
                tmap: None,
                ids: Arc::default(),
                local: None,
            },
        )
    }

    /// Go's `NewTypeValueEmpty`.
    pub fn new_empty(sctx: &Context) -> TypeValue {
        TypeValue::local(sctx, Arc::default())
    }

    /// Appends `typ` to a local vector, entering it in `sctx`.
    ///
    /// # Panics
    ///
    /// Panics if the vector is foreign.
    pub fn append(&mut self, typ: &Type) {
        let inner = self.inner.get_mut().unwrap();
        if inner.loader.is_some() || inner.tmap.is_some() {
            panic!("vector.TypeValue: Append on a foreign TypeValue");
        }
        let id = self
            .sctx
            .local_type_id(typ)
            .unwrap_or_else(|err| panic!("{err}"));
        Arc::make_mut(&mut inner.ids).push(id);
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        let mut inner = self.inner.lock().unwrap();
        inner.load();
        inner.ids.len() as u32
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Go's `IsForeign`: true if the values are IDs in a foreign table
    /// rather than type IDs in `sctx`.
    pub fn is_foreign(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.loader.is_some() || inner.tmap.is_some()
    }

    /// Go's `ID`: the type ID in `sctx` of the value at `slot`, mapped from
    /// its foreign ID if the vector is foreign.
    pub fn id(&self, slot: u32) -> u32 {
        let (id, tmap) = {
            let mut inner = self.inner.lock().unwrap();
            inner.load();
            (inner.ids[slot as usize], inner.tmap.clone())
        };
        match tmap {
            Some(tmap) => map_id(&tmap, id),
            None => id,
        }
    }

    /// Go's `IDs`: the type IDs in `sctx` of the values, mapped from their
    /// foreign IDs if the vector is foreign.  Each distinct foreign ID is
    /// mapped once.
    pub fn ids(&self) -> Arc<Vec<u32>> {
        let mut inner = self.inner.lock().unwrap();
        inner.load();
        let Some(tmap) = inner.tmap.clone() else {
            return inner.ids.clone();
        };
        if inner.local.is_none() {
            let local = inner.ids.iter().map(|&id| map_id(&tmap, id)).collect();
            inner.local = Some(Arc::new(local));
        }
        inner.local.clone().unwrap()
    }

    /// Go's `Value`: the type at `slot`.
    pub fn value(&self, slot: u32) -> Type {
        self.lookup(self.id(slot))
    }

    fn lookup(&self, id: u32) -> Type {
        self.sctx
            .lookup_type(id)
            .unwrap_or_else(|err| panic!("{err}"))
    }

    /// Returns the query context.
    pub fn sctx(&self) -> &Context {
        &self.sctx
    }

    /// Go's `Types`: the types of the values.
    pub fn types(&self) -> Vec<Type> {
        self.ids().iter().map(|&id| self.lookup(id)).collect()
    }

    /// Go's `TypeIDs`: the values as IDs of types in a table, which is the
    /// foreign table if the vector is foreign and otherwise a snapshot of
    /// `sctx`'s table, in which the IDs are type IDs.  The IDs aren't mapped
    /// into `sctx`.
    pub fn type_ids(&self) -> (Arc<TypeDefs>, Arc<Vec<u32>>) {
        let (tmap, ids) = {
            let mut inner = self.inner.lock().unwrap();
            inner.load();
            (inner.tmap.clone(), inner.ids.clone())
        };
        match tmap {
            Some(tmap) => (tmap.type_defs().clone(), ids),
            None => (Arc::new(self.sctx.type_defs_snapshot()), ids),
        }
    }

    /// Go's `RawIDs`: the IDs of the values in the vector's table (see
    /// [`TypeValue::type_ids`]) without getting the table.
    pub fn raw_ids(&self) -> Arc<Vec<u32>> {
        let mut inner = self.inner.lock().unwrap();
        inner.load();
        inner.ids.clone()
    }

    /// Go's `WithTypeIDs`: a vector of the values with IDs `ids` in the
    /// vector's table (e.g., a subset of its IDs).  A foreign vector's
    /// result shares its table and mapping.
    pub fn with_type_ids(&self, ids: Vec<u32>) -> TypeValue {
        let mut inner = self.inner.lock().unwrap();
        inner.load();
        TypeValue::with_inner(
            &self.sctx,
            Inner {
                loader: None,
                tmap: inner.tmap.clone(),
                ids: Arc::new(ids),
                local: None,
            },
        )
    }

    /// Go's `Pick`: the values at the slots in `index`.
    pub fn pick(&self, index: &[u32]) -> TypeValue {
        let ids = self.raw_ids();
        self.with_type_ids(index.iter().map(|&slot| ids[slot as usize]).collect())
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        let tv = self
            .sctx
            .lookup_type_value(&self.value(slot))
            .unwrap_or_else(|err| panic!("{err}"));
        b.append(&tv);
    }
}

/// Go's `TypeValueValue`: the type at `slot` of `val`, which must be of kind
/// [`Kind::Type`](crate::Kind::Type).
pub fn type_value_value(val: &Any, slot: u32) -> Type {
    match val {
        Any::TypeValue(v) => v.value(slot),
        Any::Const(v) => type_value_value(&v.any, 0),
        Any::Dict(v) => match &v.any {
            Any::TypeValue(t) => t.value(u32::from(v.index[slot as usize])),
            _ => panic!("type_value_value: {}", format(val)),
        },
        Any::View(v) => type_value_value(&v.any, v.index[slot as usize]),
        Any::Dynamic(v) => type_value_value(
            &v.values[v.tags[slot as usize] as usize],
            v.forward_tag_map()[slot as usize],
        ),
        _ => panic!("type_value_value: {}", format(val)),
    }
}

/// Returns the type ID in the query context of the type with foreign ID
/// `id` in `tmap`'s table.
fn map_id(tmap: &TypeIdMap, id: u32) -> u32 {
    // Panic here, not downstream, if there's a type problem.
    tmap.lookup_id(id)
        .unwrap_or_else(|| panic!("type ID {id} not in typedefs table"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Field, TypeDefsEncoder};

    struct TestLoader {
        sctx: Context,
        defs: Arc<TypeDefs>,
        ids: Vec<u32>,
        tmap: Mutex<Option<Arc<TypeIdMap>>>,
        loads: std::sync::atomic::AtomicU32,
    }

    impl TestLoader {
        fn new(sctx: &Context, enc: TypeDefsEncoder, ids: Vec<u32>) -> Arc<TestLoader> {
            Arc::new(TestLoader {
                sctx: sctx.clone(),
                defs: Arc::new(enc.builder().snapshot()),
                ids,
                tmap: Mutex::new(None),
                loads: Default::default(),
            })
        }
    }

    impl TypesLoader for TestLoader {
        fn load(&self) -> (Arc<TypeIdMap>, Vec<u32>) {
            self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut tmap = self.tmap.lock().unwrap();
            let tmap =
                tmap.get_or_insert_with(|| Arc::new(TypeIdMap::new(&self.sctx, self.defs.clone())));
            (tmap.clone(), self.ids.clone())
        }
    }

    /// Returns a record type in `fx`, the context of "foreign" types.
    fn rec(fx: &Context, name: &str, t: Type) -> Type {
        fx.must_lookup_type_record(vec![Field::new(name, t)])
    }

    // Ported from type_test.go.

    #[test]
    fn type_value_ids() {
        // Encode types in a foreign table.
        let fx = Context::new();
        let r = rec(&fx, "a", Type::INT64);
        let arr = fx.lookup_type_array(&r);
        let mut enc = TypeDefsEncoder::new();
        // Shift the table's IDs from sctx's.
        enc.lookup_type(&fx.must_lookup_type_record(vec![]))
            .unwrap();
        let (rec_id, arr_id) = (enc.lookup_type(&r).unwrap(), enc.lookup_type(&arr).unwrap());
        let sctx = Context::new();
        let loader = TestLoader::new(&sctx, enc, vec![rec_id, arr_id, rec_id, 29]);
        let vec = TypeValue::with_loader(&sctx, loader.clone());
        assert!(vec.is_foreign());
        // The length doesn't require mapping the IDs.
        assert_eq!(vec.len(), 4);
        assert_eq!(sctx.n_types(), 0);
        // The IDs are mapped to type IDs in sctx, but the vector stays
        // foreign.
        let ids = vec.ids();
        assert!(vec.is_foreign());
        assert_eq!(ids.len(), 4);
        assert_eq!(ids[0], ids[2]);
        assert_eq!(ids[3], 29); // string
        for (k, want) in ["{a:int64}", "[{a:int64}]", "{a:int64}", "string"]
            .iter()
            .enumerate()
        {
            let typ = sctx.lookup_type(ids[k]).unwrap();
            assert_eq!(typ, vec.value(k as u32));
            assert_eq!(typ.to_string(), *want);
        }
        // The loader's table is still used for type_ids.
        let (defs, foreign) = vec.type_ids();
        assert!(Arc::ptr_eq(&defs, &loader.defs));
        assert_eq!(*foreign, loader.ids);
        assert_eq!(*vec.raw_ids(), loader.ids);
        assert_eq!(loader.loads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn type_value_append_foreign() {
        // A type from another context is entered in sctx.
        let r = rec(&Context::new(), "a", Type::INT64);
        let sctx = Context::new();
        sctx.must_lookup_type_record(vec![]);
        let vec = TypeValue::new(&sctx, &[r.clone(), Type::STRING]);
        let local = sctx.must_lookup_type_record(vec![Field::new("a", Type::INT64)]);
        assert_eq!(*vec.ids(), vec![sctx.local_type_id(&local).unwrap(), 29]);
        assert_eq!(vec.ids()[0], 49);
        assert_eq!(vec.value(0), local);
    }

    #[test]
    fn type_value_type_ids_from_context() {
        // The type_ids of a local vector are its type IDs in a snapshot of
        // sctx's table.  (Go's test maps them through a TypeDefsMerger, which
        // superdb doesn't have, and a TypeDefsMapper.)
        let sctx = Context::new();
        let r = sctx.must_lookup_type_record(vec![Field::new("a", Type::INT64)]);
        let types = [r.clone(), sctx.lookup_type_array(&r), Type::STRING];
        let vec = TypeValue::new(&sctx, &types);
        let (defs, ids) = vec.type_ids();
        assert_eq!(*vec.ids(), *ids);
        assert_eq!(*ids, *vec.raw_ids());
        // More types entered in sctx don't affect the snapshot.
        let n = defs.n_types();
        sctx.lookup_type_set(&r);
        assert_eq!(defs.n_types(), n);
        let mut mapper = superdb::TypeDefsMapper::new(&Context::new(), defs);
        for (k, &id) in ids.iter().enumerate() {
            assert_eq!(mapper.lookup_type(id).unwrap(), types[k]);
        }
    }

    #[test]
    fn type_value_map_on_demand() {
        // Only the types of the slots that are used are created in sctx.
        let fx = Context::new();
        let r = rec(&fx, "a", Type::INT64);
        let arr = fx.lookup_type_array(&rec(&fx, "b", Type::STRING));
        let mut enc = TypeDefsEncoder::new();
        let ids = vec![
            enc.lookup_type(&arr).unwrap(),
            enc.lookup_type(&r).unwrap(),
            29,
        ];
        let sctx = Context::new();
        let loader = TestLoader::new(&sctx, enc, ids);
        let vec = TypeValue::with_loader(&sctx, loader.clone());
        // A pick shares the mapping and maps only its slots.
        let pick = vec.pick(&[1, 2]);
        assert!(pick.is_foreign());
        assert_eq!(pick.len(), 2);
        assert_eq!(sctx.n_types(), 0);
        assert_eq!(pick.value(0).to_string(), "{a:int64}");
        assert_eq!(pick.value(1).to_string(), "string");
        assert_eq!(sctx.n_types(), 1);
        // The original uses the same mapping for the record and maps the
        // array (and its element record) when it's used.
        assert_eq!(pick.value(0), vec.value(1));
        assert_eq!(sctx.n_types(), 1);
        assert_eq!(vec.value(0).to_string(), "[{b:string}]");
        assert_eq!(sctx.n_types(), 3);
        // The pick's type_ids are foreign IDs in the foreign table.
        let (defs, ids) = pick.type_ids();
        assert!(Arc::ptr_eq(&defs, &loader.defs));
        assert_eq!(*ids, loader.ids[1..]);
    }

    #[test]
    fn type_value_concurrent() {
        // The picks of a foreign vector may map their values concurrently.
        let fx = Context::new();
        let mut enc = TypeDefsEncoder::new();
        let ids: Vec<u32> = (0..50)
            .map(|k| {
                let name = ((b'a' + (k % 26) as u8) as char).to_string();
                enc.lookup_type(&fx.lookup_type_array(&rec(&fx, &name, Type::INT64)))
                    .unwrap()
            })
            .collect();
        let sctx = Context::new();
        let vec = Arc::new(TypeValue::with_loader(
            &sctx,
            TestLoader::new(&sctx, enc, ids),
        ));
        std::thread::scope(|s| {
            for g in 0..8u32 {
                let vec = vec.clone();
                s.spawn(move || {
                    let index = [g, 49 - g, 25];
                    let pick = vec.pick(&index);
                    for (k, &slot) in index.iter().enumerate() {
                        assert_eq!(vec.value(slot), pick.value(k as u32));
                    }
                });
            }
        });
        assert_eq!(
            *vec.ids(),
            (0..50)
                .map(|k| {
                    let name = ((b'a' + (k % 26) as u8) as char).to_string();
                    sctx.local_type_id(&fx.lookup_type_array(&rec(&fx, &name, Type::INT64)))
                        .unwrap()
                })
                .collect::<Vec<_>>()
        );
    }
}
