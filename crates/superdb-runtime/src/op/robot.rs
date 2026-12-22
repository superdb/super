//! The robot scan (Go's `runtime/op/robot.go`): `from` with a computed
//! source.  For each value its parent returns, it evaluates its
//! expression to a path or URL and reads that input, then the next.
//!
//! A value that isn't a string, and an HTTP option that's bad or given
//! with a path that isn't an HTTP URL, gives an error value (`from: ...`,
//! on the value) in place of the input's values.  An input that can't be
//! opened or read stops the query with an error, as a file scan's does.
//! In an attached database, a path that names a table reads the table's
//! main branch (unless the scan has HTTP options).

use std::sync::Arc;

use superdb_sio::httpopts;
use superdb_vector::types::Type;
use superdb_vector::{APPLY_NONE, Any, Error as ErrorVec, apply, pick, type_at, value_at};

use crate::bsupio::Pushdown;
use crate::context::Context;
use crate::error::Result;
use crate::exec::Environment;
use crate::expr::BoxEval;
use crate::rungen::DbBuilder;
use crate::vio::{BoxPuller, Puller, VecPuller};

/// The HTTP options of a robot scan, each `None` if absent.
#[derive(Default)]
pub struct HttpOpts {
    pub method: Option<BoxEval>,
    pub headers: Option<BoxEval>,
    pub body: Option<BoxEval>,
}

impl HttpOpts {
    fn any(&self) -> bool {
        self.method.is_some() || self.headers.is_some() || self.body.is_some()
    }
}

/// The values of the HTTP options for the values of the current vector.
#[derive(Default)]
struct OptVecs {
    method: Option<Any>,
    headers: Option<Any>,
    body: Option<Any>,
}

/// Go's `Robot`.
pub struct Robot {
    rctx: Arc<Context>,
    env: Arc<Environment>,
    /// The attached database, which reads a path naming a table.
    db: Option<Arc<dyn DbBuilder>>,
    parent: BoxPuller,
    expr: BoxEval,
    format: String,
    delim: String,
    opts: HttpOpts,
    pushdown: Pushdown,

    /// The paths of the parent's current vector, with the values of
    /// their HTTP options.
    vec: Option<Any>,
    opt_vecs: OptVecs,
    off: u32,
    /// The input being read.
    src: Option<BoxPuller>,
}

impl Robot {
    /// Go's `NewRobot`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        rctx: &Arc<Context>,
        env: Arc<Environment>,
        db: Option<Arc<dyn DbBuilder>>,
        parent: BoxPuller,
        expr: BoxEval,
        format: String,
        delim: String,
        opts: HttpOpts,
        pushdown: Pushdown,
    ) -> Robot {
        Robot {
            rctx: rctx.clone(),
            env,
            db,
            parent,
            expr,
            format,
            delim,
            opts,
            pushdown,
            vec: None,
            opt_vecs: OptVecs::default(),
            off: 0,
            src: None,
        }
    }

    fn reset(&mut self) {
        self.vec = None;
        self.opt_vecs = OptVecs::default();
        self.off = 0;
    }

    /// Go's `nextPuller`: the puller of the next path, or `None` at the
    /// end of the parent.
    fn next_puller(&mut self) -> Result<Option<BoxPuller>> {
        if self.vec.as_ref().is_some_and(|v| self.off >= v.len()) {
            self.reset();
        }
        if self.vec.is_none() && !self.next_vec()? {
            return Ok(None);
        }
        let vec = self.vec.clone().expect("a vector");
        let off = self.off;
        self.off += 1;
        let typ = type_at(&vec, off);
        if *typ.under() != Type::STRING {
            return Ok(Some(
                self.err_on_val("from: non-string input", &pick(&vec, &[off])),
            ));
        }
        let mut b = superdb_vector::scode::Builder::new();
        let (_, body) = value_at(&mut b, &vec, off);
        let path = String::from_utf8_lossy(body).into_owned();
        self.open(&path, off).map(Some)
    }

    /// Go's `nextVec`: pulls the parent's next vector and evaluates the
    /// paths and HTTP options of its values.  Returns false at its end.
    fn next_vec(&mut self) -> Result<bool> {
        let Some(vec) = self.parent.pull(false)? else {
            self.reset();
            return Ok(false);
        };
        let eval = |e: &mut Option<BoxEval>| e.as_mut().map(|e| e.eval(&vec));
        self.opt_vecs = OptVecs {
            method: eval(&mut self.opts.method),
            headers: eval(&mut self.opts.headers),
            body: eval(&mut self.opts.body),
        };
        self.vec = Some(self.expr.eval(&vec));
        self.off = 0;
        Ok(true)
    }

    /// Go's `errOnVal`: a puller of an error value wrapping `vec` with
    /// `msg`.
    fn err_on_val(&self, msg: &str, vec: &Any) -> BoxPuller {
        let sctx = &self.rctx.sctx;
        let mut f = |vecs: &[Any]| Some(ErrorVec::new_wrapped(sctx, msg, &vecs[0]).into());
        let out = apply(APPLY_NONE, &mut f, vec![vec.clone()]).expect("an error vector");
        Box::new(VecPuller::new(vec![out]))
    }

    /// Go's `open`: opens `path`, the path of the value in `slot` of the
    /// current vector.
    fn open(&mut self, path: &str, slot: u32) -> Result<BoxPuller> {
        if let Some(db) = &self.db
            && !self.opts.any()
            && let Some(p) = db.open_table(path)
        {
            return p;
        }
        let mut format = self.format.as_str();
        if format.is_empty() {
            format = superdb_sio::anyio::read_format_from_path(path);
        }
        // Go's environment's DefaultFormat, which the robot falls back
        // to next, is always empty.
        let vec = self.vec.clone().expect("a vector");
        if !self.delim.is_empty() && !format.is_empty() && format != "csv" {
            return Ok(self.err_on_val("from: delim requires format csv", &pick(&vec, &[slot])));
        }
        if self.opts.any() {
            let format = format.to_string();
            return self.open_http(path, &format, slot);
        }
        self.env
            .open_pushdown(&self.rctx, path, format, &self.delim, &self.pushdown)
    }

    /// Go's `openHTTP`: opens `path` with the HTTP options of the value in
    /// `slot` of the current vector.
    fn open_http(&mut self, path: &str, format: &str, slot: u32) -> Result<BoxPuller> {
        let vec = self.vec.clone().expect("a vector");
        if !is_http_url(path) {
            return Ok(self.err_on_val(
                "from: method, headers, and body require an http or https URL",
                &pick(&vec, &[slot]),
            ));
        }
        let mut method = String::new();
        if let Some(v) = &self.opt_vecs.method {
            match option_value(v, slot).and_then(|val| httpopts::http_method(&val)) {
                Ok(m) => method = m,
                Err(e) => return Ok(self.err_on_val(&format!("from: {e}"), &pick(v, &[slot]))),
            }
        }
        let mut headers = None;
        if let Some(v) = &self.opt_vecs.headers {
            match option_value(v, slot).and_then(|val| httpopts::http_headers(&val)) {
                Ok(h) => headers = h,
                Err(e) => return Ok(self.err_on_val(&format!("from: {e}"), &pick(v, &[slot]))),
            }
        }
        let mut body = None;
        if let Some(v) = &self.opt_vecs.body {
            match option_value(v, slot).and_then(|val| httpopts::http_body(&val)) {
                Ok(b) => body = b,
                Err(e) => return Ok(self.err_on_val(&format!("from: {e}"), &pick(v, &[slot]))),
            }
        }
        self.env.open_http(
            &self.rctx,
            path,
            format,
            &self.delim,
            &method,
            headers.as_ref(),
            body.as_deref(),
            &self.pushdown,
        )
    }
}

/// The value in `slot` of an option's vector.
fn option_value(vec: &Any, slot: u32) -> std::result::Result<superdb::Value, String> {
    superdb_vector::to_value(vec, slot).map_err(|e| e.to_string())
}

/// Whether `path` parses as a URL with scheme http or https (Go's
/// `url.Parse` and its scheme, which Go lowercases).
fn is_http_url(path: &str) -> bool {
    let Some((scheme, _)) = path.split_once(':') else {
        return false;
    };
    let valid = scheme
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && scheme
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c));
    valid
        && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && superdb_sio::uri::Url::parse(path).is_ok()
}

impl Puller for Robot {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.reset();
            let mut res = Ok(None);
            if let Some(mut src) = self.src.take() {
                res = src.pull(true);
            }
            let parent = self.parent.pull(true);
            res?;
            parent?;
            return Ok(None);
        }
        loop {
            self.rctx.err()?;
            if self.src.is_none() {
                let src = self.next_puller()?;
                if src.is_none() {
                    return Ok(None);
                }
                self.src = src;
            }
            let src = self.src.as_mut().expect("a source");
            match src.pull(false) {
                Ok(Some(vec)) => return Ok(Some(vec)),
                Ok(None) => {
                    let mut src = self.src.take().expect("a source");
                    src.pull(true)?;
                }
                Err(e) => {
                    self.src = None;
                    return Err(e);
                }
            }
        }
    }
}
