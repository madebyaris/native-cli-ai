#!/usr/bin/env python3
"""Reproducible nca performance harness. Standard library only."""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from fixtures import generate_sessions, isolate_env, write_minimal_config
from memory import linux_rss_kb, sample_rss_kb


def median(values: list[float]) -> float:
    return statistics.median(values) if values else float("nan")


def percentile(values: list[float], p: float) -> float:
    if not values:
        return float("nan")
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, int(round((p / 100.0) * (len(ordered) - 1)))))
    return ordered[idx]


def run_once(argv: list[str], env: dict[str, str], cwd: Path, timeout: float = 30.0) -> tuple[float, int, str, str]:
    start = time.perf_counter()
    proc = subprocess.run(
        argv,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - start) * 1000.0
    return elapsed_ms, proc.returncode, proc.stdout.decode("utf-8", "replace"), proc.stderr.decode("utf-8", "replace")


def bench_cmd(argv: list[str], env: dict[str, str], cwd: Path, warmup: int, runs: int, ignore_failure: bool = False) -> dict:
    for _ in range(warmup):
        run_once(argv, env, cwd)
    samples = []
    last_code = 0
    last_err = ""
    for _ in range(runs):
        elapsed, code, _out, err = run_once(argv, env, cwd)
        last_code = code
        last_err = err
        if code != 0 and not ignore_failure:
            raise RuntimeError(f"{argv} exited {code}: {err}")
        samples.append(elapsed)
    return {
        "argv": argv,
        "runs": runs,
        "median_ms": median(samples),
        "p95_ms": percentile(samples, 95),
        "min_ms": min(samples),
        "max_ms": max(samples),
        "exit_code": last_code,
        "stderr_tail": last_err[-400:],
    }


def host_meta() -> dict:
    return {
        "os": platform.platform(),
        "machine": platform.machine(),
        "python": sys.version.split()[0],
        "cpu_count": os.cpu_count(),
    }


def startup_group(nca: Path, fx: Path | None, runs: int) -> dict:
    results = {"true": None, "nca": {}, "fx": {}}
    with tempfile.TemporaryDirectory(prefix="nca-bench-startup-") as tmp:
        root = Path(tmp)
        workspace = root / "ws"
        home = root / "home"
        workspace.mkdir()
        home.mkdir()
        env = isolate_env(home)
        write_minimal_config(home)
        results["true"] = bench_cmd(["/bin/true"], env, workspace, warmup=10, runs=runs)
        for name, argv in [
            ("version", [str(nca), "--version"]),
            ("help", [str(nca), "--help"]),
            ("sessions_json_empty", [str(nca), "sessions", "--json"]),
            ("status_json_missing", [str(nca), "status", "none", "--json"]),
        ]:
            ignore = name == "status_json_missing"
            results["nca"][name] = bench_cmd(argv, env, workspace, warmup=10, runs=runs, ignore_failure=ignore)
        if fx is not None:
            fx_env = dict(env)
            fx_env["FX_HOME"] = str(home / ".fx")
            for name, argv in [
                ("version", [str(fx), "--version"]),
                ("help", [str(fx), "--help"]),
                ("sessions_json_empty", [str(fx), "sessions", "--json"]),
                ("status", [str(fx), "status"]),
            ]:
                try:
                    results["fx"][name] = bench_cmd(argv, fx_env, workspace, warmup=10, runs=min(runs, 80))
                except Exception as exc:  # noqa: BLE001
                    results["fx"][name] = {"error": str(exc)}
    return results


def sessions_group(nca: Path, counts: list[int], runs: int) -> dict:
    out = {}
    for count in counts:
        with tempfile.TemporaryDirectory(prefix=f"nca-bench-sessions-{count}-") as tmp:
            root = Path(tmp)
            workspace = root / "ws"
            home = root / "home"
            workspace.mkdir()
            home.mkdir()
            env = isolate_env(home)
            write_minimal_config(home)
            sessions_dir = generate_sessions(home, workspace, count)
            # Prime the index / migration with one untimed listing.
            run_once([str(nca), "sessions", "--json", "--limit", "20"], env, workspace)
            listing = bench_cmd(
                [str(nca), "sessions", "--json", "--limit", "20"],
                env,
                workspace,
                warmup=3,
                runs=runs,
            )
            listing_all = bench_cmd(
                [str(nca), "sessions", "--json", "--limit", str(max(count, 1))],
                env,
                workspace,
                warmup=2,
                runs=max(5, runs // 4),
            )
            out[str(count)] = {
                "sessions_dir": str(sessions_dir),
                "first_page": listing,
                "full_list": listing_all,
            }
    return out


def resume_group(nca: Path, counts: list[int], runs: int) -> dict:
    """Measure latest-session selection via `nca sessions --json --limit 1` plus a helper.

    Full TUI `-r` needs a TTY. The indexed latest-id path is what `-r` uses before loading
    one session, so listing the newest snapshot is the comparable selection cost.
    """
    out = {}
    for count in counts:
        with tempfile.TemporaryDirectory(prefix=f"nca-bench-resume-{count}-") as tmp:
            root = Path(tmp)
            workspace = root / "ws"
            home = root / "home"
            workspace.mkdir()
            home.mkdir()
            env = isolate_env(home)
            write_minimal_config(home)
            generate_sessions(home, workspace, count)
            run_once([str(nca), "sessions", "--json", "--limit", "1"], env, workspace)
            selection = bench_cmd(
                [str(nca), "sessions", "--json", "--limit", "1"],
                env,
                workspace,
                warmup=3,
                runs=runs,
            )
            # Confirm the newest id is stable.
            _elapsed, code, stdout, err = run_once(
                [str(nca), "sessions", "--json", "--limit", "1"], env, workspace
            )
            newest = None
            if code == 0:
                payload = json.loads(stdout)
                sessions = payload.get("sessions") or payload
                if isinstance(sessions, list) and sessions:
                    newest = sessions[0].get("id")
            status = None
            if newest:
                status = bench_cmd(
                    [str(nca), "status", newest, "--json"],
                    env,
                    workspace,
                    warmup=3,
                    runs=runs,
                )
            out[str(count)] = {
                "newest_id": newest,
                "select_latest": selection,
                "status_latest": status,
                "select_error": err if code != 0 else "",
            }
    return out


def binary_group(nca: Path, fx: Path | None) -> dict:
    info = {"nca_bytes": nca.stat().st_size, "nca_mib": nca.stat().st_size / (1024 * 1024)}
    if fx is not None and fx.exists():
        info["fx_bytes"] = fx.stat().st_size
        info["fx_mib"] = fx.stat().st_size / (1024 * 1024)
    size_out = shutil.which("size")
    if size_out:
        proc = subprocess.run(["size", str(nca)], capture_output=True, text=True, check=False)
        info["nca_size"] = proc.stdout
    return info


def memory_group(nca: Path) -> dict:
    with tempfile.TemporaryDirectory(prefix="nca-bench-mem-") as tmp:
        root = Path(tmp)
        workspace = root / "ws"
        home = root / "home"
        workspace.mkdir()
        home.mkdir()
        env = isolate_env(home)
        write_minimal_config(home)
        generate_sessions(home, workspace, 1)
        # Warm
        run_once([str(nca), "sessions", "--json"], env, workspace)
        proc = subprocess.Popen(
            [str(nca), "status", "session-bench-00000", "--json"],
            cwd=workspace,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        rss = sample_rss_kb(proc.pid, timeout_s=2.0)
        proc.wait(timeout=10)
        idle = {
            "rss_kb": rss,
            "rss_mb": (rss / 1024.0) if rss is not None else None,
            "exit_code": proc.returncode,
        }

        # 100 file reads through a tiny Rust-less driver: invoke `nca` is not a tool host.
        # Measure the CLI process RSS after listing, which is the idle inspect path.
        return {"status_process": idle, "linux_rss_self_kb": linux_rss_kb(os.getpid())}


def mcp_group(nca: Path, servers: int, delay_ms: int) -> dict:
    """Configured-agent MCP startup is measured by launching `nca acp` with mock servers.

    ACP initialize is used because it builds a session and currently waits on MCP discovery.
    """
    from fixtures import write_mcp_config, write_mock_mcp_server

    with tempfile.TemporaryDirectory(prefix="nca-bench-mcp-") as tmp:
        root = Path(tmp)
        workspace = root / "ws"
        home = root / "home"
        workspace.mkdir()
        home.mkdir()
        env = isolate_env(home)
        mock = write_mock_mcp_server(root / "mock_mcp.py", delay_ms=delay_ms)
        write_mcp_config(home, workspace, mock, servers)
        # Cold discovery
        cold = acp_initialize_ms(nca, env, workspace)
        # Warm cache
        warm = acp_initialize_ms(nca, env, workspace)
        return {
            "servers": servers,
            "delay_ms": delay_ms,
            "cold_initialize_ms": cold,
            "warm_initialize_ms": warm,
        }


def acp_initialize_ms(nca: Path, env: dict[str, str], cwd: Path) -> float | None:
    proc = subprocess.Popen(
        [str(nca), "acp"],
        cwd=cwd,
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdin is not None and proc.stdout is not None
    req = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "nca-bench", "version": "0"},
        },
    }
    start = time.perf_counter()
    proc.stdin.write((json.dumps(req) + "\n").encode())
    proc.stdin.flush()
    line = b""
    try:
        import selectors

        selector = selectors.DefaultSelector()
        selector.register(proc.stdout, selectors.EVENT_READ)
        if selector.select(timeout):
            line = proc.stdout.readline()
        selector.close()
    except Exception:
        line = b""
    elapsed = (time.perf_counter() - start) * 1000.0
    proc.kill()
    proc.wait(timeout=5)
    if not line:
        return None
    return elapsed


def render_markdown(report: dict) -> str:
    lines = ["# nca benchmark report", ""]
    startup = report.get("startup", {})
    if startup:
        lines += ["## Startup (median ms)", "", "| Command | nca | fx |", "|---|---:|---:|"]
        nca = startup.get("nca", {})
        fx = startup.get("fx", {})
        mapping = [
            ("--version", "version"),
            ("--help", "help"),
            ("sessions --json (empty)", "sessions_json_empty"),
            ("status --json missing / fx status", "status_json_missing"),
        ]
        for label, key in mapping:
            n = nca.get(key, {}).get("median_ms")
            fkey = "status" if key == "status_json_missing" else key
            f = fx.get(fkey, {}).get("median_ms") if fx else None
            lines.append(f"| `{label}` | {fmt(n)} | {fmt(f)} |")
        true = startup.get("true", {}).get("median_ms")
        lines += ["", f"`/bin/true` median: {fmt(true)} ms", ""]
    binary = report.get("binary", {})
    if binary:
        lines += [
            "## Binary size",
            "",
            f"- nca: {binary.get('nca_bytes')} bytes ({binary.get('nca_mib'):.2f} MiB)",
        ]
        if "fx_bytes" in binary:
            lines.append(f"- fx: {binary.get('fx_bytes')} bytes ({binary.get('fx_mib'):.2f} MiB)")
        lines.append("")
    return "\n".join(lines) + "\n"


def fmt(value) -> str:
    if value is None:
        return "—"
    return f"{value:.3f}"


def parse_counts(raw: str) -> list[int]:
    return [int(part) for part in raw.split(",") if part.strip()]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "group",
        choices=["all", "startup", "sessions", "resume", "binary", "memory", "mcp", "acp"],
    )
    parser.add_argument("--nca", required=True, type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--fx", type=Path)
    parser.add_argument("--runs", type=int, default=40)
    parser.add_argument("--counts", default="100,1000,10000")
    parser.add_argument("--mcp-servers", type=int, default=5)
    parser.add_argument("--mcp-delay-ms", type=int, default=50)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--markdown", type=Path)
    args = parser.parse_args()

    nca = args.nca.resolve()
    fx = args.fx.resolve() if args.fx else None
    report: dict = {"host": host_meta(), "nca": str(nca), "fx": str(fx) if fx else None}

    groups = (
        ["startup", "sessions", "resume", "binary", "memory", "mcp", "acp"]
        if args.group == "all"
        else [args.group]
    )
    counts = parse_counts(args.counts)

    def run_for(binary: Path) -> dict:
        data = {}
        if "startup" in groups:
            data["startup"] = startup_group(binary, fx, args.runs)
        if "sessions" in groups:
            data["sessions"] = sessions_group(binary, counts, max(10, args.runs // 2))
        if "resume" in groups:
            data["resume"] = resume_group(binary, counts, max(10, args.runs // 2))
        if "binary" in groups:
            data["binary"] = binary_group(binary, fx)
        if "memory" in groups:
            data["memory"] = memory_group(binary)
        if "mcp" in groups:
            data["mcp"] = mcp_group(binary, args.mcp_servers, args.mcp_delay_ms)
        if "acp" in groups:
            from acp_driver import measure_long_reply, measure_new_chat

            data["acp_new_chat"] = measure_new_chat(binary, runs=max(8, args.runs // 4))
            data["acp_long_reply"] = measure_long_reply(binary, chunks=2000, runs=5)
        return data

    report["candidate"] = run_for(nca)
    if args.baseline:
        report["baseline"] = run_for(args.baseline.resolve())

    text = json.dumps(report, indent=2)
    if args.output:
        args.output.write_text(text)
    else:
        print(text)
    if args.markdown:
        args.markdown.write_text(render_markdown(report.get("candidate", {})))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
