//! The robot scan (`from` with a computed source), HTTP inputs, and
//! `from` with HTTP options, Rust's `super` against Go's.
//!
//! A test server on 127.0.0.1 serves files (plain, gzipped as a
//! Content-Encoding, gzipped as a file), echoes each request (its method,
//! the headers that matter, and its body), answers with any status, and
//! redirects as each case asks.  Every case runs both binaries in copies
//! of the same directory and compares their standard output, standard
//! error and exit status, with the server's port replaced by PORT.
//!
//! The Go binary is `$SUPER`.  Without it the tests pass without checking
//! anything.  With `ROBOT_HTTP_SHOW` set, each case's Go output goes to
//! standard error.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

fn go_super() -> Option<String> {
    std::env::var("SUPER").ok().filter(|s| !s.is_empty())
}

/// The files the server serves under `/f/` and `/gz/` and the cases
/// read from their directories.
fn files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("a.sup", "{s:\"a\",n:1}\n{s:\"b\",n:2}\n"),
        ("b.json", "{\"j\":1}\n{\"j\":[1,2]}\n"),
        ("c.csv", "x;y\n1;2,5\n3;4\n"),
        ("d.txt", "line one\nline two\n"),
        ("e", "{e:1}\n"),
        ("1", "{one:1}\n"),
        ("[1,2]", "{arr:true}\n"),
        ("{x:1}", "{rec:true}\n"),
        ("bad.sup", "{a:\n"),
        ("empty.sup", ""),
    ]
}

/// A test server: the files of [`files`] and the routes of `respond`.
struct Server {
    port: u16,
}

impl Server {
    fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1");
        let port = listener.local_addr().unwrap().port();
        let files: Arc<HashMap<String, Vec<u8>>> = Arc::new(
            files()
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
                .collect(),
        );
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let files = files.clone();
                std::thread::spawn(move || serve(conn, &files, port));
            }
        });
        Server { port }
    }
}

struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> String {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn read_request(r: &mut BufReader<TcpStream>) -> Option<Request> {
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        r.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let mut req = Request {
        method,
        target,
        headers,
        body: Vec::new(),
    };
    if req.header("Transfer-Encoding").contains("chunked") {
        loop {
            let mut size = String::new();
            r.read_line(&mut size).ok()?;
            let n = usize::from_str_radix(size.trim(), 16).ok()?;
            let mut chunk = vec![0; n + 2];
            r.read_exact(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            req.body.extend_from_slice(&chunk[..n]);
        }
    } else if let Ok(n) = req.header("Content-Length").parse::<usize>() {
        req.body = vec![0; n];
        r.read_exact(&mut req.body).ok()?;
    }
    Some(req)
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        406 => "Not Acceptable",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Other",
    }
}

fn serve(conn: TcpStream, files: &HashMap<String, Vec<u8>>, port: u16) {
    let mut r = BufReader::new(conn.try_clone().unwrap());
    let Some(req) = read_request(&mut r) else {
        return;
    };
    let (code, headers, body) = respond(&req, files, port);
    let mut out = format!("HTTP/1.1 {code} {}\r\n", reason(code)).into_bytes();
    for (k, v) in &headers {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    // A route's own Content-Length may promise more than its body.
    if !headers.iter().any(|(k, _)| k == "Content-Length") {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out.extend_from_slice(&body);
    let mut conn = conn;
    let _ = conn.write_all(&out);
}

fn gzip(b: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(b).unwrap();
    e.finish().unwrap()
}

/// The routes:
/// * `/f/NAME`: the file NAME (404 if there's none).
/// * `/gz/NAME`: the file NAME, gzipped, with "Content-Encoding: gzip".
/// * `/gzfile/NAME`: the file NAME gzipped, with no Content-Encoding.
/// * `/echo...`: the request as JSON.
/// * `/status/N`: status N.
/// * `/redir/N?to=URL`: status N with Location URL (any `PORT` in it
///   the server's port).
/// * `/noloc/N`: status N with no Location.
/// * `/loop/K`: a 302 to `/loop/K+1`, forever.
/// * `/gzgz/NAME`: the file NAME gzipped twice, with "Content-Encoding:
///   gzip" (so it's still gzipped once decoded).
/// * `/noae`: 200 for a request without Accept-Encoding, else 406, so
///   that a HEAD's headers show in its result.
/// * `/bad/CASE`: a body that fails to read (see [`bad_body`]).
fn respond(
    req: &Request,
    files: &HashMap<String, Vec<u8>>,
    port: u16,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let path = req.target.split('?').next().unwrap_or("");
    let query = req.target.split_once('?').map_or("", |(_, q)| q);
    let seg: Vec<&str> = path.trim_start_matches('/').splitn(2, '/').collect();
    let arg = seg.get(1).copied().unwrap_or("");
    let file = |name: &str| files.get(&unescape(name)).cloned();
    match seg[0] {
        "f" => match file(arg) {
            Some(b) => (200, vec![], b),
            None => (404, vec![], b"no such file".to_vec()),
        },
        "gz" => match file(arg) {
            Some(b) => (
                200,
                vec![("Content-Encoding".into(), "gzip".into())],
                gzip(&b),
            ),
            None => (404, vec![], vec![]),
        },
        "gzfile" => match file(arg) {
            Some(b) => (200, vec![], gzip(&b)),
            None => (404, vec![], vec![]),
        },
        "echo" => {
            let q = |s: &str| format!("{s:?}");
            let fields = [
                ("method", req.method.clone()),
                ("target", req.target.clone()),
                ("authorization", req.header("Authorization")),
                ("content_type", req.header("Content-Type")),
                ("content_length", req.header("Content-Length")),
                ("transfer_encoding", req.header("Transfer-Encoding")),
                ("accept", req.header("Accept")),
                ("accept_encoding", req.header("Accept-Encoding")),
                (
                    "referer",
                    req.header("Referer").replace(&port.to_string(), "PORT"),
                ),
                ("cookie", req.header("Cookie")),
                ("x_a", req.header("X-A")),
                ("body", String::from_utf8_lossy(&req.body).into_owned()),
            ];
            let json = fields
                .iter()
                .map(|(k, v)| format!("{}:{}", q(k), q(v)))
                .collect::<Vec<_>>()
                .join(",");
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                format!("{{{json}}}\n").into_bytes(),
            )
        }
        "status" => (arg.parse().unwrap_or(500), vec![], b"{status:1}\n".to_vec()),
        "redir" => {
            let to = query.strip_prefix("to=").unwrap_or("");
            let to = unescape(to).replace("PORT", &port.to_string());
            (
                arg.parse().unwrap_or(302),
                vec![("Location".into(), to)],
                vec![],
            )
        }
        "gzgz" => match file(arg) {
            Some(b) => (
                200,
                vec![("Content-Encoding".into(), "gzip".into())],
                gzip(&gzip(&b)),
            ),
            None => (404, vec![], vec![]),
        },
        "noae" => {
            let code = if req.header("Accept-Encoding").is_empty() {
                200
            } else {
                406
            };
            (code, vec![], b"{noae:1}\n".to_vec())
        }
        "bad" => bad_body(arg),
        "noloc" => (arg.parse().unwrap_or(302), vec![], b"{noloc:1}\n".to_vec()),
        "loop" => {
            let k: u32 = arg.parse().unwrap_or(0);
            (
                302,
                vec![("Location".into(), format!("/loop/{}", k + 1))],
                vec![],
            )
        }
        _ => (404, vec![], vec![]),
    }
}

/// Bodies that fail to read: cut short (a Content-Length the body
/// doesn't reach, or a gzip stream ending early) or bad gzip.
const BAD_BODIES: &[&str] = &[
    "empty",
    "cut1",
    "cutcsv",
    "notgzip",
    "gzhead",
    "gzcut",
    "gznotrailer",
    "gzcrc",
    "gzgarbage",
];

fn bad_body(case: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    // One value, without a newline, so no value reads before the error
    // (Go's SUP reader drops values it read before one; Rust's outputs
    // them).
    let g = gzip(b"{a:1}");
    let short = |b: &[u8]| {
        (
            200,
            vec![("Content-Length".into(), "100".into())],
            b.to_vec(),
        )
    };
    let gz = |b: &[u8]| {
        (
            200,
            vec![("Content-Encoding".into(), "gzip".into())],
            b.to_vec(),
        )
    };
    match case {
        "empty" => short(b""),
        "cut1" => short(b"{"),
        "cutcsv" => short(b"a"),
        "notgzip" => gz(b"not gzip at all\n"),
        "gzhead" => gz(&g[..5]),
        "gzcut" => gz(&g[..g.len() - 12]),
        "gznotrailer" => gz(&g[..g.len() - 8]),
        "gzcrc" => {
            let mut b = g.clone();
            let n = b.len();
            b[n - 8] ^= 1;
            gz(&b)
        }
        "gzgarbage" => gz(&[g.clone(), b"garbage".to_vec()].concat()),
        _ => (404, vec![], vec![]),
    }
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Writes the files of [`files`] and `extra` to `dir`.
fn write_files(dir: &Path, extra: &[(&str, &str)]) {
    for (name, data) in files().into_iter().chain(extra.iter().copied()) {
        fs::write(dir.join(name), data).unwrap();
    }
}

/// The output of `bin` run with `args` in a copy of `files` and `extra`,
/// with the port replaced by PORT.
fn run(bin: &str, port: u16, args: &[String], extra: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path(), extra);
    let out = Command::new(bin)
        .args(args)
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .output()
        .expect("run super");
    let p = port.to_string();
    format!(
        "status {:?}\n--- stdout\n{}--- stderr\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).replace(&p, "PORT"),
        String::from_utf8_lossy(&out.stderr).replace(&p, "PORT"),
    )
}

/// Runs `args` (with PORT replaced by the server's port) with both
/// binaries and returns a report of a difference, if any.
fn compare(go: &str, port: u16, args: &[&str], extra: &[(&str, &str)]) -> Option<String> {
    let args: Vec<String> = args
        .iter()
        .map(|a| a.replace("PORT", &port.to_string()))
        .collect();
    let want = run(go, port, &args, extra);
    let got = run(env!("CARGO_BIN_EXE_super"), port, &args, extra);
    if std::env::var_os("ROBOT_HTTP_SHOW").is_some() {
        eprintln!("super {args:?}\n{want}");
    }
    (want != got).then(|| format!("super {args:?}\n=== Go\n{want}=== Rust\n{got}"))
}

fn check(failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

const U: &str = "http://127.0.0.1:PORT";

/// HTTP inputs: given as arguments, in `from`, with and without HTTP
/// options, formats, gzip, error statuses and redirects.
#[test]
fn http_inputs_match_go() {
    let Some(go) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    let server = Server::start();
    let s = |x: &str| x.replace("U/", &format!("{U}/"));
    let cases: Vec<Vec<String>> = vec![
        // Inputs given as arguments.
        vec!["-s".into(), s("U/f/a.sup")],
        vec!["-s".into(), s("U/f/a.sup"), s("U/f/b.json")],
        vec!["-s".into(), s("U/f/b.json?x=1")],
        vec!["-s".into(), s("U/f/c.csv")],
        vec!["-s".into(), "-i".into(), "line".into(), s("U/f/d.txt")],
        vec!["-s".into(), s("U/f/e")],
        vec!["-s".into(), s("U/gz/a.sup")],
        vec!["-s".into(), s("U/gzfile/a.sup")],
        vec!["-s".into(), s("U/gzfile/b.json")],
        vec!["-s".into(), s("U/f/bad.sup")],
        vec!["-s".into(), s("U/f/empty.sup")],
        vec!["-s".into(), s("U/f/nosuch.sup")],
        vec!["-s".into(), s("U/status/500")],
        vec!["-s".into(), s("U/status/204")],
        vec!["-s".into(), s("U/status/201")],
        vec!["-s".into(), s("U/f/nosuch.sup"), s("U/f/a.sup")],
        vec![
            "-s".into(),
            "-e=false".into(),
            s("U/f/nosuch.sup"),
            s("U/f/a.sup"),
        ],
        vec![
            "-s".into(),
            "-static".into(),
            "-c".into(),
            "values typeof(this)".into(),
            s("U/f/a.sup"),
        ],
        vec!["-s".into(), "-static".into(), s("U/status/404")],
        vec![
            "-s".into(),
            "-c".into(),
            "count()".into(),
            s("U/f/a.sup"),
            "a.sup".into(),
        ],
        vec!["-s".into(), s("U/f/%5B1,2%5D")],
        vec!["-s".into(), s("HTTP://127.0.0.1:PORT/f/a.sup")],
        vec!["-s".into(), s("U/f/a.sup#frag")],
        // Redirects of plain GETs.
        vec!["-s".into(), s("U/redir/301?to=/f/a.sup")],
        vec!["-s".into(), s("U/redir/302?to=../f/a.sup")],
        vec!["-s".into(), s("U/redir/308?to=U/f/b.json")],
        vec!["-s".into(), s("U/noloc/302")],
        vec!["-s".into(), s("U/loop/0")],
        vec!["-s".into(), s("U/redir/302?to=%25zz")],
        vec!["-s".into(), s("U/redir/302?to=ftp://h/x")],
        // from with a constant URL.
        vec!["-s".into(), "-c".into(), s("from 'U/f/a.sup'")],
        vec!["-s".into(), "-c".into(), s("from 'U/f/c.csv' (delim ';')")],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/f/d.txt' (format line)"),
        ],
        vec!["-s".into(), "-c".into(), s("from 'U/f/nosuch'")],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (method 'POST' body 'hi')"),
        ],
        vec!["-s".into(), "-c".into(), s("from 'U/echo' (method 'POST')")],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (method 'PUT' body '')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (method 'DELETE' body 'x')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (method 'get' headers {}) "),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (headers {'X-A':['1','2'],Cookie:'c=1'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (headers {'Content-Type':'text/x'} body 0x6869)"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (headers {'Accept':'a/b','Accept-Encoding':'identity'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (headers {'Content-Length':'99',Host:'x'} body 'abc')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (headers {'Bad Name':'x'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (method 'BAD METHOD')"),
        ],
        // A port out of range, and basic auth from the
        // URL of a redirect to another host, which drops an Authorization
        // header.
        // Go asks for gzip, and decodes it, only without Accept-Encoding
        // or Range of the request's own, and not for HEAD.
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (headers {Range:'bytes=0-'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo' (headers {'Accept-Encoding':''})"),
        ],
        vec!["-s".into(), "-c".into(), s("from 'U/echo' (method 'HEAD')")],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/gz/a.sup' (headers {'Accept-Encoding':'gzip'})"),
        ],
        // Go asks for gzip only once, so a body gzipped twice is decoded
        // once by the transport and once as a gzipped input.
        vec!["-s".into(), s("U/gzgz/a.sup")],
        vec!["-s".into(), "-c".into(), s("from 'U/gzgz/b.json'")],
        vec!["-s".into(), "-c".into(), s("from 'U/noae' (method 'HEAD')")],
        vec!["-s".into(), "-c".into(), s("from 'U/noae'")],
        vec!["-s".into(), "http://127.0.0.1:99999/x".into()],
        vec![
            "-s".into(),
            "-c".into(),
            "from 'http://127.0.0.1:99999/x' (method 'POST')".into(),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/redir/302?to=http://u:p@localhost:PORT/echo' (headers {Authorization:'x'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/redir/302?to=http://u:p@127.0.0.1:PORT/echo' (headers {Authorization:'x'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/echo?q=1' (method 'PATCH')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/status/404' (method 'POST')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/status/201' (method 'POST')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/gz/a.sup' (headers {'X-A':'1'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/gz/a.sup' (headers {'Accept-Encoding':'gzip'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/f/c.csv' (headers {'X-A':'1'} delim ';')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'http://u:pw@127.0.0.1:PORT/echo' (method 'POST')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'http://u:pw@127.0.0.1:PORT/echo' (headers {Authorization:'mine'})"),
        ],
        // Redirects with options: the method, body, and headers that
        // follow.
        vec![
            "-s".into(),
            "-c".into(),
            s(
                "from 'U/redir/301?to=/echo' (method 'POST' body 'b' headers {Authorization:'a','Content-Type':'t','X-A':'x'})",
            ),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/redir/302?to=/echo' (method 'PUT' body 'b')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/redir/303?to=/echo' (method 'HEAD')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/redir/307?to=/echo' (method 'POST' body 'b' headers {'Content-Type':'t'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/redir/308?to=/echo' (method 'DELETE' body 'b')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s(
                "from 'U/redir/307?to=http://localhost:PORT/echo' (method 'POST' body 'b' headers {Authorization:'a',Cookie:'c','X-A':'x'})",
            ),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/redir/302?to=/echo' (headers {Referer:'mine'})"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/loop/0' (method 'POST')"),
        ],
        vec![
            "-s".into(),
            "-c".into(),
            s("from 'U/noloc/307' (method 'POST')"),
        ],
    ];
    let failures = cases
        .iter()
        .filter_map(|args| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            compare(&go, server.port, &args, &[])
        })
        .collect();
    check(failures);
}

/// Bodies that fail to read fail the query as Go's do: a read error
/// isn't taken for the body's end, though format detection reads the body
/// again after it.  Where Go outputs nothing and succeeds (Go bugs,
/// port/DIVERGENCES.md), Rust's error is checked instead.
#[test]
fn bad_bodies_match_go() {
    let Some(go) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    let server = Server::start();
    let mut failures = Vec::new();
    for case in BAD_BODIES {
        let url = format!("{U}/bad/{case}");
        for args in [
            vec!["-s".to_string(), "-i".into(), "sup".into(), url.clone()],
            vec!["-s".into(), url.clone()],
            vec![
                "-s".into(),
                "-c".into(),
                format!("from '{url}' (headers {{X:'1'}})"),
            ],
        ] {
            let p = server.port.to_string();
            let a: Vec<String> = args.iter().map(|a| a.replace("PORT", &p)).collect();
            let auto = a.len() == 2 || a[2].starts_with("from");
            // Where Go succeeds with no output (Go bugs), Rust fails
            // with each format's error, and where Go fails at bytes after
            // a gzip member, Rust ends the input there.
            let want = match (*case, auto) {
                ("empty" | "gzhead", true) => Some(format!(
                    "status Some(1)\n--- stdout\n--- stderr\n{U}/bad/{case}: format detection error\n{}\n",
                    [
                        "arrows: unexpected EOF",
                        "bsup: short file",
                        "csv: line 1: unexpected EOF",
                        "json: unexpected EOF",
                        "line: auto-detection not supported",
                        "parquet: unexpected EOF",
                        "sup: unexpected EOF",
                        "tsv: line 1: unexpected EOF",
                        "zeek: line 1: unexpected EOF",
                    ]
                    .map(|e| format!("\t{e}"))
                    .join("\n")
                )),
                ("gzgarbage", _) => Some("status Some(0)\n--- stdout\n{a:1}\n--- stderr\n".into()),
                _ => None,
            };
            // Otherwise Go's result, except for the errors of the JSON and
            // zeek detectors, which Go words in ways of their own (as bad
            // syntax, say) for a read error.
            let detectors = |out: String| {
                out.lines()
                    .map(|l| match l.strip_prefix('\t') {
                        Some(e) if e.starts_with("json: ") || e.starts_with("zeek: ") => {
                            format!("\t{}: (read error)\n", &e[..4])
                        }
                        _ => format!("{l}\n"),
                    })
                    .collect::<String>()
            };
            let want = want.unwrap_or_else(|| detectors(run(&go, server.port, &a, &[])));
            let got = run(env!("CARGO_BIN_EXE_super"), server.port, &a, &[]);
            let got = if want.contains("(read error)") {
                detectors(got)
            } else {
                got
            };
            if got != want {
                failures.push(format!("super {a:?}\n=== want\n{want}=== Rust\n{got}"));
            }
        }
    }
    check(failures);
}

/// A small deterministic random number generator (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

/// Values (in SUP) of the field `p` of the robot's input records: paths (files,
/// in any format the robot detects, and URLs of the test server), and
/// values that aren't strings or format as names of files.
const PATHS: &[&str] = &[
    "\"a.sup\"",
    "\"b.json\"",
    "\"d.txt\"",
    "\"e\"",
    "\"c.csv\"",
    "\"empty.sup\"",
    "1",
    "[1,2]",
    "{x:1}",
    "\"U/f/a.sup\"",
    "\"U/f/b.json\"",
    "\"U/gz/a.sup\"",
    "\"U/gzfile/b.json\"",
    "\"U/f/e\"",
    "\"U/f/c.csv\"",
    "\"U/echo\"",
    "\"U/redir/302?to=/f/a.sup\"",
    "error(\"boom\")",
    "null",
];

/// Paths that stop the query, which a case has at most one of.
const BAD_PATHS: &[&str] = &[
    "\"nosuch.sup\"",
    "\"bad.sup\"",
    "\"U/f/nosuch\"",
    "\"U/status/500\"",
];

/// Values of the HTTP options.
const METHODS: &[&str] = &["\"POST\"", "\"GET\"", "\"PUT\"", "null", "1", "\"BAD M\""];
const HEADERS: &[&str] = &[
    "{\"X-A\":\"1\"}",
    "{\"X-A\":[\"1\",\"2\"]}",
    "{\"X-A\":null}",
    "{\"X-A\":1}",
    "{\"X-A\":[1]}",
    "null",
    "\"s\"",
    "{}",
];
const BODIES: &[&str] = &["\"b\"", "\"\"", "0x6869", "null", "1", "[1]"];

/// Random robot scans: records with paths of every kind (or none), with
/// mixed types, the robot's options, and the operators after it.
#[test]
fn robot_scans_match_go() {
    let Some(go) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    let server = Server::start();
    let n = superdb_testutil::scaled(40, 400);
    let mut rng = Rng(0x5eed_0b0b);
    let mut failures = Vec::new();
    for _ in 0..n {
        let mut recs = Vec::new();
        let k = 1 + rng.below(5);
        let http = rng.below(3) == 0;
        for _ in 0..k {
            let mut fields = Vec::new();
            if rng.below(8) != 0 {
                fields.push(format!("p:{}", rng.pick(PATHS)));
            }
            if http {
                if rng.below(2) == 0 {
                    fields.push(format!("m:{}", rng.pick(METHODS)));
                }
                if rng.below(2) == 0 {
                    fields.push(format!("h:{}", rng.pick(HEADERS)));
                }
                if rng.below(2) == 0 {
                    fields.push(format!("b:{}", rng.pick(BODIES)));
                }
            }
            recs.push(format!("{{{}}}", fields.join(",")));
        }
        if rng.below(4) == 0 {
            let at = rng.below(recs.len() + 1);
            recs.insert(at, format!("{{p:{}}}", rng.pick(BAD_PATHS)));
        }
        let input = recs.join("\n").replace("U/", &format!("{U}/")) + "\n";
        let mut opts = Vec::new();
        if http {
            for (field, opt) in [("m", "method"), ("h", "headers"), ("b", "body")] {
                if rng.below(2) == 0 {
                    opts.push(format!("{opt} {field}"));
                }
            }
        }
        match rng.below(6) {
            0 => opts.push("format line".into()),
            1 => opts.push("delim ';'".into()),
            2 => opts.push("format sup".into()),
            _ => {}
        }
        let opts = if opts.is_empty() {
            String::new()
        } else {
            format!(" ({})", opts.join(" "))
        };
        let from = format!("from f'{{p}}'{opts}");
        let query = match rng.below(5) {
            0 => format!("from in.sup | {from}"),
            1 => format!("from in.sup | ( {from} | head 1 )"),
            2 => format!("from in.sup | values {{p, n: len([{from}])}}"),
            3 => format!("from in.sup | {from} | count()"),
            _ => format!("from in.sup | {from} | sort this"),
        };
        let query = query.replace("U/", &format!("{U}/"));
        if let Some(f) = compare(
            &go,
            server.port,
            &["-s", "-c", &query],
            &[("in.sup", &input.replace("PORT", &server.port.to_string()))],
        ) {
            failures.push(format!("in.sup:\n{input}{f}"));
        }
    }
    check(failures);
}

/// The output of `script`, a bash script, run with `super` as `bin` in a
/// new directory that is also `HOME` (so `super db` uses a lake of its
/// own), with the port replaced by PORT.
fn run_script(bin: &str, port: u16, script: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path(), &[]);
    let out = Command::new("bash")
        .args(["-c", script])
        .env("HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .env("SUPER", bin)
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .output()
        .expect("run bash");
    let p = port.to_string();
    format!(
        "status {:?}\n--- stdout\n{}--- stderr\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).replace(&p, "PORT"),
        String::from_utf8_lossy(&out.stderr).replace(&p, "PORT"),
    )
}

/// Robot scans in an attached database: a path naming a table reads the
/// table's main branch (but not with HTTP options), URLs are read, and
/// local files aren't.
#[test]
fn robot_in_db_matches_go() {
    let Some(go) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    let server = Server::start();
    let script = r#"
        set -e
        $SUPER db init -q lake
        $SUPER db attach -q lake
        $SUPER db create -q t1
        $SUPER db create -q -orderby x:desc t2
        $SUPER db create -q empty
        echo '{x:1}' | $SUPER db load -q -use t1 -
        echo '{x:2} {x:3}' | $SUPER db load -q -use t2 -
        $SUPER db branch -q -use t1 dev
        echo '{x:9}' | $SUPER db load -q -use t1@dev -
        set +e
        q() { $SUPER db -s -c "$1"; echo "rc=$?"; }
        q "values 't1', 't2', 'empty', 't1' | from f'{this}'"
        q "values 't2', 'U/f/a.sup', 't1' | from f'{this}'"
        q "values 't1', 'nosuch' | from f'{this}'"
        q "values 't1', 'a.sup' | from f'{this}'"
        q "values 't1' | from f'{this}' (method 'POST')"
        q "values 'U/echo' | from f'{this}' (method 'POST' body 'x')"
        q "values 't1@dev' | from f'{this}'"
        q "values {t:'t1'}, {t:1}, {u:2} | from f'{t}' | count()"
    "#
    .replace("U/", &format!("http://127.0.0.1:{}/", server.port));
    let want = run_script(&go, server.port, &script);
    let got = run_script(env!("CARGO_BIN_EXE_super"), server.port, &script);
    if std::env::var_os("ROBOT_HTTP_SHOW").is_some() {
        eprintln!("{want}");
    }
    assert_eq!(got, want, "Rust (left) and Go (right) differ");
}

/// Proxies from the environment, chosen as Go chooses them: never for
/// loopback hosts, and not for the hosts NO_PROXY lists.
#[test]
fn proxies_match_go() {
    let Some(go) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    let server = Server::start();
    // Rust's errors through a proxy differ from Go's (see
    // port/DIVERGENCES.md), so a request to another host is reported as
    // proxied (the proxy refuses connections) or direct (the host
    // doesn't resolve).
    let script = r#"
        q() { "$SUPER" -s -c "$1"; echo "rc=$?"; }
        via() {
            if "$SUPER" -s -c "$1" 2>&1 | grep -q 'connection refused'; then
                echo proxied
            else
                echo direct
            fi
        }
        export HTTP_PROXY=http://127.0.0.1:1 HTTPS_PROXY=127.0.0.1:1
        # Never for loopback hosts.
        q "from 'http://127.0.0.1:PORT/f/a.sup'"
        q "from 'http://localhost:PORT/f/a.sup'"
        q "from 'http://[::1]:1/x'" 2>&1 | grep -c 'rc=1'
        via "from 'http://LOCALHOST:PORT/f/a.sup' (method 'POST')"
        via "from 'http://example.invalid/x'"
        via "from 'https://example.invalid/x'"
        NO_PROXY=example.invalid via "from 'http://example.invalid/x'"
        NO_PROXY=.invalid via "from 'http://example.invalid/x'"
        NO_PROXY=.invalid via "from 'http://invalid/x'"
        NO_PROXY=invalid via "from 'http://a.b.invalid/x'"
        NO_PROXY=example.invalid:81 via "from 'http://example.invalid/x'"
        NO_PROXY=example.invalid:81 via "from 'http://example.invalid:81/x'"
        NO_PROXY='*' via "from 'http://example.invalid/x'"
        HTTP_PROXY= via "from 'http://example.invalid/x'"
        HTTPS_PROXY= via "from 'https://example.invalid/x'"
        REQUEST_METHOD=GET q "from 'http://example.invalid/x'"
        REQUEST_METHOD=GET via "from 'https://example.invalid/x'"
    "#
    .replace("PORT", &server.port.to_string());
    let want = run_script(&go, server.port, &script);
    let got = run_script(env!("CARGO_BIN_EXE_super"), server.port, &script);
    if std::env::var_os("ROBOT_HTTP_SHOW").is_some() {
        eprintln!("{want}");
    }
    assert_eq!(got, want, "Rust (left) and Go (right) differ");
}

/// A server that sends each request's head, as the bytes it got, to its
/// channel, and answers with an empty 200.
fn raw_server() -> (u16, std::sync::mpsc::Receiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1");
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let mut head = Vec::new();
            let mut b = [0u8];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut b).is_ok_and(|n| n == 1) {
                head.push(b[0]);
            }
            let _ = tx.send(head);
            let _ = conn
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    (port, rx)
}

/// The bytes of requests reach the server as Go's do: the request line,
/// with the path escaped as Go escapes it and a query's bytes that the
/// http crate doesn't take in a request target (e.g., a space, `"` or
/// `<>`), which Go sends as they are, percent-encoded (see
/// port/DIVERGENCES.md), and header values with non-ASCII bytes as they
/// are.
#[test]
fn request_bytes_match_go() {
    let Some(go) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    let (port, heads) = raw_server();
    let head = |bin: &str, query: &str| -> Vec<u8> {
        let query = query.replace("PORT", &port.to_string());
        let out = Command::new(bin)
            .args(["-s", "-c", &query])
            .stdin(Stdio::null())
            .output()
            .expect("run super");
        assert!(
            out.status.success(),
            "{bin} -c {query}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        heads.try_recv().expect("a request")
    };
    // The request line and the X-A header's value of a head.  (Rust's
    // header names are lowercase; see port/DIVERGENCES.md.)
    let parts = |h: &[u8]| -> (Vec<u8>, Vec<u8>) {
        let mut lines = h
            .split(|&b| b == b'\n')
            .map(|l| l.strip_suffix(b"\r").unwrap_or(l));
        let line = lines.next().unwrap().to_vec();
        let xa = lines
            .find_map(|l| {
                (l.len() >= 4 && l[..4].eq_ignore_ascii_case(b"X-A:")).then(|| l[4..].to_vec())
            })
            .unwrap_or_default();
        (line, xa)
    };
    let decode = |b: &[u8]| unescape(&String::from_utf8_lossy(b)).into_bytes();
    let cases = [
        "from 'http://127.0.0.1:PORT/x?q=a b'",
        "from 'http://127.0.0.1:PORT/x?q=x\"y&r=<>'",
        "from 'http://127.0.0.1:PORT/x?q=é{|}^`\\\\'",
        "from 'http://127.0.0.1:PORT/a b/é\"<>[]?x=%41+%20'",
        "from 'http://127.0.0.1:PORT/x' (headers {'X-A':['é ü']})",
        "from 'http://127.0.0.1:PORT/x' (method 'POST' headers {'X-A':'a\\tb'})",
    ];
    let mut failures = Vec::new();
    for q in cases {
        let (want_line, want_xa) = parts(&head(&go, q));
        let (got_line, got_xa) = parts(&head(env!("CARGO_BIN_EXE_super"), q));
        // The path's bytes are Go's; the query's decode to Go's.
        let path = |l: &[u8]| l.split(|&b| b == b'?').next().unwrap().to_vec();
        let same_line = if want_line.contains(&b'?') {
            path(&got_line) == path(&want_line) && decode(&got_line) == decode(&want_line)
        } else {
            got_line == want_line
        };
        if !same_line || got_xa != want_xa {
            failures.push(format!(
                "{q}\n=== Go\n{:?}\n{:?}\n=== Rust\n{:?}\n{:?}",
                String::from_utf8_lossy(&want_line),
                String::from_utf8_lossy(&want_xa),
                String::from_utf8_lossy(&got_line),
                String::from_utf8_lossy(&got_xa),
            ));
        }
    }
    check(failures);
}

/// The CA of the HTTPS test server's certificate (see tests/data/tls).
#[cfg(unix)]
const TLS_CA: &str = include_str!("data/tls/ca.pem");

/// An HTTPS server on 127.0.0.1 whose certificate [`TLS_CA`] signed,
/// answering every request with a record.
#[cfg(unix)]
fn tls_server() -> u16 {
    use rustls::pki_types::pem::PemObject as _;
    let certs = rustls_pki_types_certs(include_bytes!("data/tls/leaf.pem"));
    let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(include_bytes!("data/tls/leaf.key"))
        .unwrap();
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let config = config.clone();
            std::thread::spawn(move || {
                let tls = rustls::ServerConnection::new(config).unwrap();
                let mut s = rustls::StreamOwned::new(tls, conn);
                let mut head = Vec::new();
                let mut b = [0u8];
                while !head.ends_with(b"\r\n\r\n") && s.read(&mut b).is_ok_and(|n| n == 1) {
                    head.push(b[0]);
                }
                let body = b"{tls:true}\n";
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(body);
                s.conn.send_close_notify();
                let _ = s.flush();
            });
        }
    });
    port
}

#[cfg(unix)]
fn rustls_pki_types_certs(pem: &[u8]) -> Vec<rustls::pki_types::CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject;
    rustls::pki_types::CertificateDer::pem_slice_iter(pem)
        .map(Result::unwrap)
        .collect()
}

/// The roots HTTPS trusts are Go's: with `SSL_CERT_FILE` or
/// `SSL_CERT_DIR` set, the certificates of that file (else of Go's bundle
/// files) and of the files in those directories (else Go's), else the
/// system's.  Errors differ (see port/DIVERGENCES.md), so a request is
/// reported as trusted or not.
#[test]
// Unix-only: makes symlinks (which Windows allows only with Developer
// Mode or as administrator) and compares with Go's Unix root loading.
#[cfg(unix)]
fn tls_roots_match_go() {
    let Some(go) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    let port = tls_server();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::write(d.join("ca.pem"), TLS_CA).unwrap();
    fs::write(d.join("other.pem"), include_str!("data/tls/other.pem")).unwrap();
    for sub in ["cadir", "cadir2", "empty"] {
        fs::create_dir(d.join(sub)).unwrap();
    }
    fs::write(d.join("cadir/x.crt"), TLS_CA).unwrap();
    fs::write(d.join("cadir2/junk"), "not a certificate").unwrap();
    // A same-directory symlink (as c_rehash makes), which Go skips.
    std::os::unix::fs::symlink("../ca.pem", d.join("cadir2/up.0")).unwrap();
    std::os::unix::fs::symlink("x.crt", d.join("cadir/abcd.0")).unwrap();
    let p = |s: &str| d.join(s).display().to_string();
    let cases: Vec<(Option<String>, Option<String>)> = vec![
        (None, None),
        (Some(p("ca.pem")), None),
        (None, Some(p("cadir"))),
        (None, Some(format!("{}:{}", p("empty"), p("cadir")))),
        (None, Some(p("cadir2"))),
        (None, Some(p("empty"))),
        (Some(p("missing")), None),
        (Some(p("other.pem")), None),
        (Some(p("other.pem")), Some(p("cadir"))),
        (Some(p("ca.pem")), Some(p("empty"))),
        (Some(p("missing")), Some(p("cadir"))),
        (Some(String::new()), Some(p("cadir"))),
    ];
    let url = format!("https://127.0.0.1:{port}/x");
    let trusted = |bin: &str, file: &Option<String>, dirs: &Option<String>| -> String {
        let mut cmd = Command::new(bin);
        cmd.args(["-s", &url])
            .stdin(Stdio::null())
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR");
        if let Some(f) = file {
            cmd.env("SSL_CERT_FILE", f);
        }
        if let Some(d) = dirs {
            cmd.env("SSL_CERT_DIR", d);
        }
        let out = cmd.output().expect("run super");
        let stdout = String::from_utf8_lossy(&out.stdout);
        if out.status.success() && stdout == "{tls:true}\n" {
            "trusted".into()
        } else {
            format!(
                "not trusted: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )
        }
    };
    let mut failures = Vec::new();
    for (file, dirs) in &cases {
        let want = trusted(&go, file, dirs);
        let got = trusted(env!("CARGO_BIN_EXE_super"), file, dirs);
        if std::env::var_os("ROBOT_HTTP_SHOW").is_some() {
            eprintln!("SSL_CERT_FILE={file:?} SSL_CERT_DIR={dirs:?}: {want}");
        }
        if want.starts_with("trusted") != got.starts_with("trusted") {
            failures.push(format!(
                "SSL_CERT_FILE={file:?} SSL_CERT_DIR={dirs:?}\n=== Go\n{want}\n=== Rust\n{got}"
            ));
        }
    }
    check(failures);
}

/// A TLS handshake that gets no answer fails after Go's 10 seconds, with
/// Go's error.
#[test]
fn tls_handshake_timeout_matches_go() {
    let Some(go) = go_super() else {
        eprintln!("SUPER not set: skipping");
        return;
    };
    // A server that accepts connections and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for conn in listener.incoming() {
            held.extend(conn.ok());
        }
    });
    let args = vec!["-s".to_string(), format!("https://127.0.0.1:{port}/x")];
    let want = run(&go, port, &args, &[]);
    let got = run(env!("CARGO_BIN_EXE_super"), port, &args, &[]);
    assert!(want.contains("net/http: TLS handshake timeout"), "{want}");
    assert_eq!(got, want, "Rust (left) and Go (right) differ");
}
