//! A timing of the parts of the output path, not a pass/fail test: loading
//! a BSUP file's vectors, turning them into values, and each writer.  Run
//! it with
//!
//!   OUTPUT_BENCH_FILE=f.bsup cargo test --release -p super \
//!       --test output_bench -- --ignored --nocapture

use std::sync::Arc;
use std::time::{Duration, Instant};

use superdb::Context;
use superdb::bsup::{Frame, FrameIter, ReadAt, Seekable};
use superdb_sio::anyio::{self, WriterOpts};
use superdb_vector::loader::FrameLoader;
use superdb_vector::projection::Projection;
use superdb_vector::{Any, scode::Builder, to_values, value_at};

fn load(sctx: &Context, path: &str) -> Vec<Any> {
    let b = Arc::new(std::fs::read(path).expect("read"));
    let r: Arc<dyn ReadAt> = b;
    let mut s = Seekable::new(r);
    let mut out = Vec::new();
    let all = Projection::all();
    while let Some(frame) = s.next_frame().expect("frame") {
        if let Frame::Column(c) = frame {
            out.push(
                FrameLoader::new(sctx, c)
                    .expect("loader")
                    .load(&all)
                    .expect("load"),
            );
        }
    }
    out
}

/// A sampling profiler for the timed parts: with `OUTPUT_BENCH_PROFILE`
/// set to a directory, each part's samples (SIGPROF every millisecond of
/// CPU time, stacks walked by frame pointers, so build with
/// `RUSTFLAGS="-C force-frame-pointers=yes"`) go to a file there named
/// for the part, one stack of hex addresses per line, after a line with
/// the address the executable is loaded at.  `perf` needs privileges this
/// isn't given on shared machines.  Linux on x86-64 only (it reads the
/// registers of the signal's context and /proc/self/maps); elsewhere
/// the parts are timed but not profiled.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod prof {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const DEPTH: usize = 48;
    const SAMPLES: usize = 200_000;
    static mut BUF: [[usize; DEPTH]; SAMPLES] = [[0; DEPTH]; SAMPLES];
    static N: AtomicUsize = AtomicUsize::new(0);
    static ON: AtomicBool = AtomicBool::new(false);

    extern "C" fn handler(_: libc::c_int, _: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        if !ON.load(Ordering::Relaxed) {
            return;
        }
        let i = N.fetch_add(1, Ordering::Relaxed);
        if i >= SAMPLES {
            return;
        }
        // SAFETY: the kernel passes a ucontext_t; each sample slot is
        // written by one handler only (fetch_add hands out the index),
        // and the frame walk reads only addresses inside the thread's
        // stack, checked against the stack pointer and a bound.
        unsafe {
            let uc = &*(ctx as *const libc::ucontext_t);
            let pc = uc.uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
            let sp = uc.uc_mcontext.gregs[libc::REG_RSP as usize] as usize;
            let mut fp = uc.uc_mcontext.gregs[libc::REG_RBP as usize] as usize;
            let slot = &mut *std::ptr::addr_of_mut!(BUF[i]);
            slot[0] = pc;
            let mut d = 1;
            while d < DEPTH && fp >= sp && fp < sp + (8 << 20) && fp.is_multiple_of(8) {
                let next = *(fp as *const usize);
                let ret = *((fp + 8) as *const usize);
                slot[d] = ret;
                d += 1;
                if next <= fp {
                    break;
                }
                fp = next;
            }
        }
    }

    pub fn start() {
        // SAFETY: installs a signal handler and an interval timer, as
        // their man pages describe.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigaction(libc::SIGPROF, &sa, std::ptr::null_mut());
            let t = libc::itimerval {
                it_interval: libc::timeval {
                    tv_sec: 0,
                    tv_usec: 1000,
                },
                it_value: libc::timeval {
                    tv_sec: 0,
                    tv_usec: 1000,
                },
            };
            libc::setitimer(libc::ITIMER_PROF, &t, std::ptr::null_mut());
        }
        N.store(0, Ordering::SeqCst);
        ON.store(true, Ordering::SeqCst);
    }

    pub fn stop(path: &std::path::Path) {
        ON.store(false, Ordering::SeqCst);
        let n = N.load(Ordering::SeqCst).min(SAMPLES);
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let exe = std::env::current_exe().unwrap();
        let base = maps
            .lines()
            .find(|l| l.ends_with(exe.to_str().unwrap()))
            .and_then(|l| l.split('-').next())
            .map(|a| usize::from_str_radix(a, 16).unwrap())
            .unwrap();
        let mut out = format!("{base:x} {}\n", exe.display());
        // SAFETY: sampling is off, so no handler writes BUF.
        let buf = unsafe { &mut *std::ptr::addr_of_mut!(BUF) };
        for slot in buf.iter_mut().take(n) {
            for a in slot.iter().take_while(|a| **a != 0) {
                out.push_str(&format!("{a:x} "));
            }
            out.push('\n');
            slot.fill(0);
        }
        std::fs::write(path, out).unwrap();
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
mod prof {
    pub fn start() {
        eprintln!("OUTPUT_BENCH_PROFILE: profiling is for Linux on x86-64 only");
    }

    pub fn stop(_: &std::path::Path) {}
}

fn best(name: &str, mut f: impl FnMut()) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..3 {
        let start = Instant::now();
        f();
        best = best.min(start.elapsed());
    }
    if let Some(dir) = std::env::var_os("OUTPUT_BENCH_PROFILE") {
        prof::start();
        f();
        prof::stop(&std::path::Path::new(&dir).join(name.replace(' ', "_")));
    }
    best
}

#[test]
#[ignore = "a benchmark; run with --ignored --nocapture"]
fn output_parts() {
    let Some(path) = std::env::var_os("OUTPUT_BENCH_FILE") else {
        return;
    };
    let path = path.to_str().unwrap().to_string();
    let sctx = Context::new();
    let t = best("load", || {
        load(&Context::new(), &path);
    });
    let vecs = load(&sctx, &path);
    let n: u32 = vecs.iter().map(|v| v.len()).sum();
    println!("{path}: {n} values in {} vectors", vecs.len());
    println!("load:            {t:>10.3?}");
    let t = best("value_at", || {
        let mut b = Builder::new();
        let mut total = 0;
        for v in &vecs {
            for slot in 0..v.len() {
                total += value_at(&mut b, v, slot).1.len();
            }
        }
        std::hint::black_box(total);
    });
    println!("value_at:        {t:>10.3?}");
    let t = best("to_values", || {
        for v in &vecs {
            std::hint::black_box(to_values(v).expect("values"));
        }
    });
    println!("to_values:       {t:>10.3?}");
    let vals: Vec<_> = vecs.iter().map(|v| to_values(v).expect("values")).collect();
    for fmt in ["bsup", "sup", "json", "csv"] {
        let t = best(&format!("write {fmt}"), || {
            let opts = WriterOpts {
                format: fmt.into(),
                ..WriterOpts::default()
            };
            let mut w = anyio::new_writer(&sctx, std::io::sink(), &opts).expect("writer");
            for v in &vals {
                if w.write_batch(v).is_err() {
                    break;
                }
            }
            let _ = w.close();
        });
        println!("write {fmt:<5}      {t:>10.3?}");
    }
}
