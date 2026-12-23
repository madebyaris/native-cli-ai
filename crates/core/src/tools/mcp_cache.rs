//! Persistent MCP tool-schema cache.
//!
//! Warm startup registers cached tools without spawning servers. Secrets are
//! not written: fingerprints use env/header *names*, never values.

use nca_common::config::{McpServerConfig, workspace_cache_dir};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const CACHE_VERSION: u32 = 1;
const CACHE_FILE: &str = "mcp-tools.json";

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
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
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
    let parts = vec![
        server.name.clone(),
        server.command.clone(),
        server.args.join("\u{1f}"),
        server.url.clone().unwrap_or_default(),
        server
            .cwd
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        server.env.keys().cloned().collect::<Vec<_>>().join(","),
        server.headers.keys().cloned().collect::<Vec<_>>().join(","),
        server.bearer_token_env.clone().unwrap_or_default(),
        command_stamp(server),
    ];
    parts.join("|")
}

fn command_stamp(server: &McpServerConfig) -> String {
    if server.command.is_empty() {
        return String::new();
    }
    let path = Path::new(&server.command);
    let meta = fs::metadata(path).ok();
    match meta.and_then(|m| m.modified().ok()) {
        Some(modified) => modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs().to_string())
            .unwrap_or_default(),
        None => String::new(),
    }
}
