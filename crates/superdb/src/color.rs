//! Terminal colors (Go's `pkg/terminal/color`), for SUP and db output on
//! a terminal.  Go enables them with a global, `color.Enabled`; here each
//! [`Stack`] is made enabled or not.

/// A color: an xterm 256-color index, or [`RESET`] or [`BOLD`] (Go's
/// `color.Code`).
pub type Code = i32;

/// Resets the terminal's colors.
pub const RESET: Code = -1;
/// Bold text.
pub const BOLD: Code = -2;
/// Red, as for `error`.
pub const RED: Code = 1;
/// Green, as for strings.
pub const GREEN: Code = 2;
/// Yellowish gray, as for commits in db logs.
pub const GRAY_YELLOW: Code = 3;
/// Blue, as for field names.
pub const BLUE: Code = 4;
/// Turquoise, as for HEAD in db logs.
pub const TURQUOISE: Code = 31;

/// The escape sequence that starts `code` (Go's `Code.String` when
/// colors are enabled).
pub fn escape(code: Code) -> String {
    match code {
        RESET => "\u{1b}[0m".into(),
        BOLD => "\u{1b}[1m".into(),
        c => format!("\u{1b}[38;5;{c}m"),
    }
}

/// The gray of `level`, from 0 (darkest) to 255 (lightest), on the
/// xterm 24-step grayscale ramp (Go's `color.Gray`).
pub const fn gray(level: i32) -> Code {
    let step = if level < 0 {
        0
    } else if level > 255 {
        24
    } else {
        level * 24 / 255
    };
    255 - 24 + step
}

/// Nested colors (Go's `color.Stack`): ending a color restores the one
/// it was started inside, or resets the terminal at the outermost.  When
/// it isn't enabled, it writes nothing.
#[derive(Debug, Default)]
pub struct Stack {
    enabled: bool,
    stack: Vec<Code>,
}

impl Stack {
    /// Returns a stack that writes escapes only if `enabled`.
    pub fn new(enabled: bool) -> Stack {
        Stack {
            enabled,
            stack: Vec::new(),
        }
    }

    /// Starts `code`, writing its escape to `b` (Go's `Stack.Start`).
    pub fn start(&mut self, b: &mut String, code: Code) {
        if self.enabled {
            self.stack.push(code);
            b.push_str(&escape(code));
        }
    }

    /// Ends the color last started, writing the escape that restores the
    /// one before it, if it differs, or a reset (Go's `Stack.End`).
    pub fn end(&mut self, b: &mut String) {
        if !self.enabled {
            return;
        }
        let n = self.stack.len();
        if n <= 1 {
            self.stack.clear();
            b.push_str(&escape(RESET));
            return;
        }
        let tos = self.stack[n - 1];
        let next = self.stack[n - 2];
        self.stack.pop();
        if tos != next {
            b.push_str(&escape(next));
        }
    }

    /// Forgets any colors started, as before a new value.
    pub fn clear(&mut self) {
        self.stack.clear();
    }

    /// `s` in bold, then reset (Go's `color.Embolden`).
    pub fn embolden(&self, s: &str) -> String {
        if self.enabled {
            format!("{}{s}{}", escape(BOLD), escape(RESET))
        } else {
            s.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grays() {
        // Go: color.Gray(200) is 249 and color.Gray(160) is 246.
        assert_eq!(gray(200), 249);
        assert_eq!(gray(160), 246);
        assert_eq!(gray(-1), 231);
        assert_eq!(gray(255), 255);
        assert_eq!(gray(300), 255);
    }

    #[test]
    fn nesting() {
        let mut s = Stack::new(true);
        let mut b = String::new();
        s.start(&mut b, GREEN);
        s.start(&mut b, GREEN);
        s.end(&mut b); // same color: nothing
        s.start(&mut b, BLUE);
        s.end(&mut b); // back to green
        s.end(&mut b); // reset
        assert_eq!(
            b,
            "\u{1b}[38;5;2m\u{1b}[38;5;2m\u{1b}[38;5;4m\u{1b}[38;5;2m\u{1b}[0m"
        );
        let mut off = Stack::new(false);
        let mut b = String::new();
        off.start(&mut b, GREEN);
        off.end(&mut b);
        assert_eq!(b, "");
        assert_eq!(off.embolden("x"), "x");
    }
}
