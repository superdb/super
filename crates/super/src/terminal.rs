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
