#!/bin/bash
# A plain start of the Mac app, as a click on its icon does it: bash starts.sh "UEFN Ducky.app" [picture.png]
# Ends 0 when the window's program and the backend behind it run, go on running, and the window's
# page is served. --runtime-smoke never takes this way: 1.2.534 to 1.2.556 passed it and opened no
# window on any Mac, because Ducky-Launcher was not in the app.
set -u
programs="$1/Contents/MacOS"
log="$(mktemp)"
"$programs/UEFN-Ducky" > "$log" 2>&1 &
app=$!

fail() {
  echo "a plain start opened no window: $1"
  cat "$log"
  ps -axo pid,ppid,command | grep "[D]ucky" || true
  [ -n "${picture:-}" ] && screencapture -x "$picture"
  kill "$app" 2>/dev/null
  exit 1
}

# UEFN-Ducky becomes Ducky-Launcher, so the window has the id of the start.
window_runs() { ps -p "$app" -o command= | grep -q "MacOS/Ducky-Launcher"; }
backend_runs() { pgrep -P "$app" -f "MacOS/Ducky-Backend" >/dev/null; }
page_served() {
  local port
  for port in $(lsof -nP -a -p "$app" -iTCP -sTCP:LISTEN -Fn 2>/dev/null | sed -n 's/^n.*://p'); do
    curl -fsS -m 5 "http://127.0.0.1:$port/" 2>/dev/null | grep -q '<div id="root"' && return 0
  done
  return 1
}

picture="${2:-}"
up=
for _ in $(seq 90); do
  kill -0 "$app" 2>/dev/null || fail "it ended at once"
  if window_runs && backend_runs && page_served; then up=1; break; fi
  sleep 1
done
window_runs || fail "Ducky-Launcher does not run"
backend_runs || fail "Ducky-Backend does not run"
[ -n "$up" ] || fail "nobody serves the window's page"
sleep 20
window_runs && backend_runs || fail "it did not stay open"
[ -n "$picture" ] && screencapture -x "$picture"
kill "$app" 2>/dev/null
for _ in $(seq 15); do kill -0 "$app" 2>/dev/null || break; sleep 1; done
kill -9 "$app" 2>/dev/null
echo "plain start ok: the window and its backend run, and the page is served"
