#!/usr/bin/env bash
# Calls what mediactl calls, answers the open questions, and writes scrubbed fixtures.
# Usage: record.sh [FIXTURE_DIR]. Raw answers stay in the work directory.
source "$(dirname "$0")/lib.sh"
load_secrets
FIXTURES=$(realpath -m "${1:-$WORK/fixtures}")
RAW=$WORK/raw
rm -rf "$RAW" "$FIXTURES"

# rec APP NAME METHOD PATH [CURL ARG]...: saves the body as it is, and its status in index.json.
# NAME has an extension. NAME.keepN.json keeps only the first N items of the main list.
# AS=none sends no credential, AS=FILE sends the header lines in $WORK/headers/FILE.
rec() {
  local app=$1 name=$2 method=$3 path=$4 base dir auth=()
  shift 4
  base=${app^^}
  dir=$RAW/$app
  mkdir -p "$dir"
  [ "${AS:-$app}" = none ] || auth=(-H "@$WORK/headers/${AS:-$app}")
  local meta
  meta=$(curl -sS -m 150 -X "$method" "${auth[@]}" "$@" -o "$dir/$name" -D "$WORK/answer-headers" \
    -w '%{http_code} %{time_total}' "${!base}$path") || meta="000 0"
  [ -f "$dir/$name" ] || : >"$dir/$name"
  jq -n -c --arg name "$(sed 's/\.keep[0-9]*\.json$/.json/' <<<"$name")" --arg method "$method" --arg path "$path" \
    --argjson status "$((10#${meta%% *}))" --arg seconds "${meta##* }" --rawfile headers "$WORK/answer-headers" '
      ($headers | split("\r\n") | map(capture("^(?<k>[^:]+): (?<v>.*)$")? // empty)
        | map({(.k | ascii_downcase): .v}) | add // {}) as $h
      | {name: $name, method: $method, path: $path, status: $status, seconds: ($seconds | tonumber | . * 10 | round / 10),
         content_type: $h["content-type"], location: $h.location,
         headers: ($h | with_entries(select(.key | test("^(x-transmission|www-authenticate|date$)"))))}
      | with_entries(select(.value != null and .value != {}))' >>"$dir/index.jsonl"
  # An empty or non-JSON body under a .json name is a fact worth seeing, not a crash.
  if [[ $name == *.json ]] && ! jq -e 'true' "$dir/$name" >/dev/null 2>&1; then
    mv "$dir/$name" "$dir/${name%.json}.txt"
  fi
  LAST_STATUS=$((10#${meta%% *}))
  log "$app $method $path -> $LAST_STATUS"
}
body() { cat "$RAW/$1/$2"; }

# fact APP KEY JSON: an observation that is not one answer, saved in facts.json.
fact() {
  mkdir -p "$RAW/$1"
  jq -n -c --arg key "$2" --argjson value "$3" '{($key): $value}' >>"$RAW/$1/facts.jsonl"
  log "$1 fact $2: $(head -c 300 <<<"$3")"
}
now_ms() { date +%s%3N; }
json_type=(-H 'Content-Type: application/json')

failed=()
for app in ${E2E_APPS:-radarr sonarr transmission jackett flaresolverr plex tdarr}; do
  log "=== $app"
  script=$app
  case $app in radarr | sonarr) script=arr ;; esac
  # A subshell with errexit: one broken app must not hide the answers of the others.
  set +e
  (
    set -e
    # shellcheck source=/dev/null
    source "$E2E_DIR/record/$script.sh"
  )
  code=$?
  set -e
  [ "$code" = 0 ] || failed+=("$app")
done

for app in "$RAW"/*/; do
  for name in index facts; do
    [ ! -f "$app$name.jsonl" ] || {
      if [ "$name" = facts ]; then jq -s 'add' "$app$name.jsonl"; else jq -s '.' "$app$name.jsonl"; fi >"$app$name.json"
      rm "$app$name.jsonl"
    }
  done
done
python3 "$E2E_DIR/scrub.py" "$RAW" "$FIXTURES" "$E2E_VERSION" "$WORK/secrets.env"
[ ${#failed[@]} = 0 ] || die "recording failed for: ${failed[*]}"
