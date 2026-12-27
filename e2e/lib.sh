# shellcheck shell=bash
# Shared by up.sh, seed.sh and record.sh. Needs E2E_VERSION=oldest|latest.
set -euo pipefail

E2E_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
case "${E2E_VERSION:-}" in
  oldest | latest) ;;
  *) echo "set E2E_VERSION to oldest or latest" >&2; exit 2 ;;
esac
export WORK="${E2E_WORK:-$E2E_DIR/.work}/$E2E_VERSION"
export LAB_TZ=Asia/Kolkata # UTC+05:30 all year, so local time never looks like UTC
HOST_UID=$(id -u)
HOST_GID=$(id -g)
export HOST_UID HOST_GID

set -a
# shellcheck source=/dev/null
source "$E2E_DIR/versions/$E2E_VERSION.env"
# shellcheck disable=SC2034 # exported for compose.yml by set -a
# The oldest Tdarr has no login. The latest one has it on by default.
if [ "$E2E_VERSION" = latest ]; then TDARR_AUTH=true TDARR_FFMPEG=8; else TDARR_AUTH=false TDARR_FFMPEG=6; fi
set +a

RADARR=http://127.0.0.1:7878
SONARR=http://127.0.0.1:8989
TRANSMISSION=http://127.0.0.1:9091/transmission/rpc
JACKETT=http://127.0.0.1:9117
FLARESOLVERR=http://127.0.0.1:8191
PLEX=http://127.0.0.1:32400
TDARR=http://127.0.0.1:8266
export RADARR SONARR TRANSMISSION JACKETT FLARESOLVERR PLEX TDARR
# shellcheck disable=SC2034 # used by the scripts that source this file
json_type=(-H 'Content-Type: application/json')

log() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*" >&2; }
die() { log "error: $*"; exit 1; }

load_secrets() {
  [ -f "$WORK/secrets.env" ] || die "run e2e/up.sh first"
  set -a
  # shellcheck source=/dev/null
  source "$WORK/secrets.env"
  set +a
}

compose() { docker compose --project-directory "$E2E_DIR" -f "$E2E_DIR/compose.yml" "$@"; }

# wait_for SECONDS WHAT COMMAND...: runs COMMAND every second until it succeeds.
wait_for() {
  local limit=$1 what=$2 end
  shift 2
  end=$((SECONDS + limit))
  until "$@" >/dev/null 2>&1; do
    [ "$SECONDS" -lt "$end" ] || { log "gave up after ${limit}s: $what"; return 1; }
    sleep 1
  done
  log "ready: $what"
}

# http APP METHOD PATH [JSON]: prints the body. On an HTTP error it shows the body on stderr and fails. The key comes from a file, not from argv.
http() {
  local app=$1 method=$2 path=$3 base answer code=0
  base=${app^^}
  local args=(-sS --fail-with-body -m 120 -X "$method" -H "@$WORK/headers/$app" "${!base}$path")
  if [ $# -gt 3 ]; then
    answer=$(printf '%s' "$4" | curl "${args[@]}" "${json_type[@]}" --data-binary @-) || code=$?
  else
    answer=$(curl "${args[@]}") || code=$?
  fi
  [ "$code" = 0 ] || { log "$app $method $path failed: $(head -c 600 <<<"$answer")"; return "$code"; }
  printf '%s\n' "$answer"
}

# Jackett sends every visitor through a cookie check, also when there is no password.
jackett_login() { # COOKIE_FILE PASSWORD
  rm -f "$1"
  curl -sS -o /dev/null -L -c "$1" -b "$1" "$JACKETT/UI/Login"
  printf 'password=%s' "$2" | curl -sS -o /dev/null -L -c "$1" -b "$1" --data-binary @- "$JACKETT/UI/Dashboard"
  grep -q $'\tJackett\t' "$1"
}
