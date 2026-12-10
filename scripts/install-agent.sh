#!/usr/bin/env bash
# Installs rexdesk-agent on another Mac, which you reach through its Rex server (`rex hosts`).
# Re-run it after any change to agent/main.swift or a new agent key.
#
#   scripts/install-agent.sh REX_HOST
#
# SIGN_ID   the codesigning identity, its name or hash (`security find-identity -v -p codesigning`);
#           needed when there is more than one. Keep to one identity: the Screen Recording and Accessibility
#           grants on the other Mac belong to it.
# REXDESK   the rexdesk command that knows the agent key (default: rexdesk)
#
# It builds the agent, signs it with the hardened runtime (so nothing there can inject code into
# it to use its grants or its Keychain item), copies it over, loads it as a LaunchAgent in the
# GUI session, and puts the agent key into that Mac's login Keychain. The build pins the key: it
# compiles in its SHA-256, so the agent accepts no other.
set -euo pipefail
umask 077
HOST=${1:-}
[ -n "$HOST" ] || {
  echo "usage: scripts/install-agent.sh REX_HOST" >&2
  exit 2
}
# ~/.local/bin, where just install puts it, need not be on PATH.
[ -n "${REXDESK:-}" ] || REXDESK=$(command -v rexdesk || echo "$HOME/.local/bin/rexdesk")
ID=com.user.rexdesk-agent
here=$(cd "$(dirname "$0")/.." && pwd)
bin="$here/target/agent/rexdesk-agent"

say() { printf '== %s\n' "$*" >&2; }
die() {
  printf '%s\n' "$*" >&2
  exit 1
}

for tool in rex jq swiftc codesign; do
  command -v "$tool" >/dev/null || die "$tool is not installed"
done
command -v "$REXDESK" >/dev/null || die "$REXDESK is not installed: run just install first"

if [ -z "${SIGN_ID:-}" ]; then
  # By hash: a renewed certificate has the name of the one it replaces.
  ids=$(security find-identity -v -p codesigning | sed -nE 's/^ *[0-9]+\) ([0-9A-F]{40}) (".*")$/\1 \2/p' | sort -u)
  [ -n "$ids" ] || die "no codesigning identity: make an Apple Development certificate in Xcode (Settings > Accounts)"
  [ "$(printf '%s\n' "$ids" | wc -l)" -eq 1 ] || die "several codesigning identities: set SIGN_ID to one of these hashes
$ids"
  SIGN_ID=${ids%% *}
fi

say "pin the agent key"
pin=$("$REXDESK" agent-key sha256) || die "no agent key: run rexdesk agent-key new first"
[[ $pin =~ ^[0-9a-f]{64}$ ]] || die "$REXDESK agent-key sha256 did not print a hash"
mkdir -p "$here/target/agent"
printf 'let pinnedKeySha: String? = "%s"\n' "$pin" >"$here/target/agent/pin.swift"

say "build and sign"
swiftc -O -target arm64-apple-macos14 -D REXDESK_PINNED -o "$bin" "$here/agent/main.swift" "$here/target/agent/pin.swift"
codesign -f -o runtime -s "$SIGN_ID" -i "$ID" "$bin"
grep -q "Identifier=$ID" <<<"$(codesign -dvv "$bin" 2>&1)" || die "not signed as $ID"

# shellcheck source=scripts/lib-rex.sh
. "$here/scripts/lib-rex.sh"

say "copy to $HOST"
# shellcheck disable=SC2016 # expanded on the remote side
remote 'mkdir -p "$HOME/.local/bin" "$HOME/Library/LaunchAgents" "$HOME/Library/Logs"; echo __rc=$?'
rex -S "$HOST" cp "$bin" ":.local/bin/rexdesk-agent"

say "LaunchAgent $ID"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cat >"$work/agent.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.user.rexdesk-agent</string>
  <key>ProgramArguments</key><array><string>HOME_DIR/.local/bin/rexdesk-agent</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardErrorPath</key><string>HOME_DIR/Library/Logs/rexdesk-agent.log</string>
</dict>
</plist>
EOF
rex -S "$HOST" cp "$work/agent.plist" ":Library/LaunchAgents/$ID.plist"
# bootout returns before the job is gone, and bootstrap fails (error 5) while it is there; the
# old socket file outlives the old agent, so only a fresh one counts.
# shellcheck disable=SC2016 # expanded on the remote side
remote 'p="$HOME/Library/LaunchAgents/com.user.rexdesk-agent.plist"; s="$HOME/.rexdesk/agent.sock"; job="gui/$(id -u)/com.user.rexdesk-agent"
sed -i "" "s|HOME_DIR|$HOME|g" "$p" && chmod +x "$HOME/.local/bin/rexdesk-agent" &&
launchctl bootout "$job" 2>/dev/null
for i in $(seq 1 20); do launchctl print "$job" >/dev/null 2>&1 || break; sleep 0.5; done
rm -f "$s"; launchctl bootstrap "gui/$(id -u)" "$p"; r=$?
for i in $(seq 1 20); do [ -S "$s" ] && break; sleep 0.5; done
[ -S "$s" ] && pgrep -qf "$HOME/.local/bin/rexdesk-agent" && echo "agent listening" || { echo "agent not listening"; tail -5 "$HOME/Library/Logs/rexdesk-agent.log"; r=1; }
echo __rc=$r' || die "the agent did not start on $HOST"

# The SHA-256 of the key in that Mac's Keychain, or nothing.
key_there() {
  # shellcheck disable=SC2016 # expanded on the remote side
  remote '"$HOME/.local/bin/rexdesk-agent" --key-sha256; echo __rc=$?' | grep -E '^[0-9a-f]{64}$' || true
}

if [ "$(key_there)" = "$pin" ]; then
  say "$HOST has the agent key already"
else
  say "the agent key into $HOST's Keychain"
  # The file on $HOST is plain text until the import removes it. An import that hangs (a Keychain
  # dialog nobody answers there) is closed by `remote` after 30 s, which kills the agent and the
  # sh before either removes it, so every exit from here on removes it once more.
  cleanup_remote() {
    # shellcheck disable=SC2016 # expanded on the remote side
    remote 'rm -f "$HOME/.rexdesk/key-import"; echo __rc=$?' >/dev/null 2>&1 ||
      echo "warning: remove ~/.rexdesk/key-import on $HOST by hand" >&2
  }
  trap 'cleanup_remote; rm -rf "$work"' EXIT
  "$REXDESK" agent-key export | cat >"$work/key"
  rex -S "$HOST" cp "$work/key" ":.rexdesk/key-import" || die "rex cp to $HOST failed"
  # shellcheck disable=SC2016 # expanded on the remote side
  remote 'f="$HOME/.rexdesk/key-import"; "$HOME/.local/bin/rexdesk-agent" --import-key "$f"; r=$?; rm -f "$f"; echo __rc=$r' >&2 ||
    die "the import failed on $HOST"
  [ "$(key_there)" = "$pin" ] || die "the key on $HOST is not the one here"
fi

say "done. The first time, allow Screen Recording and Accessibility for rexdesk-agent on $HOST."
