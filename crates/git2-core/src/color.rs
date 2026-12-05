//! Git-compatible terminal color parsing and palette selection.
//!
//! The parser mirrors Git's `color.c`: a value is a space-separated list of
//! attributes, at most one foreground color, and at most one background color.
//! Rendering uses the same ANSI sequences Git emits so colored output can be
//! compared byte-for-byte with `git --color=always`.

/// Git's explicit color choice (`color.ui`, `color.diff`, and `--color`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorWhen {
    Auto,
    Always,
    Never,
}

impl ColorWhen {
    /// Parse a Git color boolean/enum value.
    ///
    /// `always`/`true`/`yes`/`on`/`1` mean always, `never`/`false`/`no`/`off`/`0`
    /// mean never, `auto` means terminal detection, and an empty value is empty
    /// (Git treats it as no color for a slot but as unset for a boolean).
    #[must_use]
    pub fn parse(value: &[u8]) -> Option<Self> {
        for (name, choice) in [
            (b"always".as_slice(), Self::Always),
            (b"true", Self::Always),
            (b"yes", Self::Always),
            (b"on", Self::Always),
            (b"1", Self::Always),
            (b"never", Self::Never),
            (b"false", Self::Never),
            (b"no", Self::Never),
            (b"off", Self::Never),
            (b"0", Self::Never),
            (b"", Self::Never),
            (b"auto", Self::Auto),
        ] {
            if eq_ignore_ascii_case(value, name) {
                return Some(choice);
            }
        }
        None
    }
}

impl std::str::FromStr for ColorWhen {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            "auto" => Ok(Self::Auto),
            other => Err(format!(
                "invalid color value {other:?}; expected always, never, or auto"
            )),
        }
    }
}

/// ANSI reset sequence used by Git.
pub const RESET: &[u8] = b"\x1b[m";

/// Parse one Git color value into the exact ANSI sequence `git config --get-color` emits.
///
/// Returns an empty vector for the empty value, which disables the color while
/// keeping the slot enabled, exactly like Git's `normal`/empty handling.
///
/// # Errors
///
/// Returns a human-readable message for an unknown color or attribute token.
pub fn parse(value: &[u8]) -> Result<Vec<u8>, String> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut has_reset = false;
    let mut attrs: u32 = 0;
    let mut foreground: Option<Color> = None;
    let mut background: Option<Color> = None;
    for word in value.split(u8::is_ascii_whitespace) {
        if word.is_empty() {
            continue;
        }
        if eq_ignore_ascii_case(word, b"reset") {
            has_reset = true;
            continue;
        }
        if let Some(color) = parse_color(word) {
            if foreground.is_none() {
                foreground = Some(color);
            } else if background.is_none() {
                background = Some(color);
            } else {
                return Err(format!(
                    "invalid color value: {}",
                    String::from_utf8_lossy(value)
                ));
            }
            continue;
        }
        if let Some(attribute) = parse_attribute(word) {
            attrs |= 1_u32 << attribute;
            continue;
        }
        return Err(format!(
            "invalid color value: {}",
            String::from_utf8_lossy(value)
        ));
    }

    if !has_reset
        && attrs == 0
        && foreground.is_none_or(Color::is_empty)
        && background.is_none_or(Color::is_empty)
    {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b[");
    let mut separator = false;
    if has_reset {
        separator = true;
    }
    let mut remaining = attrs;
    let mut bit = 0_u32;
    while remaining != 0 {
        let mask = 1_u32 << bit;
        if remaining & mask != 0 {
            remaining &= !mask;
            if separator {
                out.push(b';');
            }
            out.extend_from_slice(bit.to_string().as_bytes());
            separator = true;
        }
        bit += 1;
    }
    if let Some(color) = foreground
        && !color.is_empty()
    {
        if separator {
            out.push(b';');
        }
        color.write(&mut out, false);
        separator = true;
    }
    if let Some(color) = background
        && !color.is_empty()
    {
        if separator {
            out.push(b';');
        }
        color.write(&mut out, true);
    }
    let _ = separator;
    out.push(b'm');
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
enum Color {
    Normal,
    Ansi(u8),
    Color256(u8),
    Rgb(u8, u8, u8),
}

impl Color {
    fn is_empty(self) -> bool {
        matches!(self, Self::Normal)
    }

    fn write(self, out: &mut Vec<u8>, background: bool) {
        let offset = if background { 10 } else { 0 };
        match self {
            Self::Normal => {}
            Self::Ansi(value) => {
                out.extend_from_slice((u16::from(value) + offset).to_string().as_bytes());
            }
            Self::Color256(value) => {
                out.extend_from_slice(format!("{};5;{value}", 38 + offset).as_bytes());
            }
            Self::Rgb(red, green, blue) => {
                out.extend_from_slice(format!("{};2;{red};{green};{blue}", 38 + offset).as_bytes());
            }
        }
    }
}

fn parse_color(word: &[u8]) -> Option<Color> {
    if eq_ignore_ascii_case(word, b"normal") {
        return Some(Color::Normal);
    }
    if (word.len() == 7 || word.len() == 4) && word[0] == b'#' {
        let width = if word.len() == 7 { 2 } else { 1 };
        let hex = &word[1..];
        let red = parse_hex_color(hex, width)?;
        let green = parse_hex_color(&hex[width..], width)?;
        let blue = parse_hex_color(&hex[width * 2..], width)?;
        return Some(Color::Rgb(red, green, blue));
    }
    if let Some(color) = parse_ansi_color(word) {
        return Some(color);
    }
    let text = std::str::from_utf8(word).ok()?;
    let value: i64 = text.parse().ok()?;
    if value < -1 {
        return None;
    }
    if value < 0 {
        return Some(Color::Normal);
    }
    let value = u8::try_from(value).ok()?;
    Some(match value {
        0..=7 => Color::Ansi(value + 30),
        8..=15 => Color::Ansi(value - 8 + 90),
        _ => Color::Color256(value),
    })
}

fn parse_hex_color(bytes: &[u8], width: usize) -> Option<u8> {
    let high = hex_value(*bytes.first()?)?;
    let low = hex_value(*bytes.get(width - 1)?)?;
    Some((high << 4) | low)
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_ansi_color(word: &[u8]) -> Option<Color> {
    let names: [&[u8]; 8] = [
        b"black", b"red", b"green", b"yellow", b"blue", b"magenta", b"cyan", b"white",
    ];
    let (word, offset) = if word.len() >= 6 && eq_ignore_ascii_case(&word[..6], b"bright") {
        (&word[6..], 90)
    } else {
        (word, 30)
    };
    if eq_ignore_ascii_case(word, b"default") {
        return Some(Color::Ansi(9 + offset));
    }
    names
        .iter()
        .position(|name| eq_ignore_ascii_case(word, name))
        .map(|index| Color::Ansi(u8::try_from(index).expect("color index fits") + offset))
}

fn parse_attribute(word: &[u8]) -> Option<u32> {
    let (word, negated) = match word.strip_prefix(b"no") {
        Some(rest) => (rest.strip_prefix(b"-").unwrap_or(rest), true),
        None => (word, false),
    };
    let (value, negative) = match word {
        b"bold" => (1, 22),
        b"dim" => (2, 22),
        b"italic" => (3, 23),
        b"ul" => (4, 24),
        b"blink" => (5, 25),
        b"reverse" => (7, 27),
        b"strike" => (9, 29),
        _ => return None,
    };
    Some(if negated { negative } else { value })
}

/// Compare ASCII bytes case-insensitively without requiring UTF-8.
fn eq_ignore_ascii_case(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
}

/// A resolved color slot. An empty vector means "no start sequence, but reset".
pub type Slot = Vec<u8>;

/// Color slots used by diff, status, log decorations, and interactive prompts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Palette {
    pub diff_meta: Slot,
    pub diff_frag: Slot,
    pub diff_func: Slot,
    pub diff_old: Slot,
    pub diff_new: Slot,
    pub diff_commit: Slot,
    pub diff_whitespace: Slot,
    pub diff_context: Slot,
    pub status_header: Slot,
    pub status_nobranch: Slot,
    pub status_added: Slot,
    pub status_updated: Slot,
    pub status_changed: Slot,
    pub status_untracked: Slot,
    pub status_branch: Slot,
    pub status_local_branch: Slot,
    pub status_remote_branch: Slot,
    pub status_unmerged: Slot,
    pub decorate_head: Slot,
    pub decorate_branch: Slot,
    pub decorate_remote_branch: Slot,
    pub decorate_tag: Slot,
    pub decorate_stash: Slot,
    pub branch_current: Slot,
    pub branch_local: Slot,
    pub branch_remote: Slot,
    pub branch_upstream: Slot,
    pub branch_plain: Slot,
    pub interactive_prompt: Slot,
    pub interactive_header: Slot,
    pub interactive_help: Slot,
    pub interactive_error: Slot,
    pub interactive_selected: Slot,
    pub graph_colors: Vec<Slot>,
    pub oplog_id: Slot,
    pub oplog_kind: Slot,
    pub oplog_summary: Slot,
    pub oplog_message: Slot,
}

impl Palette {
    /// Build a palette from a configuration lookup.
    ///
    /// `lookup` returns the raw configured value for a key such as
    /// `color.diff.meta`. Missing or invalid values fall back to Git's built-in
    /// default for that slot.
    #[must_use]
    pub fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<Vec<u8>>,
    {
        let diff = |slot: &str, default: &[u8], lookup: &mut F| {
            slot_value(lookup, &format!("color.diff.{slot}"), default)
        };
        let status = |slot: &str, default: &[u8], lookup: &mut F| {
            slot_value(lookup, &format!("color.status.{slot}"), default)
        };
        let decorate = |slot: &str, default: &[u8], lookup: &mut F| {
            slot_value(lookup, &format!("color.decorate.{slot}"), default)
        };
        let branch = |slot: &str, default: &[u8], lookup: &mut F| {
            slot_value(lookup, &format!("color.branch.{slot}"), default)
        };
        let interactive = |slot: &str, default: &[u8], lookup: &mut F| {
            slot_value(lookup, &format!("color.interactive.{slot}"), default)
        };
        Self {
            diff_meta: diff("meta", b"bold", &mut lookup),
            diff_frag: diff("frag", b"cyan", &mut lookup),
            diff_func: diff("func", b"normal", &mut lookup),
            diff_old: diff("old", b"red", &mut lookup),
            diff_new: diff("new", b"green", &mut lookup),
            diff_commit: diff("commit", b"yellow", &mut lookup),
            // Git's default whitespace color is a background color and has no
            // textual spelling, so seed it directly.
            diff_whitespace: lookup("color.diff.whitespace")
                .and_then(|value| parse(&value).ok())
                .unwrap_or_else(|| b"\x1b[41m".to_vec()),
            diff_context: diff("context", b"normal", &mut lookup),
            status_header: status("header", b"normal", &mut lookup),
            status_nobranch: status("nobranch", b"red", &mut lookup),
            status_added: status("added", b"green", &mut lookup),
            status_updated: status("updated", b"green", &mut lookup),
            status_changed: status("changed", b"red", &mut lookup),
            status_untracked: status("untracked", b"red", &mut lookup),
            status_branch: status("branch", b"normal", &mut lookup),
            status_local_branch: status("localBranch", b"green", &mut lookup),
            status_remote_branch: status("remoteBranch", b"red", &mut lookup),
            status_unmerged: status("unmerged", b"red", &mut lookup),
            decorate_head: decorate("HEAD", b"bold cyan", &mut lookup),
            decorate_branch: decorate("branch", b"bold green", &mut lookup),
            decorate_remote_branch: decorate("remoteBranch", b"bold red", &mut lookup),
            decorate_tag: decorate("tag", b"bold yellow", &mut lookup),
            decorate_stash: decorate("stash", b"bold magenta", &mut lookup),
            branch_current: branch("current", b"green", &mut lookup),
            branch_local: branch("local", b"normal", &mut lookup),
            branch_remote: branch("remote", b"red", &mut lookup),
            branch_upstream: branch("upstream", b"blue", &mut lookup),
            branch_plain: branch("plain", b"normal", &mut lookup),
            interactive_prompt: interactive("prompt", b"bold", &mut lookup),
            interactive_header: interactive("header", b"bold", &mut lookup),
            interactive_help: interactive("help", b"normal", &mut lookup),
            interactive_error: interactive("error", b"bold red", &mut lookup),
            interactive_selected: interactive("selected", b"bold green", &mut lookup),
            graph_colors: graph_colors(&mut lookup),
            oplog_id: lookup("git2.oplog.color.id")
                .and_then(|value| parse(&value).ok())
                .unwrap_or_else(|| b"\x1b[33m".to_vec()),
            oplog_kind: lookup("git2.oplog.color.kind")
                .and_then(|value| parse(&value).ok())
                .unwrap_or_else(|| b"\x1b[1;36m".to_vec()),
            oplog_summary: lookup("git2.oplog.color.summary")
                .and_then(|value| parse(&value).ok())
                .unwrap_or_else(|| b"\x1b[32m".to_vec()),
            oplog_message: lookup("git2.oplog.color.message")
                .and_then(|value| parse(&value).ok())
                .unwrap_or_else(|| b"\x1b[36m".to_vec()),
        }
    }

    /// Append `text` with `color` and a trailing reset.
    pub fn paint(out: &mut Vec<u8>, color: &[u8], text: &[u8]) {
        out.extend_from_slice(color);
        out.extend_from_slice(text);
        out.extend_from_slice(RESET);
    }
}

fn slot_value<F>(lookup: &mut F, key: &str, default: &[u8]) -> Slot
where
    F: FnMut(&str) -> Option<Vec<u8>>,
{
    let raw = lookup(key);
    raw.as_deref()
        .and_then(|value| parse(value).ok())
        .or_else(|| parse(default).ok())
        .unwrap_or_default()
}

fn graph_colors<F>(lookup: &mut F) -> Vec<Slot>
where
    F: FnMut(&str) -> Option<Vec<u8>>,
{
    if let Some(value) = lookup("log.graphColors") {
        let colors: Vec<Slot> = value
            .split(|byte| *byte == b',')
            .filter_map(|part| parse(trim_ascii(part)).ok())
            .collect();
        if !colors.is_empty() {
            return colors;
        }
    }
    [
        b"red".as_slice(),
        b"green",
        b"yellow",
        b"blue",
        b"magenta",
        b"cyan",
        b"bold red",
        b"bold green",
        b"bold yellow",
        b"bold blue",
        b"bold magenta",
        b"bold cyan",
    ]
    .iter()
    .filter_map(|value| parse(value).ok())
    .collect()
}

fn trim_ascii(mut value: &[u8]) -> &[u8] {
    while value.first().is_some_and(u8::is_ascii_whitespace) {
        value = &value[1..];
    }
    while value.last().is_some_and(u8::is_ascii_whitespace) {
        value = &value[..value.len() - 1];
    }
    value
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git_get_color(value: &str) -> Vec<u8> {
        let output = Command::new("git")
            .args([
                "-c",
                &format!("color.test={value}"),
                "config",
                "--get-color",
                "color.test",
            ])
            .output()
            .expect("run git config --get-color");
        assert!(
            output.status.success(),
            "git rejected {value:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn parsed_values_match_git() {
        for value in [
            "bold",
            "red bold",
            "#ff0000",
            "normal",
            "reverse",
            "brightred",
            "default",
            "1",
            "8",
            "15",
            "16",
            "255",
            "red ul",
            "dim italic",
            "red blue",
            "normal red",
            "red normal",
            "bold nobold",
            "no-ul",
            "ul",
            "strike",
            "#abc",
            "#aabbcc",
            "reset red",
            "",
        ] {
            assert_eq!(
                parse(value.as_bytes()).unwrap(),
                git_get_color(value),
                "color value {value:?}"
            );
        }
    }

    #[test]
    fn unknown_values_are_refused() {
        assert!(parse(b"notacolor").is_err());
        assert!(parse(b"lightgreen").is_err());
        assert!(parse(b"red green blue").is_err());
    }

    #[test]
    fn palette_defaults_match_git_slots() {
        let palette = Palette::from_lookup(|_| None);
        assert_eq!(palette.diff_meta, b"\x1b[1m");
        assert_eq!(palette.diff_frag, b"\x1b[36m");
        assert_eq!(palette.diff_old, b"\x1b[31m");
        assert_eq!(palette.diff_new, b"\x1b[32m");
        assert_eq!(palette.diff_commit, b"\x1b[33m");
        assert_eq!(palette.diff_whitespace, b"\x1b[41m");
        assert_eq!(palette.decorate_head, b"\x1b[1;36m");
        assert_eq!(palette.decorate_branch, b"\x1b[1;32m");
        assert_eq!(palette.decorate_tag, b"\x1b[1;33m");
    }

    #[test]
    fn slot_overrides_are_parsed() {
        let palette = Palette::from_lookup(|key| match key {
            "color.diff.meta" => Some(b"red bold".to_vec()),
            "color.status.added" => Some(b"#00ff00".to_vec()),
            _ => None,
        });
        assert_eq!(palette.diff_meta, b"\x1b[1;31m");
        assert_eq!(palette.status_added, b"\x1b[38;2;0;255;0m");
        assert_eq!(palette.diff_new, b"\x1b[32m");
    }
}
