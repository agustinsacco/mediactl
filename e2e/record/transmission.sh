# shellcheck shell=bash disable=SC2154 # record.sh sources this file and sets its variables
session=$(curl -sS -D - -o /dev/null -H "@$WORK/headers/transmission" "$TRANSMISSION" | tr -d '\r' | sed -n 's/^X-Transmission-Session-Id: //Ip')
{ cat "$WORK/headers/transmission"; printf 'X-Transmission-Session-Id: %s\n' "$session"; } >"$WORK/headers/transmission-session"
rpc() { AS=transmission-session rec transmission "$1" POST "" "${json_type[@]}" --data "$2"; }
old() { jq -nc --arg method "$1" --argjson arguments "${2:-{\}}" '{method: $method, arguments: $arguments, tag: 7}'; }
new() { jq -nc --arg method "$1" --argjson params "${2:-{\}}" '{jsonrpc: "2.0", method: $method, params: $params, id: 7}'; }

rec transmission handshake.txt POST "" "${json_type[@]}" --data "$(old session-get)"
AS=none rec transmission no-login.txt POST "" "${json_type[@]}" --data "$(old session-get)"
AS=none rec transmission wrong-login.txt POST "" -u labuser:wrong "${json_type[@]}" --data "$(old session-get)"
AS=transmission-session rec transmission wrong-host.txt POST "" -H 'Host: evil.example.com' "${json_type[@]}" --data "$(old session-get)"
AS=transmission-session rec transmission get-request.txt GET ""

old_fields='["id","name","hashString","status","error","errorString","percentDone","rateDownload","rateUpload","eta","uploadRatio","peersConnected","peersSendingToUs","peersGettingFromUs","webseedsSendingToUs","totalSize","sizeWhenDone","leftUntilDone","addedDate","doneDate","activityDate","isFinished","isStalled","downloadDir","labels","queuePosition","trackerStats"]'
new_fields=$(jq -c 'map(gsub("(?<c>[A-Z])"; "_" + (.c | ascii_downcase)))' <<<"$old_fields")
rpc session-get.json "$(old session-get)"
rpc torrent-get.json "$(old torrent-get "{\"fields\": $old_fields}")"
rpc torrent-get-unknown-field.json "$(old torrent-get '{"fields": ["id", "noSuchField"]}')"
rpc torrent-get-no-fields.json "$(old torrent-get)"
rpc session-stats.json "$(old session-stats)"
rpc unknown-method.json "$(old no-such-method)"
rpc not-json.json 'this is not json'
rpc session-set.json "$(old session-set '{"speed-limit-up": 123, "speed-limit-up-enabled": true}')"
rpc jsonrpc-session-get.json "$(new session_get)"
rpc jsonrpc-torrent-get.json "$(new torrent_get "{\"fields\": $new_fields}")"
rpc jsonrpc-unknown-method.json "$(new no_such_method)"
rpc jsonrpc-session-set.json "$(new session_set '{"speed_limit_up": 124}')"
rpc jsonrpc-session-set-wrong-type.json "$(new session_set '{"speed_limit_up": "fast"}')"
rpc session-set-wrong-type.json "$(old session-set '{"speed-limit-up": "fast"}')"
rpc session-set-unknown-key.json "$(old session-set '{"no-such-key": 1}')"

# Which keys can be set? Send each key a changed value on its own, read it back, then restore it.
raw_rpc() { curl -sS -H "@$WORK/headers/transmission-session" "${json_type[@]}" --data-binary @- "$TRANSMISSION"; }
probe_keys() { # SET GET BUILDER RESULT_PATH
  local before after answer key value
  before=$($3 "$2" | raw_rpc | jq -c "$4")
  while read -r key; do
    value=$(jq -c --arg k "$key" '.[$k] | if type == "boolean" then not elif type == "number" then . + 1
      elif type == "string" then . + "x" else . end' <<<"$before")
    case $key in
      encryption) value='"required"' ;;
      preferred_transports) value=$(jq -c --arg k "$key" 'if .[$k] == ["tcp"] then ["utp", "tcp"] else ["tcp"] end' <<<"$before") ;;
    esac
    answer=$($3 "$1" "$(jq -nc --arg k "$key" --argjson v "$value" '{($k): $v}')" | raw_rpc)
    after=$($3 "$2" | raw_rpc | jq -c "$4")
    jq -nc --arg k "$key" --argjson before "$before" --argjson after "$after" --argjson value "$value" --argjson answer "$answer" \
      '{($k): {answer: ($answer.result // $answer.error), set: ($before[$k] != $value and $after[$k] == $value)}}'
    $3 "$1" "$(jq -nc --arg k "$key" --argjson b "$before" '{($k): $b[$k]}')" | raw_rpc >/dev/null
  done < <(jq -r 'keys[]' <<<"$before") | jq -s add
}
fact transmission settable_old_protocol "$(probe_keys session-set session-get old .arguments)"
if [ "$E2E_VERSION" = latest ]; then
  fact transmission settable_jsonrpc "$(probe_keys session_set session_get new .result)"
fi
