#!/usr/bin/env bash
# Phase 2 agent-control spike, end to end: drives a booted x86sim device with the
# unmodified `agent-device` CLI through the plugin in ./plugin and the WebDriver
# server in ./wd-bridge, and checks each step against x86sim's own reading of the
# screen rather than against what agent-device printed.
#
# agent-device gets a temporary HOME, so its daemon, sessions, plugins and logs
# stay apart from the ones T3 Code keeps in ~/.agent-device.
#
# Usage: X86SIM=/path/to/x86sim AGENT_DEVICE=/path/to/bin/agent-device.mjs ./e2e.sh DEVICE
#   MERLIN=com.lotru.merlin.preview   also run the text-entry check in that app
#                                     (any app whose first screen has one text field)
#   PORT=7392                         wd-bridge's port
#   KEEP=1                            leave the temporary folder and its logs behind
set -u

x86sim="${X86SIM:?set X86SIM to the x86sim binary or AppImage}"
agent_device="${AGENT_DEVICE:?set AGENT_DEVICE to the path of bin/agent-device.mjs}"
device="${1:?device name}"
port="${PORT:-7392}"
here="$(cd "$(dirname "$0")" && pwd)"
bridge="$here/wd-bridge/target/debug/wd-bridge"
plugin="agent-device-crabapple"

[ -x "$bridge" ] || { echo "build wd-bridge first: (cd $here/wd-bridge && cargo build)" >&2; exit 2; }

work="$(mktemp -d -t crabapple-e2e.XXXXXX)"
home="$work/home"
install="00000000-0000-4000-8000-000000000001"
mkdir -p "$home/.agent-device/plugins/$install/node_modules/$plugin"
cp "$here/plugin/package.json" "$here/plugin/agent-device.mjs" "$home/.agent-device/plugins/$install/node_modules/$plugin/"
cat > "$home/.agent-device/config.json" <<EOF
{ "plugins": { "$plugin": { "installation": "$install", "options": { "endpoint": "http://127.0.0.1:$port/", "device": "$device" } } } }
EOF

ad() { HOME="$home" AGENT_DEVICE_SESSION=e2e node "$agent_device" "$@"; }
sim() { "$x86sim" --phone "$device" "$@"; }
screen() { sim snapshot 2>/dev/null; }
# The screen without the lines that change on their own (the clock, the timing line).
screen_body() { screen | grep -v -e 'status bar' -e ' ms[)]$'; }

"$bridge" --x86sim "$x86sim" --listen "127.0.0.1:$port" > "$work/wd-bridge.log" 2>&1 &
bridge_pid=$!
cleanup() {
  ad close >/dev/null 2>&1
  ad daemon stop >/dev/null 2>&1
  kill "$bridge_pid" 2>/dev/null
  if [ "${KEEP:-0}" = 1 ]; then echo "kept $work"; else rm -rf "$work"; fi
}
trap cleanup EXIT
for _ in $(seq 1 50); do curl -fsS -m 1 "http://127.0.0.1:$port/status" >/dev/null 2>&1 && break; sleep 0.1; done

failures=0
step_ms=0
# step NAME -- COMMAND...: runs one agent-device command; its output goes to $out.
step() {
  name="$1"; shift 2
  local t0; t0=$(date +%s%3N)
  out="$(ad "$@" 2>&1)"; status=$?
  step_ms=$(( $(date +%s%3N) - t0 ))
}
# check CONDITION-DESCRIPTION: reports the step that just ran against a test's result.
check() {
  if [ "$status" = 0 ] && [ "$1" = 0 ]; then
    printf 'PASS  %-34s %5s ms\n' "$name" "$step_ms"
  else
    printf 'FAIL  %-34s %5s ms  (%s)\n' "$name" "$step_ms" "$2"
    printf '%s\n' "$out" | head -5 | sed 's/^/        /'
    failures=$((failures + 1))
  fi
}
has() { grep -qF -- "$1"; }

step "connect" -- connect crabapple --device "$device"
printf '%s' "$out" | has "Connected successfully"; check $? "agent-device did not connect"

step "open Settings" -- open com.apple.Preferences --relaunch
screen | has "front com.apple.Preferences"; check $? "x86sim does not show Settings in front"

step "snapshot" -- snapshot -i
printf '%s' "$out" | has '"General"'; check $? "the snapshot does not list General"

step "press a row" -- press 'label="General"' --settle
screen | has '"About"'; check $? "x86sim does not show General's About row"

step "back" -- back --settle
screen | has '"Accessibility"'; check $? "x86sim does not show the Settings list again"

before="$(screen_body)"
step "scroll" -- scroll down --settle
after="$(screen_body)"
[ -n "$after" ] && [ "$before" != "$after" ]; check $? "the screen did not change"

step "screenshot" -- screenshot "$work/shot.png"
[ "$(head -c 4 "$work/shot.png" 2>/dev/null | od -An -c | tr -d ' ')" = '211PNG' ]; check $? "no PNG was written"

clip="crab-$RANDOM"
step "clipboard write" -- clipboard write "$clip"
[ "$(sim pbpaste 2>/dev/null)" = "$clip" ]; check $? "x86sim's pasteboard does not hold the text"

step "clipboard read" -- clipboard read
printf '%s' "$out" | has "$clip"; check $? "agent-device did not read the text back"

step "home" -- home
sleep 1
screen | has "front com.apple.springboard"; check $? "x86sim does not show the home screen"

if [ -n "${MERLIN:-}" ]; then
  step "open app" -- open "$MERLIN" --relaunch
  screen | has "front $MERLIN"; check $? "x86sim does not show the app in front"

  typed="http://127.0.0.1:$RANDOM"
  step "fill a text field" -- fill 'role="text-field"' "$typed" --settle
  screen | has "value=\"$typed\""; check $? "x86sim does not show the typed text in the field"

  step "read the field back" -- get text 'role="text-field"'
  printf '%s' "$out" | has "$typed"; check $? "agent-device did not read the typed text"
fi

step "close" -- close
check 0 ""

echo "failures: $failures"
echo "routes used:"
grep -oE '^(GET|POST|DELETE) [^ ]+' "$work/wd-bridge.log" | sed -E 's#/session/[^/ ]+#/session/:id#; s#/element/e[0-9]+#/element/:el#' | sort | uniq -c | sort -rn | sed 's/^/  /'
[ "$failures" = 0 ]
