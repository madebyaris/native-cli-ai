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
    "cmp", "nl", "od", "hexdump", "strings", "column", "paste", "cd", "git", "find",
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

const GIT_BRANCH_READ_FLAGS: &[&str] = &["-a", "-r", "-v", "-vv", "--list", "--show-current"];
const GIT_TAG_READ_FLAGS: &[&str] = &["-l", "--list"];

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
    if let Some(reason) = expandable_syntax(trimmed) {
        return Some(reason);
    }
    if let Some(reason) = unquoted_glob(trimmed) {
        return Some(reason);
    }

    for segment in split_segments(trimmed) {
        if let Some(reason) = segment_block_reason(segment, workspace) {
            return Some(reason);
        }
    }
    None
}

/// Reject expansions the allowlist cannot evaluate: `$VAR`, `${VAR}`,
/// backslash escapes, and brace expansion, except inside single quotes.
fn expandable_syntax(command: &str) -> Option<String> {
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some('\'') if ch == '\'' => quote = None,
            Some('\'') => {}
            Some('"') if ch == '"' => quote = None,
            Some('"') if ch == '\\' || ch == '$' || ch == '{' || ch == '}' => {
                return Some("uses a shell expansion or escape".into());
            }
            Some('"') => {}
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == '\\' || ch == '$' || ch == '{' || ch == '}' => {
                return Some("uses a shell expansion or escape".into());
            }
            None => {}
            Some(_) => {}
        }
    }
    None
}

/// Unquoted `*`, `?`, and `[` expand before the allowlist can see the real
/// paths, and a match may be a symlink that leaves the workspace.
fn unquoted_glob(command: &str) -> Option<String> {
    for segment in split_segments(command) {
        if segment_args_have_unquoted_glob(segment) {
            return Some("uses an unquoted glob".into());
        }
    }
    None
}

fn segment_args_have_unquoted_glob(segment: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut seen_program = false;
    let mut in_word = false;
    for ch in segment.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => in_word = true,
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                in_word = true;
            }
            None if ch.is_whitespace() => {
                if in_word {
                    seen_program = true;
                    in_word = false;
                }
            }
            None if seen_program && matches!(ch, '*' | '?' | '[') => return true,
            None => in_word = true,
        }
    }
    false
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
    if words.first().is_some_and(|word| is_env_assignment(word)) {
        return Some("sets an environment variable".into());
    }
    let index = 0;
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
            if let Some(reason) = git_block_reason(args) {
                return Some(reason);
            }
        }
        "find" => {
            if args.iter().any(|arg| {
                matches!(
                    arg.as_str(),
                    "-delete"
                        | "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                ) || arg.starts_with("-exec")
                    || arg.starts_with("-ok")
            }) {
                return Some("runs mutating `find`".into());
            }
        }
        "sort" => {
            if args.iter().any(|arg| {
                *arg == "-o"
                    || arg.starts_with("-o")
                    || arg.starts_with("--output")
                    || *arg == "--compress-program"
                    || arg.starts_with("--compress-program=")
            }) {
                return Some("runs `sort` with an output file or helper program".into());
            }
        }
        "uniq" => {
            if uniq_writes_output(args) {
                return Some("runs `uniq` with an output file".into());
            }
        }
        "rg" => {
            if args.iter().any(|arg| {
                arg == "--pre"
                    || arg.starts_with("--pre=")
                    || arg == "--pre-glob"
                    || arg.starts_with("--pre-glob=")
                    || arg == "--hostname-bin"
                    || arg.starts_with("--hostname-bin=")
            }) {
                return Some("runs `rg` with a helper program".into());
            }
        }
        "file" => {
            if args.iter().any(|arg| {
                arg == "-C"
                    || arg.starts_with("--compile")
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('C'))
            }) {
                return Some("runs `file` with compile output".into());
            }
        }
        "cd" if args.is_empty() || args.iter().any(|arg| arg == "-") => {
            return Some("runs `cd` without a workspace path".into());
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
        if words.iter().skip(1).any(|word| {
            looks_like_path(word) || attached_option_path(word).is_some_and(looks_like_path)
        }) {
            return Some("path cannot be checked against the workspace".into());
        }
        return None;
    };
    let root = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    for word in words.iter().skip(1) {
        if word.starts_with('-') {
            if let Some(value) = attached_option_path(word)
                && (looks_like_path(value) || value.starts_with(".."))
                && path_escapes(value, &root)
            {
                return Some(format!("targets `{value}` outside the workspace"));
            }
            continue;
        }
        let candidate = word.as_str();
        if candidate.is_empty() {
            continue;
        }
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

/// Path text glued to an option: `--file=/etc/passwd`, `-f../outside`,
/// `-f/etc/patterns`. A bare flag such as `-n` has no attached path.
fn attached_option_path(word: &str) -> Option<&str> {
    if !word.starts_with('-') || word == "-" || word == "--" {
        return None;
    }
    if let Some((_, value)) = word.split_once('=') {
        return (!value.is_empty()).then_some(value);
    }
    if word.starts_with("--") {
        return None;
    }
    let body = &word[1..];
    for (index, _) in body.char_indices() {
        if index == 0 {
            continue;
        }
        let rest = &body[index..];
        if rest.starts_with('/')
            || rest.starts_with('~')
            || rest.starts_with("./")
            || rest.starts_with("../")
            || rest == ".."
        {
            return Some(rest);
        }
    }
    None
}

fn uniq_writes_output(args: &[String]) -> bool {
    let mut positionals = 0usize;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            positionals += args.len() - index - 1;
            break;
        }
        if arg.starts_with('-') && arg != "-" {
            let takes_value = matches!(
                arg,
                "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars"
            );
            if takes_value {
                index += 1;
            }
            index += 1;
            continue;
        }
        positionals += 1;
        index += 1;
    }
    positionals > 1
}

fn path_escapes(candidate: &str, root: &Path) -> bool {
    if candidate.starts_with('~') {
        return true;
    }
    let joined = if Path::new(candidate).is_absolute() {
        PathBuf::from(candidate)
    } else {
        root.join(candidate)
    };
    let resolved = joined
        .canonicalize()
        .unwrap_or_else(|_| normalize_path(&joined));
    !resolved.starts_with(root)
}

fn git_block_reason(args: &[String]) -> Option<String> {
    if args.iter().any(|arg| {
        arg == "-c"
            || arg.starts_with("-c")
            || arg == "-C"
            || arg.starts_with("--config")
            || arg.starts_with("--output")
            || arg == "--ext-diff"
    }) {
        return Some("runs `git` with a config override or output file".into());
    }
    let sub_index = args.iter().position(|arg| !arg.starts_with('-'))?;
    let sub = args[sub_index].as_str();
    if !GIT_READ_ONLY.contains(&sub) {
        return Some(format!("runs `git {sub}`"));
    }
    let rest = &args[sub_index + 1..];
    let allowed = match sub {
        "stash" => {
            rest.first()
                .is_some_and(|arg| arg == "list" || arg == "show")
                && rest
                    .iter()
                    .skip(1)
                    .all(|arg| !arg.starts_with('-') || arg == "-p")
        }
        "branch" => rest
            .iter()
            .all(|arg| GIT_BRANCH_READ_FLAGS.contains(&arg.as_str())),
        "tag" => {
            rest.is_empty()
                || (rest
                    .iter()
                    .any(|arg| GIT_TAG_READ_FLAGS.contains(&arg.as_str()))
                    && rest.iter().all(|arg| {
                        GIT_TAG_READ_FLAGS.contains(&arg.as_str()) || !arg.starts_with('-')
                    }))
        }
        "remote" => {
            rest.is_empty()
                || rest == ["-v"]
                || matches!(rest.first().map(String::as_str), Some("show" | "get-url"))
        }
        "diff" => !rest
            .iter()
            .any(|arg| arg.starts_with("--output") || arg == "--ext-diff"),
        "grep" => !rest.iter().any(|arg| {
            arg == "-O"
                || arg.starts_with("-O")
                || arg == "--open-files-in-pager"
                || arg.starts_with("--open-files-in-pager=")
        }),
        _ => true,
    };
    if allowed {
        None
    } else {
        Some(format!("runs mutating `git {sub}`"))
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
            "git log --oneline | head -5",
            "git stash list",
            "git branch -a",
            "git tag --list",
            "git remote -v",
            "uniq note.txt",
            "rg TODO src",
            "file note.txt",
            "git grep hello",
            "find src -name '*.rs'",
            "cat '*.txt'",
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
            "sed --in-place=.bak 's/a/b/' note.txt",
            "sed -n 's/.*/x/w out.txt' note.txt",
            "sed '1e touch pwned' note.txt",
            "sort -o out.txt note.txt",
            "find src -fprint0 out.txt",
            "git stash",
            "git stash pop",
            "git branch new-branch",
            "git tag v1",
            "git remote add origin https://example.com/repo.git",
            "git diff --output=out.txt",
            "git -c core.pager=cat diff",
            "GIT_EXTERNAL_DIFF=evil git diff",
            "LD_PRELOAD=x ls",
            "echo $HOME",
            "cat \\/etc\\/passwd",
            "echo {a,b}",
            "cd -",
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

    #[cfg(unix)]
    #[test]
    fn workspace_symlink_that_escapes_must_ask() {
        let dir = workspace();
        let outside = dir
            .path()
            .parent()
            .expect("parent")
            .join("nca-symlink-target");
        fs::write(&outside, "secret\n").expect("outside file");
        std::os::unix::fs::symlink(&outside, dir.path().join("symlink_to_etc")).expect("symlink");
        let reason = ask_mode_shell_block_reason("cat symlink_to_etc", Some(dir.path()));
        assert!(reason.is_some(), "{reason:?}");
        let _ = fs::remove_file(outside);
    }

    #[test]
    fn write_and_exec_flags_must_ask() {
        let dir = workspace();
        for command in [
            "uniq note.txt out.txt",
            "rg --pre cat TODO src",
            "rg --pre=cat TODO src",
            "rg --pre-glob '*.txt' TODO",
            "rg --hostname-bin hostname TODO",
            "sort --compress-program=gzip note.txt",
            "git grep -O less hello",
            "git grep --open-files-in-pager=less hello",
            "file -C -m note.txt",
            "file --compile -m note.txt",
        ] {
            let reason = ask_mode_shell_block_reason(command, Some(dir.path()));
            assert!(reason.is_some(), "{command} -> {reason:?}");
        }
    }

    #[test]
    fn unquoted_globs_must_ask() {
        let dir = workspace();
        for command in ["cat *", "cat *.txt", "cat note.???", "cat note[.]txt"] {
            let reason = ask_mode_shell_block_reason(command, Some(dir.path()));
            assert!(reason.is_some(), "{command} -> {reason:?}");
        }
    }

    #[test]
    fn option_attached_paths_must_stay_inside_the_workspace() {
        let dir = workspace();
        for command in [
            "grep -f../outside note.txt",
            "rg -f/etc/patterns src",
            "grep --file=/etc/passwd note.txt",
        ] {
            let reason = ask_mode_shell_block_reason(command, Some(dir.path()));
            assert!(reason.is_some(), "{command} -> {reason:?}");
        }
    }
}
