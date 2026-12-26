#!/usr/bin/env python3
"""Offline ACP training session for P2.1 link-time ordering.

Runs one short `nca acp` session against a loopback fake provider:
initialize, session/new, one short session/prompt, session/list.

No external network and no real API keys: the provider is a stub HTTP
server on 127.0.0.1, the workspace config points the custom provider at
it, real provider keys are stripped from the environment, and the model
catalog lookup is disabled (NCA_SKIP_CONTEXT_API=1).

The `nca` process is optionally wrapped in valgrind/callgrind so the
caller (ordered-build.sh) can profile startup and session creation.
"""

from __future__ import annotations

import argparse
import json
import os
import select
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

FAKE_MODEL = "p21-fake-model"
SSE_BODY = (
    b'data: {"choices":[{"delta":{"content":"ok"},"index":0,"finish_reason":null}]}\n\n'
    b'data: {"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":2}}\n\n'
    b"data: [DONE]\n\n"
)
MODELS_BODY = b'{"data":[{"id":"p21-fake-model","context_length":32000}]}'


class FakeProvider(BaseHTTPRequestHandler):
    def log_message(self, format, *args):  # noqa: A003 - stdlib signature
        return

    def do_GET(self):  # noqa: N802 - stdlib signature
        self._reply(200, "application/json", MODELS_BODY)

    def do_POST(self):  # noqa: N802 - stdlib signature
        length = int(self.headers.get("Content-Length", "0"))
        if length:
            self.rfile.read(length)
        self._reply(200, "text/event-stream", SSE_BODY)

    def _reply(self, status: int, content_type: str, body: bytes) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def start_provider() -> tuple[ThreadingHTTPServer, str]:
    server = ThreadingHTTPServer(("127.0.0.1", 0), FakeProvider)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    host, port = server.server_address
    return server, f"http://{host}:{port}"


def isolate_env(home: Path) -> dict[str, str]:
    env = os.environ.copy()
    env["HOME"] = str(home)
    env["NCA_HOME"] = str(home / ".local/share/ncacli")
    env["XDG_DATA_HOME"] = str(home / ".local/share")
    env["XDG_RUNTIME_DIR"] = str(home / "run")
    Path(env["XDG_RUNTIME_DIR"]).mkdir(parents=True, exist_ok=True)
    env["NCA_SKIP_CONTEXT_API"] = "1"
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
        "COMMAND_CODE_API_KEY",
        "COMMAND_CODE_BASE_URL",
        "COMMAND_CODE_MODEL",
        "DASHSCOPE_API_KEY",
        "ALIBABA_API_KEY",
        "NCA_MODEL",
        "NCA_DEFAULT_PROVIDER",
        "RUSTFLAGS",
    ]:
        env.pop(key, None)
    return env


def write_workspace_config(workspace: Path, base_url: str) -> None:
    local = workspace / ".nca"
    local.mkdir(parents=True, exist_ok=True)
    (local / "config.local.toml").write_text(
        '[provider]\ndefault = "custom"\n\n'
        "[provider.custom]\n"
        'api_key = "p21-training-key"\n'
        f'base_url = "{base_url}"\n'
        f'model = "{FAKE_MODEL}"\n'
        'compatibility = "openai"\n',
        encoding="utf-8",
    )


class AcpTrainingClient:
    def __init__(
        self,
        command: list[str],
        workspace: Path,
        env: dict[str, str],
        timeout_s: float,
    ) -> None:
        self.proc = subprocess.Popen(
            command,
            cwd=workspace,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        self.next_id = 1
        self.timeout_s = timeout_s
        self._buffer = b""

    def _read_line(self, deadline: float) -> bytes:
        assert self.proc.stdout is not None
        fd = self.proc.stdout.fileno()
        while b"\n" not in self._buffer:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"timed out after {self.timeout_s:.0f}s waiting for ACP reply")
            ready, _, _ = select.select([fd], [], [], remaining)
            if not ready:
                raise TimeoutError(f"timed out after {self.timeout_s:.0f}s waiting for ACP reply")
            chunk = os.read(fd, 65536)
            if not chunk:
                raise RuntimeError("ACP process closed stdout")
            self._buffer += chunk
        line, self._buffer = self._buffer.split(b"\n", 1)
        return line

    def _send(self, payload: dict) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write((json.dumps(payload) + "\n").encode())
        self.proc.stdin.flush()

    def request(self, method: str, params: dict) -> dict:
        req_id = self.next_id
        self.next_id += 1
        self._send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
        deadline = time.monotonic() + self.timeout_s
        while True:
            message = json.loads(self._read_line(deadline))
            if message.get("method") == "session/request_permission" and "id" in message:
                self._send(
                    {
                        "jsonrpc": "2.0",
                        "id": message["id"],
                        "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
                    }
                )
                continue
            if message.get("id") == req_id:
                if "error" in message:
                    raise RuntimeError(f"{method} failed: {message['error']}")
                return message.get("result") or {}

    def close(self) -> None:
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
        except BrokenPipeError:
            pass
        try:
            self.proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=10)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, help="path to the profile nca binary")
    parser.add_argument(
        "--callgrind-out",
        default="",
        help="optional callgrind output prefix; the ACP run is wrapped in valgrind when set",
    )
    parser.add_argument("--workdir", default="", help="training workspace (default: temp dir)")
    parser.add_argument(
        "--stop-after",
        choices=["initialize", "session-new", "full"],
        default="full",
        help="stop after this step (default: full session including prompt and list)",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=float(os.environ.get("P21_TRAINING_TIMEOUT_S", "300")),
        help="per-request timeout in seconds (default 300; valgrind is slow)",
    )
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    if not binary.is_file():
        print(f"training: binary not found: {binary}", file=sys.stderr)
        return 1

    server, base_url = start_provider()
    try:
        if args.workdir:
            root = Path(args.workdir)
            root.mkdir(parents=True, exist_ok=True)
            tempdir = None
        else:
            tempdir = tempfile.TemporaryDirectory(prefix="p21-training-")
            root = Path(tempdir.name)
        home = root / "home"
        workspace = root / "ws"
        home.mkdir(parents=True, exist_ok=True)
        workspace.mkdir(parents=True, exist_ok=True)
        write_workspace_config(workspace, base_url)
        env = isolate_env(home)

        command = [str(binary), "acp"]
        if args.callgrind_out:
            command = [
                "valgrind",
                "--tool=callgrind",
                f"--callgrind-out-file={args.callgrind_out}",
                "--trace-children=no",
                str(binary),
                "acp",
            ]

        client = AcpTrainingClient(command, workspace, env, args.timeout)
        try:
            client.request(
                "initialize",
                {
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "p21-training", "version": "0"},
                },
            )
            print("training: initialize ok", flush=True)
            if args.stop_after != "initialize":
                session = client.request("session/new", {"cwd": str(workspace), "mcpServers": []})
                session_id = session["sessionId"]
                print(f"training: session/new ok ({session_id})", flush=True)
                if args.stop_after == "full":
                    try:
                        client.request(
                            "session/prompt",
                            {
                                "sessionId": session_id,
                                "prompt": [{"type": "text", "text": "ping"}],
                            },
                        )
                        print("training: session/prompt ok (fake provider)", flush=True)
                    except Exception as error:  # noqa: BLE001 - training must continue to session/list
                        print(f"training: WARNING session/prompt failed: {error}", file=sys.stderr)
                    client.request("session/list", {"cwd": str(workspace)})
                    print("training: session/list ok", flush=True)
        finally:
            client.close()
        if tempdir is not None:
            tempdir.cleanup()
    finally:
        server.shutdown()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
