//! A port of Go's `pkg/charm`, the small command-line framework of
//! `super`: a tree of commands, each with its own flags, and the help
//! output.
//!
//! A command line is parsed a level at a time.  The root command's flags
//! are parsed first; if the first argument left names a child command,
//! that child's flags are added to the same flag set and the rest of the
//! arguments are parsed again, and so on.  So a child sees its ancestors'
//! flags too.
//!
//! An "internal leaf" (Go's `InternalLeaf`) is a command that runs
//! queries itself and also has children: `super` itself, and `super db`.
//! Its leaf flags (the query and output flags) are defined only when it is
//! the command that runs, so `super -s compile` is an error.  [`Spec::exec`]
//! finds the command that runs by trying the root as the leaf, then its
//! child, then no leaf at all, as Go does.

use std::rc::Rc;

use crate::goflag::FlagSet;
use crate::terminal;

/// Why a command didn't run to completion.
#[derive(Debug)]
pub enum Error {
    /// Show the command's help (Go's `NeedHelp`).
    NeedHelp,
    /// The command has no run method of its own (Go's `ErrNoRun`).
    NoRun,
    /// The leaf flags were defined at the wrong level (Go's
    /// `ErrNotLeaf`).
    NotLeaf,
    /// Any other error, as the message `super` prints.
    Msg(String),
}

impl From<String> for Error {
    fn from(s: String) -> Error {
        Error::Msg(s)
    }
}

impl From<&str> for Error {
    fn from(s: &str) -> Error {
        Error::Msg(s.to_string())
    }
}

/// A command (Go's `charm.Command`).
pub trait Command {
    /// Runs the command with the arguments left after its flags.
    fn run(&self, args: &[String]) -> Result<(), Error>;

    /// Defines the flags used only when this internal leaf runs (Go's
    /// `InternalLeaf.SetLeafFlags`).
    fn set_leaf_flags(&self, _fs: &mut FlagSet) {}

    /// The command as `Any`, so a child can reach its parent's type.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// A shared command.  A child holds its parent's.
pub type CommandRef = Rc<dyn Command>;

/// Makes a command, given its parent (`None` for the root) and the flag
/// set to define its flags in (Go's `charm.Constructor`).
pub type Constructor = fn(Option<&CommandRef>, &mut FlagSet) -> Result<CommandRef, Error>;

/// A command's description and constructor (Go's `charm.Spec`).
pub struct Spec {
    pub name: &'static str,
    pub usage: &'static str,
    pub short: &'static str,
    pub long: &'static str,
    pub new: Constructor,
    /// Hides the command from help.
    pub hidden: bool,
    /// Flags hidden from help unless `-hidden` is given (comma-separated).
    pub hidden_flags: &'static str,
    /// Flags shown without their defaults (comma-separated).
    pub redacted_flags: &'static str,
    /// True for a command with leaf flags of its own (see the module
    /// comment).
    pub internal_leaf: bool,
    pub children: Vec<Spec>,
}

impl Spec {
    /// A spec with the given name and constructor and everything else
    /// empty.
    pub fn new(name: &'static str, new: Constructor) -> Spec {
        Spec {
            name,
            usage: "",
            short: "",
            long: "",
            new,
            hidden: false,
            hidden_flags: "",
            redacted_flags: "",
            internal_leaf: false,
            children: Vec::new(),
        }
    }

    fn lookup_sub(&self, name: &str) -> Option<&Spec> {
        self.children.iter().find(|c| c.name == name)
    }

    /// Parses `args` and runs the command they select (Go's `Exec`).
    /// Help goes to standard output.  The error is the message `super`
    /// prints before exiting with status 1.
    pub fn exec(&self, args: &[String]) -> Result<(), String> {
        let mut res = parse(self, args, 1);
        if matches!(res, Err((_, Error::NotLeaf))) {
            res = parse(self, args, 2);
            if matches!(res, Err((_, Error::NotLeaf))) {
                res = parse(self, args, 0);
            }
        }
        let (err, show_hidden) = match res {
            Ok((path, rest)) => (path.run(&rest).err(), false),
            Err((hidden, err)) => (Some(err), hidden),
        };
        match err {
            None => Ok(()),
            Some(Error::NeedHelp) => {
                let path = parse_help(self, args)?;
                display_help(&path, show_hidden);
                Ok(())
            }
            Some(Error::Msg(m)) => Err(m),
            Some(Error::NoRun) => Err("no run method".into()),
            Some(Error::NotLeaf) => Err("no internal leaf found".into()),
        }
    }
}

/// Go's `charm.NoRun`, the run method of a command that only has
/// children.
pub fn no_run(args: &[String]) -> Result<(), Error> {
    if args.is_empty() {
        return Err(Error::NeedHelp);
    }
    Err(Error::NoRun)
}

/// A command that was made but hasn't run (Go's `instance`), with the
/// flags it defined, for help.
struct Instance<'a> {
    spec: &'a Spec,
    command: CommandRef,
    /// (name, usage, default) of each flag this command added.
    flags: Vec<(String, String, String)>,
}

/// The commands from the root to the one that runs (Go's `path`).
struct Path<'a>(Vec<Instance<'a>>);

impl Path<'_> {
    fn last(&self) -> &Instance<'_> {
        self.0.last().expect("a path has a command")
    }

    fn pathname(&self) -> String {
        self.0
            .iter()
            .map(|i| i.spec.name)
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn sub_commands(&self) -> String {
        self.last()
            .spec
            .children
            .iter()
            .map(|c| c.name)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Go's `path.run`.
    fn run(&self, args: &[String]) -> Result<(), Error> {
        match self.last().command.run(args) {
            Err(Error::NoRun) => {
                if args.is_empty() {
                    Err(Error::Msg(format!(
                        "\"{}\": requires a sub-command: {}",
                        self.pathname(),
                        self.sub_commands()
                    )))
                } else {
                    Err(Error::Msg(format!(
                        "\"{}\": no such sub-command {}: options are: {}",
                        self.pathname(),
                        superdb_sio::go_quote(args[0].as_bytes()),
                        self.sub_commands()
                    )))
                }
            }
            r => r,
        }
    }
}

/// Go's `HelpFlag`, `HelpLongFlag` and `HiddenFlag`, defined in every
/// flag set.
fn help_flags(
    fs: &mut FlagSet,
) -> (
    std::rc::Rc<std::cell::Cell<bool>>,
    Rc<std::cell::Cell<bool>>,
) {
    let help = Rc::new(std::cell::Cell::new(false));
    fs.bool_var_in(&help, "h", false, "display help");
    fs.bool_var_in(&help, "help", false, "display help");
    let hidden = fs.bool_var("hidden", false, "show hidden options");
    (help, hidden)
}

type ParseResult<'a> = Result<(Path<'a>, Vec<String>), (bool, Error)>;

/// Go's `parse`: builds the path of commands for `args`, with the leaf
/// flags defined at depth `interior_leaf` (1 for the root, 0 for none).
/// An error carries whether `-hidden` was given (for help).
fn parse<'a>(spec: &'a Spec, args: &[String], mut interior_leaf: usize) -> ParseResult<'a> {
    let mut fs = FlagSet::new();
    let (help, hidden) = help_flags(&mut fs);
    let mut path = Vec::new();
    let mut parent: Option<CommandRef> = None;
    let mut spec = spec;
    let mut args = args.to_vec();
    loop {
        let cmd = (spec.new)(parent.as_ref(), &mut fs).map_err(|e| (false, e))?;
        let mut have_leaf = false;
        if interior_leaf > 0 && spec.internal_leaf {
            interior_leaf -= 1;
            if interior_leaf == 0 {
                cmd.set_leaf_flags(&mut fs);
                have_leaf = true;
            }
        }
        path.push(Instance {
            spec,
            command: cmd.clone(),
            flags: Vec::new(),
        });
        parent = Some(cmd);
        // Keep "--" and what follows it out of the flags, so a query's
        // args ("... -- arg arg") reach the command.
        let mut dash_dash = Vec::new();
        if let Some(k) = args.iter().position(|a| a == "--") {
            dash_dash = args.split_off(k);
        }
        fs.parse(&args).map_err(|e| (false, Error::Msg(e)))?;
        if help.get() {
            return Err((hidden.get(), Error::NeedHelp));
        }
        let mut rest = fs.args().to_vec();
        rest.extend(dash_dash);
        if let Some(first) = rest.first()
            && let Some(sub) = spec.lookup_sub(first)
        {
            if have_leaf {
                return Err((false, Error::NotLeaf));
            }
            spec = sub;
            args = rest[1..].to_vec();
            continue;
        }
        return Ok((Path(path), rest));
    }
}

/// Go's `parseHelp`: builds the path of commands for `args` to show help
/// for, noting the flags each command adds.
fn parse_help<'a>(spec: &'a Spec, args: &[String]) -> Result<Path<'a>, String> {
    let mut fs = FlagSet::new();
    help_flags(&mut fs);
    let mut path: Vec<Instance<'a>> = Vec::new();
    let mut parent: Option<CommandRef> = None;
    let mut spec = spec;
    let mut args = args.to_vec();
    let mut seen = 0;
    loop {
        let cmd = (spec.new)(parent.as_ref(), &mut fs).map_err(|e| match e {
            Error::Msg(m) => m,
            e => format!("{e:?}"),
        })?;
        let flags = fs.flags()[seen..]
            .iter()
            .map(|f| (f.name.clone(), f.usage.clone(), f.def_value.clone()))
            .collect();
        seen = fs.flags().len();
        path.push(Instance {
            spec,
            command: cmd.clone(),
            flags,
        });
        parent = Some(cmd.clone());
        fs.parse(&args)?;
        let rest = fs.args().to_vec();
        if let Some(first) = rest.first()
            && let Some(sub) = spec.lookup_sub(first)
        {
            spec = sub;
            args = rest[1..].to_vec();
            continue;
        }
        // Help for an internal leaf shows its leaf flags too.
        if spec.internal_leaf {
            let mut leaf = FlagSet::new();
            cmd.set_leaf_flags(&mut leaf);
            let last = path.last_mut().expect("path has a command");
            for f in leaf.flags() {
                if last.flags.iter().any(|(n, _, _)| *n == f.name) {
                    panic!("duplicate flag -{} for command {}", f.name, spec.name);
                }
                last.flags
                    .push((f.name.clone(), f.usage.clone(), f.def_value.clone()));
            }
        }
        return Ok(Path(path));
    }
}

/// Go's `flagMap`: the names in a comma-separated list.
fn flag_names(flags: &str) -> Vec<&str> {
    flags.split(',').map(str::trim).collect()
}

/// Go's `instance.options`: the help lines for a command's flags, sorted
/// without regard to case.
fn options(inst: &Instance, show_hidden: bool) -> Vec<String> {
    let hidden = flag_names(inst.spec.hidden_flags);
    let redacted = flag_names(inst.spec.redacted_flags);
    let mut body = Vec::new();
    for (name, usage, def) in &inst.flags {
        let mut flag = format!("-{name}");
        if hidden.contains(&name.as_str()) {
            if !show_hidden {
                continue;
            }
            flag = format!("[{flag}]");
        }
        let mut line = format!("{flag} {usage}");
        if !def.is_empty() && !redacted.contains(&name.as_str()) {
            line = format!("{line} (default \"{def}\")");
        }
        body.push(line);
    }
    body.sort_by_key(|l| l.to_lowercase());
    body
}

/// Go's `buildOptions`: a command's flags, then each ancestor's under a
/// "[ancestor flags]" heading.
fn build_options(path: &[Instance], show_hidden: bool) -> Vec<String> {
    if path.len() == 1 {
        return options(&path[0], show_hidden);
    }
    let mut child = build_options(&path[1..], show_hidden);
    let opts = options(&path[0], show_hidden);
    if opts.is_empty() {
        return child;
    }
    child.push(String::new());
    child.push(format!("[{} flags]", path[0].spec.name));
    child.extend(opts);
    child
}

const TAB: &str = "    ";

fn header(heading: &str) -> String {
    format!("\x1b[1m{heading}\x1b[0m")
}

/// Go's `FormatParagraph`.
fn format_paragraph(body: &str, tab: &str, line_width: usize) -> String {
    let chunks: Vec<String> = body
        .split("\n\n")
        .map(|p| wrap(p.trim(), line_width).replace('\n', &format!("\n{tab}")))
        .collect();
    let body = chunks.join(&format!("\n\n{tab}"));
    let body = body.trim_end_matches([' ', '\t', '\n']);
    format!("{tab}{body}\n\n")
}

/// Go's `github.com/kr/text.Wrap`: wraps `s` into lines of at most `lim`
/// bytes where it can, minimizing the sum of the squares of the space
/// left at the end of each line.
fn wrap(s: &str, lim: usize) -> String {
    let flat = s.trim().replace('\n', " ");
    let words: Vec<&str> = flat.split(' ').collect();
    let n = words.len();
    let lim = lim as i64;
    let pen: i64 = 100_000;
    // length[i][j]: the length of words i..=j joined by single spaces.
    let mut length = vec![vec![0i64; n]; n];
    for i in 0..n {
        length[i][i] = words[i].len() as i64;
        for j in i + 1..n {
            length[i][j] = length[i][j - 1] + 1 + words[j].len() as i64;
        }
    }
    let mut nbrk = vec![0usize; n];
    let mut cost = vec![i32::MAX as i64; n];
    for i in (0..n).rev() {
        if length[i][n - 1] <= lim || i == n - 1 {
            cost[i] = 0;
            nbrk[i] = n;
        } else {
            for j in i + 1..n {
                let d = lim - length[i][j - 1];
                let mut c = d * d + cost[j];
                if length[i][j - 1] > lim {
                    c += pen;
                }
                if c < cost[i] {
                    cost[i] = c;
                    nbrk[i] = j;
                }
            }
        }
    }
    let mut lines = Vec::new();
    let mut i = 0;
    while i < n {
        lines.push(words[i..nbrk[i]].join(" "));
        i = nbrk[i];
    }
    lines.join("\n")
}

fn help_item(out: &mut String, heading: &str, body: &str) {
    out.push_str(&format!("{}\n{TAB}{body}\n\n", header(heading)));
}

fn help_desc(out: &mut String, heading: &str, body: &str) {
    let mut body = format!("{TAB}{body}\n\n");
    let line_width = terminal::width() as i64 - TAB.len() as i64 - 5;
    if body.len() as i64 > line_width {
        body = format_paragraph(&body, TAB, line_width.max(0) as usize);
    }
    out.push_str(&format!("{}\n{body}", header(heading)));
}

fn help_list(out: &mut String, heading: &str, lines: &[String]) {
    let body = lines.join(&format!("\n{TAB}"));
    out.push_str(&format!("{}\n{TAB}{body}\n\n", header(heading)));
}

/// Go's `getCommands`.
fn commands(spec: &Spec, show_hidden: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for c in &spec.children {
        let mut name = c.name.to_string();
        if c.hidden {
            if !show_hidden {
                continue;
            }
            name = format!("[{name}]");
        }
        lines.push(format!("{name} - {}", c.short));
    }
    lines
}

/// Go's `displayHelp`.
fn display_help(path: &Path, show_hidden: bool) {
    let spec = path.last().spec;
    let mut out = String::new();
    help_item(
        &mut out,
        "NAME",
        &format!("{} - {}", path.pathname(), spec.short),
    );
    help_desc(&mut out, "USAGE", spec.usage);
    help_list(&mut out, "OPTIONS", &build_options(&path.0, show_hidden));
    if !spec.children.is_empty() {
        help_list(&mut out, "COMMANDS", &commands(spec, show_hidden));
    }
    help_desc(&mut out, "DESCRIPTION", spec.long);
    use std::io::Write;
    let _ = std::io::stdout().write_all(out.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_as_kr_text() {
        assert_eq!(wrap("a b c", 10), "a b c");
        // The last line costs nothing, so kr/text fills the first one.
        assert_eq!(wrap("aaaa bbbb cccc", 9), "aaaa bbbb\ncccc");
        assert_eq!(wrap("toolongword x", 4), "toolongword\nx");
    }

    #[test]
    fn paragraphs() {
        let body = "    \ndev runs a development tool identified by the arguments. With no\narguments it prints the list of known dev tools.\n\n";
        assert_eq!(
            format_paragraph(body, TAB, 71),
            "    dev runs a development tool identified by the arguments. With no\n    arguments it prints the list of known dev tools.\n\n"
        );
    }
}
