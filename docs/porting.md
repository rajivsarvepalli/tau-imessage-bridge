# Notes for whoever ports or inherits this

The bridge was first written in Python and rewritten in Rust. The rewrite was checked against the
original by running both against the same fake `chat.db` with a stubbed harness (`dry-run --replay`,
then diffing the JSONL events and the argv handed to the agent). Both agree on every decision: the
same rows are inbound, the same tapback is chosen for the same reason, the same operator notice is
composed, the same prompt is built.

Three differences are deliberate, and one of them is a bug fix worth knowing about.

## `dry-run` no longer touches the live state

`_state_path(config, rehearsal=True)` selects `dry-run.json`; the Python `_bridge()` helper called
`_state_path(config)` without the flag, so a rehearsal ran against the daemon's own `state.json`.
Because the loop saves after every tick, `bridge dry-run --replay N` rewrote the live
`global_watermark` to `latest - N` and bumped the live per-thread turn counters.

The effect on a running daemon: the next poll re-reads that window of history and re-answers
messages it had already answered — and the next genuine first turn in a thread carries `-c`, because
the rehearsal made the daemon believe the thread had already been talked in.

The Rust port passes the rehearsal flag through to the bridge, so a rehearsal writes only
`dry-run.json`. If you are porting the Python version rather than replacing it, the fix is to change
`bridge/cli.py`'s `_bridge` to `State(_state_path(config), rehearsal=rehearsal)` →
`State(_state_path(config, rehearsal), rehearsal=rehearsal)`.

## Defaults live under Application Support

`logging.dir`, `logging.state_dir` and `agent.work_root` default to
`~/Library/Application Support/<last identifier component>/…` instead of `./logs`, `./state` and
`./work` relative to the current directory. A launchd job has no useful working directory, and a
default that depends on one is how a daemon ends up writing logs somewhere nobody looks. Relative
paths in the config now resolve against the file that contains them, so `rules/local.md` means the
same thing from a shell and from the agent.

## Configuration grew a few keys

Everything the Python version compiled in is now read from `config.json`, because the point of a
published crate is that it does not know who built it:

| Key | Replaces |
| --- | --- |
| `identifier` | the hard-coded launchd label and bundle id (`com.<someone>.imessage-bridge`) |
| `helpers.applescript_dir` | the module-level `APPLESCRIPT_DIR` next to the source tree |
| `helpers.reaction_binary` | `bin/ibreact` relative to the source tree, or `IBRIDGE_REACT_BIN` |
| `helpers.osascript` | `/usr/bin/osascript` |
| `helpers.app_bundle` | `~/Applications/iMessage Bridge.app` |
| `config: $IBRIDGE_CONFIG`, `./config.json`, `~/.config/imessage-bridge/config.json` | `config.json` beside the source tree |

`scripts/install.sh` reads `identifier` and the resolved paths back out of the built binary
(`bridge where`) rather than duplicating the rules, so the plist label, the code signature and the
state directory cannot drift apart.

## Two seams instead of monkeypatching

The Python suite patched module attributes (`send.send_text`, `agent.run_agent`) to keep tests off
the machine. Rust has no equivalent, so the two things that can leave the machine are traits:
`send::Delivery` and `agent::Harness`. That turned out to be a better shape than the original — the
daemon is now driven entirely through them, and `probe` asks the transport for the Automation grant
instead of shelling out to `osascript` by itself.

`exec::run_unguarded` exists for two purposes only: the read-only `pgrep` that answers "is Messages
running?", and `tests/exec.rs`, which has to spawn real processes to prove the timeout really kills
the child. Nothing else should call it.
