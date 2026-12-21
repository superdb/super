//! The SUP formatter, a port of Go's `sup/formatter.go` (and `Implied`,
//! `SelfDescribing` and the quoting functions it uses).
//!
//! Go's formatter is driven by a value's type.  A [`Value`] here carries
//! the structure of its type (a record value has its fields, an array value
//! its element type, and so on), so the formatter derives each type it
//! needs from the value as a [`Ty`], which takes no [`crate::Context`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{format_duration, format_float, format_timestamp, lexer};
use std::cmp::Ordering;

use crate::color::{self, Stack};
use crate::types::Flag::{Implied, Short};
use crate::types::{compare_types, format_uuid, Kind, NamedType, Primitive, Type, TypeRef};
use crate::value::{has_super, Value};

/// The type of a value as the formatter sees it: either a type or the type
/// of a value whose type is derived from the value.  `T` never holds a
/// primitive, named, or ref type.
#[derive(Clone, Copy)]
pub(super) enum Ty<'a> {
    Prim(Primitive),
    Named(&'a Arc<NamedType>),
    Ref(&'a Arc<TypeRef>),
    T(&'a Type),
    /// The record type of a record value's fields.
    Rec(&'a [(String, Value)]),
    /// The error type of an error value's value.
    Err(&'a Value),
    Arr(&'a Type),
    Set(&'a Type),
    Map(&'a Type, &'a Type),
    Opt(&'a Type),
    Sup(&'a Type),
}

impl<'a> Ty<'a> {
    pub(super) fn of_type(t: &'a Type) -> Ty<'a> {
        match t {
            Type::Primitive(p) => Ty::Prim(*p),
            Type::Named(n) => Ty::Named(n),
            Type::Ref(r) => Ty::Ref(r),
            t => Ty::T(t),
        }
    }

    pub(super) fn of(v: &'a Value) -> Ty<'a> {
        match v {
            Value::Record(fields) => Ty::Rec(fields),
            Value::Array(t, _) => Ty::Arr(t),
            Value::Set(t, _) => Ty::Set(t),
            Value::Map(k, v, _) => Ty::Map(k, v),
            Value::Union(t, _) | Value::Enum(t, _) | Value::Reserved(t, _) => Ty::of_type(t),
            Value::Error(x) => Ty::Err(x),
            Value::Named(n, _) => Ty::Named(n),
            Value::Ref(r, _) => Ty::Ref(r),
            Value::Option(t, _) => Ty::Opt(t),
            Value::Super(t, ..) => Ty::Sup(t),
            v => Ty::Prim(v.primitive().expect("primitive value")),
        }
    }

    fn name(self) -> Option<&'a str> {
        match self {
            Ty::Named(n) => Some(n.name()),
            _ => None,
        }
    }

    /// Go's `formatter.isKnown`: true if a value of the type is decorated
    /// with a type that determines the types of the values inside it,
    /// i.e., a named or ref type.
    fn is_known(self) -> bool {
        matches!(self, Ty::Named(_) | Ty::Ref(_))
    }

    /// Go's `TypeUnder`.
    fn under(self) -> Ty<'a> {
        let mut t = self;
        loop {
            match t {
                Ty::Named(n) => t = Ty::of_type(n.inner()),
                Ty::Ref(r) => t = Ty::of_type(&r.1),
                t => return t,
            }
        }
    }

    /// Go's `IsOptionType`.
    fn is_option(self) -> bool {
        matches!(self.under(), Ty::Opt(_) | Ty::T(Type::Option(_)))
    }

    /// Go's `Implied`.  `memo` holds the answers for the record and
    /// error values (by address) of the value being formatted, so asking
    /// at each level of a deep value takes linear time.
    fn implied(self, memo: &mut HashMap<usize, bool>) -> bool {
        crate::stack::grow(|| match self {
            Ty::Prim(p) => implied_primitive(p),
            Ty::Named(_) | Ty::Ref(_) | Ty::Opt(_) => false,
            Ty::T(t) => implied_type(t),
            Ty::Rec(fields) => {
                // A record of primitive values is answered as fast without
                // the memo.
                if fields.iter().all(|(_, v)| v.primitive().is_some()) {
                    return fields
                        .iter()
                        .all(|(_, v)| implied_primitive(v.primitive().expect("primitive")));
                }
                let key = fields.as_ptr() as usize;
                if let Some(&b) = memo.get(&key) {
                    return b;
                }
                let b = fields.iter().all(|(_, v)| Ty::of(v).implied(memo));
                memo.insert(key, b);
                b
            }
            Ty::Err(x) => {
                let key = x as *const Value as usize;
                if let Some(&b) = memo.get(&key) {
                    return b;
                }
                let b = Ty::of(x).implied(memo);
                memo.insert(key, b);
                b
            }
            Ty::Arr(t) | Ty::Set(t) => implied_type(t),
            Ty::Map(k, v) => implied_type(k) && implied_type(v),
            Ty::Sup(_) => true,
        })
    }

    /// Go's `SelfDescribing`.
    fn self_describing(self, memo: &mut HashMap<usize, bool>) -> bool {
        crate::stack::grow(|| {
            if self.implied(memo) {
                return true;
            }
            match self {
                Ty::Rec(_) | Ty::Err(_) | Ty::Arr(_) | Ty::Set(_) | Ty::Map(..) => true,
                Ty::T(t) => matches!(
                    t,
                    Type::Record(_) | Type::Array(_) | Type::Set(_) | Type::Map(_) | Type::Error(_)
                ),
                Ty::Named(n) => {
                    !n.inner().is_named() && Ty::of_type(n.inner()).self_describing(memo)
                }
                _ => false,
            }
        })
    }
}

fn implied_primitive(p: Primitive) -> bool {
    use Primitive as P;
    matches!(
        p,
        P::Int64
            | P::Duration
            | P::Timestamp
            | P::Float64
            | P::Bool
            | P::Bytes
            | P::String
            | P::Ip
            | P::Net
            | P::Uuid
            | P::Type
            | P::Null
            | P::Missing
            | P::None
    )
}

fn implied_type(t: &Type) -> bool {
    crate::stack::grow(|| match t {
        Type::Primitive(p) => implied_primitive(*p),
        Type::Record(a) => a.flag(Implied, |fields| fields.iter().all(|f| implied_type(&f.ty))),
        Type::Array(a) | Type::Set(a) | Type::Error(a) => a.flag(Implied, implied_type),
        Type::Map(a) => a.flag(Implied, |kv| implied_type(&kv.0) && implied_type(&kv.1)),
        Type::Super(_) => true,
        _ => false,
    })
}

/// Go's `IsPrimitiveType`: whether `t` isn't a record, array, set, map,
/// or union type (or a named or ref type of one).  Enum, error, option,
/// super, and decimal types are "primitive" here.
fn is_primitive_type(t: &Type) -> bool {
    !matches!(
        t.under(),
        Type::Record(_) | Type::Array(_) | Type::Set(_) | Type::Map(_) | Type::Union(_)
    )
}

/// Go's `isShortType`.
fn is_short(t: &Type) -> bool {
    if let Type::Named(n) = t {
        return n.name().len() < 20;
    }
    if is_primitive_type(t) {
        return true;
    }
    crate::stack::grow(|| match t {
        Type::Record(a) => a.flag(Short, |fields| {
            fields.len() <= 4 && fields.iter().all(|f| is_short(&f.ty) && f.name.len() <= 12)
        }),
        Type::Array(a) | Type::Set(a) => a.flag(Short, is_short),
        Type::Map(a) => a.flag(Short, |kv| is_short(&kv.0) && is_short(&kv.1)),
        Type::Union(a) => a.flag(Short, |types| {
            types.len() <= 6 && types.iter().all(is_short)
        }),
        // A ref type of a container type.
        _ => false,
    })
}

/// Go's `QuotedName`: `name` as is if it's an identifier, else quoted.
pub fn quoted_name(name: &str) -> String {
    if lexer::is_identifier(name) {
        name.to_string()
    } else {
        quoted_string(name)
    }
}

/// Go's `QuotedTypeName`.
fn quoted_type_name(name: &str) -> String {
    if lexer::is_type_name(name) {
        name.to_string()
    } else {
        quoted_string(name)
    }
}

/// Go's `quoteHexyString`: a name of at most four hex digits is quoted
/// (with Go's `%q`, which for such a name is just double quotes).
fn quote_hexy(s: String) -> String {
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return s;
    }
    format!("\"{s}\"")
}

/// Go's `QuotedString`.
pub(crate) fn quoted_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    crate::value::quote_string(&mut out, s);
    out
}

/// Strips named and ref types off a value (Go's `TypeUnder` on its type).
fn strip_named(mut v: &Value) -> &Value {
    while let Value::Named(_, x) | Value::Ref(_, x) = v {
        v = x;
    }
    v
}

fn is_option_none(v: &Value) -> bool {
    matches!(v, Value::Option(_, None))
}

/// Go's `formatterT` and `formatter`: the text being built and the
/// indentation.
pub(super) struct Fmt {
    tab: usize,
    newline: &'static str,
    pub(super) out: String,
    /// The memo of [`Ty::implied`] for the value being formatted.
    implied: HashMap<usize, bool>,
    /// Whether the values formatted are defused for display (see
    /// [`Value::defuse_for_display`]), so a type with super types in it
    /// is the fused type of values of its subtypes.  When false, values
    /// of super types are formatted as they are, as Go's `-superfused`
    /// does.
    pub(super) defused: bool,
    /// The depth of the calls of [`Fmt::value`].
    depth: usize,
    /// Terminal colors, as Go's formatter writes when `color.Enabled`.
    pub(super) colors: Stack,
}

impl Fmt {
    pub(super) fn new(pretty: usize) -> Fmt {
        Fmt {
            tab: pretty,
            newline: if pretty > 0 { "\n" } else { "" },
            out: String::new(),
            implied: HashMap::new(),
            defused: true,
            depth: 0,
            colors: Stack::default(),
        }
    }

    /// Readies the formatter for another value, keeping its buffers.
    pub(super) fn reset(&mut self) {
        self.out.clear();
        self.implied.clear();
        self.depth = 0;
        self.colors.clear();
    }

    fn start_color(&mut self, code: color::Code) {
        self.colors.start(&mut self.out, code);
    }

    fn end_color(&mut self) {
        self.colors.end(&mut self.out);
    }

    fn build(&mut self, s: &str) {
        self.out.push_str(s);
    }

    fn indent(&mut self, n: usize, s: &str) {
        for _ in 0..n {
            self.out.push(' ');
        }
        self.out.push_str(s);
    }

    /// Go's `formatValueAndDecorate`.
    pub(super) fn value_and_decorate(&mut self, v: &Value) {
        let ty = Ty::of(v);
        let known = ty.is_known();
        if known && is_option_none(strip_named(v)) {
            // A none of a named option type is decorated by the type name.
            self.build("none");
        } else {
            self.value(0, v, known, false, false);
        }
        // Go decorates an empty container as if it weren't empty, so the
        // type of an empty array of int8, say, is lost (see
        // port/DIVERGENCES.md).
        // (An empty map whose key or value type is a union is decorated
        // by formatMap as it is.)
        let empty = match v {
            Value::Array(_, vals) | Value::Set(_, vals) => vals.is_empty(),
            Value::Map(k, t, entries) => {
                entries.is_empty()
                    && !ElemHelper::new(k, self.defused).is_union()
                    && !ElemHelper::new(t, self.defused).is_union()
            }
            _ => false,
        };
        self.decorate(ty, empty, is_option_none(v), 0);
    }

    /// Go's `formatValue`.
    fn value(
        &mut self,
        indent: usize,
        v: &Value,
        parent_known: bool,
        decorate: bool,
        is_opt_field: bool,
    ) {
        // Checking the stack takes a good part of the time to format a
        // small value, so it's checked every sixteen levels, which fit in
        // the red zone.
        self.depth += 1;
        if self.depth % 16 == 0 {
            crate::stack::grow(|| self.value_(indent, v, parent_known, decorate, is_opt_field))
        } else {
            self.value_(indent, v, parent_known, decorate, is_opt_field)
        }
        self.depth -= 1;
    }

    fn value_(
        &mut self,
        indent: usize,
        v: &Value,
        parent_known: bool,
        decorate: bool,
        is_opt_field: bool,
    ) {
        let ty = Ty::of(v);
        let known = parent_known || ty.is_known();
        let mut empty = false;
        let mut is_none = false;
        match v {
            Value::Named(_, x) => {
                if !parent_known && is_option_none(strip_named(x)) {
                    // A none of a named option type is decorated by the
                    // type name.
                    self.build("none");
                } else {
                    self.value(indent, x, known, false, is_opt_field);
                }
            }
            // A ref is formatted as its key and decorated with its ref
            // type.
            Value::Ref(_, x) => self.value(indent, x, known, false, is_opt_field),
            Value::Record(fields) => self.record(indent, fields, known),
            Value::Array(t, vals) => {
                empty = self.elems(indent, "[", "]", t, vals, known, ty);
            }
            Value::Set(t, vals) => {
                empty = self.elems(indent, "set[", "]", t, vals, known, ty);
            }
            Value::Union(_, x) => {
                // Go always decorates the value of a union so its type
                // gives the union's tag.
                self.value(indent, x, false, true, false);
            }
            Value::Map(k, t, entries) => {
                empty = self.map(indent, k, t, entries, known, ty);
            }
            Value::Enum(Type::Enum(symbols), k) => {
                self.build("\"");
                self.build(symbols.get(*k as usize).map_or("", String::as_str));
                self.build("\"");
            }
            Value::Error(x) => {
                self.start_color(color::RED);
                self.build("error");
                self.end_color();
                self.build("(");
                self.value(indent, x, known, true, false);
                self.build(")");
            }
            Value::Super(t, x, sub) => {
                if *t == Type::ALL {
                    self.value(indent, x, false, true, is_opt_field);
                    self.start_color(color::gray(200));
                    self.build("::any");
                    self.end_color();
                    return;
                }
                self.start_color(color::GREEN);
                self.build("super");
                self.end_color();
                self.build("(");
                self.value(indent, x, known, true, false);
                self.build(",");
                self.type_value(indent, sub);
                self.build(")");
                // A super value's type is implied by its value.
                return;
            }
            Value::Option(_, None) => {
                self.build("none");
                // When the option type is implied by a parent decorator,
                // the decorator turns the none back into this option's
                // none.
                is_none = true;
            }
            Value::Option(_, Some(x)) => {
                if !is_opt_field {
                    self.build("some(");
                }
                self.value(indent, x, known, true, false);
                if !is_opt_field {
                    self.build(")");
                }
            }
            Value::Type(t) => {
                self.start_color(color::gray(200));
                self.type_value(indent, t);
                self.end_color();
            }
            v => {
                // Go colors strings green and resets around the others.
                let code = if matches!(v, Value::String(_)) {
                    color::GREEN
                } else {
                    color::RESET
                };
                self.start_color(code);
                format_primitive(&mut self.out, v);
                self.end_color();
            }
        }
        if decorate && !parent_known {
            self.decorate(ty, empty, is_none, indent);
        }
    }

    /// Go's `formatTypeValue`.
    fn type_value(&mut self, indent: usize, t: &Type) {
        self.start_color(color::gray(160));
        self.build("<");
        if is_short(t) {
            self.ty(indent, Ty::of_type(t), false);
        } else {
            self.build(self.newline);
            let indent = indent + self.tab;
            self.indent(indent, "");
            self.ty(indent, Ty::of_type(t), false);
            self.indent(indent - self.tab, "");
        }
        self.build(">");
        self.end_color();
    }

    /// Go's `formatter.decorate`.
    fn decorate(&mut self, ty: Ty, empty: bool, is_typed_none: bool, indent: usize) {
        if (!empty && ty.implied(&mut self.implied))
            || (empty && inner_empty_type(ty, self.defused))
            || (ty.is_option() && ty.name().is_none() && !is_typed_none)
        {
            return;
        }
        self.start_color(color::gray(200));
        self.decorate_(ty, empty, is_typed_none, indent);
        self.end_color();
    }

    /// The decorator [`Fmt::decorate`] colors, once it's needed.
    fn decorate_(&mut self, ty: Ty, empty: bool, is_typed_none: bool, indent: usize) {
        if let Some(name) = ty.name() {
            self.build("::");
            self.build(&quote_hexy(quoted_type_name(name)));
            return;
        }
        // (Go also requires that the value not be a typed none here, but the
        // option type of one isn't self-describing.)
        if !empty && ty.self_describing(&mut self.implied) {
            return;
        }
        self.build("::");
        let mut ty = ty;
        if is_typed_none {
            // A typed none is decorated with the type under its option
            // type, as decorating a none implies an option type, and an
            // option of a union is spelled option(T1|T2...) to tell it
            // from a union with none.
            let inner: &Type = match ty {
                Ty::Opt(t) => t,
                Ty::T(Type::Option(t)) => t,
                _ => unreachable!("typed none of a non-option type"),
            };
            // A value defused for display keeps the type of a none, whose
            // super types defuse to their fused types.
            if self.defused && has_super(inner) {
                if let Some(d) = Defused::of(inner) {
                    if matches!(d, Defused::Union(_) | Defused::T(Type::Union(_))) {
                        self.build("option");
                    }
                    self.defused_type(&d, true);
                    return;
                }
            }
            if matches!(inner, Type::Union(_)) {
                self.build("option");
            }
            ty = Ty::of_type(inner);
        }
        self.ty(indent, ty, true);
    }

    /// Formats a defused type (on one line, as formatting its type would
    /// with no indentation).
    fn defused_type(&mut self, d: &Defused, parens: bool) {
        crate::stack::grow(|| match d {
            Defused::T(t) => {
                let mut f = Fmt::new(0);
                f.ty(0, Ty::of_type(t), parens);
                self.build(&f.out);
            }
            Defused::Record(fields) => {
                self.build("{");
                for (k, (name, t)) in fields.iter().enumerate() {
                    if k > 0 {
                        self.build(",");
                    }
                    self.build(&quoted_name(name));
                    match t {
                        Defused::Option(t) => {
                            self.build("?:");
                            self.defused_type(t, false);
                        }
                        Defused::T(Type::Option(t)) => {
                            self.build("?:");
                            self.defused_type(&Defused::T(t), false);
                        }
                        t => {
                            self.build(":");
                            self.defused_type(t, false);
                        }
                    }
                }
                self.build("}");
            }
            Defused::Array(t) => self.defused_wrapped("[", t, "]"),
            Defused::Set(t) => self.defused_wrapped("set[", t, "]"),
            Defused::Map(k, v) => {
                self.build("map{");
                self.defused_type(k, false);
                self.build(":");
                self.defused_type(v, false);
                self.build("}");
            }
            Defused::Union(types) => {
                if parens {
                    self.build("(");
                }
                for (k, t) in types.iter().enumerate() {
                    if k > 0 {
                        self.build("|");
                    }
                    self.defused_type(t, false);
                }
                if parens {
                    self.build(")");
                }
            }
            Defused::Option(t) => self.defused_wrapped("option(", t, ")"),
            Defused::Error(t) => self.defused_wrapped("error(", t, ")"),
        })
    }

    fn defused_wrapped(&mut self, open: &str, d: &Defused, close: &str) {
        self.build(open);
        self.defused_type(d, false);
        self.build(close);
    }

    /// Go's `formatRecord`.
    fn record(&mut self, indent: usize, fields: &[(String, Value)], known: bool) {
        self.build("{");
        let indent = indent + self.tab;
        let mut n = 0;
        for (name, v) in fields {
            if known && is_option_none(strip_named(v)) {
                // When the record type is implied by a parent decorator,
                // optional fields that are none are omitted as the
                // decorator fills them back in.
                continue;
            }
            n += 1;
            if n > 1 {
                self.build(",");
            }
            self.build(self.newline);
            self.start_color(color::BLUE);
            self.indent(indent, "");
            if lexer::is_identifier(name) {
                self.build(name);
            } else {
                crate::value::quote_string(&mut self.out, name);
            }
            let is_opt_field = Ty::of(v).is_option();
            if is_opt_field {
                self.build("?");
            }
            self.end_color();
            self.build(":");
            if self.tab > 0 {
                self.build(" ");
            }
            self.value(indent, v, known, true, is_opt_field);
        }
        if n == 0 {
            self.build("}");
            return;
        }
        self.build(self.newline);
        self.indent(indent - self.tab, "}");
    }

    /// Go's `formatElems`: returns true if there are no elements.
    #[allow(clippy::too_many_arguments)]
    fn elems(
        &mut self,
        indent: usize,
        open: &str,
        close: &str,
        elem: &Type,
        vals: &[Value],
        known: bool,
        ty: Ty,
    ) -> bool {
        self.build(open);
        if vals.is_empty() {
            self.build(close);
            return true;
        }
        let indent = indent + self.tab;
        let mut sep = self.newline.to_string();
        let mut helper = ElemHelper::new(elem, self.defused);
        for v in vals {
            self.build(&sep);
            self.indent(indent, "");
            let v = helper.add(v);
            self.value(indent, v, helper.known(known), true, false);
            sep = format!(",{}", self.newline);
        }
        self.build(self.newline);
        self.indent(indent - self.tab, close);
        if helper.needs_decoration() {
            // If we haven't seen all the types in the union, print the
            // decorator so the fullness of the union is preserved.
            self.decorate(ty, true, false, indent);
        }
        false
    }

    /// Go's `formatMap`: returns true if there are no entries.
    fn map(
        &mut self,
        indent: usize,
        kt: &Type,
        vt: &Type,
        entries: &[(Value, Value)],
        known: bool,
        ty: Ty,
    ) -> bool {
        self.build("map{");
        let indent = indent + self.tab;
        let mut sep = self.newline.to_string();
        let mut keys = ElemHelper::new(kt, self.defused);
        let mut vals = ElemHelper::new(vt, self.defused);
        for (k, v) in entries {
            self.build(&sep);
            self.indent(indent, "");
            let k = keys.add(k);
            self.value(indent, k, keys.known(known), true, false);
            if matches!(strip_named(k), Value::Ip(std::net::IpAddr::V6(_))) {
                // To avoid ambiguity, whitespace must separate an IPv6
                // map key from the colon that follows it.
                self.build(" ");
            }
            self.build(":");
            if self.tab > 0 {
                self.build(" ");
            }
            let v = vals.add(v);
            self.value(indent, v, vals.known(known), true, false);
            sep = format!(",{}", self.newline);
        }
        self.build(self.newline);
        self.indent(indent - self.tab, "}");
        if keys.needs_decoration() || vals.needs_decoration() {
            self.decorate(ty, true, false, indent);
        }
        entries.is_empty()
    }

    /// Go's `formatType`.
    pub(super) fn ty(&mut self, indent: usize, ty: Ty, parens: bool) {
        crate::stack::grow(|| self.ty_(indent, ty, parens))
    }

    fn ty_(&mut self, indent: usize, ty: Ty, parens: bool) {
        match ty {
            Ty::Prim(p) => self.build(p.name()),
            Ty::Named(n) => self.build(&quoted_name(n.name())),
            Ty::Ref(r) => {
                self.build("ref(");
                self.build(&format_uuid(&r.0));
                self.build(",");
                self.ty(indent, Ty::of_type(&r.1), false);
                self.build(")");
            }
            Ty::Rec(fields) => {
                let fields: Vec<(&str, Ty)> = fields
                    .iter()
                    .map(|(n, v)| (n.as_str(), Ty::of(v)))
                    .collect();
                self.record_type(indent, &fields);
            }
            Ty::Err(x) => {
                self.build("error(");
                self.ty(indent, Ty::of(x), false);
                self.build(")");
            }
            Ty::Arr(t) => self.wrapped("[", indent, t, "]"),
            Ty::Set(t) => self.wrapped("set[", indent, t, "]"),
            Ty::Map(k, v) => self.map_type(indent, k, v),
            Ty::Opt(t) => self.wrapped("option(", indent, t, ")"),
            Ty::Sup(t) => self.wrapped("super(", indent, t, ")"),
            Ty::T(t) => match t {
                Type::Primitive(_) | Type::Named(_) | Type::Ref(_) => {
                    self.ty(indent, Ty::of_type(t), parens)
                }
                Type::Record(fields) => {
                    let fields: Vec<(&str, Ty)> = fields
                        .iter()
                        .map(|f| (f.name.as_str(), Ty::of_type(&f.ty)))
                        .collect();
                    self.record_type(indent, &fields);
                }
                Type::Array(t) => self.wrapped("[", indent, t, "]"),
                Type::Set(t) => self.wrapped("set[", indent, t, "]"),
                Type::Map(kv) => self.map_type(indent, &kv.0, &kv.1),
                Type::Union(types) => self.union_type(indent, t, types, parens),
                Type::Enum(symbols) => {
                    self.build("enum(");
                    for (k, s) in symbols.iter().enumerate() {
                        if k > 0 {
                            self.build(",");
                        }
                        self.build(&quoted_name(s));
                    }
                    self.build(")");
                }
                Type::Error(t) => self.wrapped("error(", indent, t, ")"),
                Type::Super(t) => self.wrapped("super(", indent, t, ")"),
                Type::Option(t) => self.wrapped("option(", indent, t, ")"),
                Type::Decimal(d) => self.build(&format!("decimal({},{})", d.0, d.1)),
            },
        }
    }

    fn wrapped(&mut self, open: &str, indent: usize, t: &Type, close: &str) {
        self.build(open);
        self.ty(indent, Ty::of_type(t), false);
        self.build(close);
    }

    fn map_type(&mut self, indent: usize, k: &Type, v: &Type) {
        self.build("map{");
        let (newline, tab, indent) = if is_primitive_type(k) && is_primitive_type(v) {
            ("", 0, 0)
        } else {
            (self.newline, self.tab, indent + self.tab)
        };
        self.build(newline);
        self.indent(indent, "");
        self.ty(indent, Ty::of_type(k), false);
        self.build(":");
        if tab > 0 {
            self.build(" ");
        }
        self.ty(indent, Ty::of_type(v), false);
        self.build(newline);
        if !newline.is_empty() {
            self.indent(indent - tab, "}");
        } else {
            self.build("}");
        }
    }

    /// Go's `formatTypeRecord`.
    fn record_type(&mut self, indent: usize, fields: &[(&str, Ty)]) {
        self.build("{");
        let mut sep = self.newline.to_string();
        let indent = indent + self.tab;
        for (name, ty) in fields {
            self.build(&sep);
            self.indent(indent, &quoted_name(name));
            let opt: Option<&Type> = match ty {
                Ty::Opt(t) => Some(t),
                Ty::T(Type::Option(t)) => Some(t),
                _ => None,
            };
            let ty = match opt {
                Some(t) => {
                    self.build("?");
                    Ty::of_type(t)
                }
                None => *ty,
            };
            self.build(":");
            if self.tab > 0 {
                self.build(" ");
            }
            self.ty(indent, ty, false);
            sep = format!(",{}", self.newline);
        }
        self.build(self.newline);
        self.indent(indent - self.tab, "}");
    }

    /// Go's `formatTypeUnion`.
    fn union_type(&mut self, indent: usize, t: &Type, types: &[Type], parens: bool) {
        if is_short(t) {
            if parens {
                self.build("(");
            }
            for (k, t) in types.iter().enumerate() {
                if k > 0 {
                    self.build("|");
                }
                self.ty(indent, Ty::of_type(t), false);
            }
            if parens {
                self.build(")");
            }
            return;
        }
        let wrap = parens || self.tab != 0;
        if wrap {
            self.build("(");
        }
        let mut sep = self.newline.to_string();
        let indent = indent + self.tab;
        for t in types {
            self.build(&sep);
            self.indent(indent, "");
            self.ty(indent, Ty::of_type(t), false);
            sep = format!("|{}", self.newline);
        }
        if wrap {
            self.build(self.newline);
            self.indent(indent - self.tab, ")");
        }
    }
}

/// A type with each super type replaced by its fused type, as Go's
/// `SuperDefuse.defuseType` makes it, but without a context (see
/// [`Value::defuse_for_display`]): `T` is a type with no super type in
/// it.
enum Defused<'a> {
    T(&'a Type),
    Record(Vec<(&'a str, Defused<'a>)>),
    Array(Box<Defused<'a>>),
    Set(Box<Defused<'a>>),
    Map(Box<Defused<'a>>, Box<Defused<'a>>),
    Union(Vec<Defused<'a>>),
    Option(Box<Defused<'a>>),
    Error(Box<Defused<'a>>),
}

impl<'a> Defused<'a> {
    /// Returns the defused type of `t`, or `None` if it has `super(all)` in
    /// it.
    fn of(t: &'a Type) -> Option<Defused<'a>> {
        if !has_super(t) {
            return Some(Defused::T(t));
        }
        let wrap = |x: &'a Type| Defused::of(x).map(Box::new);
        crate::stack::grow(|| {
            Some(match t {
                Type::Super(x) if **x == Type::ALL => return None,
                Type::Super(x) => return Defused::of(x),
                Type::Record(fields) => Defused::Record(
                    fields
                        .iter()
                        .map(|f| Some((f.name.as_str(), Defused::of(&f.ty)?)))
                        .collect::<Option<_>>()?,
                ),
                Type::Array(x) => Defused::Array(wrap(x)?),
                Type::Set(x) => Defused::Set(wrap(x)?),
                Type::Map(kv) => Defused::Map(wrap(&kv.0)?, wrap(&kv.1)?),
                Type::Option(x) => Defused::Option(wrap(x)?),
                Type::Error(x) => Defused::Error(wrap(x)?),
                Type::Union(types) => {
                    // Go's Flatten and LookupTypeUnion: the members of
                    // member unions, deduplicated, in canonical order.
                    let mut members = Vec::new();
                    for t in types.iter() {
                        match Defused::of(t)? {
                            Defused::Union(m) => members.extend(m),
                            Defused::T(Type::Union(m)) => members.extend(m.iter().map(Defused::T)),
                            d => members.push(d),
                        }
                    }
                    members.sort_by(Defused::cmp);
                    members.dedup_by(|a, b| Defused::cmp(a, b).is_eq());
                    if members.len() == 1 {
                        return members.pop();
                    }
                    Defused::Union(members)
                }
                t => Defused::T(t),
            })
        })
    }

    /// The parts of a type, as a `Defused` one level deep.
    fn view(&self) -> Defused<'a> {
        let t = |x: &'a Type| Box::new(Defused::T(x));
        match self {
            Defused::T(Type::Record(fields)) => Defused::Record(
                fields
                    .iter()
                    .map(|f| (f.name.as_str(), Defused::T(&f.ty)))
                    .collect(),
            ),
            Defused::T(Type::Array(x)) => Defused::Array(t(x)),
            Defused::T(Type::Set(x)) => Defused::Set(t(x)),
            Defused::T(Type::Map(kv)) => Defused::Map(t(&kv.0), t(&kv.1)),
            Defused::T(Type::Option(x)) => Defused::Option(t(x)),
            Defused::T(Type::Error(x)) => Defused::Error(t(x)),
            Defused::T(Type::Union(m)) => Defused::Union(m.iter().map(Defused::T).collect()),
            d => d.shallow(),
        }
    }

    /// A copy of a `Defused` whose parts that aren't types are viewed
    /// again (`Defused` holds no `Clone` parts but types).
    fn shallow(&self) -> Defused<'a> {
        crate::stack::grow(|| match self {
            Defused::T(t) => Defused::T(t),
            Defused::Record(f) => {
                Defused::Record(f.iter().map(|(n, d)| (*n, d.shallow())).collect())
            }
            Defused::Array(x) => Defused::Array(Box::new(x.shallow())),
            Defused::Set(x) => Defused::Set(Box::new(x.shallow())),
            Defused::Map(k, v) => Defused::Map(Box::new(k.shallow()), Box::new(v.shallow())),
            Defused::Union(m) => Defused::Union(m.iter().map(Defused::shallow).collect()),
            Defused::Option(x) => Defused::Option(Box::new(x.shallow())),
            Defused::Error(x) => Defused::Error(Box::new(x.shallow())),
        })
    }

    fn kind(&self) -> Kind {
        match self {
            Defused::T(t) => t.kind(),
            Defused::Record(_) => Kind::Record,
            Defused::Array(_) => Kind::Array,
            Defused::Set(_) => Kind::Set,
            Defused::Map(..) => Kind::Map,
            Defused::Union(_) => Kind::Union,
            Defused::Option(_) => Kind::Option,
            Defused::Error(_) => Kind::Error,
        }
    }

    /// Go's `CompareTypes` (see [`crate::types::compare_types`]).
    fn cmp(a: &Defused, b: &Defused) -> Ordering {
        crate::stack::grow(|| {
            if let (Defused::T(x), Defused::T(y)) = (a, b) {
                return compare_types(x, y);
            }
            let named = |d: &Defused| matches!(d, Defused::T(Type::Named(_)));
            match (named(a), named(b)) {
                (true, false) => return Ordering::Less,
                (false, true) => return Ordering::Greater,
                _ => {}
            }
            let kind = a.kind().cmp(&b.kind());
            if kind.is_ne() {
                return kind;
            }
            let each = |x: &[Defused], y: &[Defused]| {
                x.len().cmp(&y.len()).then_with(|| {
                    x.iter()
                        .zip(y)
                        .map(|(s, t)| Defused::cmp(s, t))
                        .find(|o| o.is_ne())
                        .unwrap_or(Ordering::Equal)
                })
            };
            match (a.view(), b.view()) {
                (Defused::Record(x), Defused::Record(y)) => x
                    .len()
                    .cmp(&y.len())
                    .then_with(|| {
                        x.iter()
                            .zip(&y)
                            .map(|(f, g)| f.0.cmp(g.0))
                            .find(|o| o.is_ne())
                            .unwrap_or(Ordering::Equal)
                    })
                    .then_with(|| {
                        x.iter()
                            .zip(&y)
                            .map(|(f, g)| Defused::cmp(&f.1, &g.1))
                            .find(|o| o.is_ne())
                            .unwrap_or(Ordering::Equal)
                    }),
                (Defused::Array(x), Defused::Array(y))
                | (Defused::Set(x), Defused::Set(y))
                | (Defused::Option(x), Defused::Option(y))
                | (Defused::Error(x), Defused::Error(y)) => Defused::cmp(&x, &y),
                (Defused::Map(k, v), Defused::Map(l, w)) => {
                    Defused::cmp(&k, &l).then_with(|| Defused::cmp(&v, &w))
                }
                (Defused::Union(x), Defused::Union(y)) => each(&x, &y),
                _ => Ordering::Equal,
            }
        })
    }
}

/// Go's `innerEmptyType`.  A value defused for display (if `defused`)
/// keeps the fused element type of a container, which defuses to none
/// when it's empty.
fn inner_empty_type(ty: Ty, defused: bool) -> bool {
    let none = |t: &Type| *t == Type::NONE || defused && has_super(t);
    match ty {
        Ty::Arr(t) | Ty::Set(t) => none(t),
        Ty::T(Type::Array(t) | Type::Set(t)) => none(t),
        Ty::Map(k, v) => none(k) && none(v),
        Ty::T(Type::Map(kv)) => none(&kv.0) && none(&kv.1),
        _ => false,
    }
}

/// Go's `elemHelper`: the elements of a container whose element type is a
/// union are formatted as values of the union's members, and the container
/// needs a decorator unless each member is seen.
struct ElemHelper<'a> {
    named: bool,
    members: Option<&'a [Type]>,
    seen: HashSet<usize>,
}

impl<'a> ElemHelper<'a> {
    /// A helper for elements of type `t` of a value that is defused for
    /// display if `defused`.
    fn new(t: &'a Type, defused: bool) -> ElemHelper<'a> {
        // A value defused for display keeps the fused element type of a
        // container, which defuses to the union of the types of its
        // elements, each of which is seen.
        if defused && has_super(t) {
            return ElemHelper {
                named: false,
                members: None,
                seen: HashSet::new(),
            };
        }
        let members = match t.under() {
            Type::Union(types) => Some(&types[..]),
            _ => None,
        };
        ElemHelper {
            named: matches!(t, Type::Named(_) | Type::Ref(_)),
            members,
            seen: HashSet::new(),
        }
    }

    fn add<'v>(&mut self, v: &'v Value) -> &'v Value {
        let Some(members) = self.members else {
            return v;
        };
        // An element of a union type is a union value (perhaps of a named
        // type).
        match strip_named(v) {
            Value::Union(_, x) => {
                if let Some(k) = members.iter().position(|m| x.has_type(m)) {
                    self.seen.insert(k);
                }
                x
            }
            v => v,
        }
    }

    /// Whether the type of an element is known from its container's,
    /// where the container's is `known`.  Go's formatter passes `known`
    /// on to the members of a union as it does to other elements, but a
    /// known union type doesn't give its member type, so the members go
    /// undecorated and Go can't read its output (see port/DIVERGENCES.md).
    /// As Go does for a value of a union type, the member is decorated.
    fn known(&self, known: bool) -> bool {
        known && self.members.is_none()
    }

    fn is_union(&self) -> bool {
        self.members.is_some()
    }

    fn needs_decoration(&self) -> bool {
        // The elements of a named or ref type whose underlying type is a
        // union are formatted as the union's members, so the container's decorator is
        // needed to give their type.
        self.members
            .is_some_and(|m| self.named || self.seen.len() < m.len())
    }
}

/// Go's `formatPrimitive`.
pub(super) fn format_primitive(s: &mut String, v: &Value) {
    match v {
        Value::Uint8(x) => push_uint(s, u64::from(*x)),
        Value::Uint16(x) => push_uint(s, u64::from(*x)),
        Value::Uint32(x) => push_uint(s, u64::from(*x)),
        Value::Uint64(x) => push_uint(s, *x),
        Value::Int8(x) => push_int(s, i64::from(*x)),
        Value::Int16(x) => push_int(s, i64::from(*x)),
        Value::Int32(x) => push_int(s, i64::from(*x)),
        Value::Int64(x) => push_int(s, *x),
        Value::Duration(x) => s.push_str(&format_duration(*x)),
        Value::Timestamp(x) => s.push_str(&format_timestamp(*x)),
        Value::Float16(x) | Value::Float32(x) => s.push_str(&format_float(f64::from(*x), true)),
        Value::Float64(x) => s.push_str(&format_float(*x, false)),
        Value::Bool(x) => s.push_str(if *x { "true" } else { "false" }),
        Value::Bytes(b) => push_hex(s, b),
        Value::String(x) => crate::value::quote_string(s, x),
        Value::Ip(ip) => s.push_str(&ip.to_string()),
        Value::Net(ip, n) => s.push_str(&format!("{ip}/{n}")),
        Value::Uuid(u) => {
            for (i, b) in u.iter().enumerate() {
                if matches!(i, 4 | 6 | 8 | 10) {
                    s.push('-');
                }
                push_hex_byte(s, *b);
            }
        }
        Value::Null => s.push_str("null"),
        Value::Missing => s.push_str("missing"),
        Value::None => s.push_str("none"),
        // Go panics on values of types it can't format (e.g., decimal);
        // they're formatted as their bytes, as Go does for unimplemented
        // types.
        Value::Reserved(_, b) => push_hex(s, b),
        Value::Enum(..) => s.push_str("\"\""),
        v => unreachable!("not a primitive value: {v:?}"),
    }
}

fn push_hex(s: &mut String, b: &[u8]) {
    s.push_str("0x");
    for byte in b {
        push_hex_byte(s, *byte);
    }
}

fn push_hex_byte(s: &mut String, b: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    s.push(char::from(HEX[usize::from(b >> 4)]));
    s.push(char::from(HEX[usize::from(b & 15)]));
}

/// Appends the decimal digits of `v` (as `v.to_string()`, without
/// allocating).
pub fn push_uint(s: &mut String, mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    // The digits are ASCII.
    s.push_str(std::str::from_utf8(&buf[i..]).expect("ASCII digits"));
}

/// Appends `v` in decimal (as `v.to_string()`, without allocating).
pub fn push_int(s: &mut String, v: i64) {
    if v < 0 {
        s.push('-');
    }
    push_uint(s, v.unsigned_abs());
}

/// Go's `StreamFormatter.formatTypeDecls`: emits a declaration of each
/// named type in `ty` not already in `decls`, and returns true if `ty`
/// may hold type values (with Go's quirk that a named type declared
/// earlier doesn't count).
pub(super) fn type_decls(f: &mut Fmt, decls: &mut HashSet<String>, ty: Ty) -> bool {
    crate::stack::grow(|| match ty {
        Ty::Prim(p) => p == Primitive::Type,
        Ty::Named(n) => {
            let mut has = false;
            if decls.insert(n.name().to_string()) {
                has = type_decls(f, decls, Ty::of_type(n.inner()));
                f.build("type ");
                f.build(&quoted_name(n.name()));
                let space = if f.tab != 0 { " " } else { "" };
                f.build(space);
                f.build("=");
                f.build(space);
                f.ty(0, Ty::of_type(n.inner()), false);
                f.build("\n");
            }
            has
        }
        Ty::Ref(r) => type_decls(f, decls, Ty::of_type(&r.1)),
        Ty::Rec(fields) => {
            let mut has = false;
            for (_, v) in fields {
                has |= type_decls(f, decls, Ty::of(v));
            }
            has
        }
        Ty::Err(x) => type_decls(f, decls, Ty::of(x)),
        Ty::Arr(t) | Ty::Set(t) | Ty::Opt(t) | Ty::Sup(t) => type_decls(f, decls, Ty::of_type(t)),
        Ty::Map(k, v) => {
            type_decls(f, decls, Ty::of_type(k)) || type_decls(f, decls, Ty::of_type(v))
        }
        Ty::T(t) => match t {
            Type::Primitive(_) | Type::Named(_) | Type::Ref(_) => {
                type_decls(f, decls, Ty::of_type(t))
            }
            Type::Record(fields) => {
                let mut has = false;
                for field in fields.iter() {
                    has |= type_decls(f, decls, Ty::of_type(&field.ty));
                }
                has
            }
            Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Super(t) | Type::Option(t) => {
                type_decls(f, decls, Ty::of_type(t))
            }
            Type::Union(types) => {
                let mut has = false;
                for t in types.iter() {
                    has |= type_decls(f, decls, Ty::of_type(t));
                }
                has
            }
            Type::Map(kv) => {
                type_decls(f, decls, Ty::of_type(&kv.0)) || type_decls(f, decls, Ty::of_type(&kv.1))
            }
            Type::Enum(_) | Type::Decimal(_) => false,
        },
    })
}

/// [`type_decls`] of the type of `v`, where the type of a container whose
/// element type has a super type in it (as a value defused for display
/// keeps) is that of its elements.
pub(super) fn value_type_decls(f: &mut Fmt, decls: &mut HashSet<String>, v: &Value) -> bool {
    fn unwrap(v: &Value) -> &Value {
        match v {
            Value::Union(_, x) => x,
            v => v,
        }
    }
    crate::stack::grow(|| match v {
        Value::Record(fields) => {
            let mut has = false;
            for (_, x) in fields {
                has |= value_type_decls(f, decls, x);
            }
            has
        }
        Value::Error(x) => value_type_decls(f, decls, x),
        Value::Array(t, vals) | Value::Set(t, vals) if f.defused && has_super(t) => {
            let mut has = false;
            for x in vals {
                has |= value_type_decls(f, decls, unwrap(x));
            }
            has
        }
        Value::Map(k, t, entries) if f.defused && (has_super(k) || has_super(t)) => {
            // As Go's || (in type_decls), the value's declarations are
            // skipped if the key's type has type values.
            let mut has = false;
            for (k, _) in entries {
                has |= value_type_decls(f, decls, unwrap(k));
            }
            if !has {
                for (_, x) in entries {
                    has |= value_type_decls(f, decls, unwrap(x));
                }
            }
            has
        }
        Value::Option(t, Some(x)) if f.defused && has_super(t) => value_type_decls(f, decls, x),
        v => type_decls(f, decls, Ty::of(v)),
    })
}

/// Go's `StreamFormatter.formatTypeValueDecls`: emits the declarations of
/// the named types in the type values in `v`, walking `v` as Go's
/// `super.Walk` does (which doesn't descend into option values).
pub(super) fn type_value_decls(f: &mut Fmt, decls: &mut HashSet<String>, v: &Value) {
    crate::stack::grow(|| match v {
        Value::Type(t) => {
            type_decls(f, decls, Ty::of_type(t));
        }
        Value::Named(_, x)
        | Value::Ref(_, x)
        | Value::Union(_, x)
        | Value::Error(x)
        | Value::Super(_, x, _) => type_value_decls(f, decls, x),
        Value::Record(fields) => {
            for (_, x) in fields {
                type_value_decls(f, decls, x)
            }
        }
        Value::Array(_, vals) | Value::Set(_, vals) => {
            for x in vals {
                type_value_decls(f, decls, x)
            }
        }
        Value::Map(_, _, entries) => {
            for (k, x) in entries {
                type_value_decls(f, decls, k);
                type_value_decls(f, decls, x);
            }
        }
        _ => {}
    })
}
