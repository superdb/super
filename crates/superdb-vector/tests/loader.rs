//! Tests of the BSUP vector loader and the seekable reader.
//!
//! Go source: `bsup/loader/loader_test.go`, `bsup/loader/typeonly_test.go`,
//! `bsup/loader/unmarshal_test.go` and the loader and seekable tests of
//! `bsup/bsup_test.go`.

use std::sync::Arc;

use superdb::bsup::{
    COMPRESSION_LZ4, ColFrame, Frame, FrameIter, KIND_CONST, KIND_DICT, KIND_NONE, KIND_PLAIN,
    LocatorReader, MAX_LOCATOR_DEPTH, ReadAt, Seekable, Segment, Writer, WriterOptions,
};
use superdb::{Context, Type, TypeDefs, TypeDefsEncoder, Value};
use superdb_vector::loader::{FrameLoader, Node, Shadow, unmarshal};
use superdb_vector::projection::{AssertPath, Path, Projection, TypeNeed, dotted};
use superdb_vector::{Any, to_value};

/// The values of the SUP text `s`, in `sctx`.
fn parse(sctx: &Context, s: &str) -> Vec<Value> {
    let mut r = superdb::sup::Reader::new(sctx, s.as_bytes());
    let mut out = Vec::new();
    while let Some(v) = r.read().unwrap() {
        out.push(v);
    }
    out
}

/// The SUP text of `vals`, one per line.
fn sups(vals: &[Value]) -> String {
    vals.iter()
        .map(|v| superdb::sup::format_value(v) + "\n")
        .collect()
}

/// `vals` written to a BSUP file in column frames of at most `cap` values.
fn bsup(vals: &[Value], cap: usize) -> Vec<u8> {
    let mut w = Writer::with_options(
        Vec::new(),
        WriterOptions {
            column_frames: true,
            frame_values: cap,
            ..WriterOptions::default()
        },
    );
    for v in vals {
        w.write_value(v).unwrap();
    }
    w.finish().unwrap()
}

/// The first frame of the BSUP file `b`, which must be a column frame.
fn first_frame(b: Vec<u8>) -> Arc<ColFrame> {
    let r: Arc<dyn ReadAt> = Arc::new(b);
    match Seekable::new(r).next_frame().unwrap() {
        Some(Frame::Column(f)) => f,
        _ => panic!("not a column frame"),
    }
}

/// The column frame of the values of the SUP text `s` (Go's `newFrame`).
fn new_frame(sctx: &Context, s: &str) -> Arc<ColFrame> {
    first_frame(bsup(&parse(sctx, s), 100_000))
}

fn new_frame_loader(sctx: &Context, s: &str) -> FrameLoader {
    FrameLoader::new(sctx, new_frame(sctx, s)).unwrap()
}

/// The SUP text of the values of `vec`, one per line.
fn vec_sups(vec: &Any) -> String {
    (0..vec.len())
        .map(|slot| superdb::sup::format_value(&to_value(vec, slot).unwrap()) + "\n")
        .collect()
}

fn load(l: &FrameLoader, projection: &Projection) -> String {
    vec_sups(&l.load(projection).unwrap())
}

fn projection(paths: &[&str]) -> Projection {
    let paths: Vec<Path> = paths.iter().map(|p| dotted(p)).collect();
    Projection::new(&paths)
}

/// The values cover each vector encoding: plain, dict, and const vectors
/// of primitive types, nested records, arrays, sets, maps, unions, enums,
/// errors, named types, and options (with all none values and with some).
const INPUT: &str = r#"
type port=uint16
{a:1,s:"x",k:"c",r:{x:1.5,y:true,z:{w:80::port}},arr:[1,2],st:set["a"],m:map{"a":1},u:1::(int64|string),e:"e1"::enum(e1,e2),err:error("bad"),o?:1,n?:none::int64,ip:10.0.0.1,net:10.0.0.0/8}
{a:2,s:"y",k:"c",r:{x:2.5,y:false,z:{w:443::port}},arr:[3],st:set["b","c"],m:map{"b":2},u:"two"::(int64|string),e:"e2"::enum(e1,e2),err:error("worse"),o?:none::int64,n?:none::int64,ip:10.0.0.2,net:192.168.0.0/16}
{a:3,s:"x",k:"c",r:{x:3.5,y:true,z:{w:80::port}},arr:[],st:set[],m:map{},u:3::(int64|string),e:"e1"::enum(e1,e2),err:error("bad"),o?:3,n?:none::int64,ip:10.0.0.3,net:10.0.0.0/8}
{a:4,s:"x",k:"c",r:{x:4.5,y:false,z:{w:80::port}},arr:[4,5,6],st:set["a"],m:map{"c":3},u:"four"::(int64|string),e:"e2"::enum(e1,e2),err:error("bad"),o?:none::int64,n?:none::int64,ip:10.0.0.4,net:10.0.0.0/8}
"#;

fn projections() -> Vec<Projection> {
    vec![
        projection(&["a"]),
        projection(&["s", "r.z.w"]),
        projection(&["r.x", "o", "u"]),
        projection(&["k", "e", "err"]),
        projection(&["arr", "st", "m", "n", "ip", "net"]),
        projection(&["nosuchfield", "r.nosuchfield"]),
        Projection::all(),
    ]
}

#[test]
fn loader_projections() {
    let sctx = Context::new();
    let projections = projections();
    // Each projection from a fresh loader.
    let want: Vec<String> = projections
        .iter()
        .map(|p| load(&new_frame_loader(&sctx, INPUT), p))
        .collect();
    // Loading everything gives back the input.
    assert_eq!(sups(&parse(&sctx, INPUT)), *want.last().unwrap());
    assert_eq!(
        want[1],
        "{s:\"x\",r:{z:{w:80::port}}}\n{s:\"y\",r:{z:{w:443::port}}}\n{s:\"x\",r:{z:{w:80::port}}}\n{s:\"x\",r:{z:{w:80::port}}}\n"
    );
    assert_eq!(
        want[5],
        "{nosuchfield:missing,r:{nosuchfield:missing}}\n".repeat(4)
    );
    // A sequence of projections on one loader, which loads more data into
    // the same shadows, gives the same results, in either order.
    let l = new_frame_loader(&sctx, INPUT);
    for (k, p) in projections.iter().enumerate() {
        assert_eq!(want[k], load(&l, p), "projection {k}");
    }
    let l = new_frame_loader(&sctx, INPUT);
    for (k, p) in projections.iter().enumerate().rev() {
        assert_eq!(want[k], load(&l, p), "projection {k}");
    }
    // Concurrent projections on one loader.
    let l = new_frame_loader(&sctx, INPUT);
    std::thread::scope(|s| {
        for _ in 0..4 {
            for (k, p) in projections.iter().enumerate() {
                let (l, want) = (&l, &want);
                s.spawn(move || assert_eq!(want[k], load(l, p), "projection {k}"));
            }
        }
    });
}

#[test]
fn loader_named_concurrent_projections() {
    // Concurrent projections that change a named type's inner type race to
    // bind its name in a context where it isn't bound yet.
    let frame = new_frame(
        &Context::new(),
        "type foo={a:int64,b:int64}\n{a:1,b:2}::foo\n",
    );
    for _ in 0..superdb_testutil::scaled(200, 1000) {
        let l = FrameLoader::new(&Context::new(), frame.clone()).unwrap();
        std::thread::scope(|s| {
            for (path, want) in [("a", "{a:1}"), ("b", "{b:2}")] {
                let l = &l;
                s.spawn(move || assert!(load(l, &projection(&[path])).contains(want)));
            }
        });
    }
}

#[test]
fn loader_dynamic() {
    // Values of different types make a dynamic root, whose values are
    // loaded together or separately.
    let s = "1\n\"a\"\n{x:1}\n2\n{x:2}\n";
    let sctx = Context::new();
    let l = new_frame_loader(&sctx, s);
    assert_eq!(l.len(), 5);
    assert!(matches!(**l.root(), Shadow::Dynamic { .. }));
    assert_eq!(load(&l, &Projection::all()), s);
    let mut lens = Vec::new();
    let mut out = Vec::new();
    for ul in l.unordered_loaders() {
        lens.push(ul.len());
        out.extend(
            vec_sups(&ul.load(&Projection::all()).unwrap())
                .lines()
                .map(String::from),
        );
    }
    lens.sort();
    assert_eq!(lens, [1, 2, 2]);
    out.sort();
    assert_eq!(out, ["\"a\"", "1", "2", "{x:1}", "{x:2}"]);
}

/// The column frame header and the bytes of the BSUP file of `{a:1,b:"x"}`.
fn one_value_file() -> Vec<u8> {
    let sctx = Context::new();
    bsup(&parse(&sctx, r#"{a:1,b:"x"}"#), 100)
}

#[test]
fn locators_malformed() {
    // Malformed locators aren't detected when the frame is read but when
    // its loader decodes them.
    let mut file = one_value_file();
    let le64 = |b: &[u8]| u64::from_le_bytes(b[..8].try_into().unwrap());
    let vtypedefs = le64(&file[18..]) as usize;
    let off = 42 + vtypedefs;
    // Corrupt the kind of the root vector.
    file[off + 2] = 0x7f;
    let frame = first_frame(file);
    let err = FrameLoader::new(&Context::new(), frame).err().unwrap();
    assert_eq!(
        err.to_string(),
        "malformed BSUP locators: BSUP loader: unknown vector kind 127"
    );
}

#[test]
fn loader_len() {
    // Len is valid before and after a load, for one root vector or a
    // dynamic.
    let sctx = Context::new();
    for (s, n) in [(INPUT, 4), ("1\n\"a\"\n{x:1}\n2\n{x:2}\n", 5)] {
        let l = new_frame_loader(&sctx, s);
        assert_eq!(l.len(), n);
        load(&l, &projection(&["a"]));
        assert_eq!(l.len(), n);
        let l = new_frame_loader(&sctx, s);
        load(&l, &Projection::all());
        assert_eq!(l.len(), n);
    }
}

#[test]
fn loader_roundtrip() {
    // Each input, written to a frame and loaded in its entirety, gives
    // back the input.
    let cases = [
        (
            "super",
            r#"
{f:super(1::(int64|string),<int64>)}
{f:super("a"::(int64|string),<string>)}
{f:super(2::(int64|string),<int64>)}
"#,
        ),
        (
            "super(all)",
            r#"
{x:1::any}
{x:"a"::any}
{x:{y:1}::any}
"#,
        ),
        (
            "primitives",
            r#"
{u:8f6a5f8b-1d3a-4b7e-9e3b-2a1c5d6e7f80,h:1.5::float16,f:2.5::float32,d:1s,t:2026-01-01T00:00:00Z,ty:<int64>,b:0x0102,n:null}
{u:9f6a5f8b-1d3a-4b7e-9e3b-2a1c5d6e7f80,h:2.5::float16,f:3.5::float32,d:2m,t:2026-01-02T00:00:00Z,ty:<string>,b:0x03,n:null}
{u:af6a5f8b-1d3a-4b7e-9e3b-2a1c5d6e7f80,h:3.5::float16,f:4.5::float32,d:3h,t:2026-01-03T00:00:00Z,ty:<{a:int64}>,b:0x,n:null}
"#,
        ),
        (
            "dict type values",
            "{ty:<int64>}\n{ty:<string>}\n{ty:<int64>}\n{ty:<int64>}\n",
        ),
        (
            "recursive named",
            r#"
type foo={l:foo|null}
{l:{l:null}::foo}::foo
{l:null}::foo
{l:{l:{l:null}::foo}::foo}::foo
"#,
        ),
        (
            "repeated complex values",
            r#"
{r:{a:1,b:"x"},s:[1,2],m:map{"a":[1]}}
{r:{a:1,b:"x"},s:[1,2],m:map{"a":[1]}}
{r:{a:1,b:"x"},s:[1,2],m:map{"a":[1]}}
"#,
        ),
        ("empty records", "{e:{},a:1}\n{e:{},a:2}\n"),
        (
            "none under named option",
            "type o=int64\n{x?:none::o,y:1}\n{x?:none::o,y:2}\n",
        ),
        (
            "named option",
            "type o=int64\n{x?:1::o,y:1}\n{x?:none::o,y:2}\n",
        ),
        (
            "empty and const in a dynamic",
            "{a:1}\n\"x\"\n{a:1}\n[1,2]\n",
        ),
    ];
    for (name, input) in cases {
        let sctx = Context::new();
        let want = sups(&parse(&sctx, input));
        assert_eq!(
            want,
            load(&new_frame_loader(&sctx, input), &Projection::all()),
            "{name}"
        );
    }
}

/// The values of the SUP texts `sups` written as a frame and loaded with
/// `projection` (Go's `loadTypes`).
fn load_types(sctx: &Context, projection: &Projection, sups: &[&str]) -> Any {
    new_frame_loader(sctx, &sups.join("\n"))
        .load(projection)
        .unwrap()
}

fn require_type_only(vec: &Any) {
    assert!(matches!(vec, Any::TypeOnly(_)), "not a TypeOnly vector");
}

fn record_fields(vec: &Any) -> &[Any] {
    match vec {
        Any::Record(r) => &r.fields,
        _ => panic!("not a record"),
    }
}

fn format_type(t: &Type) -> String {
    superdb::sup::format_type(t)
}

#[test]
fn type_only_projection() {
    let sctx = Context::new();
    let types_only = Projection::maybe(true, &[], &[vec![]], Projection::all());
    let vec = load_types(
        &sctx,
        &types_only,
        &[
            r#"{a:1,b:{c:"x"},e:[1,2],u:1::(int64|string)}"#,
            r#"{a:2,b:{c:"y"},e:[3],u:"s"::(int64|string)}"#,
        ],
    );
    assert_eq!(
        format_type(&vec.typ()),
        "{a:int64,b:{c:string},e:[int64],u:int64|string}"
    );
    assert_eq!(vec.len(), 2);
    let fields = record_fields(&vec);
    require_type_only(&fields[0]);
    require_type_only(&record_fields(&fields[1])[0]);
    require_type_only(&fields[2]);
    assert_eq!(fields[2].len(), 2);
    // The union tags are loaded but not the values.
    let Any::Union(u) = &fields[3] else {
        panic!("not a union")
    };
    assert_eq!(u.len(), 2);
    for v in u.values() {
        require_type_only(v);
    }
}

#[test]
fn type_only_projection_with_data() {
    let sctx = Context::new();
    // The type of this plus the data for b.c.
    let projection = Projection::maybe(
        true,
        &[dotted("b.c")],
        &[vec![], dotted("b")],
        Projection::all(),
    );
    let vec = load_types(&sctx, &projection, &[r#"{a:1,b:{c:"x",d:2}}"#]);
    assert_eq!(format_type(&vec.typ()), "{a:int64,b:{c:string,d:int64}}");
    let fields = record_fields(&vec);
    require_type_only(&fields[0]);
    let b = record_fields(&fields[1]);
    assert_eq!(
        superdb::sup::format_value(&to_value(&b[0], 0).unwrap()),
        "\"x\""
    );
    require_type_only(&b[1]);
}

#[test]
fn type_only_projection_super() {
    let sctx = Context::new();
    let types_only = Projection::maybe(true, &[], &[vec![]], Projection::all());
    let vec = load_types(
        &sctx,
        &types_only,
        &[
            "super({x?:1,y?:none::string},<{x:int64}>)",
            "super({x?:none::int64,y?:\"foo\"},<{y:string}>)",
        ],
    );
    let Any::Super(sv) = &vec else {
        panic!("not a super vector")
    };
    assert_eq!(format_type(&sv.typ), "super({x?:int64,y?:string})");
    // The subtypes are loaded but the values are not.
    assert_eq!(format_type(&sv.subtypes.value(0)), "{x:int64}");
    assert_eq!(format_type(&sv.subtypes.value(1)), "{y:string}");
    let values = sv.values.clone();
    let serialized = std::panic::catch_unwind(move || to_value(&values, 0));
    assert!(
        serialized.is_err(),
        "values of the super vector were loaded"
    );
}

#[test]
fn shallow_type_projection() {
    let sctx = Context::new();
    let deep = Projection::maybe(true, &[], &[vec![]], Projection::all());
    let shallow = deep.clone().insert_type_need(&[], TypeNeed::Shallow);
    let sups = [
        r#"{u:1::(int64|string),o?:1,m:map{"k":1},r:{u:1::(int64|string)}}"#,
        r#"{u:"s"::(int64|string),o?:none::int64,m:map{"j":2},r:{u:"s"::(int64|string)}}"#,
    ];
    let vec = load_types(&sctx, &shallow, &sups);
    assert_eq!(
        format_type(&vec.typ()),
        "{u:int64|string,o?:int64,m:map{string:int64},r:{u:int64|string}}"
    );
    let fields = record_fields(&vec);
    for f in &fields[..3] {
        require_type_only(f);
        assert_eq!(f.len(), 2);
    }
    // The type of a record is made of the types of its fields.
    require_type_only(&record_fields(&fields[3])[0]);
    let load = |projection| record_fields(&load_types(&sctx, projection, &sups)).to_vec();
    // The types of the values in it need the tags too, and a path through
    // it the keys of maps.
    let tags = deep.clone().insert_type_need(&[], TypeNeed::Tags);
    for (projection, keys) in [(&tags, false), (&deep, true)] {
        let fields = load(projection);
        assert!(matches!(fields[0], Any::Union(_)));
        assert!(matches!(fields[1], Any::Option(_)));
        assert_eq!(matches!(fields[2], Any::Map(_)), keys);
    }
    // Only what a path goes through needs more than the shallow type.
    let path = shallow
        .insert_type_need(&dotted("m"), TypeNeed::Shallow)
        .insert_type_need(&dotted("m.k"), TypeNeed::Shallow);
    let fields = load(&path);
    require_type_only(&fields[0]);
    require_type_only(&fields[1]);
    assert!(matches!(fields[2], Any::Map(_)));
}

#[test]
fn shallow_type_projection_needing_tags() {
    let sctx = Context::new();
    let shallow = Projection::none().insert_type_need(&[], TypeNeed::Shallow);
    // Typeof gives the type of a member that's a super value, and a path to
    // a union with missing gives its missing values as missing.
    let vec = load_types(
        &sctx,
        &shallow,
        &[
            "{s:super(1::(int64|string),<int64>)::(super(int64|string)|null),m:1::(int64|missing)}",
            "{s:null::(super(int64|string)|null),m:missing::(int64|missing)}",
        ],
    );
    for f in record_fields(&vec) {
        assert!(matches!(f, Any::Union(_)), "tags of a union not loaded");
    }
}

#[test]
fn type_projections_of_super_values() {
    let sctx = Context::new();
    let deep = Projection::maybe(true, &[], &[vec![]], Projection::all());
    let shallow = deep.clone().insert_type_need(&[], TypeNeed::Shallow);
    let sups = [
        "{l:super([1]::[int64|string],<[int64]>)}",
        "{l:super([\"a\"]::[int64|string],<[string]>)}",
    ];
    let values = |projection| {
        let vec = load_types(&sctx, projection, &sups);
        match &record_fields(&vec)[0] {
            Any::Super(s) => {
                assert_eq!(format_type(&s.subtypes.value(0)), "[int64]");
                s.values.clone()
            }
            _ => panic!("not a super vector"),
        }
    };
    // Typeof needs only the subtypes.
    require_type_only(&values(&shallow));
    // Downcasting an array to its subtype needs its elements.
    assert_eq!(
        superdb::sup::format_value(&to_value(&values(&deep), 0).unwrap()),
        "[1]::[int64|string]"
    );
}

/// A path to a super value needs the tags of its union with missing, but
/// not the rest of its data.
#[test]
fn shallow_type_projection_of_a_super_value_with_missing() {
    let sctx = Context::new();
    let shallow = Projection::none().insert_type_need(&[], TypeNeed::Shallow);
    let vec = load_types(
        &sctx,
        &shallow,
        &[
            "{l:super([1]::([int64]|missing),<[int64]>)}",
            "{l:super(missing::([int64]|missing),<missing>)}",
        ],
    );
    let Any::Super(s) = &record_fields(&vec)[0] else {
        panic!("not a super vector")
    };
    let Any::Union(u) = &s.values else {
        panic!("tags of a union not loaded")
    };
    let l = u.values().iter().find(|v| v.typ() != Type::MISSING);
    require_type_only(l.unwrap());
}

#[test]
fn assert_projection() {
    let sctx = Context::new();
    let a = superdb::sup::parse_type(&sctx, "{id:int64,s:string}").unwrap();
    // u.(A) with the type of A and the data for its id.
    let inner = Projection::maybe(true, &[dotted("id")], &[vec![]], Projection::all());
    let asserts = Projection::unflatten_asserts(&[AssertPath {
        parent: -1,
        path: dotted("u"),
        type_id: a.type_id(),
        has_projection: true,
        projection: inner.paths(),
        type_projection: vec![vec![]],
    }]);
    let projection = Projection::maybe(true, &[], &[], asserts);
    let vec = load_types(
        &sctx,
        &projection,
        &[
            r#"{u:{id:1,s:"a"}::({id:int64,s:string}|{t:int64}|error(string)),v:1}"#,
            r#"{u:{t:2}::({id:int64,s:string}|{t:int64}|error(string)),v:2}"#,
            r#"{u:error("e")::({id:int64,s:string}|{t:int64}|error(string)),v:3}"#,
        ],
    );
    // The union keeps its type and only u is loaded.
    assert_eq!(
        format_type(&vec.typ()),
        "{u:{t:int64}|{id:int64,s:string}|error(string)}"
    );
    let Any::Union(u) = &record_fields(&vec)[0] else {
        panic!("not a union")
    };
    let err = sctx.lookup_type_error(&Type::STRING);
    for member in u.values() {
        let t = member.typ();
        if t == a {
            // The asserted member keeps its type with the data of id.
            let fields = record_fields(member);
            assert_eq!(
                superdb::sup::format_value(&to_value(&fields[0], 0).unwrap()),
                "1"
            );
            require_type_only(&fields[1]);
        } else if t == err {
            // Errors pass through an assertion, so they're loaded.
            assert_eq!(
                superdb::sup::format_value(&to_value(member, 0).unwrap()),
                "error(\"e\")"
            );
        } else {
            // The other member is a record of type-only fields.
            require_type_only(&record_fields(member)[0]);
        }
    }
}

/// Encodes a locator section (the test half of Go's `LocatorWriter`).
#[derive(Default)]
struct LocatorWriter {
    bytes: Vec<u8>,
    off: u64,
}

impl LocatorWriter {
    fn kind(&mut self, k: u8) {
        self.bytes.push(k);
    }

    fn uvarint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.bytes.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.bytes.push(v as u8);
    }

    fn count(&mut self, n: u32) {
        self.uvarint(u64::from(n));
    }

    fn segment(&mut self, s: Segment) {
        assert_eq!(s.offset, self.off);
        self.bytes.push(s.format);
        self.uvarint(s.mem_length);
        if s.format != 0 {
            self.uvarint(s.length);
        }
        self.off += if s.format == 0 {
            s.mem_length
        } else {
            s.length
        };
    }

    fn seg(&mut self, length: u64, format: u8, mem_length: u64) {
        self.segment(Segment {
            offset: self.off,
            length,
            mem_length,
            format,
        });
    }

    fn value(&mut self, b: Option<&[u8]>) {
        match b {
            None => self.uvarint(0),
            Some(b) => {
                self.uvarint(b.len() as u64 + 1);
                self.bytes.extend_from_slice(b);
            }
        }
    }
}

const ID_INT64: u32 = superdb::Primitive::Int64 as u32;
const ID_STRING: u32 = superdb::Primitive::String as u32;
const ID_NULL: u32 = superdb::Primitive::Null as u32;
const ID_DATE: u32 = superdb::Primitive::Date as u32;
const ID_TYPE_COMPLEX: u32 = 48;

/// A locator section of one root vector of type `id` whose locators are
/// encoded by `f` (Go's `locators`).
fn locators(id: u32, f: impl FnOnce(&mut LocatorWriter)) -> Vec<u8> {
    let mut w = LocatorWriter::default();
    w.count(1);
    w.uvarint(u64::from(id));
    f(&mut w);
    w.bytes
}

fn unmarshal_bytes(b: &[u8], data_size: u64) -> superdb::Result<Shadow> {
    let defs = TypeDefs::from_bytes(&[]).unwrap();
    unmarshal(&defs, &mut LocatorReader::new(b, data_size))
}

#[test]
fn unmarshal_valid() {
    assert_eq!(ID_INT64, Type::INT64.type_id());
    assert_eq!(ID_STRING, Type::STRING.type_id());
    assert_eq!(ID_NULL, Type::NULL.type_id());
    assert_eq!(ID_DATE, Type::Primitive(superdb::Primitive::Date).type_id());
    let b = locators(ID_INT64, |w| {
        w.kind(KIND_PLAIN);
        w.count(2);
        w.seg(16, 0, 16);
    });
    let shadow = unmarshal_bytes(&b, 16).unwrap();
    assert!(matches!(shadow, Shadow::Int { .. }));
    assert_eq!(
        shadow.node(),
        Node {
            type_id: ID_INT64,
            length: 2
        }
    );
    // A const of a primitive type that has no plain encoding is valid.
    let b = locators(ID_DATE, |w| {
        w.kind(KIND_CONST);
        w.count(2);
        w.value(None);
    });
    assert_eq!(unmarshal_bytes(&b, 0).unwrap().len(), 2);
}

#[test]
fn unmarshal_malformed() {
    type Case = (
        &'static str,
        u32,
        Box<dyn Fn(&mut LocatorWriter)>,
        u64,
        &'static str,
    );
    let cases: Vec<Case> = vec![
        (
            "plain vector of bad type ID",
            ID_TYPE_COMPLEX + 7,
            Box::new(|w| {
                w.kind(KIND_PLAIN);
                w.count(1);
            }),
            0,
            "bad type ID",
        ),
        (
            "none outside an option",
            ID_INT64,
            Box::new(|w| {
                w.kind(KIND_NONE);
                w.count(1);
            }),
            0,
            "kind 3 not allowed",
        ),
        (
            "const values of a dict",
            ID_INT64,
            Box::new(|w| {
                w.kind(KIND_DICT);
                w.kind(KIND_CONST);
                w.count(1);
                w.value(Some(&[2]));
            }),
            0,
            "kind 1 not allowed",
        ),
        (
            "segment past the data section",
            ID_INT64,
            Box::new(|w| {
                w.kind(KIND_PLAIN);
                w.count(1 << 20);
                w.seg(8 << 20, 0, 8 << 20);
            }),
            16,
            "segment at offset 0 of length 8388608 is past the end of the data section",
        ),
        (
            "segments short of the data section",
            ID_INT64,
            Box::new(|w| {
                w.kind(KIND_PLAIN);
                w.count(1);
                w.seg(8, 0, 8);
            }),
            16,
            "segments don't fill the data section",
        ),
        (
            "extra bytes",
            ID_NULL,
            Box::new(|w| {
                w.kind(KIND_PLAIN);
                w.count(1);
                w.count(1);
            }),
            0,
            "extra bytes",
        ),
        (
            "segment with unknown compression format",
            ID_INT64,
            Box::new(|w| {
                w.kind(KIND_PLAIN);
                w.count(2);
                w.bytes.push(9);
                w.uvarint(16);
                w.uvarint(16);
            }),
            16,
            "unknown compression format 9",
        ),
        (
            "LZ4 segment with huge uncompressed length",
            ID_INT64,
            Box::new(|w| {
                w.kind(KIND_PLAIN);
                w.count(2);
                w.seg(16, COMPRESSION_LZ4, 1 << 40);
            }),
            16,
            "malformed BSUP locator section",
        ),
    ];
    for (name, id, f, data_size, want) in cases {
        let err = unmarshal_bytes(&locators(id, f), data_size)
            .err()
            .unwrap_or_else(|| panic!("{name}: no error"));
        assert!(err.to_string().contains(want), "{name}: {err}");
    }
}

#[test]
fn unmarshal_malformed_roots() {
    type Case = (&'static str, Box<dyn Fn(&mut LocatorWriter)>);
    let cases: Vec<Case> = vec![
        ("no root vectors", Box::new(|w| w.count(0))),
        (
            "missing dynamic tags",
            Box::new(|w| {
                w.count(2);
                w.uvarint(u64::from(ID_INT64));
                w.uvarint(u64::from(ID_STRING));
            }),
        ),
        (
            "missing root vector",
            Box::new(|w| {
                w.count(2);
                w.uvarint(u64::from(ID_NULL));
                w.uvarint(u64::from(ID_NULL));
                w.seg(0, 0, 0);
                w.kind(KIND_PLAIN);
                w.count(1);
            }),
        ),
    ];
    for (name, f) in cases {
        let mut w = LocatorWriter::default();
        f(&mut w);
        let err = unmarshal_bytes(&w.bytes, 0).err().unwrap();
        assert!(
            err.to_string().contains("malformed BSUP locator"),
            "{name}: {err}"
        );
    }
}

#[test]
fn unmarshal_malformed_typedefs() {
    // An array type whose element type doesn't precede it (here, the
    // array itself) is malformed.  The typedefs table: one typedef at
    // offset 0, an array (code 1) of type ID 48.
    let table = [1u8, 0, 1, ID_TYPE_COMPLEX as u8];
    let defs = TypeDefs::from_bytes(&table).unwrap();
    let locs = locators(ID_TYPE_COMPLEX, |w| {
        w.kind(KIND_PLAIN);
        w.count(1);
        w.seg(0, 0, 0);
    });
    let err = unmarshal(&defs, &mut LocatorReader::new(&locs, 0))
        .err()
        .unwrap();
    assert!(err.to_string().contains("bad typedef"), "{err}");
}

#[test]
fn unmarshal_max_depth() {
    // Arrays nested more deeply than MAX_LOCATOR_DEPTH are malformed.
    let sctx = Context::new();
    let mut typ = Type::INT64;
    for _ in 0..MAX_LOCATOR_DEPTH {
        typ = sctx.lookup_type_array(&typ);
    }
    let mut enc = TypeDefsEncoder::new();
    let id = enc.lookup_type(&typ).unwrap();
    let defs = TypeDefs::from_bytes(&enc.bytes()).unwrap();
    let locs = locators(id, |w| {
        for _ in 0..MAX_LOCATOR_DEPTH {
            w.kind(KIND_PLAIN);
            w.count(1);
            w.seg(0, 0, 0);
        }
        w.kind(KIND_CONST);
        w.count(1);
        w.value(Some(&[2]));
    });
    let err = unmarshal(&defs, &mut LocatorReader::new(&locs, 0))
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("vectors nested too deeply"),
        "{err}"
    );
}

/// Go's `TestColumnWriterControlFrames`.
#[test]
fn column_writer_control_frames() {
    let sctx = Context::new();
    let mut w = Writer::with_options(
        Vec::new(),
        WriterOptions {
            column_frames: true,
            ..WriterOptions::default()
        },
    );
    for s in ["{a:1}", "{a:2}"] {
        w.write_value(&superdb::sup::parse_value(&sctx, s).unwrap())
            .unwrap();
        // A control message ends the column frame and writes a control
        // frame.
        w.write_control(&Value::String("ctrl".into())).unwrap();
    }
    let b = w.finish().unwrap();
    // The super frame size must include the control frames so the super
    // footer's back pointer leads to the start of the file.
    let r: Arc<dyn ReadAt> = Arc::new(b.clone());
    let mut seekable = Seekable::new(r);
    let typ = seekable.fused_type(&sctx).unwrap().unwrap();
    assert_eq!(format_type(&typ), "{a:int64}");
    // The zone maps' frame offsets must locate the column frames.
    let offs = seekable
        .filter_frames(|zone_maps, _| {
            let fl = FrameLoader::new(&sctx, zone_maps)?;
            let vec = fl.load(&Projection::all())?;
            Ok((0..vec.len())
                .map(|slot| match &to_value(&vec, slot).unwrap() {
                    Value::Record(fields) => match &fields[0] {
                        (name, Value::Uint64(off)) if name == "offset" => *off,
                        f => panic!("{f:?}"),
                    },
                    v => panic!("{v:?}"),
                })
                .collect())
        })
        .unwrap()
        .unwrap();
    assert_eq!(offs.len(), 2);
    for off in offs {
        assert_eq!(&b[off as usize..off as usize + 4], b"SUPC");
    }
    // The frames: a column frame and a control frame for each value.
    let r: Arc<dyn ReadAt> = Arc::new(b);
    let mut seekable = Seekable::new(r);
    let mut kinds = Vec::new();
    while let Some(f) = seekable.next_frame().unwrap() {
        kinds.push(match f {
            Frame::Column(_) => "col",
            Frame::Row(r) if r.is_control() => "ctrl",
            Frame::Row(_) => "row",
        });
    }
    assert_eq!(kinds, ["col", "ctrl", "col", "ctrl"]);
}

/// Go's `TestZoneMapsSingleRecordVector`: the zone maps of frames with
/// different columns are a single record vector whose paths not in every
/// frame are unions with missing.
#[test]
fn zone_maps_single_record_vector() {
    let sctx = Context::new();
    let vals = parse(&sctx, "{x:1}\n{y:\"a\"}\n{x:2,z:{w:3}}\n");
    let r: Arc<dyn ReadAt> = Arc::new(bsup(&vals, 1));
    let seekable = Seekable::new(r);
    let mut calls = 0;
    let offs = seekable
        .filter_frames(|zone_maps, _| {
            calls += 1;
            let fl = FrameLoader::new(&sctx, zone_maps)?;
            assert!(
                !matches!(**fl.root(), Shadow::Dynamic { .. }),
                "zone maps should be a single vector"
            );
            let vec = fl.load(&Projection::all())?;
            assert_eq!(vec.len(), 3);
            let mins = "{x:int64|missing,y:string|missing,z:{w:int64|missing}}";
            assert_eq!(
                format_type(&vec.typ()),
                format!("{{offset:uint64,min:{mins},max:{mins}}}")
            );
            Ok(Vec::new())
        })
        .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(offs, Some(Vec::new()));
}

/// Go's `TestBSUPBatchBug`: two column frames read in order.
#[test]
fn bsup_batch_bug() {
    let sctx = Context::new();
    let vals = parse(&sctx, "{a:[1,2,3]}\n{a:[4,5]}\n");
    let r: Arc<dyn ReadAt> = Arc::new(bsup(&vals, 1));
    let mut seekable = Seekable::new(r);
    let mut out = String::new();
    while let Some(f) = seekable.next_frame().unwrap() {
        let Frame::Column(f) = f else {
            panic!("not a column frame")
        };
        out += &load(&FrameLoader::new(&sctx, f).unwrap(), &Projection::all());
    }
    assert_eq!(out, "{a:[1,2,3]}\n{a:[4,5]}\n");
}

/// The zone maps of a file of several super frames (here, BSUP files
/// concatenated) are filtered from the first super frame to the last, and
/// the frames they select are read in the order of the file (Go reads the
/// super frames backward).
#[test]
fn filtered_super_frames_in_file_order() {
    let sctx = Context::new();
    let mut b = Vec::new();
    for x in 1..=3 {
        b.extend(bsup(&parse(&sctx, &format!("{{x:{x}}}")), 1));
    }
    let r: Arc<dyn ReadAt> = Arc::new(b);
    let mut mins = Vec::new();
    let offs = Seekable::new(r.clone())
        .filter_frames(|zone_maps, _| {
            let vec = FrameLoader::new(&sctx, zone_maps)?.load(&Projection::all())?;
            let mut offs = Vec::new();
            for slot in 0..vec.len() {
                let rec = to_value(&vec, slot)?;
                let Value::Record(fields) = &rec else {
                    panic!("{rec:?}")
                };
                for (name, v) in fields {
                    match (name.as_str(), v) {
                        ("offset", Value::Uint64(off)) => offs.push(*off),
                        ("min", min) => mins.push(superdb::sup::format_value(min)),
                        _ => {}
                    }
                }
            }
            Ok(offs)
        })
        .unwrap()
        .unwrap();
    assert_eq!(mins, ["{x:1}", "{x:2}", "{x:3}"]);
    let mut frames = superdb::bsup::OffsetsSeekable::new(Seekable::new(r), offs);
    let mut vals = Vec::new();
    while let Some(f) = frames.next_frame().unwrap() {
        let Frame::Column(f) = f else {
            panic!("not a column frame")
        };
        let vec = FrameLoader::new(&sctx, f)
            .unwrap()
            .load(&Projection::all())
            .unwrap();
        for slot in 0..vec.len() {
            vals.push(superdb::sup::format_value(&to_value(&vec, slot).unwrap()));
        }
    }
    assert_eq!(vals, ["{x:1}", "{x:2}", "{x:3}"]);
}
