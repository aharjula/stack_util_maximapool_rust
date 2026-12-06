#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Builds the image and checks it in two modes: every isolation layer (with
# CAP_SYS_ADMIN and no AppArmor profile), and Docker's default privileges
# with the layers that need more turned off.
#
#   packaging/docker/smoke-test.sh <qtype_stack checkout> <maximalocal.mac>
#
# Needs docker (root or the docker group). Set SKIP_BUILD=1 to reuse the
# image, IMAGE to name it, BUILD_ARGS for extra 'docker build' arguments,
# MAXIMA_SOURCES to a directory of maxima-<version>.tar.gz files to build
# from instead of downloading.
set -u
STACK=$(realpath "${1:?path to a qtype_stack checkout}")
ML=$(realpath "${2:?path to a maximalocal.mac}")
IMAGE=${IMAGE:-maximapool:smoke}
PORT=${PORT:-18090}
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
WORK=$(mktemp -d)
trap 'docker rm -f mp-smoke >/dev/null 2>&1; rm -rf "$WORK"' EXIT
pass=0; fail=0
ok() { echo "  ok: $*"; pass=$((pass + 1)); }
bad() { echo "  FAILED: $*"; fail=$((fail + 1)); }

if [ -z "${SKIP_BUILD:-}" ]; then
  echo "== building $IMAGE"
  copied=()
  if [ -n "${MAXIMA_SOURCES:-}" ]; then
    for f in "$MAXIMA_SOURCES"/maxima-*.tar.gz; do
      [ -e "$f" ] || continue
      t="$ROOT/packaging/docker/sources/$(basename "$f")"
      if [ ! -e "$t" ]; then cp "$f" "$t" && copied+=("$t"); fi
      echo "using $(basename "$f")"
    done
  fi
  docker build ${BUILD_ARGS:-} -f "$ROOT/packaging/docker/Dockerfile" -t "$IMAGE" "$ROOT"
  rc=$?
  for t in "${copied[@]}"; do rm -f "$t"; done
  [ $rc = 0 ] || exit 1
fi

MOUNTS=(-v "$STACK:/etc/maximapool/endpoints/stack/stack:ro"
        -v "$ML:/etc/maximapool/endpoints/stack/maximalocal.mac:ro")

# A configuration for Docker's default privileges.
docker run --rm --entrypoint cat "$IMAGE" /etc/maximapool/maximapool.toml > "$WORK/reduced.toml"
cat >> "$WORK/reduced.toml" <<'TOML'

[isolation]
mount_namespace = false
pid_namespace = false
ipc_namespace = false
uts_namespace = false
net_namespace = false
cgroups = false
TOML

check_mode() {
  local name=$1; shift
  echo; echo "== $name"
  echo "-- sandbox-check"
  docker run --rm "$@" "${MOUNTS[@]}" "$IMAGE" sandbox-check 2>&1 | tail -25
  if [ "${PIPESTATUS[0]}" -eq 0 ]; then ok "sandbox-check"; else bad "sandbox-check"; fi

  docker run -d --name mp-smoke --stop-timeout 70 -p "127.0.0.1:$PORT:8080" "$@" "${MOUNTS[@]}" "$IMAGE" >/dev/null || { bad "start"; return; }
  local t=0
  until curl -s "http://127.0.0.1:$PORT/readyz" | grep -q ready; do
    sleep 2; t=$((t + 2))
    if [ $t -ge 900 ] || ! docker ps -q -f name=mp-smoke | grep -q .; then
      bad "not ready after ${t}s"; docker logs mp-smoke 2>&1 | tail -30; docker rm -f mp-smoke >/dev/null; return
    fi
  done
  ok "ready after ${t}s"
  local r
  r=$(curl -s -o "$WORK/out" -w "%{http_code}" --data "input=1%2B1%3B&timeout=3000" "http://127.0.0.1:$PORT/stack")
  if [ "$r" = 200 ] && grep -q "2" "$WORK/out"; then ok "request"; else bad "request: $r"; cat "$WORK/out"; fi
  # A timeout: the worker is killed; nothing may be left behind.
  r=$(curl -s -o /dev/null -w "%{http_code}" --data "input=a%3A0%24for%20i%3A1%20thru%2010%5E9%20do%20a%3Aa%2B1%3B&timeout=1000" "http://127.0.0.1:$PORT/stack")
  echo "  timeout request: HTTP $r"
  sleep 3
  local z
  z=$(docker exec mp-smoke sh -c 'grep -l "^State:.*Z" /proc/[0-9]*/status 2>/dev/null | wc -l')
  if [ "$z" = 0 ]; then ok "no zombies"; else bad "$z zombie(s)"; docker exec mp-smoke sh -c 'grep -H "^Name\|^PPid" $(grep -l "^State:.*Z" /proc/[0-9]*/status)'; fi
  echo "-- status"
  docker exec mp-smoke maximapool status || bad "status"
  echo "-- reload"
  if docker exec mp-smoke maximapool reload; then ok "reload"; else bad "reload"; fi
  echo "-- processes"
  docker exec mp-smoke sh -c 'for p in /proc/[0-9]*; do printf "%s %s\n" "${p#/proc/}" "$(tr "\0" " " < $p/cmdline | cut -c1-80)"; done' | head -20
  docker stop mp-smoke >/dev/null
  local code
  code=$(docker inspect -f '{{.State.ExitCode}}' mp-smoke)
  if [ "$code" = 0 ]; then ok "graceful stop (exit 0)"; else bad "exit code $code"; fi
  echo "-- server log"
  docker logs mp-smoke 2>&1 | grep -E "WARN|ERROR|capabilities|cgroup|stopping" | cut -c1-200 | head -20
  docker rm mp-smoke >/dev/null
}

check_mode "all layers: --cap-add SYS_ADMIN --security-opt apparmor=unconfined" \
  --cap-add SYS_ADMIN --security-opt apparmor=unconfined
check_mode "Docker's default privileges, namespaces and cgroups off" \
  -v "$WORK/reduced.toml:/etc/maximapool/maximapool.toml:ro"

echo; echo "== $pass passed, $fail failed"
[ "$fail" = 0 ]
