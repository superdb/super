//! Readers and writers of SuperDB's I/O formats (port of Go's `sio`
//! packages).  One module per format; so far, [`jsonio`].

pub mod jsonio;
pub mod sonic;
