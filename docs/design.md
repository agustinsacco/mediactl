# mediactl design

One static binary that operates a self-hosted media stack: Radarr, Sonarr, Transmission, Jackett, FlareSolverr, Plex and Tdarr. People and AI agents use the same commands. A user may have any subset of the apps, more than one of an app, and any hosting: bare metal, Docker, Kubernetes, a NAS, or another machine.

This document is the contract. Code, tests and the agent skill follow it. Change it in the same commit as the behavior.

## 1. Principles

1. **HTTP first.** Every feature that an app's HTTP API can support uses only that API. Docker, Kubernetes, journald, files and commands are optional log sources, never requirements.
2. **Subset by design.** An app that is not configured is skipped by reports. Its commands fail with `not_configured`. One app that is down never hides the others.
3. **No secret leaves.** Not in argv, not in output, not in an error, not to another host.
4. **Honest machine contract.** JSON shapes, error kinds, exit codes and `mutating` flags are public API. Unknown means an error, never a silent default.
5. **Nothing site-specific.** No profile IDs, library IDs, node names, paths or addresses in code. Discover them, or read them from the config.
6. **Remote text is data.** Titles, release names and log lines come from strangers. They are never executed, never interpolated into a shell, a path or a URL without encoding, and never printed with control characters.

## 2. Stack

- Rust, edition 2024, stable toolchain, `#![forbid(unsafe_code)]`. One package: library `mediactl` plus a thin `main.rs`, so tests call the library.
- **Blocking I/O with `std::thread::scope`** for fan-out. No async runtime: the tool makes a handful of requests, and threads keep the code and the binary small.
- `ureq` 3 with rustls (`ring`). Trust roots are the union of the system store, the bundled Mozilla roots and `ca_file`. A minimal container without a system store still works.
- `clap` derive, `serde`/`serde_json`, `toml` to read and `toml_edit` to change the config without losing comments, `jiff` for time, `regex` (linear time, safe for user patterns), `roxmltree` for XML, `zip` with only `deflate`.
- Tests: `assert_cmd`, `tempfile`, `proptest`, `jsonschema`, and an in-repo fake HTTP server on `std::net`.
- Lints: `clippy::pedantic` as warnings with a short allow list, `-D warnings` in CI. No `unwrap`/`expect`/`panic` outside tests, except on a documented invariant.

## 3. Layout and ownership

```
src/main.rs                 collects argv, env and stdio, calls mediactl::run, exits
src/lib.rs                  run(argv, &mut Host) -> exit code
src/cli.rs                  top-level clap enum, global options, dispatch
src/core/                   error, redact, secret, config, http, output, time, files, runtime
src/adapters/<app>.rs       everything about talking to one app
src/discovery/              candidates (ports, docker, kubernetes), fingerprints, merge
src/logs/                   log sources, line parsing, filters, grouping
src/commands/<group>.rs     clap args, metadata, run function, text rendering
skills/mediactl/            agent skill, embedded in the binary
tests/                      integration tests per command group, plus support/
e2e/                        tests against real apps in containers
```

One command group is one file, or one directory if it grows. A command file may use `core`, `adapters` and `logs`. It never uses another command file, except for `init` and `errors`, which reuse public functions of `doctor` and of the area they summarize.

## 4. Core contracts

### Errors

`Error { kind, message, hint }`. Kinds and exit codes:

| Kind | Exit | Retry | Meaning |
|---|---|---|---|
| `internal` | 1 | no | A bug in mediactl |
| `usage` | 2 | no | Unknown command, bad flag or value |
| `not_configured` | 3 | no | No config, service or secret |
| `auth` | 4 | no | Credential rejected, or a login page answered |
| `unreachable` | 5 | yes | No connection, or HTTP 502, 503, 504 |
| `timeout` | 6 | yes | No answer in time |
| `not_found` | 7 | no | The app has no such item or path |
| `bad_response` | 8 | no | The app answered with something unexpected |
| `conflict` | 9 | no | Something different already exists |
| `insecure_config` | 10 | no | A file with secrets is open to other users |
| `input_required` | 11 | no | Input or a confirmation is needed, and nobody can answer |
| `partial` | 12 | no | A command that changes several things changed only some. `message` says which |

Exit 20 (`problems_found`) is an outcome, not an error: a complete report found problems. Only `doctor`, `errors` and `check` use it. Exit 21 (`changes_pending`) is the same idea for `config diff`.

### Output

- `--output auto|text|json` (`-o`), `--json` as an alias, `MEDIACTL_OUTPUT` as the default. `auto` is text on a terminal and JSON in a pipe.
- stdout holds only the result. Notes and progress go to stderr.
- JSON: `snake_case` names, times as RFC 3339 UTC, sizes in bytes with an `_bytes` suffix, durations with a `_seconds` suffix, ratios from 0 to 1. A missing value is `null`, not absent.
- Lists are `{"items": [...], "total": N, "truncated": bool}`. Every command that can return many items has `--limit`.
- A command that changes something returns `"changed": bool`.
- An error in JSON mode is one line, the last line of stderr: `{"error":{"kind","message","hint"}}`.
- Text: one item per line, `key=value` facts, two-space columns, no colour, no box drawing. Control characters are removed.
- Reports over several apps return one entry per service with `problem: null | {kind,message,hint}`.

### Runtime

A command gets a `&Runtime`: environment, config path, output format, redactor, stdin, `interactive`, and a clock. It returns `Outcome { data: serde_json::Value, text: String, exit: u8 }`. It never prints, never reads globals and never exits. This makes every command testable in one process.

### Service selection

`--service <name>` picks an instance. Without it: the only configured service of that type, or the one with `default = true`. With several and no default, the error is `usage` and lists the names.

### HTTP client

- Requests go only to the configured origin and below its path prefix. Absolute, protocol-relative, backslash and `..` paths are `usage` errors, also when percent-encoded.
- Redirects are never followed. A redirect to a login page is `auth`. The message shows the target without its query.
- Proxies from the environment are not used, because an unexpected proxy would see credentials. `proxy = "..."` in the config is explicit.
- GET is retried twice on 502, 503, 504 and a reset connection. Other methods are never retried.
- Default timeout 30 s, set per service. Release searches use 180 s.
- Response bodies are capped (64 MiB, 256 MiB for the Plex log bundle). Past the cap is `bad_response`.
- HTML where JSON is expected is `bad_response` with a hint about login pages and proxies.
- An API key travels in a header when the app accepts one. Jackett needs it in the query, so request URLs never appear in messages.

### Secrets

A secret in the config is one of:

```toml
api_key = "literal"                                   # allowed only if the file is private
api_key = { env = "RADARR_API_KEY" }
api_key = { file = "/run/secrets/radarr" }
api_key = { file = "/srv/radarr/config.xml", match = "<ApiKey>([^<]+)" }
api_key = { command = ["op", "read", "op://home/radarr/key"] }
api_key = { command = ["kubectl", "get", "secret", "..."], encoding = "base64" }
```

When a field is absent: `MEDIACTL_<SERVICE>_<FIELD>` from the environment, then the private secret store (`secrets.json`, mode 0600, atomic writes). `command` runs without a shell, with a 30 s limit, and its output never appears in a message. A secret is registered with the redactor before it can be used.

The redactor hides known values (plain, percent-encoded, JSON-escaped and Base64), values of secret-looking fields, `{name, value}` pairs whose name looks secret, and secret-looking parameters inside text. Everything printed passes through it, including `api`, `logs` and `encode job`.

### Config

`$MEDIACTL_CONFIG`, else `$XDG_CONFIG_HOME/mediactl/config.toml` (`~/.config/...` on Linux and macOS, `%APPDATA%\mediactl` on Windows). Never the current directory, because a config can run commands. Unknown keys are errors.

```toml
version = 1
ca_file = "/etc/ssl/home-ca.pem"            # optional

[services.radarr]                           # the name starts with the type, or set type = "radarr"
url = "http://192.168.1.10:7878"
api_key = { env = "RADARR_API_KEY" }
defaults = { profile = "HD-1080p", root_folder = "/movies" }

[services.transmission]
url = "http://192.168.1.10:9091/transmission/rpc"
username = "admin"
password = { file = "/run/secrets/transmission" }
logs = { docker = "transmission" }

[services.plex]
url = "https://plex.example.com"
token = { command = ["op", "read", "op://home/plex/token"] }
headers = { CF-Access-Client-Id = { env = "CF_ID" } }
timeout_seconds = 10

[guard]                                     # optional, see "encode guard"
node = "my-gpu-node"

[checks.nas]                                # optional, see "check"
command = ["ssh", "nas", "cat /proc/mdstat"]
```

## 5. Commands

`M` marks commands that change something. The metadata for each command (description, `mutating`, output fields, example) sits beside its clap definition. `mediactl schema` combines both and follows The CLI Spec v0.2. A test fails if a command has no metadata.

### Setup

| Command | Behavior |
|---|---|
| `discover [--host H]...` | Default ports on 127.0.0.1 and each `--host`, containers from `docker inspect`, services from `kubectl get services -A`. Each candidate must pass an unauthenticated fingerprint. Reports address, version, needed secrets, the place of local key files (never their content), and the container or workload for logs. No network scan, no credentials sent |
| `init` M | Wizard on a terminal. Otherwise `--yes`, `--service name=url`, `--secret-ref name.field=ref`, `--secrets-stdin`, `--local-keys`, `--no-discover`, `--replace`, `--dry-run`. Idempotent. Never overwrites without `--replace`. Keeps comments. Returns `missing` and `next_steps` |
| `doctor [service]...` | Tests address, credential, version |
| `secret set <service>.<field>` M | Hidden prompt or stdin. Never argv |

### Look

| Command | Behavior |
|---|---|
| `status` | One line per service: up, version, facts, warnings |
| `errors [--since 24h]` | Everything that went wrong, grouped and counted: app health, stuck queue items, failed downloads, torrent errors, log errors of every service that has a log source, failed encodes, failed checks. Each section is independent |
| `queue [--service S]` | Radarr and Sonarr queues with progress, ETA and messages |
| `queue retry <id> --service S` M | Remove from the client, blocklist, search again |
| `torrents` | Progress, state, rates, peers, ratio, error |
| `indexers [--service S]` M | Runs the app's own test of every indexer. It is `mutating` because the app records the result |
| `history [--service S] [--since 7d] [--type T] [--limit N]` | `grabbed`, `imported`, `failed`, `deleted`, `renamed`, `ignored` |
| `logs <service> [--since 1h] [--grep RE] [--errors] [--limit 200]` | From the configured or built-in source. Says so when the source can't reach back to `--since` |
| `check [name]...` M | Runs the commands in `[checks]`. Exit code 0 is a pass. `mutating` because the command is the user's |

### Download

| Command | Behavior |
|---|---|
| `movie find <title>`, `show find <title>` | Lookup with external ID and library state |
| `movie add <tmdb-id>`, `show add <tvdb-id>` M | `--profile NAME\|ID`, `--root PATH`, `--no-search`; shows also `--monitor all\|future\|missing\|first-season\|last-season\|pilot\|none` and `--anime`. Already present: `changed: false`. A movie without a file is searched again |
| `movie search <id>`, `show search <id> [season] [episode]` M | Starts a search |
| `movie list [title]`, `show list [title]` | Library entries |
| `movie releases <id>`, `show releases <id> <season> [episode]` | Interactive search: accepted first, then by seeders, with the first rejection reason and a stable `ref` |
| `movie grab <ref>`, `show grab <ref>` M | Downloads exactly that release |
| `show monitor <id> <season>` M | Monitors one season and its episodes |

- **Profile and root folder:** the flag, then `defaults`, then the only one that exists. Otherwise `input_required` with the choices. Never a guess.
- **Release refs** replace list positions. `ref` is the first 12 hex digits of SHA-256 over service, indexer ID and GUID. `releases` stores each release in `$XDG_CACHE_HOME/mediactl/releases/<ref>.json` (mode 0600, removed after 30 minutes, because the app forgets it then). Two parallel searches can't mix, so an agent can't grab the wrong item.

### Plex

| Command | Behavior |
|---|---|
| `plex sessions` | User, title, progress, device, route (`lan`, `wan`, `relay`), bandwidth, video and audio decision |
| `plex history [--since 7d] [--user U] [--limit N]` | Finished plays |
| `plex users` | plex.tv shares (accepted or pending) with plays and last play, and the accounts the server knows |
| `plex access [--since 24h] [--user U]` | From the server log: requests, route, client addresses, items played with minutes, relay use, denied requests |
| `plex scan [library]...` M | Refreshes every library, or the named ones |

`plex access` and `logs plex` read `/diagnostics/logs`, one ZIP with every rotated file. Only `Plex Media Server*.log` entries are read, in memory, with a size cap. Times in the log are the server's local time; the offset comes from comparing the newest line with the HTTP `Date` header, rounded to 15 minutes.

### Encode (Tdarr)

| Command | Behavior |
|---|---|
| `encode status` | Global pause, nodes with workers and progress, libraries with counts and space saved, latest failed jobs |
| `encode pause`, `encode resume` M | The global switch and every node |
| `encode errors [--since 7d]` | Files still in error, then failed jobs with a one-line cause |
| `encode job <id> [--full]` | The job report |
| `encode guard [--watch]` M | One guard pass, or a loop |

- **Causes:** generic rules (cancelled, permission denied, no space, encoder not available, health check) and the user's `[[encode.causes]] match = "...", cause = "..."`.
- **Guard:** keeps one node idle while Plex transcodes. When Plex starts transcoding it pauses the node; with `cancel_running = true` it also cancels that node's jobs and queues the files again, and checks on later passes, for up to one hour, that Tdarr shows them as queued. It resumes after `quiet_seconds` (300). Optional `max_cpu_percent` and `resume_cpu_percent` use the host CPU that the Tdarr node reports. It never touches another node, and never undoes a pause that it didn't make. State is in `$XDG_STATE_HOME/mediactl/guard.json` with a lock, so two passes can't overlap.

### Settings as code

| Command | Behavior |
|---|---|
| `config export [service]... --dir D` M | Writes each app's settings as stable, sorted JSON without secrets, IDs or runtime state. Aborts without writing if a live secret value would be written |
| `config diff [service]... --dir D` | What `apply` would change. Exit 21 if anything |
| `config apply [service]... --dir D --yes` M | Creates and updates. Never deletes. Never turns on Tdarr library processing. Fills secrets from the live config. Without `--yes`: `input_required` |

Covers Radarr and Sonarr (tags, custom formats, quality profiles and sizes, release and delay profiles, root folders, download clients, indexers, connections, naming, media management), Plex preferences and libraries, the Transmission session, Jackett server settings and indexers (needs `admin_password`), and Tdarr global settings and libraries.

Export writes to a temporary directory beside the target, checks it, then swaps it in. A failed export leaves the old files.

### Tool

`api <service> <path> [-X M] [-d JSON]` M, `schema [command]`, `skill show [file]`, `skill install` M, `completions <shell>`.

`api` is always `mutating`: a GET on a Plex refresh path starts a scan.

## 6. Adapters

An adapter knows one app: type, default port and path, container image names, secret fields and where to find them, key files, fingerprint, `check`, `report`, authenticated requests, and log source. Radarr and Sonarr share one.

- **Transmission** speaks two protocols. The 409 handshake header `X-Transmission-Rpc-Version` of 6 or more selects JSON-RPC 2.0 with `snake_case`. Anything else gets the original protocol. An expired session ID is renewed once per call.
- **Jackett** answers errors with HTTP 200 and an `<error code>` element. Codes below 200 are `auth`. Its management API ignores the API key and needs a cookie from the admin login.
- **Tdarr** may run without a login, so its key is optional.
- **Built-in log sources over HTTP:** Radarr and Sonarr log files (all rotated files), Plex log bundle, Jackett (latest 200 entries, needs `admin_password`), Tdarr server log (latest 100 KB). Transmission and FlareSolverr have none.

## 7. Logs

`LogSource` yields `LogLine { time: Option<Timestamp>, level: Option<Level>, text }`. Sources: `api`, `docker = "name"`, `kubernetes = { namespace, target, context? }`, `journald = "unit"`, `file = "path"`, `command = [...]`. External programs run without a shell. Names that start with `-` are rejected.

A line without its own time belongs to the line above it. `--errors` keeps warnings and errors, and drops known harmless lines: a built-in list per app, plus `[logs] ignore = ["regex"]`. Grouping replaces numbers, hex strings and UUIDs, then counts.

## 8. Tests

1. **Unit tests** beside the code.
2. **Integration tests** run whole commands against fake apps: success, wrong key, app down, slow app, HTML answer, empty library, one app of several broken. Every mutating command has a test that asserts the exact request it sends, and one that proves it sends nothing when it must not.
3. **Property tests:** redaction never lets a registered secret through; URL building never leaves the origin; parsers never panic on arbitrary bytes; config edits keep unrelated text.
4. **Contract tests:** the schema validates against The CLI Spec; each JSON result has every declared output field; the skill and README name only real commands and flags.
5. **End-to-end tests** against real apps in containers, with writes. Never against a user's stack.
6. Supported platforms in CI: Linux x86_64 and arm64 (static musl), macOS arm64 and x86_64, Windows x86_64.

## 9. Release

A `v*` tag builds every target, runs the tests on it, and creates a GitHub release with one archive per target, `SHA256SUMS`, and a build provenance attestation. `install.sh` picks the archive, checks its SHA-256, and installs to `~/.local/bin`. No package registry.
