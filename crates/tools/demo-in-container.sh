#!/bin/sh
# End-to-end demo inside the build container: host + CLI, create → prompt → follow.
#
#   sh /work/tools/demo-in-container.sh            # echo model (mock)
#   sh /work/tools/demo-in-container.sh --mock-tools
#
# `--mock-tools` gives the host a scripted tool loop, so the first prompt runs
# fs_write → fs_read → shell and the second one falls back to the echo reply.
set -eu

MODE="${1:---mock}"
PORT="${PORT:-47817}"
TOKEN="${TOKEN:-devtoken}"
BASE="http://127.0.0.1:$PORT"
JAR="/tmp/dsh-rust-cookie.json"
WORKDIR="/work/.demo-work"

cd /work
rm -f "$JAR"
rm -rf "$WORKDIR"
mkdir -p "$WORKDIR"

echo "### starting host ($MODE)"
./target/debug/dsh-rust-host --port "$PORT" --token "$TOKEN" --cwd "$WORKDIR" "$MODE" >/tmp/dsh-host.log 2>&1 &
HOST_PID=$!
trap 'kill $HOST_PID 2>/dev/null || true' EXIT INT TERM

i=0
while [ "$i" -lt 100 ]; do
  if grep -q "listening on" /tmp/dsh-host.log 2>/dev/null; then break; fi
  i=$((i + 1))
  sleep 0.05
done
cat /tmp/dsh-host.log

CLI="./target/debug/dsh-rust-cli"
echo
echo "### 1. auth (GET /?token= → 303 + cookie)"
$CLI auth --url "$BASE" --token "$TOKEN" --jar "$JAR"
$CLI auth whoami --jar "$JAR"

echo
echo "### 2. sessions create"
SID=$($CLI sessions create --cwd "$WORKDIR" --jar "$JAR")
echo "sessionId=$SID"
$CLI sessions list --jar "$JAR"

echo
echo "### 3. prompt #1 (tool loop)$( [ "$MODE" = "--mock-tools" ] || echo " — echo")"
$CLI prompt "$SID" --text "compare-shapes: hello" --jar "$JAR"
echo
echo "### 4. follow (mux session/follow) — exits on turn/end"
$CLI follow "$SID" --jar "$JAR"

echo
echo "### 5. prompt #2 + follow"
$CLI prompt "$SID" --text "second turn: hello again" --jar "$JAR"
$CLI follow "$SID" --jar "$JAR"

echo
echo "### 6. session/events page"
$CLI events "$SID" --max 4 --jar "$JAR"

echo
echo "### 7. tool side effects in the workspace"
find "$WORKDIR" -type f | sort
cat "$WORKDIR"/notes/demo.txt 2>/dev/null || true

echo
echo "### host stats"
echo "events in log: $($CLI events "$SID" --jar "$JAR" 2>/dev/null | wc -l)"
echo "done."
