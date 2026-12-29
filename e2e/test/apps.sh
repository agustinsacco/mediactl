# shellcheck shell=bash
# shellcheck disable=SC2154,SC2034 # test.sh sources this file after lib.sh
# shellcheck disable=SC2016 # jq filters
# shellcheck disable=SC2317 # functions for until_true
# Setup, downloads, Plex, logs and failures: everything but the encodes and the settings files.
v3=/api/v3
profile='HD - 720p/1080p'
arr() { http "$1" GET "$v3/$2"; }
movie_id() { arr radarr movie | jq -e --argjson tmdb "$1" '.[] | select(.tmdbId == $tmdb) | .id'; }
show_id() { arr sonarr series | jq -e '.[] | select(.tvdbId == 170551) | .id'; }
queue_item() { arr "$1" 'queue?pageSize=100' | jq -e --arg end "$2" 'first(.records[] | select(.title | contains($end)) | .id)'; }
refresh_queue() { http "$1" POST $v3/command '{"name": "RefreshMonitoredDownloads"}' >/dev/null; }
in_queue() { refresh_queue "$1"; queue_item "$1" "$2"; }
is_stuck() { refresh_queue "$1"; arr "$1" 'queue?pageSize=100' | jq -e --arg end "$2" 'any(.records[]; (.title | contains($end)) and .trackedDownloadStatus == "warning")'; }
rpc() {
  local session
  session=$(curl -sS -D - -o /dev/null -H "@$WORK/headers/transmission" "$TRANSMISSION" | tr -d '\r' | sed -n 's/^X-Transmission-Session-Id: //Ip')
  curl -sS -H "@$WORK/headers/transmission" -H "X-Transmission-Session-Id: $session" "${json_type[@]}" --data "$1" "$TRANSMISSION"
}
torrents() { rpc '{"method": "torrent-get", "arguments": {"fields": ["name", "hashString", "percentDone", "totalSize", "status"]}}'; }

discovery() {
  look 0 discover
  check "discover finds the seven apps, and not the Tdarr node" '[.items[].type] | sort == ["flaresolverr", "jackett", "plex", "radarr", "sonarr", "tdarr", "transmission"]'
  check "every app answers" 'all(.items[]; .reachable)'
  check "each app is known by its container" 'all(.items[]; .logs == {docker: "mediactl-lab-\(.type)-1"})'
  check "Transmission wants its login" '.items[] | select(.type == "transmission") | all(.needs[]; .required)'
  check "Plex tells its version" '.items[] | select(.type == "plex") | .version as $version | $image | contains($version)' --arg image "$PLEX_IMAGE"
  for name in radarr sonarr jackett; do
    # shellcheck disable=SC2016 # a jq filter
    check "discover finds the key file of $name" '.items[] | select(.type == $name) | .local_keys | any(.field == "api_key" and .readable and (.path | startswith($work)))' \
      --arg name "$name" --arg work "$WORK/$name"
  done
  look 0 discover --host 127.0.0.1
  check "a host that is this machine adds nothing" '.total == 7'
}

first_setup() {
  refuse not_configured status
  run 0 init --yes --dry-run
  check "a dry run writes nothing" '.would_change and (.changed | not)'
  [ ! -e "$CONFIG" ] || fail "init --dry-run wrote a config"
  run 0 init --yes
  check "init names the secrets that are missing" '[.missing[].name] | contains(["radarr.api_key", "sonarr.api_key", "jackett.api_key", "plex.token", "transmission.password"])'
  check "it is not ready without them" '.ready | not'
  secrets_json >"$TEST/secrets.json"
  STDIN=$TEST/secrets.json run 0 init --yes --secrets-stdin
  check "with the secrets every service works" '.changed and .ready and .missing == [] and (.services | length == 7)'
  same "the files are private" "600 600 700" "$(stat -c %a "$CONFIG" "$(dirname "$CONFIG")/secrets.json" "$(dirname "$CONFIG")" | tr '\n' ' ' | sed 's/ $//')"
  # Only the two apps without a log over HTTP need Docker for it.
  same "init sets the log sources" 'mediactl-lab-flaresolverr-1 mediactl-lab-transmission-1' \
    "$(grep -oE 'mediactl-lab-[a-z]+-1' "$CONFIG" | sort | tr '\n' ' ' | sed 's/ $//')"
  local before
  before=$(cat "$CONFIG" "$(dirname "$CONFIG")/secrets.json" | sha256sum)
  STDIN=$TEST/secrets.json run 0 init --yes --secrets-stdin
  check "a second init changes nothing" '(.changed | not) and .ready'
  look 0 init --yes
  check "also without the secrets" '(.changed | not) and .ready and .missing == []'
  same "the files are the same" "$before" "$(cat "$CONFIG" "$(dirname "$CONFIG")/secrets.json" | sha256sum)"
  refuse conflict init --add radarr=http://127.0.0.1:7879
}

keys_of_the_apps() {
  WITH_ENV=(XDG_CONFIG_HOME="$TEST/other")
  run 0 init --yes --local-keys
  # shellcheck disable=SC2016 # a jq filter
  check "init reads the keys from the files of the apps" '[.checks[] | select(.ok) | .service] | contains(["jackett", "radarr", "sonarr"])'
  run 0 secret list
  check "secret list names the file" '[.items[] | select(.service == "radarr" and .field == "api_key")] | .[0].place | contains("config.xml")'
}

doctor_and_status() {
  look 0 doctor
  check "doctor is content" '.ok and all(.items[]; .ok and .problem == null and .warnings == [])'
  local app_version
  app_version=$(arr radarr system/status | jq -r .version)
  check "doctor has the version of Radarr" '.items[] | select(.service == "radarr") | .version == $version' --arg version "$app_version"
  look 0 status
  check "every app is up" '.ok and .total == 7 and all(.items[]; .up)'
  # The Jackett of the lab has an admin password, and status sends none.
  check "status has the version of each app, or says why not" 'all(.items[]; .version != null or .version_note != null or .type == "tdarr") and (.items[] | select(.type == "jackett") | .version_note | contains("doctor"))'
  check "status has the free space of the app" '.items[] | select(.service == "radarr") | .facts.free_bytes > 0'
}

secrets() {
  look 0 secret list
  check "every required secret has a source" 'all(.items[]; (.required | not) or .source != null)'
  printf 'wrong-key-of-nobody' >"$TEST/wrong"
  STDIN=$TEST/wrong run 0 secret set radarr.api_key
  check "secret set stores it" '.changed'
  look 20 doctor --service radarr
  check "doctor calls it a wrong credential" '.items[0].problem.kind == "auth"'
  run 0 secret rm radarr.api_key
  check "secret rm removes it" '.changed'
  run 0 secret rm radarr.api_key
  check "a second secret rm changes nothing" '.changed | not'
  refuse not_configured movie list
  printf '%s\n' "$RADARR_KEY" >"$TEST/right"
  STDIN=$TEST/right run 0 secret set radarr.api_key
  run 0 doctor --service radarr
  : >"$TEST/empty"
  STDIN=$TEST/empty refuse input_required secret set radarr.api_key
}

# What this lab says about itself although nothing went wrong. Everything else is a fault, of the lab or of mediactl.
known_messages='No indexers available with RSS sync enabled|New update is available|does not appear to exist inside the container'
known_messages+='|No XML encryptor configured|Your version of Jackett .* is very old'
known_messages+="|Couldn't read '/config/queue.json'|401 GET /api/v2/get-nodes"
known_messages+='|Error getting latest commit' # GitHub limits the calls of one address

# The calls of mediactl in the log of Plex, each with its local time.
marked_calls() {
  curl -sS -o "$TEST/bundle.zip" "$PLEX/diagnostics/logs"
  python3 -I -c 'import re, sys, zipfile
log = zipfile.ZipFile(sys.argv[1]).read("Plex Media Server.log").decode("utf-8", "replace")
for call in re.findall(r"^\w+ \d+, \d+ ([\d:.]+) .* Request: .*mediactl=([0-9a-f]{16})", log, re.M): print(*call)' "$TEST/bundle.zip"
}

# Plex can pack its log before the line about the call is in it, most often when it is busy. So this asks many times,
# soon after the start, while mediactl reads the health of Plex at the same moment.
every_log_has_times() {
  local try filter='[.sections[] | select(.section == "log" and .time_zone_source == null)] == []'
  for try in {1..10}; do
    marked_calls >"$TEST/calls-before.txt"
    invoke errors --since 24h --limit 1000
    check "every log has times, try $try" "$filter"
    jq -e "$filter" "$OUT" >/dev/null && continue
    sleep 1
    log "the calls of this run that are in the log of Plex now: $(marked_calls | grep -vxFf "$TEST/calls-before.txt" | paste -sd ';')"
  done
}

healthy_errors() {
  cat >>"$CONFIG" <<'TOML'

[checks.good]
command = ["true"]
TOML
  every_log_has_times
  [ "$CODE" = 0 ] || [ "$CODE" = 20 ] || fail "errors ended with $CODE" "$(last_output)"
  check "errors reads every section" 'all(.sections[]; .problem == null)'
  # Plex writes it after each answer of its log, and the calls above asked for many.
  check "the calls for the log of Plex are no error" 'all(.items[]; .message | contains("logs.zip") | not)'
  # A Plex that starts without an account writes other warnings on each run, so they are only shown.
  log "Plex says: $(jq -r '.items[] | select(.service == "plex" and .kind == "log") | .message[0:150]' "$OUT")"
  same "a healthy stack has no unknown error" "" \
    "$(jq -r --arg known "$known_messages" '.items[] | select((.service == "plex" and .kind == "log") or (.message | test($known)) | not) | "\(.service) \(.kind) \(.last_at): \(.message)"' "$OUT")"
}

movies() {
  local id root=/data/movies
  look 0 movie find 'big buck bunny'
  check "movie find finds it, and knows that it is not in the library" 'any(.items[]; .tmdb_id == 10378 and (.in_library | not))'
  refuse input_required movie add 10378
  [[ $(error message) == *"$profile"* ]] || fail "the message does not list the profiles" "$(last_output)"
  [[ $(error hint) != *"$profile"* ]] || fail "the hint holds a name of the app" "$(last_output)"
  refuse usage movie add 10378 --profile 'No such profile'
  refuse usage movie add 10378 --profile "$profile" --root /data/not-a-root
  refuse not_found movie add 999999999 --profile "$profile"
  arr radarr movie | app "nothing was added by the refused calls" 'length == 0'
  run 0 movie add 10378 --profile "$profile" --no-search
  check "movie add adds it" '.changed and (.search_started | not) and .root != ""'
  arr radarr movie | app "Radarr has the movie" 'length == 1 and .[0].tmdbId == 10378 and .[0].monitored and (.[0].path | startswith($root))' --arg root "$root"
  id=$(movie_id 10378)
  run 0 movie add 10378 --profile "$profile" --no-search
  check "adding it again changes nothing" '(.changed | not) and .id == $id' --argjson id "$id"
  arr radarr movie | app "it is there once" 'length == 1'
  run 0 movie find 'big buck bunny'
  check "movie find knows it now" 'any(.items[]; .tmdb_id == 10378 and .in_library and .id == $id)' --argjson id "$id"
  look 0 movie list bunny
  check "movie list has it" '.total == 1 and .items[0].profile == $profile and (.items[0].has_file | not)' --arg profile "$profile"
  for tmdb in 45745 133701; do run 0 movie add "$tmdb" --profile "$profile" --no-search; done
  run 0 movie list
  check "three movies" '.total == 3'
}

# The indexers have nothing for these two, so the searches download nothing. Then they go again, through `api`.
added_with_a_search() {
  local id
  run 0 movie add 9761 --profile "$profile" --root /data/movies
  check "movie add starts a search" '.changed and .search_started'
  id=$(movie_id 9761)
  searched_for() { arr "$1" command | jq -e --arg name "$2" --argjson id "$id" 'any(.[]; .name == $name and ((.body.movieIds? // []) + [.body.seriesId?] | index($id) != null))'; }
  until_true 60 "Radarr searches for the new movie" searched_for radarr MoviesSearch
  run 0 api radarr "movie/$id" -X DELETE
  arr radarr movie | app "api -X DELETE removed the movie" 'all(.[]; .tmdbId != 9761)'

  run 0 show add 78874 --profile "$profile" --root /data/shows --anime
  check "show add starts a search" '.changed and .search_started'
  arr sonarr series | app "Sonarr has the show as anime, monitored" '.[] | select(.tvdbId == 78874) | .monitored and .seriesType == "anime"'
  id=$(arr sonarr series | jq '.[] | select(.tvdbId == 78874) | .id')
  searches_missing() { arr sonarr command | jq -e --argjson id "$id" 'any(.[]; (.name | test("Search$")) and .body.seriesId? == $id)'; }
  until_true 60 "Sonarr searches for the new show" searches_missing
  run 0 api sonarr "series/$id" -X DELETE
  arr sonarr series | app "api -X DELETE removed the show" 'length == 1'
}

shows() {
  local id
  look 0 show find 'pioneer one'
  check "show find finds it" 'any(.items[]; .tvdb_id == 170551 and (.in_library | not))'
  refuse input_required show add 170551
  refuse usage show add 170551 --profile "$profile" --root /data/not-a-root
  arr sonarr series | app "nothing was added by the refused calls" 'length == 0'
  run 0 show add 170551 --profile "$profile" --monitor none --no-search
  check "show add adds it" '.changed'
  id=$(show_id)
  run 0 show add 170551 --profile "$profile" --no-search
  check "adding it again changes nothing" '(.changed | not) and .id == $id' --argjson id "$id"
  arr sonarr series | app "it is there once" 'length == 1'
  look 0 show list pioneer
  check "show list has it" '.total == 1 and .items[0].tvdb_id == 170551'
  episodes_known() { arr sonarr "episode?seriesId=$id" | jq -e 'map(select(.seasonNumber == 1)) | length > 0'; }
  until_true 60 "Sonarr knows the episodes" episodes_known
  arr sonarr "episode?seriesId=$id" | app "no episode is monitored" 'all(.[]; .monitored | not)'
  run 0 show monitor "$id" 1
  check "show monitor changes the season" '.changed and .season == 1 and .episodes > 0'
  arr sonarr "episode?seriesId=$id" | app "every episode of season 1 is monitored" 'map(select(.seasonNumber == 1)) | all(.[]; .monitored)'
  arr sonarr "series/$id" | app "the season is monitored" '.seasons[] | select(.seasonNumber == 1) | .monitored'
  run 0 show monitor "$id" 1
  check "a second show monitor changes nothing" '.changed | not'
  refuse not_found show monitor "$id" 77
}

ref_of() { jq -er --arg end "$1" 'first(.items[] | select((.title | endswith($end)) and .indexer == "Lab") | .ref)' "$OUT"; }

movie_download() {
  local id ref html record sintel
  id=$(movie_id 10378)
  look 0 movie releases "$id"
  check "accepted releases come first" '[.items[].accepted] | . == (sort | reverse)'
  check "a rejected one says why" 'all(.items[]; .accepted or .rejection != null)'
  check "no link in the result" 'tostring | contains("/torrents/") | not'
  ref=$(ref_of -LAB)
  refuse usage movie grab '../../etc/x'
  refuse not_found movie grab 0123456789ab
  # Half an hour later. The app itself is tested in expiry.sh.
  record=$CACHE/releases/$ref.json
  cp -p "$record" "$TEST/record.json"
  jq '.expires_at = "2020-01-01T00:00:00Z"' "$TEST/record.json" >"$record"
  refuse not_found movie grab "$ref"
  cp -p "$TEST/record.json" "$record"
  arr radarr 'queue?pageSize=100' | app "nothing was grabbed by the refused calls" '.totalRecords == 0'
  run 0 movie grab "$ref"
  check "movie grab downloads that release" '.changed and .ref == $ref and (.title | endswith("-LAB"))' --arg ref "$ref"
  has_file() { refresh_queue radarr; arr radarr "movie/$id" | jq -e .hasFile; }
  until_true 180 "Radarr imports the movie" has_file
  run 0 movie list bunny
  check "movie list shows the file" '.items[0].has_file and .items[0].size_bytes > 0'
  look 0 history --service radarr --type imported
  check "history has the import" '.total == 1 and .items[0].media_id == $id' --argjson id "$id"
  run 0 history --type grabbed
  check "history has the grab" 'any(.items[]; .service == "radarr" and (.title | contains("-LAB")))'
  run 0 movie search "$id"
  arr radarr "command/$(jq .command_id "$OUT")" | app "Radarr searches for the movie" '.name == "MoviesSearch" and .body.movieIds == [$id]' --argjson id "$id"

  sintel=$(movie_id 45745)
  run 0 movie releases "$sintel"
  ref=$(ref_of -REFUSED)
  html=$(ref_of -HTML)
  refuse rejected movie grab "$ref"
  [[ $(error message) =~ (corrupt|unrecognized) ]] || fail "the words of Transmission are not in the message" "$(last_output)"
  refuse rejected movie grab "$html"
}

show_download() {
  local id episode ref
  id=$(show_id)
  look 0 show releases "$id" 1 1
  ref=$(ref_of -LAB)
  refuse not_found show grab 0123456789ab
  run 0 show grab "$ref"
  check "show grab downloads that release" '.changed and .ref == $ref' --arg ref "$ref"
  episode=$(arr sonarr "episode?seriesId=$id" | jq '.[] | select(.seasonNumber == 1 and .episodeNumber == 1) | .id')
  has_file() { refresh_queue sonarr; arr sonarr "episode/$episode" | jq -e .hasFile; }
  until_true 180 "Sonarr imports the episode" has_file
  run 0 show list
  check "show list counts the file" '.items[0].episodes_with_file == 1'
  run 0 history --service sonarr --type imported
  check "history has the import" '.total == 1 and .items[0].episode_id == $episode' --argjson episode "$episode"
  run 0 show search "$id" 1 2
  arr sonarr "command/$(jq .command_id "$OUT")" | app "Sonarr searches for the episode" '.name == "EpisodeSearch"'
  run 0 show search "$id" 1
  arr sonarr "command/$(jq .command_id "$OUT")" | app "Sonarr searches for the season" '.name == "SeasonSearch" and .body.seasonNumber == 1'
}

# Runs the command of the app for its first title: `file_command radarr replace` is `movie replace <id>`.
file_command() { # APP COMMAND
  if [ "$1" = radarr ]; then echo "movie $2 $(movie_id 10378)"; else echo "show $2 $(show_id) 1 1"; fi
}
first_episode() { arr sonarr "episode?seriesId=$(show_id)" | jq -e '.[] | select(.seasonNumber == 1 and .episodeNumber == 1)'; }
# The file of the first title, as the app describes it. Fails without one.
file_now() {
  if [ "$1" = radarr ]; then arr radarr "movie/$(movie_id 10378)" | jq -e '.movieFile // empty'
  else arr sonarr "episodefile/$(first_episode | jq '.episodeFileId')"; fi
}
has_other_file() { refresh_queue "$1"; file_now "$1" | jq -e --argjson old "$2" '.id != $old'; }
on_disk() { echo "$WORK$1"; } # the apps see $WORK/data as /data

file_facts() {
  local id file list
  for list in 'movie list bunny' "show files $(show_id) 1"; do
    # shellcheck disable=SC2086 # words of a command
    look 0 $list
    check "the file has its facts" '.total == 1 and (.items[0] | .quality == "WEBDL-1080p" and .languages == ["English"] and .resolution == "1920x1080" and (.video_codec | test("264")) and .cutoff_met == true and .file_id > 0)'
    # shellcheck disable=SC2086
    run 0 $list --quality webdl-1080P --larger-than 1MB
    check "the filters keep it" '.total == 1'
    # shellcheck disable=SC2086
    run 0 $list --without-language English
    check "it is in English" '.total == 0'
    # shellcheck disable=SC2086
    run 0 $list --larger-than 1TB
    check "it is not that large" '.total == 0'
    # shellcheck disable=SC2086
    refuse usage $list --quality 'No such quality'
    # shellcheck disable=SC2086
    refuse usage $list --without-language Klingon
  done
  run 0 movie list --quality CAM
  check "no movie is a camera copy, and one without a file is not in the list" '.total == 0'
  run 0 movie list bunny
  id=$(jq '.items[0].file_id' "$OUT")
  file=$(file_now radarr)
  same "movie list names the file of Radarr" "$(jq .id <<<"$file")" "$id"
  run 0 show files "$(show_id)" 1
  file=$(file_now sonarr)
  check "show files has the file of Sonarr, with its episode" '.items[0] | .file_id == $file.id and .path == $file.path and .size_bytes == $file.size and .episodes == [1]' --argjson file "$file"
}

several_movies() {
  local id sintel many before
  id=$(movie_id 10378) sintel=$(movie_id 45745)
  mapfile -t many < <(seq 1 21)
  refuse usage movie search "${many[@]}"
  movie_searches() { arr radarr command | jq '[.[] | select(.name == "MoviesSearch") | .id]'; }
  before=$(movie_searches)
  refuse not_found movie search "$sintel" 999998 999999
  same "one unknown ID starts nothing" "$before" "$(movie_searches)"
  run 0 movie search "$id" "$sintel"
  check "one search, and a result for each movie" '.changed and .id == null and ([.movies[].id] == [$id, $other])' --argjson id "$id" --argjson other "$sintel"
  arr radarr "command/$(jq .command_id "$OUT")" | app "Radarr has one command for both" '.body.movieIds == [$id, $other]' --argjson id "$id" --argjson other "$sintel"
  sintel_has_file() { refresh_queue radarr; arr radarr "movie/$sintel" | jq -e .hasFile; }
  until_true 180 "the search downloads the second movie" sintel_has_file
}

# Does a grab replace the file that is there? The skill says when `releases` and `grab` are enough.
grab_over_a_file() {
  local name old item
  for name in radarr sonarr; do
    old=$(file_now $name)
    # shellcheck disable=SC2046 # words of a command
    run 0 $(file_command $name releases)
    local lower same
    lower=$(ref_of -LOWER) same=$(ref_of -SAME)
    run 0 "$([ $name = radarr ] && echo movie || echo show)" grab "$lower"
    is_refused() { refresh_queue "$name"; arr "$name" 'queue?pageSize=100' | jq -e 'any(.records[]; (.title | contains("-LOWER")) and any(.statusMessages[].messages[]; test("Not an upgrade")))'; }
    until_true 180 "$name refuses to import a lower quality" is_refused
    same "$name keeps its file" "$(jq .id <<<"$old")" "$(file_now $name | jq .id)"
    item=$(queue_item $name -LOWER)
    http $name DELETE "$v3/queue/$item?removeFromClient=true&blocklist=false" >/dev/null
    run 0 "$([ $name = radarr ] && echo movie || echo show)" grab "$same"
    until_true 180 "$name imports the same quality over the file" has_other_file "$name" "$(jq .id <<<"$old")"
    [ ! -e "$(on_disk "$(jq -r .path <<<"$old")")" ] || fail "$name left the old file on the disk"
  done
}

media_settings() { # APP FILTER
  local settings
  settings=$(arr "$1" config/mediamanagement | jq "$2")
  http "$1" PUT "$v3/config/mediamanagement/$(jq .id <<<"$settings")" "$settings" >/dev/null
}
grabs() { arr "$1" 'history?pageSize=200' | jq '[.records[] | select(.eventType == "grabbed")] | length'; }

replace_a_file() {
  local name file id path subtitle grabbed word replace
  mkdir -p "$WORK/data/bin"
  for name in radarr sonarr; do
    replace=$(file_command $name replace)
    file=$(file_now $name)
    id=$(jq .id <<<"$file") path=$(jq -r .path <<<"$file")
    # shellcheck disable=SC2086 # words of a command
    refuse input_required $replace
    # shellcheck disable=SC2086
    look 11 $replace
    check "it shows the file, and that it goes for good" '(.release | contains("-LAB")) and .file_id == $file.id and .path == $file.path and .size_bytes == $file.size and .quality == "WEBDL-1080p" and .recycle_bin == null and .unmonitors == false and (.changed | not) and (.deleted | not)' --argjson file "$file"

    subtitle=${path%.mkv}.en.srt
    printf '1\n00:00:01,000 --> 00:00:02,000\nLab\n' >"$(on_disk "$subtitle")"
    if [ $name = radarr ]; then
      media_settings radarr '.recycleBin = "/data/bin" | .autoUnmonitorPreviouslyDownloadedMovies = true'
      http radarr POST $v3/command "{\"name\": \"RescanMovie\", \"movieId\": $(movie_id 10378)}" >/dev/null
      has_subtitle() { arr radarr "extrafile?movieId=$(movie_id 10378)" | jq -e 'length > 0'; }
      until_true 60 "Radarr knows the subtitle" has_subtitle
    else
      media_settings sonarr '.recycleBin = "/data/bin" | .autoUnmonitorPreviouslyDownloadedEpisodes = true'
      local scan
      scan=$(http sonarr POST $v3/command "{\"name\": \"RescanSeries\", \"seriesId\": $(show_id)}" | jq .id)
      is_scanned() { arr sonarr "command/$scan" | jq -e '.status == "completed"'; }
      until_true 60 "Sonarr looked for the subtitle" is_scanned
    fi
    # shellcheck disable=SC2086
    look 11 $replace
    check "it says what the settings of the app do" '.recycle_bin == "/data/bin" and .unmonitors == true'
    [ $name = sonarr ] || check "it names the subtitle" '.extra_files == [$name]' --arg name "$(basename "$subtitle")"
    # shellcheck disable=SC2086
    refuse conflict $replace --yes $((id + 1000))
    same "another ID deletes nothing" "$id" "$(file_now $name | jq .id)"
    [ -s "$(on_disk "$path")" ] || fail "the file is not on the disk any more"

    grabbed=$(grabs $name)
    # shellcheck disable=SC2086
    run 0 $replace --yes "$id"
    check "replace deletes and searches" '.changed and .deleted and .blocklisted and .search_started and .problem == null'
    arr "$name" 'blocklist?pageSize=20' | app "$name has the release on its blocklist" 'any(.records[]; .sourceTitle | contains("-LAB"))'
    word=$([ $name = radarr ] && echo MoviesSearch || echo EpisodeSearch)
    arr $name "command/$(jq .command_id "$OUT")" | app "$name searches" '.name == $name' --arg name "$word"
    [ ! -e "$(on_disk "$path")" ] || fail "$name left the file on the disk"
    [ -n "$(find "$WORK/data/bin" -name "$(basename "$path")")" ] || fail "the file is not in the recycle bin of $name"
    subtitle_is_gone() { [ ! -e "$(on_disk "$subtitle")" ]; }
    until_true 30 "$name takes the subtitle with it" subtitle_is_gone
    if [ $name = radarr ]; then arr radarr "movie/$(movie_id 10378)"; else first_episode; fi |
      app "$name stops monitoring it" '.monitored | not'
    # The search counts as asked for by a person, so it does not skip what is not monitored.
    has_new_grab() { [ "$(grabs "$name")" -gt "$grabbed" ]; }
    until_true 90 "the search of $name finds a release, although it is not monitored" has_new_grab
    arr "$name" 'history?pageSize=200&sortKey=date&sortDirection=descending' |
      app "$name takes another release" 'first(.records[] | select(.eventType == "grabbed")) | .sourceTitle | contains("-NEXT")'
    until_true 120 "$name has a file again" has_other_file "$name" "$id"
    arr "$name" "release?$([ $name = radarr ] && echo "movieId=$(movie_id 10378)" || echo "episodeId=$(first_episode | jq .id)")" |
      app "$name refuses the old release from its indexer" 'any(.[]; .indexer == "Lab" and (.title | endswith("-LAB")) and any(.rejections[]; test("(?i)blocklist")))'
    media_settings $name '.recycleBin = "" | if has("autoUnmonitorPreviouslyDownloadedMovies") then .autoUnmonitorPreviouslyDownloadedMovies = false else .autoUnmonitorPreviouslyDownloadedEpisodes = false end'
  done
  # Nothing to delete.
  refuse not_found movie replace "$(movie_id 133701)"
  refuse not_found show replace "$(show_id)" 1 5
}

# Grabs the release of the third title that ends with $2, if it is not there yet.
grab_other() { # APP END
  queue_item "$1" "$2" >/dev/null && return 0
  if [ "$1" = radarr ]; then run 0 movie releases "$(movie_id 133701)"; else run 0 show releases "$(show_id)" 1 3; fi
  run 0 "$([ "$1" = radarr ] && echo movie || echo show)" grab "$(ref_of "$2")"
  until_true 60 "$1 has $2 in its queue" in_queue "$1" "$2"
}

# Transmission checks the file of a new torrent first, and `queue` says so.
is_checked() { torrents | jq -e 'all(.arguments.torrents[]; .status != 1 and .status != 2)'; }

stuck_downloads() {
  local name id title hash
  for name in radarr sonarr; do
    grab_other $name -SHORT
    until_true 150 "$name calls the short file stuck" is_stuck $name -SHORT
    grab_other $name -STALLED
  done
  until_true 60 "Transmission has checked its files" is_checked
  look 0 queue
  check "both apps and Transmission are read" '[.services[] | .service] == ["radarr", "sonarr", "transmission"] and all(.services[]; .problem == null)'
  check "the short file is a blocked import" '[.items[] | select(.title | contains("-SHORT")) | .activity] | unique == ["import_blocked"]'
  check "a torrent without a source is not stalled before its time" '[.items[] | select(.title | contains("-STALLED")) | .activity] | unique == ["downloading"]'
  check "and its reason says that nothing comes" 'all(.items[] | select(.title | contains("-STALLED")); .activity_reason | test("^no data for .*, and no peers$"))'
  check "the summary counts every item" '([.summary[]] | add) == .total'
  check "a stuck item comes first, with the reason" '.items[0].health == "warning" and any(.items[0].messages[]; test("(?i)sample"))'
  cp -p "$CONFIG" "$TEST/before-stalled.toml"
  sed -i '/^\[services\.transmission\]/a stalled_after_seconds = 1' "$CONFIG"
  sleep 2
  look 0 queue
  check "it is stalled after its time" '[.items[] | select(.title | contains("-STALLED")) | .activity] == ["stalled", "stalled"] and .summary.stalled == 2'
  look 0 torrents
  check "torrents says it too" '[.items[] | select(.name | contains("-STALLED")) | .stalled | test("^no data for")] == [true, true]'
  look 20 errors --service transmission
  check "and errors has each of them" '[.items[] | select(.kind == "torrent" and (.message | test("^stalled, .*-STALLED")))] | length == 2'
  cp -p "$TEST/before-stalled.toml" "$CONFIG"
  for name in radarr sonarr; do
    run 0 queue --service $name
    check "queue has every item of $name" '.total == $total' --argjson total "$(arr $name 'queue?pageSize=100&includeUnknownMovieItems=true&includeUnknownSeriesItems=true' | jq .totalRecords)"
  done
  look 0 torrents
  check "torrents has every torrent of Transmission" '([.items[].hash] | sort) == ($hashes | sort)' --argjson hashes "$(torrents | jq '[.arguments.torrents[].hashString]')"
  refuse not_found queue retry 999999 --service radarr
  for name in radarr sonarr; do
    id=$(queue_item $name -STALLED)
    title=$(arr $name 'queue?pageSize=100' | jq -r --argjson id "$id" '.records[] | select(.id == $id) | .title')
    hash=$(arr $name 'queue?pageSize=100' | jq -r --argjson id "$id" '.records[] | select(.id == $id) | .downloadId | ascii_downcase')
    run 0 queue retry "$id" --service $name --wait
    check "it says what came of the search" '(.search_result == "grabbed" and (.new_releases | length > 0)) or (.search_result == "nothing_found" and .new_releases == [])'
    arr $name 'history?pageSize=1&sortKey=date&sortDirection=descending' | app "the history of $name says the same" '(.records[0].eventType == "grabbed") == $grabbed' --argjson grabbed "$(jq '.search_result == "grabbed"' "$OUT")"
    check "queue retry does all of it in $name" '.changed and .removed and .blocklisted and .search_started and .problem == null'
    torrents | app "the torrent is gone from Transmission" 'all(.arguments.torrents[]; .hashString != $hash)' --arg hash "$hash"
    arr $name 'blocklist?pageSize=20' | app "the release is on the blocklist of $name" 'any(.records[]; .sourceTitle == $title)' --arg title "${title%.mkv}"
    arr $name command | app "$name searches again" 'any(.[]; .name == "MoviesSearch" or .name == "EpisodeSearch")'
    until_true 60 "$name writes the failure to its history" has_failed $name
    run 0 history --service $name --type failed
    check "history has the failure" 'any(.items[]; .title | contains("-STALLED"))'
  done
}
has_failed() { arr "$1" 'history?pageSize=100' | jq -e 'any(.records[]; .eventType == "downloadFailed")'; }

indexer_with_key() { # APP KEY: forceSave, because the test of the app fails with a wrong key
  local indexer
  indexer=$(arr "$1" indexer | jq --arg key "$2" '.[] | select(.name == "Lab") | (.fields[] | select(.name == "apiKey")).value = $key')
  http "$1" PUT "$v3/indexer/$(jq .id <<<"$indexer")?forceSave=true" "$indexer" >/dev/null
}

indexers() {
  look 0 indexers
  check "every indexer passes" '.total == 4 and all(.items[]; .passed)'
  indexer_with_key radarr wrong
  look 0 indexers --service radarr
  check "the broken one is named, with the reason" '.items[] | select(.name == "Lab") | .passed == false and (.message | test("API Key"))'
  check "the other one still passes" '.items[] | select(.name != "Lab") | .passed'
  http radarr GET $v3/indexer | app "Radarr still has both" 'length == 2'
}

plex() {
  # shellcheck source=e2e/test/player.sh
  source "$E2E_DIR/test/player.sh"
  local version old mark
  look 0 plex sessions
  check "nobody watches" '.items == []'
  play lab-session-1
  look 0 plex sessions
  check "plex sessions shows the transcode" '.total == 1 and .items[0].video_decision == "transcode" and .items[0].route == "lan" and .items[0].state == "playing"'
  check "and the player" '.items[0].device == "Lab Device" and .items[0].address == "172.30.99.1" and (.items[0].title | startswith("Lab Test Film"))'
  run 0 status --service plex
  check "status counts it" '.items[0].facts.streams == 1 and .items[0].facts.transcoding == 1'
  sleep 60 # a film that is played for a minute, so that access has minutes to count
  stop_playing lab-session-1
  curl -sS -o /dev/null "$PLEX/:/scrobble?key=1&identifier=com.plexapp.plugins.library&$PLAYER_CLIENT"
  has_history() { http plex GET /status/sessions/history/all | jq -e '.MediaContainer.size > 0'; }
  until_true 60 "Plex writes the play to its history" has_history
  look 0 plex history
  check "one play counts once" '.total == 1 and (.items[0].title | startswith("Lab Test Film")) and .items[0].rating_key == "1"'
  look 0 plex access --since 1h
  check "access knows the zone of the log" '.time_zone_source == "derived" and .since_applied'
  check "access has the address of the player" '[.items[].addresses[].address] | index("172.30.99.1") != null'
  check "access has the minutes" '[.items[].played[] | select(.rating_key == "1") | .minutes] | add >= 0.8 and add <= 3'
  look 0 plex users --local
  check "plex.tv was not asked" '.shares == null and .problem == null and (.accounts | length > 0)'
  old=$(http plex GET /library/sections | jq '.MediaContainer.Directory[0].scannedAt')
  sleep 1
  look 0 plex scan
  check "plex scan starts every library" '.changed and .total == 1 and .items[0].library == "Lab Films"'
  is_scanned() { http plex GET /library/sections | jq -e --argjson old "$old" '.MediaContainer.Directory[0].scannedAt > $old'; }
  until_true 60 "Plex scanned the library" is_scanned
  run 0 plex scan 'lab films'
  refuse not_found plex scan 'No such library'

  look 0 logs plex --since 10m
  check "logs plex derives the zone" '.time_zone_source == "derived" and .since_applied and .total > 0'
  check "no line is older than --since" 'all(.items[]; .at != null and (.at[0:19] + "Z" | fromdate) >= now - 660)'
  # Again, so that the newest call in the log is the one of this result. Earlier ones do count.
  run 0 logs plex --since 10m
  curl -sS -o "$TEST/bundle.zip" "$PLEX/diagnostics/logs"
  mark=$(python3 -I -c 'import re, sys, zipfile
print(re.findall(r"mediactl=([0-9a-f]{16})", zipfile.ZipFile(sys.argv[1]).read("Plex Media Server.log").decode("utf-8", "replace"))[-1])' "$TEST/bundle.zip")
  check "the call of this run is not in the result" 'all(.items[]; .text | contains($mark) | not)' --arg mark "$mark"
  run 0 logs plex --since 10m --grep 'transcode/universal' --limit 5
  check "--grep and --limit" '.total > 5 and .truncated and (.items | length == 5)'
  version=$(http plex GET /identity | jq -r .MediaContainer.version)
  # An old Plex must take the call with a parameter that it does not know.
  same "Plex $version answers the marked call" 200 "$(curl -sS -o /dev/null -w '%{http_code}' "$PLEX/diagnostics/logs?mediactl=0123456789abcdef")"
}

is_recent='all(.items[]; .at != null and (.at[0:19] + "Z" | fromdate) >= now - 7300 and (.at[0:19] + "Z" | fromdate) <= now + 60)'
# Each line of the last result against the time that Docker gave the same line. Only messages that are there once count.
same_times_as_docker() { # SERVICE LOGGER
  local answer
  docker logs --timestamps "$(container "$1")" >"$TEST/docker-times.txt" 2>&1
  answer=$(python3 -I -c 'import collections, datetime, json, re, sys
seconds = lambda text: datetime.datetime.fromisoformat(text[:19] + "+00:00").timestamp()
marker = sys.argv[3] + " - "
docker = collections.defaultdict(list)
for line in open(sys.argv[1], errors="replace"):
    line = re.sub(r"\x1b\[\d*m", "", line)
    if marker in line: docker[line.split(marker, 1)[1].strip()].append(seconds(line))
same, wrong = 0, []
for item in json.load(open(sys.argv[2]))["items"]:
    found = docker[item["text"].split("\n")[0].partition(marker)[2].strip()]
    if len(found) != 1: continue
    if item["at"] and abs(seconds(item["at"]) - found[0]) <= 60: same += 1
    else: wrong.append([item["at"], found[0], item["text"][:80]])
print(json.dumps({"same": same, "wrong": wrong[:5]}))' "$TEST/docker-times.txt" "$OUT" "$2")
  log "$1, compared with the times of Docker: $answer"
  app "$1: every line has the time that Docker gives it" '.same >= 3 and .wrong == []' <<<"$answer"
}

logs_over_http() {
  local name
  for name in radarr sonarr jackett tdarr; do
    look 0 logs $name --since 2h
    check "logs $name has lines with a time that is right" ".total > 0 and .since_applied and ($is_recent)"
  done
  # The container is 5:30 ahead, so these are right only when the zone is.
  run 0 logs radarr --since 2h
  check "the zone of Radarr is derived" '.time_zone_source == "derived"'
  run 0 logs jackett --since 2h
  check "Jackett writes its own zone" '.time_zone_source == "source"'
  # mediactl takes the zone from this. The true time instead of the local one would look like a server in UTC.
  http tdarr POST /api/v2/get-time-now '{}' | app "Tdarr tells its local time, 5:30 ahead" '. / 1000 - now - 19800 | fabs < 60'
  run 0 logs tdarr --since 2h --limit 1000
  check "the zone of Tdarr is derived" '.time_zone_source == "derived"'
  same_times_as_docker tdarr Tdarr_Server
}

# The one of the lab is ahead of UTC. A server in the west is behind it.
tdarr_west_of_utc() {
  local name=mediactl-lab-west
  docker run -d --rm --name $name -p 127.0.0.1:18265:8265 -e TZ=America/Toronto -e serverIP=0.0.0.0 -e serverPort=8266 \
    -e webUIPort=8265 -e internalNode=false -e inContainer=true -e ffmpegVersion="$TDARR_FFMPEG" -e auth=false "$TDARR_IMAGE" >/dev/null
  mkdir -p "$TEST/west/mediactl"
  chmod 700 "$TEST/west/mediactl"
  printf 'version = 1\n[services.tdarr]\nurl = "http://127.0.0.1:18265"\n' >"$TEST/west/mediactl/config.toml"
  chmod 600 "$TEST/west/mediactl/config.toml"
  until_true 120 "the Tdarr in the west answers" curl -fsS http://127.0.0.1:18265/api/v2/status
  # Without this, a container that ignores TZ would pass as a server in UTC.
  curl -fsS -X POST "${json_type[@]}" --data '{}' http://127.0.0.1:18265/api/v2/get-time-now |
    app "Tdarr tells its local time, 4 or 5 hours behind" '. / 1000 - now | (. + 18000 | fabs < 60) or (. + 14400 | fabs < 60)'
  WITH_ENV=(XDG_CONFIG_HOME="$TEST/west")
  run 0 logs tdarr --since 2h --limit 1000
  check "its zone is derived, and each time is right" ".total > 0 and .time_zone_source == \"derived\" and .since_applied and ($is_recent)"
  docker rm -f $name >/dev/null
}

logs_over_docker() {
  local name
  for name in transmission flaresolverr; do
    look 0 logs $name --since 2h
    check "logs $name reads the container" ".total > 0 and .time_zone_source == \"source\" and .since_applied and ($is_recent)"
  done
  sed '/^\[checks/,$d; /^logs *=/d' "$CONFIG" >"$TEST/plain.toml"
  mkdir -p "$TEST/docker/mediactl"
  chmod 700 "$TEST/docker/mediactl"
  cp -p "$(dirname "$CONFIG")/secrets.json" "$TEST/docker/mediactl/"
  { cat "$TEST/plain.toml"
    for name in radarr sonarr jackett plex tdarr; do printf '\n[logs.sources.%s-container]\ndocker = "mediactl-lab-%s-1"\n' $name $name; done
    printf '\n[logs.sources.file]\nfile = "%s"\n\n[logs.sources.command]\ncommand = ["docker", "logs", "--tail", "5", "mediactl-lab-indexer-1"]\n\n[logs.sources.missing]\ndocker = "no-such-container"\n' "$WORK/radarr/logs/radarr.txt"
  } >"$TEST/docker/mediactl/config.toml"
  chmod 600 "$TEST/docker/mediactl/config.toml"
  WITH_ENV=(XDG_CONFIG_HOME="$TEST/docker")
  for name in radarr sonarr jackett plex tdarr; do
    look 0 logs $name-container --since 2h
    check "logs reads the container of $name" ".total > 0 and .time_zone_source == \"source\" and ($is_recent)"
  done
  run 0 logs file --since 2h
  check "a file has lines" '.total > 0'
  run 0 logs command
  check "a command has lines" '.total > 0'
  invoke logs missing
  [ "$CODE" != 0 ] || fail "a container that does not exist is no error" "$(last_output)"
}

checks_and_errors() {
  cat >>"$CONFIG" <<'TOML'

[checks.bad]
command = ["sh", "-c", "echo the disk is full; exit 3"]
TOML
  look 20 check
  check "check says which one failed, and why" '(.ok | not) and ([.items[] | {name, passed, exit_code}] == [{name: "good", passed: true, exit_code: 0}, {name: "bad", passed: false, exit_code: 3}] or [.items[] | {name, passed, exit_code}] == [{name: "bad", passed: false, exit_code: 3}, {name: "good", passed: true, exit_code: 0}])'
  run 0 check good
  # Radarr names a broken indexer for only 60 seconds after a failure, so it has to fail again.
  run 0 indexers --service radarr
  http radarr POST $v3/command '{"name": "CheckHealth"}' >/dev/null
  indexer_is_sick() { arr radarr health | jq -e 'any(.[]; .message | contains("Lab"))'; }
  until_true 90 "Radarr notices the broken indexer" indexer_is_sick
  look 20 errors
  check "errors reads every section" 'all(.sections[]; .problem == null)'
  check "errors has the failed check" 'any(.items[]; .kind == "check" and .service == "bad" and (.message | contains("the disk is full")))'
  check "errors has the stuck download" 'any(.items[]; .kind == "queue" and (.message | contains("-SHORT")))'
  check "a download that queue retry gave up is no failure" 'all(.items[]; .kind != "download" or (.message | contains("-STALLED") | not))'
  check "errors has the broken indexer" 'any(.items[]; .service == "radarr" and (.kind == "health" or .kind == "log") and (.message | contains("Lab")))'
  run 20 errors --service sonarr
  check "errors --service leaves the others out" 'all(.items[]; .service == "sonarr") and all(.sections[]; .service == "sonarr")'
  indexer_with_key radarr "$INDEXER_KEY"
}

# Every call on the list of --read-only, against the real app. The refusal gives the list.
read_only_calls() {
  local name path query movie show before
  movie=$(movie_id 10378) show=$(show_id)
  before=$(for name in radarr sonarr; do arr $name command | jq '[.[] | select(.trigger == "manual") | .id] | max'; done)
  for name in radarr sonarr jackett plex tdarr flaresolverr; do
    refuse usage api $name no/such/path --read-only
    while read -r path; do
      query=
      case $path in
        *' with --data'* | *'{id}'*) continue ;;
        parse) query='?title=Film.2020.1080p.WEB-DL-LAB' ;;
        history/since) query='?date=2026-01-01T00:00:00Z' ;;
        *lookup) query='?term=sintel' ;;
        episode | episodefile | history/series) query="?seriesId=$show" ;;
        alttitle | credit | extrafile | moviefile | history/movie) query="?movieId=$movie" ;;
        rename) [ $name = radarr ] && query="?movieId=$movie" || query="?seriesId=$show" ;;
      esac
      # Radarr got these two after 5.0.3.
      if [ "$E2E_VERSION $name ${path%/*}" = 'oldest radarr wanted' ]; then
        refuse not_found api radarr "$path" --read-only || true
        continue
      fi
      path=${path/\{name\}/all}
      run 0 api $name "${path/|indexers/}$query" --read-only || true
    done < <(error hint | sed 's/^The list: //; s/, /\n/g')
  done
  run 0 api radarr "movie/$movie" --read-only
  run 0 api transmission torrent-get --read-only -d '{"fields": ["name"]}'
  run 0 api tdarr cruddb --read-only -d '{"data": {"collection": "FileJSONDB", "mode": "getAll"}}'
  run 0 api tdarr client/status-tables --read-only -d '{"data": {"start": 0, "pageSize": 5, "filters": [], "sorts": [], "opts": {"table": "table1"}}}'
  run 0 api flaresolverr v1 --read-only -d '{"cmd": "sessions.list"}'
  refuse usage api tdarr cruddb --read-only -d '{"data": {"collection": "FileJSONDB", "mode": "removeAll"}}'
  refuse usage api plex library/sections/1/refresh --read-only
  refuse usage api radarr command --read-only -d '{"name": "RssSync"}'
  same "none of them started a command" "$before" \
    "$(for name in radarr sonarr; do arr $name command | jq '[.[] | select(.trigger == "manual") | .id] | max'; done)"
}

api_and_skill() {
  run 0 api radarr system/status
  check "api calls Radarr" '.appName == "Radarr"'
  run 0 api sonarr command -d '{"name": "RssSync"}'
  check "--data makes it a POST" '.name == "RssSync"'
  run 0 api transmission session-stats
  check "the answer of Transmission has no wrapper" 'has("arguments") or has("result") | not'
  # Each version knows only the names of its own protocol, and says nothing about the others.
  run 0 api transmission torrent-get -d '{"fields": ["id", "hashString", "hash_string"]}'
  if [ "$E2E_VERSION" = oldest ]; then
    check "the names are the old ones" '.torrents | length > 0 and all(.[]; (.hashString | type == "string") and .hash_string == 0)'
  else
    check "the names are the new ones" '.torrents | length > 0 and all(.[]; (.hash_string | type == "string") and (has("hashString") | not))'
    refuse rejected api transmission torrent_get -d '{"fields": ["hashString"]}'
  fi
  run 0 api tdarr status
  run 0 api plex :/prefs
  check "api calls Plex" '.MediaContainer.size > 0'
  run 0 api flaresolverr health
  run 0 api jackett 'api/v2.0/indexers/mediactl-lab/config'
  check "the password of the tracker is hidden" '[.[] | select(.id == "password") | .value] == ["<redacted>"]'
  run 0 api jackett 'api/v2.0/indexers/all/results?Query=Sintel'
  check "the search of Jackett takes the key" '.Results | length > 0'
  run 0 api radarr config/host
  check "a key in an answer is hidden" '.apiKey == "<redacted>"'
  refuse usage api radarr http://192.0.2.1/x
  refuse not_found api radarr no/such/path
  run 0 schema
  run 0 schema 'queue retry'
  run 0 skill show
  run 0 skill install --dir "$TEST/skills"
  check "skill install writes it" '.changed'
  [ -s "$TEST/skills/mediactl/SKILL.md" ] || fail "the skill is not there"
  run 0 skill install --dir "$TEST/skills"
  check "a second time changes nothing" '.changed | not'
  run 0 completions bash
  bash -n "$OUT" || fail "the completion script is not valid"
}

wrong_keys() {
  local name command
  mkdir -p "$TEST/wrong-keys/mediactl"
  chmod 700 "$TEST/wrong-keys/mediactl"
  cp -p "$CONFIG" "$TEST/wrong-keys/mediactl/config.toml"
  jq 'map_values("a-wrong-value-0123456789")' "$TEST/secrets.json" >"$TEST/wrong-keys/mediactl/secrets.json"
  chmod 600 "$TEST/wrong-keys/mediactl/secrets.json"
  WITH_ENV=(XDG_CONFIG_HOME="$TEST/wrong-keys")
  for command in 'movie list' 'show list' torrents 'logs jackett' 'api jackett api/v2.0/indexers/all/results?Query='; do
    # shellcheck disable=SC2086 # words of a command
    refuse auth $command || true
  done
  # The oldest Tdarr runs without a login and takes any key. Plex takes any token from this network.
  [ "$E2E_VERSION" = oldest ] || refuse auth encode status
  run 20 doctor
  for name in radarr sonarr transmission jackett; do
    check "doctor calls the key of $name wrong" '.items[] | select(.service == $name) | .problem.kind == "auth"' --arg name $name
  done
}

one_app_down() {
  compose stop radarr >/dev/null 2>&1
  look 0 status
  check "status shows what is down, and the others" '(.ok | not) and .total == 7 and ([.items[] | select(.up | not) | .service] == ["radarr"])'
  check "with the reason" '.items[] | select(.service == "radarr") | .problem.kind == "unreachable"'
  look 0 queue
  check "queue has the items of Sonarr" '(.items | length > 0) and all(.items[]; .service == "sonarr") and (.services[] | select(.service == "radarr") | .problem.kind == "unreachable")'
  look 20 errors
  check "errors says what it could not read, and reads the rest" '([.sections[] | select(.problem != null) | .service] | unique == ["radarr"]) and any(.items[]; .service == "sonarr")'
  run 0 history
  run 0 indexers
  refuse unreachable movie list
  refuse unreachable movie grab "$(basename "$(find "$CACHE/releases" -name '*.json' -exec grep -l '"radarr"' {} + | head -1)" .json)"
  look 20 doctor
  look 0 discover
  check "a stopped container is not in the list" 'all(.items[]; .type != "radarr")'
  compose up -d --wait radarr >/dev/null 2>&1
  run 0 status
  check "it is up again" '.ok'
}

# The short file is refused as a sample, so it stays in the queue until somebody decides. This ends the queue, so it is
# the last part.
blocked_imports() {
  local name id file hash paths inode
  for name in radarr sonarr; do
    until_true 150 "$name calls the short file stuck" is_stuck $name -SHORT
    id=$(queue_item $name -SHORT)
    hash=$(arr $name 'queue?pageSize=100' | jq -r --argjson id "$id" '.records[] | select(.id == $id) | .downloadId | ascii_downcase')
    refuse input_required queue import "$id" --service $name
    check "the preview of $name has the file and its target" '.command_id == null and (.files | length == 1) and (.files[0] | .media_id != null and .replaces_file == false and .imported == null)'
    check "and why it is refused" '.files[0] | .rejections != [] and .refusals == ["the app rejects it"]'
    file=$(jq '.files[0].id' "$OUT")
    refuse conflict queue import "$id" --service $name --yes
    refuse not_found queue import "$id" --service $name --yes --file 1
    arr $name "history?pageSize=100" | app "nothing was imported by the refused calls" 'all(.records[]; .eventType != "downloadFolderImported" or (.data.droppedPath | contains("-SHORT") | not))'
    run 0 queue import "$id" --service $name --yes --wait --file "$file"
    check "queue import saw the import in $name" '.changed and .files[0].imported and .problem == null'
    arr $name "history?pageSize=100" | app "$name imported the file" 'any(.records[]; .eventType == "downloadFolderImported" and (.data.droppedPath | contains("-SHORT")))'
    # Everything below /data of the containers is one file system here.
    mapfile -t paths < <(arr $name "history?pageSize=100" | jq -r '[.records[] | select(.eventType == "downloadFolderImported" and (.data.droppedPath | contains("-SHORT")))][0].data | .droppedPath, .importedPath')
    inode=$(stat -c %i "$(on_disk "${paths[0]}")")
    same "the imported file of $name is a hard link to the one of the torrent" "$inode" "$(stat -c %i "$(on_disk "${paths[1]}")")"
    torrents | app "the torrent still seeds" '.arguments.torrents[] | select(.hashString == $hash) | .percentDone == 1' --arg hash "$hash"
    gone_from_queue() { refresh_queue "$name"; ! queue_item "$name" -SHORT >/dev/null; }
    until_true 60 "$name has it no more in its queue" gone_from_queue
  done
  look 0 torrents
  check "no torrent misses its files" 'all(.items[]; .error == null)'
}

part "discover" discovery
part "init" first_setup
part "keys of the apps" keys_of_the_apps
part "doctor and status" doctor_and_status
part "secrets" secrets
part "errors of a healthy stack" healthy_errors
part "movies" movies
part "shows" shows
part "add with a search" added_with_a_search
part "download a movie" movie_download
part "download an episode" show_download
part "facts of files" file_facts
part "search for several movies" several_movies
part "replace a file" replace_a_file
part "a grab over a file" grab_over_a_file
part "stuck downloads" stuck_downloads
part "indexers" indexers
part "plex" plex
part "logs over HTTP" logs_over_http
part "a Tdarr in the west" tdarr_west_of_utc
part "logs over Docker" logs_over_docker
part "checks and errors" checks_and_errors
part "api --read-only" read_only_calls
part "api, schema, skill" api_and_skill
part "wrong keys" wrong_keys
part "one app down" one_app_down
part "blocked imports" blocked_imports
