//! The standard I/O engine (Go's `storage.StdioEngine`).

use std::io::{self, Read, Write};

use super::{Engine, Info, Reader, Uri, Writer};
use crate::error::{Error, Result};

/// Go's `errStdioNotSupport`, which is not `ErrNotSupported`.
fn not_supported() -> Error {
    Error::other("method not supported with stdio source")
}

/// The engine for `stdio:stdin`, `stdio:stdout` and `stdio:stderr`.
#[derive(Debug, Default)]
pub struct StdioEngine;

impl StdioEngine {
    /// Returns the standard I/O engine (Go's `NewStdioEngine`).
    pub fn new() -> StdioEngine {
        StdioEngine
    }
}

/// The URI path and text of a standard I/O URI.
fn stdio_parts(uri: &Uri) -> Result<(&str, &str)> {
    match uri {
        Uri::Stdio { path, uri } => Ok((path, uri)),
        _ => Err(Error::other(format!("not a stdio URI: {uri}"))),
    }
}

impl Engine for StdioEngine {
    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>> {
        let (path, text) = stdio_parts(uri)?;
        Uri::stdio_input(path, text).map_err(Error::other)?;
        // Go wraps os.Stdin so that closing the reader leaves standard input
        // open; dropping this one does the same.
        Ok(Box::new(Stdin))
    }

    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>> {
        let (path, _) = stdio_parts(uri)?;
        Ok(match Uri::stdio_output(path).map_err(Error::other)? {
            true => Box::new(Stdout(Box::new(io::stderr()))),
            false => Box::new(Stdout(Box::new(io::stdout()))),
        })
    }

    fn put_if_not_exists(&self, _: &Uri, _: &[u8]) -> Result<()> {
        Err(not_supported())
    }

    fn delete(&self, _: &Uri) -> Result<()> {
        Err(not_supported())
    }

    fn delete_by_prefix(&self, _: &Uri) -> Result<()> {
        Err(not_supported())
    }

    fn exists(&self, _: &Uri) -> Result<bool> {
        Ok(true)
    }

    fn size(&self, _: &Uri) -> Result<u64> {
        Err(not_supported())
    }

    fn list(&self, _: &Uri) -> Result<Vec<Info>> {
        Err(not_supported())
    }
}

/// Standard input as a [`Reader`], which can't read at an offset.
struct Stdin;

impl Read for Stdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Rust's buffered stdin would wait to fill its buffer even for an
        // empty read; Go's returns at once.
        if buf.is_empty() {
            return Ok(0);
        }
        io::stdin().read(buf)
    }
}

impl Reader for Stdin {}

/// Standard output or error as a [`Writer`].  Closing flushes it (Go
/// returns `os.Stdout` itself, whose `Close` closes the descriptor).
struct Stdout(Box<dyn Write + Send>);

impl Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Writer for Stdout {
    fn close(mut self: Box<Self>) -> Result<()> {
        self.0.flush().map_err(|e| Error::other(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Go's TestStdinGetReturnsWorkingReaderAfterClose.
    #[test]
    fn stdin_survives_close() {
        let e = StdioEngine::new();
        let u = Uri::parse("stdio:stdin").unwrap();
        drop(e.get(&u).unwrap());
        let mut r = e.get(&u).unwrap();
        assert_eq!(r.read(&mut []).unwrap(), 0);
    }

    #[test]
    fn errors_as_go() {
        let e = StdioEngine::new();
        let u = |s| Uri::parse(s).unwrap();
        assert_eq!(
            e.get(&u("stdio:///x")).err().unwrap().to_string(),
            r#"cannot read from "stdio:///x""#
        );
        assert_eq!(
            e.put(&u("stdio:///x")).err().unwrap().to_string(),
            "cannot write to '/x'"
        );
        assert_eq!(
            e.delete(&u("stdio:stdout")).unwrap_err().to_string(),
            "method not supported with stdio source"
        );
        assert!(e.exists(&u("stdio:stdout")).unwrap());
    }
}
