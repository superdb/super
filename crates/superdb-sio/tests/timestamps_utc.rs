//! Timestamps written to Arrow IPC streams and Parquet say they're UTC,
//! so other readers (DuckDB, pyarrow) see a timestamp with a time zone,
//! as they did with files from Go's `super`.

use std::sync::Arc;

use arrow_schema::{DataType, Schema, TimeUnit};
use superdb::Context;
use superdb_sio::anyio::{self, WriterOpts};

const INPUT: &str = "type arrow_timestamp_s = timestamp
type arrow_timestamp_ms = timestamp
type arrow_timestamp_us = timestamp
{ns:1970-01-02T00:00:00.5Z,s:1970-01-02T00:00:00Z::arrow_timestamp_s,ms:1970-01-02T00:00:00.5Z::arrow_timestamp_ms,us:1970-01-02T00:00:00.5Z::arrow_timestamp_us}
";

fn write(format: &str) -> Vec<u8> {
    let sctx = Context::new();
    let mut r = superdb::sup::Reader::new(&sctx, INPUT.as_bytes());
    let mut out = Vec::new();
    let opts = WriterOpts {
        format: format.into(),
        ..WriterOpts::default()
    };
    let mut w = anyio::new_writer(&sctx, &mut out, &opts).unwrap();
    while let Some(v) = r.read().unwrap() {
        w.write(&v).unwrap();
    }
    w.close().unwrap();
    drop(w);
    out
}

fn fields(schema: &Schema) -> Vec<(String, DataType)> {
    schema
        .fields()
        .iter()
        .map(|f| (f.name().clone(), f.data_type().clone()))
        .collect()
}

fn utc(u: TimeUnit) -> DataType {
    DataType::Timestamp(u, Some(Arc::from("UTC")))
}

#[test]
fn arrow_timestamps_are_utc() {
    let bytes = write("arrows");
    let r = arrow_ipc::reader::StreamReader::try_new(&bytes[..], None).unwrap();
    assert_eq!(
        fields(&r.schema()),
        vec![
            ("ns".into(), utc(TimeUnit::Nanosecond)),
            ("s".into(), utc(TimeUnit::Second)),
            ("ms".into(), utc(TimeUnit::Millisecond)),
            ("us".into(), utc(TimeUnit::Microsecond)),
        ]
    );
}

#[test]
fn parquet_timestamps_are_utc() {
    let bytes = bytes::Bytes::from(write("parquet"));
    let b = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes).unwrap();
    // Parquet has no seconds: they're written as milliseconds, multiplied.
    assert_eq!(
        fields(b.schema()),
        vec![
            ("ns".into(), utc(TimeUnit::Nanosecond)),
            ("s".into(), utc(TimeUnit::Millisecond)),
            ("ms".into(), utc(TimeUnit::Millisecond)),
            ("us".into(), utc(TimeUnit::Microsecond)),
        ]
    );
    // The Parquet schema says so too, whatever the Arrow schema kept in
    // the file's metadata says (DuckDB reads only this one).
    let mut text = Vec::new();
    parquet::schema::printer::print_schema(&mut text, b.metadata().file_metadata().schema());
    let text = String::from_utf8(text).unwrap();
    let stamps: Vec<&str> = text.lines().filter(|l| l.contains("TIMESTAMP(")).collect();
    assert_eq!(stamps.len(), 4, "{text}");
    assert!(
        stamps.iter().all(|l| l.contains(",true)")),
        "a timestamp not adjusted to UTC:\n{text}"
    );
    let batch = b.build().unwrap().next().unwrap().unwrap();
    let s = batch
        .column(1)
        .as_any()
        .downcast_ref::<arrow_array::TimestampMillisecondArray>()
        .unwrap();
    assert_eq!(s.value(0), 86_400_000);
}
