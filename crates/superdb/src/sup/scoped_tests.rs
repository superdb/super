//! Tests of types in scopes in SUP.

use super::*;
use crate::types::{Field, NamedType};
use crate::typevalue::{TV_ERROR, TV_REF};
use std::sync::Arc;

const SCOPE: &str = "scope b=\"acme.com/billing\"\n";

fn read(sctx: &Context, text: &str) -> Result<Vec<Value>> {
    Reader::new(sctx, text.as_bytes()).collect()
}

fn write(vals: &[Value]) -> String {
    let mut f = Formatter::new();
    vals.iter().map(|v| f.format(v) + "\n").collect()
}

fn named(v: &Value) -> &Arc<NamedType> {
    match v {
        Value::Named(n, _) => n,
        Value::Type(Type::Named(n)) => n,
        v => panic!("{v:?}"),
    }
}

fn hash(v: &Value) -> String {
    crate::identity::hex(named(v).identity().unwrap())[..6].to_string()
}

/// Reads and writes `text`, checks that what's written has the same values
/// and labels, and returns it.
fn round_trip(text: &str) -> String {
    let sctx = Context::new();
    let vals = read(&sctx, text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let out = write(&vals);
    same(&sctx, &vals, &out);
    out
}

fn same(sctx: &Context, vals: &[Value], out: &str) {
    let other = Context::new();
    let got = read(&other, out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert_eq!(got, vals, "{out}");
    let labels = |sctx: &Context, vals: &[Value]| {
        let mut all = Vec::new();
        for v in vals {
            for t in [
                v.typ(sctx),
                if let Value::Type(t) = v {
                    t.clone()
                } else {
                    Type::NULL
                },
            ] {
                let mut seen = Default::default();
                let mut todo = Vec::new();
                crate::identity::named_refs(&t, &mut seen, &mut todo);
                while let Some(n) = todo.pop() {
                    crate::identity::named_refs(n.inner(), &mut seen, &mut todo);
                    all.push((n.to_string(), n.labels()));
                }
            }
        }
        all.sort();
        all
    };
    assert_eq!(labels(&other, &got), labels(sctx, vals), "{out}");
}

fn error(text: &str) -> String {
    let e = read(&Context::new(), &format!("{SCOPE}{text}"));
    e.expect_err(text).to_string()
}

#[test]
fn versions() {
    let sctx = Context::new();
    let text = format!(
        "{SCOPE}type b.User@1={{id:int64}}\n{{id:1}}::b.User@1\n\
         type b.User@2={{id:int64,email:string}}\n\
         {{id:1,email:\"a\"}}::b.User@2\n{{id:2}}::b.User@1\n<[b.User@2]>\n"
    );
    let vals = read(&sctx, &text).unwrap();
    assert_ne!(named(&vals[0]), named(&vals[1]));
    assert_eq!(named(&vals[0]), named(&vals[2]));
    assert_eq!(named(&vals[1]).labels(), [2]);
    let out = write(&vals);
    let want = text
        .replace("scope b=", "scope billing=")
        .replace("b.User", "billing.User")
        .replacen("{id:1}::billing.User@1", "{id:1}::billing.User", 1);
    assert_eq!(out, want);
    same(&sctx, &vals, &out);
    // Without declarations, types are written for people.
    assert_eq!(
        format_value(&vals[0]),
        format!("{{id:1}}::acme.com/billing.User@h{}", hash(&vals[0]))
    );
}

/// The example in the spec: two versions that both claim a label.
#[test]
fn label_on_two_versions() {
    let sctx = Context::new();
    let mut vals = Vec::new();
    for text in [
        "{id:int64}\n{id:1}::b.User",
        "{id:string}\n{id:\"a\"}::b.User@1",
    ] {
        vals.extend(read(&sctx, &format!("{SCOPE}type b.User@1={text}")).unwrap());
    }
    vals.push(vals[0].clone());
    let (one, two) = (hash(&vals[0]), hash(&vals[1]));
    let out = write(&vals);
    assert_eq!(
        out,
        format!(
            "scope billing=\"acme.com/billing\"\n\
             type billing.User@1={{id:int64}}\n{{id:1}}::billing.User\n\
             type billing.User@1={{id:string}}\n{{id:\"a\"}}::billing.User@h{two}\n\
             {{id:1}}::billing.User@h{one}\n"
        )
    );
    same(&sctx, &vals, &out);
    // A reference to the label works until it's ambiguous.
    let decl = "type b.User@1={id:int64}\n{id:1}::b.User@1\ntype b.User@1={id:string}\n";
    assert_eq!(
        error(&format!("{decl}{{id:1}}::b.User@1")),
        format!("type acme.com/billing.User@1 is ambiguous: it is User@h{one} and User@h{two}")
    );
    assert_eq!(
        error(&format!("{decl}{{id:1}}::b.User")),
        format!("type acme.com/billing.User is ambiguous: it is User@h{one} and User@h{two}")
    );
    let text = format!("{SCOPE}{decl}{{id:2}}::b.User@h{one}");
    assert_eq!(read(&Context::new(), &text).unwrap().len(), 2);
    // Both of one block.
    let block = "type b.User@1={id:int64}\ntype b.User@1={id:string}\n<{a:b.User@1}>";
    assert!(error(block).contains("is ambiguous"), "{}", error(block));
    let block = "type b.User@1={id:int64}\ntype b.User@1={id:string}\ntype b.R=[b.User@1]\n1";
    assert!(error(block).contains("is ambiguous"), "{}", error(block));
    let block = "type b.User@1={id:int64}\ntype b.User@2={id:string}\ntype b.R=[b.User]\n1";
    assert!(error(block).contains("is ambiguous"), "{}", error(block));
}

#[test]
fn round_trips() {
    for (text, want) in [
        // A version with two labels.
        (
            "type b.T@2=int64\ntype b.T@1=int64\n1::b.T\n2::b.T@2\n3::b.T@1",
            "type billing.T@1=int64\ntype billing.T@2=int64\n1::billing.T\n2::billing.T\n3::billing.T\n",
        ),
        // Unlabeled versions.
        (
            "type b.T=int64\n1::b.T\ntype b.T@7=string\n\"a\"::b.T@7",
            "type billing.T=int64\n1::billing.T\ntype billing.T@7=string\n\"a\"::billing.T@7\n",
        ),
        // Recursive types, some of a family.
        (
            "type b.L@1={next:b.L@1|null}\ntype b.L@2={next:b.L@2|null,v:int64}\n<[b.L@1|b.L@2]>",
            "type billing.L@2={next:billing.L@2|null,v:int64}\n\
             type billing.L@1={next:billing.L@1|null}\n<[billing.L@2|billing.L@1]>\n",
        ),
        (
            "type b.A={b?:b.B}\ntype b.B={a?:b.A,g:g}\ntype g=[b.A]\n<b.A>",
            "type g=[billing.A]\ntype billing.B={a?:billing.A,g:g}\n\
             type billing.A={b?:billing.B}\n<billing.A>\n",
        ),
        (
            "type b.\"my type\"@3=int64\n1::b.\"my type\"@3",
            "type billing.\"my type\"@3=int64\n1::billing.\"my type\"\n",
        ),
    ] {
        let got = round_trip(&format!("{SCOPE}{text}"));
        assert_eq!(got, format!("scope billing=\"acme.com/billing\"\n{want}"));
    }
    // Two recursive types of a block with one label.
    let sctx = Context::new();
    let mut types = Vec::new();
    for v in ["int64", "string"] {
        let text = format!("{SCOPE}type b.L@1={{next:b.L@1|null,v:{v}}}\n<b.L@1>");
        types.extend(read(&sctx, &text).unwrap());
    }
    let both: Vec<Type> = types
        .iter()
        .map(|v| Type::Named(named(v).clone()))
        .collect();
    let vals = [Value::Type(sctx.must_lookup_type_union(&both))];
    let out = write(&vals);
    assert_eq!(out.matches("@h").count(), 8, "{out}");
    assert_eq!(out.matches("@1=").count(), 2, "{out}");
    same(&sctx, &vals, &out);
}

#[test]
fn prefixes() {
    for (scope, want) in [
        ("acme.com/billing", "billing"),
        ("acme.com", "acme"),
        ("acme.com/a/map", "_map"),
        ("acme.com/int64", "_int64"),
        ("acme.com/2024", "_2024"),
        ("acme.com/a-b.c~d", "a_b_c_d"),
        ("urn:uuid:6ba7b810-9dad-11d1-80b4-00c04fd430c8", "scope"),
    ] {
        let out = round_trip(&format!("scope p=\"{scope}\"\ntype p.T=int64\n1::p.T"));
        assert_eq!(
            out,
            format!("scope {want}=\"{scope}\"\ntype {want}.T=int64\n1::{want}.T\n")
        );
    }
    let out = round_trip(
        "scope p=\"a.com/x\"\nscope q=\"b.com/x\"\nscope r=\"c.com/x\"\nscope r2=\"c.com/x\"\n\
         type p.T=int64\ntype q.T=p.T\ntype r.T=q.T\n1::r2.T",
    );
    assert_eq!(
        out,
        "scope x=\"a.com/x\"\nscope x2=\"b.com/x\"\nscope x3=\"c.com/x\"\n\
         type x.T=int64\ntype x2.T=x.T\ntype x3.T=x2.T\n1::x3.T\n"
    );
}

/// Labels found after a type was declared are declared before the next
/// value whose type has them, however deep.
#[test]
fn late_labels() {
    let sctx = Context::new();
    let mut f = Formatter::new();
    let v = read(
        &sctx,
        &format!("{SCOPE}type b.T=int64\ntype b.R={{t:b.T}}\n{{t:1}}::b.R"),
    );
    let v = v.unwrap().remove(0);
    let mut out = f.format(&v) + "\n";
    let t = read(&sctx, &format!("{SCOPE}type b.T@4=int64\n1::b.T")).unwrap();
    out += &(f.format(&v) + "\n");
    assert_eq!(
        out,
        "scope billing=\"acme.com/billing\"\ntype billing.T=int64\ntype billing.R={t:billing.T}\n\
         {t:1}::billing.R\ntype billing.T@4=int64\n{t:1}::billing.R\n"
    );
    same(&sctx, &[v.clone(), v.clone()], &out);
    out += &(f.format(&t[0]) + "\n");
    assert!(out.ends_with("billing.R\n1::billing.T\n"), "{out}");
}

/// Types only in type values are declared wherever the type values are.
#[test]
fn types_in_type_values() {
    let types = "type b.T=int64\ntype b.U=string\ntype g={t:type}\n";
    let out = round_trip(&format!(
        "{SCOPE}{types}{{a?:some(<b.T>)}}\nmap{{<int64>:<b.U>}}\n{{t:<b.T>}}::g\n{{t:<b.U>}}::g"
    ));
    assert_eq!(out.matches("type ").count(), 3, "{out}");
    let out = round_trip(&format!(
        "{SCOPE}{types}{{t:<int64>}}::g\n{{t:<b.T>}}::g\nmap{{<int8>:1::b.T}}"
    ));
    assert_eq!(out.matches("type ").count(), 2, "{out}");
}

#[test]
fn errors() {
    for (text, want) in [
        ("1::x.T@1", "no such scope prefix: \"x\""),
        ("type x.T=int64 1", "no such scope prefix: \"x\""),
        ("1::b.T", "no such type: acme.com/billing.T"),
        (
            "type b.T@1=int64 1::b.T@2",
            "no such type: acme.com/billing.T@2",
        ),
        (
            "type b.T@1=int64 1::b.T@hffffff",
            "no such type: acme.com/billing.T@hffffff",
        ),
        (
            "type T=int64 1::T@1",
            "type \"T\" has a version but no scope",
        ),
        (
            "scope b=\"acme.com/x\" 1",
            "scope prefix b is already declared as \"acme.com/billing\"",
        ),
        ("scope c=\"\" 1", "scope \"\": empty"),
        (
            "scope c=\"Acme.com\" 1",
            "scope \"Acme.com\": must be written \"acme.com\"",
        ),
        (
            "type b.T=int64 1::b.T type b.T=string 1",
            "type acme.com/billing.T redefined (label its versions, as in T@2)",
        ),
        (
            "type b.T=int64 type b.T=string 1",
            "type acme.com/billing.T redefined (label its versions, as in T@2)",
        ),
        (
            "type b.int64=int64 1",
            "named type collides with primitive type: int64",
        ),
        ("type b.T={a:b.U} 1", "no such type: acme.com/billing.U"),
    ] {
        assert_eq!(error(text), want, "{text}");
    }
    for v in [
        "",
        "0",
        "01",
        "4294967296",
        "h12345",
        "hABCDEF",
        "x",
        "1x",
        "h1234567890123456789012345678901234",
    ] {
        let e = error(&format!("type b.T@{v}=int64 1"));
        assert!(e.contains("bad version"), "{v}: {e}");
    }
    let e = error("type b.T@habcdef=int64 1");
    assert!(
        e.starts_with("the definition of type acme.com/billing.T has hash "),
        "{e}"
    );
    for text in [
        "scope c",
        "scope c=1",
        "scope =\"a.com\"",
        "type b. T=int64 1",
        "1::b .T",
    ] {
        error(text);
    }
}

/// A global name declared with one in a scope still has one type.
#[test]
fn globals_in_blocks() {
    let sctx = Context::new();
    let text = format!("{SCOPE}type g=int64\ntype b.T=[g]\n1::g\ntype g=string\ntype b.U=g\n1");
    let e = read(&sctx, &text).unwrap_err().to_string();
    assert!(e.contains("\"g\" redefined"), "{e}");
    assert!(error("type g=int64 type g=string type b.T=g 1").contains("\"g\" redefined"));
}

/// Whether an optional field's type is wrapped in an option doesn't depend on
/// the order of the declarations.
#[test]
fn optional_fields() {
    let types = |decls: &[&str]| {
        let text = format!("{SCOPE}{}\n<b.S>", decls.join("\n"));
        round_trip(&text);
        let v = read(&Context::new(), &text).unwrap().remove(0);
        hash(&v)
    };
    let table = "00000000-0000-0000-0000-000000000001";
    let to_ref = format!("type b.T=ref({table},b.U)");
    // The declarations, and S without and with its optional field.
    for (decls, optional, explicit) in [
        (vec!["type b.T=option(int64)"], "a?:b.T", "a:b.T"),
        (vec!["type b.T=int64"], "a?:b.T", "a:option(b.T)"),
        (vec!["type b.T=int64"], "a?:option(b.T)", "a:option(b.T)"),
        (
            vec!["type b.T=b.U", "type b.U=option(b.S)"],
            "a?:b.T",
            "a:b.T",
        ),
        (vec!["type b.T=[b.S]"], "a?:b.T", "a:option(b.T)"),
        (vec!["type T=option(int64)"], "a?:T", "a:T"),
        (vec![&to_ref, "type b.U=option(int64)"], "a?:b.T", "a:b.T"),
    ] {
        let mut hashes = Vec::new();
        for field in [optional, explicit] {
            let s = format!("type b.S={{{field}}}");
            for i in 0..=decls.len() {
                let mut decls = decls.clone();
                decls.insert(i, &s);
                hashes.push(types(&decls));
            }
        }
        hashes.dedup();
        assert_eq!(hashes.len(), 1, "{decls:?} {optional}");
    }
    // A field declared as an option of a type being defined.
    let out = round_trip(&format!(
        "{SCOPE}type b.L={{v:int64,next?:option(b.L)}}\n{{v:1}}::b.L"
    ));
    assert!(out.contains("L={v:int64,next?:billing.L}"), "{out}");
    let sctx = Context::new();
    let text = format!("{SCOPE}type L={{v:int64,next?:option(L)}}\ntype b.A=L\n{{v:1}}::L");
    assert_eq!(read(&sctx, &text).unwrap().len(), 1);
}

#[test]
fn options_of_options() {
    let table = "00000000-0000-0000-0000-000000000001";
    for (decls, want) in [
        (["b.S=option(b.T)", "b.T=option(int64)"], "option"),
        (["b.S={a:option(b.T)}", "b.T=option(b.S)"], "option"),
        (["b.S=option(b.T)", "b.T=option(b.S)"], "option"),
        (["b.S={a?:option(b.T)}", "b.T=option(int64)"], "option"),
        (["b.S=option(T)", "T=option(int64)"], "option"),
        (["b.S=option(b.T)", "b.T=none"], "none"),
        (["b.S={a?:b.T}", "b.T=none"], "none"),
        (["b.S={a?:b.T}", "b.T=missing"], "missing"),
        (
            [
                "b.S=option(b.T)",
                &format!("b.T=ref({table},option(int64))"),
            ],
            "option",
        ),
    ] {
        for (a, b) in [(0, 1), (1, 0)] {
            let e = error(&format!("type {}\ntype {}\n<b.S>", decls[a], decls[b]));
            assert!(
                e.starts_with("option some type cannot be") && e.contains(want),
                "{e}: {decls:?}"
            );
        }
    }
}

/// A type in a scope that is only names and refs that lead back to it is an
/// error, not a loop.
#[test]
fn refs_to_themselves() {
    let table = "00000000-0000-0000-0000-000000000001";
    for decls in [
        format!("type b.S=ref({table},b.S)"),
        format!("type b.S=ref({table},b.T)\ntype b.T=b.S"),
        format!("type b.S=ref({table},T)\ntype T=b.S"),
        format!("type T={{a?:b.S}}\ntype b.S=ref({table},b.S)"),
    ] {
        let e = error(&format!("{decls}\n<b.S>"));
        assert!(e.contains("is bound to itself"), "{e}: {decls}");
    }
    // The same in a type value, made from that of an error of itself.
    let text = format!("{SCOPE}type b.S=error(b.S)\n<option(b.S)>");
    let vals = read(&Context::new(), &text).unwrap();
    let Value::Type(t) = &vals[0] else { panic!() };
    let mut tv = crate::encode_type_value(t).unwrap();
    let at = tv.iter().rposition(|&b| b == TV_ERROR).unwrap();
    tv.splice(at..=at, [TV_REF].into_iter().chain([1; 16]));
    let e = crate::decode_type_value(&Context::new(), &tv).unwrap_err();
    assert!(e.to_string().contains("is bound to itself"), "{e}");
}

/// What's written of random types with random labels reads back.
#[test]
fn random_round_trips() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut rand = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) % n
    };
    for _ in 0..3000 {
        let sctx = Context::new();
        let mut f = Formatter::new();
        let mut out = String::new();
        let mut vals = Vec::new();
        for _ in 0..1 + rand(4) {
            // Declares a few types of few names that refer to each other.
            let mut text = String::from("scope p=\"a.com/x\"\nscope q=\"b.com/x\"\n");
            let names: Vec<String> = (1..=1 + rand(4))
                .map(|i| format!("{}.T{}@{i}", ["p", "q"][rand(2) as usize], rand(2)))
                .collect();
            for n in &names {
                text += &format!("type {n}={{");
                for (k, f) in ["a", "b"].iter().enumerate() {
                    let r = &names[rand(names.len() as u64) as usize];
                    let t = match rand(6) {
                        0 => format!("[{r}]"),
                        1 => format!("{r}|null"),
                        2 => format!("map{{string:{r}}}"),
                        3 => "int64".into(),
                        _ => "string".into(),
                    };
                    text += &format!("{}{f}:{t}", if k > 0 { "," } else { "" });
                }
                text += "}\n";
            }
            text += &format!(
                "[{}]",
                names
                    .iter()
                    .map(|n| format!("<{n}>"))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let v = read(&sctx, &text)
                .unwrap_or_else(|e| panic!("{e}: {text}"))
                .remove(0);
            let Value::Array(_, types) = &v else { panic!() };
            for v in types.clone() {
                if rand(2) == 0 {
                    sctx.add_labels(named(&v), &[1 + rand(3) as u32]);
                }
                if rand(2) == 0 {
                    out += &(f.format(&v) + "\n");
                    vals.push(v);
                }
            }
        }
        // Labels learned since.
        for v in &vals {
            out += &(f.format(v) + "\n");
        }
        let all = [&vals[..], &vals[..]].concat();
        same(&sctx, &all, &out);
    }
}

#[test]
fn deep_and_wide() {
    let sctx = Context::new();
    let mut t = Type::INT64;
    for i in 0..3000 {
        let rec = sctx.must_lookup_type_record(vec![Field::new("a", t)]);
        t = sctx
            .lookup_type_scoped("acme.com", &format!("T{i}"), &rec)
            .unwrap();
    }
    let vals = [Value::Type(t)];
    let out = write(&vals);
    assert_eq!(read(&Context::new(), &out).unwrap(), vals);
}
