#!/usr/bin/env bash
# Makes the running stack useful: indexers, download client, library items, a Plex library, a Tdarr library.
# Usage: seed.sh [--no-titles]. Without titles, Radarr and Sonarr have an empty library, for a test that adds them.
# shellcheck source=e2e/lib.sh
source "$(dirname "$0")/lib.sh"
load_secrets

fields() { jq -n '$ARGS.named | to_entries | map({name: .key, value: .value})' "$@"; }

indexer_json() { # NAME URL KEY CATEGORY
  fields --arg baseUrl "$2" --arg apiPath /api --arg apiKey "$3" --argjson categories "[$4]" --argjson minimumSeeders 1 |
    jq --arg name "$1" '{name: $name, implementation: "Torznab", configContract: "TorznabSettings",
      protocol: "torrent", priority: 25, enableRss: false, enableAutomaticSearch: true,
      enableInteractiveSearch: true, tags: [], fields: .}'
}

client_json() { # CATEGORY_FIELD CATEGORY
  fields --arg host transmission --argjson port 9091 --arg urlBase /transmission/ \
    --arg username "$TRANSMISSION_USER" --arg password "$TRANSMISSION_PASS" --arg "$1" "$2" |
    jq '{name: "Transmission", implementation: "Transmission", configContract: "TransmissionSettings",
      protocol: "torrent", priority: 1, enable: true, removeCompletedDownloads: true,
      removeFailedDownloads: true, tags: [], fields: .}'
}

profile_id() { http "$1" GET /api/v3/qualityprofile | jq -e '.[] | select(.name == "HD - 720p/1080p") | .id'; }

seed_arr() { # APP ROOT CATEGORY_FIELD CATEGORY FEED_CATEGORY
  local app=$1
  http "$app" POST /api/v3/rootfolder "$(jq -n --arg path "$2" '{path: $path}')" >/dev/null
  http "$app" POST /api/v3/tag '{"label": "lab"}' >/dev/null
  http "$app" POST /api/v3/downloadclient "$(client_json "$3" "$4")" >/dev/null
  http "$app" POST /api/v3/indexer "$(indexer_json Lab http://indexer "$INDEXER_KEY" "$5")" >/dev/null
  http "$app" POST /api/v3/indexer "$(indexer_json 'Lab through Jackett' \
    http://jackett:9117/api/v2.0/indexers/mediactl-lab/results/torznab/ "$JACKETT_KEY" "$5")" >/dev/null
  http "$app" POST /api/v3/customformat '{"name": "Lab", "includeCustomFormatWhenRenaming": false,
    "specifications": [{"name": "Lab group", "implementation": "ReleaseTitleSpecification", "negate": false,
    "required": true, "fields": [{"name": "value", "value": "-LAB$"}]}]}' >/dev/null
  http "$app" POST /api/v3/releaseprofile '{"name": "Lab", "enabled": true, "required": [], "ignored": ["CAM"],
    "indexerId": 0, "tags": []}' >/dev/null
  log "seeded $app"
}

add_movie() { # TMDB_ID
  http radarr GET "/api/v3/movie/lookup/tmdb?tmdbId=$1" |
    jq --argjson profile "$(profile_id radarr)" '. + {qualityProfileId: $profile, rootFolderPath: "/data/movies",
      monitored: true, minimumAvailability: "released", addOptions: {searchForMovie: false}}' >"$WORK/movie.json"
  http radarr POST /api/v3/movie "$(cat "$WORK/movie.json")" | jq -r '"added \(.title)"' >&2
}

add_show() { # TVDB_ID
  http sonarr GET "/api/v3/series/lookup?term=tvdb%3A$1" |
    jq --argjson profile "$(profile_id sonarr)" '.[0] + {qualityProfileId: $profile, languageProfileId: 1,
      rootFolderPath: "/data/shows", monitored: true, seasonFolder: true, seriesType: "standard",
      addOptions: {monitor: "all", searchForMissingEpisodes: false}}' >"$WORK/show.json"
  http sonarr POST /api/v3/series "$(cat "$WORK/show.json")" | jq -r '"added \(.title)"' >&2
}

seed_jackett() {
  local cookies="$WORK/jackett.cookies" config
  jackett_login "$cookies" "" || die "Jackett gave no session"
  config=$(curl -sS --fail-with-body -b "$cookies" "$JACKETT/api/v2.0/indexers/mediactl-lab/config")
  jq 'map(if .id == "username" then .value = "lab-tracker-user"
    elif .id == "password" then .value = "lab-tracker-password"
    elif .id == "passkey" then .value = "lab-tracker-passkey" else . end)' <<<"$config" |
    curl -sS --fail-with-body -b "$cookies" -H 'Content-Type: application/json' --data-binary @- \
      "$JACKETT/api/v2.0/indexers/mediactl-lab/config"
  jq -n --arg password "$JACKETT_PASSWORD" '$password' |
    curl -sS --fail-with-body -b "$cookies" -H 'Content-Type: application/json' --data-binary @- \
      "$JACKETT/api/v2.0/server/adminpassword"
  jackett_login "$cookies" "$JACKETT_PASSWORD" || die "Jackett refused its new password"
  log "seeded jackett"
}

# Plex answers /identity before it can create a library, so this may need more than one try.
create_plex_library() {
  ! http plex GET /library/sections | jq -e '.MediaContainer.size > 0' || return 0
  curl -sS --fail-with-body -o "$WORK/plex-create.txt" -X POST -G "$PLEX/library/sections" \
    --data-urlencode 'name=Lab Films' --data-urlencode type=movie --data-urlencode agent=tv.plex.agents.movie \
    --data-urlencode 'scanner=Plex Movie' --data-urlencode language=en-US --data-urlencode location=/media/plex
}

seed_plex() {
  wait_for 120 "Plex library" create_plex_library || die "Plex said: $(head -c 600 "$WORK/plex-create.txt")"
  wait_for 180 "Plex library item" plex_has_item
  log "seeded plex"
}
plex_has_item() { http plex GET /library/sections/1/all | jq -e '.MediaContainer.Metadata[0].Media[0].duration > 0'; }

tdarr_node_id() { http tdarr GET /api/v2/get-nodes | jq -er 'to_entries[] | select(.value.nodeName == "lab-node") | .key'; }

# The node stays paused until record.sh resumes it, so nothing is encoded too early.
seed_tdarr_node() {
  local node
  node=$(tdarr_node_id)
  http tdarr POST /api/v2/update-node "{\"data\": {\"nodeID\": \"$node\", \"nodeUpdates\": {\"nodePaused\": true}}}" >/dev/null
  # The oldest version ignores the worker limits in the environment of the node.
  if [ "$(http tdarr GET /api/v2/get-nodes | jq --arg n "$node" '.[$n].workerLimits.transcodecpu')" = 0 ]; then
    http tdarr POST /api/v2/alter-worker-limit "{\"data\": {\"nodeID\": \"$node\", \"process\": \"increase\", \"workerType\": \"transcodecpu\"}}" >/dev/null
  fi
}

seed_tdarr() {
  wait_for 180 "Tdarr node" tdarr_node_id
  seed_tdarr_node
  mkdir -p "$WORK/tdarr/server/Tdarr/Plugins/Local"
  cp "$E2E_DIR/tdarr/Tdarr_Plugin_lab1_Encode.js" "$WORK/tdarr/server/Tdarr/Plugins/Local/"
  http tdarr POST /api/v2/cruddb "$(jq -n --slurpfile library "$E2E_DIR/tdarr/library.json" \
    '{data: {collection: "LibrarySettingsJSONDB", mode: "insert", docID: $library[0]._id, obj: $library[0]}}')" >/dev/null
  # Without this, a finished file waits in the staging section until a person accepts it.
  http tdarr POST /api/v2/cruddb '{"data": {"collection": "SettingsGlobalJSONDB", "mode": "update",
    "docID": "globalsettings", "obj": {"autoAcceptTranscodes": true}}}' >/dev/null
  http tdarr POST /api/v2/scan-files '{"data": {"scanConfig": {"dbID": "lab-library", "arrayOrPath": "/media/tdarr",
    "mode": "scanFindNew"}}}' >/dev/null
  wait_for 120 "Tdarr files" tdarr_has_files 3
  log "seeded tdarr"
}
tdarr_has_files() {
  http tdarr POST /api/v2/cruddb '{"data": {"collection": "FileJSONDB", "mode": "getAll"}}' |
    jq -e --argjson count "$1" 'length == $count and all(.[]; .TranscodeDecisionMaker == "Queued")'
}

# A lab without logins would prove nothing about wrong passwords.
transmission_refuses_a_wrong_password() {
  local status
  status=$(curl -sS -o /dev/null -w '%{http_code}' -u labuser:wrong "$TRANSMISSION")
  [ "$status" = 401 ] || die "Transmission answered $status to a wrong password"
}

transmission_refuses_a_wrong_password
seed_jackett
seed_arr radarr /data/movies movieCategory radarr 2040
seed_arr sonarr /data/shows tvCategory sonarr 5040
if [ "${1:-}" != --no-titles ]; then
  for id in 10378 45745 133701; do add_movie "$id"; done # Big Buck Bunny, Sintel, Tears of Steel: open films
  add_show 170551                                        # Pioneer One: a Creative Commons series
fi
seed_plex
seed_tdarr
