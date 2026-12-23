"""Deterministic session, config, and mock MCP fixtures."""

from __future__ import annotations

import json
import os
from datetime import datetime, timedelta, timezone
from pathlib import Path


def isolate_env(home: Path) -> dict[str, str]:
    env = os.environ.copy()
    env["HOME"] = str(home)
    env["NCA_HOME"] = str(home / ".local/share/ncacli")
    env["XDG_DATA_HOME"] = str(home / ".local/share")
    env["XDG_RUNTIME_DIR"] = str(home / "run")
    Path(env["XDG_RUNTIME_DIR"]).mkdir(parents=True, exist_ok=True)
    for key in [
        "MINIMAX_API_KEY",
        "MINIMAX_BASE_URL",
        "MINIMAX_MODEL",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "OPENAI_MODEL",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_MODEL",
        "OPENROUTER_API_KEY",
        "OPENROUTER_BASE_URL",
        "OPENROUTER_MODEL",
        "CUSTOM_PROVIDER_API_KEY",
        "CUSTOM_PROVIDER_BASE_URL",
        "CUSTOM_PROVIDER_MODEL",
        "NCA_MODEL",
        "NCA_DEFAULT_PROVIDER",
    ]:
        env.pop(key, None)
    return env


def write_minimal_config(home: Path) -> None:
    product = home / ".local/share/ncacli"
    product.mkdir(parents=True, exist_ok=True)
    (product / "config.toml").write_text(
        '[provider.minimax]\napi_key = "bench-key"\n',
        encoding="utf-8",
    )


def workspace_id_placeholder() -> str:
    return "bench"


def product_sessions_dir(home: Path, workspace: Path) -> Path:
    """Best-effort: nca hashes the canonical workspace path. Create after first nca run if needed."""
    product = home / ".local/share/ncacli/workspaces"
    product.mkdir(parents=True, exist_ok=True)
    # The harness asks nca to resolve the directory by running a cheap command first
    # when generating sessions; this helper is used after that discovery.
    matches = list(product.glob("*/sessions"))
    if matches:
        return matches[0]
    # Fallback used only before the first nca invocation: write legacy sessions and let
    # nca migrate or read them.
    legacy = workspace / ".nca" / "sessions"
    legacy.mkdir(parents=True, exist_ok=True)
    return legacy


def generate_sessions(home: Path, workspace: Path, count: int) -> Path:
    sessions_dir = workspace / ".nca" / "sessions"
    sessions_dir.mkdir(parents=True, exist_ok=True)
    base = datetime(2026, 1, 1, tzinfo=timezone.utc)
    for i in range(count):
        size_class = i % 100
        if size_class == 0:
            body = "L" * 400_000
        elif size_class < 20:
            body = "M" * 24_000
        else:
            body = "S" * 800
        updated = base + timedelta(seconds=i)
        session_id = f"session-bench-{i:05d}"
        payload = {
            "meta": {
                "id": session_id,
                "created_at": (updated - timedelta(minutes=1)).isoformat().replace("+00:00", "Z"),
                "updated_at": updated.isoformat().replace("+00:00", "Z"),
                "workspace": str(workspace.resolve()),
                "model": "MiniMax-M3.1-Flash",
                "status": "completed",
                "pid": None,
                "socket_path": None,
            },
            "messages": [
                {"role": "user", "content": f"task {i}"},
                {"role": "assistant", "content": body},
            ],
            "total_input_tokens": 10,
            "total_output_tokens": 20,
            "estimated_cost_usd": 0.0,
        }
        (sessions_dir / f"{session_id}.json").write_text(
            json.dumps(payload, separators=(",", ":")),
            encoding="utf-8",
        )
    return sessions_dir


def write_mock_mcp_server(path: Path, delay_ms: int) -> Path:
    path.write_text(
        f"""#!/usr/bin/env python3
import json, sys, time
DELAY = {delay_ms} / 1000.0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    mid = req.get("id")
    if method == "initialize":
        time.sleep(DELAY)
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"protocolVersion":"2025-06-18","capabilities":{{}},"serverInfo":{{"name":"mock","version":"0"}}}}}}) + "\\n")
        sys.stdout.flush()
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"tools":[{{"name":"echo","description":"echo","inputSchema":{{"type":"object","properties":{{"message":{{"type":"string"}}}}}}}}]}}}}) + "\\n")
        sys.stdout.flush()
    elif method == "tools/call":
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"content":[{{"type":"text","text":"ok"}}]}}}}) + "\\n")
        sys.stdout.flush()
    elif mid is not None:
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{}}}}) + "\\n")
        sys.stdout.flush()
""",
        encoding="utf-8",
    )
    path.chmod(0o755)
    return path


def write_mcp_config(home: Path, workspace: Path, mock: Path, servers: int) -> None:
    product = home / ".local/share/ncacli"
    product.mkdir(parents=True, exist_ok=True)
    lines = ['[provider.minimax]\napi_key = "bench-key"\n']
    for i in range(servers):
        lines.append("[[mcp.servers]]\n")
        lines.append(f'name = "mock{i}"\n')
        lines.append(f'command = "{sys_executable()}"\n')
        lines.append(f'args = ["{mock}"]\n')
        lines.append("enabled = true\n")
    (product / "config.toml").write_text("".join(lines), encoding="utf-8")
    local = workspace / ".nca"
    local.mkdir(parents=True, exist_ok=True)
    (local / "config.local.toml").write_text("".join(lines), encoding="utf-8")


def sys_executable() -> str:
    return os.environ.get("PYTHON", "python3")
