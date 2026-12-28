# shellcheck shell=bash disable=SC2154 # record.sh sources this file and sets its variables
printf 'Accept: application/json\nX-Plex-Token: wrong\n' >"$WORK/headers/plex-wrong"
rec plex identity.json GET /identity
AS=none rec plex identity-no-accept.xml GET /identity
rec plex root.json GET /
rec plex sessions-empty.json GET /status/sessions
rec plex accounts.json GET /accounts
rec plex sections.json GET /library/sections
rec plex section-all.json GET /library/sections/1/all
rec plex metadata.json GET /library/metadata/1
rec plex prefs.keep12.json GET /:/prefs
rec plex prefs-server.json GET /:/prefs/get
rec plex activities.json GET /activities
rec plex unknown-path.txt GET /no/such/path
rec plex scan.txt GET /library/sections/1/refresh
rec plex scan-unknown.txt GET /library/sections/999/refresh
rec plex history-empty.json GET "/status/sessions/history/all?sort=viewedAt:desc"
AS=plex-wrong rec plex wrong-token-allowed-network.json GET /status/sessions

# Another container is outside of allowedNetworks, so it shows the answers that need a token.
outside() { # NAME PATH TOKEN
  compose exec -T radarr curl -sS -m 20 -o - -w '\n%{http_code} %{content_type}' -H 'Accept: application/json' -H "X-Plex-Token: $3" \
    "http://plex:32400$2" >"$WORK/outside.txt" || true
  fact plex "outside_$1" "$(jq -n --arg path "$2" --arg answer "$(cat "$WORK/outside.txt")" '{path: $path, answer: $answer}')"
}
outside no_token /status/sessions ""
outside wrong_token /status/sessions wrong
outside identity /identity ""
outside logs /diagnostics/logs ""
app_support="$WORK/plex/Library/Application Support/Plex Media Server"
fact plex files_in_app_support "$(cd "$app_support" && find . -maxdepth 1 -printf '%f\n' | sort | jq -R . | jq -s .)"
if [ -f "$app_support/.LocalAdminToken" ]; then
  fact plex local_admin_token_status "$(compose exec -T radarr curl -s -o /dev/null -w '%{http_code}' \
    -H "X-Plex-Token: $(cat "$app_support/.LocalAdminToken")" http://plex:32400/status/sessions)"
fi

# Which preferences can be written? Every one that GET shows, sent back with its own value.
fact plex prefs_summary "$(http plex GET /:/prefs | jq '.MediaContainer.Setting | {count: length, hidden: [.[] | select(.hidden) | .id],
  keys_of_one: (.[0] | keys), secret_looking: [.[] | select(.id | test("token|secret|password|key|cert"; "i")) | .id]}')"
put_pref() { curl -sS -o "$WORK/pref.body" -w '%{http_code}' -X PUT -G "$PLEX/:/prefs" --data-urlencode "$1=$2"; }
fact plex put_pref_answers "$(jq -n --arg normal "$(put_pref FriendlyName lab2)" --arg unknown "$(put_pref NoSuchPref 1)" \
  --arg machine "$(put_pref MachineIdentifier x)" --arg hidden "$(put_pref AcceptedEULA 1)" \
  --arg bad "$(put_pref TranscoderQuality notanumber)" '$ARGS.named')"
fact plex machine_identifier_after_put "$(http plex GET /identity | jq '.MediaContainer.machineIdentifier')"
# Every preference that GET shows, sent back with its own value: which ones does the server refuse?
fact plex prefs_refused_with_their_own_value "$(http plex GET /:/prefs | jq -c '.MediaContainer.Setting[] | [.id, (.value | tostring)]' |
  while read -r pair; do
    code=$(put_pref "$(jq -r '.[0]' <<<"$pair")" "$(jq -r '.[1]' <<<"$pair")")
    [ "$code" = 200 ] || jq -c --arg code "$code" '{(.[0]): $code}' <<<"$pair"
  done | jq -s 'add // {}')"
fact plex friendly_name_after_put "$(http plex GET /:/prefs | jq '.MediaContainer.Setting[] | select(.id == "FriendlyName") | .value')"
fact plex transcoder_quality_after_bad_put "$(http plex GET /:/prefs | jq '.MediaContainer.Setting[] | select(.id == "TranscoderQuality") | .value')"

# Play with a transcode, with plain HTTP calls.
client='X-Plex-Client-Identifier=lab-client&X-Plex-Product=Lab%20Player&X-Plex-Version=1.0&X-Plex-Platform=Chrome&X-Plex-Device=Linux&X-Plex-Device-Name=Lab%20Device'
session=lab-session-1
transcode="path=%2Flibrary%2Fmetadata%2F1&mediaIndex=0&partIndex=0&protocol=hls&fastSeek=1&directPlay=0&directStream=0&directStreamAudio=0&hasMDE=1&X-Plex-Session-Identifier=$session&videoQuality=60&videoResolution=640x360&maxVideoBitrate=700&location=lan&session=$session&$client"
timeline() { curl -sS -o /dev/null -w '%{http_code}' "$PLEX/:/timeline?ratingKey=1&key=%2Flibrary%2Fmetadata%2F1&state=$1&time=$2&duration=300000&X-Plex-Session-Identifier=$session&$client"; }
rec plex transcode-decision.json GET "/video/:/transcode/universal/decision?$transcode"
rec plex transcode-start.txt GET "/video/:/transcode/universal/start.m3u8?$transcode"
playlist=$(grep -v '^#' "$RAW/plex/transcode-start.txt" | grep m3u8 | head -1)
fact plex timeline_status "$(timeline playing 1000)"
got_segment() {
  local base="$PLEX/video/:/transcode/universal/${playlist%/*}" segment
  segment=$(curl -sS "$PLEX/video/:/transcode/universal/$playlist" | grep -v '^#' | head -1)
  [ -n "$segment" ] && curl -sSf -o /dev/null "$base/$segment"
}
wait_for 90 "transcoded segment" got_segment || true
timeline playing 5000 >/dev/null
rec plex sessions-transcode.json GET /status/sessions
AS=none rec plex sessions-transcode.xml GET /status/sessions
rec plex transcode-sessions.json GET /transcode/sessions
timeline playing 290000 >/dev/null
timeline stopped 299000 >/dev/null
rec plex transcode-stop.txt GET "/video/:/transcode/universal/stop?session=$session&$client"
rec plex sessions-after-stop.json GET /status/sessions
curl -sS -o /dev/null "$PLEX/:/scrobble?key=1&identifier=com.plexapp.plugins.library&$client"
has_history() { http plex GET /status/sessions/history/all | jq -e '.MediaContainer.size > 0'; }
wait_for 30 "Plex history" has_history || true
rec plex history.json GET "/status/sessions/history/all?sort=viewedAt:desc"

# The log bundle: names, one line, and the clock.
curl -sS -D "$WORK/answer-headers" -o "$WORK/plex-logs.zip" "$PLEX/diagnostics/logs"
# mediactl marks its call, to find it in the log. Does this version accept an unknown parameter, and does it log it?
fact plex marked_logs_status "$(curl -sS -o "$WORK/plex-marked.zip" -w '%{http_code}' "$PLEX/diagnostics/logs?mediactl=0123456789abcdef")"
fact plex marked_logs_lines "$(python3 -I -c 'import sys, zipfile
print(zipfile.ZipFile(sys.argv[1]).read("Plex Media Server.log").decode("utf-8", "replace").count("mediactl=0123456789abcdef"))' \
  "$WORK/plex-marked.zip" || echo null)"
fact plex log_bundle_headers "$(tr -d '\r' <"$WORK/answer-headers" | jq -R . | jq -s 'map(select(test("^(HTTP|Content)"; "i")))')"
python3 -I - "$WORK/plex-logs.zip" "$RAW/plex" <<'PY'
import json, re, sys, zipfile
bundle, out = sys.argv[1:]
archive = zipfile.ZipFile(bundle)
entries = [{"name": e.filename, "size": e.file_size} for e in archive.infolist()]
json.dump(entries, open(f"{out}/log-bundle-entries.json", "w"))
main = [e.filename for e in archive.infolist() if re.search(r"(^|/)Plex Media Server\.log$", e.filename)]
lines = archive.read(main[0]).decode("utf-8", "replace").splitlines()
wanted = [l for l in lines if re.search(r"Request: |/:/timeline|WARN|ERROR|transcode", l)]
open(f"{out}/log-lines.txt", "w").write("\n".join(lines[:5] + wanted[:40] + lines[-5:]) + "\n")
PY
fact plex log_time "$(jq -n --arg line "$(tail -1 "$RAW/plex/log-lines.txt" | cut -c1-60)" --arg utc "$(date -u +%FT%TZ)" \
  --arg zone "$LAB_TZ" '{newest_line: $line, utc_now: $utc, container_zone: $zone}')"
rec plex butler.json GET /butler
