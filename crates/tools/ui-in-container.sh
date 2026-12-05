#!/bin/sh
# Serve the official DSH Web shell from the **Rust** host inside the build
# container, so the headless-Chrome acceptance run can drive it from Windows.
#
#   PORT=47830 TOKEN=uitoken DSH_ASAR=/dsh-install/app.asar \
#     sh /work/tools/ui-in-container.sh
#
# The official install is bind-mounted read-only at /dsh-install (the Rust host
# reads the shell's dist/ and the client module bundles straight out of
# app.asar). The model key is only ever read from the container environment:
# DEEPSEEK_API_KEY / ANTHROPIC_API_KEY → provider=anthropic (deepseek-flash).
set -eu

PORT="${PORT:-47830}"
TOKEN="${TOKEN:-uitoken}"
WORKDIR="${WORKDIR:-/work/.ui-work}"
PROVIDER="${PROVIDER:-auto}"
MODEL="${MODEL:-deepseek-flash}"
# The published container port must be reachable through the container network
# namespace, so the acceptance run binds 0.0.0.0 (the launch-token cookie still
# guards `/` and `/api/*`).
BIND="${BIND:-0.0.0.0}"

rm -rf "$WORKDIR"
mkdir -p "$WORKDIR"

echo "### bind=$BIND:$PORT token=$TOKEN workdir=$WORKDIR"
echo "### DSH_ASAR=${DSH_ASAR:-unset}"
if [ -n "$(printenv DEEPSEEK_API_KEY || true)" ]; then
  echo "### DEEPSEEK_API_KEY: present (value never printed)"
else
  echo "### DEEPSEEK_API_KEY: absent -> deterministic mock model"
fi

cd /work
exec ./target/debug/dsh-rust-host \
  --bind "$BIND:$PORT" \
  --token "$TOKEN" \
  --cwd "$WORKDIR" \
  --provider "$PROVIDER" \
  --model "$MODEL" \
  --max-steps 6 \
  --shell-timeout-ms 20000
