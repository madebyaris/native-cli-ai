# P1.2 — Append-only session index with a recent page

Goal: with 10,000 saved chats, plain listing (`nca sessions --json`, default
limit 20), newest-chat lookup (`--limit 1` / `-r`), and ACP `session/list`
should cost single-digit milliseconds instead of stat-ing every session file.
Session JSON files stay the sole source of truth; the index is derived data
that can be rebuilt at any time.

## Layout

Next to the sessions directory, never inside it (index writes must not mutate
the sessions directory's own stamp):

```
<sessions>-index/
  log      append-only records, one per change
  recent   newest 256 rows + provenance (JSON)
  lock     flock file serializing index writers
```

The legacy in-directory `sessions.idx` is ignored; the first P1.2 listing
rebuilds the index from the session files.

## Log records

Framed binary records: `len: u32 LE`, `crc32: u32 LE` (IEEE; `crc32fast`,
already in `Cargo.lock` via flate2 — no new crate), payload = JSON `{id,
stamp, stamp_read_ns, settled, deleted, updated_at_ns, snapshot}`. Last
record per id wins; delete appends a tombstone. Readers stop at the first
torn/corrupt trailing record. When the record count exceeds
`2 * active + 64`, the log is compacted by rewriting one record per active id
via temp file + rename.

## Recent page

`recent` holds the newest 256 snapshot rows, the unreadable id list, the
snapshot count, and provenance: log inode/length, sessions-directory stamp,
the precise-clock write time (the racy window is measured from it as well as
from the stamp, since filesystem stamps use a coarse clock that can lag
realtime), and a commutative digest (xor + count) of all session filenames
and inodes.
The commutative form lets a save adjust the digest for the one file it
renamed in O(1).

## Paths

- **Fast path** (≤256 rows requested, no `--search`/`--status`/`--since`):
  read `recent`; fall back if the log stamp or directory stamp changed; if
  the directory stamp is younger than 20 ms also compare the names digest;
  `stat` every row on the page and fall back on any stamp mismatch.
- **Full check** (filtered / large / first build / stale recent): read `log`,
  `stat` every session file (4 threads at ≥2,048 files), re-read only
  new/changed/unsettled files, append records/tombstones, compact if needed,
  write a fresh `recent`. Missing/damaged `log` or `recent` rebuilds cleanly.

## Saves

Session files are written to a temp file in the sessions directory and
`fs::rename`d over the target (never a truncated file after a crash). The
save then appends one log record and, when `recent` was valid before the
rename, updates it in O(1) — otherwise the next listing's full check heals
it. Deletes append a tombstone with the same conservative recent update.

## Wiring

- `SessionStore::list_snapshots_recent_sync(limit)` → fast page or `None`.
- `SessionStore::latest_session_id_sync` tries the recent page first (`-r`).
- CLI `sessions` uses the fast page when limit ≤ 256 and no filters are given.
- ACP `session/list` uses the page when it provably covers the 100-row
  response cap, else the full listing.
