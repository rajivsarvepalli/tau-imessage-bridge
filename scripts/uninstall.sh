#!/bin/zsh
# Remove the iMessage bridge. Reversible in every way macOS allows.
#
#   scripts/uninstall.sh                 stop and remove the agent and the app bundle
#   scripts/uninstall.sh --data          also delete logs, state, threads and their agent sessions
#   scripts/uninstall.sh --permissions   also revoke the three permission grants
#   scripts/uninstall.sh --everything    both of the above
#
# The label to unload comes from config.json's `identifier`, so this works for whatever identifier
# you installed under. The bridge never wrote to chat.db, so removing it cannot undo anything in
# Messages.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BRIDGE="$ROOT/bin/bridge"
[[ -x "$BRIDGE" ]] || BRIDGE="$ROOT/target/release/bridge"
APP_NAME="iMessage Bridge"
APP="$HOME/Applications/$APP_NAME.app"

LABEL=""
SUPPORT="$HOME/Library/Application Support/iMessageBridge"
if [[ -x "$BRIDGE" ]]; then
  WHERE=$("$BRIDGE" where 2>/dev/null | cat || true)
  LABEL=$(sed -n 's/^identifier:[[:space:]]*//p' <<< "$WHERE")
  STATE=$(sed -n 's/^state:[[:space:]]*//p' <<< "$WHERE")
  [[ -n "$STATE" ]] && SUPPORT=$(dirname "$STATE")
fi
if [[ -z "$LABEL" ]]; then
  # No built binary and no config: find the agent by name rather than leaving it loaded forever.
  LABEL=$(ls "$HOME/Library/LaunchAgents" 2>/dev/null | grep -i 'imessage-bridge' | sed 's/\.plist$//' | head -1)
fi
[[ -n "$LABEL" ]] || { print -u2 "cannot work out which LaunchAgent to unload (no config.json identifier, no plist found)"; exit 2; }

PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

DATA=0
PERMS=0
for arg in "$@"; do
  case "$arg" in
    --data) DATA=1 ;;
    --permissions) PERMS=1 ;;
    --everything) DATA=1; PERMS=1 ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) print -u2 "unknown option: $arg"; exit 2 ;;
  esac
done

print "\033[1mstopping the agent ($LABEL)\033[0m"
if launchctl print "gui/$(id -u)/$LABEL" >/dev/null 2>&1; then
  launchctl bootout "gui/$(id -u)/$LABEL" && print "unloaded $LABEL"
else
  print "not loaded"
fi

print "\n\033[1mremoving the files\033[0m"
for path in "$PLIST" "$APP"; do
  if [[ -e "$path" ]]; then
    rm -rf "$path"
    print "deleted $path"
  else
    print "absent  $path"
  fi
done
# The LaunchAgent holds the pid lock; a crash can leave it behind.
rm -f "$SUPPORT/state/bridge.pid" 2>/dev/null || true

# Thread working directories default to the scratch root, not to $SUPPORT. They are listed rather than
# deleted: `--data` means "forget what the bridge remembered", not "throw away a build in progress".
WORK="${TMPDIR:-/tmp}/iMessageBridge/work"

if (( DATA )); then
  print "\n\033[1mdeleting what the bridge remembered\033[0m"
  print "  logs, state, and the agent sessions the bridge kept under $SUPPORT"
  if [[ -d "$WORK" ]]; then
    print "  working directories live in $WORK — left alone; the OS reclaims them"
  fi
  if [[ -d "$SUPPORT" ]]; then
    du -sh "$SUPPORT" 2>/dev/null || true
    rm -rf "$SUPPORT"
    print "deleted $SUPPORT"
  else
    print "absent  $SUPPORT"
  fi
else
  print "\nkept (nothing here sends or receives anything):"
  print "  $SUPPORT   logs and state (watermarks, pause)"
  print "  $WORK   each thread's working directory; the OS cleans this, which is why it lives here"
  print "  delete them later with: scripts/uninstall.sh --data"
fi

if (( PERMS )); then
  print "\n\033[1mrevoking permissions\033[0m"
  for service in SystemPolicyAllFiles AppleEvents Accessibility; do
    if tccutil reset "$service" "$LABEL" >/dev/null 2>&1; then
      print "reset $service"
    else
      print "no $service grant for $LABEL"
    fi
  done
  print "System Settings may still list the app until it is reopened; that entry is inert."
else
  print "\npermissions left as they were. To revoke them too: scripts/uninstall.sh --permissions"
  print "  (or toggle them off in System Settings > Privacy & Security)"
fi

print "\n\033[1mwhat is gone\033[0m"
print "The bridge no longer runs, nothing loads it at login, and no replies or reactions"
print "will be sent. Your Messages history is untouched. The project itself lives in:"
print "  $ROOT"
print "Delete that folder too once you are sure you do not want it back."
