#!/bin/zsh
# Refresh the running bridge from this checkout, in place.
#
#   scripts/update.sh              rebuild and restart
#   scripts/update.sh --pull       git pull --ff-only first
#   scripts/update.sh --test       run the test suite before deploying
#   scripts/update.sh --dry-run    show what would happen
#
# Why this is short. The LaunchAgent runs the compiled launcher inside the .app bundle, and that
# launcher execs `<this checkout>/bin/bridge`. So updating the bridge is: build a new binary, put it
# where the launcher looks, restart the job. The bundle is not rewritten and not re-signed, because
# re-signing changes the code identity and a changed identity silently invalidates Full Disk Access,
# Automation and Accessibility - which looks exactly like Messages ignoring you. The job is restarted
# with `kickstart -k` rather than booted out and back in, for the same reason: fewer moving parts that
# could forget what they were granted.
#
# Nothing here touches chat.db, and nothing here sends a text.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BRIDGE="$ROOT/bin/bridge"
APP_NAME="iMessage Bridge"
APP="$HOME/Applications/$APP_NAME.app"
EXECUTABLE="$APP/Contents/MacOS/ibridge"
PULL=0
RUN_TESTS=0
DRY=0

for arg in "$@"; do
  case "$arg" in
    --pull) PULL=1 ;;
    --test) RUN_TESTS=1 ;;
    --dry-run) DRY=1 ;;
    --help | -h)
      sed -n '2,20p' "$0"
      exit 0
      ;;
    *)
      print -u2 "unknown option: $arg (try --help)"
      exit 2
      ;;
  esac
done

say() { printf '\033[1m%s\033[0m\n' "$1"; }
run() { if (( DRY )); then print "  would: $*"; else "$@"; fi; }

print "iMessage bridge update"
print "project: $ROOT"

# -- is this thing installed at all? ---------------------------------------

if [[ ! -f "$ROOT/config.json" ]]; then
  print ""
  print "no config.json in $ROOT: copy config.example.json, put your own handles in it,"
  print "then run scripts/install.sh. Refusing to guess a configuration to restart a service with."
  exit 1
fi

say "building"
BEFORE=$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo "unknown")
run cargo build --release --quiet --manifest-path "$ROOT/Cargo.toml"
FRESH="$ROOT/target/release/bridge"
[[ -x "$FRESH" ]] || FRESH="$ROOT/bin/bridge"
WHERE=$("$FRESH" where | cat)
LABEL=$(sed -n 's/^identifier:[[:space:]]*//p' <<< "$WHERE" | head -1)
STATE=$(sed -n 's/^state:[[:space:]]*//p' <<< "$WHERE" | head -1)
LOGS_DIR=$(sed -n 's/^logs:[[:space:]]*//p' <<< "$WHERE" | head -1)

if [[ -z "$LABEL" || ! -x "$EXECUTABLE" ]]; then
  print ""
  print "This does not look installed yet (no $APP)."
  print "Run scripts/install.sh: it builds, writes the bundle and the LaunchAgent, and loads it."
  exit 1
fi
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
if [[ ! -f "$PLIST" ]]; then
  print ""
  print "The bundle is there but the LaunchAgent is not ($PLIST)."
  print "Run scripts/install.sh to write and load it."
  exit 1
fi

# -- optional pull ---------------------------------------------------------

if (( PULL )); then
  say "pulling"
  if [[ -n "$(git -C "$ROOT" status --porcelain 2>/dev/null)" ]]; then
    print -u2 "working tree is not clean; commit or stash first, or run without --pull"
    exit 1
  fi
  run git -C "$ROOT" pull --ff-only
fi

# -- put the new files where the launcher looks ----------------------------

say "installing"
if (( ! DRY )); then
  mkdir -p "$ROOT/bin"
  NEW="$ROOT/target/release/bridge"
  if [[ -f "$BRIDGE" ]] && cmp -s "$NEW" "$BRIDGE"; then
    print "binary unchanged: $("$BRIDGE" --version 2>/dev/null || echo unknown)"
  else
    # Renaming over a running binary keeps the running process on its old inode instead of writing
    # bytes under it.
    cp "$NEW" "$BRIDGE.new" && mv -f "$BRIDGE.new" "$BRIDGE"
    chmod +x "$BRIDGE"
    print "installed: $BRIDGE ($("$BRIDGE" --version 2>/dev/null || echo built))"
  fi
  if [[ ! -f "$ROOT/bin/ibreact" || "$ROOT/native/ibreact.swift" -nt "$ROOT/bin/ibreact" ]]; then
    "$ROOT/scripts/build-react.sh"
  else
    print "helper unchanged"
  fi
fi

# -- optional tests --------------------------------------------------------

if (( RUN_TESTS )); then
  say "tests"
  run "$ROOT/scripts/test.sh"
fi

# -- bring the job definition up to date -----------------------------------

# The plist an older install wrote had no EnvironmentVariables, so every log line was mirrored to
# stderr and launchd.err grew a second copy of bridge.jsonl forever. Patching the plist touches no
# code: the bundle, its signature and therefore all three permission grants are untouched. An
# environment change needs a reload rather than a kickstart, so this sets the flag below.
PLIST_PATCHED=0
if ! grep -q "IBRIDGE_LOG_STDERR" "$PLIST" 2>/dev/null; then
  say "launchagent"
  if (( DRY )); then
    print "  would: set EnvironmentVariables/IBRIDGE_LOG_STDERR=0 in $PLIST and reload the job"
  else
    /usr/libexec/PlistBuddy -c "Add :EnvironmentVariables dict" \
      -c "Add :EnvironmentVariables:IBRIDGE_LOG_STDERR string 0" "$PLIST" >/dev/null 2>&1
    if plutil -lint "$PLIST" >/dev/null 2>&1; then
      PLIST_PATCHED=1
      print "set IBRIDGE_LOG_STDERR=0 in the plist (the daemon's log is bridge.jsonl; launchd.err is"
      print "for crashes only now, and the old copy can be deleted: $LOGS_DIR/launchd.err)"
    else
      print -u2 "could not patch the plist; run scripts/install.sh to rewrite it"
    fi
  fi
fi

# -- restart ---------------------------------------------------------------

say "restarting $LABEL"
if (( ! DRY )); then
  if (( PLIST_PATCHED )); then
    launchctl bootout "gui/$(id -u)/$LABEL" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/$(id -u)" "$PLIST"
  else
    launchctl kickstart -k "gui/$(id -u)/$LABEL" || {
      print "kickstart failed (the job may not be loaded yet); bootstrapping"
      launchctl bootout "gui/$(id -u)/$LABEL" >/dev/null 2>&1 || true
      launchctl bootstrap "gui/$(id -u)" "$PLIST"
    }
  fi
fi

# -- prove it came back ----------------------------------------------------

say "verifying"
if (( DRY )); then
  print "  would: wait, then report pid, version and the last log lines"
  exit 0
fi

# The bundle's identity must not have moved, or every grant is stale and the bridge will fail in a
# way that looks like a bug in the new code.
hash_file="$(dirname "$STATE")/identity.txt"
if [[ -f "$hash_file" ]]; then
  cdhash=$("$BRIDGE" identity "$APP" 2>/dev/null || echo unknown)
  if [[ "$cdhash" != "$(cat "$hash_file")" ]]; then
    print ""
    print "!! code identity moved ($(cat "$hash_file") -> $cdhash): the bundle was rebuilt, not just"
    print "!! the binary. Re-approve Full Disk Access, Automation and Accessibility before reading a"
    print "!! single line of doctor output."
  fi
fi

deadline=$((SECONDS + 40))
pid=""
while (( SECONDS < deadline )); do
  pid=$(launchctl print "gui/$(id -u)/$LABEL" 2>/dev/null | sed -n 's/^[[:space:]]*pid = \([0-9]*\)$/\1/p' | head -1)
  [[ -n "$pid" ]] && break
  sleep 1
done
if [[ -z "$pid" ]]; then
  print -u2 "the job did not come back within 40s. Look at:"
  print -u2 "  $("$BRIDGE" where | sed -n 's/^logs:[[:space:]]*/    /p')"
  print -u2 "  launchctl print gui/$(id -u)/$LABEL"
  exit 1
fi

# `status` is a read-only name in zsh.
running=$("$BRIDGE" status | cat)
print "$running" | head -6
print "pid: $pid"
if grep -q "chat.db BLOCKED" <<< "$running"; then
  print ""
  print "!! The daemon cannot read chat.db, so no messages are arriving. That is a permission, not a"
  print "!! bug: the bundle's code identity moved and macOS dropped its grants with it."
  print "!!   1. System Settings > Privacy & Security > Full Disk Access: turn \"iMessage Bridge\" on"
  print "!!      (add it from $APP if the entry is gone)"
  print "!!   2. launchctl kickstart -k gui/$(id -u)/$LABEL"
  print "!!   3. bin/bridge doctor -x"
  print "!! Automation (replies) and Accessibility (tapbacks) prompt on first use; re-run"
  print "!! bin/bridge grant if a prompt never appears."
fi
print ""
"$BRIDGE" logs -n 5 2>/dev/null || true
if [[ "$BEFORE" != "$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)" ]]; then
  print ""
  print "note: this checkout moved $BEFORE -> $(git -C "$ROOT" rev-parse --short HEAD)"
fi
print ""
print "updated. Roll back with: (cd ~/projects/imessage-bridge && scripts/install.sh)"
