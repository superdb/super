//! `super dev bsup` (Go's `cmd/super/dev/bsup`): dump a BSUP file's
//! metadata, a record for each header, typedef, vector locator, fused
//! type or zone map asked for.
//!
//! Go marshals its Go structs with `super.Marshaler` in the simple style,
//! which names a record type after its Go type (e.g., `ColumnHeader`);
//! these values are built to match, field by field.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::rc::Rc;
use std::sync::Arc;

use superdb::bsup::{
    ColumnHeader, LocatorReader, RawFrame, RawReader, RowHeader, Segment, SuperFooter,
    VERSION_MAJOR, VERSION_MINOR, new_zone_map_frame,
};
use superdb::{Context, Type, TypeDefs, TypeDefsMapper, Value};
use superdb_vector::loader::{FrameLoader, Shadow, unmarshal};
use superdb_vector::projection::Projection;

use crate::charm::{Command, CommandRef, Error, Spec};
use crate::cli::outputflags;
use crate::dev::Dev;
use crate::emitter::Output;
use crate::goflag::FlagSet;

/// The spec of `super dev bsup`.
pub fn spec() -> Spec {
    let mut s = Spec::new("bsup", Bsup::construct);
    s.usage = "bsup uri";
    s.short = "dump BSUP metadata";
    s.long = "\nbsup decodes an input uri and emits the metadata sections in the format desired.";
    s
}

struct Bsup {
    parent: CommandRef,
    output: outputflags::Flags,
    headers: Rc<Cell<bool>>,
    locators: Rc<Cell<bool>>,
    locbytes: Rc<Cell<bool>>,
    vtypedefs: Rc<Cell<bool>>,
    typedefs: Rc<Cell<bool>>,
    fused: Rc<Cell<bool>>,
    zone_maps: Rc<Cell<bool>>,
    limit: Rc<Cell<i64>>,
    framelimit: Rc<Cell<i64>>,
}

impl Bsup {
    fn construct(parent: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
        let mut output = outputflags::Flags::default();
        output.set_flags(fs);
        let headers = fs.bool_var("headers", true, "emit file's headers");
        let locators = fs.bool_var(
            "locators",
            false,
            "emit a record for each vector in a column frame's locators section",
        );
        let locbytes = fs.bool_var(
            "locatorbytes",
            false,
            "dump the raw bytes of column frame locators sections to stdout",
        );
        let vtypedefs = fs.bool_var(
            "vectortypedefs",
            false,
            "emit column frame vector typedefs tables",
        );
        let typedefs = fs.bool_var("typedefs", false, "emit file's typedefs table");
        let fused = fs.bool_var("fused", false, "emit the fused types");
        let zone_maps = fs.bool_var("zonemaps", false, "emit the zone maps in each super footer");
        let limit = fs.int_var("limit", 0, "cap number of values output");
        let framelimit = fs.int_var("framelimit", 0, "cap number of frames output");
        Ok(Rc::new(Bsup {
            parent: parent.expect("bsup has a parent").clone(),
            output,
            headers,
            locators,
            locbytes,
            vtypedefs,
            typedefs,
            fused,
            zone_maps,
            limit,
            framelimit,
        }))
    }
}

impl Command for Bsup {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn run(&self, args: &[String]) -> Result<(), Error> {
        let output = &self.output;
        Dev::root_of(&self.parent).cli.init(&[&|| output.init()])?;
        if args.len() != 1 {
            return Err("a single file is required".into());
        }
        let path = std::path::Path::new(&args[0]);
        let file =
            std::fs::File::open(path).map_err(|e| crate::goerr::file_error("open", path, &e))?;
        let mut reader = RawReader::new(std::io::BufReader::new(file));
        let mut d = Dumper {
            cmd: self,
            sctx: Context::new(),
            out: None,
            vals: Vec::new(),
            count: 0,
            frames: 0,
        };
        if self.locbytes.get() {
            return d.dump_locator_bytes(&mut reader);
        }
        d.out = Some(RefCell::new(output.open(&d.sctx)?));
        let mut res = d.dump(&mut reader);
        if let Err(e) = d.flush()
            && res.is_ok()
        {
            res = Err(e);
        }
        let out = d.out.take().expect("an output");
        if let Err(e) = out.into_inner().close()
            && res.is_ok()
        {
            res = Err(e.into());
        }
        res
    }
}

/// The state of a dump (the rest of Go's `Command`).
struct Dumper<'a> {
    cmd: &'a Bsup,
    sctx: Context,
    out: Option<RefCell<Box<dyn Output>>>,
    /// The values not yet written.
    vals: Vec<Value>,
    /// The values emitted.
    count: i64,
    /// The frames dumped.
    frames: i64,
}

fn err(e: superdb::Error) -> Error {
    e.to_string().into()
}

impl Dumper<'_> {
    fn dump<R: std::io::Read>(&mut self, reader: &mut RawReader<R>) -> Result<(), Error> {
        while !self.stop() {
            let Some(frame) = reader.next_frame().map_err(err)? else {
                return Ok(());
            };
            self.frame(&frame)?;
            self.frames += 1;
        }
        Ok(())
    }

    fn dump_locator_bytes<R: std::io::Read>(
        &mut self,
        reader: &mut RawReader<R>,
    ) -> Result<(), Error> {
        let mut stdout = std::io::stdout().lock();
        while !self.stop() {
            let Some(frame) = reader.next_frame().map_err(err)? else {
                break;
            };
            if let RawFrame::Column(..) = frame {
                stdout
                    .write_all(frame.locators())
                    .map_err(|e| e.to_string())?;
            }
            self.frames += 1;
        }
        stdout.flush().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn stop(&self) -> bool {
        let limit = self.cmd.limit.get();
        let framelimit = self.cmd.framelimit.get();
        (limit != 0 && self.count >= limit) || (framelimit != 0 && self.frames >= framelimit)
    }

    fn emit(&mut self, val: Value) -> Result<(), Error> {
        let limit = self.cmd.limit.get();
        if limit != 0 && self.count >= limit {
            return Ok(());
        }
        self.vals.push(val);
        self.count += 1;
        if self.vals.len() > 100 {
            return self.flush();
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        if self.vals.is_empty() {
            return Ok(());
        }
        let vals = std::mem::take(&mut self.vals);
        let out = self.out.as_ref().expect("an output");
        out.borrow_mut().write_batch(&vals)?;
        Ok(())
    }

    /// `val` as a value of the named type `name` (Go's marshaling of a
    /// value of a Go type of that name in the simple style).
    fn named(&self, name: &str, val: Value) -> Result<Value, Error> {
        let typ = val.try_typ(&self.sctx).map_err(err)?;
        match self.sctx.lookup_type_named(name, &typ).map_err(err)? {
            Type::Named(n) => Ok(Value::Named(n, Box::new(val))),
            _ => unreachable!("lookup_type_named gives a named type"),
        }
    }

    /// The named type `name` of the record `val`.
    fn named_type(&self, name: &str, val: Value) -> Result<Type, Error> {
        let val = self.named(name, val)?;
        val.try_typ(&self.sctx).map_err(err)
    }

    fn version(&self) -> Result<Value, Error> {
        self.named(
            "Version",
            Value::record([
                ("Major", Value::Uint8(VERSION_MAJOR)),
                ("Minor", Value::Uint16(VERSION_MINOR)),
            ]),
        )
    }

    fn frame(&mut self, frame: &RawFrame) -> Result<(), Error> {
        match frame {
            RawFrame::Column(h, _) => self.column_frame(frame, h),
            RawFrame::Row(h, _) => self.row_frame(frame, h),
            RawFrame::Super(f, _) => self.super_footer(frame, f),
        }
    }

    fn column_frame(&mut self, frame: &RawFrame, h: &ColumnHeader) -> Result<(), Error> {
        if self.cmd.headers.get() {
            let val = Value::record([
                ("Version", self.version()?),
                ("FrameSize", Value::Uint64(h.frame_size)),
                ("FusedType", Value::Uint32(h.fused_type)),
                ("VectorTypedefsSize", Value::Uint64(h.vector_typedefs_size)),
                ("LocatorsSize", Value::Uint64(h.locators_size)),
                ("TypedefsSize", Value::Uint64(h.typedefs_size)),
            ]);
            let val = self.named("ColumnHeader", val)?;
            self.emit(val)?;
        }
        if self.cmd.vtypedefs.get() {
            self.type_defs(frame.vector_typedefs())?;
        }
        if self.cmd.locators.get() {
            self.locators(frame, h)?;
        }
        if self.cmd.typedefs.get() {
            self.type_defs(frame.typedefs())?;
        }
        if self.cmd.fused.get() {
            let typ = self.translate_type_id(frame.typedefs(), h.fused_type)?;
            self.emit(wrap_type("ColumnFrameFusedType", typ))?;
        }
        Ok(())
    }

    fn row_frame(&mut self, frame: &RawFrame, h: &RowHeader) -> Result<(), Error> {
        if self.cmd.headers.get() {
            let val = Value::record([
                ("Version", self.version()?),
                ("FrameSize", Value::Uint64(h.frame_size)),
                ("FusedType", Value::Uint32(h.fused_type)),
                ("TypedefsSize", Value::Uint64(h.typedefs_size)),
                ("Control", Value::Bool(h.control)),
            ]);
            let val = self.named("RowHeader", val)?;
            self.emit(val)?;
        }
        if self.cmd.typedefs.get() {
            self.type_defs(frame.typedefs())?;
        }
        if self.cmd.fused.get() {
            let typ = self.translate_type_id(frame.typedefs(), h.fused_type)?;
            self.emit(wrap_type("RowFrameFusedType", typ))?;
        }
        Ok(())
    }

    fn super_footer(&mut self, frame: &RawFrame, f: &SuperFooter) -> Result<(), Error> {
        if self.cmd.headers.get() {
            let val = Value::record([
                ("Version", self.version()?),
                ("FooterSize", Value::Uint64(f.footer_size)),
                ("FusedTypeSize", Value::Uint64(f.fused_type_size)),
                ("ZoneMapSize", Value::Uint64(f.zone_map_size)),
                ("SuperFrameSize", Value::Uint64(f.super_frame_size)),
            ]);
            let val = self.named("SuperFooter", val)?;
            self.emit(val)?;
        }
        if self.cmd.fused.get() {
            let typ = self
                .sctx
                .lookup_fused_type(frame.fused_type_bytes())
                .map_err(err)?;
            self.emit(wrap_type("SuperFrameFusedType", typ))?;
        }
        if self.cmd.zone_maps.get() {
            let bytes = frame.zone_map_bytes();
            if bytes.is_empty() {
                return Ok(());
            }
            let zone_maps = new_zone_map_frame(Arc::new(bytes.to_vec())).map_err(err)?;
            let loader = FrameLoader::new(&self.sctx, Arc::new(zone_maps)).map_err(err)?;
            let vec = loader.load(&Projection::all()).map_err(err)?;
            for val in superdb_vector::to_values(&vec).map_err(err)? {
                self.emit(val)?;
            }
        }
        Ok(())
    }

    /// Go's `translateTypeID`: the type with ID `id` in the typedefs table
    /// `bytes`.
    fn translate_type_id(&self, bytes: &[u8], id: u32) -> Result<Type, Error> {
        let defs = TypeDefs::from_bytes(bytes).ok_or("malformed typedefs")?;
        TypeDefsMapper::new(&self.sctx, Arc::new(defs))
            .lookup_type(id)
            .ok_or_else(|| "fused type ID not in typedefs".into())
    }

    /// Go's `marshalTypeDefs`.
    fn type_defs(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let field = self.named_type(
            "Field",
            Value::record([
                ("Name", Value::String(String::new())),
                ("ID", Value::Uint32(0)),
            ]),
        )?;
        for desc in decode_type_defs(bytes, &field, |rec| self.named("Field", rec))? {
            self.emit(desc)?;
        }
        Ok(())
    }

    /// Go's `marshalLocators`: a record for each vector in the frame's
    /// locators section in DFS order.
    fn locators(&mut self, frame: &RawFrame, h: &ColumnHeader) -> Result<(), Error> {
        let defs =
            TypeDefs::from_bytes(frame.vector_typedefs()).ok_or("malformed vector typedefs")?;
        let mut r = LocatorReader::new(frame.locators(), h.data_size());
        let root = unmarshal(&defs, &mut r).map_err(err)?;
        let mut mapper = TypeDefsMapper::new(&self.sctx, Arc::new(defs));
        let segment = self.segment(&Segment::default())?;
        let segment_type = segment.try_typ(&self.sctx).map_err(err)?;
        let mut m = ShadowMarshaler {
            d: self,
            mapper: &mut mapper,
            segment_type,
        };
        if let Shadow::Dynamic {
            node, tags, values, ..
        } = &root
        {
            let tags = m.d.segment(tags)?;
            let desc = Value::record([("Length", Value::Uint32(node.length)), ("Tags", tags)]);
            let val = m.d.named("Dynamic", desc)?;
            m.d.emit(val)?;
            for (k, value) in values.iter().enumerate() {
                m.marshal(&[k.to_string()], value)?;
            }
            return Ok(());
        }
        m.marshal(&[], &root)
    }

    fn segment(&self, s: &Segment) -> Result<Value, Error> {
        self.named(
            "Segment",
            Value::record([
                ("Offset", Value::Uint64(s.offset)),
                ("Length", Value::Uint64(s.length)),
                ("MemLength", Value::Uint64(s.mem_length)),
                ("CompressionFormat", Value::Uint8(s.format)),
            ]),
        )
    }
}

/// Go's `wrapType`.
fn wrap_type(kind: &str, typ: Type) -> Value {
    Value::record([
        ("Kind", Value::String(kind.into())),
        ("Type", Value::Type(typ)),
    ])
}

/// Go's `shadowMarshaler`.
struct ShadowMarshaler<'a, 'b> {
    d: &'a mut Dumper<'b>,
    mapper: &'a mut TypeDefsMapper,
    segment_type: Type,
}

impl ShadowMarshaler<'_, '_> {
    /// Go's `marshal`: a record for `shadow`, whose path is `path`, and
    /// then for each of the vectors in it.
    fn marshal(&mut self, path: &[String], shadow: &Shadow) -> Result<(), Error> {
        let (name, segs, children): (&str, Vec<Segment>, Vec<(String, &Shadow)>) = match shadow {
            Shadow::Const { node, value } => {
                let typ = self.lookup(node.type_id)?;
                let desc = Value::record([
                    ("Path", Value::String(path.join("."))),
                    ("Type", Value::Type(typ)),
                    ("Length", Value::Uint32(node.length)),
                    ("Bytes", Value::Bytes(value.clone().unwrap_or_default())),
                ]);
                let val = self.d.named("Const", desc)?;
                return self.d.emit(val);
            }
            Shadow::Dict {
                values,
                counts,
                index,
                ..
            } => (
                "Dict",
                vec![*counts, *index],
                vec![("values".into(), &**values)],
            ),
            Shadow::Record { names, fields, .. } => (
                "Record",
                Vec::new(),
                names.iter().cloned().zip(fields.iter()).collect(),
            ),
            Shadow::Array {
                set,
                offsets,
                values,
                ..
            } => (
                if *set { "Set" } else { "Array" },
                vec![*offsets],
                vec![("values".into(), &**values)],
            ),
            Shadow::Map {
                offsets,
                keys,
                values,
                ..
            } => (
                "Map",
                vec![*offsets],
                vec![("keys".into(), &**keys), ("values".into(), &**values)],
            ),
            Shadow::Union { tags, values, .. } => (
                "Union",
                vec![*tags],
                values
                    .iter()
                    .enumerate()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            ),
            Shadow::Enum { values, .. } => ("Enum", leaf_segments(values), Vec::new()),
            Shadow::Error { values, .. } => ("Error", Vec::new(), vec![(String::new(), &**values)]),
            Shadow::Named { values, .. } => ("Named", Vec::new(), vec![(String::new(), &**values)]),
            Shadow::Ref { values, .. } => ("Ref", Vec::new(), vec![(String::new(), &**values)]),
            Shadow::Super {
                values, subtypes, ..
            } => (
                "Super",
                vec![subtypes.values()],
                vec![("values".into(), &**values)],
            ),
            Shadow::Option { tags, values, .. } => {
                ("Option", vec![*tags], vec![("values".into(), &**values)])
            }
            Shadow::Int { values, .. } => ("Int", vec![*values], Vec::new()),
            Shadow::Uint { values, .. } => ("Uint", vec![*values], Vec::new()),
            Shadow::Float { values, .. } => ("Float", vec![*values], Vec::new()),
            Shadow::Bool { values, .. } => ("Bool", vec![*values], Vec::new()),
            Shadow::TypeValue(t) => ("TypeValue", vec![t.values()], Vec::new()),
            Shadow::Bytes { bytes, offsets, .. } => ("Bytes", vec![*bytes, *offsets], Vec::new()),
            Shadow::Ip { bytes, offsets, .. } => ("IP", vec![*bytes, *offsets], Vec::new()),
            Shadow::Net { bytes, offsets, .. } => ("Net", vec![*bytes, *offsets], Vec::new()),
            Shadow::Null(_) => ("Null", Vec::new(), Vec::new()),
            Shadow::None(_) => ("None", Vec::new(), Vec::new()),
            Shadow::Missing(_) => ("Missing", Vec::new(), Vec::new()),
            Shadow::Dynamic { .. } => {
                // Go's loader makes a dynamic shadow only at the root.
                return Err("unknown shadow *loader.Dynamic".into());
            }
        };
        let node = shadow.node();
        let typ = self.lookup(node.type_id)?;
        let mut desc = vec![
            ("Path", Value::String(path.join("."))),
            ("Type", Value::Type(typ)),
            ("Length", Value::Uint32(node.length)),
        ];
        if !segs.is_empty() {
            let segs = segs
                .iter()
                .map(|s| self.d.segment(s))
                .collect::<Result<Vec<_>, _>>()?;
            desc.push(("Segments", Value::Array(self.segment_type.clone(), segs)));
        }
        let val = self.d.named(name, Value::record(desc))?;
        self.d.emit(val)?;
        for (label, child) in children {
            let mut child_path = path.to_vec();
            if !label.is_empty() {
                child_path.push(label);
            }
            self.marshal(&child_path, child)?;
        }
        Ok(())
    }

    fn lookup(&mut self, id: u32) -> Result<Type, Error> {
        self.mapper
            .lookup_type(id)
            .ok_or_else(|| format!("bad type ID {id} in vector typedefs").into())
    }
}

/// The segments of the values of an enum (Go's `s.Values.Values`).
fn leaf_segments(values: &Shadow) -> Vec<Segment> {
    match values {
        Shadow::Uint { values, .. } | Shadow::Int { values, .. } => vec![*values],
        _ => Vec::new(),
    }
}

/// Go's `DecodeTypeDefs`: a description of each typedef of the typedefs
/// table `bytes`.  `field` is the named type `Field` of a record's fields,
/// and `named_field` makes a value of it.
fn decode_type_defs(
    bytes: &[u8],
    field: &Type,
    named_field: impl Fn(Value) -> Result<Value, Error>,
) -> Result<Vec<Value>, Error> {
    let defs = TypeDefs::from_bytes(bytes).ok_or("malformed typedefs")?;
    let mut out = Vec::new();
    for k in 0..defs.n_types() {
        let id = (k as u32) + superdb::FIRST_COMPLEX_ID;
        let b = defs.serialization(id).unwrap_or_default();
        out.push(decode_type_def(id, b, field, &named_field)?);
    }
    Ok(out)
}

/// A cursor over a typedef's bytes with Go's decoders, each `None` where
/// Go's returns nil.
struct Dec<'a>(&'a [u8]);

impl Dec<'_> {
    /// Go's `binary.Uvarint` (`DecodeLength` and `DecodeID`).
    fn uvarint(&mut self) -> Option<u64> {
        let mut x = 0u64;
        for (i, &b) in self.0.iter().enumerate() {
            if i == 10 {
                return None;
            }
            if b < 0x80 {
                if i == 9 && b > 1 {
                    return None;
                }
                self.0 = &self.0[i + 1..];
                return Some(x | (u64::from(b) << (7 * i)));
            }
            x |= u64::from(b & 0x7f) << (7 * i);
        }
        None
    }

    fn length(&mut self) -> Option<i64> {
        self.uvarint().map(|n| n as i64)
    }

    fn id(&mut self) -> Option<u32> {
        self.uvarint().map(|n| n as u32)
    }

    fn name(&mut self) -> Option<String> {
        let n = self.length()?;
        if n < 0 || n as usize > self.0.len() {
            return None;
        }
        let (name, rest) = self.0.split_at(n as usize);
        self.0 = rest;
        Some(String::from_utf8_lossy(name).into_owned())
    }

    fn fixed_id(&mut self) -> Option<u32> {
        if self.0.len() < 4 {
            return None;
        }
        let v = u32::from_be_bytes([self.0[0], self.0[1], self.0[2], self.0[3]]);
        self.0 = &self.0[4..];
        Some(v)
    }
}

/// Go's `decodeTypeDef`.
fn decode_type_def(
    slot: u32,
    bytes: &[u8],
    field: &Type,
    named_field: &impl Fn(Value) -> Result<Value, Error>,
) -> Result<Value, Error> {
    use superdb::bsup::typedef::{
        ARRAY, DECIMAL, ENUM, ERROR, MAP, NAMED, OPTION, RECORD, SCOPE, SCOPED_NAMED, SET, SUPER,
        UNION,
    };
    use superdb::{MAX_ENUM_SYMBOLS, MAX_UNION_TYPES};
    let Some((&code, rest)) = bytes.split_first() else {
        return Err("empty typedef".into());
    };
    let mut d = Dec(rest);
    let kind = |k: &str| ("Kind", Value::String(k.into()));
    let slot_v = ("Slot", Value::Uint32(slot));
    let err_info = |typedef: &str, msg: &str| {
        Value::record([
            kind("Decode Error"),
            ("Slot", Value::Uint32(slot)),
            ("TypeDef", Value::String(typedef.into())),
            ("Where", Value::String(msg.into())),
        ])
    };
    let wrapped = |d: &mut Dec, k: &str| match d.id() {
        Some(id) => Value::record([
            kind(k),
            ("Slot", Value::Uint32(slot)),
            ("ID", Value::Uint32(id)),
        ]),
        None => err_info(k, "at ID field"),
    };
    Ok(match code {
        NAMED => {
            let Some(name) = d.name() else {
                return Ok(err_info("TypeDefNamed", "at name field"));
            };
            let Some(id) = d.fixed_id() else {
                return Ok(err_info("TypeDefNamed", "at ID field"));
            };
            Value::record([
                kind("TypeDefNamed"),
                slot_v,
                ("Name", Value::String(name)),
                ("ID", Value::Uint32(id)),
            ])
        }
        SCOPE => match d.name() {
            Some(scope) => Value::record([
                kind("TypeDefScope"),
                slot_v,
                ("Scope", Value::String(scope)),
            ]),
            None => err_info("TypeDefScope", "at scope field"),
        },
        SCOPED_NAMED => {
            let mut fields = || {
                let (scope, name) = (d.id()?, d.name()?);
                let identity = d.0.get(..16)?.to_vec();
                d.0 = &d.0[16..];
                Some((scope, name, identity, d.fixed_id()?, d.fixed_id()?))
            };
            let Some((scope, name, identity, label, id)) = fields() else {
                return Ok(err_info("TypeDefScopedNamed", "in its fields"));
            };
            Value::record([
                kind("TypeDefScopedNamed"),
                slot_v,
                ("ScopeID", Value::Uint32(scope)),
                ("Name", Value::String(name)),
                ("Hash", Value::Bytes(identity)),
                ("Label", Value::Uint32(label)),
                ("ID", Value::Uint32(id)),
            ])
        }
        RECORD => {
            let Some(n) = d.length() else {
                return Ok(err_info("TypeDefRecord", "at length field"));
            };
            let mut fields = Vec::new();
            for _ in 0..n {
                let Some(name) = d.name() else {
                    return Ok(err_info("TypeDefRecord", "at field name field"));
                };
                let Some(id) = d.id() else {
                    return Ok(err_info("TypeDefRecord", "at field ID field"));
                };
                fields.push(named_field(Value::record([
                    ("Name", Value::String(name)),
                    ("ID", Value::Uint32(id)),
                ]))?);
            }
            Value::record([
                kind("TypeDefRecord"),
                slot_v,
                ("Fields", Value::Array(field.clone(), fields)),
            ])
        }
        ARRAY => wrapped(&mut d, "TypeDefArray"),
        SET => wrapped(&mut d, "TypeDefSet"),
        ERROR => wrapped(&mut d, "TypeDefError"),
        SUPER => wrapped(&mut d, "TypeDefSuper"),
        OPTION => wrapped(&mut d, "TypeDefOption"),
        DECIMAL => {
            let Some(precision) = d.length() else {
                return Ok(err_info("TypeDefDecimal", "at precision field"));
            };
            let Some(scale) = d.length() else {
                return Ok(err_info("TypeDefDecimal", "at scale field"));
            };
            Value::record([
                kind("TypeDefDecimal"),
                slot_v,
                ("Precision", Value::Int64(precision)),
                ("Scale", Value::Int64(scale)),
            ])
        }
        MAP => {
            let Some(key) = d.id() else {
                return Ok(err_info("TypeDefMap", "at key ID"));
            };
            let Some(val) = d.id() else {
                return Ok(err_info("TypeDefMap", "at value ID"));
            };
            Value::record([
                kind("TypeDefMap"),
                slot_v,
                ("KeyID", Value::Uint32(key)),
                ("ValID", Value::Uint32(val)),
            ])
        }
        UNION => {
            let Some(n) = d.length() else {
                return Ok(err_info("TypeDefUnion", "at length field"));
            };
            if n > MAX_UNION_TYPES as i64 {
                return Ok(err_info("TypeDefUnion", "at length field (size exceed)"));
            }
            let mut ids = Vec::new();
            for _ in 0..n {
                let Some(id) = d.id() else {
                    return Ok(err_info("TypeDefUnion", "in type ID list"));
                };
                ids.push(Value::Uint32(id));
            }
            Value::record([
                kind("TypeDefUnion"),
                slot_v,
                ("IDs", Value::Array(Type::UINT32, ids)),
            ])
        }
        ENUM => {
            let Some(n) = d.length() else {
                return Ok(err_info("TypeDefEnum", "at length field"));
            };
            if n > MAX_ENUM_SYMBOLS as i64 {
                return Ok(err_info("TypeDefEnum", "at length field (size exceed)"));
            }
            let mut names = Vec::new();
            for _ in 0..n {
                let Some(name) = d.name() else {
                    return Ok(err_info("TypeDefEnum", "at enum symbol"));
                };
                names.push(Value::String(name));
            }
            Value::record([
                kind("TypeDefEnum"),
                slot_v,
                ("Names", Value::Array(Type::STRING, names)),
            ])
        }
        code => Value::record([
            kind("Bad TypeDef code"),
            slot_v,
            ("Code", Value::Int64(i64::from(code))),
        ]),
    })
}
