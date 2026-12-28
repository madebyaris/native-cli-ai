//! Secret redaction and output leak scanning.

use serde::Serialize;
use std::env;
use std::path::{Path, PathBuf};

/// Environment variable names that hold provider API keys.
pub const KNOWN_SECRET_ENV_VARS: &[&str] = &[
    "COMMAND_CODE_API_KEY",
    "MINIMAX_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENROUTER_API_KEY",
    "TRUSTEDROUTER_API_KEY",
    "DASHSCOPE_API_KEY",
    "ALIBABA_API_KEY",
    "CUSTOM_PROVIDER_API_KEY",
];

const KNOWN_KEY_PREFIXES: &[(&str, &str)] = &[
    ("anthropic-api-key-prefix", "sk-ant-"),
    ("openai-api-key-prefix", "sk-proj-"),
    ("openrouter-api-key-prefix", "sk-or-v1-"),
];

/// Collect non-empty secret values from known provider env vars plus any extra env names.
pub fn collect_env_secrets(extra_env_names: &[&str]) -> Vec<String> {
    collect_named_env_secrets(extra_env_names)
        .into_iter()
        .map(|(_, val)| val)
        .collect()
}

/// Collect `(env_name, value)` pairs for known provider env vars plus any extra env names.
pub fn collect_named_env_secrets(extra_env_names: &[&str]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in KNOWN_SECRET_ENV_VARS
        .iter()
        .copied()
        .chain(extra_env_names.iter().copied())
    {
        if out.iter().any(|(existing, _)| existing == name) {
            continue;
        }
        if let Ok(val) = env::var(name) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.push((name.to_string(), trimmed.to_string()));
            }
        }
    }
    out
}

/// Replace any occurrence of the given secret values with `[REDACTED]`.
pub fn redact_secrets(text: &str, secrets: &[String]) -> String {
    if text.is_empty() || secrets.is_empty() {
        return text.to_string();
    }
    let mut sorted: Vec<&str> = secrets
        .iter()
        .map(|s| s.trim())
        .filter(|s| s.len() >= 4)
        .collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
    sorted.dedup();

    let mut out = text.to_string();
    for secret in sorted {
        if out.contains(secret) {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

/// Convenience wrapper that redacts all known provider API key env vars from `text`.
pub fn redact_env_secrets(text: &str) -> String {
    let secrets = collect_env_secrets(&[]);
    redact_secrets(text, &secrets)
}

/// A potential secret leak found in a file. Never stores the secret value itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeakFinding {
    pub path: PathBuf,
    pub line: usize,
    pub label: String,
}

/// Scan a file or directory recursively for leaked secrets or known key prefixes.
pub fn scan_path_for_leaks(
    root: &Path,
    named_secrets: &[(String, String)],
) -> std::io::Result<Vec<LeakFinding>> {
    let mut findings = Vec::new();
    scan_recursive(root, named_secrets, &mut findings)?;
    Ok(findings)
}

fn scan_recursive(
    path: &Path,
    named_secrets: &[(String, String)],
    findings: &mut Vec<LeakFinding>,
) -> std::io::Result<()> {
    let meta = std::fs::metadata(path)?;
    if meta.is_file() {
        scan_file(path, named_secrets, findings)?;
        return Ok(());
    }
    if !meta.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let child = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            scan_recursive(&child, named_secrets, findings)?;
        } else if file_type.is_file() {
            scan_file(&child, named_secrets, findings)?;
        }
    }
    Ok(())
}

fn scan_file(
    path: &Path,
    named_secrets: &[(String, String)],
    findings: &mut Vec<LeakFinding>,
) -> std::io::Result<()> {
    let bytes = std::fs::read(path)?;
    // Skip obvious binary files containing NUL bytes.
    if bytes.contains(&0) {
        return Ok(());
    }
    let content = String::from_utf8_lossy(&bytes);
    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        for (env_name, secret) in named_secrets {
            let s = secret.trim();
            if s.len() >= 6 && line.contains(s) {
                findings.push(LeakFinding {
                    path: path.to_path_buf(),
                    line: line_no,
                    label: format!("env:{env_name}"),
                });
            }
        }
        for (label, prefix) in KNOWN_KEY_PREFIXES {
            if line.contains(prefix) {
                findings.push(LeakFinding {
                    path: path.to_path_buf(),
                    line: line_no,
                    label: (*label).to_string(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_replaces_exact_tokens_longest_first() {
        let secrets = vec!["secret-12345".into(), "secret-12345-extended".into()];
        let raw = "Authorization: Bearer secret-12345-extended and secret-12345";
        let redacted = redact_secrets(raw, &secrets);
        assert_eq!(redacted, "Authorization: Bearer [REDACTED] and [REDACTED]");
        assert!(!redacted.contains("secret-12345"));
    }

    #[test]
    fn scan_path_for_leaks_detects_env_secret_and_prefix_without_exposing_value() {
        let dir = tempfile::tempdir().expect("tempdir");
        let leaked = dir.path().join("out.txt");
        std::fs::write(
            &leaked,
            "clean line\nkey=cmd_live_test_value_9999\nsk-ant-123456\n",
        )
        .expect("write");

        let findings = scan_path_for_leaks(
            dir.path(),
            &[(
                "COMMAND_CODE_API_KEY".into(),
                "cmd_live_test_value_9999".into(),
            )],
        )
        .expect("scan");

        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].line, 2);
        assert_eq!(findings[0].label, "env:COMMAND_CODE_API_KEY");
        assert_eq!(findings[1].line, 3);
        assert_eq!(findings[1].label, "anthropic-api-key-prefix");
        let serialized = serde_json::to_string(&findings).expect("json");
        assert!(!serialized.contains("cmd_live_test_value_9999"));
    }
}
