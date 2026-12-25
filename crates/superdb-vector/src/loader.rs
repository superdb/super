//! The BSUP vector loader: column frames straight into vectors, with
//! projection.
//!
//! Go source: `bsup/loader/*.go`.
//!
//! A [`FrameLoader`] decodes the locators of a column frame
//! ([`superdb::bsup::ColFrame`]) into a tree of [`Shadow`]s, one for each
//! vector of the frame, which mirror the vectors with the locations of
//! their segments.  [`FrameLoader::load`] then reads the segments a
//! projection needs (and only those), caching them in the shadows, and
//! builds vectors from them.  The shadows don't depend on the query's type
//! context: the loader maps the frame's types into its context, so one
//! frame's shadows could serve several queries (Go's vcache shares them).
//!
//! Go panics on malformed data found while loading; here [`FrameLoader::load`]
//! returns an error.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use superdb::bsup::{
    ColFrame, KIND_CONST, KIND_DICT, KIND_NONE, KIND_PLAIN, LocatorReader, MAX_LOCATOR_DEPTH,
    Segment, TypeDefReader, typedef,
};
use superdb::{Error, Result};

use crate::bitvec::Bits;
use crate::projection::{Projection, ProjectionNode, TypeNeed};
use crate::scode::{Addr, Prefix, decode_net};
use crate::types::{
    Context, Field, ID_TYPE_COMPLEX, Primitive, Type, TypeDefs, TypeIdMap, TypeView, type_under,
    view,
};
use crate::*;

/// The prefix of the errors of malformed locators (Go's unmarshal recovers
/// its panics into this error).
const MALFORMED: &str = "malformed BSUP locators";

fn loader_error(msg: impl std::fmt::Display) -> Error {
    Error::Message(format!("BSUP loader: {msg}"))
}

/// The common part of every shadow (Go's `Node`): the type ID of the vector
/// in the frame's vector typedefs table and its length.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Node {
    /// The type ID in the frame's vector typedefs.
    pub type_id: u32,
    /// The length of the vector.
    pub length: u32,
}

/// Data loaded from a segment once and cached (Go's mutex and slice).
pub struct Cache<T>(Mutex<Option<T>>);

impl<T: Clone> Cache<T> {
    fn new() -> Cache<T> {
        Cache(Mutex::new(None))
    }

    fn get(&self, load: impl FnOnce() -> Result<T>) -> Result<T> {
        let mut c = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = &*c {
            return Ok(v.clone());
        }
        let v = load()?;
        *c = Some(v.clone());
        Ok(v)
    }
}

impl<T> std::fmt::Debug for Cache<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cache")
    }
}

/// The loaded data of a dictionary vector: its tags and counts.
pub type DictCache = (Arc<Vec<u8>>, Arc<Vec<u32>>);

/// A shadow of a vector of a column frame (Go's `Shadow` and its
/// implementations): the locators of the vector and the data loaded so far.
#[derive(Debug)]
#[allow(missing_docs)]
pub enum Shadow {
    /// Signed integers, durations and times.
    Int {
        node: Node,
        values: Segment,
        prim: Primitive,
        cache: Cache<Arc<Vec<i64>>>,
    },
    /// Unsigned integers.
    Uint {
        node: Node,
        values: Segment,
        prim: Primitive,
        cache: Cache<Arc<Vec<u64>>>,
    },
    /// Floats.
    Float {
        node: Node,
        values: Segment,
        prim: Primitive,
        cache: Cache<Arc<Vec<f64>>>,
    },
    /// Bools.
    Bool {
        node: Node,
        values: Segment,
        cache: Cache<Arc<Bits>>,
    },
    /// Strings, bytes, UUIDs and the values of super(all) vectors.
    Bytes {
        node: Node,
        bytes: Segment,
        offsets: Segment,
        cache: Cache<Arc<BytesTable>>,
    },
    /// IP addresses.
    Ip {
        node: Node,
        bytes: Segment,
        offsets: Segment,
        cache: Cache<Arc<Vec<Addr>>>,
    },
    /// Networks.
    Net {
        node: Node,
        bytes: Segment,
        offsets: Segment,
        cache: Cache<Arc<Vec<Prefix>>>,
    },
    /// Nulls.
    Null(Node),
    /// None values (or the values of an option whose values are all none).
    None(Node),
    /// Missing values.
    Missing(Node),
    /// Type values, whose IDs are in the frame's typedefs table.
    TypeValue(Arc<TypeValueShadow>),
    /// A const vector (of no values if its length is zero).
    Const { node: Node, value: Option<Vec<u8>> },
    /// A dictionary vector.
    Dict {
        node: Node,
        values: Box<Shadow>,
        counts: Segment,
        index: Segment,
        cache: Cache<DictCache>,
    },
    /// A record vector.
    Record {
        node: Node,
        names: Vec<String>,
        fields: Vec<Shadow>,
    },
    /// An array or set vector.
    Array {
        node: Node,
        set: bool,
        offsets: Segment,
        values: Box<Shadow>,
        cache: Cache<Arc<Vec<u32>>>,
    },
    /// A map vector.
    Map {
        node: Node,
        offsets: Segment,
        keys: Box<Shadow>,
        values: Box<Shadow>,
        cache: Cache<Arc<Vec<u32>>>,
    },
    /// A union vector, whose tags are run lengths if it has two members.
    Union {
        node: Node,
        tags: Segment,
        values: Vec<Shadow>,
        cache: Cache<Arc<Vec<u32>>>,
    },
    /// An enum vector.
    Enum {
        node: Node,
        symbols: Vec<String>,
        values: Box<Shadow>,
    },
    /// An error vector.
    Error { node: Node, values: Box<Shadow> },
    /// A vector of a named type.
    Named {
        node: Node,
        /// The type's name, if it's global.
        global: Option<String>,
        values: Box<Shadow>,
    },
    /// A vector of a ref type (a [`Named`] vector of the ref type).
    Ref {
        node: Node,
        table: [u8; 16],
        values: Box<Shadow>,
    },
    /// A super vector, or a super(all) vector if `all`.
    Super {
        node: Node,
        all: bool,
        values: Box<Shadow>,
        subtypes: Arc<TypeValueShadow>,
    },
    /// An option vector.
    Option {
        node: Node,
        tags: Segment,
        values: Box<Shadow>,
        cache: Cache<Arc<Vec<u32>>>,
    },
    /// The dynamic root of a frame of more than one root vector.
    Dynamic {
        node: Node,
        type_ids: Vec<u32>,
        tags: Segment,
        values: Vec<Shadow>,
        cache: Cache<Arc<Vec<u32>>>,
    },
}

/// The shadow of a vector of type values (Go's `TypeValue`), whose IDs are
/// in the frame's typedefs table; also the subtypes of a super vector.
#[derive(Debug)]
pub struct TypeValueShadow {
    node: Node,
    values: Segment,
    ids: Cache<Arc<Vec<u32>>>,
}

impl TypeValueShadow {
    /// The node of the vector.
    pub fn node(&self) -> Node {
        self.node
    }

    /// The segment of the type IDs.
    pub fn values(&self) -> Segment {
        self.values
    }

    fn new(node: Node, values: Segment) -> Arc<TypeValueShadow> {
        Arc::new(TypeValueShadow {
            node,
            values,
            ids: Cache::new(),
        })
    }

    fn load_ids(&self, frame: &ColFrame) -> Result<Arc<Vec<u32>>> {
        self.ids.get(|| {
            let ids = frame.read_uint32s(&self.values)?;
            check_len("type value", ids.len(), self.node.length)?;
            Ok(Arc::new(ids))
        })
    }
}

impl Shadow {
    /// Returns the node of the shadow.
    pub fn node(&self) -> Node {
        match self {
            Shadow::Int { node, .. }
            | Shadow::Uint { node, .. }
            | Shadow::Float { node, .. }
            | Shadow::Bool { node, .. }
            | Shadow::Bytes { node, .. }
            | Shadow::Ip { node, .. }
            | Shadow::Net { node, .. }
            | Shadow::Const { node, .. }
            | Shadow::Dict { node, .. }
            | Shadow::Record { node, .. }
            | Shadow::Array { node, .. }
            | Shadow::Map { node, .. }
            | Shadow::Union { node, .. }
            | Shadow::Enum { node, .. }
            | Shadow::Error { node, .. }
            | Shadow::Named { node, .. }
            | Shadow::Ref { node, .. }
            | Shadow::Super { node, .. }
            | Shadow::Option { node, .. }
            | Shadow::Dynamic { node, .. } => *node,
            Shadow::Null(node) | Shadow::None(node) | Shadow::Missing(node) => *node,
            Shadow::TypeValue(t) => t.node,
        }
    }

    /// Returns the length of the vector.
    pub fn len(&self) -> u32 {
        self.node().length
    }

    /// Returns true if the vector is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the type ID of the vector in the frame's vector typedefs.
    pub fn type_id(&self) -> u32 {
        self.node().type_id
    }
}

/// Go's `Unmarshal`: the root shadow of a frame whose vector typedefs table
/// is `defs` and whose locator section is read by `r`.  The root is a
/// [`Shadow::Dynamic`] if the frame has more than one root vector.
pub fn unmarshal(defs: &TypeDefs, r: &mut LocatorReader) -> Result<Shadow> {
    unmarshal1(defs, r).map_err(|e| Error::Message(format!("{MALFORMED}: {e}")))
}

fn unmarshal1(defs: &TypeDefs, r: &mut LocatorReader) -> Result<Shadow> {
    let (ids, tags) = r.roots()?;
    let mut d = Decoder { defs, r, depth: 0 };
    let root = match tags {
        None => d.vector(ids[0], Place::Vector)?,
        Some(tags) => {
            let mut values = Vec::with_capacity(ids.len());
            let mut length = 0u32;
            for &id in &ids {
                let v = d.vector(id, Place::Vector)?;
                length = length
                    .checked_add(v.len())
                    .ok_or_else(|| loader_error("dynamic vector too long"))?;
                values.push(v);
            }
            Shadow::Dynamic {
                node: Node { type_id: 0, length },
                type_ids: ids,
                tags,
                values,
                cache: Cache::new(),
            }
        }
    };
    if !d.r.is_empty() {
        return Err(loader_error("extra bytes in locator section"));
    }
    if !d.r.at_limit() {
        return Err(loader_error("segments don't fill the data section"));
    }
    Ok(root)
}

/// The places a vector may be, which restrict its kind: a none vector holds
/// only the values of an option and the values of a dict are plain.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Vector,
    Option,
    Dict,
}

/// Decodes the locators and typedefs of a frame's vectors into shadows (Go's
/// `decoder`).
struct Decoder<'a, 'b> {
    defs: &'a TypeDefs,
    r: &'a mut LocatorReader<'b>,
    depth: usize,
}

impl Decoder<'_, '_> {
    fn vector(&mut self, id: u32, place: Place) -> Result<Shadow> {
        self.depth += 1;
        if self.depth > MAX_LOCATOR_DEPTH {
            return Err(loader_error("vectors nested too deeply"));
        }
        let out = crate::stack::grow(|| self.vector1(id, place));
        self.depth -= 1;
        out
    }

    fn vector1(&mut self, id: u32, place: Place) -> Result<Shadow> {
        let kind = self.r.read_kind()?;
        if (kind == KIND_NONE && place != Place::Option)
            || (kind != KIND_PLAIN && place == Place::Dict)
        {
            return Err(loader_error(format!("vector kind {kind} not allowed here")));
        }
        match kind {
            KIND_CONST => {
                let length = self.r.read_count()?;
                let value = self.r.value()?.map(<[u8]>::to_vec);
                Ok(Shadow::Const {
                    node: Node {
                        type_id: id,
                        length,
                    },
                    value,
                })
            }
            KIND_NONE => Ok(Shadow::None(Node {
                type_id: id,
                length: self.r.read_count()?,
            })),
            KIND_DICT => {
                if id >= ID_TYPE_COMPLEX {
                    return Err(loader_error(format!("dict of complex type ID {id}")));
                }
                let values = self.vector(id, Place::Dict)?;
                let counts = self.r.segment()?;
                let index = self.r.segment()?;
                let length = u32::try_from(index.mem_length)
                    .map_err(|_| loader_error("dict vector too long"))?;
                Ok(Shadow::Dict {
                    node: Node {
                        type_id: id,
                        length,
                    },
                    values: Box::new(values),
                    counts,
                    index,
                    cache: Cache::new(),
                })
            }
            KIND_PLAIN if id < ID_TYPE_COMPLEX => self.primitive(id),
            KIND_PLAIN => self.complex(id),
            _ => Err(loader_error(format!("unknown vector kind {kind}"))),
        }
    }

    fn primitive(&mut self, id: u32) -> Result<Shadow> {
        use Primitive as P;
        let prim =
            Primitive::from_id(id).ok_or_else(|| loader_error(format!("bad type ID {id}")))?;
        let node = Node {
            type_id: id,
            length: self.r.read_count()?,
        };
        Ok(match prim {
            P::Uint8 | P::Uint16 | P::Uint32 | P::Uint64 => Shadow::Uint {
                node,
                values: self.r.segment()?,
                prim,
                cache: Cache::new(),
            },
            P::Int8 | P::Int16 | P::Int32 | P::Int64 | P::Duration | P::Timestamp => Shadow::Int {
                node,
                values: self.r.segment()?,
                prim,
                cache: Cache::new(),
            },
            P::Float16 | P::Float32 | P::Float64 => Shadow::Float {
                node,
                values: self.r.segment()?,
                prim,
                cache: Cache::new(),
            },
            P::Bool => Shadow::Bool {
                node,
                values: self.r.segment()?,
                cache: Cache::new(),
            },
            P::Type => Shadow::TypeValue(TypeValueShadow::new(node, self.r.segment()?)),
            P::Bytes | P::String | P::Uuid | P::All => Shadow::Bytes {
                node,
                bytes: self.r.segment()?,
                offsets: self.r.segment()?,
                cache: Cache::new(),
            },
            P::Ip => Shadow::Ip {
                node,
                bytes: self.r.segment()?,
                offsets: self.r.segment()?,
                cache: Cache::new(),
            },
            P::Net => Shadow::Net {
                node,
                bytes: self.r.segment()?,
                offsets: self.r.segment()?,
                cache: Cache::new(),
            },
            P::Null => Shadow::Null(node),
            P::None => Shadow::None(node),
            P::Missing => Shadow::Missing(node),
            _ => {
                return Err(loader_error(format!(
                    "type {} has no vector encoding",
                    prim.name()
                )));
            }
        })
    }

    fn complex(&mut self, id: u32) -> Result<Shadow> {
        let (code, mut td) = TypeDefReader::new(self.defs, id)?;
        let node = |length| Node {
            type_id: id,
            length,
        };
        Ok(match code {
            typedef::RECORD => {
                let n = td.record_length()?;
                if n == 0 {
                    return Ok(Shadow::Record {
                        node: node(self.r.read_count()?),
                        names: Vec::new(),
                        fields: Vec::new(),
                    });
                }
                let mut names = Vec::with_capacity(n);
                let mut fields: Vec<Shadow> = Vec::with_capacity(n);
                for k in 0..n {
                    let name = td.name()?;
                    let f = self.vector(td.child()?, Place::Vector)?;
                    if k > 0 && f.len() != fields[0].len() {
                        return Err(loader_error(format!(
                            "record field {name:?} has length {} but the record has length {}",
                            f.len(),
                            fields[0].len()
                        )));
                    }
                    names.push(name);
                    fields.push(f);
                }
                Shadow::Record {
                    node: node(fields[0].len()),
                    names,
                    fields,
                }
            }
            typedef::ARRAY | typedef::SET => {
                let inner = td.child()?;
                let length = self.r.read_count()?;
                let offsets = self.r.segment()?;
                let values = self.vector(inner, Place::Vector)?;
                Shadow::Array {
                    node: node(length),
                    set: code == typedef::SET,
                    offsets,
                    values: Box::new(values),
                    cache: Cache::new(),
                }
            }
            typedef::MAP => {
                let (key, val) = (td.child()?, td.child()?);
                let length = self.r.read_count()?;
                let offsets = self.r.segment()?;
                let keys = self.vector(key, Place::Vector)?;
                let values = self.vector(val, Place::Vector)?;
                if keys.len() != values.len() {
                    return Err(loader_error(format!(
                        "map has {} keys but {} values",
                        keys.len(),
                        values.len()
                    )));
                }
                Shadow::Map {
                    node: node(length),
                    offsets,
                    keys: Box::new(keys),
                    values: Box::new(values),
                    cache: Cache::new(),
                }
            }
            typedef::UNION => {
                let n = td.union_length()?;
                let length = self.r.read_count()?;
                let tags = self.r.segment()?;
                let mut values = Vec::with_capacity(n);
                for _ in 0..n {
                    values.push(self.vector(td.child()?, Place::Vector)?);
                }
                Shadow::Union {
                    node: node(length),
                    tags,
                    values,
                    cache: Cache::new(),
                }
            }
            typedef::ENUM => {
                let n = td.enum_length()?;
                let mut symbols = Vec::with_capacity(n);
                for _ in 0..n {
                    symbols.push(td.name()?);
                }
                let length = self.r.read_count()?;
                let values = Shadow::Uint {
                    node: Node {
                        type_id: Primitive::Uint64.id(),
                        length,
                    },
                    values: self.r.segment()?,
                    prim: Primitive::Uint64,
                    cache: Cache::new(),
                };
                Shadow::Enum {
                    node: node(length),
                    symbols,
                    values: Box::new(values),
                }
            }
            typedef::ERROR => {
                let values = self.vector(td.child()?, Place::Vector)?;
                Shadow::Error {
                    node: node(values.len()),
                    values: Box::new(values),
                }
            }
            code @ (typedef::NAMED | typedef::SCOPED_NAMED) => {
                let global = match code {
                    typedef::NAMED => Some(td.name()?),
                    _ => None,
                };
                let values = self.vector(td.named_inner()?, Place::Vector)?;
                Shadow::Named {
                    node: node(values.len()),
                    global,
                    values: Box::new(values),
                }
            }
            typedef::REF => {
                let table = td.table()?;
                let values = self.vector(td.child()?, Place::Vector)?;
                Shadow::Ref {
                    node: node(values.len()),
                    table,
                    values: Box::new(values),
                }
            }
            typedef::SUPER => {
                let inner = td.child()?;
                let values = self.vector(inner, Place::Vector)?;
                let length = values.len();
                let subtypes = TypeValueShadow::new(
                    Node {
                        type_id: Primitive::Type.id(),
                        length,
                    },
                    self.r.segment()?,
                );
                Shadow::Super {
                    node: node(length),
                    all: inner == Primitive::All.id(),
                    values: Box::new(values),
                    subtypes,
                }
            }
            typedef::OPTION => {
                let inner = td.child()?;
                let length = self.r.read_count()?;
                let tags = self.r.segment()?;
                let values = self.vector(inner, Place::Option)?;
                Shadow::Option {
                    node: node(length),
                    tags,
                    values: Box::new(values),
                    cache: Cache::new(),
                }
            }
            _ => return Err(loader_error(format!("type ID {id} has no vector encoding"))),
        })
    }
}

/// Loads a BSUP column frame and projections of its data (Go's
/// `FrameLoader`).  The data a projection needs is read from the frame
/// when it's first needed and cached in the frame's shadows, so later
/// projections (which may run concurrently) reuse it.  The vectors have
/// types in the loader's context.
pub struct FrameLoader {
    sctx: Context,
    frame: Arc<ColFrame>,
    root: Arc<Shadow>,
    /// Maps the frame's typedefs (of type values) to sctx.
    tmap: OnceLock<std::result::Result<Arc<TypeIdMap>, String>>,
    /// Maps the frame's vector typedefs to sctx.
    vtmap: OnceLock<Arc<TypeIdMap>>,
}

impl FrameLoader {
    /// Go's `NewFrameLoader`: a loader of `frame`, whose locators it
    /// decodes into its shadows, or an error if they or the frame's vector
    /// typedefs are malformed.
    pub fn new(sctx: &Context, frame: Arc<ColFrame>) -> Result<FrameLoader> {
        let root = unmarshal(frame.vector_type_defs(), &mut frame.locators())?;
        Ok(FrameLoader::with_root(sctx, frame, Arc::new(root)))
    }

    /// A loader of `frame` whose shadows are `root` (e.g., those of another
    /// loader of the frame, which then share their data).
    pub fn with_root(sctx: &Context, frame: Arc<ColFrame>, root: Arc<Shadow>) -> FrameLoader {
        FrameLoader {
            sctx: sctx.clone(),
            frame,
            root,
            tmap: OnceLock::new(),
            vtmap: OnceLock::new(),
        }
    }

    /// Returns the frame's root shadow.
    pub fn root(&self) -> &Arc<Shadow> {
        &self.root
    }

    /// Returns the context of the vectors loaded.
    pub fn context(&self) -> &Context {
        &self.sctx
    }

    /// Returns the number of values in the frame.
    pub fn len(&self) -> u32 {
        self.root.len()
    }

    /// Returns true if the frame has no values.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Go's `Load`: the projection of the frame's values.  The vectors
    /// returned have types in the loader's context.
    pub fn load(&self, projection: &Projection) -> Result<Any> {
        self.project(&self.root, projection)
    }

    /// Go's `UnorderedLoaders`: loaders of the frame's root vector, one
    /// unless the root is dynamic, in which case there's one for each of
    /// its vectors (and the order of the values is lost).
    pub fn unordered_loaders(&self) -> Vec<ShadowLoader<'_>> {
        match &*self.root {
            Shadow::Dynamic { values, .. } => values
                .iter()
                .map(|shadow| ShadowLoader {
                    loader: self,
                    shadow,
                })
                .collect(),
            shadow => vec![ShadowLoader {
                loader: self,
                shadow,
            }],
        }
    }

    /// Go's `Strings`: every string buffer in the frame (string and
    /// super(all) vectors, dict values, and string, complex and super(all)
    /// consts), for a search to scan.  Only string data is read.
    pub fn strings(&self) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        self.collect_strings(&self.root, &mut out)?;
        Ok(out)
    }

    fn collect_strings(&self, s: &Shadow, out: &mut Vec<Vec<u8>>) -> Result<()> {
        crate::stack::grow(|| {
            match s {
                Shadow::Bytes { node, .. } => {
                    // The values of a super(all) vector are encoded values,
                    // which hold their strings verbatim.
                    if node.type_id == Primitive::String.id() || node.type_id == Primitive::All.id()
                    {
                        let b = self.bytes_table(s)?.raw_bytes().to_vec();
                        if !b.is_empty() {
                            out.push(b);
                        }
                    }
                }
                Shadow::Const { node, value } => {
                    let id = node.type_id;
                    if id >= ID_TYPE_COMPLEX
                        || id == Primitive::String.id()
                        || id == Primitive::All.id()
                    {
                        // Complex and super(all) consts: every embedded
                        // string appears verbatim in the encoding.
                        if let Some(v) = value.as_ref().filter(|v| !v.is_empty()) {
                            out.push(v.clone());
                        }
                    }
                }
                Shadow::Record { fields: vs, .. }
                | Shadow::Union { values: vs, .. }
                | Shadow::Dynamic { values: vs, .. } => {
                    for v in vs {
                        self.collect_strings(v, out)?;
                    }
                }
                Shadow::Map { keys, values, .. } => {
                    self.collect_strings(keys, out)?;
                    self.collect_strings(values, out)?;
                }
                Shadow::Super { values, .. }
                | Shadow::Array { values, .. }
                | Shadow::Option { values, .. }
                | Shadow::Named { values, .. }
                | Shadow::Ref { values, .. }
                | Shadow::Error { values, .. }
                | Shadow::Dict { values, .. } => self.collect_strings(values, out)?,
                _ => {}
            }
            Ok(())
        })
    }

    /// The map of the frame's typedefs (of type values) to sctx, which
    /// reads them on first use.
    fn type_id_map(&self) -> Result<Arc<TypeIdMap>> {
        self.tmap
            .get_or_init(|| {
                self.frame
                    .type_defs()
                    .map(|defs| Arc::new(TypeIdMap::new(&self.sctx, defs)))
                    .map_err(|e| e.to_string())
            })
            .clone()
            .map_err(Error::Message)
    }

    /// Go's `vectorType`: the type in sctx of the type with ID `id` in the
    /// frame's vector typedefs.
    fn vector_type(&self, id: u32) -> Result<Type> {
        let vtmap = self.vtmap.get_or_init(|| {
            Arc::new(TypeIdMap::new(
                &self.sctx,
                self.frame.vector_type_defs().clone(),
            ))
        });
        let local = vtmap.lookup_id(id).ok_or_else(|| match vtmap.error(id) {
            e @ Error::Redefined(_) => e,
            _ => Error::Message(format!("bad type ID {id} in BSUP vector typedefs")),
        })?;
        self.sctx.lookup_type(local)
    }

    /// Go's `project` (the function): the projection of `s`, resolving the
    /// assertion nodes of `projection` (if any) for `s` first.
    fn project(&self, s: &Shadow, projection: &Projection) -> Result<Any> {
        crate::stack::grow(|| {
            if let Some(g) = projection.guard() {
                if let Shadow::Super {
                    all: false, values, ..
                } = s
                {
                    // The values are projected as for a projection of
                    // fields (see project_shadow) unless the guard needs
                    // all of any value of the fused type, which then must
                    // be defused, so all of the super value is loaded.
                    if self.fused_needs_all(s, projection)? {
                        return self.project_shadow(s, &Projection::all());
                    }
                    if g.inner.has_types() {
                        // No value needs all, so the projection of the
                        // types is the super value's own (which defuses
                        // its type).
                        return self.project(s, &g.inner);
                    }
                    return self.project(values, projection);
                }
                match self.guard_needs_all(s, g)? {
                    Some(true) => return self.project_shadow(s, &Projection::all()),
                    Some(false) => {
                        let inner = prune_absent(&g.inner, s);
                        if inner.is_empty() && is_record(s) {
                            // No field is needed, only that the values are
                            // records (which an empty projection of a
                            // record, all of it, doesn't give).
                            let typ = self.sctx.lookup_type_record(Vec::new())?;
                            return Ok(Record::new(typ, Vec::new(), s.len()).into());
                        }
                        return self.project(s, &inner);
                    }
                    // Resolved for each of the values' vectors.
                    None => {}
                }
            }
            if projection.has_asserts() {
                let resolved = self.resolve_asserts(s, projection)?;
                return self.project_shadow(s, &resolved);
            }
            self.project_shadow(s, projection)
        })
    }

    /// Whether guard `g` (see [`crate::projection::Guard`]) needs all of
    /// the values of `s`, from its shadows where it can (the frame's
    /// vector types are costly to look up for a wide type).  `None` means
    /// the values of `s` differ in what they need, so the guard is
    /// resolved for each of their vectors.  A union or an option that
    /// needs all of the values of any member needs all of its values (see
    /// [`Projection::resolve_guard`]).
    fn guard_needs_all(&self, s: &Shadow, g: &crate::projection::Guard) -> Result<Option<bool>> {
        crate::stack::grow(|| {
            let has = |s: &Shadow| g.has.iter().any(|p| may_have(s, p));
            Ok(match s {
                Shadow::Dynamic { .. } => None,
                Shadow::Record { .. } => Some(has(s)),
                Shadow::Named { values, .. } | Shadow::Ref { values, .. } => {
                    self.guard_needs_all(values, g)?
                }
                Shadow::Union { values, .. } => {
                    for v in values {
                        if self.guard_needs_all(v, g)? == Some(true) {
                            return Ok(Some(true));
                        }
                    }
                    None
                }
                // A none is not a record.
                Shadow::Option { values, .. } => {
                    if g.non_record || self.guard_needs_all(values, g)? == Some(true) {
                        Some(true)
                    } else {
                        None
                    }
                }
                Shadow::Super { .. } => Some(true),
                Shadow::Const { .. } | Shadow::Dict { .. } => {
                    let typ = self.vector_type(s.type_id())?;
                    let p = Projection::all().insert_guard(&[], g.non_record, g.has.clone());
                    Some(p.resolve_guard(&typ).is_none_or(|p| p.is_all()))
                }
                _ => Some(g.non_record || has(s)),
            })
        })
    }

    /// Whether `vec`, the values of `s` projected with `projection`, may
    /// not be of the type of `s`, so a name for that type doesn't apply:
    /// a projection of fields changes a record's type, and a guarded one
    /// projects each member of a union for its own type.
    fn type_changed(&self, projection: &Projection, s: &Shadow, vec: &Any) -> Result<bool> {
        if !projection.nodes().is_empty() && !projection.has_types() && !projection.has_asserts() {
            return Ok(true);
        }
        if projection.guard().is_none() {
            return Ok(false);
        }
        Ok(vec.typ() != self.vector_type(s.type_id())?)
    }

    /// Whether the guard of `projection` needs all of any value of the
    /// fused type of the super vector `s`.
    fn fused_needs_all(&self, s: &Shadow, projection: &Projection) -> Result<bool> {
        let typ = self.vector_type(s.type_id())?;
        let fused = match view(&typ) {
            TypeView::Super(t) => t.clone(),
            _ => typ,
        };
        Ok(projection.resolve_guard(&fused).is_some_and(|p| p.is_all()))
    }

    /// Go's `resolveAsserts`: the projection for `s` of `projection`, which
    /// consists of assertion nodes, following how a type assertion matches
    /// the values of `s`, which it first defuses: all of the data if the
    /// values have a super type at any depth; the projection of the node
    /// whose type `s` has (or all of the data if `s` has more than one);
    /// `projection` itself if `s` is the dynamic root or a type assertion
    /// looks inside its values (unions and options); all of the data if a
    /// type assertion passes the values through (errors, missing, and
    /// none); and otherwise the type only.
    fn resolve_asserts(&self, s: &Shadow, projection: &Projection) -> Result<Projection> {
        if matches!(s, Shadow::Dynamic { .. }) {
            return Ok(projection.clone());
        }
        let typ = self.vector_type(s.type_id())?;
        if has_super(&typ) {
            return Ok(Projection::all());
        }
        let mut matched = None;
        let mut n = 0;
        for node in projection.asserts() {
            let Ok(target) = self.sctx.lookup_type(node.type_id) else {
                return Ok(Projection::all());
            };
            if has_type(&typ, &target) {
                matched = Some(node.proj.clone());
                n += 1;
            }
        }
        if n == 1 {
            return Ok(matched.unwrap());
        }
        if n > 1 {
            return Ok(Projection::all());
        }
        let under = type_under(&typ);
        Ok(match view(under) {
            TypeView::Union(_) | TypeView::Option(_) => projection.clone(),
            TypeView::Error(_) => Projection::all(),
            _ if *under == Type::MISSING || *under == Type::NONE => Projection::all(),
            _ => types_projection(TypeNeed::Tags),
        })
    }

    fn project_shadow(&self, s: &Shadow, projection: &Projection) -> Result<Any> {
        let need = projection.only_types();
        let types_only = need.is_some();
        Ok(match s {
            Shadow::Int {
                node,
                values,
                prim,
                cache,
            } => {
                let typ = Type::Primitive(*prim);
                if types_only {
                    return Ok(TypeOnly::new(typ, node.length).into());
                }
                let vals = cache.get(|| {
                    let vals = self.frame.read_int64s(values)?;
                    check_len("int", vals.len(), node.length)?;
                    Ok(Arc::new(vals))
                })?;
                Int::new(typ, unwrap_or_clone(vals)).into()
            }
            Shadow::Uint {
                node,
                values,
                prim,
                cache,
            } => {
                let typ = Type::Primitive(*prim);
                if types_only {
                    return Ok(TypeOnly::new(typ, node.length).into());
                }
                Uint::new(typ, unwrap_or_clone(self.uints(*node, values, cache)?)).into()
            }
            Shadow::Float {
                node,
                values,
                prim,
                cache,
            } => {
                let typ = Type::Primitive(*prim);
                if types_only {
                    return Ok(TypeOnly::new(typ, node.length).into());
                }
                let vals = cache.get(|| {
                    let b = self.frame.read_segment(values)?;
                    if b.len() % 8 != 0 {
                        return Err(loader_error(format!(
                            "float vector segment of {} bytes",
                            b.len()
                        )));
                    }
                    let vals: Vec<f64> = b
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .map(|c| f64::from_le_bytes(*c))
                        .collect();
                    check_len("float", vals.len(), node.length)?;
                    Ok(Arc::new(vals))
                })?;
                Float::new(typ, unwrap_or_clone(vals)).into()
            }
            Shadow::Bool {
                node,
                values,
                cache,
            } => {
                if types_only {
                    return Ok(TypeOnly::new(Type::BOOL, node.length).into());
                }
                let bits = cache.get(|| {
                    let mut b = self.frame.read_segment(values)?;
                    if (b.len() as u64) * 8 < u64::from(node.length) {
                        return Err(loader_error(format!(
                            "bool vector of length {} has {} bits",
                            node.length,
                            b.len() * 8
                        )));
                    }
                    b.resize(b.len().div_ceil(8) * 8, 0);
                    let words = b
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .map(|c| u64::from_le_bytes(*c))
                        .collect();
                    Ok(Arc::new(Bits::new(words, node.length)))
                })?;
                Bool::new(unwrap_or_clone(bits)).into()
            }
            Shadow::Bytes { node, .. } => {
                let id = node.type_id;
                let typ = if id == Primitive::String.id() {
                    Type::STRING
                } else if id == Primitive::Uuid.id() {
                    Type::Primitive(Primitive::Uuid)
                } else {
                    // The values of a super(all) vector are bytes.
                    Type::BYTES
                };
                if types_only {
                    return Ok(TypeOnly::new(typ, node.length).into());
                }
                let table = unwrap_or_clone(self.bytes_table(s)?);
                if id == Primitive::String.id() {
                    StringVec::new(table).into()
                } else if id == Primitive::Uuid.id() {
                    let vals = (0..table.len())
                        .map(|k| {
                            <[u8; 16]>::try_from(table.bytes(k))
                                .map_err(|_| loader_error("malformed uuid block"))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    Uuid::new(vals).into()
                } else {
                    Bytes::new(table).into()
                }
            }
            Shadow::Ip {
                node,
                bytes,
                offsets,
                cache,
            } => {
                if types_only {
                    return Ok(TypeOnly::new(Type::IP, node.length).into());
                }
                let vals = cache.get(|| {
                    let table = self.load_bytes_table(offsets, bytes, node.length)?;
                    let vals = (0..table.len())
                        .map(|k| match table.bytes(k).len() {
                            4 | 16 => crate::scode::decode_ip(table.bytes(k)).map(Some),
                            _ => Err(loader_error("malformed ip block")),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    Ok(Arc::new(vals))
                })?;
                Ip::new(unwrap_or_clone(vals)).into()
            }
            Shadow::Net {
                node,
                bytes,
                offsets,
                cache,
            } => {
                if types_only {
                    return Ok(TypeOnly::new(Type::NET, node.length).into());
                }
                let vals = cache.get(|| {
                    let table = self.load_bytes_table(offsets, bytes, node.length)?;
                    let vals = (0..table.len())
                        .map(|k| decode_net_block(table.bytes(k)))
                        .collect::<Result<Vec<_>>>()?;
                    Ok(Arc::new(vals))
                })?;
                Net::new(unwrap_or_clone(vals)).into()
            }
            Shadow::Null(node) => Null::new(node.length).into(),
            Shadow::None(node) => NoneVec::new(node.length).into(),
            Shadow::Missing(node) => Missing::new(node.length).into(),
            Shadow::TypeValue(t) => {
                TypeValue::with_loader(&self.sctx, self.types_loader(t)?).into()
            }
            Shadow::Const { node, value } => {
                // Map the type from the frame's vector typedefs to sctx.
                let typ = self.vector_type(node.type_id)?;
                if node.length == 0 {
                    return Ok(Empty::new(typ).into());
                }
                match value {
                    None => Null::new(node.length).into(),
                    Some(_) if typ == Type::NULL => Null::new(node.length).into(),
                    Some(body) => {
                        // Check the body, which the value builder trusts.
                        superdb::Value::decode(&self.sctx, &typ, body)
                            .map_err(|e| loader_error(format!("bad const value: {e}")))?;
                        Const::from_value(&self.sctx, &typ, body, node.length).into()
                    }
                }
            }
            Shadow::Dict {
                node,
                values,
                counts,
                index,
                cache,
            } => {
                if types_only {
                    // The type of a dict vector is the type of its values,
                    // except that type values are always loaded (see
                    // Shadow::TypeValue) since functions of their types,
                    // like kind, need their values.
                    let typ = self.vector_type(node.type_id)?;
                    if *type_under(&typ) != Type::TYPE {
                        return Ok(TypeOnly::new(typ, node.length).into());
                    }
                }
                let (index, counts) = cache.get(|| {
                    let index = self.frame.read_segment(index)?;
                    let counts = self.frame.read_uint32s(counts)?;
                    Ok((Arc::new(index), Arc::new(counts)))
                })?;
                let vals = self.project(values, projection)?;
                for &k in index.iter() {
                    if u32::from(k) >= vals.len() {
                        return Err(loader_error("dict index out of range"));
                    }
                }
                Dict::new(vals, unwrap_or_clone(index), unwrap_or_clone(counts)).into()
            }
            Shadow::Record {
                node,
                names,
                fields,
            } => self.project_record(*node, names, fields, projection)?,
            Shadow::Array {
                node,
                set,
                offsets,
                values,
                cache,
            } => {
                if types_only && need != Some(TypeNeed::Downcast) {
                    // The type of an array doesn't depend on its offsets but
                    // if the elements contain a super value, the data is
                    // needed to compute the type of the superdefused value.
                    let typ = self.vector_type(node.type_id)?;
                    if !has_super(&typ) {
                        return Ok(TypeOnly::new(typ, node.length).into());
                    }
                }
                let vec = self.project(values, &Projection::all())?;
                let offs = self.offsets(*node, offsets, values.len(), cache)?;
                if *set {
                    let typ = self.sctx.lookup_type_set(&vec.typ());
                    Set::new(typ, offs, vec).into()
                } else {
                    let typ = self.sctx.lookup_type_array(&vec.typ());
                    Array::new(typ, offs, vec).into()
                }
            }
            Shadow::Map {
                node,
                offsets,
                keys,
                values,
                cache,
            } => {
                if need.is_some_and(|n| n <= TypeNeed::Tags) {
                    let typ = self.vector_type(node.type_id)?;
                    if !has_super(&typ) {
                        return Ok(TypeOnly::new(typ, node.length).into());
                    }
                }
                let k = self.project(keys, &Projection::all())?;
                let v = self.project(values, &Projection::all())?;
                let offs = self.offsets(*node, offsets, keys.len(), cache)?;
                let typ = self.sctx.lookup_type_map(&k.typ(), &v.typ());
                Map::new(typ, offs, k, v).into()
            }
            Shadow::Union {
                node,
                tags,
                values,
                cache,
            } => self.project_union(*node, tags, values, cache, projection)?,
            Shadow::Enum {
                node,
                symbols,
                values,
            } => {
                let typ = self.sctx.lookup_type_enum(symbols.clone());
                if types_only && need != Some(TypeNeed::Downcast) {
                    return Ok(TypeOnly::new(typ, node.length).into());
                }
                let Shadow::Uint {
                    node: vnode,
                    values,
                    cache,
                    ..
                } = &**values
                else {
                    unreachable!()
                };
                let vals = unwrap_or_clone(self.uints(*vnode, values, cache)?);
                if vals.iter().any(|&v| v >= symbols.len() as u64) {
                    return Err(loader_error("enum index out of range"));
                }
                Enum::new(typ, vals).into()
            }
            Shadow::Error { values, .. } => {
                // A field of an error is the whole error, so a projection
                // into one needs all of its values, except for types only.
                // Go projects into the values (see port/DIVERGENCES.md).
                let all = Projection::all();
                let p = if types_only { projection } else { &all };
                let vec = self.project(values, p)?;
                let typ = self.sctx.lookup_type_error(&vec.typ());
                crate::Error::new(typ, vec).into()
            }
            Shadow::Named { global, values, .. } => {
                let vec = self.project(values, projection)?;
                if self.type_changed(projection, values, &vec)? {
                    // The projection may change the underlying type, so the
                    // name doesn't apply.  Don't bind the name to the
                    // projected type since that would conflict with its
                    // actual type in sctx.
                    return Ok(vec);
                }
                let bound_to_vec =
                    |t: &Type| matches!(t, Type::Named(n) if n.try_inner() == Some(&vec.typ()));
                // Looking up a global name in the context is much faster than
                // mapping the frame's type.
                let known = global.as_deref().and_then(|n| self.sctx.lookup_by_name(n));
                let typ = match known.filter(bound_to_vec) {
                    Some(typ) => typ,
                    None => {
                        let typ = self.vector_type(s.type_id())?;
                        if !bound_to_vec(&typ) {
                            return Ok(vec);
                        }
                        typ
                    }
                };
                Named::new(typ, vec).into()
            }
            Shadow::Ref { table, values, .. } => {
                let vec = self.project(values, projection)?;
                if self.type_changed(projection, values, &vec)? {
                    // As for a named type, the projection may change the
                    // key type.
                    return Ok(vec);
                }
                let typ = self.sctx.lookup_type_ref(table, &vec.typ());
                Named::new(typ, vec).into()
            }
            Shadow::Super {
                all,
                values,
                subtypes,
                ..
            } => {
                if types_only {
                    let (loader, has_type_values) = self.subtypes_loader(subtypes, need)?;
                    // Typeof and kind need only the subtypes, except that a
                    // path to a missing value gives missing, for which the
                    // tags of the values' union are needed, and the kind of
                    // a type value depends on its value, which is in only
                    // unions and options.  Otherwise, the values are
                    // downcast to their subtypes, which for super(all)
                    // decodes them.
                    let typ = if *all {
                        Type::BYTES
                    } else {
                        self.vector_type(values.type_id())?
                    };
                    let shallow = need == Some(TypeNeed::Shallow);
                    let vec = if shallow && !has_type_values && !has_missing(&typ) {
                        TypeOnly::new(typ, values.len()).into()
                    } else if *all {
                        self.project(values, &ALL)?
                    } else if !shallow {
                        self.project(values, &types_projection(TypeNeed::Downcast))?
                    } else {
                        match &**values {
                            Shadow::Union {
                                node,
                                tags,
                                values,
                                cache,
                            } if !has_type_values => self.union_tags(*node, tags, values, cache)?,
                            _ => self.project(values, &types_projection(TypeNeed::Tags))?,
                        }
                    };
                    let typ = if *all {
                        self.sctx.super_all()
                    } else {
                        self.sctx.lookup_type_super(&vec.typ())?
                    };
                    return Ok(Super::with_loader(&self.sctx, typ, loader, vec).into());
                }
                if *all {
                    let loader = self.types_loader(subtypes)?;
                    let vec = self.project(values, projection)?;
                    return Ok(
                        Super::with_loader(&self.sctx, self.sctx.super_all(), loader, vec).into(),
                    );
                }
                let mut projection = projection;
                if !projection.nodes().is_empty() {
                    if !projection.has_types() {
                        return self.project(values, projection);
                    }
                    // The type of the super value is needed along with some
                    // of its data so load all of it.
                    projection = &ALL;
                }
                let loader = self.types_loader(subtypes)?;
                let vec = self.project(values, projection)?;
                let typ = self.sctx.lookup_type_super(&vec.typ())?;
                Super::with_loader(&self.sctx, typ, loader, vec).into()
            }
            Shadow::Option {
                node,
                tags,
                values,
                cache,
            } => {
                let typ = self.vector_type(node.type_id)?;
                if !matches!(typ, Type::Option(_)) {
                    return Err(loader_error("option vector of a type not an option"));
                }
                let inner;
                let mut projection = projection;
                if need == Some(TypeNeed::Shallow) {
                    if !has_super(&typ) {
                        // The type is the same whether a value is some or
                        // none, so the tags aren't needed.
                        return Ok(TypeOnly::new(typ, node.length).into());
                    }
                    // Typeof defuses the values of an option.
                    inner = types_projection(TypeNeed::Tags);
                    projection = &inner;
                }
                let vec = self.project(values, projection)?;
                if vec.kind() == Kind::None {
                    if vec.len() != node.length {
                        return Err(loader_error("none vector has the wrong length"));
                    }
                    return Ok(OptionVec::new_none(typ, vec.len()).into());
                }
                // A projection may change the type of the values, so the
                // option is of their type.  (Go keeps the type as written,
                // which then doesn't match the values; see
                // port/DIVERGENCES.md.)
                let typ = match self.sctx.try_lookup_type_option(&vec.typ()) {
                    Ok(t) => t,
                    Err(_) => return Err(loader_error("bad option values")),
                };
                if vec.len() > node.length {
                    return Err(loader_error("option has too many values"));
                }
                let none_len = node.length - vec.len();
                if none_len == 0 {
                    return Ok(OptionVec::new_some(typ, vec).into());
                }
                let tags = cache.get(|| Ok(Arc::new(self.frame.read_uint32s(tags)?)))?;
                check_tags(&tags, node.length, &[vec.len(), none_len])?;
                OptionVec::new(typ, unwrap_or_clone(tags), vec, NoneVec::new(none_len)).into()
            }
            Shadow::Dynamic {
                node,
                tags,
                values,
                cache,
                ..
            } => {
                let vecs = values
                    .iter()
                    .map(|v| self.project(v, projection))
                    .collect::<Result<Vec<_>>>()?;
                if vecs
                    .iter()
                    .all(|v| matches!(v, Any::Record(r) if r.fields.is_empty()))
                {
                    // Every value is an empty record (see Projection::
                    // resolve_guard), so their order doesn't matter and the
                    // tags needn't be read.
                    let typ = self.sctx.lookup_type_record(Vec::new())?;
                    return Ok(Record::new(typ, Vec::new(), node.length).into());
                }
                let tags = cache.get(|| Ok(Arc::new(self.frame.read_uint32s(tags)?)))?;
                let lens: Vec<u32> = vecs.iter().map(Any::len).collect();
                check_tags(&tags, node.length, &lens)?;
                Dynamic::new(unwrap_or_clone(tags), vecs).into()
            }
        })
    }

    fn project_record(
        &self,
        node: Node,
        names: &[String],
        fields: &[Shadow],
        projection: &Projection,
    ) -> Result<Any> {
        let mut vecs = Vec::with_capacity(fields.len());
        let mut types = Vec::with_capacity(fields.len());
        if projection.nodes().is_empty() {
            // Build the whole record.  We're either loading all of it or
            // loading this record because it's at the end of a projected
            // path.
            for (name, f) in names.iter().zip(fields) {
                let v = self.project(f, &Projection::all())?;
                types.push(Field::new(name.clone(), v.typ()));
                vecs.push(v);
            }
        } else if projection.has_types() {
            // Build the whole record with any field not in the projection
            // projected for its type only.
            let only = types_projection(projection.types_need().unwrap());
            for (name, f) in names.iter().zip(fields) {
                let proj = projection.lookup(name).unwrap_or(&only);
                let v = self.project(f, proj)?;
                types.push(Field::new(name.clone(), v.typ()));
                vecs.push(v);
            }
        } else {
            for n in projection.nodes() {
                let v = match names.iter().position(|name| *name == n.name) {
                    Some(k) => self.project(&fields[k], &n.proj)?,
                    None => Missing::new(node.length).into(),
                };
                types.push(Field::new(n.name.clone(), v.typ()));
                vecs.push(v);
            }
        }
        let typ = self.sctx.lookup_type_record(types)?;
        Ok(Record::new(typ, vecs, node.length).into())
    }

    fn project_union(
        &self,
        node: Node,
        tags: &Segment,
        values: &[Shadow],
        cache: &Cache<Arc<Vec<u32>>>,
        projection: &Projection,
    ) -> Result<Any> {
        if projection.types_only() && projection.types_need() == Some(TypeNeed::Shallow) {
            let typ = self.vector_type(node.type_id)?;
            if !has_super(&typ) && !has_missing(&typ) {
                // The type is the same whatever a value's member, so the
                // tags aren't needed.  (Typeof gives the type of the member
                // of a union with a super type, and a path to a union with
                // missing gives its missing values as missing.)
                return Ok(TypeOnly::new(typ, node.length).into());
            }
        }
        let mut vecs = values
            .iter()
            .map(|v| self.project(v, projection))
            .collect::<Result<Vec<_>>>()?;
        let types: Vec<Type> = vecs.iter().map(Any::typ).collect();
        let lens: Vec<u32> = vecs.iter().map(Any::len).collect();
        let tags = self.load_union_tags(node, tags, &lens, cache)?;
        if types.iter().any(|t| matches!(t, Type::Union(_))) {
            // A projection made a member a union (e.g., a named union of
            // int64 and string, whose name a projection of fields drops),
            // whose members become the union's.  (Go fails: see
            // DIVERGENCES.md.)
            let d = flatten_unions(&Arc::new(Dynamic::new(unwrap_or_clone(tags), vecs)));
            return Ok(match merge_same_types(&Any::Dynamic(d)) {
                Any::Dynamic(d) => Union::from_dynamic(&self.sctx, d).into(),
                vec => vec,
            });
        }
        if has_duplicates(&types) {
            // The projection made some member types the same (e.g., records
            // projected to their common fields), so merge their vectors.
            let plain_guard = projection
                .guard()
                .is_some_and(|g| !g.inner.has_types_anywhere() && !g.inner.has_guards());
            if projection.has_guards() && !plain_guard {
                // Guards may have resolved to type-only projections for
                // some members, so load all of the data.
                for (k, v) in values.iter().enumerate() {
                    vecs[k] = self.project(v, &Projection::all())?;
                }
            } else if projection.has_types_anywhere() {
                // Type-only vectors have no data to merge, so load the data
                // of the paths projected for their types.
                let projection = projection.no_types();
                for (k, v) in values.iter().enumerate() {
                    vecs[k] = self.project(v, &projection)?;
                }
            }
            let d = Dynamic::new(unwrap_or_clone(tags), vecs);
            return Ok(match merge_same_types(&d.into()) {
                Any::Dynamic(d) => Union::from_dynamic(&self.sctx, d).into(),
                vec => vec,
            });
        }
        let utyp = self.sctx.must_lookup_type_union(&types);
        Ok(Union::new(utyp, unwrap_or_clone(tags), vecs).into())
    }

    /// A union with its tags but, other than for its missing values, only
    /// the types of its members as written, even of those whose types
    /// depend on their data.
    fn union_tags(
        &self,
        node: Node,
        tags: &Segment,
        values: &[Shadow],
        cache: &Cache<Arc<Vec<u32>>>,
    ) -> Result<Any> {
        let vecs = values
            .iter()
            .map(|v| {
                let typ = self.vector_type(v.type_id())?;
                if typ == Type::MISSING {
                    return self.project(v, &ALL);
                }
                Ok(TypeOnly::new(typ, v.len()).into())
            })
            .collect::<Result<Vec<Any>>>()?;
        let types: Vec<Type> = vecs.iter().map(Any::typ).collect();
        if has_duplicates(&types) || types.iter().any(|t| matches!(t, Type::Union(_))) {
            let shallow = types_projection(TypeNeed::Shallow);
            return self.project_union(node, tags, values, cache, &shallow);
        }
        let lens: Vec<u32> = vecs.iter().map(Any::len).collect();
        let tags = self.load_union_tags(node, tags, &lens, cache)?;
        let typ = self.sctx.must_lookup_type_union(&types);
        Ok(Union::new(typ, unwrap_or_clone(tags), vecs).into())
    }

    /// The tags of a union whose members have lengths `lens`.
    fn load_union_tags(
        &self,
        node: Node,
        tags: &Segment,
        lens: &[u32],
        cache: &Cache<Arc<Vec<u32>>>,
    ) -> Result<Arc<Vec<u32>>> {
        let raw = cache.get(|| Ok(Arc::new(self.frame.read_uint32s(tags)?)))?;
        // The tags are run-length encoded if the union as written has two
        // members (a projection may change the number of members of its
        // type).
        let tags = if lens.len() == 2 {
            let (tags, ones) = tags_from_rle(&raw, node.length)?;
            if ones != lens[1] {
                return Err(loader_error("union runs don't match its values"));
            }
            Arc::new(tags)
        } else {
            raw
        };
        check_tags(&tags, node.length, lens)?;
        Ok(tags)
    }

    fn uints(
        &self,
        node: Node,
        values: &Segment,
        cache: &Cache<Arc<Vec<u64>>>,
    ) -> Result<Arc<Vec<u64>>> {
        cache.get(|| {
            let vals = self.frame.read_uint64s(values)?;
            check_len("uint", vals.len(), node.length)?;
            Ok(Arc::new(vals))
        })
    }

    /// Go's `loadOffsets`: the offsets of a list vector (e.g., an array) of
    /// length n whose values have length `nvals`.
    fn offsets(
        &self,
        node: Node,
        seg: &Segment,
        nvals: u32,
        cache: &Cache<Arc<Vec<u32>>>,
    ) -> Result<Vec<u32>> {
        let offs = cache.get(|| {
            let mut offs = self.frame.read_uint32s(seg)?;
            if offs.is_empty() {
                offs.push(0);
            }
            check_len("list", offs.len() - 1, node.length)?;
            if offs[0] != 0 || offs.windows(2).any(|w| w[0] > w[1]) {
                return Err(loader_error("list vector has bad offsets"));
            }
            if *offs.last().unwrap() != nvals {
                return Err(loader_error(format!(
                    "list vector ends at offset {} but has {nvals} values",
                    offs.last().unwrap()
                )));
            }
            Ok(Arc::new(offs))
        })?;
        Ok(unwrap_or_clone(offs))
    }

    /// The bytes table of a [`Shadow::Bytes`].
    fn bytes_table(&self, s: &Shadow) -> Result<Arc<BytesTable>> {
        let Shadow::Bytes {
            node,
            bytes,
            offsets,
            cache,
        } = s
        else {
            unreachable!()
        };
        cache.get(|| {
            self.load_bytes_table(offsets, bytes, node.length)
                .map(Arc::new)
        })
    }

    /// Go's `loadBytesTable`: the bytes table of a vector of length `n`.
    fn load_bytes_table(&self, offsets: &Segment, bytes: &Segment, n: u32) -> Result<BytesTable> {
        let mut offs = self.frame.read_uint32s(offsets)?;
        if offs.is_empty() {
            offs.push(0);
        }
        check_len("bytes", offs.len() - 1, n)?;
        let b = self.frame.read_segment(bytes)?;
        let last = *offs.last().unwrap();
        if last as usize > b.len() {
            return Err(loader_error(format!(
                "bytes table offset {last} is past the end of its {} bytes",
                b.len()
            )));
        }
        if offs[0] != 0 || offs.windows(2).any(|w| w[0] > w[1]) {
            return Err(loader_error("bytes table has bad offsets"));
        }
        Ok(BytesTable::new(offs, b))
    }

    /// The loader of the subtypes of a super vector and, if `need` is
    /// shallow, whether any of its values is a type value.
    fn subtypes_loader(
        &self,
        t: &TypeValueShadow,
        need: Option<TypeNeed>,
    ) -> Result<(Arc<dyn TypesLoader>, bool)> {
        let loader = self.types_loader(t)?;
        if need != Some(TypeNeed::Shallow) {
            return Ok((loader, false));
        }
        let tmap = self.type_id_map()?;
        let ids: HashSet<u32> = t.load_ids(&self.frame)?.iter().copied().collect();
        for id in ids {
            let id = tmap.lookup_id(id).expect("checked by types_loader");
            if *type_under(&self.sctx.lookup_type(id)?) == Type::TYPE {
                return Ok((loader, true));
            }
        }
        Ok((loader, false))
    }

    /// The loader of the types of a type value or super vector shadow.
    fn types_loader(&self, t: &TypeValueShadow) -> Result<Arc<dyn TypesLoader>> {
        let tmap = self.type_id_map()?;
        let ids = t.load_ids(&self.frame)?;
        // Check the IDs now so a bad one is an error here rather than a
        // panic when the types are used.
        for &id in ids.iter() {
            if tmap.lookup_id(id).is_none() {
                return Err(Error::Message(format!("bad type ID {id} in BSUP typedefs")));
            }
        }
        Ok(Arc::new(FrameTypes { tmap, ids }))
    }
}

/// The types of a type value or super vector of a frame (Go's
/// `typesLoader`).
struct FrameTypes {
    tmap: Arc<TypeIdMap>,
    ids: Arc<Vec<u32>>,
}

impl TypesLoader for FrameTypes {
    fn load(&self) -> (Arc<TypeIdMap>, Vec<u32>) {
        (self.tmap.clone(), (*self.ids).clone())
    }
}

/// A loader of one vector of a frame's dynamic root, or of its root (Go's
/// `shadowLoader`), from [`FrameLoader::unordered_loaders`].
pub struct ShadowLoader<'a> {
    loader: &'a FrameLoader,
    shadow: &'a Shadow,
}

impl ShadowLoader<'_> {
    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        self.shadow.len()
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the projection of the values.
    pub fn load(&self, projection: &Projection) -> Result<Any> {
        self.loader.project(self.shadow, projection)
    }
}

static ALL: Projection = Projection::all();

/// The projection for a value whose type is needed but not its data.
fn types_projection(need: TypeNeed) -> Projection {
    Projection::of(vec![ProjectionNode::types(need)])
}

fn unwrap_or_clone<T: Clone>(a: Arc<T>) -> T {
    Arc::try_unwrap(a).unwrap_or_else(|a| (*a).clone())
}

/// Go's `checkLen`.
fn check_len(what: &str, n: usize, length: u32) -> Result<()> {
    if n != length as usize {
        return Err(loader_error(format!(
            "{what} vector of length {length} has {n} values"
        )));
    }
    Ok(())
}

/// Checks that `tags` has `n` tags of which `lens[k]` are `k`, so the
/// vector built from them is well formed.  (Go trusts them.)
fn check_tags(tags: &[u32], n: u32, lens: &[u32]) -> Result<()> {
    if tags.len() != n as usize {
        return Err(loader_error(format!(
            "vector of length {n} has {} tags",
            tags.len()
        )));
    }
    let mut counts = vec![0u32; lens.len()];
    for &t in tags {
        match counts.get_mut(t as usize) {
            Some(c) => *c += 1,
            None => return Err(loader_error(format!("bad tag {t}"))),
        }
    }
    if counts != lens {
        return Err(loader_error("tags don't match the lengths of the vectors"));
    }
    Ok(())
}

/// Decodes a network as Go's `netip.Prefix.UnmarshalBinary` (an address
/// followed by a prefix length), or as a value body (an address and a
/// mask).
fn decode_net_block(b: &[u8]) -> Result<Prefix> {
    match b.len() {
        5 | 17 => {
            let (addr, prefix) = b.split_at(b.len() - 1);
            if usize::from(prefix[0]) > addr.len() * 8 {
                return Err(loader_error("bad net prefix length"));
            }
            Ok((crate::scode::decode_ip(addr)?, prefix[0]))
        }
        8 | 32 => Ok(decode_net(b)),
        _ => Err(loader_error("malformed net block")),
    }
}

/// Go's `hasSuper`: true if `typ` has a super type that superdefuse would
/// defuse.
fn has_super(typ: &Type) -> bool {
    crate::stack::grow(|| match view(typ) {
        TypeView::Record(fields) => fields.iter().any(|f| has_super(&f.ty)),
        TypeView::Array(t) | TypeView::Set(t) | TypeView::Error(t) | TypeView::Option(t) => {
            has_super(t)
        }
        TypeView::Union(types) => types.iter().any(has_super),
        TypeView::Map(k, v) => has_super(k) || has_super(v),
        TypeView::Super(_) => true,
        _ => false,
    })
}

/// True if `typ` is a union with missing.
fn has_missing(typ: &Type) -> bool {
    matches!(view(typ), TypeView::Union(types) if types.contains(&Type::MISSING))
}

/// Returns `p` without the nodes of the fields that the records of `s`
/// don't have, which a projection of them would give as missing fields:
/// a rename from such a field, or of a field to one of the guard's paths
/// (see [`Projection::resolve_guard`]), would take it for one that's
/// there, and a later rename to the same field would collide with it.
/// (A node whose projection becomes empty then loads all of its field,
/// which is more than is needed.)
fn prune_absent(p: &Projection, s: &Shadow) -> Projection {
    crate::stack::grow(|| {
        if p.guard().is_some() {
            // A guard below (e.g., a put's into a field) is pruned when
            // its values are projected.
            return p.clone();
        }
        let (names, fields) = match s {
            Shadow::Record { names, fields, .. } => (names, fields),
            Shadow::Named { values, .. }
            | Shadow::Ref { values, .. }
            | Shadow::Option { values, .. } => return prune_absent(p, values),
            // Each member's values are projected with the one projection,
            // so a node stays if it does for any member that a projection
            // of fields applies to (the others are loaded whole).
            Shadow::Union { values, .. } | Shadow::Dynamic { values, .. } => {
                let pruned: Vec<Projection> = values
                    .iter()
                    .filter(|v| !loaded_whole(v))
                    .map(|v| prune_absent(p, v))
                    .collect();
                if pruned.is_empty() {
                    return p.clone();
                }
                return merge_pruned(p, &pruned);
            }
            _ => return p.clone(),
        };
        if p.nodes().is_empty() {
            return p.clone();
        }
        let mut nodes = Vec::with_capacity(p.len());
        for n in p.nodes() {
            if n.types.is_some() || n.assert {
                nodes.push(n.clone());
                continue;
            }
            let Some(k) = names.iter().position(|name| *name == n.name) else {
                // The field isn't there.  Beside a type node, it wouldn't
                // be made up, and a member of a union that isn't a record
                // needs the node: a path into an error gives the error, so
                // it needs the error's data.
                if p.has_types() {
                    nodes.push(n.clone());
                }
                continue;
            };
            let mut n = n.clone();
            n.proj = prune_absent(&n.proj, &fields[k]);
            nodes.push(n);
        }
        Projection::of(nodes)
    })
}

/// True if a projection of fields loads all of the values of `s` (they
/// have no fields it could make up).
fn loaded_whole(s: &Shadow) -> bool {
    crate::stack::grow(|| match s {
        // Records, and super values, constants and dictionaries (which
        // may be records), may have fields.  (The projection of a
        // constant or dictionary isn't pruned.)
        Shadow::Record { .. }
        | Shadow::Super { .. }
        | Shadow::Const { .. }
        | Shadow::Dict { .. } => false,
        // A named, optional or union value has fields only if a value
        // under it does (e.g., not a named int64).
        Shadow::Named { values, .. }
        | Shadow::Ref { values, .. }
        | Shadow::Option { values, .. } => loaded_whole(values),
        Shadow::Union { values, .. } | Shadow::Dynamic { values, .. } => {
            values.iter().all(loaded_whole)
        }
        _ => true,
    })
}

/// The nodes of `p` (with their projections merged likewise) that are in
/// any of `pruned`, each `p` pruned by [`prune_absent`] for a member of a
/// union.
fn merge_pruned(p: &Projection, pruned: &[Projection]) -> Projection {
    crate::stack::grow(|| {
        if p.guard().is_some() {
            return p.clone();
        }
        if p.nodes().is_empty() {
            return p.clone();
        }
        let mut nodes = Vec::with_capacity(p.len());
        for n in p.nodes() {
            let same = |m: &&ProjectionNode| {
                m.name == n.name && m.types == n.types && m.assert == n.assert
            };
            let kept: Vec<Projection> = pruned
                .iter()
                .filter_map(|q| q.nodes().iter().find(same).map(|m| m.proj.clone()))
                .collect();
            if kept.is_empty() {
                continue;
            }
            let mut n = n.clone();
            n.proj = merge_pruned(&n.proj, &kept);
            nodes.push(n);
        }
        Projection::of(nodes)
    })
}

/// True if the values of `s` are records.
fn is_record(s: &Shadow) -> bool {
    match s {
        Shadow::Record { .. } => true,
        Shadow::Named { values, .. } => is_record(values),
        _ => false,
    }
}

/// True if the values of `s` may have the field at `path` (see
/// [`Projection::resolve_guard`]), from the names of its records.  A map,
/// a super vector, a const or a dict may.
fn may_have(s: &Shadow, path: &[String]) -> bool {
    crate::stack::grow(|| {
        let Some((first, rest)) = path.split_first() else {
            return true;
        };
        match s {
            Shadow::Record { names, fields, .. } => names
                .iter()
                .position(|n| n == first)
                .is_some_and(|k| may_have(&fields[k], rest)),
            Shadow::Named { values, .. }
            | Shadow::Ref { values, .. }
            | Shadow::Option { values, .. } => may_have(values, path),
            Shadow::Union { values, .. } | Shadow::Dynamic { values, .. } => {
                values.iter().any(|v| may_have(v, path))
            }
            Shadow::Map { .. }
            | Shadow::Super { .. }
            | Shadow::Const { .. }
            | Shadow::Dict { .. } => true,
            _ => false,
        }
    })
}

/// Go's `hasType`: true if a value of type `typ` has the asserted type
/// `target`.
fn has_type(typ: &Type, target: &Type) -> bool {
    if typ == target {
        return true;
    }
    match view(type_under(target)) {
        TypeView::Union(types) => types.contains(typ),
        _ => false,
    }
}

fn has_duplicates(types: &[Type]) -> bool {
    types
        .iter()
        .enumerate()
        .any(|(i, t)| types[..i].contains(t))
}
