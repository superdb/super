# superdb

Rust support for [SuperDB](https://superdb.org), starting with its binary
format, [Super Binary (BSUP)](https://superdb.org/docs/formats/bsup).

This crate provides

* the super-structured type system (`Type`) and values (`Value`),
* a BSUP `Reader` and `Writer` of row frames and column frames (BSUP
  version 3.0),
* serde support, so Rust values can be written to and read from BSUP while
  retaining their types, and
* a SUP formatter (`superdb::sup`) whose output matches `super -s`.

## Rust types as super-structured types

Rust has no runtime reflection, so the crate discovers the static type of a
Rust type by tracing its serde `Deserialize` impl, which describes the type's
shape: a struct's name and fields, all of an enum's variants, and the element
types of options and sequences.  Every value of a Rust type then has the same
super-structured type, with named types for structs and enums:

```rust
#[derive(Serialize, Deserialize)]
struct Thing { name: String, color: Color, shapes: Vec<Shape>, at: Option<Point> }

#[derive(Serialize, Deserialize)]
enum Color { Red, Green, Blue }

#[derive(Serialize, Deserialize)]
enum Shape { Circle(f64), Rect { w: f64, h: f64 }, Empty }
```

becomes

```
type Color=enum(Red,Green,Blue)
type Shape_Circle=float64
type Shape_Empty=null
type Shape_Rect={w:float64,h:float64}
type Shape=Shape_Circle|Shape_Empty|Shape_Rect
type Point={x:int64,y:int64}
type Thing={name:string,color:Color,shapes:[Shape],at?:Point}
```

so the values read back into the same Rust types, and SuperDB can tell them
apart (e.g., `unnest shapes | where is(this, <Shape_Rect>)`).  An `Option<T>`
is the option type `option(T)`, so the `Option` field `at` is the optional
field `at?:Point` whose value is `none` when it's `None`.  (Reading into an
`Option<T>` also accepts a `T|null` value or an absent field.)  See the
`schema` module for the full mapping.  Types that can't be traced (e.g.,
untagged enums, which deserialize with `deserialize_any`) fall back to types
inferred from each value.

```rust
let bytes = superdb::to_vec(&things)?;
let things: Vec<Thing> = superdb::from_slice(&bytes)?;

// Or stream them.
let mut w = superdb::bsup::Writer::new(file);
w.write(&thing)?;
w.finish()?;

// Or write them in column frames, which are usually smaller.
let opts = superdb::bsup::WriterOptions { column_frames: true, ..Default::default() };
let mut w = superdb::bsup::Writer::with_options(file, opts);
w.write(&thing)?;
w.finish()?;

// Either way, read them back.
for thing in superdb::bsup::Reader::new(file).deserialize::<Thing>() {
    let thing = thing?;
}
```

## Testing

`cargo test -p superdb` checks the crate against files in `tests/data`
that `super` wrote (see `tests/data/README.md`).  The tests in
`tests/super.rs` also have `super` read what the crate writes and check
what it writes back.  They run `$SUPER`, or `super` on your path, which
must read and write the same BSUP version as the crate, and they pass
without checking anything if `SUPER` isn't set and there's no `super` to
run.

CI runs the tests with Rust 1.75, the oldest the crate supports, on each
pull request and merge, nightly, and after each pull request merged in
super.  It runs them first with the saved test data and then with test
data made by `super` from its `main` branch, which `tests/super.rs` also
runs.  So a change in super that the crate doesn't match yet makes CI fail,
even on a pull request that didn't cause it.  To find out before a super
pull request merges, run the workflow by hand with that pull request's
branch as `super_ref`, e.g.,
`gh workflow run test.yaml -R superdb/super-rs -f super_ref=<branch>`.  For
a pull request from a fork, use `refs/pull/<number>/head`.  Any tag or full
commit SHA works too.

## Status

* Reading handles everything `super` writes in BSUP 3.0 (`super` v0.6.0),
  in row or column frames, and is tested against files written by `super`.
  Files from `super` v0.5.0 (BSUP 2.0), or from builds of its `main` branch
  before v0.6.0 (BSUP 0.x), can't be read.
* Writing produces row frames or, with `WriterOptions::column_frames`, column
  frames, whose fused types match those `super` writes.  The column frames
  make the encoding choices that `super` does (const and dict vectors,
  LZ4-compressed strings and floats).
* Column frames are written with zone maps (the least and greatest values of
  the fields of each frame, in the super footer), which let `super` skip
  frames that can't match a query.  They hold what `super` writes except the
  bounds of networks and of floats with a NaN.  The reader doesn't use zone
  maps but returns them (`Reader::zone_maps`).
* The SUP formatter writes super types as `super(...)`, as `super` does since
  superdb/super#7743, which came after v0.5.0. v0.5.0 writes `fusion(...)`.

`cargo run -p superdb --example bsupcat -- -s FILE.bsup` prints a BSUP
file as SUP.
