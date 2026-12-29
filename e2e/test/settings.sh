# shellcheck shell=bash
# shellcheck disable=SC2154,SC2034 # test.sh sources this file after lib.sh
# shellcheck disable=SC2016 # jq filters
# shellcheck disable=SC2317 # functions for until_true
# Settings as code: export, changes by hand, diff, apply, and then the same files on a fresh, empty stack.
v3=/api/v3
FILES=$TEST/settings
arr() { http "$1" GET "$v3/$2"; }
item() { arr "$1" "$2" | jq -ce --arg name "$3" '.[] | select(.name == $name)'; }
put_item() { http "$1" PUT "$v3/$2/$(jq .id <<<"$3")" "$3" >/dev/null; }
crud() { # COLLECTION MODE [ID [OBJECT]]
  http tdarr POST /api/v2/cruddb "$(jq -nc --arg collection "$1" --arg mode "$2" --arg id "${3:-}" --argjson obj "${4:-null}" \
    '{data: ({collection: $collection, mode: $mode, docID: $id, obj: $obj} | with_entries(select(.value != null and .value != "")))}')"
}
rpc() { # BODY
  local session
  session=$(curl -sS -D - -o /dev/null -H "@$WORK/headers/transmission" "$TRANSMISSION" | tr -d '\r' | sed -n 's/^X-Transmission-Session-Id: //Ip')
  curl -sS -H "@$WORK/headers/transmission" -H "X-Transmission-Session-Id: $session" "${json_type[@]}" --data "$1" "$TRANSMISSION"
}
jackett() { # METHOD PATH [JSON]: the management API, with the cookie of the login
  printf '%s' "${3:-}" | curl -sS --fail-with-body -b "$WORK/jackett.cookies" -X "$1" "${json_type[@]}" ${3:+--data-binary @-} "$JACKETT/api/v2.0/$2"
}
jackett_answers() { jackett GET server/config | jq -e .app_version; }
jackett_server() { # FILTER: changes the server settings
  jackett POST server/config "$(jackett GET server/config | jq -c "$1")" >/dev/null
  # Jackett restarts for some settings, right after its answer.
  sleep 2
  wait_for 60 "Jackett is back" jackett_answers
}
jackett_indexer() { # ID FILTER
  jackett POST "indexers/$1/config" "$(jackett GET "indexers/$1/config" | jq -c "$2")" >/dev/null
}
sitelink() { jackett GET indexers/mediactl-lab-public/config | jq -r '.[] | select(.id == "sitelink") | .value'; }
tdarr_library() { crud LibrarySettingsJSONDB getById lab-library; }
plex_name() { http plex GET /:/prefs | jq -r '.MediaContainer.Setting[] | select(.id == "FriendlyName") | .value'; }

lab_script() {
  printf '#!/bin/sh\nexit 0\n' >"$WORK/radarr/lab.sh"
  chmod 755 "$WORK/radarr/lab.sh"
}

setup() {
  connect_mediactl
  # The names that the apps use among themselves. Only with them can apply fill in a login.
  sed -i -e '/^\[services\.transmission\]/a also_known_as = ["http://transmission:9091"]' \
    -e '/^\[services\.jackett\]/a also_known_as = ["http://jackett:9117"]' "$CONFIG"
  run 0 doctor
  jackett_indexer mediactl-lab-public '.'
  jackett_server '.flaresolverrurl = "http://flaresolverr:8191"'
  lab_script
  http radarr POST $v3/notification '{"name": "Lab script", "implementation": "CustomScript", "configContract": "CustomScriptSettings",
    "onGrab": true, "tags": [], "fields": [{"name": "path", "value": "/config/lab.sh"}]}' >/dev/null
}

export_all() {
  look 0 config export --dir "$FILES"
  check "six services are exported" '[.services[] | select(.problem == null) | .service] | sort == ["jackett", "plex", "radarr", "sonarr", "tdarr", "transmission"]'
  run 0 config export --dir "$FILES"
  check "a second export changes nothing" 'all(.items[]; .changed | not)'
  app "the key of an indexer is a marker" '[.[] | select(.name == "Lab") | .. | objects | select(.secret? == true)] | length > 0' <"$FILES/radarr/indexer.json"
  app "the sitelink of an indexer is no secret" '.sitelink == "http://indexer/"' <"$FILES/jackett/indexers/mediactl-lab-public.json"
  app "the login of an indexer is a marker" '.password == {secret: true} and .passkey == {secret: true} and .username == {secret: true}' <"$FILES/jackett/indexers/mediactl-lab.json"
  jq -e 'has("allowedNetworks") | not' "$FILES/plex/prefs.json" >/dev/null || fail "allowedNetworks is in the export"
  look 0 config diff --dir "$FILES"
  check "nothing differs after an export" '.total == 0'
}

changed_by_hand() {
  http radarr PUT "$v3/config/naming/1" "$(arr radarr config/naming | jq -c '.renameMovies |= not')" >/dev/null
  put_item radarr indexer "$(item radarr indexer Lab | jq -c '.priority = 40')"
  http radarr DELETE "$v3/customformat/$(item radarr customformat Lab | jq .id)" >/dev/null
  put_item radarr qualityprofile "$(item radarr qualityprofile 'HD - 720p/1080p' | jq -c '.upgradeAllowed |= not')"
  put_item sonarr releaseprofile "$(item sonarr releaseprofile Lab | jq -c '.ignored = ["TS"]')"
  put_item sonarr downloadclient "$(item sonarr downloadclient Transmission | jq -c '.priority = 7')"
  rpc '{"method": "session-set", "arguments": {"speed-limit-down": 77, "speed-limit-down-enabled": true}}' >/dev/null
  curl -sS -o /dev/null --fail -X PUT "$PLEX/:/prefs?FriendlyName=changed-by-hand"
  crud LibrarySettingsJSONDB update lab-library '{"holdFor": 60, "preset": "-changed-by-hand"}' >/dev/null
  jackett_server '.cache_ttl = 60'
  jackett_indexer mediactl-lab-public 'map(if .id == "sitelink" then .value = "http://indexer-mirror/" else . end)'
  same "Jackett has the other address" http://indexer-mirror/ "$(sitelink)"
}

diff_and_apply() {
  look 21 config diff --dir "$FILES"
  check "diff has every change" '[.items[] | "\(.service) \(.action) \(.area) \(.item)"] as $found | $expected - $found == []' --argjson expected '[
    "radarr update indexer Lab", "radarr create customformat Lab", "radarr update qualityprofile HD - 720p/1080p",
    "sonarr update releaseprofile Lab", "sonarr update downloadclient Transmission", "transmission update session session",
    "plex update prefs FriendlyName", "tdarr update libraries lab-library", "jackett update server server",
    "jackett update indexers/mediactl-lab-public mediactl-lab-public"]'
  check "diff has the change of the names" 'any(.items[]; .area == "config-naming" and .fields == ["renameMovies"])'
  check "diff has nothing else" '.total == 12'
  check "diff shows no value" 'tostring | (contains("changed-by-hand") or contains("indexer-mirror")) | not'
  check "the preset runs a program" '[.items[] | select(.runs_program) | .fields[]] == ["preset"]'
  refuse input_required config apply --dir "$FILES"
  [ "$(plex_name)" = changed-by-hand ] || fail "apply without --yes changed something"
  run 12 config apply --dir "$FILES" --yes
  check "only the preset is left" '[.items[] | select(.changed | not) | [.service, .fields[], .reason]] == [["tdarr", "preset", "runs_program"]]'
  tdarr_library | app "Tdarr keeps the preset without --allow-scripts" '.preset == "-changed-by-hand" and .holdFor == 3600'
  run 0 config apply --dir "$FILES" --yes --allow-scripts
  tdarr_library | app "Tdarr has the old preset" '.preset == ""'
  arr radarr config/naming | app "Radarr has the old names" '.renameMovies == $old' --argjson old "$(jq 'if type == "array" then .[0] else . end | .renameMovies' "$FILES/radarr/config-naming.json")"
  item radarr indexer Lab | app "Radarr has the old priority" '.priority == 25'
  item radarr customformat Lab | app "Radarr has the custom format again" '.specifications[0].name == "Lab group"'
  item sonarr releaseprofile Lab | app "Sonarr has the old release profile" '.ignored == ["CAM"]'
  item sonarr downloadclient Transmission | app "Sonarr has the old priority" '.priority == 1'
  rpc '{"method": "session-get"}' | app "Transmission has the old speed" '.arguments["speed-limit-down"] != 77 and (.arguments["speed-limit-down-enabled"] | not)'
  same "Plex has the old name" lab "$(plex_name)"
  jackett GET server/config | app "Jackett has the old time" '.cache_ttl != 60'
  same "Jackett has the old address" http://indexer/ "$(sitelink)"
  http sonarr POST $v3/downloadclient/testall | app "Sonarr still has the login of Transmission" 'all(.[]; .isValid)'
  http radarr POST $v3/indexer/testall | app "Radarr still has the keys of its indexers" 'length == 2 and all(.[]; .isValid)'
  run 0 config diff --dir "$FILES"
  check "nothing differs after apply" '.total == 0'
  run 0 config export --dir "$TEST/settings-after"
  diff -r "$FILES" "$TEST/settings-after" >"$TEST/diff.txt" || fail "a new export is not the same" "$(cat "$TEST/diff.txt")"
}

programs() {
  http radarr DELETE "$v3/notification/$(item radarr notification 'Lab script' | jq .id)" >/dev/null
  run 21 config diff --dir "$FILES" --service radarr
  check "diff says that the connection runs a program" '.items | length == 1 and .[0].runs_program and .[0].action == "create"'
  run 12 config apply --dir "$FILES" --service radarr --yes
  check "apply leaves it out" '.items[0].reason == "runs_program" and (.changed | not)'
  arr radarr notification | app "Radarr has no script" '. == []'
  # The same word with a soft hyphen in it, which the parser of the app could ignore.
  cp -a "$FILES" "$TEST/settings-hidden"
  jq '(.. | strings | select(. == "CustomScript")) = "CustomScr\u00adipt"' "$FILES/radarr/notification.json" >"$TEST/settings-hidden/radarr/notification.json"
  grep -q "$(printf 'CustomScr\u00adipt')" "$TEST/settings-hidden/radarr/notification.json" || fail "the file has no soft hyphen"
  refuse usage config diff --dir "$TEST/settings-hidden" --service radarr
  refuse usage config apply --dir "$TEST/settings-hidden" --service radarr --yes
  arr radarr notification | app "Radarr still has no script" '. == []'
  run 0 config apply --dir "$FILES" --service radarr --yes --allow-scripts
  item radarr notification 'Lab script' | app "with --allow-scripts it is there" '.implementation == "CustomScript" and .onGrab'
}

plex_pref() { http plex GET /:/prefs | jq -r --arg id "$1" '.MediaContainer.Setting[] | select(.id == $id) | .value'; }

access() {
  local other=https://other.example:443
  http plex GET /:/prefs | jq -c --argjson names '[
    "allowMediaDeletion", "ButlerDatabaseBackupPath", "customCertificateDomain", "customCertificateKey", "customCertificatePath", "customConnections",
    "DisableTLSv1_0", "DlnaEnabled", "LanNetworksBandwidth", "RelayEnabled", "secureConnections", "TreatWanIpAsLocal", "WebHooksEnabled"]' \
    '.MediaContainer.Setting | {missing: ($names - map(.id)), hidden: (map(select(.hidden) | .id) as $hidden | $names - ($names - $hidden))}' |
    app "Plex shows the preferences that change the access, without an account all but three" \
      '. == {missing: ["LanNetworksBandwidth", "secureConnections", "TreatWanIpAsLocal"], hidden: []}'
  curl -sS -o /dev/null --fail -X PUT -G "$PLEX/:/prefs" --data-urlencode "customConnections=$other"
  jackett_server '.cors |= not'
  run 21 config diff --dir "$FILES"
  check "diff marks what changes the access" '[.items[] | [.service, .fields[], .changes_access]] == [["plex", "customConnections", true], ["jackett", "cors", true]]'
  run 12 config apply --dir "$FILES" --yes --allow-scripts
  check "apply leaves it out" 'all(.items[]; .reason == "changes_access" and .changed == false) and .changed == false'
  same "Plex still sends its clients to the other address" "$other" "$(plex_pref customConnections)"
  run 0 config apply --dir "$FILES" --yes --allow-access
  same "with --allow-access Plex has no other address" "" "$(plex_pref customConnections)"
  jackett GET server/config | app "with --allow-access Jackett has the old value" '.cors == $old' --argjson old "$(jq .cors "$FILES/jackett/server.json")"
}

processing_stays_off() {
  crud LibrarySettingsJSONDB update lab-library '{"processLibrary": false, "processTranscodes": false}' >/dev/null
  run 0 config diff --dir "$FILES" --service tdarr
  check "diff says that the processing stays off" '.total == 0 and any(.warnings[]; contains("processLibrary") and contains("stays off"))'
  run 0 config apply --dir "$FILES" --service tdarr --yes --allow-scripts
  tdarr_library | app "apply does not turn it on" '.processLibrary == false and .processTranscodes == false'
  crud LibrarySettingsJSONDB update lab-library '{"processLibrary": true, "processTranscodes": true}' >/dev/null
}

plain_secret() {
  cp -a "$FILES" "$TEST/settings-plain"
  jq '.password = "typed-by-hand"' "$FILES/jackett/indexers/mediactl-lab.json" >"$TEST/settings-plain/jackett/indexers/mediactl-lab.json"
  refuse usage config apply --dir "$TEST/settings-plain" --yes
  [[ "$(cat "$ERR")" != *typed-by-hand* ]] || fail "the error repeats the secret"
}

# Runs outside of a part, because the next parts need the new addresses.
fresh_stack() {
  log "=== a fresh stack"
  compose down >/dev/null 2>&1
  export E2E_WORK=$E2E_DIR/.work/fresh
  "$E2E_DIR/up.sh"
  WORK=$E2E_WORK/$E2E_VERSION
  load_secrets
  SECRET_FILES+=("$WORK/secrets.env")
}

fresh_setup() {
  # Nobody has set a password in the new Jackett yet.
  secrets_json | jq 'del(."jackett.admin_password")' >"$TEST/secrets.json"
  run 0 secret rm jackett.admin_password
  STDIN=$TEST/secrets.json refuse conflict init --yes --secrets-stdin
  STDIN=$TEST/secrets.json run 0 init --yes --secrets-stdin --replace
  check "init works with the fresh stack" '.ready'
  jackett_login "$WORK/jackett.cookies" "" || fail "Jackett gives no session"
  arr radarr indexer | app "Radarr is empty" '. == []'
  arr sonarr rootfolder | app "Sonarr is empty" '. == []'
  crud LibrarySettingsJSONDB getAll | app "Tdarr is empty" '. == []'
  lab_script
}

# Plex answers before it can create a library, and says so. Then nothing is changed, and a person tries again.
plex_applies() {
  invoke config apply --dir "$FILES" --service plex --yes --allow-access
  [ "$CODE" = 0 ] || { grep -q 'still starting up' "$OUT" "$ERR" || fail "apply to Plex ended with $CODE" "$(last_output)"; return 1; }
}

fresh_apply() {
  look 21 config diff --dir "$FILES"
  check "everything is new" '[.items[] | select(.action == "create")] | length > 10'
  until_true 300 "Plex takes its settings" plex_applies
  invoke config apply --dir "$FILES" --yes --allow-scripts --allow-access
  [ "$CODE" = 12 ] || fail "apply to a fresh stack ended with $CODE" "$(last_output)"
  check "no item failed for another reason than a missing secret or a failed test" \
    '[.items[] | select(.changed | not) | select(.reason | IN("secret_needed", "stored_credentials") | not)] == []'
  check "apply says that Radarr needs a restart" '[.items[] | select(.reason == "test_failed" and any(.warnings[]; contains("restart Radarr"))) | .service] == ["radarr"]'
  log "not applied: $(jq -c '[.items[] | select(.changed == false or .reason != null) | "\(.service) \(.area) \(.item): \(.reason)"]' "$OUT")"
  for name in radarr sonarr; do
    arr $name rootfolder | app "$name has its root folder" 'length == 1'
    arr $name downloadclient | app "$name has Transmission" 'length == 1 and .[0].enable'
    http $name POST $v3/downloadclient/testall | app "$name has the login of Transmission" 'length == 1 and all(.[]; .isValid)'
    arr $name indexer | app "$name has only the indexer whose key mediactl knows" '[.[].name] == ["Lab through Jackett"]'
    arr $name customformat | app "$name has the custom format" 'any(.[]; .name == "Lab")'
  done
  http plex GET /library/sections | app "Plex has the library" '[.MediaContainer.Directory[].title] == ["Lab Films"]'
  tdarr_library | app "Tdarr has the library, and does not process it" '.name == "Lab Encodes" and .processLibrary == false and .processTranscodes == false and .processHealthChecks == false'
  jackett_login "$WORK/jackett.cookies" "" || fail "Jackett gives no session after its restart"
  jackett GET server/config | app "Jackett has the address of FlareSolverr" '.flaresolverrurl == "http://flaresolverr:8191"'
  same "Jackett has the public indexer" http://indexer/ "$(sitelink)"
}

fresh_rest() {
  look 21 config diff --dir "$FILES"
  log "left: $(jq -c '[.items[] | "\(.service) \(.action) \(.area) \(.item) \(.fields) \(.reason)"]' "$OUT")"
  # The login of the tracker is only in Jackett, so a person has to give it.
  jackett_indexer mediactl-lab 'map(if .id == "username" then .value = "lab-tracker-user" elif .id == "password" then .value = "lab-tracker-password"
    elif .id == "passkey" then .value = "lab-tracker-passkey" else . end)'
  # Radarr remembers what it saw at the failed test until it restarts. See docs/app-notes.md.
  compose restart radarr >/dev/null 2>&1
  wait_for 90 "Radarr is back" arr radarr system/status
  invoke config apply --dir "$FILES" --yes --allow-scripts --allow-access
  check "the indexers that use Jackett work now" '[.items[] | select(.item == "Lab through Jackett") | [.service, .changed, .problem.message]] == [["radarr", true, null], ["sonarr", true, null]]'
  for name in radarr sonarr; do
    http $name POST $v3/indexer/testall | app "$name searches through Jackett" 'length == 1 and all(.[]; .isValid)'
    arr $name indexer | app "the indexer of $name is on" 'all(.[]; .enableAutomaticSearch and .enableInteractiveSearch)'
  done
  look 21 config diff --dir "$FILES"
  check "only what needs a secret is left" '[.items[] | "\(.service) \(.area) \(.item) \(.reason)"] | sort == ["jackett server server secret_needed", "radarr indexer Lab secret_needed", "sonarr indexer Lab secret_needed"]'
}

part "setup" setup
part "export" export_all
part "changes by hand" changed_by_hand
part "diff and apply" diff_and_apply
part "settings that run a program" programs
part "settings that change the access" access
part "processing in Tdarr" processing_stays_off
part "a secret in a file" plain_secret
fresh_stack
part "fresh stack, setup" fresh_setup
part "fresh stack, apply" fresh_apply
part "fresh stack, the rest" fresh_rest
