#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Builds the image and checks it in two modes: every isolation layer (with
# CAP_SYS_ADMIN and no AppArmor profile), and Docker's default privileges
# with the layers that need more turned off.
#
#   packaging/docker/smoke-test.sh <qtype_stack checkout> [maximalocal.mac]
#   (without maximalocal.mac, the server generates it from the STACK sources)
#
# Needs docker (root or the docker group). The image's configuration uses
# the default spawner, fork: the endpoint must fork its workers, and the
# sandbox checks also run through its mother. Set SPAWNER=exec to check
# the exec spawner instead. Set SKIP_BUILD=1 to reuse the
# image, IMAGE to name it, BUILD_ARGS for extra 'docker build' arguments,
# MAXIMA_SOURCES to a directory of maxima-<version>.tar.gz files to build
# from instead of downloading.
set -u
STACK=$(realpath "${1:?path to a qtype_stack checkout}")
ML=${2:+$(realpath "$2")}
IMAGE=${IMAGE:-maximapool:smoke}
PORT=${PORT:-18090}
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
# Staged files are copied into the containers with 'docker cp' rather than
# bind-mounted: a confined daemon (the docker snap) cannot see most host
# paths. The stage lives in target/, which the docker CLI can read.
WORK="$ROOT/target/docker-smoke"
rm -rf "$WORK"; mkdir -p "$WORK"
trap 'docker rm -f mp-smoke mp-smoke-check >/dev/null 2>&1; rm -rf "$WORK"' EXIT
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

# The endpoint: the parts of STACK the server reads, and maximalocal.mac if
# one was given.
EP="$WORK/endpoints/stack"
mkdir -p "$EP/stack/stack/cas"
cp "$STACK/settings.php" "$EP/stack/"
cp -r "$STACK/stack/maxima" "$EP/stack/stack/"
cp "$STACK/stack/cas/installhelper.class.php" "$STACK/stack/cas/casstring.units.class.php" "$EP/stack/stack/cas/"
if [ -n "$ML" ]; then cp "$ML" "$EP/maximalocal.mac"; fi

# The image's configuration, with the spawner set.
SPAWNER=${SPAWNER:-fork}
docker run --rm --entrypoint cat "$IMAGE" /etc/maximapool/maximapool.toml > "$WORK/full.toml"
sed -i '/^spawner = /d' "$WORK/full.toml"
if grep -q '^\[pool\]' "$WORK/full.toml"; then
  sed -i "s/^\[pool\]\$/[pool]\nspawner = \"$SPAWNER\"/" "$WORK/full.toml"
else
  printf '\n[pool]\nspawner = "%s"\n' "$SPAWNER" >> "$WORK/full.toml"
fi
grep -q "^spawner = \"$SPAWNER\"" "$WORK/full.toml" || { echo "cannot set the spawner in the image's configuration" >&2; exit 1; }
echo "== spawner: $SPAWNER"
# A configuration for Docker's default privileges.
cp "$WORK/full.toml" "$WORK/reduced.toml"
cat >> "$WORK/reduced.toml" <<'TOML'

[isolation]
mount_namespace = false
pid_namespace = false
ipc_namespace = false
uts_namespace = false
net_namespace = false
cgroups = false
TOML

# create <name> <config or ""> <docker create args...> -- <command...>
create() {
  local name=$1 config=$2; shift 2
  local opts=()
  while [ "$1" != "--" ]; do opts+=("$1"); shift; done; shift
  docker rm -f "$name" >/dev/null 2>&1
  docker create --name "$name" "${opts[@]}" "$IMAGE" "$@" >/dev/null || return 1
  docker cp "$WORK/endpoints/." "$name:/etc/maximapool/endpoints/" >/dev/null || return 1
  if [ -n "$config" ]; then docker cp "$config" "$name:/etc/maximapool/maximapool.toml" >/dev/null || return 1; fi
}

check_mode() {
  local name=$1 config=$2; shift 2
  echo; echo "== $name"
  echo "-- sandbox-check"
  if [ "$SPAWNER" = fork ]; then
    # The checks through the mother need the endpoint's image: build it in
    # the same container first.
    if create mp-smoke-check "$config" "$@" --entrypoint /bin/sh -- \
         -c 'maximapool build >/dev/null && exec maximapool sandbox-check --fork stack' \
       && docker start -a mp-smoke-check 2>&1 | tail -40 \
       && [ "$(docker inspect -f '{{.State.ExitCode}}' mp-smoke-check)" = 0 ]; then
      ok "sandbox-check, also through the fork spawner"
    else
      bad "sandbox-check (fork)"
    fi
  elif create mp-smoke-check "$config" "$@" -- sandbox-check && docker start -a mp-smoke-check 2>&1 | tail -25 \
     && [ "$(docker inspect -f '{{.State.ExitCode}}' mp-smoke-check)" = 0 ]; then
    ok "sandbox-check"
  else
    bad "sandbox-check"
  fi
  docker rm -f mp-smoke-check >/dev/null 2>&1

  create mp-smoke "$config" --stop-timeout 70 -p "127.0.0.1:$PORT:8080" "$@" -- serve && docker start mp-smoke >/dev/null \
    || { bad "start"; docker logs mp-smoke 2>&1 | tail -20; docker rm -f mp-smoke >/dev/null 2>&1; return; }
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
  if [ "$r" = 416 ]; then ok "timeout (416)"; else bad "timeout request: HTTP $r, expected 416"; fi
  sleep 3
  local z
  z=$(docker exec mp-smoke sh -c 'grep -l "^State:.*Z" /proc/[0-9]*/status 2>/dev/null | wc -l')
  if [ "$z" = 0 ]; then ok "no zombies"; else bad "$z zombie(s)"; docker exec mp-smoke sh -c 'grep -H "^Name\|^PPid" $(grep -l "^State:.*Z" /proc/[0-9]*/status)'; fi
  echo "-- status"
  docker exec mp-smoke maximapool status | tee "$WORK/status" || bad "status"
  if [ "$SPAWNER" = fork ]; then
    if grep -q "forked" "$WORK/status"; then ok "the endpoint forks its workers"; else bad "the endpoint does not fork"; fi
    r=$(curl -s -o /dev/null -w "%{http_code}" --data "input=p%3Aplot(x%5E2%2C%5Bx%2C-1%2C1%5D)%3B&timeout=10000&ploturlbase=https%3A%2F%2Fm.example%2Fplots%2F" "http://127.0.0.1:$PORT/stack")
    if [ "$r" = 200 ]; then ok "plot from a forked worker"; else bad "plot request: HTTP $r"; fi
  fi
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

check_mode "all layers: --cap-add SYS_ADMIN --security-opt apparmor=unconfined" "$WORK/full.toml" \
  --cap-add SYS_ADMIN --security-opt apparmor=unconfined
check_mode "Docker's default privileges, namespaces and cgroups off" "$WORK/reduced.toml"

echo; echo "== $pass passed, $fail failed"
[ "$fail" = 0 ]
