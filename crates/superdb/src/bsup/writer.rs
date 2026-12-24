//! The BSUP writer, which writes row frames or column frames.

use std::collections::HashMap;
use std::io::Write;

use super::colwriter::{encode_column_frame, has_vector_encoding, stats, vector_depth, Column};
use super::zonemap::ZoneMaps;
use super::{
    version_bytes, COLUMN_HEADER_SIZE, COLUMN_MAGIC, CONTROL_MAGIC, ROW_HEADER_SIZE, ROW_MAGIC,
    SUPER_FOOTER_SIZE, SUPER_FOOTER_TRAILER, SUPER_MAGIC,
};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::fuser::Fuser;
use crate::typedefs::{TypeDefsEncoder, MAX_TYPE_DEPTH};
use crate::types::Type;
use crate::value::Value;
use crate::varint::put_uvarint;

/// Options for a [`Writer`].
#[derive(Clone, Debug)]
pub struct WriterOptions {
    /// The maximum number of values in a frame.
    pub frame_values: usize,
    /// The size in bytes of a frame's values section above which the frame
    /// is ended.
    pub frame_bytes: usize,
    /// The number of frames after which the super frame is ended.  Each
    /// super frame ends with a footer that summarizes it.  `None` means the
    /// super frame ends only when [`Writer::end_super_frame`] or
    /// [`Writer::finish`] is called.
    pub super_frame_frames: Option<usize>,
    /// Whether values are written in column frames, which hold the values
    /// of each field together, compressed, instead of in row frames.
    /// Column frames are usually smaller, and each super footer has their
    /// zone maps (the least and greatest values of the fields of each
    /// frame), which let SuperDB skip the frames that can't match a query.
    /// The values of a frame are held in memory until the frame is written.
    /// (A value of a type that has no vector encoding yet, like `int128`
    /// or `decimal`, is written in a row frame, in a super frame apart
    /// from those of the column frames, with no zone maps.)
    pub column_frames: bool,
}

impl Default for WriterOptions {
    fn default() -> Self {
        WriterOptions {
            frame_values: 20_000,
            frame_bytes: 8 * 1024 * 1024,
            super_frame_frames: None,
            column_frames: false,
        }
    }
}

/// Writes super-structured values to BSUP row frames or, if
/// [`WriterOptions::column_frames`] is set, column frames.
///
/// Values are buffered into frames, so [`Writer::finish`] must be called to
/// write the last frame and the super footer.  (Dropping the writer calls
/// `finish` but ignores any error.)
///
/// The writer has its own [`Context`], into which the types of the values
/// written are translated.  A type name may be bound to only one type in a
/// context, so writing a value whose type binds a name to a type other than
/// the one it was bound to earlier fails with [`Error::Redefined`].
pub struct Writer<W: Write> {
    sctx: Context,
    w: Option<W>,
    opts: WriterOptions,
    typedefs: TypeDefsEncoder,
    values: Vec<u8>,
    count: usize,
    frames: usize,
    frame_fuser: Fuser,
    super_fuser: Fuser,
    /// Whether a type of the current frame (or super frame) was too deep
    /// to fuse (only in a browser), which makes its fused type `any`.
    frame_any: bool,
    super_any: bool,
    size: u64,
    scratch: Vec<u8>,
    columns: Columns,
    /// The zone maps of the column frames of the current super frame.
    zone_maps: ZoneMaps,
    /// Set if the current super frame has the row frames of values that
    /// have no vector encoding (when column frames are written).
    rows: bool,
}

/// The values of a column frame as they're gathered.
#[derive(Default)]
struct Columns {
    /// The column of each type of value in the frame, in order of the
    /// first value of each type.
    roots: Vec<(Type, Column)>,
    /// The index in `roots` of each type.
    index: HashMap<Type, usize>,
    /// The index in `roots` of the column of each value.
    tags: Vec<u32>,
    /// The types of the frame's type values and of its values of super
    /// types, entered as they're gathered to check that they can be (the
    /// frame's table is made when it's encoded).
    types: TypeDefsEncoder,
    /// The size of the values as rows, which bounds the frame.
    bytes: usize,
    /// Set if a value was partly gathered when it failed, after which the
    /// frame can't be written.
    failed: bool,
}

impl<W: Write> Writer<W> {
    /// Returns a writer to `w` with the default options.
    pub fn new(w: W) -> Writer<W> {
        Writer::with_options(w, WriterOptions::default())
    }

    /// Returns a writer to `w` with `opts`.
    pub fn with_options(w: W, opts: WriterOptions) -> Writer<W> {
        let sctx = Context::new();
        Writer {
            frame_fuser: Fuser::new(&sctx),
            zone_maps: ZoneMaps::new(&sctx),
            super_fuser: Fuser::new(&sctx),
            frame_any: false,
            super_any: false,
            sctx,
            w: Some(w),
            opts,
            typedefs: TypeDefsEncoder::new(),
            values: Vec::new(),
            count: 0,
            frames: 0,
            size: 0,
            scratch: Vec::new(),
            columns: Columns::default(),

            rows: false,
        }
    }

    /// Writes `value`.
    pub fn write_value(&mut self, value: &Value) -> Result<()> {
        let ty = value.try_typ(&self.sctx)?;
        // Encoding the value as a row checks that its parts have the types
        // their containers give them.
        self.scratch.clear();
        let depth = value.encode_checked(&mut self.scratch)?;
        if self.opts.column_frames && self.gather(value, &ty, depth)? {
            self.columns.bytes += self.scratch.len();
        } else {
            let id = self.typedefs.lookup_type(&ty)?;
            enter_labels(&mut self.typedefs, value)?;
            // The type of a value is nested no more than MAX_TYPE_DEPTH
            // deep, which bounds the depth of the fused types in frame
            // headers (see MAX_FUSED_TYPE_DEPTH).  (A value in a column
            // frame has a type no deeper than its vectors.)
            if self.typedefs.depth(id) > MAX_TYPE_DEPTH {
                return Err(Error::msg(format!(
                    "type nested more than {MAX_TYPE_DEPTH} deep"
                )));
            }
            put_uvarint(&mut self.values, u64::from(id));
            put_uvarint(&mut self.values, self.scratch.len() as u64);
            self.values.extend_from_slice(&self.scratch);
        }
        // A fused type too deep for the fuser (in a browser) is `any` (see
        // TypeDefsEncoder::lookup_fused_type).
        if let Err(e) = self.frame_fuser.fuse(&ty) {
            if !crate::fuser::is_too_deep(&e) {
                return Err(e);
            }
            self.frame_any = true;
        }
        if let Err(e) = self.super_fuser.fuse(&ty) {
            if !crate::fuser::is_too_deep(&e) {
                return Err(e);
            }
            self.super_any = true;
        }
        self.count += 1;
        if self.count >= self.opts.frame_values
            || self.values.len() + self.columns.bytes >= self.opts.frame_bytes
        {
            self.end_frame()?;
        }
        Ok(())
    }

    /// Adds `value`, whose deepest part is at `depth`, to the columns of
    /// the current frame.  It returns false if the type of the value has
    /// no vector encoding, or its vectors would be nested more deeply than
    /// a reader allows, in which case the value is to be written as a row.
    fn gather(&mut self, value: &Value, ty: &Type, depth: usize) -> Result<bool> {
        if self.columns.failed {
            return Err(Error::msg("BSUP writer failed in a column frame"));
        }
        let slot = self.columns.index.get(ty).copied();
        // The vector of a part of a value is one deeper than the part, and
        // a dict vector has a vector of its values (see vector_depth).
        let rows = depth + 2 > crate::MAX_DEPTH
            || slot.is_none() && (!has_vector_encoding(ty) || vector_depth(ty) > crate::MAX_DEPTH);
        // The row frames of values with no vector encoding are in super
        // frames of their own, in order with the rest, so that the zone
        // maps of a super frame cover every frame of values in it.
        if rows != self.rows && (self.count > 0 || self.size > 0) {
            self.end_super_frame()?;
        }
        self.rows = rows;
        if rows {
            return Ok(false);
        }
        let c = &mut self.columns;
        let slot = slot.unwrap_or_else(|| {
            c.roots.push((ty.clone(), Column::new(ty)));
            c.index.insert(ty.clone(), c.roots.len() - 1);
            c.roots.len() - 1
        });
        if let Err(err) = c.roots[slot].1.append(value, &mut c.types) {
            c.failed = true;
            return Err(err);
        }
        c.tags.push(slot as u32);
        Ok(true)
    }

    /// Writes a Rust value with the static type of `T` (see
    /// [`crate::to_value`]).
    pub fn write<T: serde::Serialize + serde::de::DeserializeOwned>(
        &mut self,
        value: &T,
    ) -> Result<()> {
        // A value whose type is inferred gets its types in the writer's
        // context, so they needn't be translated (and cached) there.
        self.write_value(&crate::to_value_in(&self.sctx, value)?)
    }

    /// Writes a Rust value with a type inferred from the value (see
    /// [`crate::to_value_untyped`]).
    pub fn write_untyped<T: serde::Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        let v = value.serialize(crate::ser::Serializer::new(&self.sctx))?;
        self.write_value(&v)
    }

    /// Writes a control message, which a reader delivers in order with the
    /// values (see [`super::Item`]).  It ends the current frame and writes
    /// the message in a control frame of its own.
    pub fn write_control(&mut self, value: &Value) -> Result<()> {
        self.end_frame()?;
        let ty = value.try_typ(&self.sctx)?;
        let mut typedefs = TypeDefsEncoder::new();
        let mut body = Vec::new();
        value.encode_checked(&mut body)?;
        let mut values = Vec::new();
        put_uvarint(&mut values, u64::from(typedefs.lookup_type(&ty)?));
        put_uvarint(&mut values, body.len() as u64);
        values.extend_from_slice(&body);
        let fused = typedefs.lookup_type(&ty)?;
        enter_labels(&mut typedefs, value)?;
        self.write_frame(CONTROL_MAGIC, fused, &typedefs.bytes(), &values)
    }

    /// Returns the number of values in the current frame.
    pub fn frame_len(&self) -> usize {
        self.count
    }

    /// Ends the current frame, writing it if it has any values.
    pub fn end_frame(&mut self) -> Result<()> {
        if !self.columns.tags.is_empty() {
            return self.end_column_frame();
        }
        if self.values.is_empty() {
            return Ok(());
        }
        let fused = match self.frame_any {
            true => Type::ANY,
            false => self
                .frame_fuser
                .fused_type()
                .expect("a frame with values has a fused type"),
        };
        let fused = self.typedefs.lookup_fused_type(&fused)?;
        let typedefs = self.typedefs.bytes();
        let values = std::mem::take(&mut self.values);
        self.write_frame(ROW_MAGIC, fused, &typedefs, &values)?;
        self.values = values;
        self.values.clear();
        self.typedefs.reset();
        self.frame_done()
    }

    /// Writes the values gathered in columns as a column frame.
    fn end_column_frame(&mut self) -> Result<()> {
        let columns = std::mem::take(&mut self.columns);
        if columns.failed {
            self.columns.failed = true;
            return Err(Error::msg("BSUP writer failed in a column frame"));
        }
        let fused = match self.frame_any {
            true => Type::ANY,
            false => self
                .frame_fuser
                .fused_type()
                .expect("a frame with values has a fused type"),
        };
        for (ty, col) in &columns.roots {
            let zone_maps = &mut self.zone_maps;
            stats(col, ty, &mut Vec::new(), &mut |path, min, max| {
                zone_maps.collect(path, min, max)
            });
        }
        let frame = column_frame(columns.roots, &columns.tags, &fused)?;
        let w = self
            .w
            .as_mut()
            .ok_or_else(|| Error::msg("BSUP writer is finished"))?;
        w.write_all(&frame)?;
        self.zone_maps.end_frame(self.size);
        self.size += frame.len() as u64;
        self.frame_done()
    }

    /// Starts the next frame after a frame is written.
    fn frame_done(&mut self) -> Result<()> {
        self.frame_fuser = Fuser::new(&self.sctx);
        self.frame_any = false;
        self.count = 0;
        self.frames += 1;
        if let Some(n) = self.opts.super_frame_frames {
            if self.frames >= n {
                self.end_super_frame()?;
            }
        }
        Ok(())
    }

    fn write_frame(
        &mut self,
        magic: &[u8; 4],
        fused: u32,
        typedefs: &[u8],
        values: &[u8],
    ) -> Result<()> {
        let frame_size = (ROW_HEADER_SIZE + typedefs.len() + values.len()) as u64;
        let mut header = [0u8; ROW_HEADER_SIZE];
        header[..4].copy_from_slice(magic);
        header[4..6].copy_from_slice(&version_bytes());
        header[6..14].copy_from_slice(&frame_size.to_le_bytes());
        header[14..18].copy_from_slice(&fused.to_le_bytes());
        header[18..26].copy_from_slice(&(typedefs.len() as u64).to_le_bytes());
        let w = self
            .w
            .as_mut()
            .ok_or_else(|| Error::msg("BSUP writer is finished"))?;
        w.write_all(&header)?;
        w.write_all(typedefs)?;
        w.write_all(values)?;
        self.size += frame_size;
        Ok(())
    }

    /// Ends the current frame and the current super frame, writing its
    /// super footer.  Values written afterward start a new super frame.
    pub fn end_super_frame(&mut self) -> Result<()> {
        self.end_frame()?;
        if self.size == 0 {
            return Ok(());
        }
        let fused = match self.super_fuser.fused_type().filter(|_| !self.super_any) {
            // The fused type is deeper than the types of values may be,
            // and, if the values' types are deep enough (in a browser,
            // whose limit is lower), deeper than a reader allows, in which
            // case the footer has none, as if the super frame were empty.
            Some(t) => crate::typevalue::encode_fused_type_value(&t),
            None => Vec::new(),
        };
        let mut zone_maps = self.encode_zone_maps()?;
        if fused.is_empty() {
            // Zone maps are read with the fused type.
            zone_maps.clear();
        }
        let footer_size =
            (SUPER_FOOTER_SIZE + fused.len() + zone_maps.len() + SUPER_FOOTER_TRAILER) as u64;
        let mut footer = Vec::with_capacity(footer_size as usize);
        footer.extend_from_slice(SUPER_MAGIC);
        footer.extend_from_slice(&version_bytes());
        footer.extend_from_slice(&footer_size.to_le_bytes());
        footer.extend_from_slice(&(fused.len() as u64).to_le_bytes());
        footer.extend_from_slice(&(zone_maps.len() as u64).to_le_bytes());
        footer.extend_from_slice(&self.size.to_le_bytes());
        footer.extend_from_slice(&fused);
        footer.extend_from_slice(&zone_maps);
        footer.extend_from_slice(&footer_size.to_le_bytes());
        let w = self
            .w
            .as_mut()
            .ok_or_else(|| Error::msg("BSUP writer is finished"))?;
        w.write_all(&footer)?;
        self.size = 0;
        self.frames = 0;
        self.super_fuser = Fuser::new(&self.sctx);
        self.super_any = false;
        Ok(())
    }

    /// Returns the zone maps section of the super footer: a column frame
    /// of the zone map of each column frame of the super frame, which is
    /// empty if there are none.
    fn encode_zone_maps(&mut self) -> Result<Vec<u8>> {
        let Some(vals) = std::mem::replace(&mut self.zone_maps, ZoneMaps::new(&self.sctx)).build()
        else {
            return Ok(Vec::new());
        };
        // The zone maps all have one type, which is the frame's fused
        // type.
        let ty = vals[0].try_typ(&self.sctx)?;
        let mut col = Column::new(&ty);
        let mut types = TypeDefsEncoder::new();
        for v in &vals {
            col.append(v, &mut types)?;
        }
        column_frame(vec![(ty.clone(), col)], &[], &ty)
    }

    /// Ends the super frame, flushes the underlying writer, and returns it.
    pub fn finish(mut self) -> Result<W> {
        self.end_super_frame()?;
        let mut w = self.w.take().expect("writer is present until finished");
        w.flush()?;
        Ok(w)
    }

    /// Returns a reference to the underlying writer.
    pub fn get_ref(&self) -> &W {
        self.w.as_ref().expect("writer is present until finished")
    }

    /// Returns a mutable reference to the underlying writer (e.g., to
    /// flush it after a control message).  Writing to it directly corrupts
    /// the output.
    pub fn get_mut(&mut self) -> &mut W {
        self.w.as_mut().expect("writer is present until finished")
    }
}

/// Enters the types with labels in the type values in `value`, a value of a
/// row frame, in the frame's typedefs.
fn enter_labels(typedefs: &mut TypeDefsEncoder, value: &Value) -> Result<()> {
    if !crate::labels_exist() {
        return Ok(());
    }
    let mut todo = vec![value];
    while let Some(v) = todo.pop() {
        match v {
            Value::Type(t) => typedefs.enter_labels(t)?,
            Value::Super(_, v, t) => {
                typedefs.enter_labels(t)?;
                todo.push(v);
            }
            Value::Record(fields) => todo.extend(fields.iter().map(|f| &f.1)),
            Value::Array(_, vs) | Value::Set(_, vs) => todo.extend(vs),
            Value::Map(_, _, entries) => todo.extend(entries.iter().flat_map(|(k, v)| [k, v])),
            Value::Union(_, v)
            | Value::Error(v)
            | Value::Named(_, v)
            | Value::Ref(_, v)
            | Value::Option(_, Some(v)) => todo.push(v),
            _ => {}
        }
    }
    Ok(())
}

/// Returns a column frame of the values in `roots` (see
/// [`encode_column_frame`]), where `types` has the types of the type values
/// in the columns and `fused` is the fused type of the values.
fn column_frame(roots: Vec<(Type, Column)>, tags: &[u32], fused: &Type) -> Result<Vec<u8>> {
    // The fused type is in the table of the types of type values, after
    // those of the vectors, as SuperDB enters them.
    let mut types = TypeDefsEncoder::new();
    let frame = encode_column_frame(roots, tags, &mut types)?;
    let fused = types.lookup_fused_type(fused)?;
    let type_values = types.bytes();
    let sections = [
        &frame.vector_typedefs,
        &frame.locators,
        &type_values,
        &frame.data,
    ];
    let size = COLUMN_HEADER_SIZE + sections.iter().map(|s| s.len()).sum::<usize>();
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(COLUMN_MAGIC);
    out.extend_from_slice(&version_bytes());
    out.extend_from_slice(&(size as u64).to_le_bytes());
    out.extend_from_slice(&fused.to_le_bytes());
    out.extend_from_slice(&(frame.vector_typedefs.len() as u64).to_le_bytes());
    out.extend_from_slice(&(frame.locators.len() as u64).to_le_bytes());
    out.extend_from_slice(&(type_values.len() as u64).to_le_bytes());
    for s in sections {
        out.extend_from_slice(s);
    }
    Ok(out)
}

impl<W: Write> Drop for Writer<W> {
    fn drop(&mut self) {
        if self.w.is_some() {
            let _ = self.end_super_frame();
            if let Some(w) = self.w.as_mut() {
                let _ = w.flush();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Serialize, serde::Deserialize)]
    struct S {
        a: i64,
    }

    #[test]
    fn parts_must_have_their_containers_types() {
        // In row frames as in column frames, a value whose parts don't
        // have the types its containers give them (here, a record with
        // two fields named "a" or a string in an array of records) can't
        // be written, since its encoding would be corrupt.
        let sctx = Context::new();
        let rt = sctx
            .lookup_type_record(vec![crate::Field::new("a", Type::INT64)])
            .unwrap();
        let dup = Value::Record(vec![
            ("a".into(), Value::Int64(1)),
            ("a".into(), Value::Int64(2)),
        ]);
        let bad = [
            dup.clone(),
            Value::Array(rt.clone(), vec![dup.clone()]),
            Value::Option(rt.clone(), Some(Box::new(dup.clone()))),
            Value::Record(vec![(
                "x".into(),
                Value::Array(rt.clone(), vec![dup.clone()]),
            )]),
            Value::Array(rt.clone(), vec![Value::String("s".into())]),
            Value::Record(vec![("x".into(), dup.clone())]),
            // A super(all) value's type isn't checked against its value's,
            // so only the check for duplicate fields catches this one.
            Value::Super(Type::ALL, Box::new(dup.clone()), rt.clone()),
        ];
        for column_frames in [false, true] {
            for v in &bad {
                let opts = WriterOptions {
                    column_frames,
                    ..WriterOptions::default()
                };
                let mut w = Writer::with_options(Vec::new(), opts);
                assert!(w.write_value(v).is_err(), "{v:?} in {column_frames}");
            }
        }
    }

    #[test]
    fn untyped_writes_dont_grow_the_context() {
        // A value whose type is inferred is built in the writer's context,
        // so writing many adds no translations there.
        let mut w = Writer::new(Vec::new());
        for _ in 0..(crate::context::MAX_TRANSLATED + 100) {
            w.write_untyped(&vec![S { a: 1 }]).unwrap();
        }
        assert_eq!(w.sctx.n_translated(), 0);
        assert_eq!(w.sctx.n_types(), 2);
        // Values from fresh contexts are translated, but the cache of their
        // translations is bounded.
        for _ in 0..(crate::context::MAX_TRANSLATED + 100) {
            w.write_value(&crate::to_value_untyped(&vec![S { a: 1 }]).unwrap())
                .unwrap();
        }
        assert!(w.sctx.n_translated() <= crate::context::MAX_TRANSLATED);
        assert_eq!(w.sctx.n_types(), 2);
        let bytes = w.finish().unwrap();
        let mut r = super::super::Reader::new(&bytes[..]);
        assert_eq!(r.next_value().unwrap().unwrap().to_string(), "[{a:1}]");
    }

    #[test]
    fn rebinding_across_streams_names_the_type() {
        let mut bytes = Vec::new();
        for inner in [Type::INT64, Type::STRING] {
            let c = Context::new();
            let Type::Named(foo) = c.lookup_type_named("foo", &inner).unwrap() else {
                unreachable!()
            };
            let v = if inner == Type::INT64 {
                Value::Int64(1)
            } else {
                Value::String("x".into())
            };
            let mut w = Writer::new(Vec::new());
            w.write_value(&Value::Named(foo, Box::new(v))).unwrap();
            bytes.extend(w.finish().unwrap());
        }
        let mut r = super::super::Reader::new(&bytes[..]);
        assert_eq!(r.next_value().unwrap().unwrap().to_string(), "1::foo");
        let err = r.next_value().unwrap_err();
        assert_eq!(err.to_string(), r#"type "foo" redefined"#);
    }
}
