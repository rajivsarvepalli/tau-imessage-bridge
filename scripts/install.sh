#!/bin/zsh
# Install (or refresh) the iMessage bridge as a LaunchAgent.
#
#   scripts/install.sh            build, write the agent, load it
#   scripts/install.sh --dry-run  show what would happen
#
# Everything operator-specific comes from config.json: the launchd label and bundle id come from
# its `identifier`, and where state lives comes from its `logging` section. Nothing here hardcodes
# anybody's name, number, or reverse-DNS id. Removal is scripts/uninstall.sh.
#
# Nothing here touches chat.db.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BRIDGE="$ROOT/bin/bridge"
APP_NAME="iMessage Bridge"
APP="$HOME/Applications/$APP_NAME.app"
DRY=0
[[ "${1:-}" == "--dry-run" ]] && DRY=1
[[ "${1:-}" == "--help" || "${1:-}" == "-h" ]] && { sed -n '2,12p' "$0"; exit 0; }

say() { printf '\033[1m%s\033[0m\n' "$1"; }

if [[ ! -f "$ROOT/config.json" ]]; then
  print -u2 "no config.json in $ROOT"
  print -u2 "copy config.example.json to config.json, put your own handles in it, and re-run."
  exit 1
fi

# -- build -----------------------------------------------------------------

say "iMessage bridge install"
print "project:   $ROOT"

if (( ! DRY )); then
  say "0. build"
  cargo build --release --quiet --manifest-path "$ROOT/Cargo.toml"
  mkdir -p "$ROOT/bin"
  # bin/bridge is what the bundle execs, so it is a copy rather than a symlink: LaunchServices
  # resolves the enclosing .app from a real file.
  cp "$ROOT/target/release/bridge" "$BRIDGE"
  chmod +x "$BRIDGE"
  print "built:     $BRIDGE"
else
  print "would: cargo build --release && cp target/release/bridge bin/bridge"
  BRIDGE="$ROOT/target/release/bridge"
fi

field() { sed -n "s/^$1:[[:space:]]*//p" <<< "$WHERE"; }
WHERE=$("$BRIDGE" where | cat)
LABEL=$(field identifier)
SUPPORT=$(dirname "$(field state)")
STATE=$(field state)
LOGS=$(field logs)
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
EXECUTABLE="$APP/Contents/MacOS/ibridge"

print "agent:     $LABEL"
print "bundle:    $APP"
print "support:   $SUPPORT"
print ""

if (( ! DRY )); then
  if "$BRIDGE" doctor; then
    print "doctor: clean"
  else
    print ""
    print "doctor found problems. Install continues anyway — the bridge will start and simply"
    print "not do the parts that are blocked. Re-run bin/bridge doctor -x after granting the"
    print "permissions below; tapbacks degrade quietly, unreadable chat.db does not."
  fi
fi

# -- the reaction helper ---------------------------------------------------

say "1. tapback helper"
if (( ! DRY )); then "$ROOT/scripts/build-react.sh"; else print "would: scripts/build-react.sh"; fi

# -- a real .app so macOS has one thing to grant permissions to ------------

say "2. app bundle (this is what you grant permissions to)"
if (( ! DRY )); then
  mkdir -p "$APP/Contents/MacOS"
  cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$LABEL</string>
  <key>CFBundleName</key><string>$APP_NAME</string>
  <key>CFBundleExecutable</key><string>ibridge</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <!-- Not an agent app on purpose: a UI-less bundle is not allowed to put its consent
       dialog in front of anyone, so Automation and Accessibility prompts from the daemon
       just stall until they time out. Nothing appears in the Dock while it polls anyway. -->
  <key>LSUIElement</key><false/>
</dict>
</plist>
PLIST
  # The launcher must be a compiled binary: with a script in this position LaunchServices cannot
  # resolve the enclosing .app, so macOS attributes every permission check to whatever interpreter
  # ran the bridge, and System Settings offers nothing to grant.
  #
  # Reusing the existing binary is deliberate. Re-signing changes the bundle's code identity, and a
  # changed identity silently invalidates Automation and Accessibility grants — which looks exactly
  # like Messages ignoring you. So this only rebuilds when the launcher is missing, is not a
  # Mach-O, or the source is newer than the binary.
  need_launcher=0
  if [[ ! -f "$EXECUTABLE" ]]; then
    need_launcher=1
  elif ! file "$EXECUTABLE" 2>/dev/null | grep -q "Mach-O"; then
    print "replacing the non-binary launcher with a compiled one"
    need_launcher=1
  elif [[ "$ROOT/native/ibridge_main.swift" -nt "$EXECUTABLE" ]]; then
    print "launcher source is newer; rebuilding (grants will need re-checking)"
    need_launcher=1
  fi
  if (( need_launcher )); then
    if ! command -v swiftc >/dev/null 2>&1; then
      print -u2 "swiftc is missing, so there is no compiled launcher (xcode-select --install)."
      print -u2 "Without one macOS attributes permissions to the interpreter, and Full Disk Access"
      print -u2 "would have to be granted to it for every script on this Mac. Refusing."
      exit 1
    fi
    swiftc -O -o "$EXECUTABLE" "$ROOT/native/ibridge_main.swift" || { print -u2 "compile failed"; exit 1; }
    chmod +x "$EXECUTABLE"
    print "launcher: $EXECUTABLE"
  else
    print "launcher unchanged (keeping its code signature, so grants survive)"
  fi
  mkdir -p "$APP/Contents/Resources"
  # Only rewrite the resource when it differs, for the same reason: stable bytes, stable identity.
  if [[ ! -f "$APP/Contents/Resources/bridge-root.txt" ]] || [[ "$(cat "$APP/Contents/Resources/bridge-root.txt")" != "$ROOT" ]]; then
    printf '%s\n' "$ROOT" > "$APP/Contents/Resources/bridge-root.txt"
    print "pointed the bundle at $ROOT"
  fi
  # Tell LaunchServices about it, or the permission lists keep showing the path, not the name.
  LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
  [[ -x "$LSREGISTER" ]] && "$LSREGISTER" -f "$APP" >/dev/null 2>&1 || true
  # Ad-hoc signature: enough for TCC to key a stable identity off the bundle id. Re-signing is
  # skipped when the bundle already validates, so a routine install never costs a grant.
  if codesign --verify --deep "$APP" >/dev/null 2>&1 && \
     [[ "$(codesign -dv "$APP" 2>&1 | awk -F= '/^Identifier/{print $2}')" == "$LABEL" ]]; then
    print "signature valid for $LABEL (left alone)"
  else
    if ! codesign --force --sign - --identifier "$LABEL" "$APP"; then
      print -u2 "codesign failed. Without a signature macOS keys permissions off nothing at all"
      print -u2 "and the grants will not stick. Fix this before granting anything."
      exit 1
    fi
    print "signed $APP as $LABEL"
  fi

  # An ad-hoc signature has no designated requirement beyond its code bytes, so a rebuild or a
  # re-sign silently invalidates Full Disk Access, Automation and Accessibility. Record the hash
  # and say so out loud when it moves. (codesign prints no CDHash line for this kind of signature,
  # so `bridge identity` computes one from the two files that decide it.)
  hash_file="$STATE/identity.txt"
  cdhash=$("$BRIDGE" identity "$APP" 2>/dev/null || echo unknown)
  mkdir -p "$STATE"
  if [[ -f "$hash_file" ]] && [[ "$(cat "$hash_file")" != "$cdhash" ]]; then
    print ""
    print "!! code identity changed ($(cat "$hash_file") -> $cdhash)"
    print "!! Every grant for the bridge is now stale. Re-approve Full Disk Access, Automation"
    print "!! and Accessibility before trusting a single probe result."
    tccutil reset SystemPolicyAllFiles "$LABEL" >/dev/null 2>&1 || true
  fi
  print "$cdhash" > "$hash_file"
  print "identity: $cdhash"
else
  print "would: write $APP and sign it as $LABEL"
fi

# -- the LaunchAgent -------------------------------------------------------

say "3. LaunchAgent"
if (( ! DRY )); then
  mkdir -p "$HOME/Library/LaunchAgents" "$LOGS"
  cat > "$PLIST" <<AGENT_PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array><string>$EXECUTABLE</string></array>
  <key>WorkingDirectory</key><string>$ROOT</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>30</integer>
  <key>EnvironmentVariables</key>
  <dict>
    <!-- Every log line is mirrored to stderr unless this is 0, which turned launchd.err into a
         second copy of bridge.jsonl — twice the bytes, and the one file that would hold a crash
         trace was full of heartbeats. -->
    <key>IBRIDGE_LOG_STDERR</key><string>0</string>
  </dict>
  <key>StandardOutPath</key><string>$LOGS/launchd.out</string>
  <key>StandardErrorPath</key><string>$LOGS/launchd.err</string>
</dict>
</plist>
AGENT_PLIST
  launchctl bootout "gui/$(id -u)/$LABEL" >/dev/null 2>&1 || true
  launchctl bootstrap "gui/$(id -u)" "$PLIST"
  print "loaded $PLIST"
else
  print "would: write and bootstrap $PLIST"
fi

# -- armed, or not ---------------------------------------------------------

say "4. it installs disarmed"
if (( ! DRY )); then
  mkdir -p "$STATE"
  if [[ ! -e "$STATE/PAUSE" ]]; then
    "$BRIDGE" pause >/dev/null
    print "wrote $STATE/PAUSE"
  else
    print "PAUSE already there; leaving it as you set it"
  fi
else
  print "would: write $STATE/PAUSE"
fi

# -- what is left to do by hand -------------------------------------------

say "5. permissions macOS will not grant itself"
cat <<TEXT
Open System Settings > Privacy & Security and enable the bridge's entry (the app is
"$APP_NAME") for:

  Full Disk Access     so chat.db can be read, i.e. so messages arrive
  Automation > Messages so replies can be sent
  Accessibility        for tapback reactions only

macOS only offers these prompts the first time the process asks, and a denied grant is
silent. After changing any of them, restart the agent:

  launchctl kickstart -k gui/\$(id -u)/$LABEL

Check everything:

  bin/bridge doctor -x
TEXT

# -- prove it started ------------------------------------------------------

if (( ! DRY )); then
  say "6. verifying"
  healthy=0
  for _ in 1 2 3 4 5 6; do
    sleep 2
    if launchctl print "gui/$(id -u)/$LABEL" 2>/dev/null | grep -q "state = running"; then
      healthy=1
      break
    fi
  done
  if (( healthy )); then
    print "agent is running (pid $(launchctl print gui/$(id -u)/$LABEL 2>/dev/null | awk '/pid = /{print $3; exit}'))"
  else
    print -u2 "agent is NOT running. Last words from launchd:"
    tail -n 12 "$LOGS/launchd.err" 2>/dev/null | sed 's/^/  /' >&2
    exit 1
  fi
fi

say "summary"
print "arm it:   bin/bridge resume   (it stays silent until you do)"
print "logs:     $LOGS/bridge.jsonl   (bin/bridge logs)"
print "status:   bin/bridge status"
print "stop now: launchctl bootout gui/\$(id -u)/$LABEL"
print "remove:   scripts/uninstall.sh"
