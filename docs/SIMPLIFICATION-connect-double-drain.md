# Simplification RFC: opening a port drains the line twice

Status: needs a decision, see "The question" at the end. No code has been changed.

## What exists

Connecting goes through two steps on the same `StatelessFleaTerminal`, and both
start the same way:

1. `StatelessFleaTerminal::new` (`src/serial_terminal.rs:118`) opens the port and
   calls `from_serial` (`:131`), which sends CTRL-C (`:134`) and runs `flush()`
   (`:135`).
2. `IdleFleaTerminal::try_from` (`src/serial_terminal.rs:520-545`) sends CTRL-C
   again (`:527-530`), runs `flush()` again (`:531-533`), then sends
   `prompt on` (`:536`) and runs a final `flush()` (`:540`).

`flush()` (`:143`) only returns once a read times out, so each call costs at
least one 70 ms port timeout (`:122`). Every connect, and each of the up to
`CONNECT_ATTEMPTS` attempts in `get_working_serial_on`, pays the leading drain
twice.

## Why it was built

- `b73f05f` "Replace the PreTerminal by StatelessTerminal" introduced
  `try_from`'s CTRL-C + flush as the handshake: stop whatever is running, discard
  its output, then enable the prompt.
- `e21c479` "fix: stop a stream left running when opening a port" found that
  `new()`'s own drain (which then ran before anything was written) never went
  quiet on a device still streaming, so connect failed with `FLUSH_TIMEOUT`
  before `try_from` could send its CTRL-C. The fix put a CTRL-C in front of
  `new()`'s drain (`from_serial`) instead of moving the drain; its message notes
  that `try_from` "already do[es]" the same. Since then the two steps run back to
  back on every in-repo connect.

## Payers today (re-verified)

In-repo callers of `try_from` / `try_into` on a `StatelessFleaTerminal`:

| Caller | What precedes `try_from` |
| --- | --- |
| `src/flea_connector.rs:94-95` `open_port` | `StatelessFleaTerminal::new` |
| `src/flea_connector.rs:268-270` `get_working_serial_on` | `StatelessFleaTerminal::new`; on `Timeout` the returned terminal gets `send_reset()` and is dropped, never retried |
| `src/flea_scope.rs:1459-1473` test `new_times_out_when_device_stops_answering` | `StatelessFleaTerminal::new` |
| `src/serial_terminal.rs:1699` test `opening_a_port_stops_a_stream_left_running` | `from_serial` |
| `src/serial_terminal.rs:1500, 1547, 1655, 1676` tests | a struct literal `StatelessFleaTerminal { serial }` (no drain) |

For every in-repo production path the leading CTRL-C + flush in `try_from` is a
pure duplicate of what `from_serial` did a moment earlier.

### The payer the original proposal did not count

The proposal's invariant was "a `StatelessFleaTerminal` can only be built by
`new`/`from_serial` (its field is private), so every one that reaches `try_from`
has just been stopped and drained". That is not true for the public API:

- The crate is published (`Cargo.toml`: `fleascope-rs` 1.1.0) and re-exports
  `StatelessFleaTerminal` and `IdleFleaTerminal` at the crate root
  (`src/lib.rs:139-141`); the `TryFrom` impl is public.
- `try_from`'s error type is `(StatelessFleaTerminal, FleaTerminalError)`
  (`src/serial_terminal.rs:521`): a failed handshake **hands the terminal back**,
  after it has written `prompt on` and possibly received part of a reply or
  nothing at all. An external caller that retries `try_into()` on that returned
  terminal today gets a CTRL-C and a drain before the second `prompt on`; after
  the proposed change it would not.
- `send_ctrl_c` and `send_reset` (`src/serial_terminal.rs:247, 253`) are public,
  so an external caller can also write to a fresh terminal between `new` and
  `try_into()`.

What the leading CTRL-C + drain actually does for such a caller, and what it
does not:

- The first attempt typically fails with `Timeout` because `exec_sync("prompt
  on", 1s)` got no prompt within 1 s (`src/serial_terminal.rs:536`, `:239`). A
  late `"> "` from that attempt may still be on its way.
- `flush()` does not wait for that reply. It clears the input and then reads
  until the first read that times out (`:143-177`; `Err(TimedOut) => break` at
  `:165`), which is one 70 ms quiet period (`:122`). Output that arrives before
  that quiet read is discarded; output that arrives after it is not.
- `exec_sync` returns as soon as the received bytes end with the prompt
  (`read_chunk`, `:189`). So a stale `"> "` that is still unread, or that arrives
  after the drain, ends the retry's `prompt on` early. The retry's own reply is
  then left for the trailing `flush()` or the next command.

So the current leading drain does **not** make a retry safe. It only narrows
the window: it discards late output that arrives before its first 70 ms quiet
read. Without it, the window also includes that output. A retry that is
actually safe would need a real resync that waits for a prompt, as `resync` /
`await_prompt_and_flush` do (`:268-271`, `:274`). Neither design provides one
in `try_from` today.

There is one more thing the leading CTRL-C does that the drain in `from_serial`
does not cover on a retry: if the first attempt's `write_all("prompt on\n")`
failed partway, StickOS has a partly typed line. CTRL-C clears it (the `resync`
doc comment, `:258-267`, cites `sources/terminal.c` accumulate()). Without
that CTRL-C, the retry's `prompt on` is appended to the partial line.

No in-repo code retries `try_into()` or writes before it, so the change is
invisible inside the repository. Only external users of the public handshake
could see it.

## The simpler design

Keep the CTRL-C + drain in `from_serial` (where `e21c479` put it so a running
stream cannot fail the open) and reduce `try_from` to:

```rust
fn try_from(mut value: StatelessFleaTerminal) -> Result<Self, Self::Error> {
    profiling::scope!("IdleFleaTerminal::try_from");

    log::debug!("Turning on prompt");
    if let Err(e) = value.exec_sync("prompt on", Some(Duration::from_secs(1))) {
        return Err((value, e));
    }

    if let Err(e) = value.flush() {
        return Err((value, e));
    }
    Ok(Self::new(value))
}
```

### What would be removed (production code only)

- `src/serial_terminal.rs:526-534`: the log line, the CTRL-C `match` and the
  first `flush()` call plus its blank line, about **9 lines removed, 0 added**.
- One of the two "stop and discard" steps. `from_serial` would be the only one
  for a fresh port.
- Runtime: one 70 ms or longer drain per connect attempt.

The `resync` doc comment (`:258-268`) says `prompt on` is "the command
`try_from` already sends"; that stays true.

### Tests that would change (call shape only, assertions unchanged)

Four tests reach `flush()` only through `try_from`'s leading drain on a struct
literal terminal. Without that drain they would call
`StatelessFleaTerminal::from_serial(Box::new(device))` and assert the same error
from it (the error then carries no terminal):

- `flush_bytes_to_read_error_returns_error` (`:1500`): `SerialPort` error.
- `interrupted_read_in_flush_still_connects` (`:1547`): interrupted read is retried.
- `connect_times_out_when_device_keeps_printing` (`:1655`) and
  `connect_times_out_when_device_floods_the_port` (`:1676`): `FLUSH_TIMEOUT`.

`opening_a_port_stops_a_stream_left_running` and
`new_times_out_when_device_stops_answering` already go through
`from_serial`/`new` and would stay as they are.

### Alternative shape

Make `new` only open the port and let `try_from` own the single CTRL-C + drain.
That deletes `from_serial` too and keeps the retry-on-returned-terminal path
drained, but it moves a chatty device's `FLUSH_TIMEOUT` from `new()` into
`try_from`, where `get_working_serial_on` would treat it as a handshake
`Timeout` and send `reset` + sleep 2 s + retry. That is the opposite of what
`e21c479` chose (a flush timeout outside the reset-and-retry), so it is also an
observable change, for in-repo users.

## The question

`IdleFleaTerminal::try_from` is public, and its error hands the
`StatelessFleaTerminal` back. Dropping the leading CTRL-C + drain changes
exactly two things for an external caller that reuses that terminal: a partly
written `prompt on` line is no longer cleared, and late output that arrives
before one 70 ms quiet read is no longer discarded. It does not change whether
a stale prompt can end the retry's `prompt on`, because it already can today.
Is retrying `try_into()` on that returned terminal
(or writing to a fresh terminal with `send_ctrl_c`/`send_reset` before
`try_into()`) a supported use of the public API?

- **No** (the returned terminal is only for `send_reset`, as
  `get_working_serial_on` uses it): apply the simpler design above, document on
  `try_from` that it expects a terminal fresh from `StatelessFleaTerminal::new`,
  and note the dropped drain in `CHANGELOG.md` under the next release.
- **Yes**: then neither the current code nor the simpler design supports it
  correctly. The current leading CTRL-C + drain only clears a partly written
  line and output that arrives before one 70 ms quiet read. A supported retry
  would need `try_from` to resync for real: CTRL-C, then wait for a prompt, as
  `resync` does. Choose between keeping the current partial protection as it
  is, or replacing it with such a resync, which is a separate change from this
  simplification. Moving the single drain into `try_from` (the alternative
  shape above) does not resolve this either. It also sends a chatty device's
  flush timeout through the reset-and-retry loop.
