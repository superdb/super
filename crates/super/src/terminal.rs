//! Terminal queries (Go's `pkg/terminal`).

use std::io::IsTerminal;

/// Whether standard output is a terminal (Go's `IsTerminalFile` on
/// `os.Stdout`).
pub fn stdout_is_terminal() -> bool {
    std::io::stdout().is_terminal()
}

/// The width in columns of the terminal that is standard input, or 80 if
/// standard input isn't a terminal or its size is unknown (Go's
/// `terminal.Width`).
#[cfg(unix)]
pub fn width() -> usize {
    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes a winsize into the struct we pass, which
    // lives for the call.
    let rc = unsafe { libc::ioctl(0, libc::TIOCGWINSZ, &mut ws) };
    if rc != 0 {
        return 80;
    }
    ws.ws_col as usize
}

/// The width in columns of the console that is standard input, or 80 if
/// standard input isn't a console (Go's `terminal.Width`, whose
/// `term.GetSize` on Windows is the console window's width).
#[cfg(windows)]
pub fn width() -> usize {
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo, GetStdHandle, STD_INPUT_HANDLE,
    };
    // SAFETY: GetStdHandle takes no pointers, and
    // GetConsoleScreenBufferInfo writes a CONSOLE_SCREEN_BUFFER_INFO into
    // the zeroed struct we pass, which lives for the call (and fails on a
    // handle that isn't a console).
    unsafe {
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
        if GetConsoleScreenBufferInfo(GetStdHandle(STD_INPUT_HANDLE), &mut info) == 0 {
            return 80;
        }
        (info.srWindow.Right - info.srWindow.Left + 1) as usize
    }
}

/// Writes `text` and a newline to standard output in one write, as Go's
/// `fmt.Println` does.  `println!` writes a multi-line string in two
/// (all but its last line, then the rest), so under `super ... | head
/// -1` the second write can find the pipe closed and SIGPIPE kills
/// super, which fails a script run with pipefail.
pub fn print_text(text: &str) {
    use std::io::Write;
    let mut buf = String::with_capacity(text.len() + 1);
    buf.push_str(text);
    buf.push('\n');
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(buf.as_bytes());
    let _ = out.flush();
}
