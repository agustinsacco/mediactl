# shellcheck shell=bash disable=SC2154 # record.sh sources this file and sets its variables
# Radarr and Sonarr. $app is one of them.
if [ "$app" = radarr ]; then
  item=movie title=Big.Buck.Bunny.2008 id_query=movieId other=Tears.of.Steel.2012 refused=Sintel.2010
  root=/data/movies
else
  item=series title=Pioneer.One.S01E01 id_query=episodeId other=Pioneer.One.S01E03 refused=Pioneer.One.S01E02
  root=/data/shows
fi
v3=/api/v3
api() { http "$app" "$@"; }

# The ID that a release search needs, for the first item whose release names start with $1.
search_id() {
  if [ "$app" = radarr ]; then
    local name=${1//./ }
    api GET $v3/movie | jq -e --arg title "${name% *}" '.[] | select(.title | ascii_downcase == ($title | ascii_downcase)) | .id'
  else
    local series
    series=$(api GET $v3/series | jq '.[] | select(.tvdbId == 170551) | .id')
    api GET "$v3/episode?seriesId=$series" | jq -e --argjson n "${1: -1}" '.[] | select(.seasonNumber == 1 and .episodeNumber == $n) | .id'
  fi
}
release() { jq -c --arg title "$2" 'first(.[] | select(.title == $title and .indexer == "Lab")) | {guid, indexerId}' <<<"$1"; }
search() { api GET "$v3/release?$id_query=$1"; }

rec "$app" status.json GET $v3/system/status
rec "$app" ping.json GET /ping
AS=none rec "$app" ping-no-key.json GET /ping
rec "$app" health.json GET $v3/health
rec "$app" diskspace.json GET $v3/diskspace
AS=none rec "$app" no-key.json GET $v3/system/status
AS=none rec "$app" wrong-key.json GET $v3/system/status -H 'X-Api-Key: 00000000000000000000000000000000'
AS=none rec "$app" login-redirect.txt GET /
AS=none rec "$app" login-page.txt GET /login
rec "$app" unknown-path.json GET $v3/doesnotexist
for area in tag customformat releaseprofile delayprofile rootfolder downloadclient indexer \
  notification config/naming config/mediamanagement config/indexer config/downloadclient; do
  rec "$app" "${area/\//-}.json" GET "$v3/$area"
done
rec "$app" qualityprofile.keep2.json GET $v3/qualityprofile
rec "$app" qualitydefinition.keep3.json GET $v3/qualitydefinition
fact "$app" schema_privacy "$(for kind in indexer downloadclient notification; do api GET "$v3/$kind/schema"; done |
  jq -s 'flatten | [.[].fields[]] | {fields: length, with_privacy: (map(select(has("privacy"))) | length),
    values: (map(.privacy) | group_by(.) | map({(.[0] // "absent"): length}) | add),
    not_normal: (map(select((.privacy // "normal") != "normal") | "\(.name)=\(.privacy)") | unique)}')"

if [ "$app" = radarr ]; then
  rec radarr movie-list.keep2.json GET $v3/movie
  rec radarr movie-lookup.keep2.json GET "$v3/movie/lookup?term=big%20buck%20bunny"
  rec radarr movie-lookup-empty.json GET "$v3/movie/lookup?term=zzqxjkvbpwmf"
  rec radarr movie-lookup-tmdb.json GET "$v3/movie/lookup/tmdb?tmdbId=10378"
  existing=$(api GET $v3/movie/lookup/tmdb?tmdbId=10378)
  missing=$(api GET $v3/movie/lookup/tmdb?tmdbId=9761)
else
  rec sonarr series-list.json GET $v3/series
  rec sonarr series-lookup.keep2.json GET "$v3/series/lookup?term=pioneer%20one"
  rec sonarr series-lookup-empty.json GET "$v3/series/lookup?term=zzqxjkvbpwmf"
  rec sonarr series-lookup-tvdb.json GET "$v3/series/lookup?term=tvdb%3A170551"
  series=$(api GET $v3/series | jq '.[] | select(.tvdbId == 170551) | .id')
  rec sonarr episodes.keep3.json GET "$v3/episode?seriesId=$series"
  existing=$(api GET "$v3/series/lookup?term=tvdb%3A170551" | jq '.[0]')
  missing=$(api GET "$v3/series/lookup?term=tvdb%3A78874" | jq '.[0]')
fi
profile=$(api GET $v3/qualityprofile | jq '.[0].id')
add_body() { jq --argjson profile "$2" --arg root "$3" '. + {qualityProfileId: $profile, languageProfileId: 1, rootFolderPath: $root,
  monitored: false, addOptions: {searchForMovie: false, searchForMissingEpisodes: false}}' <<<"$1" >"$WORK/add.json"; }
add_body "$existing" "$profile" "$root"
rec "$app" add-existing.json POST "$v3/$item" "${json_type[@]}" --data-binary "@$WORK/add.json"
add_body "$missing" 9999 "$root"
rec "$app" add-bad-profile.json POST "$v3/$item" "${json_type[@]}" --data-binary "@$WORK/add.json"
add_body "$missing" "$profile" /data/not-a-root
rec "$app" add-bad-root.json POST "$v3/$item" "${json_type[@]}" --data-binary "@$WORK/add.json"
# The oldest versions accept a root folder that they do not know. Remove what they added.
if [ "$LAST_STATUS" = 201 ]; then
  rec "$app" "$item-delete.json" DELETE "$v3/$item/$(jq .id "$RAW/$app/add-bad-root.json")?deleteFiles=false"
fi

# Saving with a mask, and with a test that fails.
lab_indexer=$(api GET $v3/indexer | jq '.[] | select(.name == "Lab")')
lab_id=$(jq .id <<<"$lab_indexer")
printf '%s' "$lab_indexer" >"$WORK/put.json"
rec "$app" indexer-put-masked.json PUT "$v3/indexer/$lab_id" "${json_type[@]}" --data-binary "@$WORK/put.json"
rec "$app" indexer-testall-after-masked-put.json POST $v3/indexer/testall
jq '.priority = 24' <<<"$lab_indexer" >"$WORK/put.json"
rec "$app" indexer-put-masked-changed.json PUT "$v3/indexer/$lab_id" "${json_type[@]}" --data-binary "@$WORK/put.json"
rec "$app" indexer-testall-after-changed-put.json POST $v3/indexer/testall
fact "$app" indexer_key_after_masked_put_is_kept "$([ "$LAST_STATUS" = 200 ] && echo true || echo false)"
broken=$(jq 'del(.id) | .name = "Broken" | (.fields[] | select(.name == "apiKey")).value = "wrong"' <<<"$lab_indexer")
printf '%s' "$broken" >"$WORK/put.json"
rec "$app" indexer-create-test-fails.json POST $v3/indexer "${json_type[@]}" --data-binary "@$WORK/put.json"
rec "$app" indexer-create-test-fails-force.json POST "$v3/indexer?forceSave=true" "${json_type[@]}" --data-binary "@$WORK/put.json"
jq '.enableRss = false | .enableAutomaticSearch = false | .enableInteractiveSearch = false' <<<"$broken" >"$WORK/put.json"
rec "$app" indexer-create-disabled.json POST $v3/indexer "${json_type[@]}" --data-binary "@$WORK/put.json"
broken_id=$(api GET $v3/indexer | jq '.[] | select(.name == "Broken") | .id')
if [ -n "$broken_id" ]; then
  api GET "$v3/indexer/$broken_id" | jq '.enableInteractiveSearch = true' >"$WORK/put.json"
  rec "$app" indexer-enable-test-fails.json PUT "$v3/indexer/$broken_id" "${json_type[@]}" --data-binary "@$WORK/put.json"
  rec "$app" indexer-enable-test-fails-force.json PUT "$v3/indexer/$broken_id?forceSave=true" "${json_type[@]}" --data-binary "@$WORK/put.json"
  rec "$app" indexer-testall-one-fails.json POST $v3/indexer/testall
  rec "$app" indexer-delete.json DELETE "$v3/indexer/$broken_id"
fi
jq '.name = "Lab copy" | del(.id)' <<<"$lab_indexer" >"$WORK/put.json"
rec "$app" indexer-create-with-mask.json POST $v3/indexer "${json_type[@]}" --data-binary "@$WORK/put.json"
client=$(api GET $v3/downloadclient | jq '.[0]')
jq '(.fields[] | select(.name == "password")).value = "wrong"' <<<"$client" >"$WORK/put.json"
rec "$app" downloadclient-put-test-fails.json PUT "$v3/downloadclient/$(jq .id <<<"$client")" "${json_type[@]}" --data-binary "@$WORK/put.json"
api PUT "$v3/downloadclient/$(jq .id <<<"$client")" "$client" >/dev/null
rec "$app" downloadclient-testall-after-masked-put.json POST $v3/downloadclient/testall

# Search, then every kind of grab.
main_id=$(search_id "$title")
rec "$app" releases.keep8.json GET "$v3/release?$id_query=$main_id"
releases=$(search "$main_id")
grab() { # NAME RELEASE
  printf '%s' "$2" >"$WORK/grab.json"
  rec "$app" "$1" POST $v3/release "${json_type[@]}" --data-binary "@$WORK/grab.json"
}
find_release() { jq -r --arg t "$2" --arg end "$3" 'first(.[] | select(.title | startswith($t) and endswith($end)) | .title)' <<<"$1"; }
grab grab-ok.json "$(release "$releases" "$(find_release "$releases" "$title" -LAB)")"
grab grab-slow.json "$(release "$releases" "$(find_release "$releases" "$title" -SLOW)")"
grab grab-not-in-cache.json '{"guid": "http://indexer/details/none", "indexerId": 1}'
refused_id=$(search_id "$refused")
releases=$(search "$refused_id")
grab grab-client-refuses.json "$(release "$releases" "$(find_release "$releases" "$refused" -REFUSED)")"
grab grab-link-is-html.json "$(release "$releases" "$(find_release "$releases" "$refused" -HTML)")"
other_id=$(search_id "$other")
releases=$(search "$other_id")
grab grab-short.json "$(release "$releases" "$(find_release "$releases" "$other" -SHORT)")"
grab grab-stalled.json "$(release "$releases" "$(find_release "$releases" "$other" -STALLED)")"

short_is_stuck() { api POST $v3/command '{"name": "RefreshMonitoredDownloads"}' >/dev/null; api GET "$v3/queue?pageSize=100" | jq -e 'any(.records[]; (.title | contains("-SHORT")) and .trackedDownloadStatus == "warning")'; }
queue_id() { api GET "$v3/queue?pageSize=100" | jq -e --arg t "$1" 'first(.records[] | select(.title | contains($t)) | .id)'; }
imported() { api POST $v3/command '{"name": "RefreshMonitoredDownloads"}' >/dev/null; api GET "$v3/history?pageSize=100" | jq -e '[.records[] | select(.eventType == "downloadFolderImported")] | length > 0'; }
wait_for 180 "$app import" imported
wait_for 120 "$app short file is stuck" short_is_stuck
rec "$app" queue.json GET "$v3/queue?page=1&pageSize=100&includeUnknownMovieItems=true&includeUnknownSeriesItems=true"
# The call of `mediactl queue`. Sonarr adds the episode to each item.
rec "$app" queue-with-episode.json GET "$v3/queue?page=1&pageSize=200&includeUnknownMovieItems=true&includeUnknownSeriesItems=true&includeEpisode=true"
rec "$app" queue-details.json GET $v3/queue/details
rec "$app" queue-status.json GET $v3/queue/status
fact "$app" queue_values "$(api GET "$v3/queue?pageSize=100" | jq '[.records[] | {title, status, trackedDownloadStatus, trackedDownloadState, errorMessage, statusMessages}]')"
rec "$app" queue-delete-blocklist.json DELETE "$v3/queue/$(queue_id -STALLED)?removeFromClient=true&blocklist=true&skipRedownload=true"
rec "$app" queue-delete-ignore.txt DELETE "$v3/queue/$(queue_id -SLOW)?removeFromClient=false&blocklist=false"
rec "$app" queue-delete-unknown.json DELETE "$v3/queue/999999?removeFromClient=true&blocklist=true"
rec "$app" blocklist.json GET "$v3/blocklist?pageSize=20"

# Rename and delete the imported file, so that history has these events too.
if [ "$app" = radarr ]; then files=moviefile parent=movieId parent_id=$main_id; else files=episodefile parent=seriesId parent_id=$series; fi
file_id=$(api GET "$v3/$files?$parent=$parent_id" | jq -e '.[0].id')
naming=$(api GET $v3/config/naming | jq '.renameMovies = true | .renameEpisodes = true
  | if has("standardMovieFormat") then .standardMovieFormat = "{Movie Title} ({Release Year}) renamed" else .standardEpisodeFormat = "{Series Title} S{season:00}E{episode:00} renamed" end')
api PUT "$v3/config/naming/$(jq .id <<<"$naming")" "$naming" >/dev/null
rec "$app" command-rename.json POST $v3/command "${json_type[@]}" --data "{\"name\": \"RenameFiles\", \"$parent\": $parent_id, \"files\": [$file_id]}"
has_event() { api GET "$v3/history?pageSize=100" | jq -e --arg type "$1" 'any(.records[]; .eventType | endswith($type))'; }
wait_for 60 "$app rename" has_event Renamed || true
rec "$app" file-delete.json DELETE "$v3/$files/$file_id"
for type in Deleted Ignored Failed; do wait_for 60 "$app history $type" has_event "$type" || true; done

rec "$app" history.json GET "$v3/history?page=1&pageSize=50&sortKey=date&sortDirection=descending"
for type in 1 3 4 grabbed; do
  rec "$app" "history-type-$type.keep2.json" GET "$v3/history?pageSize=50&eventType=$type"
done
fact "$app" history_event_numbers "$(for n in 0 1 2 3 4 5 6 7 8 9; do
  api GET "$v3/history?pageSize=50&eventType=$n" 2>/dev/null | jq -c --arg n "$n" '{($n): ([.records[]?.eventType] | unique)}' || echo "{\"$n\": \"error\"}"
done | jq -s add)"
rec "$app" history-since.keep2.json GET "$v3/history/since?date=2020-01-01T00%3A00%3A00Z"

rec "$app" command-search.json POST $v3/command "${json_type[@]}" --data "$([ "$app" = radarr ] && echo "{\"name\": \"MoviesSearch\", \"movieIds\": [$other_id]}" || echo "{\"name\": \"EpisodeSearch\", \"episodeIds\": [$other_id]}")"
rec "$app" command-unknown.json POST $v3/command "${json_type[@]}" --data '{"name": "NoSuchCommand"}'

# After the queue tests, because Transmission 3.00 does not go on with a download after a restart.
compose stop transmission >/dev/null 2>&1
grab grab-client-down.json "$(release "$releases" "$(find_release "$releases" "$other" -SHORT)")"
compose up -d --wait transmission >/dev/null 2>&1

# Logs: the table and the file, against the clock.
rec "$app" log.keep5.json GET "$v3/log?page=1&pageSize=20&sortKey=time&sortDirection=descending"
rec "$app" log-file-list.json GET $v3/log/file
newest_file=$(api GET $v3/log/file | jq -r 'sort_by(.lastWriteTime) | last.filename')
api GET "$v3/log/file/$newest_file" >"$WORK/arr.log"
# The last five entries, whole: a stack trace can be longer than any fixed number of lines.
awk '/^[0-9]{4}-/ {starts[++count] = NR} {lines[NR] = $0}
  END {for (line = starts[count > 5 ? count - 4 : 1]; line <= NR; line++) print lines[line]}' "$WORK/arr.log" >"$RAW/$app/log-file-tail.txt"
fact "$app" log_times "$(jq -n --arg file "$(grep -E '^[0-9]{4}-' "$WORK/arr.log" | tail -1 | cut -d'|' -f1)" \
  --arg table "$(api GET "$v3/log?page=1&pageSize=1&sortKey=time&sortDirection=descending" | jq -r '.records[0].time')" \
  --arg utc "$(date -u +%FT%TZ)" --arg zone "$LAB_TZ" '{newest_line_in_file: $file, newest_in_api_log: $table, utc_now: $utc, container_zone: $zone}')"
