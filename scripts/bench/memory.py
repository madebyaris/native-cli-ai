"""Linux process memory helpers."""

from __future__ import annotations

import time
from pathlib import Path


def linux_rss_kb(pid: int) -> int | None:
    status = Path(f"/proc/{pid}/status")
    try:
        for line in status.read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    except (FileNotFoundError, ProcessLookupError, ValueError):
        return None
    return None


def process_alive(pid: int) -> bool:
    try:
        state = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except FileNotFoundError:
        return False
    rparen = state.rfind(")")
    fields = state[rparen + 2 :].split()
    return bool(fields) and fields[0] != "Z"


def sample_rss_kb(pid: int, timeout_s: float = 2.0) -> int | None:
    deadline = time.monotonic() + timeout_s
    last = None
    while time.monotonic() < deadline:
        rss = linux_rss_kb(pid)
        if rss is not None:
            last = rss
        if not process_alive(pid):
            break
        time.sleep(0.01)
    return last
