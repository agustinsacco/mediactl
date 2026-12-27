# shellcheck shell=bash disable=SC2154 # record.sh sources this file and sets its variables
api2=/api/v2.0
cookies=$WORK/jackett.cookies
lab=$api2/indexers/mediactl-lab
jar=(-b "$cookies")
printf 'Accept: application/json\n' >"$WORK/headers/jackett"
login() { jackett_login "$cookies" "$1"; }
set_password() { jq -n --arg p "$1" '$p' | curl -sS -o /dev/null -w '%{http_code}' "${jar[@]}" "${json_type[@]}" --data-binary @- "$JACKETT$api2/server/adminpassword"; }

# Every endpoint with the key, with the cookie, and with neither.
matrix() {
  local method path with status location args
  while read -r method path; do
    for with in key cookie neither; do
      args=()
      [ "$with" != cookie ] || args=("${jar[@]}")
      local url="$JACKETT$path"
      if [ "$with" = key ]; then case $url in *\?*) url="$url&apikey=$JACKETT_KEY" ;; *) url="$url?apikey=$JACKETT_KEY" ;; esac; fi
      status=$(printf 'url = "%s"\n' "$url" | curl -sS -K - -m 60 -X "$method" "${args[@]}" -o "$WORK/matrix.body" -w '%{http_code} %{redirect_url}')
      location=${status#* }
      jq -nc --arg call "$method $path" --arg with "$with" --argjson status "${status%% *}" --arg to "${location%%\?*}" \
        --arg start "$(head -c 160 "$WORK/matrix.body" | tr -d '\0')" '{call: $call, with: $with, status: $status, redirect: $to, body_start: $start}'
    done
  done <<LIST | jq -s 'group_by(.call) | map({(.[0].call): (map({(.with): del(.call, .with)}) | add)}) | add'
GET $api2/server/config
GET $api2/server/logs
GET $api2/indexers?configured=true
GET $api2/indexers/mediactl-lab/config
POST $api2/indexers/mediactl-lab/test
GET $api2/indexers/mediactl-lab/results/torznab/api?t=caps
GET $api2/indexers/mediactl-lab/results/torznab/api?t=search&q=
GET $api2/indexers/all/results/torznab/api?t=indexers&configured=true
GET $api2/indexers/all/results?Query=
GET /UI/Dashboard
GET /health
LIST
}
login "$JACKETT_PASSWORD"
fact jackett access_with_admin_password "$(matrix)"

rec jackett server-config.json GET $api2/server/config "${jar[@]}"
rec jackett server-config-no-cookie.txt GET $api2/server/config
rec jackett indexers-configured.json GET "$api2/indexers?configured=true" "${jar[@]}"
rec jackett indexers-all.keep2.json GET "$api2/indexers?configured=false" "${jar[@]}"
rec jackett indexer-config.json GET $lab/config "${jar[@]}"
rec jackett indexer-config-unknown.txt GET $api2/indexers/no-such-indexer/config "${jar[@]}"
rec jackett indexer-test.json POST $lab/test "${jar[@]}"
key_rec() { # NAME PATH: the key goes in the query, and the index shows the path without it.
  rec jackett "$1" GET "$2" -G --data-urlencode "apikey@$WORK/jackett.key"
}
printf '%s' "$JACKETT_KEY" >"$WORK/jackett.key"
key_rec torznab-caps.xml "$lab/results/torznab/api?t=caps"
key_rec torznab-search.xml "$lab/results/torznab/api?t=search&q=Sintel"
key_rec torznab-indexers.xml "$api2/indexers/all/results/torznab/api?t=indexers&configured=true"
key_rec torznab-unknown-indexer.xml "$api2/indexers/no-such-indexer/results/torznab/api?t=caps"
key_rec results.keep3.json "$api2/indexers/all/results?Query="
rec jackett torznab-wrong-key.xml GET "$lab/results/torznab/api?t=caps&apikey=wrong"
rec jackett torznab-no-key.xml GET "$lab/results/torznab/api?t=caps"
rec jackett login-wrong-password.txt POST /UI/Dashboard --data password=wrong

# Hidden items: does the app show them, and can a client set them?
on_disk() { jq -c 'map({id, type, value})' "$WORK/jackett/Jackett/Indexers/mediactl-lab.json"; }
fact jackett indexer_file_before "$(on_disk)"
curl -sS "${jar[@]}" "$JACKETT$lab/config" | jq '. + [{"id": "cookieheader", "type": "hiddendata", "name": "CookieHeader", "value": "lab=1"}]' >"$WORK/config.json"
rec jackett indexer-config-post.json POST $lab/config "${jar[@]}" "${json_type[@]}" --data-binary "@$WORK/config.json"
fact jackett indexer_file_after_setting_a_hidden_item "$(on_disk)"
curl -sS "${jar[@]}" "$JACKETT$lab/config" | jq 'map(select(.id != "password" and .id != "passkey"))' >"$WORK/config.json"
rec jackett indexer-config-post-partial.json POST $lab/config "${jar[@]}" "${json_type[@]}" --data-binary "@$WORK/config.json"
fact jackett indexer_file_after_a_post_without_password "$(on_disk)"
curl -sS "${jar[@]}" "$JACKETT$lab/config" | jq 'map(if .id == "password" then .value = "|||%%PREVJACKPASSWD%%|||" else . end)' >"$WORK/config.json"
rec jackett indexer-config-post-placeholder.json POST $lab/config "${jar[@]}" "${json_type[@]}" --data-binary "@$WORK/config.json"
fact jackett indexer_file_after_the_password_placeholder "$(on_disk)"

# A change of the server settings: is there a restart, and how long is it away?
outage() { # NAME JQ_FILTER
  local start first="" last="" now
  curl -sS "${jar[@]}" "$JACKETT$api2/server/config" | jq "$2" >"$WORK/config.json"
  rec jackett "server-config-post-$1.json" POST $api2/server/config "${jar[@]}" "${json_type[@]}" --data-binary "@$WORK/config.json"
  start=$(now_ms)
  while now=$(($(now_ms) - start)) && [ "$now" -lt 20000 ]; do
    if [ "$(curl -s -m 2 -o /dev/null -w '%{http_code}' "$JACKETT/UI/Login")" = 000 ]; then
      first=${first:-$now}
      last=$(($(now_ms) - start))
    fi
    sleep 0.05
  done
  fact jackett "outage_after_$1" "{\"first_failure_ms\": ${first:-null}, \"last_failure_ms\": ${last:-null}, \"watched_ms\": 20000}"
}
outage cache_ttl '.cache_ttl = 2200'
outage flaresolverr '.flaresolverrurl = "http://flaresolverr:8191"'
fact jackett cookie_after_restart "$(curl -s -o /dev/null -w '%{http_code}' "${jar[@]}" "$JACKETT$api2/server/config")"
curl -sS "${jar[@]}" "$JACKETT$api2/server/config" | jq '.flaresolverrurl = "not a url"' >"$WORK/config.json"
rec jackett server-config-post-invalid.json POST $api2/server/config "${jar[@]}" "${json_type[@]}" --data-binary "@$WORK/config.json"

rec jackett logs.keep5.json GET $api2/server/logs "${jar[@]}"
fact jackett log_time "$(jq -n --arg newest "$(curl -sS "${jar[@]}" "$JACKETT$api2/server/logs" | jq -r '.[0].When')" \
  --arg utc "$(date -u +%FT%TZ)" --arg zone "$LAB_TZ" '{newest: $newest, utc_now: $utc, container_zone: $zone}')"

set_password "" >/dev/null
# Without an admin password, is the cookie of the login page enough?
rm -f "$cookies"
curl -sS -o /dev/null -L -c "$cookies" -b "$cookies" "$JACKETT/UI/Login"
fact jackett login_page_alone_gives_a_session_without_a_password "$(curl -s -o /dev/null -w '%{http_code}' "${jar[@]}" "$JACKETT$api2/server/config")"
login ""
fact jackett access_without_admin_password "$(matrix)"
set_password "$JACKETT_PASSWORD" >/dev/null
login "$JACKETT_PASSWORD"
