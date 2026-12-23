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


def sample_rss_kb(pid: int, timeout_s: float = 2.0) -> int | None:
    deadline = time.time() + timeout_s
    last = None
    while time.time() < deadline:
        rss = linux_rss_kb(pid)
        if rss is not None:
            last = rss
        time.sleep(0.01)
        try:
            Path(f"/proc/{pid}").stat()
        except FileNotFoundError:
            break
    return last
