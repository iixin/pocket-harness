#!/bin/sh
# Two Host restarts in one container, driven through the real wire protocol:
#
#   host A  seed one Session + one turn (persist to $STATE_DIR)
#   host B  restart #1: assert the Session, the history and the settings row
#   host C  restart #2: assert again, then keep serving for the headless-Chrome
#           acceptance (`tools/restart-acceptance.mjs`) on the published port
#
# The state directory lives inside the bind-mounted project, so the files can be
# inspected from the host after the run. Run it detached:
#
#   wslc run -d --rm --name dsh-rust-restart -p 47832:47832 \
#     -v <project>:/work -v <install>/resources:/dsh-install:ro \
#     -e DSH_ASAR=/dsh-install/app.asar -w /work \
#     rust:slim sh /work/tools/restart-in-container.sh
set -eu

STATE_DIR="${STATE_DIR:-/work/.restart-state}"
WORKDIR="${WORKDIR:-/work/.restart-work}"
PORT="${PORT:-47832}"
TOKEN="${TOKEN:-uitoken}"
JAR="${JAR:-/tmp/dsh-restart-cookie.json}"
HISTORY_MARKER="${HISTORY_MARKER:-BEFORE-RESTART-7C1}"
HOST=./target/debug/dsh-rust-host
CLI=./target/debug/dsh-rust-cli
HOST_PID=""

rm -rf "$STATE_DIR" "$WORKDIR" "$JAR"
mkdir -p "$STATE_DIR" "$WORKDIR"

start_host() {
  label="$1"
  bind="$2"
  "$HOST" \
    --bind "${bind}:${PORT}" \
    --token "$TOKEN" \
    --cwd "$WORKDIR" \
    --mock --mock-delay-ms 30 \
    --max-steps 4 \
    --state-dir "$STATE_DIR" \
    > "/tmp/dsh-restart-${label}.log" 2>&1 &
  HOST_PID=$!
  tries=0
  until "$CLI" auth --url "http://127.0.0.1:${PORT}" --token "$TOKEN" --jar "$JAR" >/dev/null 2>&1; do
    tries=$((tries + 1))
    if [ "$tries" -gt 150 ]; then
      echo "FAIL: host ${label} never became ready"
      cat "/tmp/dsh-restart-${label}.log"
      exit 1
    fi
    sleep 0.1
  done
  echo "### host ${label} up (pid ${HOST_PID})"
  grep -E '^\[host\] (state|workspace):' "/tmp/dsh-restart-${label}.log" || true
}

stop_host() {
  if [ -n "$HOST_PID" ]; then
    kill "$HOST_PID" 2>/dev/null || true
    wait "$HOST_PID" 2>/dev/null || true
    HOST_PID=""
    sleep 0.3
    echo "### host stopped"
  fi
}

assert_restored() {
  label="$1"
  "$CLI" auth --url "http://127.0.0.1:${PORT}" --token "$TOKEN" --jar "$JAR" >/dev/null
  list="$("$CLI" sessions list --jar "$JAR")"
  echo "### restart ${label}: session list"
  printf '%s\n' "$list"
  if ! printf '%s\n' "$list" | grep -q "$SID"; then
    echo "FAIL: session ${SID} missing after restart ${label}"
    cat "/tmp/dsh-restart-${label}.log"
    exit 1
  fi
  events="$("$CLI" events "$SID" --max 500 --jar "$JAR" 2>/dev/null)"
  count="$(printf '%s\n' "$events" | grep -c '"type"' || true)"
  if ! printf '%s\n' "$events" | grep -q '"type":"user/message"'; then
    echo "FAIL: restored history has no user/message after restart ${label}"
    exit 1
  fi
  if ! printf '%s\n' "$events" | grep -q '"type":"turn/end"'; then
    echo "FAIL: restored history has no turn/end after restart ${label}"
    exit 1
  fi
  if ! printf '%s\n' "$events" | grep -q "$HISTORY_MARKER"; then
    echo "FAIL: restored history lost the seeded prompt ${HISTORY_MARKER} after restart ${label}"
    exit 1
  fi
  settings="$("$CLI" raw settings/describe --jar "$JAR")"
  if ! printf "%s\n" "$settings" | grep -q "restart-acceptance"; then
    echo "FAIL: the settings overlay lost its value after restart ${label}"
    exit 1
  fi
  echo "### restart ${label}: ${count} history records, seeded prompt present, settings overlay present"
}

echo "### state dir: ${STATE_DIR}  workdir: ${WORKDIR}  port: ${PORT}"
echo "### DSH_ASAR=${DSH_ASAR:-unset}"

# ---------------------------------------------------------------- host A: seed
start_host seed 127.0.0.1
SID="$("$CLI" sessions create --cwd "$WORKDIR" --jar "$JAR")"
echo "### seeded session: ${SID}"
"$CLI" prompt "$SID" --text "${HISTORY_MARKER}" --jar "$JAR" >/dev/null
"$CLI" follow "$SID" --max-events 100 --jar "$JAR" > /tmp/dsh-follow-seed.txt 2>&1 || true
grep -q '"type":"turn/end"' /tmp/dsh-follow-seed.txt || {
  echo "FAIL: the seeded turn never settled"
  cat /tmp/dsh-follow-seed.txt
  exit 1
}
# The settings overlay is part of the persisted state too.
"$CLI" raw settings/mutate \
  --args '{"request":{"ns":"ui-settings-general","ops":[{"op":"set","path":["welcomeNoticeVersion"],"value":"restart-acceptance"}]}}' \
  --jar "$JAR" >/dev/null
sleep 0.3
stop_host
echo "### state files after host A:"
ls -la "$STATE_DIR" "$STATE_DIR/sessions"

# ------------------------------------------------------ host B: restart #1
start_host restart1 127.0.0.1
assert_restored 1
stop_host

# ------------------------------------------------------ host C: restart #2
start_host restart2 0.0.0.0
assert_restored 2
echo "RESTART_ACCEPTANCE_OK session=${SID} state=${STATE_DIR}"
echo "### host restart2 left running for the headless-Chrome acceptance"
wait "$HOST_PID"
