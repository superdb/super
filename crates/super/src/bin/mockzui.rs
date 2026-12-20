//! `mockzui`, a port of Go's `cmd/mockzui`, for testing only.  It
//! simulates the way Zui launches the database service: it starts
//! `super db serve` (found on PATH) with the read end of a pipe as
//! `-brimfd`, writes the service's pid to `-pidfile`, and waits, holding
//! the pipe's write end open.  When mockzui dies, the pipe closes and the
//! service shuts down (`service/ztests/orphaned-by-zui.yaml`).
//!
//! Like gentoken, the ztests run it from `super`'s directory on PATH,
//! where cargo puts it.

#[cfg(unix)]
fn main() {
    unix::main()
}

/// Zui's launch passes the service a pipe as an inherited fd, which only
/// Unix has (the ztest that runs mockzui is Unix-only too).
#[cfg(not(unix))]
fn main() {
    eprintln!("mockzui: Unix only");
    std::process::exit(2);
}

#[cfg(unix)]
mod unix {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    /// The child's fd for the pipe: Go's `ExtraFiles[0]` is always fd 3.
    const BRIM_FD_IN_CHILD: i32 = 3;

    fn die(msg: impl std::fmt::Display) -> ! {
        eprintln!("mockzui: {msg}");
        std::process::exit(2);
    }

    /// Parses Go-style flags (`-name=value`, `-name value`, and either with
    /// `--`) for -portfile, -pidfile and -db.
    fn parse_flags(args: &[String]) -> (String, String, String) {
        let (mut portfile, mut pidfile, mut db) = (String::new(), String::new(), String::new());
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let Some(flag) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
                die(format!("unexpected argument {arg:?}"));
            };
            let (name, value) = match flag.split_once('=') {
                Some((n, v)) => (n, v.to_string()),
                None => match it.next() {
                    Some(v) => (flag, v.clone()),
                    None => die(format!("flag needs an argument: -{flag}")),
                },
            };
            match name {
                "portfile" => portfile = value,
                "pidfile" => pidfile = value,
                "db" => db = value,
                _ => die(format!("flag provided but not defined: -{name}")),
            }
        }
        (portfile, pidfile, db)
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let (portfile, pidfile, dbroot) = parse_flags(&args);
        if portfile.is_empty() {
            eprintln!("must provide -portfile arg");
            std::process::exit(1);
        }
        if pidfile.is_empty() {
            eprintln!("must provide -pidfile arg");
            std::process::exit(1);
        }
        let mut fds = [0i32; 2];
        // SAFETY: fds has room for the two descriptors pipe returns.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            die(std::io::Error::last_os_error());
        }
        // Both ends are close-on-exec, so the child gets only the read end,
        // as fd 3.  (pipe2, which sets this atomically, isn't on macOS;
        // mockzui starts no other process meanwhile.)
        for fd in fds {
            // SAFETY: fd is a descriptor pipe just returned.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                die(std::io::Error::last_os_error());
            }
        }
        let (r, _w) = (fds[0], fds[1]);
        let mut cmd = Command::new("super");
        cmd.args([
            "db".to_string(),
            "serve".to_string(),
            "-l=localhost:0".to_string(),
            "-log.level=warn".to_string(),
            format!("-portfile={portfile}"),
            format!("-brimfd={BRIM_FD_IN_CHILD}"),
            dbroot,
        ])
        // Go collects the service's stderr in a buffer it never reads.
        .stderr(Stdio::null());
        // SAFETY: dup2 and fcntl are async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if r == BRIM_FD_IN_CHILD {
                    // dup2 to itself would leave close-on-exec set.
                    if libc::fcntl(r, libc::F_SETFD, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if libc::dup2(r, BRIM_FD_IN_CHILD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap_or_else(|e| die(e));
        if let Err(e) = std::fs::write(&pidfile, child.id().to_string()) {
            die(e);
        }
        let _ = child.wait();
        // The write end, _w, stays open until mockzui exits (or is killed),
        // so the service sees the pipe close only then.
    }
}
