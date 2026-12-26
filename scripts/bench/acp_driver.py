"""ACP initialize / session/new / long-reply measurements."""

from __future__ import annotations

import json
import os
import statistics
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from fixtures import isolate_env
from memory import linux_rss_kb, sample_rss_kb


def sse_body(chunks: list[str]) -> bytes:
    parts = []
    for chunk in chunks:
        payload = json.dumps(
            {"choices": [{"delta": {"content": chunk}, "index": 0, "finish_reason": None}]}
        )
        parts.append(f"data: {payload}\n\n")
    parts.append(
        'data: {"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":4}}\n\ndata: [DONE]\n\n'
    )
    return "".join(parts).encode()


class FakeProvider(BaseHTTPRequestHandler):
    chunks: list[str] = ["hello"]

    def log_message(self, format, *args):  # noqa: A003
        return

    def do_GET(self):  # noqa: N802
        body = b'{"data":[{"id":"acp-test-model","context_length":32000}]}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):  # noqa: N802
        length = int(self.headers.get("Content-Length", "0"))
        _ = self.rfile.read(length)
        body = sse_body(self.chunks)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def start_provider(chunks: list[str]) -> tuple[ThreadingHTTPServer, str]:
    FakeProvider.chunks = chunks
    server = ThreadingHTTPServer(("127.0.0.1", 0), FakeProvider)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    host, port = server.server_address
    return server, f"http://{host}:{port}"


def write_acp_workspace(home: Path, workspace: Path, base_url: str) -> None:
    product = home / ".local/share/ncacli"
    product.mkdir(parents=True, exist_ok=True)
    (workspace / ".nca").mkdir(parents=True, exist_ok=True)
    config = (
        '[provider]\ndefault = "custom"\n\n'
        "[provider.custom]\n"
        'api_key = "test-key"\n'
        f'base_url = "{base_url}"\n'
        'model = "acp-test-model"\n'
        'compatibility = "openai"\n'
    )
    (workspace / ".nca" / "config.local.toml").write_text(config, encoding="utf-8")
    (product / "config.toml").write_text(config, encoding="utf-8")


class AcpClient:
    def __init__(self, binary: Path, workspace: Path, env: dict[str, str]):
        self.proc = subprocess.Popen(
            [str(binary), "acp"],
            cwd=workspace,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self.next_id = 1

    def request(self, method: str, params: dict) -> dict:
        assert self.proc.stdin and self.proc.stdout
        req_id = self.next_id
        self.next_id += 1
        payload = {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}
        self.proc.stdin.write((json.dumps(payload) + "\n").encode())
        self.proc.stdin.flush()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError("ACP process closed stdout")
            message = json.loads(line)
            if message.get("id") == req_id:
                if "error" in message:
                    raise RuntimeError(message["error"])
                return message.get("result") or {}

    def notify_read_until_prompt_done(self, req_id: int) -> None:
        assert self.proc.stdout
        while True:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError("ACP process closed stdout")
            message = json.loads(line)
            if message.get("id") == req_id:
                return

    def close(self) -> None:
        self.proc.kill()
        self.proc.wait(timeout=5)


def measure_new_chat(binary: Path, runs: int = 20) -> dict:
    samples = []
    rss_samples = []
    for _ in range(runs):
        import tempfile

        with tempfile.TemporaryDirectory(prefix="nca-acp-new-") as tmp:
            root = Path(tmp)
            home = root / "home"
            workspace = root / "ws"
            home.mkdir()
            workspace.mkdir()
            server, url = start_provider(["ok"])
            try:
                write_acp_workspace(home, workspace, url)
                env = isolate_env(home)
                env["NCA_SKIP_CONTEXT_API"] = "1"
                client = AcpClient(binary, workspace, env)
                try:
                    client.request(
                        "initialize",
                        {
                            "protocolVersion": 1,
                            "clientCapabilities": {},
                            "clientInfo": {"name": "bench", "version": "0"},
                        },
                    )
                    start = time.perf_counter()
                    client.request(
                        "session/new",
                        {"cwd": str(workspace), "mcpServers": []},
                    )
                    samples.append((time.perf_counter() - start) * 1000.0)
                    rss = sample_rss_kb(client.proc.pid, timeout_s=0.2)
                    if rss is not None:
                        rss_samples.append(rss)
                finally:
                    client.close()
            finally:
                server.shutdown()
    return {
        "runs": runs,
        "session_new_median_ms": statistics.median(samples),
        "session_new_p95_ms": sorted(samples)[max(0, int(0.95 * (len(samples) - 1)))],
        "rss_median_kb": statistics.median(rss_samples) if rss_samples else None,
        "rss_median_mb": (statistics.median(rss_samples) / 1024.0) if rss_samples else None,
    }


def measure_long_reply(binary: Path, chunks: int = 2000, runs: int = 5) -> dict:
    cpu_samples = []
    wall_samples = []
    text = ["token "] * chunks
    for _ in range(runs):
        import tempfile

        with tempfile.TemporaryDirectory(prefix="nca-acp-stream-") as tmp:
            root = Path(tmp)
            home = root / "home"
            workspace = root / "ws"
            home.mkdir()
            workspace.mkdir()
            server, url = start_provider(text)
            try:
                write_acp_workspace(home, workspace, url)
                env = isolate_env(home)
                env["NCA_SKIP_CONTEXT_API"] = "1"
                client = AcpClient(binary, workspace, env)
                try:
                    client.request(
                        "initialize",
                        {
                            "protocolVersion": 1,
                            "clientCapabilities": {},
                            "clientInfo": {"name": "bench", "version": "0"},
                        },
                    )
                    session = client.request(
                        "session/new",
                        {"cwd": str(workspace), "mcpServers": []},
                    )
                    session_id = session["sessionId"]
                    assert client.proc.stdin
                    req_id = client.next_id
                    client.next_id += 1
                    payload = {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "method": "session/prompt",
                        "params": {
                            "sessionId": session_id,
                            "prompt": [{"type": "text", "text": "write a long reply"}],
                        },
                    }
                    start_wall = time.perf_counter()
                    start_cpu = cpu_seconds(client.proc.pid)
                    client.proc.stdin.write((json.dumps(payload) + "\n").encode())
                    client.proc.stdin.flush()
                    client.notify_read_until_prompt_done(req_id)
                    wall_samples.append(time.perf_counter() - start_wall)
                    end_cpu = cpu_seconds(client.proc.pid)
                    if start_cpu is not None and end_cpu is not None:
                        cpu_samples.append(max(0.0, end_cpu - start_cpu))
                finally:
                    client.close()
            finally:
                server.shutdown()
    return {
        "chunks": chunks,
        "runs": runs,
        "cpu_median_s": statistics.median(cpu_samples) if cpu_samples else None,
        "wall_median_s": statistics.median(wall_samples) if wall_samples else None,
    }


def cpu_seconds(pid: int) -> float | None:
    try:
        stat = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except FileNotFoundError:
        return None
    # utime + stime are fields 14 and 15 (1-based) after the comm field.
    rparen = stat.rfind(")")
    fields = stat[rparen + 2 :].split()
    ticks = os.sysconf("SC_CLK_TCK")
    utime = int(fields[11])
    stime = int(fields[12])
    return (utime + stime) / ticks
