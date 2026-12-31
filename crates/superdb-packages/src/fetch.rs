use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use superdb_runtime::context::Context;
use superdb_runtime::http;

use crate::path::{join_slash, local_slash_path, write_file};
use crate::source::{Source, is_hex};
use crate::{Result, quote};

const GITHUB_API: &str = "https://api.github.com";
const MAX_FILES: usize = 10_000;
/// Bounds the size of a download and of the files extracted from it.
const MAX_BYTES: u64 = 64 << 20;

/// Bounds the decompressed size of a repository archive, as a multiple of the
/// limit on its download, since all of it is decompressed to find a package.
const MAX_EXPANSION: u64 = 16;
/// What to escape in an element of a URL's path.
const PATH_ELEMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

#[derive(Clone, Debug)]
pub struct Fetcher {
    api_url: String,
    /// If not empty, authenticates requests (e.g., to read a private
    /// repository or to raise GitHub's rate limit).
    token: String,
}

impl Fetcher {
    pub fn new(api_url: &str, token: &str) -> Fetcher {
        Fetcher {
            api_url: api_url.trim_end_matches('/').to_string() + "/",
            token: token.to_string(),
        }
    }

    /// Returns a fetcher authenticated by `$GITHUB_TOKEN`, if it's set.
    pub fn from_env() -> Fetcher {
        Fetcher::new(
            GITHUB_API,
            &std::env::var("GITHUB_TOKEN").unwrap_or_default(),
        )
    }

    /// Writes the files of the remote package at `src` into the directory
    /// `dst`, which must exist, and returns the commit or revision fetched.
    pub(crate) fn fetch(&self, ctx: &Arc<Context>, src: &Source, dst: &Path) -> Result<String> {
        match src {
            Source::GitHub {
                owner,
                repo,
                subdir,
                git_ref,
            } => {
                let git_ref = if git_ref.is_empty() { "HEAD" } else { git_ref };
                let url = self.url(&["repos", owner, repo, "commits", git_ref]);
                let mut sha = String::new();
                self.get(ctx, &url, "application/vnd.github.sha")?
                    .take(1024)
                    .read_to_string(&mut sha)
                    .map_err(|e| e.to_string())?;
                let sha = sha.trim();
                if !is_hex(sha) {
                    return Err(format!("unexpected commit SHA {} for {src}", quote(sha)));
                }
                let url = self.url(&["repos", owner, repo, "tarball", sha]);
                let body = self.get(ctx, &url, "application/vnd.github+json")?;
                extract_tarball(body, subdir, dst, MAX_BYTES).map_err(|e| format!("{src}: {e}"))?;
                Ok(sha.to_string())
            }
            Source::Gist { id, rev } => self.fetch_gist(ctx, src, id, rev, dst),
            Source::Local(_) => Err(format!("{src} is not a remote package source")),
        }
    }

    fn url(&self, elems: &[&str]) -> String {
        let elems: Vec<String> = elems
            .iter()
            .map(|e| utf8_percent_encode(e, PATH_ELEMENT).to_string())
            .collect();
        self.api_url.clone() + &elems.join("/")
    }

    fn get(&self, ctx: &Arc<Context>, url: &str, accept: &str) -> Result<Box<dyn Read + Send>> {
        let mut headers = vec![
            ("Accept".to_string(), vec![accept.to_string()]),
            (
                "X-GitHub-Api-Version".to_string(),
                vec!["2022-11-28".to_string()],
            ),
            // GitHub refuses a request without one.
            ("User-Agent".to_string(), vec!["super".to_string()]),
        ];
        // The token is sent only to the API and not, e.g., to the URL of a
        // truncated Gist file.
        if !self.token.is_empty() && url.starts_with(&self.api_url) {
            headers.push((
                "Authorization".to_string(),
                vec![format!("Bearer {}", self.token)],
            ));
        }
        let headers = headers.into_iter().collect();
        let resp = http::send(
            Some(ctx),
            &http::Request {
                url,
                method: "GET",
                headers: Some(&headers),
                body: None,
            },
        )?;
        if resp.status != 200 {
            #[derive(Deserialize)]
            struct Body {
                message: String,
            }
            let status = resp.status_text;
            return Err(match serde_json::from_reader(resp.body.take(1024)) {
                Ok(Body { message }) if !message.is_empty() => {
                    format!("GET {url}: {status}: {message}")
                }
                _ => format!("GET {url}: {status}"),
            });
        }
        Ok(resp.body)
    }

    fn fetch_gist(
        &self,
        ctx: &Arc<Context>,
        src: &Source,
        id: &str,
        rev: &str,
        dst: &Path,
    ) -> Result<String> {
        let mut elems = vec!["gists", id];
        elems.extend((!rev.is_empty()).then_some(rev));
        let body = self.get(ctx, &self.url(&elems), "application/vnd.github+json")?;
        let gist: Gist = serde_json::from_slice(&read_all(body)?)
            .map_err(|e| format!("{src}: malformed response: {e}"))?;
        if gist.files.len() > MAX_FILES {
            return Err(format!("{src} has more than {MAX_FILES} files"));
        }
        for (key, file) in gist.files {
            let name = if file.filename.is_empty() {
                key
            } else {
                file.filename
            };
            if name.contains('/') || !local_slash_path(&name) {
                return Err(format!("{src} has invalid file name {}", quote(&name)));
            }
            let content = if file.truncated {
                read_all(self.get(ctx, &file.raw_url, "*/*")?)?
            } else {
                file.content.into_bytes()
            };
            write_file(&join_slash(dst, &name), &mut content.as_slice())?;
        }
        let latest = gist.history.into_iter().next().unwrap_or_default().version;
        Ok(if rev.is_empty() {
            latest
        } else {
            rev.to_string()
        })
    }
}

#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
struct Gist {
    files: BTreeMap<String, GistFile>,
    history: Vec<GistRevision>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct GistFile {
    filename: String,
    content: String,
    truncated: bool,
    raw_url: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct GistRevision {
    version: String,
}

fn read_all(r: impl Read) -> Result<Vec<u8>> {
    let mut b = Vec::new();
    LimitedReader::new(r, "download", MAX_BYTES)
        .read_to_end(&mut b)
        .map_err(|e| e.to_string())?;
    Ok(b)
}

/// Reads from `r` and fails once it has read more than `max` bytes.
struct LimitedReader<R> {
    r: R,
    what: &'static str,
    max: u64,
    n: u64,
}

impl<R> LimitedReader<R> {
    fn new(r: R, what: &'static str, max: u64) -> LimitedReader<R> {
        LimitedReader { r, what, max, n: 0 }
    }
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.r.read(buf)?;
        self.n += n as u64;
        if self.n > self.max {
            return Err(io::Error::other(format!(
                "{} exceeds {} bytes",
                self.what, self.max
            )));
        }
        Ok(n)
    }
}

/// Writes the regular files under `subdir` of the top-level directory of the
/// gzipped tar archive `r` into `dst`.  Other kinds of files, such as symbolic
/// links, are skipped.
fn extract_tarball(r: impl Read, subdir: &str, dst: &Path, max_bytes: u64) -> Result<()> {
    let gz = flate2::read::MultiGzDecoder::new(LimitedReader::new(r, "download", max_bytes));
    let tar = LimitedReader::new(gz, "decompressed archive", max_bytes * MAX_EXPANSION);
    let mut archive = tar::Archive::new(tar);
    let (mut nfiles, mut total) = (0, 0);
    for entry in archive.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(error_chain)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let full = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let clean = superdb_sio::uri::clean(&full);
        let invalid = || format!("archive has invalid file name {}", quote(&full));
        if !local_slash_path(&clean) {
            return Err(invalid());
        }
        // Strip the top-level directory (e.g., owner-repo-sha).
        let Some((_, mut name)) = clean.split_once('/') else {
            continue;
        };
        if !subdir.is_empty() {
            match name.strip_prefix(subdir).and_then(|n| n.strip_prefix('/')) {
                Some(n) => name = n,
                None => continue,
            }
        }
        nfiles += 1;
        if nfiles > MAX_FILES {
            return Err(format!("archive has more than {MAX_FILES} files"));
        }
        total += entry.size();
        if total > max_bytes {
            return Err(format!("archive exceeds {max_bytes} bytes"));
        }
        write_file(&join_slash(dst, name), &mut entry)?;
    }
    match (nfiles, subdir) {
        (0, "") => Err("no files found".into()),
        (0, _) => Err(format!("no files found in directory {subdir}")),
        _ => Ok(()),
    }
}

/// The message of an error of the tar crate, which holds its cause in its
/// source.
fn error_chain(e: io::Error) -> String {
    let mut msg = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(e) = source {
        msg = e.to_string();
        source = e.source();
    }
    msg
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    use super::*;
    use crate::testutil::{ctx, installer, manifest, read};
    use crate::{Entry, GetOptions};

    type Routes = Vec<(String, Vec<u8>)>;

    /// An HTTP server of `routes`, by path, that records its requests until
    /// the test ends.
    struct Server {
        url: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    fn serve(routes: impl FnOnce(&str) -> Routes) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let routes = routes(&url);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut head = String::new();
                let mut r = BufReader::new(conn.try_clone().unwrap());
                while !head.ends_with("\r\n\r\n") {
                    if r.read_line(&mut head).unwrap() == 0 {
                        break;
                    }
                }
                let path = head.split(' ').nth(1).unwrap_or_default();
                let (status, body) = match routes.iter().find(|(p, _)| p == path) {
                    Some((_, body)) => ("200 OK", body.as_slice()),
                    None => ("404 Not Found", &br#"{"message":"No such thing"}"#[..]),
                };
                seen.lock().unwrap().push(head.to_lowercase());
                write!(
                    conn,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                conn.write_all(body).unwrap();
            }
        });
        Server { url, requests }
    }

    fn tarball(files: &[(&str, &[u8])]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut w = tar::Builder::new(gz);
        for (name, content) in files {
            let mut h = tar::Header::new_gnu();
            // Set the name directly since set_path refuses "..".
            h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            h.set_size(content.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            w.append(&h, *content).unwrap();
        }
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        w.append_link(&mut h, "o-r-abc/link", "/etc/passwd")
            .unwrap();
        w.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn github() {
        const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
        let archive = tarball(&[
            ("o-r-0123456/README.md", b""),
            (
                "o-r-0123456/pkgs/geo/package.sup",
                manifest("geo", "2.0.0").as_bytes(),
            ),
            ("o-r-0123456/pkgs/geo/src/geo.spq", b"const A = 1"),
            ("o-r-0123456/pkgs/geography/x", b""),
        ]);
        let srv = serve(|_| {
            vec![
                ("/repos/o/r/commits/release%2F2".into(), SHA.into()),
                (format!("/repos/o/r/tarball/{SHA}"), archive),
            ]
        });
        let (_dir, mut inst) = installer();
        inst.fetcher = Fetcher::new(&srv.url, "secret");
        let source = "github.com/o/r/pkgs/geo@release/2";
        let e = inst.get(&ctx(), source, &GetOptions::default()).unwrap();
        let path = inst.cache.dir().join("geo").join("2.0.0");
        assert_eq!(
            e,
            Entry {
                name: "geo".into(),
                version: "2.0.0".into(),
                source: source.into(),
                path: path.to_str().unwrap().into(),
                sha: SHA.into(),
                fetched: e.fetched,
                linked: false,
            }
        );
        assert_eq!(read(path.join("src/geo.spq")), "const A = 1");
        let requests = srv.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("accept: application/vnd.github.sha\r\n"));
        for r in requests {
            assert!(r.contains("authorization: bearer secret\r\n"), "{r}");
        }
        let err = inst
            .get(&ctx(), "github.com/o/missing", &GetOptions::default())
            .unwrap_err();
        assert!(err.contains("404 Not Found: No such thing"), "{err}");
    }

    #[test]
    fn gist() {
        // Another server has the truncated file, and doesn't get the token.
        let raw = serve(|_| vec![("/raw/geo.spq".into(), "const A = 1".into())]);
        let raw_url = format!("{}/raw/geo.spq", raw.url);
        let gist = |evil: &str| {
            serde_json::json!({
                "files": {
                    "package.sup": {
                        "filename": "package.sup",
                        "content": r#"{name:"acme.com/geo",version:"1.0.0",scripts:["geo.spq"]}"#,
                    },
                    "geo.spq": {"filename": "geo.spq", "truncated": true, "raw_url": raw_url},
                    "x": {"filename": evil, "content": ""},
                },
                "history": [{"version": "beef"}, {"version": "abcd"}],
            })
            .to_string()
            .into_bytes()
        };
        let srv = serve(|_| {
            vec![
                ("/gists/abc".into(), gist("x")),
                ("/gists/abc/ff".into(), gist("../evil")),
            ]
        });
        let (_dir, mut inst) = installer();
        inst.fetcher = Fetcher::new(&srv.url, "secret");
        let e = inst
            .get(
                &ctx(),
                "gist.github.com/someone/abc",
                &GetOptions::default(),
            )
            .unwrap();
        assert_eq!(
            (e.sha.as_str(), &*e.source),
            ("beef", "gist.github.com/abc")
        );
        assert_eq!(read(Path::new(&e.path).join("geo.spq")), "const A = 1");
        assert!(srv.requests.lock().unwrap()[0].contains("bearer secret"));
        assert!(!raw.requests.lock().unwrap()[0].contains("authorization"));
        let err = inst
            .get(&ctx(), "gist.github.com/abc@ff", &GetOptions::default())
            .unwrap_err();
        assert!(err.contains(r#"invalid file name "../evil""#), "{err}");
    }

    #[test]
    fn tarball_limits() {
        let extract = |files: &[(&str, &[u8])], subdir: &str, max: u64| {
            let dst = tempfile::tempdir().unwrap();
            let res = extract_tarball(tarball(files).as_slice(), subdir, dst.path(), max);
            assert!(dst.path().join("link").symlink_metadata().is_err());
            res.map(|()| read(dst.path().join("a.spq")))
        };
        assert_eq!(
            extract(&[("top/../../evil", b"x")], "", MAX_BYTES),
            Err(r#"archive has invalid file name "top/../../evil""#.into())
        );
        // The last of duplicate files wins.
        assert_eq!(
            extract(
                &[("top/a.spq", b"first"), ("top/a.spq", b"second")],
                "",
                MAX_BYTES
            ),
            Ok("second".into())
        );
        assert_eq!(
            extract(&[("top/a.spq", b"")], "sub", MAX_BYTES),
            Err("no files found in directory sub".into())
        );
        // Compresses to less than the limit.
        assert_eq!(
            extract(&[("top/a.spq", &[0; 4096])], "", 1024),
            Err("archive exceeds 1024 bytes".into())
        );
        assert_eq!(
            extract(
                &[("top/big", &[0; 32768]), ("top/sub/a.spq", b"")],
                "sub",
                1024
            ),
            Err("decompressed archive exceeds 16384 bytes".into())
        );
        // Incompressible.  The file is skipped since it's not in a top-level
        // directory, so only the size of the download is checked.
        let mut x = 1u32;
        let big: Vec<u8> = std::iter::repeat_with(|| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .take(16384)
        .collect();
        assert_eq!(
            extract(&[("big", &big)], "", 1024),
            Err("download exceeds 1024 bytes".into())
        );
    }
}
