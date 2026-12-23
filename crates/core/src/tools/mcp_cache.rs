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

const CACHE_VERSION: u32 = 2;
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
    let Ok(lock) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    else {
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
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
    unlock_exclusive(&lock);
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
    hasher.update(server.name.as_bytes());
    hasher.update([0]);
    hasher.update(server.command.as_bytes());
    hasher.update([0]);
    hasher.update(server.args.join("\u{1f}").as_bytes());
    hasher.update([0]);
    hasher.update(server.url.as_deref().unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(
        server
            .cwd
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
            .as_bytes(),
    );
    hasher.update([0]);
    for (key, value) in &server.env {
        hasher.update(key.as_bytes());
        hasher.update([0]);
        hasher.update(value.as_bytes());
        hasher.update([0]);
    }
    for (key, value) in &server.headers {
        hasher.update(key.as_bytes());
        hasher.update([0]);
        hasher.update(value.as_bytes());
        hasher.update([0]);
    }
    hasher.update(server.bearer_token_env.as_deref().unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(command_stamp(server).as_bytes());
    format!("{:x}", hasher.finalize())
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
