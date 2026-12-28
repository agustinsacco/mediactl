# shellcheck shell=bash
# A Plex player made of plain HTTP calls. It asks for a transcode, fetches segments and reports its progress.
PLAYER_CLIENT='X-Plex-Client-Identifier=lab-client&X-Plex-Product=Lab%20Player&X-Plex-Version=1.0&X-Plex-Platform=Chrome&X-Plex-Device=Linux&X-Plex-Device-Name=Lab%20Device'

player_loop() { # SESSION
  local session=$1 start=$SECONDS transcode playlist base segment
  transcode="path=%2Flibrary%2Fmetadata%2F1&mediaIndex=0&partIndex=0&protocol=hls&fastSeek=1&directPlay=0&directStream=0&directStreamAudio=0&hasMDE=1&X-Plex-Session-Identifier=$session&videoQuality=60&videoResolution=640x360&maxVideoBitrate=700&location=lan&session=$session&$PLAYER_CLIENT"
  http plex GET "/video/:/transcode/universal/decision?$transcode" >/dev/null
  playlist=$(http plex GET "/video/:/transcode/universal/start.m3u8?$transcode" | grep -v '^#' | grep m3u8 | head -1)
  base="/video/:/transcode/universal/${playlist%/*}"
  while :; do
    player_report "$session" playing $(((SECONDS - start) * 1000 + 1000))
    # One segment for each report, so the transcoder has a reader and does not end.
    segment=$(http plex GET "/video/:/transcode/universal/$playlist" | grep -v '^#' | sed -n "$(((SECONDS - start) / 5 + 1))p")
    [ -z "$segment" ] || curl -sS -o /dev/null -m 20 "$PLEX$base/$segment" || true
    sleep 5
  done
}
player_report() { # SESSION STATE MILLISECONDS
  curl -sS -o /dev/null "$PLEX/:/timeline?ratingKey=1&key=%2Flibrary%2Fmetadata%2F1&state=$2&time=$3&duration=300000&X-Plex-Session-Identifier=$1&$PLAYER_CLIENT" || true
}
plex_transcodes() { http plex GET /status/sessions | jq -e '[.MediaContainer.Metadata[]? | select(.TranscodeSession.videoDecision == "transcode")] | length > 0'; }
plex_is_quiet() { ! plex_transcodes; }

play() { # SESSION: starts in the background, and returns when Plex transcodes
  (set +e; player_loop "$1") >"$TEST/player.log" 2>&1 &
  echo $! >"$TEST/player.pid"
  wait_for 90 "Plex transcodes" plex_transcodes || { tail -n 20 "$TEST/player.log" >&2; return 1; }
}
stop_playing() { # SESSION
  kill "$(cat "$TEST/player.pid")" 2>/dev/null || true
  player_report "$1" stopped 299000
  http plex GET "/video/:/transcode/universal/stop?session=$1&$PLAYER_CLIENT" >/dev/null || true
  wait_for 60 "Plex is quiet" plex_is_quiet
}
