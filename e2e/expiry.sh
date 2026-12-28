#!/usr/bin/env bash
# How long can a release be grabbed after an interactive search? Takes 32 minutes, so only the weekly run does it.
# Needs a seeded stack that record.sh has not used. Fails when the limit is not between 29 and 31 minutes.
# shellcheck source=e2e/lib.sh
source "$(dirname "$0")/lib.sh"
load_secrets

release_id() { # APP TITLE_END RELEASES: what a grab needs to send
  jq -ce --arg end "$2" 'first(.[] | select(.indexer == "Lab" and (.title | endswith($end)))) | {guid, indexerId}' <<<"$3"
}
grab_status() { # APP RELEASE
  local base=${1^^}
  curl -sS -o /dev/null -w '%{http_code}' -H "@$WORK/headers/$1" "${json_type[@]}" --data "$2" "${!base}/api/v3/release"
}

movie=$(http radarr GET /api/v3/movie | jq -e '.[] | select(.title == "Big Buck Bunny") | .id')
series=$(http sonarr GET /api/v3/series | jq -e '.[0].id')
episode=$(http sonarr GET "/api/v3/episode?seriesId=$series" |
  jq -e '.[] | select(.seasonNumber == 1 and .episodeNumber == 1) | .id')
start=$SECONDS
# shellcheck disable=SC2034 # check() reads both by name
{
  radarr_releases=$(http radarr GET "/api/v3/release?movieId=$movie")
  sonarr_releases=$(http sonarr GET "/api/v3/release?episodeId=$episode")
}

failed=0
check() { # MINUTES TITLE_END EXPECTED_STATUS
  local app releases status
  sleep $((start + $1 * 60 - SECONDS))
  for app in radarr sonarr; do
    releases=${app}_releases
    status=$(grab_status "$app" "$(release_id "$app" "$2" "${!releases}")")
    log "$app: grab $1 minutes after the search -> $status, expected $3"
    [ "$status" = "$3" ] || failed=1
  done
}
check 29 -SLOW 200
check 31 -LAB 404
exit "$failed"
