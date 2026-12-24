//! The BSUP writers of vectors (Go's `bsup/writer.go`): [`ColumnWriter`],
//! which encodes vectors into column frames, and [`RowWriter`], which
//! writes their values into row frames.

use std::collections::BTreeSet;
use std::io::Write;

use superdb::Fuser;
use superdb::bsup::{
    COLUMN_HEADER_SIZE, ColumnHeader, ROW_HEADER_SIZE, RowHeader, SUPER_FOOTER_SIZE,
    SUPER_FOOTER_TRAILER, SuperFooter, ZoneMaps,
};

use super::encoder::DynamicEncoder;
use crate::types::{Context, Type, TypeDefsEncoder};
use crate::vbuild::DynamicBuilder;
use crate::{Any, Dynamic, TypeValue, pick};

/// Go's `DefaultFrameCap`: the number of values after which a frame ends.
pub const DEFAULT_FRAME_CAP: u64 = 20_000;

/// Go's `WriterOpts`.
#[derive(Clone, Copy, Debug)]
pub struct WriterOpts {
    /// The number of values after which a frame ends, checked after each
    /// vector pushed.
    pub frame_cap: u64,
    /// Writes row frames rather than column frames.
    pub rows: bool,
}

/// Go's `NewWriterWithOpts`: a column writer, or a row writer if
/// `opts.rows`.
pub fn new_writer<W: Write>(w: W, opts: WriterOpts) -> Writer<W> {
    if opts.rows {
        let mut r = RowWriter::new(w);
        r.frame_cap = opts.frame_cap;
        return Writer::Row(Box::new(r));
    }
    let mut c = ColumnWriter::new(w);
    c.frame_cap = opts.frame_cap;
    Writer::Column(Box::new(c))
}

/// A column or row writer (Go's `vio.PushCloser` from
/// `NewWriterWithOpts`).
pub enum Writer<W: Write> {
    /// A column writer.  (Both are boxed: they differ much in size.)
    Column(Box<ColumnWriter<W>>),
    /// A row writer.
    Row(Box<RowWriter<W>>),
}

impl<W: Write> Writer<W> {
    /// Go's `Push`.
    pub fn push(&mut self, vec: &Any) -> superdb::Result<()> {
        match self {
            Writer::Column(c) => c.push(vec),
            Writer::Row(r) => r.push(vec),
        }
    }

    /// Go's `Close`, which returns the underlying writer.
    pub fn close(self) -> superdb::Result<W> {
        match self {
            Writer::Column(c) => c.close(),
            Writer::Row(r) => r.close(),
        }
    }
}

/// Go's `ColumnWriter`: encodes the vectors pushed to it into column
/// frames of about the frame cap values, in one super frame.
pub struct ColumnWriter<W: Write> {
    writer: W,
    dynamic: DynamicBuilder,
    sctx: Context,
    fuser: TypeFuser,
    size: u64,
    /// The number of values after which a frame ends.
    pub frame_cap: u64,
    zone_maps: ZoneMaps,
}

impl<W: Write> ColumnWriter<W> {
    /// Go's `NewColumnWriter`.
    pub fn new(w: W) -> ColumnWriter<W> {
        ColumnWriter::with_cap(w, DEFAULT_FRAME_CAP)
    }

    /// Go's `NewColumnWriterWithCap`.
    pub fn with_cap(w: W, frame_cap: u64) -> ColumnWriter<W> {
        let sctx = Context::new();
        ColumnWriter {
            writer: w,
            dynamic: DynamicBuilder::new(),
            fuser: TypeFuser::new(&sctx),
            zone_maps: ZoneMaps::new(&sctx),
            sctx,
            size: 0,
            frame_cap,
        }
    }

    /// Go's `Close`: writes the last frame and the super footer and
    /// returns the underlying writer.
    pub fn close(mut self) -> superdb::Result<W> {
        self.push_frame()?;
        let mut zone_maps = self.encode_zone_map_frame()?;
        let fused = self.fuser.type_bytes()?;
        if fused.is_empty() {
            // Zone maps are read with the fused type, which is too deep.
            zone_maps.clear();
        }
        write_footer(&mut self.writer, self.size, &fused, &zone_maps)?;
        Ok(self.writer)
    }

    /// Go's `WriteSuperFrame`: writes the whole super frame from `vec` in
    /// frames of at most the frame cap values, and returns its size.  It's
    /// called once, without [`push`](ColumnWriter::push).
    pub fn write_super_frame(&mut self, vec: &Any) -> superdb::Result<u64> {
        let n = u64::from(vec.len());
        if self.frame_cap == 0 || n <= self.frame_cap {
            self.push(vec)?;
        } else {
            let mut off = 0;
            while off < n {
                let end = (off + self.frame_cap).min(n);
                let index: Vec<u32> = (off as u32..end as u32).collect();
                self.push(&pick(vec, &index))?;
                off = end;
            }
        }
        self.push_frame()?;
        Ok(self.size)
    }

    /// Go's `FusedType`: the fused type of the values written so far, in
    /// the writer's context, or `None` if none were.
    pub fn fused_type(&mut self) -> Option<Type> {
        self.fuser.fused_type()
    }

    /// Go's `Push`: appends the values of `vec` to the current frame, which
    /// is written if that brings it to the frame cap.
    pub fn push(&mut self, vec: &Any) -> superdb::Result<()> {
        if !vec.is_empty() {
            self.dynamic.write(vec);
            if u64::from(self.dynamic.len()) >= self.frame_cap {
                return self.push_frame();
            }
        }
        Ok(())
    }

    /// Go's `pushFrame`: encodes the values pushed so far into a column
    /// frame and writes it.
    fn push_frame(&mut self) -> superdb::Result<()> {
        let vec = self.dynamic.build_dynamic();
        if vec.is_empty() {
            return Ok(());
        }
        self.write_encoded(encode_frame(&vec)?)
    }

    /// Writes a frame [`encode_frame`] encoded, which may have been on
    /// another thread, after the frames written so far, ending the frame
    /// of any values pushed first.  (Go's `pushFrame` after it encodes.)
    pub fn write_encoded(&mut self, frame: EncodedFrame) -> superdb::Result<()> {
        if !self.dynamic.is_empty() {
            self.push_frame()?;
        }
        self.writer.write_all(&frame.bytes)?;
        let zone_maps = &mut self.zone_maps;
        frame
            .encoder
            .stats(&mut |path, min, max| zone_maps.collect(path, min, max));
        self.zone_maps.end_frame(self.size);
        self.size += frame.bytes.len() as u64;
        if let Some(t) = &frame.fused {
            self.fuser.fuse(t)?;
        }
        Ok(())
    }

    /// Go's `encodeZoneMapFrame`: the zone maps section of the super
    /// footer, which is a column frame of the zone map records of the super
    /// frame's column frames, or nothing if there are no column frames.
    fn encode_zone_map_frame(&mut self) -> superdb::Result<Vec<u8>> {
        let zone_maps = std::mem::replace(&mut self.zone_maps, ZoneMaps::new(&self.sctx));
        let Some(vals) = zone_maps.build() else {
            return Ok(Vec::new());
        };
        // Like the vectors of a column frame, the zone maps go through a
        // DynamicBuilder, which puts the vectors of unions in the order of
        // their types as the encoder requires.
        let Some(vec) = crate::from_values(&self.sctx, &vals) else {
            return Ok(Vec::new());
        };
        let mut b = DynamicBuilder::new();
        b.write(&vec);
        let vec = b.build_dynamic();
        let mut out = Vec::new();
        // The frame is a single record vector, whose type is its fused
        // type.
        let fused = vec.values[0].typ();
        write_column_frame(&mut out, &vec, Some(&fused))?;
        Ok(out)
    }
}

/// Enters the types with labels in the type values in `vec`, whose values
/// are in a row frame, in the frame's typedefs.
fn enter_labels(typedefs: &mut TypeDefsEncoder, vec: &Any) -> superdb::Result<()> {
    fn types(typedefs: &mut TypeDefsEncoder, tv: &TypeValue) -> superdb::Result<()> {
        let ids: BTreeSet<u32> = tv.ids().iter().copied().collect();
        for id in ids {
            typedefs.enter_labels(&tv.sctx().lookup_type(id)?)?;
        }
        Ok(())
    }
    let mut todo = vec![vec];
    while let Some(vec) = todo.pop() {
        match vec {
            Any::TypeValue(tv) => types(typedefs, tv)?,
            Any::Super(s) => {
                types(typedefs, &s.subtypes)?;
                todo.push(&s.values);
            }
            Any::Record(r) => todo.extend(&r.fields),
            Any::Array(a) => todo.push(&a.values),
            Any::Set(s) => todo.push(&s.values),
            Any::Map(m) => todo.extend([&m.keys, &m.values]),
            Any::Union(u) => todo.extend(&u.dynamic().values),
            Any::Dynamic(d) => todo.extend(&d.values),
            Any::Error(e) => todo.push(&e.vals),
            Any::Named(n) => todo.push(&n.any),
            Any::Option(o) => todo.push(&o.any),
            Any::Const(c) => todo.push(&c.any),
            Any::Dict(d) => todo.push(&d.any),
            Any::View(v) => todo.push(&v.any),
            Any::NoRip(n) => todo.push(&n.any),
            Any::Labeled(l) => todo.extend(&l.any),
            _ => {}
        }
    }
    Ok(())
}

/// A column frame encoded by [`encode_frame`], for
/// [`ColumnWriter::write_encoded`] to write.
pub struct EncodedFrame {
    bytes: Vec<u8>,
    /// The fused type of the frame's values, in a context of its own.
    fused: Option<Type>,
    encoder: DynamicEncoder,
}

/// Encodes the values of `vec` (as [`crate::vbuild::DynamicBuilder`]
/// builds them) as a column frame, for [`ColumnWriter::write_encoded`].
/// It needs no writer, so frames can be encoded on other threads and
/// written in order.
pub fn encode_frame(vec: &Dynamic) -> superdb::Result<EncodedFrame> {
    // The fused type of just the frame, which the writer fuses into the
    // super frame's.
    let fused = TypeFuser::new(&Context::new()).fuse_vecs_standalone(&vec.values)?;
    let mut bytes = Vec::new();
    let (encoder, _) = write_column_frame(&mut bytes, vec, fused.as_ref())?;
    Ok(EncodedFrame {
        bytes,
        fused,
        encoder,
    })
}

/// Go's `writeColumnFrame`: encodes `vec`, whose fused type is `fused`, as
/// a column frame and writes it to `w`.  It returns `vec`'s encoder and the
/// frame's header.
pub fn write_column_frame(
    w: &mut impl Write,
    vec: &Dynamic,
    fused: Option<&Type>,
) -> superdb::Result<(DynamicEncoder, ColumnHeader)> {
    let mut enc = DynamicEncoder::new(vec)?;
    let fused_id = match fused {
        Some(t) => enc.typedefs.lookup_fused_type(t)?,
        None => 0,
    };
    let (vtypes, locators, data_size) = enc.encode().map_err(|e| {
        superdb::Error::Message(format!("system error: could not encode BSUP vectors: {e}"))
    })?;
    let typedefs = enc.typedefs.bytes();
    let frame_size =
        (COLUMN_HEADER_SIZE + vtypes.len() + locators.len() + typedefs.len()) as u64 + data_size;
    let header = ColumnHeader {
        frame_size,
        fused_type: fused_id,
        vector_typedefs_size: vtypes.len() as u64,
        locators_size: locators.len() as u64,
        typedefs_size: typedefs.len() as u64,
    };
    let mut data = Vec::with_capacity(data_size as usize);
    enc.emit(&mut data);
    if data.len() as u64 != data_size {
        return Err(superdb::Error::Message(format!(
            "system error: BSUP data section is {} bytes but its segments were located in {data_size} bytes",
            data.len()
        )));
    }
    w.write_all(&header.serialize())?;
    w.write_all(&vtypes)?;
    w.write_all(&locators)?;
    w.write_all(&typedefs)?;
    w.write_all(&data)?;
    Ok((enc, header))
}

/// Go's `writeFooter`: writes the super footer of a super frame of `size`
/// bytes, if it has any frames, and returns its size.
fn write_footer(
    w: &mut impl Write,
    size: u64,
    fused: &[u8],
    zone_maps: &[u8],
) -> superdb::Result<u64> {
    if size == 0 {
        return Ok(0);
    }
    let footer_size =
        (SUPER_FOOTER_SIZE + fused.len() + zone_maps.len() + SUPER_FOOTER_TRAILER) as u64;
    let footer = SuperFooter {
        footer_size,
        fused_type_size: fused.len() as u64,
        zone_map_size: zone_maps.len() as u64,
        super_frame_size: size,
    };
    w.write_all(&footer.serialize())?;
    w.write_all(fused)?;
    w.write_all(zone_maps)?;
    w.write_all(&footer_size.to_le_bytes())?;
    Ok(footer_size)
}

/// Go's `RowWriter`: writes the values of the vectors pushed to it into
/// row frames of about the frame cap values, in one super frame.
pub struct RowWriter<W: Write> {
    writer: W,
    typedefs: TypeDefsEncoder,
    fuser: TypeFuser,
    superfuser: TypeFuser,
    size: u64,
    bytes: Vec<u8>,
    len: u64,
    /// The number of values after which a frame ends.
    pub frame_cap: u64,
    scratch: crate::scode::Builder,
}

impl<W: Write> RowWriter<W> {
    /// Go's `NewRowWriter`.
    pub fn new(w: W) -> RowWriter<W> {
        let sctx = Context::new();
        RowWriter {
            writer: w,
            typedefs: TypeDefsEncoder::new(),
            fuser: TypeFuser::new(&sctx),
            superfuser: TypeFuser::new(&sctx),
            size: 0,
            bytes: Vec::new(),
            len: 0,
            frame_cap: DEFAULT_FRAME_CAP,
            scratch: crate::scode::Builder::new(),
        }
    }

    /// Go's `Push`: appends the values of `vec` to the current frame, which
    /// is written if that brings it to the frame cap.
    pub fn push(&mut self, vec: &Any) -> superdb::Result<()> {
        self.fuser.fuse_vec(vec)?;
        self.superfuser.fuse_vec(vec)?;
        // The type of each value, looked up when the first value of each
        // vector of a dynamic is written (as Go looks up each value's), or
        // once for the vector.
        let mut ids: Vec<Option<u32>> = match vec {
            Any::Dynamic(d) => vec![None; d.values.len()],
            _ => vec![None],
        };
        for slot in 0..vec.len() {
            let id = match vec {
                Any::Dynamic(d) => {
                    let tag = d.tags[slot as usize] as usize;
                    match ids[tag] {
                        Some(id) => id,
                        None => *ids[tag].insert(self.typedefs.lookup_type(&d.values[tag].typ())?),
                    }
                }
                _ if crate::type_at_is_dynamic(vec) => {
                    self.typedefs.lookup_type(&crate::type_at(vec, slot))?
                }
                _ => match ids[0] {
                    Some(id) => id,
                    None => *ids[0].insert(self.typedefs.lookup_type(&vec.typ())?),
                },
            };
            self.scratch.truncate();
            vec.serialize(&mut self.scratch, slot);
            let body = crate::scode::body(self.scratch.bytes());
            crate::scode::put_uvarint(&mut self.bytes, u64::from(id));
            crate::scode::put_uvarint(&mut self.bytes, body.len() as u64);
            self.bytes.extend_from_slice(body);
        }
        if superdb::labels_exist() {
            enter_labels(&mut self.typedefs, vec)?;
        }
        self.len += u64::from(vec.len());
        if self.len >= self.frame_cap {
            return self.push_frame();
        }
        Ok(())
    }

    /// Go's `pushFrame`.
    fn push_frame(&mut self) -> superdb::Result<()> {
        if self.bytes.is_empty() {
            return Ok(());
        }
        let fused = self
            .fuser
            .fused_type()
            .expect("a frame with values has a fused type");
        let fused_id = self.typedefs.lookup_fused_type(&fused)?;
        let typedefs = self.typedefs.bytes();
        let header = RowHeader {
            frame_size: (ROW_HEADER_SIZE + typedefs.len() + self.bytes.len()) as u64,
            fused_type: fused_id,
            typedefs_size: typedefs.len() as u64,
            control: false,
        };
        self.writer.write_all(&header.serialize())?;
        self.writer.write_all(&typedefs)?;
        self.writer.write_all(&self.bytes)?;
        self.size += header.frame_size;
        self.fuser.reset();
        self.bytes.clear();
        self.len = 0;
        self.typedefs.reset();
        Ok(())
    }

    /// Go's `Close`: writes the last frame and the super footer (with no
    /// zone maps) and returns the underlying writer.
    pub fn close(mut self) -> superdb::Result<W> {
        self.end_super_frame()?;
        Ok(self.writer)
    }

    /// Go's `EndSuperFrame`: writes the last frame and the super footer,
    /// and returns the size of the super frame, footer included.
    pub fn end_super_frame(&mut self) -> superdb::Result<u64> {
        self.push_frame()?;
        let n = write_footer(
            &mut self.writer,
            self.size,
            &self.superfuser.type_bytes()?,
            &[],
        )?;
        self.size += n;
        Ok(self.size)
    }
}

/// Go's `fuser`: fuses types into a type in the writer's context.
struct TypeFuser {
    sctx: Context,
    fuser: Fuser,
    /// Whether a type was too deep to fuse (only in a browser), which makes
    /// the fused type `any`.
    any: bool,
}

impl TypeFuser {
    fn new(sctx: &Context) -> TypeFuser {
        TypeFuser {
            sctx: sctx.clone(),
            fuser: Fuser::new(sctx),
            any: false,
        }
    }

    fn fuse(&mut self, typ: &Type) -> superdb::Result<()> {
        let res = self
            .sctx
            .translate_type(typ)
            .and_then(|t| self.fuser.fuse(&t));
        match res {
            Err(e) if superdb::fuse_too_deep(&e) => {
                self.any = true;
                Ok(())
            }
            res => res,
        }
    }

    fn fused_type(&mut self) -> Option<Type> {
        match self.any {
            true => Some(Type::ANY),
            false => self.fuser.fused_type(),
        }
    }

    fn fuse_vec(&mut self, vec: &Any) -> superdb::Result<()> {
        if vec.is_empty() {
            return Ok(());
        }
        match vec {
            Any::Dynamic(d) => {
                for v in &d.values {
                    self.fuse_vec(v)?;
                }
                Ok(())
            }
            _ if crate::type_at_is_dynamic(vec) => {
                // A dynamic under a wrapper: fuse the type of each value.
                for slot in 0..vec.len() {
                    self.fuse(&crate::type_at(vec, slot))?;
                }
                Ok(())
            }
            _ => self.fuse(&vec.typ()),
        }
    }

    /// Go's `fuseVecsStandalone`: the fused type of `vecs` alone.
    fn fuse_vecs_standalone(&self, vecs: &[Any]) -> superdb::Result<Option<Type>> {
        let mut f = Fuser::new(&self.sctx);
        for v in vecs {
            match self.sctx.translate_type(&v.typ()).and_then(|t| f.fuse(&t)) {
                Err(e) if superdb::fuse_too_deep(&e) => return Ok(Some(Type::ANY)),
                res => res?,
            }
        }
        Ok(f.fused_type())
    }

    /// Go's `typeBytes`: the fused type as a type value's body, or nothing.
    fn type_bytes(&mut self) -> superdb::Result<Vec<u8>> {
        match self.fuser.fused_type() {
            Some(t) if !self.any => Ok(superdb::encode_fused_type_value(&t)),
            _ => Ok(Vec::new()),
        }
    }

    fn reset(&mut self) {
        self.fuser = Fuser::new(&self.sctx);
        self.any = false;
    }
}
