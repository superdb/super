//! `cargo xtask bench`: time and memory of `super` binaries on a fixed
//! set of workloads (RUST-DEV-PLAN.md, "Performance tracking"; results
//! in port/notes/memory.md).
//!
//! Each workload runs on each binary `--runs` times, interleaved, and
//! the table gives the median wall time, user and system CPU, and peak
//! RSS (from `wait4`'s rusage), with each one's spread across runs.
//! Peak live heap comes from a separate run: for a Rust binary built
//! with `--features heap-stats` (`--heap`), the counting allocator's
//! peak; for Go, the largest heap at the start of a GC cycle that
//! GODEBUG=gctrace=1 reports (live data plus garbage not yet collected,
//! so an upper bound on its live peak).
//!
//! The data is generated in `--data` on the first run: the 5M-row
//! `{k,s,v}` set as BSUP, JSON, Parquet and Arrow (written by the
//! generating `super`), the same rows and a wider table as Parquet in
//! DuckDB's shape (122,880-row groups, Snappy, dictionary pages, no
//! Arrow schema; written here with arrow-rs, as DuckDB isn't needed),
//! and the GitHub events file given by `--events` as BSUP, JSON and SUP.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use arrow_array::{
    ArrayRef, BooleanArray, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray,
    TimestampMicrosecondArray,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use clap::Args;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;

#[derive(Args)]
pub struct BenchArgs {
    /// Run only workloads whose name contains one of these.
    filters: Vec<String>,
    /// Where the data is (generated there if missing).  [default:
    /// ~/.cache/super-bench]
    #[arg(long, value_name = "DIR")]
    data: Option<PathBuf>,
    /// A Rust super binary to measure, as NAME=PATH (repeatable).
    /// [default: rust=target/release/super]
    #[arg(long, value_name = "NAME=PATH")]
    rust: Vec<String>,
    /// A Rust binary built with `--features heap-stats` for the peak
    /// live heap, as NAME=PATH (repeatable).
    #[arg(long, value_name = "NAME=PATH")]
    heap: Vec<String>,
    /// Go's super.  [default: $SUPER; omitted if unset]
    #[arg(long = "go", value_name = "PATH")]
    go: Option<PathBuf>,
    /// Extra environment for a binary, as NAME:VAR=VALUE (repeatable),
    /// e.g. to try allocator settings.
    #[arg(long, value_name = "NAME:VAR=VALUE")]
    env: Vec<String>,
    /// Runs of each workload per binary.
    #[arg(long, default_value_t = 3)]
    runs: usize,
    /// Wait before each workload until the 1-minute load average is
    /// below this (0: don't wait).
    #[arg(long, default_value_t = 0.0)]
    max_load: f64,
    /// The GitHub events data (BSUP) to copy in.  [default:
    /// ~/lwbench/e100k.bsup]
    #[arg(long, value_name = "FILE")]
    events: Option<PathBuf>,
    /// Also write each run as a TSV line to this file.
    #[arg(long, value_name = "FILE")]
    raw: Option<PathBuf>,
    /// List the workloads and exit.
    #[arg(long)]
    list: bool,
    /// Generate the data and exit (how bench runs generation, in a child
    /// process, so its own peak RSS stays small: a child's peak RSS
    /// counts the RSS it had when forked).
    #[arg(long, hide = true)]
    generate_only: bool,
}

struct Bin {
    name: String,
    path: PathBuf,
    go: bool,
    env: Vec<(String, String)>,
}

/// A workload: a shell command line run with `$SUPER` set to the binary
/// under test, in the data directory, after an optional setup command
/// (not measured) run with the same binary.
struct Workload {
    name: &'static str,
    setup: Option<&'static str>,
    cmd: &'static str,
    needs: &'static [&'static str],
}

fn workloads() -> Vec<Workload> {
    let w = |name, needs, cmd| Workload {
        name,
        setup: None,
        cmd,
        needs,
    };
    let lake_setup = "rm -rf lake home && mkdir home && HOME=$PWD/home $SUPER db init -q lake \
                      && HOME=$PWD/home $SUPER db -attach lake create -q p";
    let lake_loaded = "rm -rf lake home && mkdir home && HOME=$PWD/home $SUPER db init -q lake \
                       && HOME=$PWD/home $SUPER db -attach lake create -q p \
                       && HOME=$PWD/home $SUPER db -attach lake load -q -use p g.bsup";
    vec![
        w("startup", &[], "$SUPER -s -c 'values 1' >/dev/null"),
        // DuckDB-shaped Parquet.
        w(
            "duck-pass",
            &["duck.parquet"],
            "$SUPER -f bsup -c pass duck.parquet >/dev/null",
        ),
        w(
            "duck-count-by-s",
            &["duck.parquet"],
            "$SUPER -s -c 'count() by s' duck.parquet >/dev/null",
        ),
        w(
            "duckwide-pass",
            &["duckwide.parquet"],
            "$SUPER -f bsup -c pass duckwide.parquet >/dev/null",
        ),
        w(
            "duckwide-sum-by",
            &["duckwide.parquet"],
            "$SUPER -s -c 'sum(price) by category' duckwide.parquet >/dev/null",
        ),
        // Parquet and Arrow written by super.
        w(
            "pq-pass",
            &["g.parquet"],
            "$SUPER -f bsup -c pass g.parquet >/dev/null",
        ),
        w(
            "pq-count-by-s",
            &["g.parquet"],
            "$SUPER -s -c 'count() by s' g.parquet >/dev/null",
        ),
        w(
            "arrows-pass",
            &["g.arrows"],
            "$SUPER -f bsup -c pass g.arrows >/dev/null",
        ),
        w(
            "to-parquet",
            &["g.bsup"],
            "$SUPER -f parquet -o out.parquet -c pass g.bsup",
        ),
        // GitHub events.
        w(
            "e100k-bsup-pass",
            &["e100k.bsup"],
            "$SUPER -f bsup -c pass e100k.bsup >/dev/null",
        ),
        w(
            "e100k-bsup-count-by",
            &["e100k.bsup"],
            "$SUPER -s -c 'count() by repo.name' e100k.bsup >/dev/null",
        ),
        w(
            "e100k-json-to-bsup",
            &["e100k.json"],
            "$SUPER -f bsup -c pass e100k.json >/dev/null",
        ),
        w(
            "e100k-sup-to-bsup",
            &["e100k.sup"],
            "$SUPER -f bsup -c pass e100k.sup >/dev/null",
        ),
        w(
            "e100k-bsup-to-json",
            &["e100k.bsup"],
            "$SUPER -j -c pass e100k.bsup >/dev/null",
        ),
        w(
            "e100k-sort",
            &["e100k.bsup"],
            "$SUPER -f bsup -c 'sort created_at' e100k.bsup >/dev/null",
        ),
        // The 5M-row set.
        w(
            "g-bsup-pass",
            &["g.bsup"],
            "$SUPER -f bsup -c pass g.bsup >/dev/null",
        ),
        w(
            "g-json-to-bsup",
            &["g.json"],
            "$SUPER -f bsup -c pass g.json >/dev/null",
        ),
        w(
            "g-count-by-k",
            &["g.bsup"],
            "$SUPER -s -c 'count() by k' g.bsup >/dev/null",
        ),
        w(
            "g-count-by-v",
            &["g.bsup"],
            "$SUPER -f bsup -c 'count() by v' g.bsup >/dev/null",
        ),
        w(
            "g-sort",
            &["g.bsup"],
            "$SUPER -f bsup -c 'sort s, v' g.bsup >/dev/null",
        ),
        w(
            "g-sort-spill",
            &["g.bsup"],
            "$SUPER -sortmem 64MiB -f bsup -c 'sort -r s, v' g.bsup >/dev/null",
        ),
        // A database on a temp lake, with a temp HOME.
        Workload {
            name: "db-load",
            setup: Some(lake_setup),
            cmd: "HOME=$PWD/home $SUPER db -attach lake load -q -use p g.bsup",
            needs: &["g.bsup"],
        },
        Workload {
            name: "db-count-by-s",
            setup: Some(lake_loaded),
            cmd: "HOME=$PWD/home $SUPER db -attach lake -s -c 'from p | count() by s' >/dev/null",
            needs: &["g.bsup"],
        },
        Workload {
            name: "db-sort",
            setup: Some(lake_loaded),
            cmd: "HOME=$PWD/home $SUPER db -attach lake -f bsup -c 'from p | sort v' >/dev/null",
            needs: &["g.bsup"],
        },
    ]
}

pub fn bench(args: BenchArgs) -> Result<(), String> {
    let all = workloads();
    let selected: Vec<&Workload> = all
        .iter()
        .filter(|w| args.filters.is_empty() || args.filters.iter().any(|f| w.name.contains(f)))
        .collect();
    if args.list {
        for w in &selected {
            println!("{}\t{}", w.name, w.cmd);
        }
        return Ok(());
    }
    let home = PathBuf::from(std::env::var("HOME").map_err(|_| "HOME not set")?);
    let data = args
        .data
        .clone()
        .unwrap_or_else(|| home.join(".cache/super-bench"));
    let go = args
        .go
        .clone()
        .or_else(|| std::env::var_os("SUPER").map(PathBuf::from));
    let mut bins = Vec::new();
    if let Some(go) = &go {
        bins.push(Bin {
            name: "go".into(),
            path: abs(go)?,
            go: true,
            env: vec![],
        });
    }
    let rust = if args.rust.is_empty() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/super");
        vec![format!("rust={}", p.display())]
    } else {
        args.rust.clone()
    };
    for r in &rust {
        let (name, path) = name_path(r)?;
        bins.push(Bin {
            name,
            path: abs(&path)?,
            go: false,
            env: vec![],
        });
    }
    let mut heaps = Vec::new();
    for h in &args.heap {
        let (name, path) = name_path(h)?;
        heaps.push(Bin {
            name,
            path: abs(&path)?,
            go: false,
            env: vec![],
        });
    }
    for e in &args.env {
        let (name, kv) = e
            .split_once(':')
            .ok_or_else(|| format!("--env {e}: want NAME:VAR=VALUE"))?;
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| format!("--env {e}: want NAME:VAR=VALUE"))?;
        for b in bins
            .iter_mut()
            .chain(heaps.iter_mut())
            .filter(|b| b.name == name)
        {
            b.env.push((k.into(), v.into()));
        }
    }
    // Go first, if there, generates the data, so it doesn't depend on
    // the binary under test.
    let gen_bin = bins[0].path.clone();
    let events = args
        .events
        .clone()
        .unwrap_or_else(|| home.join("lwbench/e100k.bsup"));
    fs::create_dir_all(&data).map_err(|e| format!("{}: {e}", data.display()))?;
    let data = abs(&data)?;
    if args.generate_only {
        return generate(&data, &gen_bin, &events);
    }
    let st = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
        .args(std::env::args_os().skip(1))
        .arg("--generate-only")
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("generating data failed".into());
    }

    let mut raw = match &args.raw {
        Some(p) => Some(fs::File::create(p).map_err(|e| format!("{}: {e}", p.display()))?),
        None => None,
    };
    let work = tempfile::Builder::new()
        .prefix("super-bench-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    // Symlink the data into the work directory, so outputs and lakes
    // land in a temp dir.
    for ent in fs::read_dir(&data).map_err(|e| e.to_string())? {
        let ent = ent.map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(ent.path(), work.path().join(ent.file_name()))
            .map_err(|e| e.to_string())?;
    }
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    // The floor under every peak RSS: what a child inherits from this
    // process.
    let floor = shell(work.path(), Path::new("true"), &[], "true", false)?.maxrss;
    println!(
        "# super bench: {} runs, {} CPUs, data {}, RSS floor {:.0} MB",
        args.runs,
        cpus,
        data.display(),
        floor as f64 / 1e6
    );
    let mut table = String::new();
    let mut header = "| workload | binary | wall s | user s | sys s | peak RSS MB |".to_string();
    let heap_col = !heaps.is_empty() || bins.iter().any(|b| b.go);
    if heap_col {
        header.push_str(" peak heap MB |");
    }
    let _ = writeln!(table, "{header}");
    let _ = writeln!(table, "|{}", "---|".repeat(header.matches('|').count() - 1));
    for w in &selected {
        if let Some(missing) = w.needs.iter().find(|f| !data.join(f).exists()) {
            eprintln!("skipping {}: no {missing}", w.name);
            continue;
        }
        wait_for_quiet(args.max_load);
        let load = loadavg();
        let mut runs: Vec<Vec<Run>> = bins.iter().map(|_| Vec::new()).collect();
        for _ in 0..args.runs {
            for (i, b) in bins.iter().enumerate() {
                if let Some(setup) = w.setup {
                    shell(work.path(), &b.path, &b.env, setup, false)?;
                }
                let r = shell(work.path(), &b.path, &b.env, w.cmd, false)?;
                if let Some(f) = raw.as_mut() {
                    use std::io::Write;
                    let _ = writeln!(
                        f,
                        "{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{}\t{load:.2}",
                        w.name, b.name, r.wall, r.user, r.sys, r.maxrss
                    );
                }
                runs[i].push(r);
            }
        }
        for (b, rs) in bins.iter().zip(&runs) {
            let mut row = format!(
                "| {} | {} | {} | {} | {} | {} |",
                w.name,
                b.name,
                stat(rs.iter().map(|r| r.wall), 1.0, 2),
                stat(rs.iter().map(|r| r.user), 1.0, 2),
                stat(rs.iter().map(|r| r.sys), 1.0, 2),
                stat(rs.iter().map(|r| r.maxrss as f64), 1e-6, 0),
            );
            if heap_col {
                let heap = if b.go {
                    if let Some(setup) = w.setup {
                        shell(work.path(), &b.path, &b.env, setup, false)?;
                    }
                    shell(work.path(), &b.path, &b.env, w.cmd, true)?.heap
                } else {
                    None
                };
                match heap {
                    Some(h) => {
                        let _ = write!(row, " {:.0} |", h as f64 / 1e6);
                    }
                    None => row.push_str(" |"),
                }
            }
            println!("{row}");
            let _ = writeln!(table, "{row}");
        }
        for h in &heaps {
            if let Some(setup) = w.setup {
                shell(work.path(), &h.path, &h.env, setup, false)?;
            }
            let r = shell(work.path(), &h.path, &h.env, w.cmd, true)?;
            let row = format!(
                "| {} | {} (heap-stats) | | | | {:.0} | {} |",
                w.name,
                h.name,
                r.maxrss as f64 / 1e6,
                r.heap
                    .map_or(String::new(), |h| format!("{:.0}", h as f64 / 1e6)),
            );
            println!("{row}");
            let _ = writeln!(table, "{row}");
        }
        let after = loadavg();
        if after > 1.5 || load > 1.5 {
            println!(
                "# {}: load average {load:.2} before, {after:.2} after",
                w.name
            );
        }
    }
    println!("\n{table}");
    Ok(())
}

struct Run {
    wall: f64,
    user: f64,
    sys: f64,
    /// Bytes.
    maxrss: u64,
    heap: Option<u64>,
}

/// Runs `cmd` with sh in `dir`, with `$SUPER` set to `bin`, and returns
/// its rusage.  With `heap`, it also measures the peak live heap.
fn shell(
    dir: &Path,
    bin: &Path,
    env: &[(String, String)],
    cmd: &str,
    heap: bool,
) -> Result<Run, String> {
    let stats = dir.join(".heap-stats");
    let _ = fs::remove_file(&stats);
    let gctrace = dir.join(".gctrace");
    let mut c = Command::new("sh");
    // A Go binary's gctrace goes to its stderr; route the workload's
    // stderr to a file to parse it.
    let full = if heap {
        format!("exec 2>{}; {cmd}", gctrace.display())
    } else {
        cmd.to_string()
    };
    c.arg("-c").arg(&full).current_dir(dir).env("SUPER", bin);
    c.stdin(Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    if heap {
        c.env("SUPER_HEAP_STATS", &stats)
            .env("GODEBUG", "gctrace=1");
    }
    let start = Instant::now();
    let child = c.spawn().map_err(|e| format!("sh: {e}"))?;
    let pid = child.id() as libc::pid_t;
    let mut status = 0;
    // SAFETY: rusage is plain data; wait4 fills it for our own child.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::wait4(pid, &mut status, 0, &mut ru) };
    let wall = start.elapsed().as_secs_f64();
    if rc < 0 {
        return Err(format!("wait4: {}", std::io::Error::last_os_error()));
    }
    if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0 {
        let msg = fs::read_to_string(&gctrace).unwrap_or_default();
        return Err(format!(
            "{} failed (status {status}): {cmd}\n{}",
            bin.display(),
            msg.lines()
                .filter(|l| !l.starts_with("gc "))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    // ru_maxrss is the largest of the children's (the shell's and
    // super's): kilobytes on Linux, bytes on macOS.
    let maxrss = if cfg!(target_os = "macos") {
        ru.ru_maxrss as u64
    } else {
        ru.ru_maxrss as u64 * 1024
    };
    let heap = if !heap {
        None
    } else if let Ok(s) = fs::read_to_string(&stats) {
        s.split_whitespace().nth(1).and_then(|n| n.parse().ok())
    } else {
        go_heap_peak(&fs::read_to_string(&gctrace).unwrap_or_default())
    };
    Ok(Run {
        wall,
        user: tv(ru.ru_utime),
        sys: tv(ru.ru_stime),
        maxrss,
        heap,
    })
}

/// The largest heap at the start of a GC cycle in gctrace output
/// ("gc 3 @0.1s 2%: ... 4->5->1 MB, ..."), in bytes.  A run too short to
/// collect gives None.
fn go_heap_peak(trace: &str) -> Option<u64> {
    trace
        .lines()
        .filter(|l| l.starts_with("gc "))
        .filter_map(|l| {
            let arrows = l.split_whitespace().find(|f| f.contains("->"))?;
            let first = arrows.split("->").next()?;
            first.parse::<f64>().ok()
        })
        .map(|mb| (mb * 1024.0 * 1024.0) as u64)
        .max()
}

/// "median (spread)" with spread as (max-min)/median, scaled.
fn stat(xs: impl Iterator<Item = f64>, scale: f64, prec: usize) -> String {
    let mut v: Vec<f64> = xs.map(|x| x * scale).collect();
    v.sort_by(|a, b| a.total_cmp(b));
    let med = v[v.len() / 2];
    if v.len() < 2 || med == 0.0 {
        return format!("{med:.prec$}");
    }
    let spread = (v[v.len() - 1] - v[0]) / med * 100.0;
    format!("{med:.prec$} ±{spread:.0}%")
}

fn loadavg() -> f64 {
    let mut l = [0f64; 1];
    // SAFETY: getloadavg writes at most one value.
    if unsafe { libc::getloadavg(l.as_mut_ptr(), 1) } == 1 {
        l[0]
    } else {
        0.0
    }
}

/// Waits until the load average is below `max` (polling, as a
/// benchmark harness, not a test).
fn wait_for_quiet(max: f64) {
    if max <= 0.0 {
        return;
    }
    let mut said = false;
    while loadavg() >= max {
        if !said {
            eprintln!(
                "waiting for load average {:.2} to drop below {max}",
                loadavg()
            );
            said = true;
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
}

fn name_path(s: &str) -> Result<(String, PathBuf), String> {
    let (n, p) = s
        .split_once('=')
        .ok_or_else(|| format!("{s}: want NAME=PATH"))?;
    Ok((n.into(), p.into()))
}

fn abs(p: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()))
}

const ROWS: u64 = 5_000_000;

fn generate(data: &Path, sup: &Path, events: &Path) -> Result<(), String> {
    let run = |cmd: &str| -> Result<(), String> {
        eprintln!("generating: {cmd}");
        let st = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(data)
            .env("SUPER", sup)
            .status()
            .map_err(|e| e.to_string())?;
        if st.success() {
            Ok(())
        } else {
            Err(format!("generating data failed: {cmd}"))
        }
    };
    let have = |f: &str| data.join(f).exists();
    if !have("g.bsup") {
        let mut n = String::with_capacity(40 << 20);
        for i in 1..=ROWS {
            let _ = writeln!(n, "{i}");
        }
        fs::write(data.join("n.txt"), n).map_err(|e| e.to_string())?;
        run(
            "$SUPER -i line -f bsup -o g.bsup -c \"values this::int64 | values {k:this%100000, s:f'key{this%1000}', v:this}\" n.txt && rm n.txt",
        )?;
    }
    for (f, flags) in [
        ("g.json", "-f json"),
        ("g.parquet", "-f parquet"),
        ("g.arrows", "-f arrows"),
    ] {
        if !have(f) {
            run(&format!(
                "$SUPER {flags} -o {f}.tmp g.bsup && mv {f}.tmp {f}"
            ))?;
        }
    }
    if !have("duck.parquet") {
        eprintln!("generating: duck.parquet");
        write_duck_kvs(&data.join("duck.parquet"))?;
    }
    if !have("duckwide.parquet") {
        eprintln!("generating: duckwide.parquet");
        write_duck_wide(&data.join("duckwide.parquet"))?;
    }
    if !have("e100k.bsup") {
        if events.exists() {
            fs::copy(events, data.join("e100k.bsup"))
                .map_err(|e| format!("{}: {e}", events.display()))?;
        } else {
            eprintln!("no {}: skipping the events workloads", events.display());
        }
    }
    if have("e100k.bsup") {
        for (f, flags) in [("e100k.json", "-j"), ("e100k.sup", "-s")] {
            if !have(f) {
                run(&format!(
                    "$SUPER {flags} -o {f}.tmp e100k.bsup && mv {f}.tmp {f}"
                ))?;
            }
        }
    }
    Ok(())
}

/// DuckDB's row group size.
const DUCK_ROW_GROUP: usize = 122_880;

fn duck_props() -> WriterProperties {
    WriterProperties::builder()
        .set_max_row_group_row_count(Some(DUCK_ROW_GROUP))
        .set_compression(Compression::SNAPPY)
        .set_dictionary_enabled(true)
        .build()
}

fn write_batches(
    path: &Path,
    schema: Arc<Schema>,
    mut batch: impl FnMut(u64, usize) -> Vec<ArrayRef>,
) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
    // DuckDB doesn't store an Arrow schema.
    let opts = parquet::arrow::arrow_writer::ArrowWriterOptions::new()
        .with_properties(duck_props())
        .with_skip_arrow_metadata(true);
    let mut w =
        ArrowWriter::try_new_with_options(f, schema.clone(), opts).map_err(|e| e.to_string())?;
    let step = DUCK_ROW_GROUP / 4;
    let mut start = 0;
    while start < ROWS {
        let n = step.min((ROWS - start) as usize);
        let b = RecordBatch::try_new(schema.clone(), batch(start, n)).map_err(|e| e.to_string())?;
        w.write(&b).map_err(|e| e.to_string())?;
        start += n as u64;
    }
    w.close().map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// The 5M `{k,s,v}` rows of g.bsup in DuckDB's shape.
fn write_duck_kvs(path: &Path) -> Result<(), String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, true),
        Field::new("s", DataType::Utf8, true),
        Field::new("v", DataType::Int64, true),
    ]));
    write_batches(path, schema, |start, n| {
        let vs = (start + 1..=start + n as u64).map(|v| v as i64);
        vec![
            Arc::new(Int64Array::from_iter_values(
                vs.clone().map(|v| v % 100_000),
            )),
            Arc::new(StringArray::from_iter_values(
                vs.clone().map(|v| format!("key{}", v % 1000)),
            )),
            Arc::new(Int64Array::from_iter_values(vs)),
        ]
    })
}

/// A wider table of the kind DuckDB exports: 5M rows of ids,
/// timestamps, strings of several lengths and cardinalities, floats,
/// booleans and a nullable column.
fn write_duck_wide(path: &Path) -> Result<(), String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, true),
        Field::new("ts", DataType::Timestamp(TimeUnit::Microsecond, None), true),
        Field::new("category", DataType::Utf8, true),
        Field::new("name", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, true),
        Field::new("price", DataType::Float64, true),
        Field::new("qty", DataType::Int32, true),
        Field::new("flag", DataType::Boolean, true),
        Field::new("parent", DataType::Int64, true),
        Field::new("note", DataType::Utf8, true),
    ]));
    write_batches(path, schema, |start, n| {
        // xorshift, seeded by row, so the file is the same every time.
        let rnd = |i: u64, salt: u64| {
            let mut x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let rows = start..start + n as u64;
        vec![
            Arc::new(Int64Array::from_iter_values(rows.clone().map(|i| i as i64))),
            Arc::new(TimestampMicrosecondArray::from_iter_values(
                rows.clone()
                    .map(|i| 1_700_000_000_000_000 + i as i64 * 1_000_003),
            )),
            Arc::new(StringArray::from_iter_values(
                rows.clone().map(|i| format!("category-{}", rnd(i, 1) % 50)),
            )),
            Arc::new(StringArray::from_iter_values(
                rows.clone().map(|i| format!("name-{:016x}", rnd(i, 2))),
            )),
            Arc::new(StringArray::from_iter_values(rows.clone().map(|i| {
                format!(
                    "https://example.com/repos/{}/issues/{}?page={}",
                    rnd(i, 3) % 20_000,
                    rnd(i, 4) % 1_000,
                    i % 10
                )
            }))),
            Arc::new(Float64Array::from_iter_values(
                rows.clone().map(|i| (rnd(i, 5) % 100_000) as f64 / 100.0),
            )),
            Arc::new(Int32Array::from_iter_values(
                rows.clone().map(|i| (rnd(i, 6) % 100) as i32),
            )),
            Arc::new(BooleanArray::from_iter(
                rows.clone().map(|i| Some(rnd(i, 7) % 3 == 0)),
            )),
            Arc::new(Int64Array::from_iter(rows.clone().map(|i| {
                let r = rnd(i, 8);
                (r % 4 != 0).then_some((r % 1_000_000) as i64)
            }))),
            Arc::new(StringArray::from_iter(rows.map(|i| {
                let r = rnd(i, 9);
                (r % 5 == 0).then(|| "lorem ipsum dolor sit amet ".repeat((r % 8) as usize + 1))
            }))),
        ]
    })
}
