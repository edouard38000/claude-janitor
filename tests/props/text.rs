//! Generators for the In-use check's parsers, `parse_etime` and the LaunchAgent's plist:
//! cargo-queue `who` files, Claude project slugs, command lines with uuids in them,
//! `ps -o etime` strings, and text that XML has to escape.

use std::path::PathBuf;

use claude_janitor::in_use::Who;
use ephyra::Source;

// ---------------------------------------------------------------- who files

/// Names a generated cwd is made of: spaces, colons, `in`, `cargo` and non-ASCII included.
const CWD_NAMES: &[&str] = &[
    "Users", "ed", "code", "x y", "a:b", "in", " in ", "cargo", "since", "é", "-", "(1)",
];

/// Words a generated `cargo` command line is made of.
const ARGS: &[&str] = &[
    "build",
    "test",
    "--release",
    "-p",
    "x y",
    ": cargo",
    "in",
    " since ",
    "(cargo-queue",
    "é",
];

/// Dates as cargo-queue's `date` might print them: none holds ` in `.
const DATES: &[&str] = &[
    "2026-12-07T10:00:00Z",
    "Mon Dec  7 10:00:00 CET 2026",
    "1733565600",
];

/// A `Who` the cargo-queue script can write: its cwd is absolute, and holds no `: cargo`
/// (the format can't tell such a cwd from its args, and no directory is named that way);
/// its args are what `cargo` got, trimmed, since the parser trims them.
pub fn who(g: &mut Source) -> (Who, &'static str) {
    let mut cwd = String::new();
    for _ in 0..g.int(0usize..=4) {
        cwd.push('/');
        cwd.push_str(g.pick(CWD_NAMES));
    }
    if cwd.is_empty() {
        cwd.push('/');
    }
    let args: Vec<&str> = (0..g.int(0usize..=4)).map(|_| *g.pick(ARGS)).collect();
    let args = args.join(" ").trim().to_string();
    let w = Who {
        pid: g.int(0u32..=u32::MAX),
        queue_pid: g.bool().then(|| g.int(0u32..=u32::MAX)),
        cwd: PathBuf::from(cwd),
        args,
    };
    (w, *g.pick(DATES))
}

pub fn format_who(w: &Who, date: &str) -> String {
    let queue = w
        .queue_pid
        .map(|q| format!(" (cargo-queue {q})"))
        .unwrap_or_default();
    format!(
        "pid {}{queue} since {date} in {}: cargo {}\n",
        w.pid,
        w.cwd.display(),
        w.args
    )
}

/// Any text, often a `who` line with a piece cut out, repeated or replaced.
pub fn who_text(g: &mut Source) -> String {
    let base = if g.bool_with(0.7) {
        let (w, date) = who(g);
        format_who(&w, date)
    } else {
        String::new()
    };
    let mut chars: Vec<char> = base.chars().collect();
    for _ in 0..g.int(0usize..=4) {
        let at = g.int(0..=chars.len());
        match g.int(0u8..=2) {
            0 if at < chars.len() => {
                chars.remove(at);
            }
            1 => {
                let c = *g.pick(&['(', ')', ' ', ':', '-', '\n', '9', 'é', '\u{0}']);
                chars.insert(at, c);
            }
            _ => {
                let piece = *g.pick(&["pid ", " since ", " in ", ": cargo", "(cargo-queue ", ")"]);
                for (k, c) in piece.chars().enumerate() {
                    chars.insert(at + k, c);
                }
            }
        }
    }
    chars.into_iter().collect()
}

// ---------------------------------------------------------------- slugs, paths, uuids

/// A short slug of `a`, `b`, `1` and `-`.
pub fn slug(g: &mut Source) -> String {
    (0..g.int(0usize..=6))
        .map(|_| *g.pick(&['a', 'b', '1', '-']))
        .collect()
}

/// A short path of a few names, absolute or not.
pub fn path(g: &mut Source) -> PathBuf {
    let mut p = PathBuf::from(if g.bool_with(0.8) { "/" } else { "" });
    for _ in 0..g.int(0usize..=4) {
        p.push(g.pick(&["a", "b", "ab", ".", "x y"]));
    }
    p
}

fn hex(g: &mut Source, n: usize, upper: bool) -> String {
    let digits: &[u8] = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    (0..n).map(|_| *g.pick(digits) as char).collect()
}

/// A uuid, in either case.
pub fn uuid(g: &mut Source) -> String {
    let upper = g.bool_with(0.3);
    [8, 4, 4, 4, 12]
        .iter()
        .map(|&n| hex(g, n, upper))
        .collect::<Vec<_>>()
        .join("-")
}

/// Command lines with the given uuids spread through noise (non-ASCII included), each uuid
/// whole between two pieces of noise.
pub fn lines(g: &mut Source) -> (Vec<String>, Vec<String>) {
    let uuids: Vec<String> = (0..g.int(0usize..=3)).map(|_| uuid(g)).collect();
    let mut lines: Vec<String> = (0..g.int(1usize..=3)).map(|_| noise(g)).collect();
    for u in &uuids {
        let i = g.index(lines.len());
        lines[i].push_str(u);
        lines[i].push_str(&noise(g));
    }
    (lines, uuids)
}

fn noise(g: &mut Source) -> String {
    (0..g.int(0usize..=12))
        .map(|_| *g.pick(&['a', 'f', '0', '9', '-', ' ', '/', 'é', 'Z', 'ß']))
        .collect()
}

// ---------------------------------------------------------------- the LaunchAgent's plist

/// Text for the plist with what XML treats specially in it, and pieces of the plist itself.
pub fn plist_text(g: &mut Source) -> String {
    (0..g.int(0usize..=6))
        .map(|_| {
            *g.pick(&[
                "/bin",
                ":",
                " ",
                "é",
                "&",
                "<",
                ">",
                "\"",
                "amp;",
                "&lt;",
                "&quot;",
                "</string>",
                "<key>PATH</key>",
            ])
        })
        .collect()
}

// ---------------------------------------------------------------- etime

/// A `[[dd-]hh:]mm:ss` string with any numbers in it, near the edges of `u64` too, or a
/// broken one.
pub fn etime(g: &mut Source) -> String {
    let num = |g: &mut Source| -> String {
        if g.bool_with(0.5) {
            g.int(0u64..=99).to_string()
        } else {
            g.draw(&ephyra::gens::edges(0u64..=u64::MAX)).to_string()
        }
    };
    let mut s = String::new();
    if g.bool() {
        s.push_str(&num(g));
        s.push('-');
    }
    let parts = g.int(1usize..=4);
    let parts: Vec<String> = (0..parts).map(|_| num(g)).collect();
    s.push_str(&parts.join(":"));
    if g.bool_with(0.1) {
        let at = g.int(0..=s.len());
        s.insert(at, *g.pick(&['-', ':', ' ', 'x', '+']));
    }
    s
}

/// An etime `ps` prints, with its value in seconds: a process up to ~2700 years old.
pub fn etime_in_range(g: &mut Source) -> (String, u64) {
    let days = g.int(0u64..=1_000_000);
    let h = g.int(0u64..=23);
    let m = g.int(0u64..=59);
    let s = g.int(0u64..=59);
    let secs = ((days * 24 + h) * 60 + m) * 60 + s;
    let text = match (days, h) {
        (0, 0) if g.bool() => format!("{m:02}:{s:02}"),
        (0, _) if g.bool() => format!("{h:02}:{m:02}:{s:02}"),
        _ => format!("{days}-{h:02}:{m:02}:{s:02}"),
    };
    (text, secs)
}
