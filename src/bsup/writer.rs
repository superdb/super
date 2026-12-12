//! The BSUP writer, which writes row frames or column frames.

use std::collections::HashMap;
use std::io::Write;

use super::colwriter::{encode_column_frame, has_vector_encoding, stats, Column};
use super::zonemap::ZoneMaps;
use super::{
    version_bytes, COLUMN_HEADER_SIZE, COLUMN_MAGIC, CONTROL_MAGIC, ROW_HEADER_SIZE, ROW_MAGIC,
    SUPER_FOOTER_SIZE, SUPER_FOOTER_TRAILER, SUPER_MAGIC,
};
use crate::error::{Error, Result};
use crate::fuser::Fuser;
use crate::typedefs::TypeDefsEncoder;
use crate::types::Type;
use crate::typevalue::encode_type_value;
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
/// A type name may be bound to only one type in a BSUP file (as in a
/// SuperDB type context), so writing a value whose type binds a name to a
/// type other than the one it was bound to earlier fails with
/// [`Error::Redefined`].
pub struct Writer<W: Write> {
    w: Option<W>,
    opts: WriterOptions,
    typedefs: TypeDefsEncoder,
    values: Vec<u8>,
    count: usize,
    frames: usize,
    frame_fuser: Fuser,
    super_fuser: Fuser,
    size: u64,
    names: HashMap<String, Type>,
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
    /// types.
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
        Writer {
            w: Some(w),
            opts,
            typedefs: TypeDefsEncoder::new(),
            values: Vec::new(),
            count: 0,
            frames: 0,
            frame_fuser: Fuser::new(),
            super_fuser: Fuser::new(),
            size: 0,
            names: HashMap::new(),
            scratch: Vec::new(),
            columns: Columns::default(),
            zone_maps: ZoneMaps::default(),
            rows: false,
        }
    }

    /// Writes `value`.
    pub fn write_value(&mut self, value: &Value) -> Result<()> {
        let ty = value.typ();
        self.check_names(&ty)?;
        // Encoding the value as a row also checks it.
        self.scratch.clear();
        value.encode_body(&mut self.scratch)?;
        if self.opts.column_frames && self.gather(value, &ty)? {
            self.columns.bytes += self.scratch.len();
        } else {
            let id = self.typedefs.lookup(&ty)?;
            put_uvarint(&mut self.values, u64::from(id));
            put_uvarint(&mut self.values, self.scratch.len() as u64);
            self.values.extend_from_slice(&self.scratch);
        }
        self.frame_fuser.fuse(&ty);
        self.super_fuser.fuse(&ty);
        self.count += 1;
        if self.count >= self.opts.frame_values
            || self.values.len() + self.columns.bytes >= self.opts.frame_bytes
        {
            self.end_frame()?;
        }
        Ok(())
    }

    /// Adds `value` to the columns of the current frame.  It returns false
    /// if the type of the value has no vector encoding, in which case the
    /// value is to be written as a row.
    fn gather(&mut self, value: &Value, ty: &Type) -> Result<bool> {
        if self.columns.failed {
            return Err(Error::msg("BSUP writer failed in a column frame"));
        }
        let slot = self.columns.index.get(ty).copied();
        let rows = slot.is_none() && !has_vector_encoding(ty);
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
        self.write_value(&crate::to_value(value)?)
    }

    /// Writes a Rust value with a type inferred from the value (see
    /// [`crate::to_value_untyped`]).
    pub fn write_untyped<T: serde::Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.write_value(&crate::to_value_untyped(value)?)
    }

    /// Writes a control message, which a reader delivers in order with the
    /// values (see [`super::Item`]).  It ends the current frame and writes
    /// the message in a control frame of its own.
    pub fn write_control(&mut self, value: &Value) -> Result<()> {
        self.end_frame()?;
        let ty = value.typ();
        self.check_names(&ty)?;
        let mut typedefs = TypeDefsEncoder::new();
        let mut body = Vec::new();
        value.encode_body(&mut body)?;
        let mut values = Vec::new();
        put_uvarint(&mut values, u64::from(typedefs.lookup(&ty)?));
        put_uvarint(&mut values, body.len() as u64);
        values.extend_from_slice(&body);
        let fused = typedefs.lookup(&ty)?;
        self.write_frame(CONTROL_MAGIC, fused, &typedefs.encode(), &values)
    }

    /// Ends the current frame, writing it if it has any values.
    pub fn end_frame(&mut self) -> Result<()> {
        if !self.columns.tags.is_empty() {
            return self.end_column_frame();
        }
        if self.values.is_empty() {
            return Ok(());
        }
        let fused = self
            .frame_fuser
            .fused_type()
            .expect("a frame with values has a fused type");
        let fused = self.typedefs.lookup(&fused)?;
        let typedefs = self.typedefs.encode();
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
        let fused = self
            .frame_fuser
            .fused_type()
            .expect("a frame with values has a fused type");
        for (ty, col) in &columns.roots {
            let zone_maps = &mut self.zone_maps;
            stats(col, ty, &mut Vec::new(), &mut |path, min, max| {
                zone_maps.collect(path, min, max)
            });
        }
        let frame = column_frame(columns.roots, &columns.tags, columns.types, &fused)?;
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
        self.frame_fuser = Fuser::new();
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
        let fused = match self.super_fuser.fused_type() {
            Some(t) => encode_type_value(&t)?,
            None => Vec::new(),
        };
        let zone_maps = self.encode_zone_maps()?;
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
        self.super_fuser = Fuser::new();
        Ok(())
    }

    /// Returns the zone maps section of the super footer: a column frame
    /// of the zone map of each column frame of the super frame, which is
    /// empty if there are none.
    fn encode_zone_maps(&mut self) -> Result<Vec<u8>> {
        let Some(vals) = std::mem::take(&mut self.zone_maps).build() else {
            return Ok(Vec::new());
        };
        // The zone maps all have one type, which is the frame's fused
        // type.
        let ty = vals[0].typ();
        let mut col = Column::new(&ty);
        let mut types = TypeDefsEncoder::new();
        for v in &vals {
            col.append(v, &mut types)?;
        }
        column_frame(vec![(ty.clone(), col)], &[], types, &ty)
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

    fn check_names(&mut self, ty: &Type) -> Result<()> {
        let mut seen = Vec::new();
        check_names(ty, &mut self.names, &mut seen)
    }
}

/// Returns a column frame of the values in `roots` (see
/// [`encode_column_frame`]), where `types` has the types of the type values
/// in the columns and `fused` is the fused type of the values.
fn column_frame(
    roots: Vec<(Type, Column)>,
    tags: &[u32],
    mut types: TypeDefsEncoder,
    fused: &Type,
) -> Result<Vec<u8>> {
    // The fused type is in the table of the types of type values.
    let fused = types.lookup(fused)?;
    let frame = encode_column_frame(roots, tags)?;
    let type_values = types.encode();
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

fn check_names(ty: &Type, names: &mut HashMap<String, Type>, seen: &mut Vec<String>) -> Result<()> {
    match ty {
        Type::Primitive(_) | Type::Enum(_) | Type::Decimal(..) => Ok(()),
        Type::Record(fields) => fields
            .iter()
            .try_for_each(|f| check_names(&f.ty, names, seen)),
        Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Super(t) | Type::Option(t) => {
            check_names(t, names, seen)
        }
        Type::Map(kv) => {
            check_names(&kv.0, names, seen)?;
            check_names(&kv.1, names, seen)
        }
        Type::Union(types) => types.iter().try_for_each(|t| check_names(t, names, seen)),
        Type::Named(n) => {
            if seen.iter().any(|s| s == n.name()) {
                return Ok(());
            }
            seen.push(n.name().to_string());
            match names.get(n.name()) {
                Some(bound) if bound != ty => return Err(Error::Redefined(n.name().to_string())),
                Some(_) => {}
                None => {
                    names.insert(n.name().to_string(), ty.clone());
                }
            }
            check_names(n.inner(), names, seen)
        }
    }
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
