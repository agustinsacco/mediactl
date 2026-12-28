# shellcheck shell=bash
# Runs mediactl against the lab and records what does not hold.
#
# Shell, because the other side of each check is one curl and one jq filter, the lab already has both, and a failure
# then shows a command that a person can repeat. A Rust test would need its own client for each app.
#
#   run EXIT ARG...     runs mediactl and ends the part when the exit code is another one
#   look EXIT ARG...    the same for a command that only reads, and also runs it with --output text
#   refuse KIND ARG...  the command must fail with this error kind
#   check WHAT FILTER   a jq filter on the last result must be true
#   app WHAT FILTER     a jq filter on stdin, the answer of the app itself, must be true
# A check that fails is recorded, and the part goes on.
# shellcheck source=e2e/lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/../lib.sh"

TEST=$WORK/test
RUNS=$TEST/runs
FAILURES=$TEST/failures.txt
USER_HOME=$TEST/home
CONFIG=$USER_HOME/.config/mediactl/config.toml
STATE=$USER_HOME/.local/state/mediactl
CACHE=$USER_HOME/.cache/mediactl
MEDIACTL=$USER_HOME/.local/bin/mediactl
# The last one is of the stack that runs now.
SECRET_FILES=("$WORK/secrets.env")
export TEST RUNS FAILURES CONFIG STATE CACHE

fail() {
  log "FAIL [$PART] $1"
  { echo "[$PART] $1"; [ $# -lt 2 ] || head -40 <<<"$2" | cut -c1-2500 | sed 's/^/    /'; } >>"$FAILURES"
  [ $# -lt 2 ] || head -40 <<<"$2" | cut -c1-2500 | sed 's/^/    /' >&2
}

# The name of the command, as in the schema. The longest one counts: "queue retry" is not "queue".
command_name() {
  local two="${1:-} ${2:-}"
  if jq -e --arg name "$two" 'any(.commands[]; .name == $name)' "$TEST/schema.json" >/dev/null; then echo "$two"; else echo "${1:-}"; fi
}

# The environment has nothing of the lab, so a secret can come only from the config.
mediactl() {
  env -i PATH="$PATH" HOME="$USER_HOME" TZ=UTC "${WITH_ENV[@]}" "$MEDIACTL" "$@"
}
WITH_ENV=()
PART=setup
STDIN=/dev/null

# Keeps the command, both outputs and the exit code. Sets OUT, ERR and CODE.
invoke() {
  local number
  number=$(printf '%04d' "$(($(find "$RUNS" -name '*.cmd' | wc -l) + 1))")
  OUT=$RUNS/$number.out ERR=$RUNS/$number.err CODE=0
  printf 'mediactl %s\n' "${*@Q}" >"$RUNS/$number.cmd"
  mediactl "$@" <"$STDIN" >"$OUT" 2>"$ERR" || CODE=$?
  echo "$CODE" >"$RUNS/$number.code"
  log "[$PART] mediactl $* -> $CODE"
}
last_output() { printf 'stdout: %s\nstderr: %s\n' "$(head -c 3000 "$OUT")" "$(tail -c 1500 "$ERR")"; }

run() {
  local expected=$1 name faults
  shift
  invoke "$@"
  if [ "$CODE" != "$expected" ]; then
    fail "mediactl $* ended with $CODE, not with $expected" "$(last_output)"
    return 1
  fi
  name=$(command_name "$@")
  case $CODE in 0 | 12 | 20 | 21) echo "$name" >>"$TEST/commands.txt" ;; esac
  # What the schema promises, on real data. An error has no result, and some commands print a text.
  if [ -s "$OUT" ] && jq -e . "$OUT" >/dev/null 2>&1 && [ "$name" != schema ]; then
    faults=$(jq -r --argjson command "$(jq -c --arg name "$name" '.commands[] | select(.name == $name)' "$TEST/schema.json")" \
      -f "$E2E_DIR/test/fields.jq" "$OUT")
    [ -z "$faults" ] || fail "mediactl $*: the result is not as declared" "$faults"
  fi
}

look() {
  local expected=$1 out code
  shift
  run "$expected" "$@" || return 1
  out=$OUT code=$CODE
  invoke "$@" --output text
  if [ "$CODE" != "$expected" ] || [ ! -s "$OUT" ] || jq -e 'type == "object"' "$OUT" >/dev/null 2>&1; then
    fail "mediactl $* --output text ended with $CODE" "$(last_output)"
  fi
  OUT=$out CODE=$code
}

error() { tail -n 1 "$ERR" | jq -r ".error.$1" 2>/dev/null; }

refuse() {
  local kind=$1
  shift
  invoke "$@"
  if [ "$(error kind)" != "$kind" ]; then
    fail "mediactl $* did not fail with $kind" "$(last_output)"
    return 1
  fi
}

check() { # WHAT FILTER [JQ ARG]...
  local what=$1 filter=$2
  shift 2
  if ! jq -e "$@" "$filter" "$OUT" >/dev/null 2>&1; then
    fail "$what" "$(printf '%s\nfilter: %s %s\n%s' "$(cat "${OUT%.out}.cmd")" "$filter" "$*" "$(last_output)")"
  fi
}

app() { # WHAT FILTER [JQ ARG]..., the answer on stdin
  local what=$1 filter=$2 answer
  shift 2
  answer=$(cat)
  jq -e "$@" "$filter" <<<"$answer" >/dev/null 2>&1 ||
    fail "$what" "$(printf 'the app does not agree\nfilter: %s %s\nanswer: %s' "$filter" "$*" "$(head -c 1500 <<<"$answer")")"
}

same() { # WHAT EXPECTED ACTUAL
  [ "$2" = "$3" ] || fail "$1" "$(printf 'expected: %s\nactual:   %s' "$2" "$3")"
}

# Waits, and records when it never comes true.
until_true() { # SECONDS WHAT COMMAND...
  wait_for "$@" && return 0
  fail "$2: not within $1 seconds"
  return 1
}

# One part of a suite. It ends at the first run that gives something unexpected, and the next part still runs.
part() { # NAME FUNCTION
  PART=$1
  local code
  log "=== $PART"
  set +e
  (
    set -e
    "$2"
  )
  code=$?
  set -e
  [ "$code" = 0 ] || fail "the part stopped before its end"
}

# As a user does it: the archive of a release, its checksums and the install script.
install_mediactl() {
  local files=$TEST/release
  mkdir -p "$RUNS" "$files" "$USER_HOME"
  chmod 700 "$USER_HOME"
  tar -czf "$files/mediactl-linux-x64.tar.gz" -C "$(dirname "$MEDIACTL_BINARY")" "$(basename "$MEDIACTL_BINARY")"
  (cd "$files" && sha256sum -- *.tar.gz >SHA256SUMS)
  env -i PATH="$PATH" HOME="$USER_HOME" MEDIACTL_BASE_URL="file://$files" sh "$E2E_DIR/../install.sh"
  mediactl schema --json >"$TEST/schema.json"
  : >"$FAILURES"
  : >"$TEST/commands.txt"
}

secrets_json() {
  jq -n '{"radarr.api_key": env.RADARR_KEY, "sonarr.api_key": env.SONARR_KEY, "jackett.api_key": env.JACKETT_KEY,
    "jackett.admin_password": env.JACKETT_PASSWORD, "transmission.username": env.TRANSMISSION_USER,
    "transmission.password": env.TRANSMISSION_PASS, "plex.token": env.PLEX_TOKEN, "tdarr.api_key": env.TDARR_KEY}'
}

# The whole config from nothing, for a suite that tests something else.
connect_mediactl() {
  secrets_json >"$TEST/secrets.json"
  STDIN=$TEST/secrets.json run 0 init --yes --secrets-stdin
  check "init connects every app" '.ready and (.missing == []) and (.services | length == 7)'
}

container() { compose ps -q "$1"; }

# Every secret of the lab against every output of every run. Then the list of what failed.
finish() {
  PART="the end"
  python3 "$E2E_DIR/test/leaks.py" "$TEST" "$USER_HOME/.config/mediactl/secrets.json" "${SECRET_FILES[@]}" ||
    fail "the search for secrets in the outputs did not pass, see the line above"
  log "$(find "$RUNS" -name '*.cmd' | wc -l) runs of mediactl, $(sort -u "$TEST/commands.txt" | wc -l) different commands"
  [ -s "$FAILURES" ] || { log "every check passed"; return 0; }
  log "$(grep -c '^\[' "$FAILURES") checks failed:"
  cat "$FAILURES" >&2
  return 1
}
