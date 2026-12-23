//! Persistent MCP tool-schema cache.
//!
//! Warm startup registers cached tools without spawning servers. Fingerprints
//! are hashed so command arguments, URLs, and environment values are not stored.

use nca_common::config::{McpServerConfig, workspace_cache_dir};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const CACHE_VERSION: u32 = 3;
const CACHE_FILE: &str = "mcp-tools.json";
const LOCK_FILE: &str = "mcp-tools.lock";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedTool {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedServer {
    fingerprint: String,
    tools: Vec<CachedTool>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    servers: BTreeMap<String, CachedServer>,
}

pub fn load_cached_tools(
    workspace_root: &Path,
    server: &McpServerConfig,
) -> Option<Vec<CachedTool>> {
    let path = cache_path(workspace_root)?;
    let cache = read_cache(&path)?;
    if cache.version != CACHE_VERSION {
        return None;
    }
    let entry = cache.servers.get(&server.name)?;
    if entry.fingerprint != fingerprint(server) {
        return None;
    }
    Some(entry.tools.clone())
}

pub fn store_cached_tools(workspace_root: &Path, server: &McpServerConfig, tools: &[CachedTool]) {
    let Some(path) = cache_path(workspace_root) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lock_path = path.with_file_name(LOCK_FILE);
    let Ok(lock) = open_lock_file(&lock_path) else {
        return;
    };
    if lock_exclusive(&lock).is_err() {
        return;
    }
    let mut cache = read_cache(&path).unwrap_or_default();
    cache.version = CACHE_VERSION;
    cache.servers.insert(
        server.name.clone(),
        CachedServer {
            fingerprint: fingerprint(server),
            tools: tools.to_vec(),
        },
    );
    if let Ok(json) = serde_json::to_vec(&cache) {
        let tmp = unique_tmp_path(&path);
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
        let _ = fs::remove_file(&tmp);
    }
    unlock_exclusive(&lock);
}

fn unique_tmp_path(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("mcp-tools");
    path.with_file_name(format!(
        "{name}.tmp.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn cache_path(workspace_root: &Path) -> Option<PathBuf> {
    workspace_cache_dir(workspace_root)
        .ok()
        .map(|dir| dir.join(CACHE_FILE))
}

fn read_cache(path: &Path) -> Option<CacheFile> {
    let json = fs::read(path).ok()?;
    serde_json::from_slice(&json).ok()
}

fn fingerprint(server: &McpServerConfig) -> String {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, b"name", Some(server.name.as_str()));
    hash_field(&mut hasher, b"command", Some(server.command.as_str()));
    hasher.update(b"args");
    hasher.update((server.args.len() as u64).to_le_bytes());
    for arg in &server.args {
        hash_bytes(&mut hasher, arg.as_bytes());
    }
    hash_field(&mut hasher, b"url", server.url.as_deref());
    hash_field(
        &mut hasher,
        b"cwd",
        server
            .cwd
            .as_ref()
            .map(|path| path.to_string_lossy())
            .as_deref(),
    );
    hasher.update(b"env");
    hasher.update((server.env.len() as u64).to_le_bytes());
    for (key, value) in &server.env {
        hash_bytes(&mut hasher, key.as_bytes());
        hash_bytes(&mut hasher, value.as_bytes());
    }
    hasher.update(b"headers");
    hasher.update((server.headers.len() as u64).to_le_bytes());
    for (key, value) in &server.headers {
        hash_bytes(&mut hasher, key.as_bytes());
        hash_bytes(&mut hasher, value.as_bytes());
    }
    hash_field(&mut hasher, b"bearer", server.bearer_token_env.as_deref());
    hash_field(&mut hasher, b"stamp", Some(&command_stamp(server)));
    format!("{:x}", hasher.finalize())
}

fn hash_field(hasher: &mut Sha256, label: &[u8], value: Option<&str>) {
    hasher.update(label);
    match value {
        Some(value) => {
            hasher.update([1]);
            hash_bytes(hasher, value.as_bytes());
        }
        None => hasher.update([0]),
    }
}

fn hash_bytes(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
}

fn command_stamp(server: &McpServerConfig) -> String {
    if server.command.is_empty() {
        return String::new();
    }
    let path = resolve_command(&server.command);
    let meta = fs::metadata(&path).ok();
    match meta.and_then(|m| m.modified().ok()) {
        Some(modified) => modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos().to_string())
            .unwrap_or_default(),
        None => String::new(),
    }
}

fn resolve_command(command: &str) -> PathBuf {
    let path = Path::new(command);
    if path.is_absolute() || command.contains(std::path::MAIN_SEPARATOR) {
        return path.to_path_buf();
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(command);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    path.to_path_buf()
}

fn open_lock_file(path: &Path) -> Result<fs::File, String> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
        let start = std::time::Instant::now();
        loop {
            match options.open(path) {
                Ok(file) => return Ok(file),
                Err(error)
                    if error.kind() == std::io::ErrorKind::PermissionDenied
                        || error.raw_os_error() == Some(32) =>
                {
                    if start.elapsed() > std::time::Duration::from_secs(5) {
                        return Err(error.to_string());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    #[cfg(not(windows))]
    {
        options.open(path).map_err(|e| e.to_string())
    }
}

fn lock_exclusive(file: &fs::File) -> Result<(), String> {
    #[cfg(unix)]
    {
        rustix::fs::flock(file, rustix::fs::FlockOperation::LockExclusive)
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
    Ok(())
}

fn unlock_exclusive(file: &fs::File) {
    #[cfg(unix)]
    {
        let _ = rustix::fs::flock(file, rustix::fs::FlockOperation::Unlock);
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn server() -> McpServerConfig {
        McpServerConfig {
            name: "demo".into(),
            command: "mcp-server".into(),
            args: vec!["a".into(), "b".into()],
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            bearer_token_env: None,
            enabled: true,
        }
    }

    #[test]
    fn fingerprint_distinguishes_joined_arguments() {
        let mut split = server();
        split.args = vec!["a".into(), "b".into()];
        let mut joined = server();
        joined.args = vec!["a\u{1f}b".into()];
        assert_ne!(fingerprint(&split), fingerprint(&joined));
    }

    #[test]
    fn fingerprint_distinguishes_env_from_headers() {
        let mut with_env = server();
        with_env.env.insert("TOKEN".into(), "secret".into());
        let mut with_header = server();
        with_header.headers.insert("TOKEN".into(), "secret".into());
        assert_ne!(fingerprint(&with_env), fingerprint(&with_header));
    }

    #[test]
    fn fingerprint_distinguishes_absent_and_empty_url() {
        let mut absent = server();
        absent.url = None;
        let mut empty = server();
        empty.url = Some(String::new());
        assert_ne!(fingerprint(&absent), fingerprint(&empty));
    }

    #[test]
    fn fingerprint_changes_when_an_env_value_changes() {
        let mut first = server();
        first.env.insert("TOKEN".into(), "one".into());
        let mut second = server();
        second.env.insert("TOKEN".into(), "two".into());
        assert_ne!(fingerprint(&first), fingerprint(&second));
    }

    #[test]
    fn cache_file_never_stores_raw_credentials() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("NCA_HOME");
        unsafe { std::env::set_var("NCA_HOME", home.path()) };

        let mut config = server();
        config
            .env
            .insert("API_TOKEN".into(), "super-secret-token".into());
        config.url = Some("https://mcp.example/secret-path".into());
        config.args = vec!["--header=Authorization: bearer-secret".into()];
        store_cached_tools(
            workspace.path(),
            &config,
            &[CachedTool {
                name: "echo".into(),
                description: Some("echo".into()),
                parameters: serde_json::json!({}),
            }],
        );

        let cache = workspace_cache_dir(workspace.path())
            .unwrap()
            .join(CACHE_FILE);
        let raw = std::fs::read_to_string(&cache).unwrap_or_default();
        match previous {
            Some(value) => unsafe { std::env::set_var("NCA_HOME", value) },
            None => unsafe { std::env::remove_var("NCA_HOME") },
        }
        assert!(!raw.contains("super-secret-token"), "{raw}");
        assert!(!raw.contains("secret-path"), "{raw}");
        assert!(!raw.contains("bearer-secret"), "{raw}");
        assert!(raw.contains("fingerprint"), "{raw}");
    }
}
