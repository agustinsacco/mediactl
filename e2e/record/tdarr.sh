# shellcheck shell=bash disable=SC2154 # record.sh sources this file and sets its variables
# get, crud and post print the answer. rec saves it.
data() { jq -nc --argjson data "$1" '{data: $data}'; }
post() { http tdarr POST "/api/v2/$1" "$(data "$2")"; }
crud() { post cruddb "$(jq -nc --arg collection "$1" --arg mode "$2" --arg id "${3:-}" --argjson obj "${4:-null}" \
  '{collection: $collection, mode: $mode, docID: $id, obj: $obj} | with_entries(select(.value != null and .value != ""))')"; }
rec_post() { rec tdarr "$1" POST "/api/v2/$2" "${json_type[@]}" --data-binary "$(data "$3")"; }
file_status() { crud FileJSONDB getById "/media/tdarr/$1.mkv" | jq -r '.TranscodeDecisionMaker'; }
set_global() { crud SettingsGlobalJSONDB update globalsettings "$1" >/dev/null; }
set_file() { crud FileJSONDB update "/media/tdarr/$1.mkv" "$2" >/dev/null; }
node=$(http tdarr GET /api/v2/get-nodes | jq -r 'to_entries[] | select(.value.nodeName == "lab-node") | .key')
node_paused() { http tdarr GET /api/v2/get-nodes | jq --arg n "$node" '.[$n].nodePaused'; }
pause_node() { post update-node "{\"nodeID\": \"$node\", \"nodeUpdates\": {\"nodePaused\": $1}}" >/dev/null; }
worker() { http tdarr GET /api/v2/get-nodes | jq -c --arg n "$node" '.[$n].workers | to_entries[0] // empty'; }
worker_encodes() { worker | jq -e '.value.percentage > 0'; }

rec tdarr status.json GET /api/v2/status
for path in api/v2/status api/v2/get-nodes api/v2/get-server-log; do
  AS=none rec tdarr "no-key-${path##*/}.json" GET "/$path"
done
AS=none rec tdarr wrong-key.json GET /api/v2/get-nodes -H 'x-api-key: tapi_wrong000000000'
AS=none rec tdarr no-key-cruddb.json POST /api/v2/cruddb "${json_type[@]}" --data '{"data": {"collection": "SettingsGlobalJSONDB", "mode": "getAll"}}'
rec tdarr unknown-path.txt GET /api/v2/no-such-call
rec tdarr nodes-idle.json GET /api/v2/get-nodes
rec_post settings-global.json cruddb '{"collection": "SettingsGlobalJSONDB", "mode": "getAll"}'
rec_post libraries.json cruddb '{"collection": "LibrarySettingsJSONDB", "mode": "getAll"}'
rec_post variables.json cruddb '{"collection": "VariablesJSONDB", "mode": "getAll"}'
rec_post crud-unknown-id.json cruddb '{"collection": "FileJSONDB", "mode": "getById", "docID": "/no/such/file.mkv"}'
rec_post crud-unknown-collection.json cruddb '{"collection": "NoSuchJSONDB", "mode": "getAll"}'

# Pause and resume: one node, then the global switch.
fact tdarr paused_at_start "$(node_paused)"
set_file long '{"TranscodeDecisionMaker": "Not required"}'
fact tdarr long_after_skip "\"$(file_status long)\""
rec_post node-resume.txt update-node "{\"nodeID\": \"$node\", \"nodeUpdates\": {\"nodePaused\": false}}"
fact tdarr node_paused_after_resume "$(node_paused)"
rec_post node-update-unknown.txt update-node '{"nodeID": "no-such-node", "nodeUpdates": {"nodePaused": true}}'
settled() { [[ $(file_status "$1") =~ ^($2)$ ]]; }
wait_for 180 "Tdarr quick encode" settled quick "Transcode success|Not required"
wait_for 120 "Tdarr broken encode" settled broken "Transcode error"
fact tdarr status_quick_and_broken "$(jq -n --arg quick "$(file_status quick)" --arg broken "$(file_status broken)" '$ARGS.named')"
rec_post global-pause.txt cruddb '{"collection": "SettingsGlobalJSONDB", "mode": "update", "docID": "globalsettings", "obj": {"pauseAllNodes": true}}'
fact tdarr global_and_node_after_global_pause "$(jq -n --argjson global "$(crud SettingsGlobalJSONDB getById globalsettings | jq .pauseAllNodes)" --argjson node "$(node_paused)" '$ARGS.named')"
set_file long '{"TranscodeDecisionMaker": "Queued"}'
sleep 15 # nothing to wait for: the check is that no worker starts
fact tdarr worker_while_globally_paused "$(worker | jq -c . || true)$([ -n "$(worker)" ] || echo null)"
crud SettingsGlobalJSONDB update globalsettings '{"pauseAllNodes": false}' >/dev/null

# Cancel. The question: does the cancelled worker report its error after the file was queued again?
staged_long() { crud StagedJSONDB getAll | jq -c 'first(.[]? | select(._id == "/media/tdarr/long.mkv" or .originalLibraryFile._id? == "/media/tdarr/long.mkv"))'; }
cancel_body() { worker | jq -c --arg node "$node" '{nodeID: $node, workerID: .key, cause: "user"}'; }
state_of_long() {
  jq -nc --arg file "$(file_status long)" --argjson staged "$(staged_long | grep . || echo null)" --argjson worker "$(worker | grep . || echo null)" \
    '{file: $file, staged: ($staged | if . then (.status // "no status") else null end), worker: ($worker != null)}'
}
no_worker() { [ -z "$(worker)" ]; }
# Two ways to queue the file again: its own status, or the "Requeue" button of the staging section.
requeue_long() { # file|staging
  if [ "$1" = file ]; then set_file long '{"TranscodeDecisionMaker": "Queued"}'; return; fi
  local item
  item=$(staged_long)
  [ -z "$item" ] || post transcode-user-verdict "$(jq -c '{obj: ., verdict: "reset"}' <<<"$item")" >/dev/null
}
timeline() { # SECONDS REQUEUE_AFTER_MS|never file|staging: every change of state, as a list
  local start state last="" requeued=false now
  start=$(now_ms)
  while now=$(($(now_ms) - start)) && [ "$now" -lt $(($1 * 1000)) ]; do
    if [ "$requeued" = false ] && [ "$2" != never ] && [ "$now" -ge "$2" ]; then
      requeue_long "$3"
      requeued=true
      echo "{\"ms\": $now, \"event\": \"queued again through $3\"}"
    fi
    state=$(state_of_long)
    if [ "$state" != "$last" ]; then
      jq -c --argjson ms "$now" '{ms: $ms} + .' <<<"$state"
      last=$state
    fi
    sleep 0.1
  done | jq -sc .
}
# Leave no worker and no staged item of long.mkv behind.
drop_long_job() {
  if ! no_worker; then
    post cancel-worker-item "$(cancel_body)" >/dev/null
    wait_for 60 "Tdarr worker is gone" no_worker
  fi
  wait_for 30 "Tdarr cancelled item is settled" nothing_staged || clear_staged
}
nothing_staged() { [ -z "$(staged_long)" ]; }
clear_staged() { crud StagedJSONDB removeOne "$(staged_long | jq -r ._id)" >/dev/null; }
# The oldest version sometimes does not find the plugins of a flow, and then never starts the file. So this tries again.
start_long_encode() { # FACT
  local try
  for try in 1 2 3; do
    set_file long '{"TranscodeDecisionMaker": "Queued"}'
    pause_node false
    if wait_for 90 "Tdarr long encode for $1, try $try" worker_encodes; then return 0; fi
    log "Tdarr did not start long.mkv: $(state_of_long)"
    pause_node true
    drop_long_job
    set_file long '{"TranscodeDecisionMaker": "Not required"}'
  done
  return 1
}
# One full round: encode, pause the node, cancel, maybe queue again, then resume the node and see if the file starts again.
cancel_round() { # FACT AUTO_ACCEPT REQUEUE_AFTER_MS|never [file|staging]
  local changes restarts=true staged
  set_global "{\"autoAcceptTranscodes\": $2}"
  start_long_encode "$1"
  if [ ! -f "$RAW/tdarr/nodes-busy.json" ]; then
    rec tdarr nodes-busy.json GET /api/v2/get-nodes
    rec_post staged-busy.json cruddb '{"collection": "StagedJSONDB", "mode": "getAll"}'
    fact tdarr state_while_encoding "$(state_of_long)"
    pause_node true
    fact tdarr worker_survives_pause "$(sleep 5; no_worker && echo false || echo true)"
    rec_post cancel.txt cancel-worker-item "$(cancel_body)"
  else
    pause_node true
    post cancel-worker-item "$(cancel_body)" >/dev/null
  fi
  changes=$(timeline 30 "$3" "${4:-file}")
  staged=$(staged_long)
  [ -f "$RAW/tdarr/file-after-cancel.json" ] ||
    rec_post file-after-cancel.json cruddb '{"collection": "FileJSONDB", "mode": "getById", "docID": "/media/tdarr/long.mkv"}'
  pause_node false
  wait_for 40 "Tdarr starts the file again after $1" worker_encodes || restarts=false
  pause_node true
  fact tdarr "$1" "$(jq -nc --argjson changes "$changes" --argjson restarts "$restarts" --argjson staged "${staged:-null}" \
    '{changes: $changes, starts_again_when_the_node_resumes: $restarts, staged_item: ($staged | if . then {_id, status, handling, nodeID, job, inLimbo, log_start: (.stagedLog // "" | .[0:200])} else null end)}')"
  drop_long_job
}
cancel_round cancel_and_no_requeue true never
cancel_round cancel_and_queue_the_file_at_once true 0 file
cancel_round cancel_and_queue_the_file_after_10s true 10000 file
cancel_round cancel_and_reset_the_staged_item_at_once true 0 staging
cancel_round cancel_and_reset_the_staged_item_after_10s true 10000 staging
cancel_round cancel_and_no_requeue_without_auto_accept false never
# The same with a flow, where Tdarr handles a cancelled job in another way.
crud FlowsJSONDB insert lab-flow "$(cat "$E2E_DIR/tdarr/flow.json")" >/dev/null
crud LibrarySettingsJSONDB update lab-library "$(jq -c '{flowId: "lab-flow", decisionMaker: (.decisionMaker + {settingsPlugin: false, settingsFlows: true})}' "$E2E_DIR/tdarr/library.json")" >/dev/null
rec_post flows.json cruddb '{"collection": "FlowsJSONDB", "mode": "getAll"}'
cancel_round flow_cancel_and_no_requeue true never
cancel_round flow_cancel_and_queue_the_file_at_once true 0 file
cancel_round flow_cancel_and_queue_the_file_after_10s true 10000 file
cancel_round flow_cancel_and_reset_the_staged_item_at_once true 0 staging
set_global '{"autoAcceptTranscodes": true}'
set_file long '{"TranscodeDecisionMaker": "Not required"}'
rec_post cancel-unknown-worker.txt cancel-worker-item "{\"nodeID\": \"$node\", \"workerID\": \"no-such-worker\", \"cause\": \"user\"}"

rec_post files.json cruddb '{"collection": "FileJSONDB", "mode": "getAll"}'
rec_post statistics.json cruddb '{"collection": "StatisticsJSONDB", "mode": "getAll"}'
table() { jq -nc --argjson opts "$1" --argjson filters "${2:-[]}" '{start: 0, pageSize: 20, filters: $filters, sorts: [], opts: $opts}'; }
for number in 1 2 3; do rec_post "status-table$number.json" client/status-tables "$(table "{\"table\": \"table$number\"}")"; done
rec_post jobs.json client/jobs "$(table '{}')"
rec_post jobs-failed.json client/jobs "$(table '{}' '[{"id": "status", "value": "Transcode error"}]')"
rec_post staged.json cruddb '{"collection": "StagedJSONDB", "mode": "getAll"}'
rec_post jobs-db.json cruddb '{"collection": "JobsJSONDB", "mode": "getAll"}'
rec_post pies.json stats/get-pies '{"libraryId": ""}'
rec_post space-saved.json stats/get-space-saved '{"libraryId": "", "timeframe": "24h"}'
footprint=$(crud FileJSONDB getById /media/tdarr/broken.mkv | jq -r .footprintId)
rec_post reports-of-file.json list-footprintId-reports "{\"footprintId\": \"$footprint\"}"
# A report is named footprintId()version()type()jobId()start.txt
report=$(jq -r '.[0] // ""' "$RAW/tdarr/reports-of-file.json")
rec_post job-report.json read-job-file "$(jq -nc --arg name "$report" '$name | split("()") as $part | {footprintId: $part[0], jobId: $part[3], jobFileId: $name}')"
rec_post read-job-file-unknown.json read-job-file '{"footprintId": "none", "jobId": "none", "jobFileId": "none"}'

# Which calls work without a key, when there is a login?
fact tdarr status_without_key "$(while read -r method path body; do
  code=$(curl -s -m 20 -o /dev/null -w '%{http_code}' -X "$method" "${json_type[@]}" ${body:+--data "$body"} "$TDARR/api/v2/$path")
  jq -nc --arg call "$method $path" --argjson code "$code" '{($call): $code}'
done <<'LIST' | jq -s add
GET status
GET get-nodes
GET get-server-log
GET auth-status
GET public/api-docs
GET download-plugins
POST cruddb {"data": {"collection": "FileJSONDB", "mode": "getAll"}}
POST client/jobs {"data": {"start": 0, "pageSize": 1, "filters": [], "sorts": [], "opts": {}}}
POST get-time-now {}
POST get-res-stats {}
POST stats/get-pies {"data": {"libraryId": ""}}
POST cancel-worker-item {"data": {"nodeID": "none", "workerID": "none", "cause": "user"}}
POST update-node {"data": {"nodeID": "none", "nodeUpdates": {}}}
LIST
)"
rec tdarr time-now.json POST /api/v2/get-time-now "${json_type[@]}" --data '{}'
rec tdarr server-log.txt GET /api/v2/get-server-log
tail -n 40 "$RAW/tdarr/server-log.txt" >"$WORK/tail.txt" && mv "$WORK/tail.txt" "$RAW/tdarr/server-log.txt"
fact tdarr utc_now "\"$(date -u +%FT%TZ)\""
