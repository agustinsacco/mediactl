# App notes

What the apps really do, checked against real containers. The lab in `e2e/` produced every fact here, unless the text says otherwise.

- **oldest** and **latest** are the versions in the table below. "Both" means that the two gave the same answer.
- A name such as `queue.json` is a fixture in `tests/fixtures/<app>/<version>/`. `index.json` there holds the method, path, status and time of each call. `facts.json` holds observations that are not one answer.
- **Source** means that the fact was read in the app's source code and not seen in a run.
- The containers run in the zone `Asia/Kolkata` (UTC+05:30), so local time never looks like UTC.

## Versions

| App | oldest | latest |
|---|---|---|
| Radarr | 5.0.3.8127 | 7.1.2.11103 |
| Sonarr | 4.0.0.748 | 4.0.20.3014 |
| Transmission | 3.00 | 4.1.5 |
| Jackett | 0.21.1594 | 0.25.295 |
| FlareSolverr | 3.3.13 | 3.5.2 |
| Plex | 1.32.8.7639 | 1.43.6.11212 |
| Tdarr, server and node | 2.17.01 | 3.14.00 |

"Oldest" is a stack that was last updated in January 2024. Sonarr sets the date: 4.0.0.748 was released on 31 December 2023, when version 4 became the stable one. The other apps are the versions of that time. Transmission 3.00 is from 2020, but Debian 12 still ships it, so it is in wide use.

## Radarr and Sonarr

### Access

- No key and a wrong key give the same answer: 401 with an **empty body** (both, `no-key.txt`, `wrong-key.txt`).
- `GET /ping` works without a key and answers `{"status": "OK"}` (both).
- `GET /` without a session redirects with 302 to `/login`. Radarr oldest writes `ReturnUrl`, the others `returnUrl` (`login-redirect.txt`).
- An unknown API path is 404 with an empty body. An unknown ID is 404 with `{"message": "NotFound"}` (both).

### Time

- **Log files are in the container's local time**, with no zone in the line (both, `facts.json` `log_times`).
- **`/api/v3/log` is in UTC**, with a `Z` (both).
- A stack trace follows its line without a time of its own (`log-file-tail.txt`).

### Secrets and the mask

- Every field of every indexer, download client and connection schema has `privacy` (both). The values are `normal`, `apiKey`, `password` and `userName`.
- `apiKey` and `password` fields read as `********`. `userName` fields are **not** masked (both).
- A PUT that sends the mask back keeps the real value. The app's own test still passes after it (both).
- A create that sends the mask does not work: 400 `Invalid API Key` (both, `indexer-create-with-mask.json`).

### Saving an indexer or client whose test fails

| Request | Answer, both versions |
|---|---|
| Create, enabled | 400 with a list: `[{"propertyName": "ApiKey", "errorMessage": "Invalid API Key", ...}]` |
| Create, enabled, `?forceSave=true` | 400. `forceSave` does **not** help on create |
| Create with all three `enable...` flags `false` | 201, saved |
| Update that enables it | 400 |
| Update that enables it, `?forceSave=true` | 202, saved |
| Download client update with a wrong password | 400 `Authentication failure` |

`POST /indexer/testall` answers **400** when one indexer fails, and the body is still the full list with `isValid` for each (`indexer-testall-one-fails.json`). It skips disabled indexers (source).

**Radarr remembers a failed look at a Torznab indexer until it restarts** (both). When Jackett did not have the indexer yet, the test fails. Later Jackett has it, and Radarr still says "This indexer does not support any of the selected categories!". It keeps the empty list of categories for 7 days in memory. Sonarr does not check the categories, so there the second test passes. What helps: restart Radarr, then run `config apply` again.

### Adding

- `GET /api/v3/movie/lookup/tmdb` with an ID that TMDB does not have gives **500**, not 404 (Radarr, both). The message has the words `Movie with tmdbId 999999999 was not found`.
- An item that exists: 400. `errorCode` is `MovieExistsValidator` or `SeriesExistsValidator`, and the text is "This movie has already been added" or "This series has already been added" (both).
- A bad profile ID: 400 on `QualityProfileId`. `errorCode` is `ProfileExistsValidator` in Radarr oldest and `QualityProfileExistsValidator` in the others.
- **An unknown root folder: oldest accepts it with 201 and adds the item.** Latest answers 400 "Root folder '...' does not exist". So a client must check the root folder itself.

### Releases and grabs

- **A release can be grabbed for 30 minutes after the search.** A grab worked after 29 minutes and gave 404 after 31, in both apps and both versions (`e2e/expiry.sh`).
- A release that is gone: 404 `Couldn't find requested release in cache, try searching again` (both).
- A torrent that the client refuses: **500**. The message is the client's own: "invalid or corrupt torrent file" (Transmission 3.00), "unrecognized info" (4.1.5).
- A download link that answers with a web page: 500 "Invalid torrent file specified" (both).
- The client is down: 500 "Resource temporarily unavailable (transmission:9091)" (both).
- So a 500 on a grab is often a clear refusal with a useful `message`, not a crash. `description` holds a stack trace.
- `rejections` is a list of texts. `downloadUrl` can hold the Jackett API key in its query, so it is a secret (`releases.json`).

### Queue

| Case | `status` | `trackedDownloadStatus` | `trackedDownloadState` |
|---|---|---|---|
| Downloading | `downloading` | `ok` | `downloading` |
| No source, stalled | `downloading` | `ok` | `downloading` |
| Downloaded, refused as a sample | `completed` | `warning` | `importPending` |

- A stalled torrent looks healthy here. Only Transmission shows that it has no peers.
- **A torrent without metadata has the size 0** and the status `queued`, whatever Transmission does with it (source of Radarr 7.1.2 and Sonarr 4.0.20, and seen on a real 4.1.5). So `queued` does not mean that it waits for a slot. Radarr 5.0.3 leaves such a torrent out of its queue.
- A torrent that is stopped in Transmission before its end is `downloading` here (source).
- The reasons are in `statusMessages`. Oldest puts a first entry with an empty `messages` list before them, so read every entry.
- Not seen in a run, from source: the status `error`, and the states `importing`, `imported`, `failedPending`, `failed`, `ignored`. Newer Radarr versions also have `importBlocked`, which 5.0.3 does not know.
- `DELETE /queue/<id>?removeFromClient=true&blocklist=true`: 200 with an **empty body**, a `downloadFailed` event ("Manually marked as failed") and a blocklist entry (both).
- The same with both options `false`: 200, and a `downloadIgnored` event.
- **"Manually marked as failed" always comes from a request to the API** (source, all four versions): the removal with `blocklist=true`, and `POST /history/failed/<id>`. A failure that the app finds itself says "Failed download detected", "Encrypted download detected", or the words of the download client.

### Import by hand

From the source of the four versions:

- `GET /manualimport?downloadId=<id>` lists the video files with target, quality, languages and rejections. It leaves out files that the library already has, unless `filterExistingFiles=false`. A file without a known target has no `movie`, or no `episodes`. The `id` is a hash of the path. `indexerFlags` and `releaseType` are only in newer versions.
- `POST /command` `{"name": "ManualImport", "importMode": "copy", "files": [...]}` imports. For each file: `path`, `folderName`, `quality`, `languages`, `releaseGroup`, `downloadId`, and `movieId`, or `seriesId` with `episodeIds`.
- **It does not look at the rejections, and it replaces the file that a movie or an episode has.** Two files with the same movie are imported one after the other, and the second replaces the first.
- `copy` makes a hard link when "Use Hardlinks instead of Copy" is on and the disk allows it. `auto` moves when the download client says that the files may move, and also when the app does not follow the download any more.
- The command is `completed` also when a file failed. Only the `downloadFolderImported` event tells, with the old path in `data.droppedPath`. It is written before the command ends.
- `GET /history/movie?movieId=` and `GET /history/series?seriesId=` give all events of one title.

A search that ends is `completed` whether it found something or not. A release that it takes has its `grabbed` event before the end.

### History

`eventType` in an answer is a name. The filter `?eventType=` wants a **number**. The numbers differ between the apps:

| Number | Radarr | Sonarr |
|---|---|---|
| 1 | `grabbed` | `grabbed` |
| 3 | `downloadFolderImported` | `downloadFolderImported` |
| 4 | `downloadFailed` | `downloadFailed` |
| 5 | | `episodeFileDeleted` |
| 6 | `movieFileDeleted` | `episodeFileRenamed` |
| 7 | | `downloadIgnored` |
| 8 | `movieFileRenamed` | |
| 9 | `downloadIgnored` | |

An empty cell was not seen in a run. A name as the filter gives 400, and 500 in Radarr oldest.

An unknown command name gives 500 "Sequence contains no matching element" (both).

## Transmission

### Protocols

- **Oldest knows only the original protocol.** It has no `X-Transmission-Rpc-Version` header. A JSON-RPC 2.0 call gets 200 with `"result": "method name not recognized"`, not a JSON-RPC error. So choose by the header, not by trying.
- **Latest speaks both.** The 409 handshake has `X-Transmission-Rpc-Version: 6.0.1`. `rpc-version` is 19, against 16 in oldest.
- Between them is 4.0.x and the 4.1.0 beta that Debian 13 ships. **Not checked.**
- Names: the original protocol uses `kebab-case` for the session and `camelCase` for torrents. JSON-RPC uses `snake_case` for both. Exceptions in the original protocol of latest: `preferred_transports` and `sequential_download` have an underscore. The original protocol also has `seedRatioLimit` and `seedRatioLimited` in the session.
- **No version translates the names in JSON-RPC.** 4.1.5 translates only a request without `jsonrpc` (source and lab). In JSON-RPC, `"fields": ["id", "hashString"]` answers with `id` only, without an error, and `["hashString"]` alone is `Invalid params`. 3.00 knows only the old names, and answers `0` for a name that it does not know.
- One name changes its unit: `cache-size-mb` is `cache_size_mib` in JSON-RPC.
- Full field lists: `session-get.json`, `jsonrpc-session-get.json`, `torrent-get.json`, `jsonrpc-torrent-get.json`.

### Answers to a mistake

| Case | oldest | latest, original | latest, JSON-RPC |
|---|---|---|---|
| Unknown method | 200 "method name not recognized" | 200 "no method name" | 200, error -32601 "Method not found" |
| Body is not JSON | 200 "no method name" | 200, JSON-RPC error -32700 "Parse error" | the same |
| Unknown torrent field | returned as `0` | left out | not checked |
| `torrent-get` without fields | "no fields specified" | "no fields specified" | not checked |
| `session-set` with an unknown key | "success" | "success" | not checked |
| `session-set` with a wrong type | "success" | "success" | empty `result`, no error |

### Times of a torrent

From the source of 3.00, 4.0.6 and 4.1.5:

- `activityDate` is the last time that data of the torrent came or went, also from a web seed. It is 0 when there never was any. It survives a restart. Metadata of a magnet link does not count.
- `startDate` is set at each start: when somebody starts it, when the queue gives it a slot, and when Transmission itself starts.
- `secondsDownloading` counts only while it runs, not in the queue, and survives a restart.
- `isStalled` is not useful here: it needs `queue-stalled-enabled`, and its limit is a setting (30 minutes).

### Settings

**A refused setting is never reported.** `session-set` answers "success" and ignores the key. The lab set each key and read it back. These did not change, in every version that has them: `blocklist-size`, `config-dir`, `download-dir-free-space`, `rpc-version`, `rpc-version-minimum`, `rpc-version-semver`, `session-id`, `tcp-enabled`, `units`, `version`. All others changed. A client must read back what it wrote.

The script settings (`script-torrent-done-filename` and, in latest, `script-torrent-added-filename` and `script-torrent-done-seeding-filename`) can be changed over RPC. They make the host run a program.

### Login

- No login and a wrong login: 401 with an HTML body (both).
- **Oldest locks everybody out after 100 failed logins in a row.** Then every request gets 403, also with the right password, until the daemon restarts. A good login before that resets the count. A request without a login counts as failed. So `doctor` and `discover` must not repeat calls without a login. Seen in a run, and the number is in the source.
- With a login on, the `Host` header is not checked (both, `wrong-host.txt`).

## Jackett

### What needs what

The same in both versions, **with and without an admin password**:

| Call | API key | Cookie | Neither |
|---|---|---|---|
| Torznab: `caps`, `search`, `t=indexers` | works | error 100 | error 100 |
| `/api/v2.0/indexers/all/results` | works | 401 | 401 |
| `/api/v2.0/server/config`, `/server/logs`, `/indexers`, `/indexers/<id>/config`, `/indexers/<id>/test` | refused | works | refused |
| `/health` | works | works | works |

- "Error 100" is **HTTP 200** with `<error code="100" description="Invalid API Key" />`.
- "Refused" is a 302 to `/UI/Login`. In latest, `/server/config` and `/server/logs` give 401 instead.
- **Without an admin password the management API still needs a cookie.** A GET of `/UI/Login` that follows its redirects and keeps cookies is enough to get one. No POST is needed (both).
- With a password: visit `/UI/Login` first, then POST `password=...` to `/UI/Dashboard`. **A wrong password also gives 302 to `Dashboard`.** The only sign of success is the cookie named `Jackett`.
- An unknown indexer gives 500 with JSON `{"result": "error", "error": "Unknown indexer: ..."}`, also on the Torznab path.

### Changing settings

- Server settings and indexers can be changed over HTTP. The server answers 200, an indexer 204.
- A changed `cache_ttl` does not restart Jackett. **A changed `flaresolverrurl` does.** It was away for 0.6 to 1.4 seconds, from right after the answer. The cookie still worked afterwards. Other settings were not checked one by one.
- An invalid value gives 500 with the reason in `error`.
- `GET /server/config` returns the API key in clear, and `password` holds the first 10 digits of the hash of the admin password. Treat both as secrets.

### Indexer config

- **`GET .../config` returns the tracker's password and passkey in clear text**, as `inputstring` items (both). Only the item ID shows that they are secret.
- Hidden items (`cookieheader`, `lasterror`, type `hiddendata`) are **not in the answer of GET**. They are in the file on disk.
- **A hidden item can be set.** A POST with an added `cookieheader` item stored it (both).
- A POST without an item keeps its stored value. A client can leave a secret out instead of sending it.

### Log

`GET /server/logs` returns a list, newest first: `Level`, `Message`, `When`. `When` is local time **with the offset**, for example `2026-12-28T03:24:48.0970626+05:30` (both). A message can hold a whole stack trace.

## FlareSolverr

- `GET /` gives `msg`, `version` and `userAgent`. `GET /health` gives `{"status": "ok"}` (both).
- `POST /v1` with an unknown command, or with a page that cannot be reached, gives 500 with JSON: `status: "error"` and a `message` (both).
- `GET /v1` gives 405. It has no login.
- **Not checked:** a real challenge. The lab has no such page.

## Plex

The lab's server has no account. An address in `allowedNetworks` may do everything without a token.

### Access

- `/identity` works without a token and gives version and machine ID (both).
- No token and a wrong token from another address: 401 with an HTML body, also when JSON was asked for (both).
- **From an allowed network a wrong token is accepted.** A test of a token from there proves nothing. **In oldest the play history is then empty**, with 200, and without a token or with a valid one it is not. So `plex history` and the plays in `plex users` show nothing, without an error, when the stored token is wrong and the server allows the address. mediactl can't tell this from a server where nothing was played.
- Without `Accept: application/json` every answer is XML.
- `.LocalAdminToken` in the app's directory worked as a token in oldest and gave 401 in latest.
- An unknown library in a scan gives 404. A scan is a GET.

### Logs

- `GET /diagnostics/logs` is a ZIP. The entries have no directory: `Plex Media Server.log`, `Plex Media Scanner Matcher.log`, `Plex Tuner Service.log`, `Plex Transcoder Statistics.log`, and in oldest also `com.plexapp.*.log`. Rotated files are `Name.1.log`, but `com.plexapp...log.1` for the plug-ins. The list is in `log-bundle-entries.json`. The lab was too young for a rotated `Plex Media Server.1.log`, so that name was not seen.
- A line: `Dec 28, 2026 03:22:19.751 [139685547375416] DEBUG - Request: [127.0.0.1:44366 (Loopback)] GET /identity (3 live) #4`.
- **The time is local, with no zone** (both). The first line of a start ends with the offset: `GMT 05:30`.
- A request line names the route in brackets after the address: `Loopback` and `Allowed Network (Subnet)` were seen. **Not checked:** the words for WAN and relay.

### Sessions and history

A transcode was started with plain calls: `decision`, `start.m3u8`, one segment, then `/:/timeline`. See `sessions-transcode.json`.

- `TranscodeSession.videoDecision` and `audioDecision` are `transcode`. The same decision is on each stream, together with `location: "segments-av"`.
- `Player` has `address`, `device`, `platform`, `product`, `title`, `state`, `local`, `relayed`, `secure`.
- `Session` has `id`, `bandwidth` (kbit/s) and `location` (`lan`). **`Session` can be missing.** It was absent until the lab sent `X-Plex-Session-Identifier` and `hasMDE=1` with the transcode; which of the two matters was not checked. Without it, `Player.local` and `Player.relayed` are the only route.
- `User` is empty on a server without an account. **Not checked:** a named user, a `wan` or relay session.
- History items have `historyKey`, `title`, `type`, `viewedAt` (Unix seconds), `accountID`, `deviceID` and no user name. One play can appear twice: a client that reported the end and also marked the item as watched made two entries with the same `viewedAt` in oldest, and one in latest.

### Preferences

- `GET /:/prefs` returned 143 settings in oldest and 153 in latest. Each has `hidden` and `advanced`.
- Sending each one back with its own value: 200, except 403 for `allowMediaDeletionLanOnly` and `PlexOnlineUrl` (both), `TranscoderH264Options` and `TranscoderH264OptionsOverride` (latest).
- `MachineIdentifier` answers 200 **and `/identity` does not change**. So read back what was written.
- An unknown name is 400. A text for a number is 500, and the value stays.
- Secret or tied to one server, by name: `customCertificateKey`, `PublishServerOnPlexOnlineKey`, `CertificateUUID`, `MachineIdentifier`, `PlexOnlineMail`. The token of an account is not in the list of a server without an account. **Not checked** for a server with one.
- For some seconds after the start, a new library is refused with "the server is still starting up. Please retry later", although `/identity` already answers.

## Tdarr

Every call is below `/api/v2/`. Except where noted, a POST wraps its arguments: `{"data": {...}}`.

### Login

- Oldest ran without a login. **Then a wrong key is accepted** (200).
- Latest ran with a login. `GET status` works without a key. Every other call that mediactl needs gives 401: "No auth token provided" without a key, "Invalid API key" with a wrong one. The header is `x-api-key`.
- `status` gives `version` in latest only. **Oldest has no version in it.** The version is in the `job` of a worker or a report.

### Nodes, pause and resume

| Action | Call | Answer |
|---|---|---|
| List nodes with workers | `GET get-nodes` | an object by node ID |
| Pause or resume one node | `POST update-node` `{"nodeID": ID, "nodeUpdates": {"nodePaused": true}}` | `OK` |
| Global switch | `POST cruddb` `{"collection": "SettingsGlobalJSONDB", "mode": "update", "docID": "globalsettings", "obj": {"pauseAllNodes": true}}` | 200, empty |

- The global switch does not change `nodePaused` of a node. No worker started while it was on.
- **A pause does not stop a running worker** (both).
- An unknown node ID answers `OK` too. **Oldest then lists it as a node** that has only `nodePaused`, without a name. So check the ID first, and accept a node without `workers`, `config` or `nodeName`.
- A worker has `file`, `percentage`, `fps`, `ETA`, `status`, `workerType`, `job` (`nodes-busy.json`).
- **Not checked:** whether a node keeps its ID after a restart.

### Cancel and queue again

Cancel is `POST cancel-worker-item` `{"nodeID": ID, "workerID": ID, "cause": "user"}`. It answers `OK`, also for a worker that does not exist.

The question was: does a cancelled worker report its error after the file was queued again, and overwrite it? **It depends on the kind of library and on the version.** Every run gave the same result:

| | Classic plugin library, both versions | Flow library, oldest | Flow library, latest |
|---|---|---|---|
| File status after the cancel | stays `Queued` | `Transcode error` at once | `Transcode error` after 0.5 to 0.7 s |
| Item in `StagedJSONDB` | `transcodeCancelled` after 2 to 3 s, and stays | gone | gone |
| Starts again by itself | no | no | no |
| Status set to `Queued` at once | **no effect** | works | **overwritten with `Transcode error`** |
| Status set to `Queued` after 10 s | **no effect** | works | works |
| Staged item reset at once | works | too late, the item is gone | works |
| Staged item reset after 10 s | works | | |

- The worker is gone from `get-nodes` 1 to 6 seconds after the cancel.
- In a classic library the file looks healthy (`Queued`) but is stuck until someone acts on the staged item. `autoAcceptTranscodes` does not change that.
- To reset a staged item: read `StagedJSONDB`, then `POST transcode-user-verdict` `{"obj": <the whole item>, "verdict": "reset"}`. This is the "Requeue" button of the web page.
- To set the status: `cruddb` with `FileJSONDB`, `update`, the path as `docID`, and `{"TranscodeDecisionMaker": "Queued"}`.

**What works in every case:** cancel, wait until the worker is gone, then look at the staged item. If its status is `transcodeCancelled`, reset it. If there is none and the file is `Transcode error`, set the status to `Queued`.

**A flow can fail to start in oldest.** In some runs the server logged "Plugin does not exist: .../CommunityFlowPlugins///inputFile/1.0.0/index.js", with an empty folder name, and never started the queued file. To queue it again gave the same line each time, for ten minutes. The server looks through the folders on its disk for each job and keeps no list, so an empty name means that `FlowPlugins/CommunityFlowPlugins/*/inputFile/1.0.0/index.js` was missing or not readable at that moment. Why it was missing was not found. A restart downloads the plugins again only when `gotCommit.txt` in the plugin folder is not the newest commit. `POST update-plugins` `{"force": true}` always does. **Not checked:** that this brings the flow back; it is what the code of 2.17.01 does. `encode status` cannot show this: the file is only `Queued`.

### Reading state

- File status, seen: `Queued`, `Not required`, `Transcode success`, `Transcode error`.
- `POST client/status-tables` with `opts.table`: `table1` is the queue, `table2` is done, `table3` is errors. **The tables of oldest can be behind:** `table3` still listed a file that was `Not required`. Check the status of each item.
- `POST client/jobs` lists jobs in latest, with `status`, `start`, `end`, `file`. The filter `[{"id": "status", "value": "Transcode error"}]` works. **In oldest the list stayed empty** after a success, an error and several cancels. There, use the file status and `list-footprintId-reports`.
- Statistics are `StatisticsJSONDB`: `totalFileCount`, `totalTranscodeCount`, `sizeDiff` (GB), `table1Count` to `table6Count`. In oldest, `pies` has the counts for each library. **In latest `pies` is empty**: use `POST stats/get-pies` `{"libraryId": ID}`, where an empty ID means all. Oldest does not have that call.
- **The counts lag behind.** Seconds after a scan or a failed encode, the statistics still had the old numbers in both versions. The status of the file was right at once.
- `stats/get-space-saved` gives 403 in latest with a valid key, and does not exist in oldest. The reason for the 403 was not found.
- Job report: `POST list-footprintId-reports` gives names in the form `footprint()version()type()job()start.txt`. `POST read-job-file` with `footprintId`, `jobId` and `jobFileId` (the whole name) gives `text`. An unknown report is **200 with an empty text**.
- **A report can be behind the status of its file.** In oldest, a file was `Transcode error` while its report still ended at "[Step W03] Analysing file - running plugins", more than two seconds later. The lines with the error and "Job end" come together after that. Until then a client finds no cause.
- `cruddb` with an unknown ID gives 200 with an empty body. An unknown collection gives `[]` in oldest and 400 in latest.

### Time

- Numbers such as `start` and `lastTranscodeDate` are Unix milliseconds.
- **Lines in a job report end their time with `Z`, but it is local time** (both). A job that started at 21:54:58 UTC has lines that say `03:25:01Z`. Do not trust the `Z`.
- The server log is local time with no zone. An idle server writes about one line an hour, so the age of its newest line can be anything.
- `POST get-time-now` with `{}` gives the **local time as a number of milliseconds**, not the time since 1970: a server at UTC-5 was exactly 5 hours behind. Seen on a real 3.14. The code of 2.17.01 does the same: it takes `getTimezoneOffset()` from `getTime()`. The `Date` header of the answer is in UTC, so the difference is the offset of the server. In latest with a login it needs the key.

### Secrets

In the global settings: `tdarrKey` and `notificationsDiscordWebhook`. Libraries and variables of the lab had none, but both hold free text, and so do plugin inputs. The job report of latest hides the node's API key.

## What the lab does not cover

- A Plex account: plex.tv shares, named users, remote and relay sessions, the token in the preferences.
- A GPU. Every encode ran on the CPU.
- A real tracker, a private site's login, a real Cloudflare challenge.
- Transmission 4.0.x and the 4.1.0 beta.
- Reverse proxies and TLS in front of the apps.
