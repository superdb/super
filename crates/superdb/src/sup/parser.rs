//! The SUP parser, which turns SUP text into a syntax tree of values and
//! types.
//!
//! Go source: `sup/parser.go`, `sup/parsertypes.go`, and
//! `sup/parservalues.go`.  The functions keep Go's names (`match_*`
//! returns `None` where Go returns a nil node and a nil error) and its
//! error messages.

use std::io::Read;

use super::ast::{AstType, AstValue, Decl, Field, TypeField, TypeName, Version};
use super::lexer::{id_char, is_digit, is_identifier, msg, no_eof, LexError, LexResult, Lexer};
use super::literal;
use crate::types::Primitive;

/// The deepest nesting of values and types the parser accepts.
pub(crate) const MAX_DEPTH: usize = crate::MAX_DEPTH;

pub(crate) struct Parser<'r> {
    pub(crate) lexer: Lexer<'r>,
    depth: usize,
}

enum ValueOrDecl {
    Value(AstValue),
    Decl(Decl),
}

impl<'r> Parser<'r> {
    pub(crate) fn new(reader: impl Read + Send + 'r) -> Parser<'r> {
        Parser {
            lexer: Lexer::new(reader),
            depth: 0,
        }
    }

    fn error(&self, m: impl std::fmt::Display) -> LexError {
        LexError::Msg(format!("line {}: parse error: {m}", self.lexer.line))
    }

    /// Runs `f` one level deeper, failing past `MAX_DEPTH` and growing the
    /// stack as needed.
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> LexResult<T>) -> LexResult<T> {
        if self.depth >= MAX_DEPTH {
            return Err(LexError::Msg(format!(
                "line {}: values or types nested more than {MAX_DEPTH} deep",
                self.lexer.line
            )));
        }
        self.depth += 1;
        let r = crate::stack::grow(|| f(self));
        self.depth -= 1;
        r
    }

    // Types.

    pub(crate) fn parse_type(&mut self) -> LexResult<AstType> {
        match self.match_type()? {
            Some(t) => Ok(t),
            None => Err(self.error("couldn't parse type")),
        }
    }

    pub(crate) fn match_type(&mut self) -> LexResult<Option<AstType>> {
        self.nested(|p| {
            let typ = p.match_type_component()?;
            if let Ok(true) = p.lexer.match_byte(b'|') {
                return p.match_type_union(typ).map(Some);
            }
            Ok(typ)
        })
    }

    fn match_type_component(&mut self) -> LexResult<Option<AstType>> {
        if let Some(t) = self.match_type_record()? {
            return Ok(Some(t));
        }
        if let Some(t) = self.match_type_array()? {
            return Ok(Some(t));
        }
        if let Some(t) = self.match_type_set_or_map()? {
            return Ok(Some(t));
        }
        if let Some(t) = self.match_type_parens()? {
            return Ok(Some(t));
        }
        self.match_type_name()
    }

    fn match_identifier(&mut self) -> LexResult<String> {
        self.lexer.skip_space()?;
        let (r, _) = self.lexer.peek_rune()?;
        if !id_char(r) {
            return Ok(String::new());
        }
        self.lexer.scan_identifier()
    }

    fn match_type_name(&mut self) -> LexResult<Option<AstType>> {
        self.lexer.skip_space()?;
        let (r, _) = self.lexer.peek_rune()?;
        if !(id_char(r) || is_digit(r) || r == '"') {
            return Ok(None);
        }
        let mut name = self.lexer.scan_type_name()?;
        match name.as_str() {
            "error" => {
                return self
                    .match_type_body("error")
                    .map(|t| Some(AstType::Error(t.into())))
            }
            "super" => {
                return self
                    .match_type_body("super")
                    .map(|t| Some(AstType::Super(t.into())))
            }
            "option" => {
                return self
                    .match_type_body("option")
                    .map(|t| Some(AstType::Option(t.into())))
            }
            "ref" => {
                if let Some(t) = self.match_type_table_ref_body()? {
                    return Ok(Some(t));
                }
            }
            "enum" => return self.match_type_enum_body().map(Some),
            "decimal" => return self.match_type_decimal_body().map(Some),
            "timestamp" | "timestamp_ntz" | "time" => {
                if let Some(precision) = self.match_precision()? {
                    name = precision_type_name(&name, precision);
                    if Primitive::from_name(&name).is_none() {
                        return Err(self.error(format!(
                            "invalid precision for type {name} (must be 0, 3, 6, or 9)"
                        )));
                    }
                }
            }
            _ => {}
        }
        if Primitive::from_name(&name).is_some() {
            return Ok(Some(AstType::Primitive(name)));
        }
        self.match_type_ref(name, r == '"')
            .map(|n| Some(AstType::Name(n)))
    }

    /// Matches the rest of a reference to a named type after `text`, which
    /// was read as a name.
    fn match_type_ref(&mut self, text: String, quoted: bool) -> LexResult<TypeName> {
        let (mut prefix, mut name) = (None, text);
        if !quoted {
            if let Some(p) = name.strip_suffix('.') {
                if matches!(self.lexer.peek_byte(), Ok(b'"')) {
                    prefix = Some(p.to_string());
                    name = self.lexer.scan_type_name()?;
                }
            }
            if let (None, Some((p, n))) = (&prefix, name.split_once('.')) {
                (prefix, name) = (Some(p.to_string()), n.to_string());
            }
        }
        let version = self.match_type_version(&name)?;
        Ok(TypeName {
            prefix,
            name,
            version,
        })
    }

    fn match_type_version(&mut self, name: &str) -> LexResult<Option<Version>> {
        if !no_eof(self.lexer.match_tight(b'@'))? {
            return Ok(None);
        }
        let mut s = String::new();
        loop {
            match self.lexer.peek_byte() {
                Ok(b) if b.is_ascii_alphanumeric() => {
                    s.push(char::from(b));
                    self.lexer.skip(1)?;
                }
                Ok(_) | Err(LexError::Eof) => break,
                Err(e) => return Err(e),
            }
        }
        if let Some(h) = s.strip_prefix('h') {
            let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
            if (6..=32).contains(&h.len()) && h.bytes().all(hex) {
                return Ok(Some(Version::Hash(h.to_string())));
            }
        } else if !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(l) = s.parse() {
                return Ok(Some(Version::Label(l)));
            }
        }
        Err(self.error(format!(
            "bad version {} of type {}: must be a number from 1 to {}, or h and 6 to 32 \
             lowercase hex digits",
            quote(&s),
            quote(name),
            u32::MAX,
        )))
    }

    fn match_precision(&mut self) -> LexResult<Option<u64>> {
        if !no_eof(self.lexer.match_byte(b'('))? {
            return Ok(None);
        }
        let precision = self.match_type_param()?;
        if !matches!(self.lexer.match_byte(b')'), Ok(true)) {
            return Err(self.error("mismatched parentheses in type precision"));
        }
        Ok(Some(precision))
    }

    fn match_type_decimal_body(&mut self) -> LexResult<AstType> {
        if !matches!(self.lexer.match_byte(b'('), Ok(true)) {
            return Err(self.error("decimal type requires precision as in decimal(p,s)"));
        }
        let precision = self.match_type_param()?;
        let mut scale = 0;
        if self.lexer.match_byte(b',')? {
            scale = self.match_type_param()?;
        }
        if !matches!(self.lexer.match_byte(b')'), Ok(true)) {
            return Err(self.error("mismatched parentheses in decimal type"));
        }
        Ok(AstType::Decimal(precision, scale))
    }

    fn match_type_param(&mut self) -> LexResult<u64> {
        self.lexer.skip_space()?;
        let (mut n, mut digits) = (0u64, 0);
        loop {
            match self.lexer.peek_rune() {
                Ok((r, sz)) if is_digit(r) => {
                    // Go adds the rune minus '0', which for a non-ASCII
                    // digit isn't its value.
                    n = n
                        .wrapping_mul(10)
                        .wrapping_add((r as u64).wrapping_sub('0' as u64));
                    digits += 1;
                    if digits > 4 {
                        return Err(self.error("type parameter too large"));
                    }
                    self.lexer.skip(sz)?;
                }
                _ => break,
            }
        }
        if digits == 0 {
            return Err(self.error("expected integer type parameter"));
        }
        Ok(n)
    }

    fn match_type_record(&mut self) -> LexResult<Option<AstType>> {
        if !self.lexer.match_byte(b'{')? {
            return Ok(None);
        }
        let mut fields = Vec::new();
        while let Some(field) = self.match_type_field()? {
            fields.push(field);
            if !self.lexer.match_byte(b',')? {
                break;
            }
        }
        if !self.lexer.match_byte(b'}')? {
            return Err(self.error("mismatched braces while parsing record type"));
        }
        Ok(Some(AstType::Record(fields)))
    }

    fn match_type_field(&mut self) -> LexResult<Option<TypeField>> {
        let Some(name) = self.match_symbol()? else {
            return Ok(None);
        };
        let opt = self.lexer.match_byte(b'?')?;
        if !self.lexer.match_byte(b':')? {
            return Err(self.error(format!("no type name found for field {}", quote(&name))));
        }
        let typ = self.parse_type()?;
        Ok(Some(TypeField { name, typ, opt }))
    }

    fn match_type_array(&mut self) -> LexResult<Option<AstType>> {
        if !self.lexer.match_byte(b'[')? {
            return Ok(None);
        }
        let typ = self
            .match_type()?
            .unwrap_or_else(|| AstType::Primitive("none".into()));
        if !self.lexer.match_byte(b']')? {
            return Err(self.error("mismatched brackets while parsing array type"));
        }
        Ok(Some(AstType::Array(Box::new(typ))))
    }

    fn match_type_set_or_map(&mut self) -> LexResult<Option<AstType>> {
        let lookahead = self.lexer.peek(4)?;
        match &lookahead[..] {
            b"set[" => {
                self.lexer.skip(4)?;
                let inner = self
                    .match_type()?
                    .unwrap_or_else(|| AstType::Primitive("all".into()));
                if !self.lexer.match_byte(b']')? {
                    return Err(self.error("mismatched set-brackets while parsing set type"));
                }
                Ok(Some(AstType::Set(Box::new(inner))))
            }
            b"map{" => {
                self.lexer.skip(4)?;
                let typ = self.parse_type_map()?;
                if !self.lexer.match_byte(b'}')? {
                    return Err(self.error("mismatched set-brackets while parsing map type"));
                }
                Ok(Some(typ))
            }
            _ => Ok(None),
        }
    }

    fn parse_type_map(&mut self) -> LexResult<AstType> {
        let key = self.match_type()?;
        if !self.lexer.match_byte(b':')? {
            return Err(self.error("value type missing while parsing map type"));
        }
        let val = self.parse_type()?;
        let key = key.unwrap_or(AstType::Nil);
        Ok(AstType::Map(Box::new(key), Box::new(val)))
    }

    fn match_type_parens(&mut self) -> LexResult<Option<AstType>> {
        if !self.lexer.match_byte(b'(')? {
            return Ok(None);
        }
        let typ = self.match_type()?;
        if let Ok(true) = self.lexer.match_byte(b'=') {
            return Err(self.error("value embedded type declarations at '=' no longer supported"));
        }
        if !self.lexer.match_byte(b')')? {
            return Err(self.error("mismatched parentheses while parsing parenthesized type"));
        }
        match typ {
            Some(t) => Ok(Some(t)),
            // Go returns a nil type and no error for "()", which its
            // callers take as no match after the parentheses are consumed.
            None => Ok(None),
        }
    }

    /// Go's `matchTypeBody`: a parenthesized type after a keyword.
    fn match_type_body(&mut self, which: &str) -> LexResult<AstType> {
        match self.lexer.match_byte(b'(') {
            Ok(true) => {}
            Ok(false) | Err(LexError::Eof) => {
                return Err(self.error(format!("no opening parenthesis in {which} type")))
            }
            Err(err) => return Err(err),
        }
        let typ = self.match_type()?;
        if !self.lexer.match_byte(b')')? {
            return Err(self.error(format!("mismatched parentheses while parsing {which} type")));
        }
        Ok(typ.unwrap_or(AstType::Nil))
    }

    fn match_type_union(&mut self, first: Option<AstType>) -> LexResult<AstType> {
        let mut types: Vec<AstType> = first.into_iter().collect();
        while let Some(typ) = self.match_type_component()? {
            types.push(typ);
            match no_eof(self.lexer.match_byte(b'|')) {
                Ok(true) => {}
                Ok(false) => break,
                Err(err) => return Err(err),
            }
        }
        if types.len() < 2 {
            if let Ok(true) = self.lexer.match_byte(b',') {
                return msg("union components are separated by pipe symbol (|) not comma");
            }
            return msg("union type must include two or more types");
        }
        Ok(AstType::Union(types))
    }

    fn match_type_enum_body(&mut self) -> LexResult<AstType> {
        if !matches!(self.lexer.match_byte(b'('), Ok(true)) {
            return msg("no opening parenthesis in enum type");
        }
        let symbols = self.match_enum_symbols()?;
        if !self.lexer.match_byte(b')')? {
            return Err(self.error("mismatched parentheses while parsing enum type"));
        }
        Ok(AstType::Enum(symbols))
    }

    fn match_enum_symbols(&mut self) -> LexResult<Vec<String>> {
        let mut symbols = Vec::new();
        loop {
            let Some(name) = self.match_symbol()? else {
                // As in Go, a missing symbol (e.g., after a comma) empties
                // the list.
                return Ok(Vec::new());
            };
            symbols.push(name);
            if !self.lexer.match_byte(b',')? {
                break;
            }
        }
        Ok(symbols)
    }

    /// Go's `matchTypeTableRefBody`: `(<uuid>,<key type>)` after `ref`, or
    /// `None` if what follows `ref` doesn't start with a table ID.
    fn match_type_table_ref_body(&mut self) -> LexResult<Option<AstType>> {
        self.lexer.skip_space()?;
        const UUID_LEN: usize = 36;
        let s = match self.lexer.check(1 + UUID_LEN) {
            Ok(()) => self.lexer.cursor()[..1 + UUID_LEN].to_vec(),
            Err(_) => return Ok(None),
        };
        if s[0] != b'(' || literal::parse_uuid(&s[1..]).is_none() {
            return Ok(None);
        }
        self.lexer.skip(1 + UUID_LEN)?;
        if !self.lexer.match_byte(b',')? {
            return Err(self.error("no comma after table ID in ref type"));
        }
        let Some(typ) = self.match_type()? else {
            return Err(self.error("no key type in ref type"));
        };
        if !self.lexer.match_byte(b')')? {
            return Err(self.error("mismatched parentheses while parsing ref type"));
        }
        let table = String::from_utf8(s[1..].to_vec()).unwrap();
        Ok(Some(AstType::TableRef(table, Box::new(typ))))
    }

    // Values.

    /// Go's `ParseValue`: the next value in the input, with any type
    /// declarations before it, or `None` at the end of the input.
    pub(crate) fn parse_value(&mut self) -> LexResult<Option<AstValue>> {
        let v = self.match_outer_value()?;
        if v.is_none() {
            self.lexer_error()?;
        }
        Ok(v)
    }

    fn lexer_error(&mut self) -> LexResult<()> {
        match self.lexer.check(1) {
            Err(LexError::Eof) | Ok(()) => {}
            Err(err) => return Err(LexError::Msg(format!("line {}: {err}", self.lexer.line))),
        }
        if !self.lexer.cursor().is_empty() {
            return Err(LexError::Msg(format!(
                "line {}: syntax error",
                self.lexer.line
            )));
        }
        Ok(())
    }

    fn match_outer_value(&mut self) -> LexResult<Option<AstValue>> {
        let mut decls = Vec::new();
        loop {
            match self.match_value_or_decl()? {
                Some(ValueOrDecl::Decl(d)) => decls.push(d),
                Some(ValueOrDecl::Value(v)) => {
                    if decls.is_empty() {
                        return Ok(Some(v));
                    }
                    return Ok(Some(AstValue::Decls(decls, Box::new(v))));
                }
                None => return Ok(None),
            }
        }
    }

    fn match_value(&mut self) -> LexResult<Option<AstValue>> {
        match no_eof(self.match_value_or_decl())? {
            Some(ValueOrDecl::Decl(_)) => msg("invalid type declaration inside value"),
            Some(ValueOrDecl::Value(v)) => Ok(Some(v)),
            None => Ok(None),
        }
    }

    fn match_value_or_decl(&mut self) -> LexResult<Option<ValueOrDecl>> {
        self.nested(|p| p.match_value_or_decl_inner())
    }

    fn match_value_or_decl_inner(&mut self) -> LexResult<Option<ValueOrDecl>> {
        macro_rules! try_match {
            ($m:expr) => {
                if let Some(v) = $m? {
                    return self.decorate(v).map(|v| Some(ValueOrDecl::Value(v)));
                }
            };
        }
        try_match!(self.match_record());
        try_match!(self.match_array());
        try_match!(self.match_set_or_map());
        try_match!(self.match_type_value());
        try_match!(self.match_primitive());
        let name = no_eof(self.match_identifier())?;
        let line = self.lexer.line;
        if let Some(decl) = self.match_type_decl(&name)? {
            return Ok(Some(ValueOrDecl::Decl(decl)));
        }
        if let Some(decl) = self.match_scope_decl(&name)? {
            return Ok(Some(ValueOrDecl::Decl(decl)));
        }
        try_match!(self.match_super(&name));
        try_match!(self.match_some(&name));
        try_match!(self.match_error(&name));
        if !name.is_empty() {
            return msg(format!("line {line}: syntax error at {}", quote(&name)));
        }
        Ok(None)
    }

    fn decorate(&mut self, mut val: AstValue) -> LexResult<AstValue> {
        loop {
            match self.match_decorator(val)? {
                (v, true) => val = v,
                (v, false) => return Ok(v),
            }
        }
    }

    fn match_decorator(&mut self, val: AstValue) -> LexResult<(AstValue, bool)> {
        // A decorator can't start with ":::", which follows a map key
        // before an IPv6 address or net starting with "::".
        let lookahead = self.lexer.peek(3)?;
        if lookahead.is_empty() || &lookahead[..2] != b"::" || &lookahead[..] == b":::" {
            return Ok((val, false));
        }
        self.lexer.skip(2)?;
        if self.lexer.match_byte(b'=')? {
            return msg("embedded type syntax ::=<type> no longer supported");
        }
        // A decorator without a type, or with one cut off at EOF, is an
        // error.  (Go drops it or panics; see port/DIVERGENCES.md.)
        let typ = match self.match_type_component() {
            Ok(Some(typ)) => typ,
            Ok(None) => {
                return msg(format!("line {}: syntax error", self.lexer.line));
            }
            Err(LexError::Eof) => return Err(self.error("incomplete type decorator at EOF")),
            Err(err) => return Err(err),
        };
        Ok((AstValue::Decorated(Box::new(val), typ), true))
    }

    fn match_primitive(&mut self) -> LexResult<Option<AstValue>> {
        if let Some(v) = no_eof(self.match_string_primitive())? {
            return Ok(Some(v));
        }
        if let Err(err) = self.lexer.skip_space() {
            return no_eof(Err(err));
        }
        let s = no_eof(self.lexer.peek_primitive())?;
        if s.is_empty() {
            return Ok(None);
        }
        let Some(typ) = literal::classify(&s)? else {
            return Ok(None);
        };
        self.lexer.skip(s.len())?;
        Ok(Some(AstValue::Primitive(typ, s)))
    }

    fn match_string_primitive(&mut self) -> LexResult<Option<AstValue>> {
        Ok(no_eof(self.match_string())?.map(|s| AstValue::Primitive("string", s)))
    }

    fn match_string(&mut self) -> LexResult<Option<String>> {
        if !no_eof(self.lexer.match_byte(b'"'))? {
            return Ok(None);
        }
        let s = match self.lexer.scan_string() {
            Ok(s) => s,
            Err(err) => return Err(self.error(format!("string literal: {err}"))),
        };
        if !self.lexer.match_byte(b'"')? {
            return Err(self.error("mismatched string quotes"));
        }
        Ok(Some(s))
    }

    fn match_record(&mut self) -> LexResult<Option<AstValue>> {
        if !no_eof(self.lexer.match_byte(b'{'))? {
            return Ok(None);
        }
        let fields = self.match_fields()?;
        if !self.lexer.match_byte(b'}')? {
            return Err(self.error("mismatched braces while parsing record type"));
        }
        Ok(Some(AstValue::Record(fields)))
    }

    fn match_fields(&mut self) -> LexResult<Vec<Field>> {
        let mut fields: Vec<Field> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while let Some(field) = self.match_field()? {
            // As in Go, a field whose name repeats an earlier field's is
            // dropped.
            if seen.insert(field.name.clone()) {
                fields.push(field);
            }
            if !self.lexer.match_byte(b',')? {
                break;
            }
        }
        Ok(fields)
    }

    fn match_field(&mut self) -> LexResult<Option<Field>> {
        let Some(name) = self.match_symbol()? else {
            return Ok(None);
        };
        let opt = self.lexer.match_byte(b'?')?;
        if !self.lexer.match_byte(b':')? {
            return Err(self.error(format!("no type name found for field {}", quote(&name))));
        }
        let value = match self.match_value()? {
            Some(v) => v,
            None => {
                self.lexer_error()?;
                AstValue::Nil
            }
        };
        Ok(Some(Field { name, value, opt }))
    }

    fn match_symbol(&mut self) -> LexResult<Option<String>> {
        if let Some(s) = no_eof(self.match_string())? {
            return Ok(Some(s));
        }
        let s = self.match_identifier()?;
        Ok(if s.is_empty() { None } else { Some(s) })
    }

    fn match_array(&mut self) -> LexResult<Option<AstValue>> {
        if !no_eof(self.lexer.match_byte(b'['))? {
            return Ok(None);
        }
        let vals = self.match_value_list()?;
        if !self.lexer.match_byte(b']')? {
            return Err(self.error("mismatched brackets while parsing array type"));
        }
        Ok(Some(AstValue::Array(vals)))
    }

    fn match_value_list(&mut self) -> LexResult<Vec<AstValue>> {
        let mut vals = Vec::new();
        while let Some(v) = self.match_value()? {
            vals.push(v);
            if !self.lexer.match_byte(b',')? {
                break;
            }
        }
        Ok(vals)
    }

    fn match_set_or_map(&mut self) -> LexResult<Option<AstValue>> {
        let lookahead = self.lexer.peek(4)?;
        match &lookahead[..] {
            b"set[" => {
                self.lexer.skip(4)?;
                let vals = self.match_value_list()?;
                if !self.lexer.match_byte(b']')? {
                    return Err(self.error("mismatched set value brackets"));
                }
                Ok(Some(AstValue::Set(vals)))
            }
            b"map{" => {
                self.lexer.skip(4)?;
                let entries = self.match_map_entries()?;
                if !self.lexer.match_byte(b'}')? {
                    return Err(self.error("mismatched map value brackets"));
                }
                Ok(Some(AstValue::Map(entries)))
            }
            _ => Ok(None),
        }
    }

    fn match_map_entries(&mut self) -> LexResult<Vec<(AstValue, AstValue)>> {
        let mut entries = Vec::new();
        while let Some(entry) = self.parse_entry()? {
            entries.push(entry);
            if !self.lexer.match_byte(b',')? {
                break;
            }
        }
        Ok(entries)
    }

    fn parse_entry(&mut self) -> LexResult<Option<(AstValue, AstValue)>> {
        let Some(key) = self.match_value()? else {
            return Ok(None);
        };
        if !self.lexer.match_byte(b':')? {
            return Err(self.error("no colon found after map key while parsing map entry"));
        }
        // As in Go, a map value is parsed as an outer value, so it may be
        // preceded by type declarations.
        let val = self.parse_value()?.unwrap_or(AstValue::Nil);
        Ok(Some((key, val)))
    }

    fn match_error(&mut self, name: &str) -> LexResult<Option<AstValue>> {
        if name != "error" {
            return Ok(None);
        }
        self.match_paren_value(|v| AstValue::Error(Box::new(v)))
    }

    fn match_some(&mut self, name: &str) -> LexResult<Option<AstValue>> {
        if name != "some" {
            return Ok(None);
        }
        self.match_paren_value(|v| AstValue::Some(Box::new(v)))
    }

    /// Matches `(value)` after `error` or `some`.  Go returns no match
    /// (and no error) where it finds neither, which drops what it read.
    fn match_paren_value(
        &mut self,
        make: impl FnOnce(AstValue) -> AstValue,
    ) -> LexResult<Option<AstValue>> {
        if !no_eof(self.lexer.match_byte(b'('))? {
            return Ok(None);
        }
        let val = no_eof(self.match_value())?;
        if !no_eof(self.lexer.match_byte(b')'))? {
            return Ok(None);
        }
        Ok(Some(make(val.unwrap_or(AstValue::Nil))))
    }

    fn match_type_decl(&mut self, keyword: &str) -> LexResult<Option<Decl>> {
        if keyword != "type" {
            return Ok(None);
        }
        let incomplete = || LexError::Msg("incomplete type definition at EOF".into());
        let name = match self.match_declared_name() {
            Ok(Some(name)) => name,
            Ok(None) => return Ok(None),
            Err(LexError::Eof) => return Err(incomplete()),
            Err(err) => return Err(err),
        };
        match self.lexer.match_byte(b'=') {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(LexError::Eof) => return Err(incomplete()),
            Err(err) => return Err(err),
        }
        let typ = match self.match_type() {
            Ok(t) => t.unwrap_or(AstType::Nil),
            Err(LexError::Eof) => return Err(incomplete()),
            Err(err) => return Err(err),
        };
        Ok(Some(Decl::Type(name, typ)))
    }

    fn match_declared_name(&mut self) -> LexResult<Option<TypeName>> {
        if let Some(s) = no_eof(self.match_string())? {
            return self.match_type_ref(s, true).map(Some);
        }
        self.lexer.skip_space()?;
        let (r, _) = self.lexer.peek_rune()?;
        if !id_char(r) {
            return Ok(None);
        }
        let s = self.lexer.scan_type_name()?;
        if !s.split_once('.').map_or(is_identifier(&s), |(p, n)| {
            is_identifier(p) && (n.is_empty() || is_identifier(n))
        }) {
            return msg("malformed identifier");
        }
        self.match_type_ref(s, false).map(Some)
    }

    fn match_scope_decl(&mut self, keyword: &str) -> LexResult<Option<Decl>> {
        if keyword != "scope" {
            return Ok(None);
        }
        let mut decl = || {
            let prefix = self.match_identifier()?;
            if prefix.is_empty() || !self.lexer.match_byte(b'=')? {
                return Ok(None);
            }
            Ok(self.match_string()?.map(|s| Decl::Scope(prefix, s)))
        };
        match decl() {
            Ok(Some(d)) => Ok(Some(d)),
            Ok(None) => Err(self.error("scope declaration must be scope prefix=\"scope\"")),
            Err(LexError::Eof) => msg("incomplete scope declaration at EOF"),
            Err(e) => Err(e),
        }
    }

    fn match_super(&mut self, name: &str) -> LexResult<Option<AstValue>> {
        if name != "super" {
            return Ok(None);
        }
        if !no_eof(self.lexer.match_byte(b'('))? {
            return Ok(None);
        }
        let val = no_eof(self.match_value())?;
        if !no_eof(self.lexer.match_byte(b','))? {
            return Ok(None);
        }
        let mut tv = no_eof(self.match_type_value())?;
        if !no_eof(self.lexer.match_byte(b')'))? {
            return Ok(None);
        }
        let typ = match &mut tv {
            Some(AstValue::TypeValue(t)) => std::mem::replace(t, AstType::Nil),
            _ => AstType::Nil,
        };
        let val = val.unwrap_or(AstValue::Nil);
        Ok(Some(AstValue::Super(Box::new(val), typ)))
    }

    fn match_type_value(&mut self) -> LexResult<Option<AstValue>> {
        if !no_eof(self.lexer.match_byte(b'<'))? {
            return Ok(None);
        }
        let typ = self.parse_type()?;
        if !self.lexer.match_byte(b'>')? {
            return Err(self.error("mismatched parentheses while parsing type value"));
        }
        Ok(Some(AstValue::TypeValue(typ)))
    }
}

/// Go's `PrecisionTypeName`.
pub(crate) fn precision_type_name(name: &str, p: u64) -> String {
    if p == 9 {
        return name.to_string();
    }
    format!("{name}({p})")
}

/// Go's `%q` of a string.
pub(crate) fn quote(s: &str) -> String {
    literal::go_quote(s)
}
