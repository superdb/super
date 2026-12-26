//! The Parquet and Arrow IPC readers on corrupt input: mutations of valid
//! files (bit flips, overwritten runs, truncations, cut and repeated
//! spans) must read to values or an error, never panic or hang.  Parquet
//! is read on one thread and on four (alternate cases), so a panic on the
//! query thread and on a decoding thread are both covered.
//!
//! Two kinds of test per format: random mutations (400 cases per format,
//! 4,000 with SUPER_TEST_SCALE=full, 100 with quick, or FUZZ_CASES), and a
//! sweep of every byte of the metadata, each changed three ways in each of
//! five files (with quick, one way in one file).  FUZZ_TIMEOUT sets the
//! seconds a read may take before it's a hang (60); FUZZ_ERRORS prints the
//! errors seen.

use std::sync::mpsc;
use std::time::Duration;

use superdb::Context;
use superdb_sio::anyio::{self, Input, ReaderOpts, WriterOpts};

/// A small deterministic PRNG (xorshift64*), so failures reproduce.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Record `j` of a seed file of `format` of the `kind`-th type.  (Parquet
/// has no unions.)
fn record(format: &str, kind: usize, j: i64) -> String {
    match kind {
        0 => format!("{{a:{j},s:\"k{}\",f:{}.5}}", j % 7, j / 3),
        1 => format!(
            "{{a:[{j},{}],m:map{{\"{j}\":{}}},r:{{x:{}::int8,y:null::(string|null)}}}}",
            j + 1,
            j % 3 == 0,
            j % 100
        ),
        2 => format!(
            "{{t:1970-01-01T00:00:{:02}Z,b:0x{:04x},u:{}}}",
            j % 60,
            j,
            if j % 5 == 0 {
                "null::(int64|null)".to_string()
            } else {
                format!("{j}::(int64|null)")
            }
        ),
        3 => format!(
            "{{u:{},e:\"{}\"::enum(x,y,z),n:[[{j}],[{j},{j}]],l:[{{p:{j}}}]}}",
            if format == "parquet" {
                format!("\"s{j}\"")
            } else if j % 2 == 0 {
                format!("{j}::(int64|string)")
            } else {
                format!("\"s{j}\"::(int64|string)")
            },
            ["x", "y", "z"][j as usize % 3],
        ),
        _ => format!(
            "{{v:\"{}\",i:{}::int32,w:{}::uint16,x:{j}.25::float32}}",
            "v".repeat(j as usize % 40),
            j * 7,
            j % 65536
        ),
    }
}

/// The kinds of seed records ([`record`]).
const KINDS: usize = 5;

/// The records per seed: several Parquet row groups (of 1,024 rows) and
/// Arrow batches.
const RECORDS: i64 = 2500;

/// Valid files of `format`, one per kind of record.
fn seeds(format: &'static str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for kind in 0..KINDS {
        let text: String = (0..RECORDS)
            .map(|j| record(format, kind, j) + "\n")
            .collect();
        let sctx = Context::new();
        let mut r = superdb::sup::Reader::new(&sctx, text.as_bytes());
        let mut buf = Vec::new();
        {
            let opts = WriterOpts {
                format: format.into(),
                ..WriterOpts::default()
            };
            let mut w = anyio::new_writer(&sctx, &mut buf, &opts).unwrap();
            while let Some(v) = r.read().unwrap() {
                w.write(&v).unwrap();
            }
            w.close().unwrap();
        }
        // Each must read back.
        for threads in [1, 4] {
            assert_eq!(
                read(buf.clone(), format, threads),
                Ok((RECORDS as usize, None))
            );
        }
        out.push(buf);
    }
    out
}

/// A place to mutate: anywhere, or (more often) where the metadata is,
/// in a file's first and last 1 KB (Parquet's footer, the Arrow schema
/// and first batch's header).
fn place(rng: &mut Rng, len: usize) -> usize {
    match rng.below(3) {
        0 => rng.below(len),
        1 => rng.below(len.min(1024)),
        _ => len - 1 - rng.below(len.min(1024)),
    }
}

fn mutate(rng: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut b = seed.to_vec();
    for _ in 0..rng.below(4) + 1 {
        let len = b.len();
        if len < 8 {
            break;
        }
        match rng.below(6) {
            0 => {
                let i = place(rng, len);
                b[i] ^= 1 << rng.below(8);
            }
            1 => {
                let i = place(rng, len);
                let n = rng.below(16).min(len - i);
                let v = rng.next() as u8;
                b[i..i + n].fill(v);
            }
            2 => b.truncate(rng.below(len)),
            3 => {
                let i = place(rng, len);
                let n = rng.below(64).min(len - i);
                b.drain(i..i + n);
            }
            4 => {
                let i = rng.below(len);
                let n = rng.below(64).min(len - i);
                let span = b[i..i + n].to_vec();
                b.splice(i..i, span);
            }
            _ => {
                // A little-endian word at a random place: lengths and
                // offsets in metadata.
                let i = place(rng, len).min(len - 4);
                let v = [0u32, 1, 0x7fff_ffff, 0xffff_ffff, rng.next() as u32][rng.below(5)];
                let end = (i + 4).min(len);
                b[i..end].copy_from_slice(&v.to_le_bytes()[..end - i]);
            }
        }
    }
    b
}

/// Reads `data` as `format` (Parquet on `threads` threads) on another
/// thread: the number of values read
/// and the error that ended the read, if any, or (as an error) the panic
/// message.  A read that doesn't end in a minute is a hang.
fn read(
    data: Vec<u8>,
    format: &'static str,
    threads: usize,
) -> Result<(usize, Option<String>), String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(|| {
            let sctx = Context::new();
            let opts = ReaderOpts {
                format: format.into(),
                parquet_readers: threads,
                ..ReaderOpts::default()
            };
            let mut r = match anyio::new_reader(&sctx, Input::from_bytes(data), &opts) {
                Ok(r) => r,
                Err(e) => return (0, Some(e.to_string())),
            };
            let mut n = 0;
            loop {
                match r.read() {
                    Ok(Some(_)) => n += 1,
                    Ok(None) => return (n, None),
                    Err(e) => {
                        // A read after an error gives the error again.
                        let again = r.read().err().map(|e| e.to_string());
                        assert_eq!(
                            again.as_deref(),
                            Some(e.to_string().as_str()),
                            "read after an error"
                        );
                        return (n, Some(e.to_string()));
                    }
                }
            }
        });
        let _ = tx.send(r.map_err(|p| {
            p.downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default()
        }));
    });
    let secs = std::env::var("FUZZ_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(msg)) => Err(format!("panic: {msg}")),
        Err(_) => Err("hang".into()),
    }
}

fn fuzz(format: &'static str, seed: u64) {
    let seeds = seeds(format);
    let mut rng = Rng(seed);
    let n = std::env::var("FUZZ_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(superdb_testutil::scaled3(100, 400, 4000));
    let cases = (0..n).map(|i| {
        (
            format!("case {i}"),
            mutate(&mut rng, &seeds[i % seeds.len()]),
        )
    });
    run(format, cases);
}

/// Reads `cases` on 8 threads, failing on any panic or hang.  Parquet is
/// read on one thread for even cases, four for odd.  Each case is made when
/// it's read, since all of them together take gigabytes.
fn run(format: &'static str, cases: impl Iterator<Item = (String, Vec<u8>)> + Send) {
    let failures = std::sync::Mutex::new(Vec::new());
    let errors = std::sync::Mutex::new(std::collections::BTreeMap::<String, usize>::new());
    let cases = std::sync::Mutex::new((0..).zip(cases).fuse());
    let total = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                loop {
                    let Some((i, (name, c))) = cases.lock().unwrap().next() else {
                        break;
                    };
                    total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    match read(c, format, if i % 2 == 0 { 1 } else { 4 }) {
                        Err(e) => failures.lock().unwrap().push(format!("{name}: {e}")),
                        Ok((_, Some(e))) => {
                            let e: String = e.chars().take(50).collect();
                            *errors.lock().unwrap().entry(e).or_insert(0) += 1
                        }
                        Ok(_) => {}
                    }
                }
            });
        }
    });
    if std::env::var("FUZZ_ERRORS").is_ok() {
        eprintln!("{format}: {:#?}", errors.lock().unwrap());
    }
    let mut failures = failures.into_inner().unwrap();
    failures.sort();
    assert!(
        failures.is_empty(),
        "{format}: {} of {} cases failed: {:#?}",
        failures.len(),
        total.into_inner(),
        &failures[..failures.len().min(10)]
    );
}

#[test]
fn corrupt_parquet() {
    fuzz("parquet", 0x9a4e_f022_0001);
}

#[test]
fn corrupt_arrows() {
    fuzz("arrows", 0xa770_f022_0002);
}

/// Every byte of each seed's metadata regions (its first and last KB,
/// and for Arrow the header of each message), changed a few ways.  At the
/// quick scale, each place is changed one way in one of the seeds: their
/// metadata is laid out alike.
fn sweep(format: &'static str) {
    let quick = superdb_testutil::scale() == superdb_testutil::Scale::Quick;
    let seeds = seeds(format);
    let changes = [|b: u8| b.wrapping_add(1), |b: u8| b ^ 0x80, |_| 0xff];
    let mut cases = Vec::new();
    for (k, seed) in seeds.iter().enumerate() {
        let len = seed.len();
        let mut places: Vec<usize> = (0..len.min(1024))
            .chain(len.saturating_sub(1024)..len)
            .collect();
        if format == "arrows" {
            // Each message starts with a continuation marker.
            for (i, w) in seed.windows(4).enumerate() {
                if w == [0xff; 4] {
                    places.extend(i..(i + 512).min(len));
                }
            }
        }
        places.sort();
        places.dedup();
        for &i in &places {
            if quick && i % KINDS != k {
                continue;
            }
            for t in 0..changes.len() {
                if quick && i / KINDS % 3 != t {
                    continue;
                }
                cases.push((k, i, t));
            }
        }
    }
    let cases = cases.into_iter().map(|(k, i, t)| {
        let mut b = seeds[k].clone();
        b[i] = changes[t](b[i]);
        (format!("seed {k} byte {i} change {t}"), b)
    });
    run(format, cases);
}

#[test]
fn corrupt_parquet_metadata() {
    sweep("parquet");
}

#[test]
fn corrupt_arrows_metadata() {
    sweep("arrows");
}
