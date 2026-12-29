# shellcheck shell=bash
# shellcheck disable=SC2154,SC2034 # test.sh sources this file after lib.sh
# shellcheck disable=SC2016 # jq filters
# shellcheck disable=SC2317 # functions for until_true
# Encodes and the guard: a real transcode in Plex while Tdarr encodes.
# shellcheck source=e2e/test/player.sh
source "$E2E_DIR/test/player.sh"

FAILED_ENCODE=/media/tdarr/broken.mkv
QUIET_SECONDS=15
# With this file in the library the plugin of the lab is quick. The guard cancels only an encode that takes long.
FAST=$WORK/media/tdarr/.fast

post() { http tdarr POST "/api/v2/$1" "$(jq -nc --argjson data "$2" '{data: $data}')"; }
crud() { # COLLECTION MODE [ID [OBJECT]]
  post cruddb "$(jq -nc --arg collection "$1" --arg mode "$2" --arg id "${3:-}" --argjson obj "${4:-null}" \
    '{collection: $collection, mode: $mode, docID: $id, obj: $obj} | with_entries(select(.value != null and .value != ""))')"
}
lab_node() { http tdarr GET /api/v2/get-nodes | jq -ce 'to_entries[] | select(.value.nodeName == "lab-node") | .value + {id: .key}'; }
node_is_paused() { lab_node | jq -e '.nodePaused == true'; }
node_runs() { lab_node | jq -e '.nodePaused == false'; }
person_pauses_node() { post update-node "{\"nodeID\": \"$(lab_node | jq -r .id)\", \"nodeUpdates\": {\"nodePaused\": $1}}" >/dev/null; }
global_pause() { crud SettingsGlobalJSONDB getById globalsettings | jq .pauseAllNodes; }
file_status() { crud FileJSONDB getById "$1" | jq -r .TranscodeDecisionMaker; }
has_status() { [[ $(file_status "$1") =~ ^($2)$ ]]; }
queue_file() { crud FileJSONDB update "$1" '{"TranscodeDecisionMaker": "Queued"}' >/dev/null; }
staged_of() { crud StagedJSONDB getAll | jq -c --arg file "$1" '[.[]? | select(._id == $file or .originalLibraryFile._id? == $file)]'; }
encodes() { lab_node | jq -e --arg file "$1" 'any(.workers[]; .file == $file and .percentage > 0)'; }
takes_long() { # FILE. The ETA is H:MM:SS, and "Calc..." at first. The guard needs five minutes
  lab_node | jq -e --arg file "$1" 'any(.workers[]; .file == $file and (.ETA | split(":") | length == 3 and (.[0] | tonumber) * 60 + (.[1] | tonumber) >= 6))'
}
is_idle() { lab_node | jq -e '.workers | length == 0'; }

# Like the one of the lab library, but only 40 seconds long. Slow, it takes more than ten minutes.
new_file() { # NAME: "long" in the name makes the plugin slow
  compose run --rm -T ffmpeg -hide_banner -loglevel error -y -i /make/long.mkv -t 40 -c copy /make/clip.mkv </dev/null
  cp "$WORK/make/clip.mkv" "$WORK/media/tdarr/$1.mkv"
  post scan-files '{"scanConfig": {"dbID": "lab-library", "arrayOrPath": "/media/tdarr", "mode": "scanFindNew"}}' >/dev/null
  wait_for 60 "Tdarr knows $1" has_status "/media/tdarr/$1.mkv" Queued
}
video() { # FILE: codec and number of packets, read by ffprobe
  cp "$1" "$WORK/make/probe.mkv"
  compose run --rm -T --entrypoint ffprobe ffmpeg -v error -count_packets \
    -select_streams v:0 -show_entries stream=codec_name,nb_read_packets -of json /make/probe.mkv </dev/null | jq -r '.streams[0] | "\(.codec_name) \(.nb_read_packets)"'
}
# The plugins of a flow can be missing on the server of the oldest version. Then it never starts the file, however often
# the file is queued. See docs/app-notes.md. Only the line that Tdarr writes about it proves this fault.
FLOW_PLUGINS=$WORK/tdarr/server/Tdarr/Plugins/FlowPlugins/CommunityFlowPlugins
timestamp() { date -u +%Y-%m-%dT%H:%M:%S.%NZ; }
tdarr_log_since() { docker logs --since "$2" "$(container "$1")" 2>&1; } # SERVICE TIME
has_logged() { tdarr_log_since "$1" "$2" | grep -c "$3" >/dev/null; } # SERVICE TIME TEXT. grep reads to the end: a closed pipe is a failure
misses_flow_plugins() { has_logged tdarr "$1" 'Plugin does not exist:.*/CommunityFlowPlugins///'; } # TIME
starts_or_misses_plugins() { encodes "$1" || misses_flow_plugins "$2"; }

# Downloads the plugins again, also when Tdarr thinks that it has the newest ones. The node gets them last.
download_flow_plugins() {
  local since
  since=$(timestamp)
  post update-plugins '{"force": true}' >/dev/null
  wait_for 180 "the server has the plugins again" has_logged tdarr "$since" 'zipPluginsFolder took' &&
    wait_for 60 "the node has the plugins again" has_logged tdarr-node "$since" 'Finished downloading plugins from server'
}
restart_tdarr() { # FILE
  local since
  # Else the node could start the file before it is paused again.
  crud FileJSONDB update "$1" '{"TranscodeDecisionMaker": "Not required"}' >/dev/null
  since=$(timestamp)
  compose restart tdarr >/dev/null 2>&1
  wait_for 180 "the server has looked for new plugins" has_logged tdarr "$since" 'zipPluginsFolder took' || return 1
  wait_for 180 "the node is connected again" lab_node || return 1
  person_pauses_node true
  if [ "$(lab_node | jq .workerLimits.transcodecpu)" = 0 ]; then
    post alter-worker-limit "{\"nodeID\": \"$(lab_node | jq -r .id)\", \"process\": \"increase\", \"workerType\": \"transcodecpu\"}" >/dev/null
  fi
}
bring_flow_plugins_back() { # TRY FILE
  log "KNOWN FAULT OF TDARR, not of mediactl: it does not find the plugins of the flow. inputFile on its disk: $(find "$FLOW_PLUGINS" -path '*/inputFile/1.0.0/index.js' 2>&1 | paste -sd ' ')"
  case $1 in
    1) download_flow_plugins ;;
    2) restart_tdarr "$2" ;;
  esac
}

# Runs before the guard does anything in a part, so the guard gets neither help nor blame from it.
start_encode() { # FILE TIME: since when the file can be queued
  local file=$1 since=$2 try item
  for try in 1 2 3; do
    wait_for 90 "Tdarr encodes $file, or says why not, try $try" starts_or_misses_plugins "$file" "$since" || true
    if encodes "$file" >/dev/null; then
      log "Tdarr encodes $file, try $try"
      return 0
    fi
    person_pauses_node true
    if misses_flow_plugins "$since"; then
      bring_flow_plugins_back "$try" "$file" || log "that did not work"
    fi
    for item in $(staged_of "$file" | jq -r '.[]._id | @base64'); do crud StagedJSONDB removeOne "$(base64 -d <<<"$item")" >/dev/null; done
    since=$(timestamp)
    queue_file "$file"
    person_pauses_node false
  done
  fail "Tdarr does not start $file" "$(
    lab_node | jq -c '{nodePaused, workerLimits, workers: (.workers | keys)}'
    file_status "$file"
    staged_of "$file" | cut -c1-600
    docker logs --tail 30 "$(container tdarr)" 2>&1 | cut -c1-250
  )"
  return 1
}

pass() { run 0 encode guard && jq -c '.actions[]' "$OUT" >>"$TEST/actions.txt"; }
has_done() { jq -se --arg name "$1" 'any(.[]; .action == $name and .changed)' "$TEST/actions.txt" >/dev/null; }
passes_until() { # SECONDS WHAT COMMAND...
  local limit=$1 what=$2 end
  shift 2
  end=$((SECONDS + limit))
  until "$@" >/dev/null 2>&1; do
    if [ "$SECONDS" -ge "$end" ]; then
      fail "$what: not within $limit seconds" "$(cat "$STATE/guard.json")"
      return 1
    fi
    pass
    sleep 2
  done
}

setup() {
  connect_mediactl
  # This one takes an hour. The rounds make their own files.
  crud FileJSONDB update /media/tdarr/long.mkv '{"TranscodeDecisionMaker": "Not required"}' >/dev/null
  refuse not_configured encode guard
  [[ $(error message) == *lab-node* ]] || fail "the message does not name the node" "$(last_output)"
  cat >>"$CONFIG" <<TOML

[guard]
node = "lab-node"
quiet_seconds = $QUIET_SECONDS
interval_seconds = 3
cancel_running = true
refresh_plex_seconds = 1
TOML
}

pause_and_resume() {
  look 0 encode status
  check "the seed paused the node, not all nodes" '(.global_pause | not) and .nodes[0].node == "lab-node" and .nodes[0].paused and .guard.hold == null'
  until_true 180 "encode status counts the files of the library" library_counts '.files == 3 and .processing'
  look 0 encode resume
  same "all nodes may run" false "$(global_pause)"
  lab_node | app "the node runs" '.nodePaused == false'
  run 0 encode resume
  check "a second resume changes nothing" '.changed | not'
  run 0 encode pause
  check "encode pause pauses the switch and the node" '.changed and .global_pause and all(.nodes[]; .paused and .problem == null)'
  same "the switch for all nodes is on" true "$(global_pause)"
  lab_node | app "the node is paused" '.nodePaused == true'
  run 0 encode pause
  check "a second pause changes nothing" '.changed | not'
  run 0 encode guard
  check "the guard leaves a global pause alone" '.skipped == "global_pause" and (.changed | not)'
  run 0 encode resume
}

# The newest report of the failed encode, from Tdarr itself. Its name is footprint()version()type()job()start.txt.
failed_report() {
  local footprint name
  footprint=$(crud FileJSONDB getById "$FAILED_ENCODE" | jq -r .footprintId)
  name=$(post list-footprintId-reports "{\"footprintId\": \"$footprint\"}" | jq -r 'max_by(split("()")[4]) // ""')
  post read-job-file "$(jq -nc --arg name "$name" '$name | split("()") as $part | {footprintId: $part[0], jobId: $part[3], jobFileId: $name}')" | jq -r .text
}
report_has_its_end() { failed_report | grep -c ' Job end' >/dev/null; }

failed_encodes() {
  local id
  until_true 180 "Tdarr fails with broken.mkv" has_status "$FAILED_ENCODE" 'Transcode error'
  until_true 180 "Tdarr encodes quick.mkv" has_status /media/tdarr/quick.mkv 'Transcode success|Not required'
  # The file has its status some seconds before the report has its last lines, and the cause is in those.
  if ! wait_for 90 "Tdarr has written the report to its end" report_has_its_end; then
    fail "the report of Tdarr has no end" "$(failed_report | tail -n 5)"
    return 1
  fi
  look 0 encode errors
  check "encode errors has the broken file with its cause" '.items[0] | .file == $file and .file_in_error and .cause != null and .id != null' --arg file "$FAILED_ENCODE"
  id=$(jq -r '.items[0].id' "$OUT")
  look 0 encode job "$id"
  check "encode job shows the lines that matter" '.id == $id and (.report | contains("lab_missing_encoder"))' --arg id "$id"
  [ "$E2E_VERSION" = oldest ] || check "a new Tdarr knows the job" '.file == $file and .status != null and .started_at != null' --arg file "$FAILED_ENCODE"
  run 0 encode job "$id" --full
  check "--full is the whole report" '.truncated == false and (.report | length > 1000)'
  refuse not_found encode job no-such-job
  look 20 errors --since 24h
  check "errors has the failed encode" 'any(.items[]; .kind == "encode" and (.message | contains("broken.mkv")))'
  until_true 180 "encode status counts the failed file" library_counts '.errors == 1 and .files == 3'
}

reports_of_failed() {
  post list-footprintId-reports "{\"footprintId\": \"$(crud FileJSONDB getById "$FAILED_ENCODE" | jq -r .footprintId)\"}" | jq length
}
has_more_reports() { [ "$(reports_of_failed)" -gt "$1" ]; } # NUMBER

# Tdarr must really start the file again, and not only say that it is queued.
retry_failed_encode() {
  local before item id place=$WORK/media/tdarr/broken.mkv
  refuse not_found encode retry no-such-job
  refuse conflict encode retry /media/tdarr/quick.mkv
  mv "$place" "$place.away"
  refuse not_found encode retry "$FAILED_ENCODE"
  mv "$place.away" "$place"
  same "a refused retry changes nothing" 'Transcode error' "$(file_status "$FAILED_ENCODE")"
  run 0 encode errors
  id=$(jq -r --arg file "$FAILED_ENCODE" '[.items[] | select(.file == $file)][0].id' "$OUT")
  for item in "$id" "$FAILED_ENCODE"; do
    before=$(reports_of_failed)
    run 0 encode retry "$item"
    check "encode retry queues the file" '.changed and .file == $file and .status_before == "Transcode error" and .status == "Queued"' --arg file "$FAILED_ENCODE"
    until_true 180 "Tdarr starts the file again" has_more_reports "$before" || return 1
    until_true 180 "and it fails again" has_status "$FAILED_ENCODE" 'Transcode error' || return 1
    until_true 60 "Tdarr is idle" is_idle
  done
}

use_flow_library() { # NAME: the name of the file, and the ID of the flow
  crud FlowsJSONDB insert "lab-$1" "$(cat "$E2E_DIR/tdarr/$1.json")" >/dev/null
  crud LibrarySettingsJSONDB update lab-library "$(jq -c --arg id "lab-$1" '{flowId: $id, decisionMaker: (.decisionMaker + {settingsPlugin: false, settingsFlows: true})}' "$E2E_DIR/tdarr/library.json")" >/dev/null
}

is_held_and_queued() { # FILE
  node_is_paused && is_idle && has_status "$1" Queued && [ "$(staged_of "$1")" = '[]' ]
}
is_settled() { jq -e '.requeue == []' "$STATE/guard.json"; }
is_encoded() { has_status "$1" 'Transcode success|Not required'; }

plex_scanned_at() { http plex GET /library/sections | jq '.MediaContainer.Directory[0].scannedAt'; }

# Tdarr counts its files only now and then.
library_counts() { run 0 encode status && jq -e "[.libraries[] | select(.library == \"Lab Encodes\")] | .[0] | $1" "$OUT"; }

# From an encode that runs to a file that is encoded to its end, with a transcode in Plex between them.
begin_round() { # NAME: sets file, packets and session
  local name=long-$1 since
  plex_scanned_at >"$TEST/scanned_at"
  file=/media/tdarr/$name.mkv
  session=lab-$1
  : >"$TEST/actions.txt"
  rm -f "$FAST"
  until_true 60 "Tdarr is idle" is_idle
  since=$(timestamp)
  person_pauses_node false
  new_file "$name"
  packets=$(video "$WORK/media/tdarr/$name.mkv")
  same "the new file is not encoded yet" "h264" "${packets% *}"
  start_encode "$file" "$since"
  until_true 180 "Tdarr says that the encode takes long" takes_long "$file"
}
check_queued_again() {
  touch "$FAST"
  same "the file is queued again" Queued "$(file_status "$file")"
  staged_of "$file" | app "nothing in the staging section blocks it" '. == []'
  lab_node | app "the node is paused, without a worker" '.nodePaused and .workers == {}'
  look 0 encode status
  check "encode status shows the hold" '.guard.hold.node == "lab-node" and .guard.hold.is_confirmed and .guard.requeue_pending == 0'
}
check_encoded() {
  same "the file is encoded to its end" "hevc ${packets#* }" "$(video "$WORK/media/tdarr/${file##*/}")"
}

round_with_single_passes() { # NAME
  local stopped
  begin_round "$1"
  run 0 encode status
  check "encode status shows the worker" '.nodes[0].workers[0] | .file == $file and .progress > 0 and .progress < 1' --arg file "$file"
  check "every worker of the real Tdarr can be read" 'all(.nodes[]; .unread_workers == 0)'
  pass
  check "Plex is quiet, so the guard does nothing" '.busy == false and .held == false and .skipped == null and all(.actions[]; .action == "refresh_plex")'
  play "$session"
  pass
  check "the guard pauses the node and cancels the job" '.busy and .held and ([.actions[] | select(.changed) | .action] | .[0:2] == ["pause", "cancel"])'
  lab_node | app "the node is paused" '.nodePaused == true'
  passes_until 90 "the cancelled file is queued again" is_settled
  check_queued_again
  has_done requeue || fail "the guard did not queue the file again" "$(cat "$TEST/actions.txt")"
  stop_playing "$session"
  stopped=$SECONDS
  passes_until 90 "the guard resumes the node" node_runs
  [ $((SECONDS - stopped)) -ge $((QUIET_SECONDS - 3)) ] || fail "the node was resumed after $((SECONDS - stopped)) seconds, before the quiet time"
  passes_until 420 "the file is encoded after the pause" is_encoded "$file"
  check_encoded
}
classic_round() { round_with_single_passes classic; }
flow_round() { round_with_single_passes flow; }

refreshed_plex() {
  scanned_later() { [ "$(plex_scanned_at)" -gt "$(cat "$TEST/scanned_at")" ]; }
  passes_until 60 "the guard refreshes Plex after new encodes" has_done refresh_plex
  until_true 30 "Plex scanned" scanned_later
}

watch_round() {
  begin_round watch
  mediactl encode guard --watch </dev/null >"$RUNS/watch.out" 2>"$RUNS/watch.err" &
  local watcher=$!
  play "$session"
  if until_true 120 "--watch pauses the node and queues the file again" is_held_and_queued "$file" &&
    until_true 90 "--watch is sure of it" is_settled; then
    check_queued_again
  fi
  stop_playing "$session"
  until_true 90 "--watch resumes the node" node_runs || true
  until_true 420 "the file is encoded after the pause" is_encoded "$file" || true
  # The job is a shell with mediactl as its child.
  pkill -TERM -P "$watcher"
  wait_for 15 "--watch ends after SIGTERM" watcher_is_gone "$watcher" || { fail "--watch goes on after SIGTERM"; pkill -KILL -P "$watcher"; }
  jq -se 'length > 5 and all(.[]; has("busy"))' "$RUNS/watch.out" >/dev/null || fail "--watch does not give one result for each pass" "$(tail -n 3 "$RUNS/watch.out")"
  check_encoded
}
watcher_is_gone() { ! kill -0 "$1" 2>/dev/null; }

# A pass from an idle state writes four times: the intent to pause, the pause, the intent to cancel, the cancel.
killed_round() { # NAME WRITES
  begin_round "$1"
  play "$session"
  if ! python3 "$E2E_DIR/test/kill_pass.py" "$2" "$STATE/guard.json" "$RUNS/killed-$1.out" \
    env -i PATH="$PATH" HOME="$USER_HOME" TZ=UTC "$MEDIACTL" encode guard; then
    fail "the pass was not killed after write $2" "$(cat "$RUNS/killed-$1.out")"
  fi
  log "after the kill: $(jq -c '{hold: .hold.phase, requeue: [.requeue[] | .confirmed]}' "$STATE/guard.json"), paused: $(lab_node | jq .nodePaused)"
  passes_until 120 "the next passes finish it" is_held_and_queued "$file"
  passes_until 60 "they are sure of it" is_settled
  check_queued_again
  stop_playing "$session"
  passes_until 90 "the guard resumes the node" node_runs
  passes_until 420 "the file is encoded after the kill" is_encoded "$file"
  check_encoded
}
killed_before_pause() { killed_round kill-1 1; }
killed_before_cancel() { killed_round kill-3 3; }
killed_after_cancel() { killed_round kill-4 4; }

passes_for() { # SECONDS
  local end=$((SECONDS + $1))
  while [ "$SECONDS" -lt "$end" ]; do pass; sleep 3; done
}
pause_of_a_person() {
  until_true 60 "Tdarr is idle" is_idle
  person_pauses_node true
  play lab-person
  pass
  check "the guard leaves the pause of a person alone" '.busy and .skipped == "paused_by_someone_else" and (.held | not) and all(.actions[]; .action == "refresh_plex")'
  stop_playing lab-person
  passes_for $((QUIET_SECONDS + 8))
  lab_node | app "the pause of a person survives the guard" '.nodePaused == true'

  person_pauses_node false
  play lab-resumed
  pass
  check "the guard holds the node" '.held'
  person_pauses_node false
  stop_playing lab-resumed
  pass
  check "a person resumed it, so the guard forgets its pause" '.held | not'

  play lab-command
  pass
  check "the guard holds the node again" '.held'
  run 0 encode pause
  check "encode pause takes over the pause of the guard" '.hold_cleared and .global_pause'
  stop_playing lab-command
  passes_for $((QUIET_SECONDS + 8))
  same "the guard does not undo encode pause" true "$(global_pause)"
  lab_node | app "the node is still paused" '.nodePaused == true'
  run 0 encode resume
}

has_encoded() { staged_of "$1" | jq -e 'any(.[].flowPluginHandler.flowPluginStates[]; (.id | endswith("lab-encode")) and (.runs | length > 0))'; }

# Plex transcodes from the end of the encode to the end of the flow. A cancel in one of these steps would leave the
# library without the file: see docs/app-notes.md.
flow_moves_the_original() {
  local since away=0 kept=0 end place=$WORK/media/tdarr/long-aside.mkv held=$WORK/media/tdarr/holding/long-aside.mkv.held
  file=/media/tdarr/long-aside.mkv
  : >"$TEST/actions.txt"
  touch "$FAST"
  until_true 60 "Tdarr is idle" is_idle
  since=$(timestamp)
  person_pauses_node false
  new_file long-aside
  packets=$(video "$place")
  start_encode "$file" "$since"
  until_true 420 "the flow has encoded the file" has_encoded "$file" || return 1
  play lab-aside
  end=$((SECONDS + 300))
  until is_encoded "$file" >/dev/null; do
    [ "$SECONDS" -lt "$end" ] || { fail "the flow does not end" "$(file_status "$file"; ls -l "$WORK/media/tdarr")"; break; }
    pass
    check "the guard waits" '.busy and .held and all(.actions[]; .action != "cancel") and all(.kept[]; .reason == "not_encoding")'
    kept=$((kept + $(jq '.kept | length' "$OUT")))
    [ -e "$place" ] || away=$((away + 1))
    sleep 1
  done
  log "passes: $kept with a job that goes on, $away with the original out of the library"
  if [ "$kept" = 0 ] || [ "$away" = 0 ]; then fail "the passes did not hit the steps after the encode"; fi
  stop_playing lab-aside
  [ -e "$held" ] || fail "the flow did not move the original" "$(ls -lR "$WORK/media/tdarr")"
  check_encoded
  passes_until 90 "the guard resumes the node" node_runs
}

has_missing() { jq -e --arg file "$1" 'any(.requeue[]; .file == $file and .is_missing)' "$STATE/guard.json"; }
file_is_gone_after_a_cancel() {
  local place=$WORK/media/tdarr/long-gone.mkv
  begin_round gone
  play "$session"
  pass
  check "the guard cancels the encode" 'any(.actions[]; .action == "cancel" and .changed)'
  mv "$place" "$place.away"
  passes_until 120 "the guard sees that the file is gone" has_missing "$file"
  check "the guard names the file" '.missing_files == [$file]' --arg file "$file"
  look 20 errors --since 1h
  check "errors has the missing file" 'any(.items[]; .message | contains("long-gone.mkv is not in the library"))'
  look 0 encode status
  check "encode status has it too" '.guard.missing_files == [$file]' --arg file "$file"
  mv "$place.away" "$place"
  passes_until 120 "the file is back, and queued again" is_settled
  check_queued_again
  stop_playing "$session"
  passes_until 90 "the guard resumes the node" node_runs
  passes_until 420 "the file is encoded" is_encoded "$file"
  check_encoded
}

busy_processor() {
  printf 'cpu_command = ["cat", "%s"]\nmax_cpu_percent = 50\nresume_cpu_percent = 20\n' "$TEST/cpu" >>"$CONFIG"
  echo 30 >"$TEST/cpu"
  pass
  check "30% is not busy" '(.busy | not) and (.held | not)'
  echo 90 >"$TEST/cpu"
  pass
  check "90% is busy" '.busy and .held and (.reason | contains("CPU"))'
  lab_node | app "the node is paused" '.nodePaused == true'
  echo 30 >"$TEST/cpu"
  passes_for $((QUIET_SECONDS + 5))
  check "30% still is busy for a node that is held" '.busy and .held'
  echo unknown >"$TEST/cpu"
  refuse bad_response encode guard
  look 20 errors --since 1h
  check "errors has the warning of the guard" 'any(.items[]; .message | contains("cpu_command"))'
  echo 5 >"$TEST/cpu"
  passes_until 60 "the guard resumes the node" node_runs
}

lock_and_damage() {
  exec 9>>"$STATE/guard.lock"
  flock 9
  run 0 encode guard
  check "a second pass does nothing" '.skipped == "locked" and (.changed | not)'
  exec 9>&-
  echo '{"version": 1, "hold"' >"$STATE/guard.json"
  refuse conflict encode guard
  run 0 encode resume
  run 0 encode guard
  check "encode resume repairs a damaged state" '.skipped == null'
}

plex_is_down() {
  person_pauses_node false
  play lab-down
  pass
  check "the guard holds the node" '.held'
  stop_playing lab-down
  compose stop plex >/dev/null 2>&1
  refuse unreachable encode guard
  sleep $((QUIET_SECONDS + 2)) # nothing to wait for: the quiet time passes, and the node must stay as it is
  refuse unreachable encode guard
  lab_node | app "an unreachable Plex is not a quiet one" '.nodePaused == true'
  compose up -d --wait plex >/dev/null 2>&1
  passes_until 90 "the guard goes on when Plex is back" node_runs
}

part "setup" setup
part "pause and resume" pause_and_resume
part "failed encodes" failed_encodes
part "encode retry, classic library" retry_failed_encode
part "guard, classic library" classic_round
part "guard refreshes Plex" refreshed_plex
part "guard --watch, classic library" watch_round
part "guard killed before the pause" killed_before_pause
part "guard killed before the cancel" killed_before_cancel
use_flow_library flow
part "guard, flow library" flow_round
part "encode retry, flow library" retry_failed_encode
part "guard, a file that is gone after the cancel" file_is_gone_after_a_cancel
part "guard killed after the cancel, flow library" killed_after_cancel
use_flow_library flow-aside
part "guard, a flow that moves the original" flow_moves_the_original
part "the pause of a person" pause_of_a_person
part "guard and the processor" busy_processor
part "guard lock and damaged state" lock_and_damage
part "guard without Plex" plex_is_down
