//! `super db serve`: its responses against Go's, Go's CLI against it
//! (with `-attach URL`, the pinned Go CLI's `-db`), and its shutdown on
//! SIGINT and SIGTERM.
//!
//! Each server runs on a temporary lake with a temporary `HOME`, on a
//! random port of 127.0.0.1.  The tests that need Go's `super` take it
//! from `$SUPER` and check nothing without it.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn rust_super() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_super"))
}

fn go_super() -> Option<PathBuf> {
    match std::env::var_os("SUPER") {
        Some(s) => Some(PathBuf::from(s)),
        None => {
            eprintln!("SUPER isn't set: not testing against Go");
            None
        }
    }
}

/// A `super db serve` on a temporary lake, killed when dropped (unless
/// it has exited).
struct Server {
    child: Child,
    port: u16,
    /// Which server this is ("go" or "rust"), for messages.
    name: &'static str,
    tmp: tempfile::TempDir,
}

impl Server {
    fn start(bin: &Path, flags: &[&str]) -> Server {
        Server::start_in(bin, flags, tempfile::tempdir().unwrap())
    }

    /// Starts a server whose lake, `HOME`, port file and log are in
    /// `tmp` (where an earlier server may have left a lake).
    fn start_in(bin: &Path, flags: &[&str], tmp: tempfile::TempDir) -> Server {
        let _ = std::fs::remove_file(tmp.path().join("port"));
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let portfile = tmp.path().join("port");
        let child = Command::new(bin)
            .args(["db", "serve", "-l=127.0.0.1:0"])
            .arg(format!("-portfile={}", portfile.display()))
            .arg(format!("-log.path={}", tmp.path().join("log").display()))
            .args(flags)
            .arg(tmp.path().join("lake"))
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env_remove("SUPER_DB")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let port = loop {
            if let Some(p) = std::fs::read_to_string(&portfile)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                break p;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "serve didn't start"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let name = if bin == rust_super() { "rust" } else { "go" };
        Server {
            child,
            port,
            name,
            tmp,
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    #[cfg(unix)]
    fn lake(&self) -> PathBuf {
        self.tmp.path().join("lake")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default()
    }

    /// Sends `sig` and waits for the server to exit, returning its exit
    /// status and standard error.
    // Unix-only: sends signals with kill(2).
    #[cfg(unix)]
    fn signal_and_wait(&mut self, sig: i32) -> (std::process::ExitStatus, String) {
        // SAFETY: kill(2) on the child this test started.
        unsafe {
            libc::kill(self.child.id() as i32, sig);
        }
        let status = self.child.wait().unwrap();
        let mut stderr = String::new();
        if let Some(mut e) = self.child.stderr.take() {
            e.read_to_string(&mut stderr).unwrap();
        }
        (status, stderr)
    }

    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Response {
        request(self.port, method, path, headers, body)
            .unwrap_or_else(|e| panic!("{} server: {e}", self.name))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A response: its status, its headers (names as written) and its body,
/// unchunked.
#[derive(Debug)]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Sends one HTTP/1.1 request on a new connection and reads the whole
/// response.
fn request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<Response, String> {
    let what = || format!("{method} {path} (port {port})");
    let mut s = TcpStream::connect(("127.0.0.1", port))
        .map_err(|e| format!("{}: connecting: {e}", what()))?;
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    if !body.is_empty() || method == "POST" || method == "PUT" {
        req += &format!("Content-Length: {}\r\n", body.len());
    }
    req += "\r\n";
    // The head and body go in one write, as curl's and Go's clients send
    // a small request.  Go's server answers some requests (e.g., a load
    // with a bad SuperDB-Commit header or an unknown branch) before it
    // reads their bodies, and with "Connection: close" it closes without
    // reading them (net/http's body.Close skips the drain when the
    // connection is closing).  A body that arrives after that close draws
    // a RST, which on a busy machine can reach the client before the
    // response does, and the read fails with ECONNRESET.
    let mut msg = req.into_bytes();
    msg.extend_from_slice(body);
    s.write_all(&msg)
        .map_err(|e| format!("{}: writing the request: {e}", what()))?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).map_err(|e| {
        format!(
            "{}: reading the response, after {} bytes: {e}\n{}",
            what(),
            buf.len(),
            String::from_utf8_lossy(&buf)
        )
    })?;
    Ok(parse_response(&buf))
}

fn parse_response(buf: &[u8]) -> Response {
    let end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("end of headers");
    let head = std::str::from_utf8(&buf[..end]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.to_string(), v.trim().to_string())
        })
        .collect();
    let mut body = buf[end + 4..].to_vec();
    let chunked = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v == "chunked");
    if chunked {
        let mut out = Vec::new();
        let mut rest = &body[..];
        loop {
            let i = rest.windows(2).position(|w| w == b"\r\n").unwrap();
            let n = usize::from_str_radix(std::str::from_utf8(&rest[..i]).unwrap(), 16).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&rest[i + 2..i + 2 + n]);
            rest = &rest[i + 2 + n + 2..];
        }
        body = out;
    }
    Response {
        status,
        headers,
        body,
    }
}

/// `s` with what differs between runs replaced: UUIDs with `<id>` and
/// RFC 3339 timestamps with `<ts>`.
fn normalize(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    let is_uuid = |w: &[u8]| {
        w.len() >= 36
            && w[..36].iter().enumerate().all(|(j, &c)| match j {
                8 | 13 | 18 | 23 => c == b'-',
                _ => c.is_ascii_hexdigit(),
            })
    };
    while i < b.len() {
        if is_uuid(&b[i..]) {
            out += "<id>";
            i += 36;
            continue;
        }
        // A timestamp: dddd-dd-ddTdd:dd:dd, fraction, Z.
        if b.len() - i >= 20
            && b[i..i + 4].iter().all(u8::is_ascii_digit)
            && b[i + 4] == b'-'
            && b[i + 10] == b'T'
        {
            let mut j = i + 19;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'.') {
                j += 1;
            }
            if j < b.len() && b[j] == b'Z' {
                out += "<ts>";
                i = j + 1;
                continue;
            }
        }
        let c = s[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// SUP text without what differs because Rust has the service's types in
/// scopes, where Go quotes names like `"order.Which"`.
fn unscoped(s: &str) -> String {
    let lines = s.split_inclusive('\n').filter(|l| !l.starts_with("scope "));
    let s: String = lines.collect();
    let parts: Vec<&str> = s.split('"').collect();
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        let quote = i > 0 && {
            let is_type = |p: &str| {
                p.split_once('.').is_some_and(|(pkg, name)| {
                    pkg.bytes().all(|c| c.is_ascii_lowercase())
                        && name.starts_with(|c: char| c.is_ascii_uppercase())
                        && name.bytes().all(|c| c.is_ascii_alphanumeric())
                })
            };
            !is_type(part) && !is_type(parts[i - 1])
        };
        if quote {
            out.push('"');
        }
        out.push_str(part);
    }
    out
}

/// What the comparison looks at: the status, the headers but those that
/// vary between runs or with how the body was written, and the body,
/// normalized (BSUP bodies are compared as bytes).
fn summary(r: &Response) -> String {
    let mut s = format!("{}\n", r.status);
    for (k, v) in &r.headers {
        match k.to_ascii_lowercase().as_str() {
            // A response's length is in its body, but whether it was
            // chunked is in its Transfer-Encoding.
            "date" | "content-length" | "x-request-id" => {}
            _ => s += &format!("{k}: {}\n", normalize(v)),
        }
    }
    s += "\n";
    match std::str::from_utf8(&r.body) {
        Ok(t) => s += &unscoped(&normalize(t)),
        Err(_) => s += &format!("<{} bytes>", r.body.len()),
    }
    s
}

/// A request compared: (method, path, headers, body).
type Req = (
    &'static str,
    &'static str,
    Vec<(&'static str, &'static str)>,
    &'static str,
);

/// The requests compared.
fn comparison_requests() -> Vec<Req> {
    let json = ("Accept", "application/json");
    let sup = ("Accept", "application/x-sup");
    vec![
        // The aux routes and routing.
        ("GET", "/status", vec![], ""),
        ("POST", "/status", vec![], ""),
        ("GET", "/version", vec![], ""),
        ("GET", "/nope", vec![], ""),
        ("GET", "/table//t", vec![], ""),
        ("PATCH", "/table", vec![], ""),
        ("GET", "/auth/method", vec![json], ""),
        ("GET", "/auth/identity", vec![json], ""),
        // Tables and branches.
        ("POST", "/table", vec![sup], "{name:\"t\"}"),
        ("POST", "/table", vec![json], "{name:\"t\"}"),
        ("POST", "/table", vec![json], "{name:\"\"}"),
        ("POST", "/table", vec![json], "garbage"),
        // Values Go's unmarshaler won't put in the request's fields.
        ("POST", "/table", vec![json], "{name:\"u\",object_cap:1}"),
        ("POST", "/table", vec![json], "{name:\"u\",object_cap:-1}"),
        ("POST", "/table", vec![json], "{name:\"u\",object_cap:1.5}"),
        ("POST", "/table", vec![json], "{name:{a:1}}"),
        ("POST", "/table", vec![json], "{name:[1]}"),
        ("POST", "/table", vec![json], "{name:\"u\",sql:1}"),
        ("POST", "/table", vec![json], "{name:\"u\",sort_keys:3}"),
        ("POST", "/table", vec![json], "{name:\"u\",sort_keys:[1]}"),
        ("POST", "/table", vec![json], "[1,2]"),
        (
            "POST",
            "/table",
            vec![json, ("Content-Type", "application/json")],
            "{\"name\":\"u\",\"object_cap\":1}",
        ),
        ("POST", "/query", vec![json], "{query:1}"),
        ("GET", "/table", vec![json], ""),
        ("GET", "/table/t", vec![json], ""),
        ("GET", "/table/nope", vec![json], ""),
        ("GET", "/table/t/branch/nope", vec![json], ""),
        (
            "POST",
            "/table/t/branch/main",
            vec![json],
            "{a:1,ts:2020-01-01T00:00:00Z}\n{a:2,ts:2020-01-01T00:00:01Z}",
        ),
        (
            "POST",
            "/table/t/branch/main",
            vec![json, ("Content-Type", "application/x-sup")],
            "{a:",
        ),
        ("POST", "/table/t/branch/main", vec![json], ""),
        (
            "POST",
            "/table/t/branch/main",
            vec![json, ("SuperDB-Commit", "{bad")],
            "{a:3}",
        ),
        (
            "POST",
            "/table/t/branch/main?csv.delim=ab",
            vec![json],
            "a\n1",
        ),
        ("GET", "/table/t/branch/main/stats", vec![sup], ""),
        ("GET", "/table/t/stats", vec![sup], ""),
        ("POST", "/table/t/branch/nope", vec![json], "{a:1}"),
        ("DELETE", "/table/t/branch/nope", vec![json], ""),
        (
            "POST",
            "/table/t/branch/main/delete",
            vec![json],
            "{where:\"a==9\"}",
        ),
        (
            "POST",
            "/table/t/branch/main/delete",
            vec![json],
            "{where:\"count()\"}",
        ),
        ("POST", "/table/t/branch/main/delete", vec![json], "{}"),
        ("POST", "/table/t/revert/main/nope", vec![json], ""),
        ("POST", "/table/t/vacate?ts=bad", vec![json], ""),
        ("POST", "/table/t/vacate", vec![json], ""),
        ("GET", "/table/t/branch/main?dryrun=maybe", vec![json], ""),
        // Queries.
        (
            "POST",
            "/query",
            vec![json],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query",
            vec![("Accept", "text/csv")],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query",
            vec![("Accept", "application/x-ndjson")],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query",
            vec![sup],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query?ctrl=true",
            vec![json],
            "{\"query\":\"from t | cut a | sort a\"}",
        ),
        (
            "POST",
            "/query",
            vec![("Accept", "application/x-bsup")],
            "{\"query\":\"from t | sort a | cut a\"}",
        ),
        (
            "POST",
            "/query",
            vec![("Accept", "nope/nope")],
            "{\"query\":\"from t\"}",
        ),
        ("POST", "/query", vec![json], "{\"query\":\"from t | \"}"),
        ("POST", "/query", vec![json], "{\"query\":\"\"}"),
        ("POST", "/query", vec![json], "{\"query\":\"from nope\"}"),
        (
            "POST",
            "/query",
            vec![json],
            "{\"query\":\"from t | yield a/0\"}",
        ),
        (
            "POST",
            "/query",
            vec![json],
            "{\"query\":\"values 1 | where 1/0\"}",
        ),
        ("POST", "/query", vec![json], "garbage"),
        (
            "POST",
            "/query",
            vec![json],
            "{\"query\":\"from t | count()\"}",
        ),
        ("GET", "/query/status/nope", vec![json], ""),
        (
            "POST",
            "/table/t/branch/main/compact",
            vec![json],
            "{object_ids:1}",
        ),
        (
            "POST",
            "/table/t/branch/main/compact",
            vec![json],
            "{object_ids:[\"x\"]}",
        ),
        (
            "POST",
            "/compile",
            vec![json],
            "{\"query\":\"from t | count()\"}",
        ),
        ("POST", "/compile", vec![json], "{\"query\":\"from t |\"}"),
        (
            "POST",
            "/query/describe",
            vec![json],
            "{\"query\":\"from t | count()\"}",
        ),
        // Describe's errors, from the parser and the semantic pass.
        (
            "POST",
            "/query/describe",
            vec![json],
            "{\"query\":\"from t |\"}",
        ),
        (
            "POST",
            "/query/describe",
            vec![json],
            "{\"query\":\"from nope\"}",
        ),
        (
            "POST",
            "/query/describe",
            vec![json],
            "{\"query\":\"values x | put y:=nosuchfunc(1)\"}",
        ),
        // Bad escapes in the path, but not in the query string.
        ("GET", "/table/t%2/branch/main", vec![json], ""),
        ("GET", "/table/t/branch/a%zz", vec![json], ""),
        ("GET", "/status?a=%zz", vec![], ""),
        // CORS.
        (
            "OPTIONS",
            "/query",
            vec![
                ("Origin", "http://x"),
                ("Access-Control-Request-Method", "post"),
                ("Access-Control-Request-Headers", "content-type,x-foo"),
            ],
            "",
        ),
        (
            "POST",
            "/query",
            vec![("Origin", "http://x"), json],
            "{\"query\":\"values 1\"}",
        ),
        // Rename, then drop.
        ("PUT", "/table/t", vec![json], "{name:\"u\"}"),
        ("DELETE", "/table/u", vec![json], ""),
        ("DELETE", "/table/u", vec![json], ""),
    ]
}

/// Sends the same requests to Go's and Rust's services and compares the
/// responses.  The differences allowed are listed in `allowed`, each
/// with its reason (see port/DIVERGENCES.md).
#[test]
fn responses_like_go() {
    let Some(go) = go_super() else { return };
    let g = Server::start(&go, &[]);
    let r = Server::start(&rust_super(), &[]);
    // Requests ("method path body") whose responses may differ, and why.
    let allowed: &[(&str, &str)] = &[
        ("GET /version ", "the versions differ"),
        // See "db: table folders" in port/DIVERGENCES.md.
        (
            "POST /table {name:\"\"}",
            "the pinned Go has no rules for table names",
        ),
        // See "service: JSON and timestamp parse error messages" in
        // port/DIVERGENCES.md.
        (
            "POST /table/t/branch/main {a:3}",
            "serde_json's message for the bad SuperDB-Commit JSON isn't encoding/json's",
        ),
        (
            "POST /table/t/vacate?ts=bad ",
            "the timestamp's parse error isn't Go's time.Parse error",
        ),
    ];
    let mut diffs = Vec::new();
    for (method, path, headers, body) in comparison_requests() {
        let gr = g.request(method, path, &headers, body.as_bytes());
        let rr = r.request(method, path, &headers, body.as_bytes());
        let (gs, rs) = (summary(&gr), summary(&rr));
        let key = format!("{method} {path} {body}");
        if gs != rs && !allowed.iter().any(|(k, _)| *k == key) {
            diffs.push(format!(
                "=== {key} {headers:?} {body:?}\n--- go\n{gs}\n--- rust\n{rs}\n"
            ));
        }
    }
    assert!(
        diffs.is_empty(),
        "{} differences:\n{}",
        diffs.len(),
        diffs.join("\n")
    );
}

/// The CLI commands of `cli_like_go`, run with `-attach URL` (the pinned Go CLI's spelling of `-db`): (args,
/// standard input).
const CLI_SCRIPT: &[(&[&str], &str)] = &[
    (&["create", "-orderby", "ts:desc", "logs"], ""),
    (&["create", "-q", "t2"], ""),
    (&["create", "logs"], ""),
    (&["ls"], ""),
    (
        &[
            "load",
            "-use",
            "logs",
            "-user",
            "tester",
            "-message",
            "first load",
            "-",
        ],
        "{ts:2020-01-01T00:00:01Z,x:1}\n{ts:2020-01-01T00:00:02Z,x:2}\n{ts:2020-01-01T00:00:03Z,x:3}\n",
    ),
    (&["load", "-use", "logs", "-"], "{ts:"),
    (&["load", "-use", "nope", "-"], "{x:1}"),
    (&["-s", "-c", "from logs"], ""),
    (&["-s", "-c", "from logs | count()"], ""),
    (&["-s", "-c", "from logs | x/0 == 1"], ""),
    (&["-s", "-c", "from logs |"], ""),
    (&["-s", "-c", "from nope"], ""),
    (&["-f", "json", "-c", "from logs | sort x | cut x"], ""),
    (&["branch", "-use", "logs", "b1"], ""),
    (&["branch", "-use", "logs"], ""),
    (
        &["load", "-use", "logs@b1", "-"],
        "{ts:2020-01-01T00:00:04Z,x:4}\n",
    ),
    (&["merge", "-use", "logs@b1", "main"], ""),
    (&["-s", "-c", "from logs | count()"], ""),
    (&["log", "-use", "logs"], ""),
    (&["delete", "-use", "logs", "-where", "x==1"], ""),
    (&["delete", "-use", "logs", "-where", "count()"], ""),
    (&["-s", "-c", "from logs | sort x | cut x"], ""),
    (&["-s", "-c", "from logs@main:objects | count()"], ""),
    (&["vacuum", "-use", "logs", "-dryrun"], ""),
    (&["rename", "t2", "t3"], ""),
    (&["drop", "-f", "t3"], ""),
    (&["drop", "-f", "t3"], ""),
    (&["branch", "-use", "logs", "-d", "b1"], ""),
    (&["ls"], ""),
];

/// Runs Go's `super db -attach URL` with each command of `CLI_SCRIPT`,
/// returning each command's exit status and output, normalized.
fn run_cli_script(go: &Path, s: &Server) -> Vec<String> {
    let url = s.url();
    CLI_SCRIPT
        .iter()
        .map(|(args, stdin)| {
            let mut child = Command::new(go)
                .args(["db", "-attach", &url])
                .args(*args)
                .env("HOME", s.home())
                .env("USERPROFILE", s.home())
                .env_remove("SUPER_DB")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            let mut stdout = normalize(&String::from_utf8_lossy(&out.stdout));
            // Go lists tables and branches in map order, which varies.
            if args[0] == "ls" || (args[0] == "branch" && args.len() == 3) {
                let mut lines: Vec<&str> = stdout.lines().collect();
                lines.sort();
                stdout = lines.iter().map(|l| format!("{l}\n")).collect();
            }
            format!(
                "$ super db {}\nexit {}\n{}{}",
                args.join(" "),
                out.status.code().unwrap_or(-1),
                stdout,
                normalize(&String::from_utf8_lossy(&out.stderr)),
            )
        })
        .collect()
}

/// Rust's CLI does the same against Rust's service as Go's against Go's.
#[test]
fn cli_like_go() {
    let Some(go) = go_super() else { return };
    let g = Server::start(&go, &[]);
    let r = Server::start(&rust_super(), &[]);
    let (gout, rout) = (run_cli_script(&go, &g), run_cli_script(&rust_super(), &r));
    // Go's vacuum deletes the object branch b1 still holds; Rust's
    // keeps it (see "db vacuum: deletes objects another branch still
    // holds" in port/DIVERGENCES.md).
    let allowed = [
        "$ super db vacuum -use logs -dryrun\n",
        // Go quotes the name in the error, and can't delete a branch
        // through a service.
        "$ super db drop -f t3\nexit 1\n",
        "$ super db branch -use logs -d b1\n",
    ];
    let diffs: Vec<String> = gout
        .iter()
        .zip(&rout)
        .filter(|(a, b)| a != b && !allowed.iter().any(|p| a.starts_with(p)))
        .map(|(a, b)| format!("--- go\n{a}--- rust\n{b}"))
        .collect();
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
    // Sanity: the script did work.
    assert!(rout.iter().any(|o| o.contains("{x:2}")), "{rout:?}");
}

/// SIGTERM stops an idle server, which exits zero, logging Go's
/// shutdown messages.
#[test]
// Unix-only: sends signals with kill(2).
#[cfg(unix)]
fn sigterm_stops_idle_server() {
    let mut s = Server::start(&rust_super(), &[]);
    assert_eq!(s.request("GET", "/status", &[], b"").body, b"ok");
    let (status, stderr) = s.signal_and_wait(libc::SIGTERM);
    assert!(status.success(), "{status:?} {stderr}");
    assert_eq!(stderr, "");
    let log = s.log();
    assert!(
        log.contains(r#""msg":"Shutting down","reason":"received terminated signal""#),
        "{log}"
    );
    assert!(log.contains(r#""msg":"Closed""#), "{log}");
}

/// SIGINT during a load (whose objects are already in storage) and with
/// an event stream open: the server ends both, rolls the load back (no
/// commit, no data objects left) and exits zero.
#[test]
// Unix-only: sends signals with kill(2).
#[cfg(unix)]
fn sigint_rolls_back_inflight_load() {
    let s = Server::start(&rust_super(), &[]);
    let created = s.request(
        "POST",
        "/table",
        &[("Accept", "application/json")],
        b"{name:\"t\",object_cap:10::uint64}",
    );
    assert_eq!(created.status, 200, "{created:?}");
    let table_id = {
        let body = String::from_utf8(created.body).unwrap();
        let i = body.find(r#""id":""#).unwrap() + 6;
        body[i..i + 36].to_string()
    };
    let data = s.lake().join(&table_id).join("data");
    // An event stream, which never ends on its own.
    let mut events = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    write!(events, "GET /events HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    // A load whose body is far from done.
    let mut load = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    write!(
        load,
        "POST /table/t/branch/main HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-sup\r\nContent-Length: 100000000\r\n\r\n"
    )
    .unwrap();
    let vals: String = (0..5000).map(|i| format!("{{a:{i}}}\n")).collect();
    load.write_all(vals.as_bytes()).unwrap();
    // Waits for the load to write a data object.
    let start = Instant::now();
    while std::fs::read_dir(&data).map_or(0, |d| d.count()) == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the load wrote no object"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut s = s;
    let (status, stderr) = s.signal_and_wait(libc::SIGINT);
    // Shutdown ended the load and the event stream rather than wait out
    // its deadline for them (Go's httpd.ShutdownTimeout).
    let log = s.log();
    assert!(!log.contains("deadline exceeded"), "{log}");
    assert!(
        log.contains(r#""reason":"received interrupt signal""#),
        "{log}"
    );
    assert!(status.success(), "{status:?} {stderr}");
    assert_eq!(stderr, "");
    // Both connections were ended.
    let mut rest = Vec::new();
    events.read_to_end(&mut rest).unwrap();
    let mut rest = Vec::new();
    let _ = load.read_to_end(&mut rest);
    // Nothing of the load is left.
    let left: Vec<_> = std::fs::read_dir(&data).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
    let tmp = std::mem::replace(&mut s.tmp, tempfile::tempdir().unwrap());
    drop(s);
    let s = Server::start_in(&rust_super(), &[], tmp);
    let r = s.request(
        "POST",
        "/query",
        &[("Accept", "application/x-ndjson")],
        br#"{"query":"from t | count()"}"#,
    );
    assert_eq!(r.status, 200);
    assert_eq!(String::from_utf8(r.body).unwrap(), "0\n");
    let r = s.request(
        "GET",
        "/table/t/branch/main",
        &[("Accept", "application/json")],
        b"",
    );
    let body = String::from_utf8(r.body).unwrap();
    assert!(
        body.contains(r#""commit":"00000000-0000-0000-0000-000000000000""#),
        "{body}"
    );
}

/// A server with table j of `n` rows `{a:1}`, so a self-join of j on a
/// makes n² rows and runs a long time, and the query of that join.
fn join_server(flags: &[&str], n: usize) -> (Server, &'static str) {
    let s = Server::start(&rust_super(), flags);
    let r = s.request("POST", "/table", &[], b"{name:\"j\"}");
    assert_eq!(r.status, 200, "{r:?}");
    let rows: String = (0..n).map(|_| "{a:1}\n").collect();
    let r = s.request("POST", "/table/j/branch/main", &[], rows.as_bytes());
    assert_eq!(r.status, 200, "{r:?}");
    let q = r#"{"query":"select count(*) as c from j as x join j as y on x.a = y.a"}"#;
    (s, q)
}

/// Sends `query` to `/query` on a new connection without waiting for the
/// response, and waits until the server has started running it.
fn start_query(s: &Server, query: &str) -> TcpStream {
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    write!(
        c,
        "POST /query HTTP/1.1\r\nHost: x\r\nAccept: application/x-sup\r\nContent-Length: {}\r\n\r\n{query}",
        query.len()
    )
    .unwrap();
    let start = Instant::now();
    while !s.log().contains(r#""msg":"Running Query""#) {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the query didn't start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    c
}

/// SIGTERM cancels a running query rather than wait for it (Go cancels
/// its request contexts), and its client gets an empty 200, as from Go.
#[test]
// Unix-only: sends signals with kill(2).
#[cfg(unix)]
fn sigterm_cancels_a_running_query() {
    let (mut s, q) = join_server(&["-log.level=debug"], 60_000);
    let mut c = start_query(&s, q);
    let (status, stderr) = s.signal_and_wait(libc::SIGTERM);
    assert!(status.success(), "{status:?} {stderr}");
    let log = s.log();
    assert!(!log.contains("deadline exceeded"), "{log}");
    assert!(
        log.contains(r#""msg":"Error from query","request_id""#)
            && log.contains(r#""error":"context canceled""#),
        "{log}"
    );
    let mut buf = Vec::new();
    c.read_to_end(&mut buf).unwrap();
    let res = parse_response(&buf);
    assert_eq!(res.status, 200, "{res:?}");
    assert!(res.body.is_empty(), "{res:?}");
}

/// A client that goes away while its query is quiet (no results yet)
/// cancels the query, as Go's request context does.
#[test]
fn client_disconnect_cancels_a_quiet_query() {
    let (s, q) = join_server(&["-log.level=debug"], 60_000);
    let c = start_query(&s, q);
    drop(c);
    let start = Instant::now();
    while !s.log().contains(r#""error":"context canceled""#) {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the query wasn't canceled: {}",
            s.log()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The responses in `buf`, a connection's whole output.
fn parse_responses(mut buf: &[u8]) -> Vec<Response> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = std::str::from_utf8(&buf[..end])
            .unwrap()
            .to_ascii_lowercase();
        let len: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |n| n.trim().parse().unwrap());
        out.push(parse_response(&buf[..end + len]));
        buf = &buf[end + len..];
    }
    out
}

/// A body request's first value is about all the service reads of it,
/// as in Go, so a huge (here, never finished) body doesn't hold up the
/// response, and
/// the connection closes after it since the rest is too much to drain.
#[test]
fn unmarshal_reads_only_the_first_value() {
    let s = Server::start(&rust_super(), &[]);
    let c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    // The first value, then a megabyte of others, and then the body
    // stalls with most of it unsent.  (A body that stalls right after
    // the first value gets no response from Go either: its reader reads
    // ahead.)
    let mut body = b"{query:\"values 1\"}\n".to_vec();
    body.extend(b"{x:1}\n".repeat(1 << 18));
    let writer = send_partial_body(
        &c,
        "POST /query HTTP/1.1\r\nHost: x\r\nAccept: application/x-sup\r\n",
        body,
    );
    let mut buf = Vec::new();
    (&c).read_to_end(&mut buf)
        .expect("a response before the body ends");
    writer.join().unwrap();
    let res = parse_response(&buf);
    assert_eq!(res.status, 200, "{res:?}");
    assert_eq!(res.body, b"1\n", "{res:?}");
    assert_eq!(res.header("connection"), Some("close"), "{res:?}");
}

/// Go's net/http keeps a connection after a request whose unread body it
/// could discard (at most 256 KiB), and otherwise says `Connection:
/// close` and closes it.
#[test]
fn unread_bodies_and_keep_alive() {
    let s = Server::start(&rust_super(), &[]);
    let exchange = |reqs: &[u8]| -> Vec<Response> {
        let c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        // The requests go from a thread of their own, whose write errors
        // are ignored: the server may close the connection before it
        // reads them all.
        let mut w = c.try_clone().unwrap();
        let reqs = reqs.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = w.write_all(&reqs);
        });
        let mut buf = Vec::new();
        (&c).read_to_end(&mut buf).unwrap();
        writer.join().unwrap();
        parse_responses(&buf)
    };
    let get = |path: &str, body: &[u8], last: bool| -> Vec<u8> {
        let close = if last { "Connection: close\r\n" } else { "" };
        let mut r = format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\n{close}Content-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        r.extend_from_slice(body);
        r
    };
    let small = vec![b'x'; 1 << 10];
    let big = vec![b'x'; 300 << 10];
    for path in ["/auth/method", "/status"] {
        // A small unread body is drained: both requests are answered.
        let res = exchange(&[get(path, &small, false), get(path, b"", true)].concat());
        assert_eq!(res.len(), 2, "{path} {res:?}");
        assert_eq!(res[0].header("connection"), None, "{path} {res:?}");
        // A big one ends the connection after its response, which says so.
        let res = exchange(&[get(path, &big, false), get(path, b"", true)].concat());
        assert_eq!(res.len(), 1, "{path} {res:?}");
        assert_eq!(res[0].status, 200, "{path} {res:?}");
        assert_eq!(res[0].header("connection"), Some("close"), "{path} {res:?}");
    }
    // A chunked body is drained up to the limit.
    let chunked = |n: usize| -> Vec<u8> {
        let mut r =
            b"GET /auth/method HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        r.extend(format!("{n:x}\r\n").bytes());
        r.extend(vec![b'x'; n]);
        r.extend(b"\r\n0\r\n\r\n");
        r
    };
    let res = exchange(&[chunked(1 << 10), get("/status", b"", true)].concat());
    assert_eq!(res.len(), 2, "{res:?}");
    let res = exchange(&[chunked(300 << 10), get("/status", b"", true)].concat());
    assert_eq!(res.len(), 1, "{res:?}");
    assert_eq!(res[0].header("connection"), Some("close"), "{res:?}");
}

/// Sends a request on `c` with a `Content-Length` far beyond `body`,
/// which is all of the body it sends, and that from a thread of its own
/// whose write errors are ignored: the server stops reading the body
/// when it has what it needs, and may close the connection.
fn send_partial_body(c: &TcpStream, head: &str, body: Vec<u8>) -> std::thread::JoinHandle<()> {
    let mut w = c.try_clone().unwrap();
    write!(w, "{head}Content-Length: 200000000\r\n\r\n").unwrap();
    std::thread::spawn(move || {
        let _ = w.write_all(&body);
    })
}

/// A response the server closes its connection after, with request body
/// it never read, reaches the client whole.  Closing a socket with
/// unread input sends a RST, which discards whatever of the response
/// the kernel hasn't delivered (on Linux, what's still in the server's
/// send queue; on macOS, also what the client hasn't read), so the
/// server shuts down its write side and drains its input for a while
/// before closing, as Go's net/http does (`closeWriteAndWait`).  The
/// response here is megabytes, so some of it is still queued when the
/// server is done writing.
#[test]
fn response_survives_close_with_unread_input() {
    let (s, _) = join_server(&[], 1500);
    let c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let q = r#"{"query":"select x.a from j as x join j as y on x.a = y.a"}"#;
    let mut body = format!("{q}\n").into_bytes();
    body.extend(b"{x:1}\n".repeat(1 << 18));
    let writer = send_partial_body(
        &c,
        "POST /query HTTP/1.1\r\nHost: x\r\nAccept: application/x-sup\r\n",
        body,
    );
    // The client reads slowly, so the response backs up in the server's
    // send queue.
    let mut buf = Vec::new();
    let mut chunk = vec![0; 16 << 10];
    loop {
        std::thread::sleep(Duration::from_millis(2));
        match (&c).read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => panic!("after {} bytes: {e}", buf.len()),
        }
    }
    let res = parse_response(&buf);
    assert_eq!(res.status, 200);
    assert_eq!(res.header("connection"), Some("close"));
    assert_eq!(res.body.len(), 1500 * 1500 * "{a:1}\n".len());
    writer.join().unwrap();
}

/// A body that stalls after its first value, which is all a `/query`
/// reads of it, gets its response, with `Connection: close` (too much is
/// left to drain), and the connection closes.  The body's reader is
/// gone by the response, so the server, not the task that fed the
/// reader, has what's left of the body, even though no more of it comes.
#[test]
fn stalled_body_after_first_value_closes() {
    let s = Server::start(&rust_super(), &[]);
    let c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let writer = send_partial_body(
        &c,
        "POST /query HTTP/1.1\r\nHost: x\r\nAccept: application/x-sup\r\n",
        b"{query:\"values 1\"}\n{x:1}\n".to_vec(),
    );
    writer.join().unwrap();
    let mut buf = Vec::new();
    (&c).read_to_end(&mut buf)
        .expect("the response and the connection's end");
    let res = parse_response(&buf);
    assert_eq!(res.status, 200, "{res:?}");
    assert_eq!(res.body, b"1\n", "{res:?}");
    assert_eq!(res.header("connection"), Some("close"), "{res:?}");
}

/// SIGPIPE doesn't kill the service, as it doesn't Go's.  A client that
/// closes a connection after reading the start of a response (as
/// superdb-client's early close does) resets it when more of the
/// response arrives, and the server's next write to it raises SIGPIPE:
/// hyper writes with writev(2), which can't pass MSG_NOSIGNAL.  `super`
/// leaves SIGPIPE at its default action so `super ... | head` ends
/// quietly, which killed the service mid-test, resetting the client's
/// next request.  That write's timing is a race, so this sends SIGPIPE.
#[test]
// Unix-only: sends signals with kill(2).
#[cfg(unix)]
fn sigpipe_leaves_server_running() {
    let mut s = Server::start(&rust_super(), &[]);
    // SAFETY: kill(2) on the child this test started.
    unsafe {
        libc::kill(s.child.id() as i32, libc::SIGPIPE);
    }
    let r = request(s.port, "GET", "/status", &[], b"")
        .unwrap_or_else(|e| panic!("{e}; server {:?}", s.child.try_wait()));
    assert_eq!(r.status, 200, "{r:?}");
    assert!(s.child.try_wait().unwrap().is_none());
}

/// What an [`http_source`] tells the test.
#[cfg(unix)]
#[derive(Debug, PartialEq)]
enum SourceEvent {
    /// A request arrived (and was answered as far as the source answers).
    Request,
    /// The client closed the connection.
    Closed,
}

/// An HTTP server on 127.0.0.1 for a query to read from that never
/// finishes a response: it reads a request, writes `reply` (a stalled
/// server writes nothing; a trickling one, a response head and the start
/// of a long body), and then waits for the client to close the
/// connection, telling the test of each.
#[cfg(unix)]
fn http_source(reply: &'static [u8]) -> (u16, std::sync::mpsc::Receiver<SourceEvent>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut b = [0u8];
                while !head.ends_with(b"\r\n\r\n") && conn.read(&mut b).is_ok_and(|n| n == 1) {
                    head.push(b[0]);
                }
                let _ = conn.write_all(reply);
                let _ = tx.send(SourceEvent::Request);
                let mut buf = [0u8; 4096];
                while conn.read(&mut buf).is_ok_and(|n| n > 0) {}
                let _ = tx.send(SourceEvent::Closed);
            });
        }
    });
    (port, rx)
}

/// Waits for the next event of a source.  The limit only turns a hang
/// (the bug this guards against) into a failure; no event is expected
/// to take long.
#[cfg(unix)]
fn next_event(rx: &std::sync::mpsc::Receiver<SourceEvent>, what: &str) -> SourceEvent {
    rx.recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| panic!("{what}"))
}

/// Canceling a query stops its HTTP request: its connection closes,
/// whether it waits for a response or reads a body, when its client goes
/// away or the server gets SIGTERM, after which the server exits (its
/// query's threads have ended).  Go closes the connection of a request
/// whose context is canceled.
#[test]
// Unix-only: sends signals with kill(2).
#[cfg(unix)]
fn canceling_a_query_closes_its_http_connection() {
    const TRICKLE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n{a:1}\n{a:";
    for (name, reply) in [("stalled", &b""[..]), ("trickling", TRICKLE)] {
        for sigterm in [false, true] {
            let what = format!(
                "{name} source, canceled by {}",
                if sigterm { "SIGTERM" } else { "disconnect" }
            );
            let (port, events) = http_source(reply);
            let mut s = Server::start(&rust_super(), &[]);
            let q = format!(r#"{{"query":"from 'http://127.0.0.1:{port}/x'"}}"#);
            let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
            write!(
                c,
                "POST /query HTTP/1.1\r\nHost: x\r\nAccept: application/x-sup\r\nContent-Length: {}\r\n\r\n{q}",
                q.len()
            )
            .unwrap();
            assert_eq!(next_event(&events, &what), SourceEvent::Request, "{what}");
            if sigterm {
                // SAFETY: kill(2) on the child this test started.
                unsafe {
                    libc::kill(s.child.id() as i32, libc::SIGTERM);
                }
            } else {
                drop(c);
            }
            assert_eq!(
                next_event(&events, &format!("{what}: the connection stayed open")),
                SourceEvent::Closed,
                "{what}"
            );
            let (status, stderr) = s.signal_and_wait(libc::SIGTERM);
            assert!(status.success(), "{what}: {status:?} {stderr}");
        }
    }
}
