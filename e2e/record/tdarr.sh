# shellcheck shell=bash disable=SC2154 # record.sh sources this file and sets its variables
# get, crud and post print the answer. rec saves it.
data() { jq -nc --argjson data "$1" '{data: $data}'; }
post() { http tdarr POST "/api/v2/$1" "$(data "$2")"; }
crud() { post cruddb "$(jq -nc --arg collection "$1" --arg mode "$2" --arg id "${3:-}" --argjson obj "${4:-null}" \
  '{collection: $collection, mode: $mode, docID: $id, obj: $obj} | with_entries(select(.value != null and .value != ""))')"; }
rec_post() { rec tdarr "$1" POST "/api/v2/$2" "${json_type[@]}" --data-binary "$(data "$3")"; }
file_status() { crud FileJSONDB getById "/media/tdarr/$1.mkv" | jq -r '.TranscodeDecisionMaker'; }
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
rec tdarr api-docs.txt GET /api/v2/public/api-docs
rec tdarr nodes-idle.json GET /api/v2/get-nodes
rec_post settings-global.json cruddb '{"collection": "SettingsGlobalJSONDB", "mode": "getAll"}'
rec_post libraries.json cruddb '{"collection": "LibrarySettingsJSONDB", "mode": "getAll"}'
rec_post crud-unknown-id.json cruddb '{"collection": "FileJSONDB", "mode": "getById", "docID": "/no/such/file.mkv"}'
rec_post crud-unknown-collection.json cruddb '{"collection": "NoSuchJSONDB", "mode": "getAll"}'

# Pause and resume: one node, then the global switch.
fact tdarr paused_at_start "$(node_paused)"
set_file long '{"TranscodeDecisionMaker": "Not required"}'
fact tdarr long_after_skip "\"$(file_status long)\""
rec_post node-resume.txt update-node "{\"nodeID\": \"$node\", \"nodeUpdates\": {\"nodePaused\": false}}"
fact tdarr node_paused_after_resume "$(node_paused)"
rec_post node-update-unknown.txt update-node '{"nodeID": "no-such-node", "nodeUpdates": {"nodePaused": true}}'
settled() { case "$(file_status "$1")" in "$2") true ;; *) false ;; esac; }
wait_for 180 "Tdarr quick encode" settled quick "Transcode success" || true
wait_for 120 "Tdarr broken encode" settled broken "Transcode error" || true
fact tdarr status_quick_and_broken "$(jq -n --arg quick "$(file_status quick)" --arg broken "$(file_status broken)" '$ARGS.named')"
rec_post global-pause.txt cruddb '{"collection": "SettingsGlobalJSONDB", "mode": "update", "docID": "globalsettings", "obj": {"pauseAllNodes": true}}'
fact tdarr global_and_node_after_global_pause "$(jq -n --argjson global "$(crud SettingsGlobalJSONDB getById globalsettings | jq .pauseAllNodes)" --argjson node "$(node_paused)" '$ARGS.named')"
set_file long '{"TranscodeDecisionMaker": "Queued"}'
sleep 15
fact tdarr worker_while_globally_paused "$(worker | jq -c . || true)$([ -n "$(worker)" ] || echo null)"
crud SettingsGlobalJSONDB update globalsettings '{"pauseAllNodes": false}' >/dev/null

# Cancel. The question: does the cancelled worker report its error after the file was queued again?
timeline() { # FACT SECONDS REQUEUE_AFTER_MS|never
  local start status last="" requeued=false now changes=()
  start=$(now_ms)
  while now=$(($(now_ms) - start)) && [ "$now" -lt $(($2 * 1000)) ]; do
    if [ "$requeued" = false ] && [ "$3" != never ] && [ "$now" -ge "$3" ]; then
      set_file long '{"TranscodeDecisionMaker": "Queued"}'
      requeued=true
      changes+=("{\"ms\": $now, \"event\": \"queued again\"}")
    fi
    status=$(file_status long)
    if [ "$status" != "$last" ]; then
      changes+=("{\"ms\": $now, \"status\": \"$status\"}")
      last=$status
    fi
    sleep 0.1
  done
  fact tdarr "$1" "$(printf '%s\n' "${changes[@]}" | jq -sc .)"
}
cancel_worker() { post cancel-worker-item "$(worker | jq -c --arg node "$node" '{nodeID: $node, workerID: .key, cause: "user"}')"; }
wait_for 120 "Tdarr long encode" worker_encodes
rec tdarr nodes-busy.json GET /api/v2/get-nodes
fact tdarr file_status_while_encoding "\"$(file_status long)\""
pause_node true
fact tdarr worker_survives_pause "$(sleep 5; [ -n "$(worker)" ] && echo true || echo false)"
rec_post cancel.txt cancel-worker-item "$(worker | jq -c --arg node "$node" '{nodeID: $node, workerID: .key, cause: "user"}')"
timeline cancel_then_queue_at_once 45 0
rec_post file-after-cancel.json cruddb '{"collection": "FileJSONDB", "mode": "getById", "docID": "/media/tdarr/long.mkv"}'
set_file long '{"TranscodeDecisionMaker": "Queued"}'
timeline queued_a_second_time 15 never
rec_post cancel-unknown-worker.txt cancel-worker-item "{\"nodeID\": \"$node\", \"workerID\": \"no-such-worker\", \"cause\": \"user\"}"
pause_node false
wait_for 120 "Tdarr long encode again" worker_encodes
pause_node true
cancel_worker >/dev/null
timeline cancel_without_requeue 45 never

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
report=$(jq -c 'if type == "array" then .[0] else . end' "$RAW/tdarr/reports-of-file.json" 2>/dev/null || echo null)
fact tdarr first_report "${report:-null}"
job=$(jq -c '.array[0] // empty' "$RAW/tdarr/jobs-failed.json" 2>/dev/null || true)
fact tdarr first_failed_job "${job:-null}"
if [ -n "$job" ]; then
  rec_post job-report.json read-job-file "$(jq -c '{footprintId, jobId: (.job.jobId // .jobId // ._id), jobFileId: (.job.fileId // .jobFileId // .fileId // "")}' <<<"$job")"
fi
rec tdarr server-log.txt GET /api/v2/get-server-log
tail -n 40 "$RAW/tdarr/server-log.txt" >"$WORK/tail.txt" && mv "$WORK/tail.txt" "$RAW/tdarr/server-log.txt"
fact tdarr utc_now "\"$(date -u +%FT%TZ)\""
