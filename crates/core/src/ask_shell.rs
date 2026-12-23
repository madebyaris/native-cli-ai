//! Ask-mode shell classification.
//!
//! In `ask` (`default`) mode a shell command may skip the permission prompt
//! only when every segment is a verified, side-effect-free read of paths
//! inside the workspace. Writes, interpreters, redirects, substitution, and
//! anything the scanner cannot prove read-only must ask.

use std::path::{Path, PathBuf};

/// Programs that only read. Anything else is treated as mutating or unknown.
const READ_ONLY_PROGRAMS: &[&str] = &[
    "ls", "pwd", "cat", "head", "tail", "wc", "grep", "egrep", "fgrep", "rg", "echo", "printf",
    "true", "false", "which", "type", "file", "stat", "uname", "whoami", "id", "date", "basename",
    "dirname", "realpath", "readlink", "test", "[", "cut", "sort", "uniq", "tr", "comm", "diff",
    "cmp", "nl", "od", "hexdump", "strings", "column", "paste", "cd", "git", "find", "sed",
];

const INTERPRETERS: &[&str] = &[
    "python",
    "python3",
    "node",
    "nodejs",
    "perl",
    "ruby",
    "sh",
    "bash",
    "zsh",
    "fish",
    "php",
    "lua",
    "osascript",
    "pwsh",
    "powershell",
];

const GIT_READ_ONLY: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "rev-parse",
    "blame",
    "describe",
    "ls-files",
    "grep",
    "branch",
    "remote",
    "tag",
    "stash",
];

/// Why an ask-mode command must prompt, or `None` when it is a verified
/// read-only command whose paths stay inside `workspace`.
pub fn ask_mode_shell_block_reason(command: &str, workspace: Option<&Path>) -> Option<String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Some("empty command".into());
    }
    if let Some(reason) = ambiguous_syntax(trimmed) {
        return Some(reason);
    }

    for segment in split_segments(trimmed) {
        if let Some(reason) = segment_block_reason(segment, workspace) {
            return Some(reason);
        }
    }
    None
}

fn ambiguous_syntax(command: &str) -> Option<String> {
    if command.contains('`')
        || command.contains("$(")
        || command.contains("<(")
        || command.contains(">(")
    {
        return Some("uses command substitution or a subshell".into());
    }
    if command.contains('\n') {
        return Some("contains a newline".into());
    }
    // Any redirect can write or read a path the allowlist never saw.
    if command.contains('>') || command.contains('<') {
        return Some("redirects input or output".into());
    }
    None
}

fn split_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let bytes = command.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &command[i..];
        let sep = if rest.starts_with("&&") || rest.starts_with("||") {
            2
        } else if matches!(bytes[i], b';' | b'|' | b'&') {
            1
        } else {
            0
        };
        if sep > 0 {
            let piece = command[start..i].trim();
            if !piece.is_empty() {
                segments.push(piece);
            }
            i += sep;
            start = i;
            continue;
        }
        i += 1;
    }
    let piece = command[start..].trim();
    if !piece.is_empty() {
        segments.push(piece);
    }
    segments
}

fn segment_block_reason(segment: &str, workspace: Option<&Path>) -> Option<String> {
    let words = shell_words(segment);
    if words.is_empty() {
        return Some("empty command segment".into());
    }
    let mut index = 0;
    while index < words.len() && is_env_assignment(&words[index]) {
        index += 1;
    }
    if index >= words.len() {
        return Some("environment assignment without a command".into());
    }
    // `command` / `builtin` / `env` wrappers hide the real program.
    let program = program_name(&words[index]);
    if matches!(
        program,
        "command" | "builtin" | "env" | "nice" | "nohup" | "time"
    ) {
        return Some(format!("runs `{program}`"));
    }
    if INTERPRETERS.contains(&program) {
        return Some(format!("runs interpreter `{program}`"));
    }
    if !READ_ONLY_PROGRAMS.contains(&program) {
        return Some(format!("runs `{program}`"));
    }

    let args = &words[index + 1..];
    match program {
        "git" => {
            let sub = args
                .iter()
                .find(|arg| !arg.starts_with('-'))
                .map(|arg| arg.as_str())
                .unwrap_or("");
            if !GIT_READ_ONLY.contains(&sub) {
                return Some(format!("runs `git {sub}`"));
            }
            if matches!(sub, "branch" | "remote" | "tag" | "stash")
                && args.iter().any(|arg| {
                    matches!(
                        arg.as_str(),
                        "-d" | "-D" | "--delete" | "drop" | "clear" | "add" | "remove" | "rename"
                    )
                })
            {
                return Some(format!("runs mutating `git {sub}`"));
            }
        }
        "find" => {
            if args.iter().any(|arg| {
                matches!(
                    arg.as_str(),
                    "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprintf"
                )
            }) {
                return Some("runs mutating `find`".into());
            }
        }
        "sed" => {
            if args
                .iter()
                .any(|arg| *arg == "-i" || arg.starts_with("-i") || *arg == "--in-place")
            {
                return Some("runs `sed` in place".into());
            }
        }
        "cd" if args.is_empty() => {
            return Some("runs `cd` with no path".into());
        }
        _ => {}
    }

    if let Some(reason) = path_outside_workspace(&words[index..], workspace) {
        return Some(reason);
    }
    None
}

fn path_outside_workspace(words: &[String], workspace: Option<&Path>) -> Option<String> {
    let Some(workspace) = workspace else {
        // Without a workspace root, any path-looking argument is unproven.
        if words.iter().skip(1).any(|word| looks_like_path(word)) {
            return Some("path cannot be checked against the workspace".into());
        }
        return None;
    };
    let root = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    for word in words.iter().skip(1) {
        let candidate = path_token(word);
        let Some(candidate) = candidate else {
            continue;
        };
        if candidate.starts_with('~') {
            return Some(format!("targets `{candidate}` outside the workspace"));
        }
        let joined = if Path::new(candidate).is_absolute() {
            PathBuf::from(candidate)
        } else {
            root.join(candidate)
        };
        let resolved = joined
            .canonicalize()
            .unwrap_or_else(|_| normalize_path(&joined));
        if !resolved.starts_with(&root) {
            return Some(format!(
                "targets `{}` outside the workspace",
                resolved.display()
            ));
        }
    }
    None
}

fn path_token(word: &str) -> Option<&str> {
    if let Some((_, value)) = word.split_once('=')
        && looks_like_path(value)
    {
        return Some(value);
    }
    if looks_like_path(word) {
        Some(word)
    } else {
        None
    }
}

fn looks_like_path(word: &str) -> bool {
    word.starts_with('/')
        || word.starts_with("./")
        || word.starts_with("../")
        || word.starts_with('~')
        || word.contains('/')
        || word == ".."
}

/// Resolve `.` and `..` without requiring the path to exist.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn program_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Split a segment into words, honoring quotes. Unbalanced quotes are kept as
/// one word so the caller still sees the raw text.
fn shell_words(segment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let chars = segment.chars();
    let mut quote: Option<char> = None;
    for ch in chars {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("workspace");
        fs::write(dir.path().join("note.txt"), "hello\n").expect("write");
        fs::create_dir(dir.path().join("src")).expect("mkdir");
        dir
    }

    #[test]
    fn read_only_commands_inside_the_workspace_are_allowed() {
        let dir = workspace();
        for command in [
            "pwd",
            "ls -la",
            "cat note.txt",
            "grep -n hello note.txt",
            "git status && git diff --stat",
            "wc -l note.txt; tail -5 note.txt",
            "rg TODO src | wc -l",
            "find src -name '*.rs'",
            "sed -n '1,5p' note.txt",
            "git log --oneline | head -5",
        ] {
            assert_eq!(
                ask_mode_shell_block_reason(command, Some(dir.path())),
                None,
                "{command}"
            );
        }
    }

    #[test]
    fn writes_interpreters_and_outside_paths_must_ask() {
        let dir = workspace();
        let outside = dir.path().parent().expect("parent").join("nca-outside-ask");
        for command in [
            "echo hi > out.txt",
            "echo hi >> out.txt",
            "cat note.txt | tee out.txt",
            "cp note.txt copy.txt",
            "mv note.txt moved.txt",
            "rm note.txt",
            "sed -i '' 's/a/b/' note.txt",
            "touch new.txt",
            "mkdir build",
            "chmod 644 note.txt",
            "dd if=note.txt of=copy.txt",
            "python3 -c 'print(1)'",
            "python -c 'import shutil'",
            "node -e 'console.log(1)'",
            "bash -c 'ls'",
            "sh -c 'ls'",
            "ls | python3 -c 'import sys'",
            "cat note.txt && rm note.txt",
            "echo $(pwd)",
            "ls `pwd`",
            "cargo test",
            &format!("ls {}", outside.display()),
            "cat ../secret.txt",
            "cat /etc/passwd",
        ] {
            let reason = ask_mode_shell_block_reason(command, Some(dir.path()));
            assert!(reason.is_some(), "{command} -> {reason:?}");
        }
    }
}
