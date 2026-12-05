#!/bin/sh
# Real-model run inside the build container: host + CLI, create → prompt → follow.
#
#   sh tools/real-model-in-container.sh "用 shell 执行 echo anthropic-ok 并复述输出"
#
# Defaults to the DSH conversation backend: provider=anthropic (DeepSeek's
# Anthropic-compatible endpoint), model=deepseek-flash, key DEEPSEEK_API_KEY.
# Override with PROVIDER=deepseek (OpenAI-compatible) or PROVIDER=dashscope.
#
# The key is NOT part of this script: pass it in the environment
# (`wslc run -e DEEPSEEK_API_KEY=...`) and the host reads it at startup.
set -eu

PROMPT="${1:-用 shell 执行 echo anthropic-ok 并复述输出}"
PROVIDER="${PROVIDER:-anthropic}"
MODEL="${MODEL:-deepseek-flash}"
PORT="${PORT:-47818}"
TOKEN="${TOKEN:-realtoken}"
BASE="http://127.0.0.1:$PORT"
JAR="/tmp/dsh-rust-real-cookie.json"
WORKDIR="/work/.demo-work-real"

case "$PROVIDER" in
  anthropic) KEYVAR=ANTHROPIC_API_KEY ;;
  deepseek)  KEYVAR=DEEPSEEK_API_KEY ;;
  dashscope) KEYVAR=DASHSCOPE_API_KEY ;;
  *) echo "PROVIDER must be anthropic, deepseek or dashscope" >&2; exit 2 ;;
esac
# The desktop/mobile conversation key lives under DEEPSEEK_API_KEY in the DSH
# credential store and is what the Anthropic-compatible endpoint accepts.
if [ "$PROVIDER" = "anthropic" ] && [ -z "$(printenv "$KEYVAR" || true)" ] && [ -n "$(printenv DEEPSEEK_API_KEY || true)" ]; then
  ANTHROPIC_API_KEY="$DEEPSEEK_API_KEY"
  export ANTHROPIC_API_KEY
  KEYVAR=ANTHROPIC_API_KEY
fi
if [ -z "$(printenv "$KEYVAR" || true)" ]; then
  echo "missing $KEYVAR in the container environment" >&2
  exit 3
fi

cd /work
rm -f "$JAR"
rm -rf "$WORKDIR"
mkdir -p "$WORKDIR"

echo "### starting host (provider=$PROVIDER model=$MODEL)"
./target/debug/dsh-rust-host --port "$PORT" --token "$TOKEN" --cwd "$WORKDIR" \
  --provider "$PROVIDER" --model "$MODEL" --shell-timeout-ms 15000 >/tmp/dsh-real-host.log 2>&1 &
HOST_PID=$!
trap 'kill $HOST_PID 2>/dev/null || true' EXIT INT TERM

i=0
while [ "$i" -lt 200 ]; do
  if grep -q "listening on" /tmp/dsh-real-host.log 2>/dev/null; then break; fi
  if ! kill -0 "$HOST_PID" 2>/dev/null; then echo "host died:"; cat /tmp/dsh-real-host.log; exit 1; fi
  i=$((i + 1))
  sleep 0.05
done
grep -E "^\[host\]|listening on|dsh web" /tmp/dsh-real-host.log

CLI="./target/debug/dsh-rust-cli"
$CLI auth --url "$BASE" --token "$TOKEN" --jar "$JAR" >/dev/null
SID=$($CLI sessions create --cwd "$WORKDIR" --jar "$JAR")
echo "sessionId=$SID"

START=$(date +%s%3N 2>/dev/null || date +%s)
$CLI prompt "$SID" --text "$PROMPT" --jar "$JAR" --client-tz Asia/Shanghai
echo "### follow (real model, this waits for the turn)"
$CLI follow "$SID" --jar "$JAR" --max-events 400
END=$(date +%s%3N 2>/dev/null || date +%s)
echo "elapsed_ms=$((END - START))"

echo "### summary"
$CLI events "$SID" --jar "$JAR" 2>/dev/null | grep -oE '"type":"[a-z]+(/[a-z-]+)+"' | sed 's/"type":"//; s/"//' | paste -sd ' ' -
echo "### workspace"
find "$WORKDIR" -type f | sort
