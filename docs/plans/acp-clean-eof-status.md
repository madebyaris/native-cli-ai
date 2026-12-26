# ACP clean-EOF session status

Goal: when `nca acp` exits cleanly on stdin EOF, sessions it opened or ran
must not be left at `status: "running"` in their saved JSON (and therefore in
`sessions --json` / the session index). CLI one-shot sessions already reach a
terminal status because they call `Supervisor::finish` before exiting; the
ACP server never did.

## Findings on `main` (944f8e8)

- `Supervisor::create` persists a new session as `Running`; `run_turn` saves
  the conversation after each turn with whatever status the supervisor holds.
- `Supervisor::finish(reason)` is the only path that sets
  `Completed`/`Error`/`Cancelled` and saves: `nca run` calls it per turn,
  the service session and TUI call it on exit. ACP calls it never.
- `crates/acp/src/lib.rs::run` aborted running turn tasks when the connection
  ended, but did not finish or save any session, so ACP-created (and
  ACP-loaded) sessions stayed `Running` on disk forever.
- Evicted ACP sessions (`SessionSlot::evict`) save with the in-memory status
  (`Running` for fresh sessions) and later resume from disk, so eviction
  alone must not mark a session completed.

## Design

- Record the outcome of the latest prompt turn on the slot (cleared when a
  new turn starts): `EndTurn`/`MaxTokens` → completed, `Cancelled` →
  cancelled, plain turn error → error. This is the ACP equivalent of the CLI
  deciding between `finish(Completed)` and `finish(Error)` per turn; ACP is
  multi-turn, so the decision is only applied when the connection ends.
- On a clean end of the stdio connection (`connect_to` returns `Ok`), the
  server aborts any turn still running, then finishes every live slot:
  - recorded outcome wins (`Completed`/`Error`/`Cancelled`);
  - no recorded outcome and still running → `Completed`;
  - no recorded outcome, turn was running at EOF, nothing recorded
    (aborted mid-turn) → `Cancelled`;
  - no recorded outcome and a terminal status was loaded from disk →
    preserved untouched (no second `SessionEnded`).
  - Live supervisors finish through `Supervisor::finish`, so the status
    change, the `SessionEnded` event, and the index update all go through
    the normal save path. Evicted slots (supervisor dropped, slot still in
    the registry) are updated through `SessionStore` load/save instead,
    which updates the index the same way.
- On a transport error the previous behaviour is kept: abort turns, return
  the error, and write no terminal status.

## Tests

End-to-end in `crates/cli/tests/acp_stdio.rs` (real stdio pipes, scripted
provider): close stdin, assert exit code 0, then assert the saved session
JSON and `nca sessions --json` agree on the status — for a session that ran
a prompt, a session that only opened, a cancelled turn, and pre-seeded
`error`/`cancelled` sessions loaded over ACP. Unit tests pin the
status-resolution table and the turn-outcome mapping.
