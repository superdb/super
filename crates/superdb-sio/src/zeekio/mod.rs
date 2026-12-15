//! Zeek TSV logs (Go's `sio/zeekio`).
//!
//! | Rust module | Go source |
//! |-------------|-----------|
//! | `reader`    | `sio/zeekio/{reader,parser,builder}.go` |
//! | `writer`    | `sio/zeekio/{writer,format,types}.go` |
//! | `escape`    | `sio/zeekio/escape.go` |
//! | `time`      | `sio/zeekio/time.go` |

mod escape;
mod reader;
mod time;
mod writer;

pub use reader::{MAX_LINE_SIZE, Reader};
pub use writer::{Writer, zeek_type};
