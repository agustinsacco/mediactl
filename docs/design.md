# mediactl design

One static binary that operates a self-hosted media stack: Radarr, Sonarr, Transmission, Jackett, FlareSolverr, Plex and Tdarr. People and AI agents use the same commands. A user may have any subset of the apps, more than one of an app, and any hosting: bare metal, Docker, Kubernetes, a NAS, or another machine. mediactl itself runs on Linux and macOS.

This document is the contract. Code, tests and the agent skill follow it. Change it in the same commit as the behavior.

## 1. Principles

1. **HTTP first.** Every feature that an app's HTTP API can support uses only that API. Docker, Kubernetes, journald, files and commands are optional log sources, never requirements.
2. **Subset by design.** An app that is not configured is skipped by reports. Its commands fail with `not_configured`. One app that is down never hides the others.
3. **No secret leaves.** Not in argv, not in output, not in an error, not to another host. The one exception is the Plex token, which `plex users` sends to plex.tv.
4. **Honest machine contract.** JSON shapes, error kinds, exit codes and `mutating` flags are public API. Unknown means an error, never a silent default. "I could not check" is never reported as "all is well".
5. **Nothing site-specific.** No profile IDs, library IDs, node names, paths or addresses in code. Discover them, or read them from the config.
6. **Remote text is data.** Titles, release names and log lines come from strangers. They are never executed, never interpolated into a shell, a path or a URL without encoding, and never printed with control characters.

## 2. Stack

- Rust, edition 2024, stable toolchain, `unsafe_code = "forbid"`. One package: library `mediactl` plus a thin `main.rs`, so tests call the library.
- **Blocking I/O with `std::thread::scope`** for fan-out. No async runtime: the tool makes a handful of requests, and threads keep the code and the binary small.
- **HTTP:** `ureq` 3.6 with `default-features = false` and `rustls-no-provider`, `gzip`, `socks-proxy`; `rustls` 0.23 with `ring`, `std`, `tls12`. ureq's own `rustls` feature is not used, because it builds a C library.
- **Trust roots:** the system store. The bundled Mozilla roots are used only when the system store is empty, as in a minimal container, so a CA that the machine's admin removed stays removed. `ca_file` adds to either. There is no option to turn verification off.
- `clap` derive and `clap_complete`, `serde`/`serde_json`, `toml` to read and `toml_edit` to change the config without losing comments, `jiff` for time, `regex` (linear time, safe for user patterns), `roxmltree` for XML, `zip` with inflate only, `sha2`, `base64`, `url`, `dialoguer` for prompts, `nix` for a safe process-group kill, `signal-hook` (without its default features) for Ctrl-C, SIGTERM and SIGHUP.
- Tests: `tempfile`, `proptest`, `jsonschema`, and an in-repo fake HTTP server on `std::net`.
- Lints: `clippy::pedantic` as warnings with a short allow list, `-D warnings` in CI. No `unwrap`/`expect`/`panic` outside tests, except on a documented invariant.

## 3. Layout and ownership

```
src/main.rs                 collects argv, env and stdio, calls mediactl::run, exits
src/lib.rs                  run(argv, &mut Host) -> exit code
src/cli.rs                  top-level clap enum, global options, dispatch
src/core/                   app, error, redact, secret, config, config_edit, http, child, interrupt, output, pattern,
                            time, files, owned_directory, runtime
src/adapters/<app>.rs       everything about talking to one app
src/discovery/              candidates (ports, docker, kubernetes), fingerprints, merge
src/logs/                   log sources, line parsing, filters, grouping
src/settings/               settings as code: the form of each app's settings in a file, what changes, how it is sent
src/commands/<group>.rs     clap args, metadata, run function, text rendering
skills/mediactl/            agent skill, embedded in the binary
tests/                      integration tests per command group, plus support/
e2e/                        tests against real apps in containers
```

One command group is one file, or one directory if it grows. A command file may use `core`, `adapters` and `logs`. Only `config` uses `settings`, and only `init` and `discover` use `discovery`. What several commands share is in `src/commands/{mod,meta,files,releases}.rs`. Apart from that a command never uses the file of another command, with two exceptions: `init` uses `doctor` for its tests and `secret` for the store, and `errors` uses public functions of the areas that it summarizes.

## 4. Core contracts

### Errors

`Error { kind, message, hint }`. Kinds and exit codes:

| Kind | Exit | Retry | Meaning |
|---|---|---|---|
| `internal` | 1 | no | A bug in mediactl |
| `usage` | 2 | no | Unknown command, bad flag or value |
| `not_configured` | 3 | no | No config, service or secret |
| `auth` | 4 | no | Credential rejected, or a login page answered |
| `unreachable` | 5 | yes | No connection, or HTTP 429, 502, 503, 504, and nothing that changes state was sent |
| `timeout` | 6 | yes | No answer in time, and nothing that changes state was sent |
| `not_found` | 7 | no | The app has no such item or path |
| `bad_response` | 8 | no | The app answered with something unexpected |
| `conflict` | 9 | no | Something different already exists |
| `insecure_config` | 10 | no | Another user can change the config, or read a secret in it |
| `input_required` | 11 | no | Input or a confirmation is needed, and nobody can answer |
| `partial` | 12 | no | A command that changes several things changed only some. stdout still holds the result, with `changed` and `problem` for each item |
| `rejected` | 13 | no | The app refused the request as invalid. `message` holds the app's own words |
| `tls` | 14 | no | The certificate is not trusted, or is for another name |
| `unknown_outcome` | 15 | no | A request that changes something was sent and no clear answer came. The change may have happened. `hint` names the command that shows the state, or after `api`, where no command does, the service to look in |

Exit 20 (`problems_found`) is an outcome, not an error: a complete report found problems. Only `doctor`, `errors` and `check` use it. Exit 21 (`changes_pending`) is the same idea for `config diff`.

A panic prints only `internal error at <file>:<line>` and exits 1.

SIGINT ends mediactl with exit code 130, SIGTERM with 143, SIGHUP (the terminal was closed) with 129. A program that mediactl started is stopped first, with its whole process group. Under `nohup`, SIGHUP stays ignored. Linux tells in `/proc` whether it was ignored at the start. macOS tells it only through a call that is `unsafe`, and this crate has no `unsafe` code, so there mediactl looks at its output: when neither stdout nor stderr is a terminal, it does not handle SIGHUP. Under `nohup` it is then ignored as before. Without `nohup`, SIGHUP ends mediactl at once, and a program that it started is not stopped: it runs on to its own end. When one of them is a terminal, SIGHUP is handled, also when it was ignored at the start.

### Output

- Global options are exactly `--output auto|text|json` (`-o`) and `--json` as an alias. `MEDIACTL_OUTPUT` is the default. `auto` looks only at stdout: text on a terminal, JSON in a pipe. The format is decided from argv and the environment before clap runs, so usage errors use it too.
- `completions` and `skill show` give a text for another program. They print it as plain text in a pipe too, unless `--json` or `--output json` is given, so `source <(mediactl completions bash)` works. `MEDIACTL_OUTPUT` does not change that. Their errors have the usual format. The metadata marks such a command, and `schema` shows it as `piped_output: "text"`.
- stdout holds only the result. Notes and progress go to stderr.
- JSON: `snake_case` names, times as RFC 3339 UTC, sizes in bytes with a `_bytes` suffix, durations with a `_seconds` suffix, ratios from 0 to 1. A missing value is `null`, not absent.
- Lists are `{"items": [...], "total": N, "truncated": bool}`. `total` counts matches before the limit. Every command that can return many items has `--limit`. A list that something else keeps short has none, and a test compares the schema with this list:
  - The services, checks and secrets in the config, or what runs on the machine: `status`, `doctor`, `check`, `secret list`, `discover`, `config export`.
  - What one app has only a few of: `indexers`, `plex sessions`, `plex scan` (libraries), `plex access` (users, each with at most 20 addresses and items).
  - What must be shown in full, because each item was a change: `config apply`. `config diff` shows the same items before, with a limit.
- A command that changes something returns `"changed"`: `true` when at least one part is known to have changed, `null` when none is and one was sent without a clear answer, else `false`. The parts of a result follow the same rule. `null` can only be there where the schema says `boolean|null`: elsewhere the command fails with `unknown_outcome`.
- An error in JSON mode is one line, the last line of stderr: `{"error":{"kind","message","hint"}}`.
- Text: one item per line, `key=value` facts, two-space columns, no colour, no box drawing. Control characters are removed, also bidirectional overrides, and before secrets are hidden, because one of them can split a secret. So are characters that nobody can see, because a text for an agent could hide in them: U+00AD, U+200B, U+2060 to U+2064, U+FEFF and U+E0000 to U+E007F. U+200C and U+200D stay, because some languages and many emoji need them. JSON has all of these characters as `\u` escapes, so the value stays as the app gave it. The words of an app in a message are one line of at most 300 characters.
- **No text of an app is in a hint**, because an agent follows a hint. Choices such as the names of profiles, root folders, libraries and nodes are in `message`, each cleaned and cut like other words of an app. A hint is a sentence of mediactl. It can have numbers, and names and paths of the user's own config or command line, quoted for the shell where they are part of a command.

### Runtime

A command gets a `&Runtime`: environment, config, output format, redactor, stdin, `interactive` (stdin and stderr are terminals), and a clock. It returns `Outcome { data: serde_json::Value, text: String, exit: u8, error: Option<Error> }`. With an `error`, the result is printed first and the error sets the exit code: that is how `partial` works. It never prints by itself, never reads globals and never exits. This makes every command testable in one process. The Runtime also has:

- `note(text)`: stderr, redacted.
- `prompt(question)` and `prompt_secret(question)`: `input_required` when `interactive` is false. A secret prompt fails if echo cannot be turned off. It never reads a visible line.
- `emit(Outcome)`: for a command that produces a series of results (`encode guard --watch`). It returns `Outcome::nothing()` at the end.
- `pause(duration)`: waits between two results. It returns false early when a signal arrived, and the command then finishes.
- `http(service)`: a client for the address of the service, with its `headers` and `proxy`.
- `http_to(service, origin)`: a client for another HTTPS origin, for the plex.tv exception only.

### Service selection

Each command declares a scope in its metadata. `--service` is an option of the command, not a global one.

- **`one(type)`**: movie, show, plex, encode (except guard, whose services are in `[guard]`), torrents, queue retry, queue import, logs, api, secret set, secret rm. `--service NAME`, else the only service of that type, else the one with `default = true`, else `usage` with the names. A name of another type is `usage`.
- **`many(types)`**: status, errors, doctor, queue, history, indexers, config. Every configured service of those types, or only the named ones; `--service` may repeat.
- **none**: every other command has no choice of a service, and `scope` in the schema is `null`. `secret list` always shows the secrets of all services.

In `status` and `doctor`, each item is a service, with `problem: null | {kind,message,hint}`. `errors` has `sections` instead, see below. The other `many` commands add `"services": [{"service","type","problem"}]` to the list, and every item has `service`. They exit 0 when at least one selected service answered. When all failed, they fail with the first one's kind, but an `unknown_outcome` goes before the others: `unreachable` says that nothing was sent. `plex scan`, `encode pause`, `encode resume` and the guard follow the same rule for their parts. `status`, `doctor` and `errors` are reports: they never fail because a service is down.

### Time values

`--since` takes `<N>m|h|d|w` (a day is exactly 24 hours), an RFC 3339 time, or `YYYY-MM-DD[ HH:MM]` in the zone of the machine that runs mediactl. Anything else is `usage`.

### HTTP client

- Only `core/http` builds a client: `proxy(None)` unless the service sets `proxy`, no redirects, status codes are not errors, and an explicit body limit on every read. ureq's defaults do the opposite of each.
- Requests go only to the configured origin and below its path prefix. Absolute, protocol-relative, backslash and `..` paths are `usage` errors, also when percent-encoded. A scheme starts with a letter, so the Plex path `:/prefs` is a path.
- **The plex.tv exception.** `plex users` calls `https://plex.tv/api/servers/<machine id>/shared_servers`. The origin is a constant in the Plex adapter. `main` gives it to the Runtime, so a test can use a fake, but no environment variable, option or config key can change it. The request carries only the Plex token in a header, never the service's `headers`, and does not use its `proxy`. It uses HTTPS and follows no redirect. `--local`, or `plex_tv = false` on the service, skips it. If it fails, `shares` is `null` with a `problem`, and the server's own accounts are still returned.
- Proxies from the environment are not used, because an unexpected proxy would see credentials. `proxy` is a key of a service.
- **Retries.** The adapter marks each request as a read or a write. The method does not decide: Tdarr and Transmission read with POST, and a Plex GET can start a scan. A read is retried twice on 502, 503, 504 and a reset connection. Writes, and everything sent by `api`, are never retried. A write that was sent and got 502, 503, 504, a reset or no answer is `unknown_outcome`. A refused connection was never sent, so it stays `unreachable`.
- **Status to kind.** 400 and 422: `rejected`. 401 and 403: `auth`. 404: `not_found`. 409: `conflict`. 429, 502, 503, 504: `unreachable`. Other 5xx: `bad_response`, but for a grab the 500 of Radarr and Sonarr is `rejected`, because that is how they say that the download client is down or refuses the release. A redirect: `auth` when the target path looks like a login, else `bad_response` with the hint to set the final address as `url`. The message shows the target without its query. An adapter can ask for the raw answer when it needs one (Transmission's 409, Jackett's login).
- Default timeout 30 s, set per service. Release searches use 180 s.
- Response bodies are capped (64 MiB, 256 MiB for the Plex log bundle). Past the cap is `bad_response`. The cap is not lower, because the list of a large library has tens of MiB. A JSON answer needs more memory than its size: 60 MiB of the worst kind, small numbers in a list, needed 2.3 GB. So a hostile server at a configured address can make mediactl use that much.
- HTML where JSON is expected is `bad_response` with a hint about login pages and proxies.
- An API key travels in a header when the app accepts one. Jackett needs it in the query, so request URLs never appear in messages.
- A name that ends in `.local` and does not resolve gets a hint in the static Linux build: it cannot use mDNS, use the IP address. The macOS build can look up such names, so there the hint is the same as for any other name.

### Child processes

One function in `core/child` starts every external program: secret `command`, `[checks]`, log sources, `docker`, `kubectl`, `journalctl`, `cpu_command`. No shell. stdin is null. stdout and stderr are pipes, each read on its own thread. The output is collected up to a byte cap, or given to the caller piece by piece with the name of its stream. The child gets its own process group. At the time limit the whole group is killed and the readers are dropped, so a grandchild that keeps the pipe open cannot hang mediactl. SIGINT, SIGTERM and SIGHUP do the same at once, because the terminal does not reach another process group. On macOS a process that is being forked can miss a signal to its group. So SIGKILL is sent again after 2 ms and after 10 ms more, always before the child is reaped, because its ID could belong to another group afterwards. A program that ends by itself gets no signal. Limits: secrets 30 s, discovery 5 s, checks and log sources `timeout_seconds` (60). A program that somebody else reaped has ended, and gets no signal: its ID could belong to another program. Without its status the call fails with `bad_response`. That happened when the parent of mediactl ignores SIGCHLD, because a program inherits that and the kernel then reaps its children. So mediactl handles SIGCHLD when it was ignored at the start, and always on macOS, which does not tell.

`MEDIACTL_*` variables are removed from the child's environment. So are the variables that `{ env = "..." }` names for a secret or a header, of every service, also of one that is disabled: the program could print them or pass them on. The variable of a `username` stays, because it is no secret and can be `USER`. Only the `command` of a secret gets them, because it can need one to log in to a password manager. The stderr of a secret command is never shown, only its exit code.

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

Every reference form accepts `match` and `encoding = "text"|"base64"`. A relative `file` is relative to the config directory. When a field is absent: `MEDIACTL_<NAME>_<FIELD>` from the environment, then the private secret store (`secrets.json`). A secret is registered with the redactor before it can be used.

A log, and what a check prints, can hold the secret of any service. So `logs`, `errors`, `check`, `plex access`, `encode job` and `api` first read the secrets of every service in the config, also of one that is disabled, all at the same time and once per run. One that can't be read is a note on stderr and no error: the command goes on, and that secret is not known to the redactor.

**The redactor** works on the string values of `data` before serialization and on `text` before printing, never on serialized JSON.

- A secret of 6 or more characters is hidden wherever it appears: plain, percent-encoded, JSON-escaped and Base64, also inside a longer Base64 text such as `user:password`. There, one character at each edge can stay, because it holds bits of the other text too. Not recognized: hexadecimal, another case of the letters, and percent-encoding of what is already encoded. Any mix of plain and percent-encoded characters counts. Service names, types and mediactl's own fixed words are not changed, so a password such as `transmission` cannot break the result.
- A shorter secret is hidden by field name and as a whole value. `doctor` warns `weak_secret`.
- Also hidden: values of secret-looking fields, pairs of `name`, `id` or `key` with `value` whose name looks secret, and secret-looking parameters inside text.
- In every output, also in `logs` and `api`, the path before and behind `announce` or `scrape` in a link is hidden, and a query behind it: private trackers put the passkey of the user there. That is so in a magnet link too, whose info hash stays. No secret has to be known for that.
- Everything derived from a secret is registered before use: the Basic header value, the Jackett cookie, any token an app returns at login. What can be made without a call is registered with the secret itself: the login of Transmission (`user:password`, also as Base64), and in a header of the config what follows `Basic` or `Bearer`. A session ID or login cookie must look like one: 16 or more letters, digits or `-_+=%~`. Anything else is `bad_response`, so an app can't choose a text that is then hidden for other services.
- **A key file goes only to its own app.** `--local-keys` and the wizard use the config directory that Docker names, or, for an app on this machine, the places of common installs. A file in such a place that names a port (Radarr, Sonarr, Jackett) is not used for an address with another port. The wizard shows the file and the address before it sends the key. What stays: on a machine with other users, another program can take the port of an app that is stopped, and then it gets the key from any command. mediactl can't tell, because the apps do not prove who they are over `http`.
- In a message, the path of a file that holds a secret stays readable. It says where the secret is.

Secrets live in a `Secret` type. Its `Debug` prints `<redacted>`, and it has no `Display` and no `Serialize`.

### Config

`$MEDIACTL_CONFIG`, else `$XDG_CONFIG_HOME/mediactl/config.toml` (`~/.config` by default, also on macOS). Never the current directory, because a config can run commands. There is no `--config` flag for the same reason: an allowed read-only command line must not choose a config that runs something else. Unknown keys are errors.

`secrets.json` is beside the config. Cache: `$XDG_CACHE_HOME/mediactl` (`~/.cache`). State: `$XDG_STATE_HOME/mediactl` (`~/.local/state`). New files are 0600 and new directories 0700.

- **Trust.** The config, the secret store and their directory must belong to the current user or root, and must not be writable by group or others. A file with a literal secret must also not be readable by others. Otherwise: `insecure_config`, with the `chmod` that fixes it.
- **Changes.** Every change holds an exclusive lock on `mediactl.lock` in the same directory from read to rename, so two parallel `secret set` runs both keep their value. The new content goes to a temporary file beside the real target (symlinks are resolved first) and is renamed over it. When the target is a bind mount and cannot be renamed over, it is rewritten in place under the lock.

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

`core/config` owns this schema. A feature does not add a key without a change to this table.

| Key | Type and default |
|---|---|
| `version` | `1`, required |
| `ca_file` | path to a PEM file |
| `services.<name>.type` | `radarr`, `sonarr`, `transmission`, `jackett`, `flaresolverr`, `plex`, `tdarr`. Default: the type that the name starts with |
| `.url` | required, `http` or `https`, no login in it |
| `.default`, `.enabled` | `false`, `true` |
| `.also_known_as` | list of URLs that other apps use for this service, for example `http://jackett:9117` |
| `.api_key`, `.token`, `.username`, `.password`, `.admin_password` | secret references; which ones apply depends on the type |
| `.headers` | table of name to secret reference |
| `.proxy` | URL without a login |
| `.timeout_seconds` | 30 |
| `.timezone` | `Area/City` of the app, for logs in local time |
| `.plex_tv` | `true`; Plex only |
| `.stalled_after_seconds` | 86400, at most 30 days; Transmission only, see `torrents` |
| `.logs` | one log source, see Logs |
| `.defaults.profile`, `.defaults.root_folder` | Radarr and Sonarr only |
| `guard.*` | `tdarr`, `plex`, `node`, `quiet_seconds` 300, `interval_seconds` 60, `cancel_running` false, `cpu_command`, `max_cpu_percent`, `resume_cpu_percent`, `refresh_plex_seconds` (off) |
| `encode.causes[]` | `match`, `cause` |
| `logs.ignore` | list of regular expressions |
| `logs.sources.<name>` | a log source that belongs to no app |
| `checks.<name>` | `command`, `timeout_seconds` 60 |

Service names match `^[a-z][a-z0-9-]{0,40}$`. The environment name is `MEDIACTL_<NAME>_<FIELD>` in upper case with `-` as `_`.

## 5. Commands

`M` marks commands that change something. The metadata for each command (description, `mutating`, output fields, example) sits beside its clap definition. `mediactl schema` combines both and follows The CLI Spec v0.2. A test fails if a command has no metadata.

`mutating` means that mediactl itself changes an app, or a file outside its cache and state directories. Programs that the config names (`[checks]`, log sources, secret `command`, `cpu_command`) are the user's own and must only read; mediactl runs them under commands that are not mutating. Every way to change the config is mutating.

### Setup

| Command | Behavior |
|---|---|
| `discover [--host H]...` | Default ports on 127.0.0.1 and each `--host`, containers from `docker inspect`, services from `kubectl get services -A`. When that fails, `KUBECONFIG` is not set and `~/.kube/config` is there, kubectl is asked once more with that file, because the one of k3s does not look at it. `logs` then names the file as `kubeconfig`. There is no option for another file: a kubeconfig can name a program to run, and an allowed read-only command line must not choose one. Each candidate must pass an unauthenticated fingerprint. A container or service that does not answer is still reported, with `reachable: false`. Kubernetes candidates try the load balancer address, then a node port, then the cluster address. Reports address, version (`null` when the app gives it only with a credential), needed secrets (an optional login is `required` when the app refused a call without one), the place of local key files (never their content; of a file in a common place only the port is read), and the container or workload for logs. No network scan, no credentials sent |
| `init` M | Wizard on a terminal. Otherwise `--yes`, `--add NAME=URL`, `--secret-ref NAME.FIELD=REF` (`env:VAR`, `file:/path` or a JSON object in the forms of Secrets, never a value), `--secrets-stdin` (one JSON object `{"NAME.FIELD": "value"}`), `--local-keys`, `--no-discover`, `--replace`, `--dry-run`. Idempotent. Never overwrites without `--replace`. Keeps comments. Returns `missing` and `next_steps` |
| `doctor` | Tests address, credential, version, file permissions, secret strength |
| `secret set <service>.<field>` M | Hidden prompt, or stdin minus one trailing newline. Never argv. An empty value is `input_required` |
| `secret list` | Service, field and where the value comes from. Never a value |
| `secret rm <service>.<field>` M | Removes a value from the secret store |

### Look

| Command | Behavior |
|---|---|
| `status` | One line per service: up, version, facts, warnings. `version_note` says why a version is not known: Jackett tells it only behind the login, and `status` runs too often to send a password that could be wrong. Without an admin password in Jackett no login is needed. `doctor` tests the password and has the version. `queued` counts downloads, as `queue` does |
| `errors [--since 24h] [--service S] [--limit 20]` | Everything that went wrong, grouped and counted, see below |
| `queue [--service S] [--limit N]` | Radarr and Sonarr queues with progress, ETA and messages, stuck and stalled items first. `activity` says what really happens and `summary` counts it, see below. It reads every page and includes items that the app can't match. A season pack is one item. When the queue changes between two pages it is read again, at most three times in all; after that the service has a `problem`, because items could be missing |
| `queue retry <id> --service S` M | Remove from the client with its data, blocklist, search again. The result has `removed`, `blocklisted` and `search_started`; `null` means that it is not known. When a step after the removal fails, the exit is `partial`. An item that the app can't match is `not_found`, and nothing is changed. When the removal gets no answer, the hint names the queue and the search to start if the item is gone. `--wait` follows the search, see below |
| `queue import <id> --service S [--file ID]... [--yes] [--wait]` M | Imports a finished download that the app does not import by itself, see below |
| `torrents` | Progress, state, rates, peers, ratio, error, and in `stalled` why a torrent is stalled, see below |
| `indexers [--service S]` M | Runs the app's own test of every indexer. It is `mutating` because the app records the result. A disabled indexer is not tested: `passed` is `null` |
| `history [--service S] [--since 7d] [--type T] [--limit N]` | `grabbed`, `imported`, `failed`, `deleted`, `renamed`, `ignored` |
| `logs <service\|source> [--since 1h] [--grep RE] [--errors] [--limit 200]` | From the configured or built-in source. Says so when the source can't reach back to `--since` |
| `check [name]...` | Runs the commands in `[checks]`. Exit code 0 is a pass, a time-out is a failure. Returns `{name, passed, exit_code, duration_seconds, output, output_truncated, problem}`; `output` is the last 64 KiB, without colours and control characters. `exit_code` is `null` and `problem` says why when the check did not start, did not end in time or was stopped by a signal |

**`activity` of a queue item.** `status`, `state` and `health` are the words of the app. It says `downloading` also for a torrent that waits for a slot or has no peers. So `queue` looks up the info hash in every Transmission of the config, each one once in a run, whatever `--service` names.

| `activity` | When |
|---|---|
| `downloading` | It is on its way. `activity_reason` says when nothing comes at the moment |
| `waiting` | For a slot of the download client, a delay profile, the download client itself, or a check of the files |
| `stalled` | Transmission tries and gets no data, see below |
| `paused` | It is stopped in the download client |
| `importing` | It is downloaded, and the app imports it or has yet to |
| `import_blocked` | It is downloaded, and the app does not import it alone: `importBlocked`, or in older versions `importPending` with a warning |
| `failed` | The app calls it failed |
| `unknown` | Neither the app nor Transmission says enough |

- `activity_reason` is never `null` when `progress` is. The app gives no size, and so no progress, for a torrent without metadata.
- For a torrent that no Transmission of the config has, and when one can't be read, the word of the download client counts, and the reason says that nobody could check whether it is stalled. It is never called stalled then. A Transmission that can't be read has its `problem` in `services`, and all items stay.
- `summary` has the number of downloads for each activity over the whole queue, whatever `--limit` is.

**Stalled torrents**, in `queue`, `torrents` and `errors`.

- **A torrent is stalled** when Transmission tries to download it and got no data for `stalled_after_seconds` (24 hours, so that a seeder that is online only in the evening is no alarm). The time starts at the last data or at the last start, whichever is later. Transmission sets the start when a slot gets free, so waiting for a slot never counts. A restart of Transmission sets it too, so for a torrent that never had any data the time of all its runs counts. When Transmission does not tell one of these times, the torrent is not called stalled.
- `errors` shows stalled torrents in `torrent` and not in `queue`, so that it logs in to Transmission once: an old Transmission locks everybody out after 100 failed logins. It also finds torrents there that no app has in its queue.

**`errors`** reads these sections side by side. Its items are `{service, kind, message, count, last_at, indexer, services, messages}`, and `kind` is the section:

| Kind | What |
|---|---|
| `health` | What Radarr and Sonarr say about themselves, without notices, and the warnings that `status` shows for the others |
| `queue` | Stuck downloads |
| `torrent` | Torrents with an error, grouped by the error, and each stalled torrent |
| `check` | Failed checks. `errors` runs them |
| `download` | Failed downloads since `--since`. A season pack counts once. One that was given up with a request ("Manually marked as failed"), as `queue retry` does, is no failure. `history` keeps it |
| `encode` | Files in error and failed jobs since `--since`, grouped by cause. A job that was only cancelled, and whose file is not in error, is no failure. The reports of the first 40 are read, and the rest is one item with their number: failed or only cancelled, nobody looked |
| `guard` | Warnings of the guard since `--since` |
| `log` | Warnings and errors since `--since` in every log source, without known harmless lines |

- `health`, `queue` and `torrent` are wrong now, whatever `--since` is, and their `last_at` is `null`.
- The order is that of the table. The lines of all logs come last, the most frequent first. `--limit` is 20, because a log has a long tail of lines that came once. `total` and `kinds`, the number of items of each kind, count everything that was found, also what the limit leaves out.
- `sections` lists everything that was read: `{section, service, problem}` and the four fields of a log. A section that can't be read is a `problem` there and never silence.
- `ok` is true, and the exit is 0, only when nothing was found and every section was read. A log that does not reach back to `--since` is not a problem: `reaches_since` and the text say it.
- The same cause in two sections is one item only when that is certain: a torrent with the info hash of a queue item that repeats its error, and a health warning that the log of the same service has word for word. Otherwise there are two.
- All log lines about one Jackett indexer are one item, whatever they say and whichever service wrote them. That is certain only by the ID that Jackett gives the indexer, which is the same in every Jackett. It counts only where the app writes it itself: `Exception (ID): `, `CardigannIndexer (ID): ` and `[ID] ` at the start of a message of Jackett, and the path `/api/v2.0/indexers/ID/results/torznab` in the first link of a line that `HttpClient` or `Torznab` of Radarr and Sonarr wrote. A name is not enough, because the user chose it, and `all` or a filter is not one indexer. `count` adds up the lines, `services` has every service, and `messages` is the number of different messages, counted for each service. The message and `service` are the ones of Jackett when it has one, because it asks the tracker itself: then the worst level, then the newest.
- `--service` leaves out the checks and the sources in `[logs.sources]`, because they belong to no service. Stalled torrents belong to Transmission, so name it too. The guard belongs to its Tdarr.

### Download

| Command | Behavior |
|---|---|
| `movie find <title>`, `show find <title>` | Lookup with external ID and library state |
| `movie add <tmdb-id>`, `show add <tvdb-id>` M | `--profile NAME\|ID`, `--root PATH`, `--no-search`; shows also `--monitor all\|future\|missing\|first-season\|last-season\|pilot\|none` and `--anime`. Already present: `changed: false`. A movie without a file is searched again, unless `--no-search`. A show that is present is not searched |
| `movie search <id>...`, `show search <id> [season] [episode]` M | Starts a search. At most 20 movies in one call |
| `movie list [title]`, `show list [title]` | Library entries. A movie has the facts of its file |
| `show files <id> [season]` | The episode files of one show with the same facts, and the episodes of each |
| `movie releases <id>`, `show releases <id> <season> [episode]` | Interactive search: accepted first, then by seeders, with the first rejection reason and a stable `ref` |
| `movie grab <ref>`, `show grab <ref>` M | Downloads exactly that release |
| `movie replace <id>`, `show replace <id> <season> <episode>` M | Deletes that one file and searches again. Without `--yes <file-id>` it only shows what would happen: `input_required` |
| `show monitor <id> <season>` M | Monitors one season and its episodes |

- **Profile and root folder:** the flag, then `defaults`, then the only one that exists. Otherwise `input_required` with the choices. Never a guess.
- **Facts of a file:** `file_id`, `quality`, `languages`, `video_codec`, `resolution`, `cutoff_met`. `null` means not known. They come with the call that `movie list` makes anyway. For shows they need two calls for each show, so `show list` does not have them, and `show files` takes one show.
- **Filters** of `movie list` and `show files`: `--quality NAME` (repeated: one of them), `--without-language NAME` (repeated: none of them), `--larger-than SIZE`. All that are given must fit, and `total` counts what is left. They leave out only what is known not to fit: a file whose quality, language or size is not known stays, also when the app calls it `Unknown`. A movie without a file is left out. The names are read from the app, and one that it does not have is `usage` with the choices.
- **A search for several movies** is one command of Radarr, which searches for one after the other. Several commands would run side by side. Each ID is checked before that, and one that is unknown stops everything. `id` and `title` are `null` for several movies, and `movies` has each of them. `show search` takes no list, because its second and third argument have a meaning.
- **Replace** deletes media, so the confirmation is the ID of the file that was shown. An app never uses an ID again, and the deletion names it, so a file that came in between is safe: `conflict`. One call is one file. A file with several episodes shows all of them, and all are searched. The preview says what the settings of the app do: recycle bin, and whether it stops monitoring. The order is: delete, block the release (`release`), search. Without the block the search can take the same release, and while that download still exists some versions never import it again. The history of the app connects the file with its grab. When it does not, or when the download held other episodes too, nothing is blocked, because the app would then search for a whole season. The block can start a search of the app itself, which skips what is not monitored and swallows an equal one. So for something that is not monitored, mediactl asks again until the search is its own, for at most 10 seconds. When a step after the deletion fails, the next one does not run, the result is `partial`, and the hint has the command for the search.
- **Queue retry** tells the app not to search by itself (`skipRedownload`), because that depends on its settings, and then starts the search. It compares the blocklist before and after, because the app blocks only what it grabbed itself and does not say so. It searches for the season when the download had all episodes of it, else for its episodes.
- **`queue retry --wait`** waits for the search, at most 5 minutes. `search_result` is `grabbed` with the new releases in `new_releases`, `nothing_found` when the search ended and the app took nothing, `failed`, or `unknown`. A new release is a `grabbed` event with a higher ID than the newest event from before the removal, so no two clocks are compared. When the time ends, `problem` is `unknown_outcome` with the command that shows the result, and the exit is `partial`. Without `--wait` both fields are `null`, and nothing more is read.
- **`queue import`** asks the app for the files of the download and where each would go. Without `--yes` it prints this preview and fails with `input_required`. The app itself does not protect this import: it ignores its own rejections and replaces a file that is there. A pack of two movies can have both files at the first one. So `refusals` stops the whole import with `conflict` when two selected files have the same target, a file has no target, it would replace a file (or the app does not tell), or the app rejects it. `--file ID` selects exactly these files and accepts the last two of these reasons, never the first two. Nothing can change a target. The ID is made from the path by the app, so it is the same in the preview and in the import.
- **The import never moves a file of a torrent.** It asks for `copy`, which makes a hard link when the settings and the disk allow it, so the torrent goes on seeding. Only usenet gets `auto`, which can move. Subtitles and other extra files follow the settings of the app.
- The app imports after its answer. Without `--wait`, `changed` and `imported` are `null`, and the text names the command that shows the result. With `--wait` (at most 5 minutes) a file is `imported: true` only when the history of the app has a new import from exactly its path, and `false` when the command ended without one.
- **Release refs** replace list positions. `ref` is the first 12 hex digits of SHA-256 over service, indexer ID and GUID. `releases` stores only `{ref, service, indexer_id, guid, title, expires_at}` in `releases/<ref>.json` in the cache directory. The app forgets a release after 30 minutes, so the record expires then, and each `releases` run deletes expired files. Two parallel searches can't mix, so an agent can't grab the wrong item.
- **The cache is treated as secret**, because a GUID can hold a passkey. `releases` never prints download or magnet URLs. A link in a release title is cut to its host, also in `queue`, `history` and `torrents`, in what Radarr and Sonarr say about their health in `status`, and in every message of `errors`. `grab` accepts only `^[0-9a-f]{12}$`. A record that is missing, expired, or whose hash does not match its name is `not_found`, with the hint to run `releases` again. The record names the service, so `grab` needs no `--service`; one that differs from the record is `usage`.

### Plex

| Command | Behavior |
|---|---|
| `plex sessions` | User, title, progress, device, route (`lan`, `wan`, `relay`), bandwidth, video and audio decision |
| `plex history [--since 7d] [--user U] [--limit N]` | Finished plays. An old Plex can write one play twice, up to a second apart. So two entries of the same item, account and device that are at most one second apart count once, with the newer time. When Plex does not tell one of these, both count |
| `plex users [--local]` | plex.tv shares (accepted or pending) with plays and last play, and the accounts the server knows |
| `plex access [--since 24h] [--user U]` | From the server log: requests, route, client addresses, items played with minutes, relay use, denied requests |
| `plex scan [library]...` M | Refreshes every library, or the named ones |

`plex access` and `logs plex` read `/diagnostics/logs`, one ZIP with every rotated file. Only `Plex Media Server*.log` entries are read, matched by the last part of the name; the name is never used as a path. At most 64 entries and 512 MiB are inflated, counted while inflating and not taken from the ZIP header. Lines are filtered while inflating, so only kept lines stay in memory.

### Encode (Tdarr)

| Command | Behavior |
|---|---|
| `encode status` | Global pause, nodes with workers and progress, libraries with counts and space saved, latest failed jobs |
| `encode pause`, `encode resume` M | The global switch and every node. Tdarr says "OK" whatever it did, so after a change they are read again, and the result shows what Tdarr has. A node that is not as asked has a `problem`. When the second read fails, `paused` and `changed` are `null` |
| `encode errors [--since 7d]` | Files still in error, whatever their age, then failed jobs since that time, with a one-line cause |
| `encode job <id> [--full]` | The job report. The ID is the job, or `<footprint>/<job>`, which also works on a Tdarr without a list of jobs. `file`, `status`, `ended_at` and `node` come from that list, so there they are `null` |
| `encode retry <id or file>` M | Queues a file again whose encode failed. It takes what `encode errors` gives. `not_found` for something unknown, and for a file that is not in the library: another encode would fail too. `conflict` for a file that is not in error, that a worker or the staging section still has, or for a health check. In all these cases nothing is sent. An old staged item of the file is removed first, because it blocks the file |
| `encode guard [--watch]` M | One guard pass, or a loop |

- **Causes:** generic rules (cancelled, permission denied, no space, encoder not available, health check) and the user's `[[encode.causes]] match = "...", cause = "..."`.
- **Guard:** keeps one node idle while Plex transcodes. It never touches another node, and never undoes a pause that it didn't make. One limit: a pause made in the Tdarr page while the guard's hold still exists counts as the guard's own, because Tdarr does not tell who paused a node. `encode pause` is always respected. Transcoding means a session whose video decision is `transcode`. `guard.node` is required. If two connected nodes have that name, or the hold is for another node or service than the config names, the guard changes nothing and fails with `conflict`. Each pass, in order:
  1. Another pass holds the lock: change nothing, `changed: false`, `skipped: "locked"`, exit 0.
  2. Plex or Tdarr cannot be read: send nothing, fail with that kind. The quiet time starts again. When Tdarr can be read and shows the held node running, the hold is forgotten (rule 5), also when Plex cannot be read. An unreadable Plex is never "no transcodes". Tdarr is read last, so that the decision uses a new view of the node.
  3. Tdarr's global pause is on, or the node is not connected: do not change the node.
  4. The node is paused and not held: someone else paused it, do not change the node.
  5. The node is running and held: someone resumed it. Forget the hold and go on.
  6. Busy: pause the node. With `cancel_running = true` and while Plex transcodes, also cancel its transcodes where that is safe, and queue the files again. Health checks go on. Load on the CPU alone never cancels: the node is paused, and what runs goes on to its end. That is also so when the node was paused for Plex, and only the CPU is still busy.
  7. Quiet for `quiet_seconds` since the last pass that was busy or could not see, and held: resume. A clock that went backwards counts as zero quiet seconds.

  Cancelled files are checked on every pass that got past rule 2.
- **A safe cancel.** A cancel stops a flow in the middle of any step, and the flow does not go its way for errors. A flow can move the original out of the library before it moves the new file in, so a cancel there leaves the library without the file. So the guard cancels a job only when all of these hold, and it looks at them again right before each cancel:
  - Its staged item says that it is in an encode step. In a flow that is one of four plugins of Tdarr which write only into the cache (`ffmpegCommandExecute`, `handbrakeCustomArguments`, `runClassicTranscodePlugin`, `basicVideoOrAudio`), found from the steps that ended and the lines between them. A plugin of the user is no encode step, because nobody knows what it does. The name, the percentage and the `CLIType` of the worker do not count: they can be old, or from the step before.
  - Tdarr's guess of the time left is at least 5 minutes. This is only a distance to the end, for the time between the look and the cancel.
  - Tdarr can read the file at its place in the library.

  Anything else, also something that is not known: the job goes on, `kept` says why, and the next pass looks again. When the file can't be checked because of an error, that job is not cancelled, and the pass fails with that error.
- **After a cancel** the guard looks for the file in the library before it queues it again. When the worker is gone and the file is not there 30 seconds after the cancel, it is in `missing_files`, in the text of each pass, in `encode status`, and in `errors` whatever `--since` is. It is not queued. The warning ends when the file is at its place again, or with `encode resume`: a file that came back under another name can't be recognized. When Tdarr can't tell whether the file is there, it is not queued either, and after an hour the guard gives up with a warning.
- **Requeue.** A file is queued again only when two records agree: its file record, and the staging section. In a classic library a cancelled job leaves the file at `Queued`, but its staged item becomes `transcodeCancelled` and blocks the file until the item is reset. In a flow library the item goes away and the file becomes `Transcode error`, on a new Tdarr also after a first requeue. So each cancelled job is recorded with its file before the cancel. On every later pass, a staged item of that job is reset, and without one a file in `Transcode error` is set to `Queued`. The record is dropped when at least 30 seconds have passed, the worker is gone, no staged item of the job is left, and the file is queued or finished. A file that Tdarr does not know keeps its record, because Tdarr can give an empty answer for a file that is there. After an hour the guard tries one last time and drops the record with a warning that `errors` shows.
- **Crash safety.** State is `guard.json` in the state directory (atomic write, fsync). The lock is `File::try_lock` on `guard.lock`, which the kernel drops when the process dies. Intent is written before the request: `pausing` before the pause, the file and the job right before each cancel. The next pass finishes what it finds, so a pass killed at any point is repaired by the next one.
- **Damaged state.** A state file that is damaged or from a newer version stops the guard with `conflict`, and nothing is changed. `encode pause` and `encode resume` for the guard's Tdarr put a damaged file aside as `guard.json.damaged`, but only after every change in Tdarr succeeded. Until then the guard goes on to fail. They refuse a newer file.
- **CPU.** `cpu_command` prints the percentage of CPU used by work other than Tdarr, from 0 to 100. Above `max_cpu_percent` counts as busy; the node resumes below `resume_cpu_percent`. The command runs only when Plex is quiet. If it gives no number from 0 to 100, the pass fails and changes nothing. `max_cpu_percent` is required with it, and `resume_cpu_percent` defaults to it. A resume limit of 0 is `not_configured`, because the node could never resume. The figure that Tdarr reports is not used, because it includes the node's own encodes and the guard would switch itself on and off.
- **Plex refresh.** With `refresh_plex_seconds`, the libraries are refreshed when Tdarr's transcode count has grown, at most that often. A library that fails keeps no other from its refresh. The first pass only stores the count.
- **`--watch`** emits one result for each pass every `interval_seconds`. A failed pass is emitted as an error and the loop continues.
- `encode pause` and `encode resume` take the guard lock and clear the hold. Only `encode resume` keeps the hold on a node that is not connected at that moment, and says so: when the node comes back paused, the guard still knows that the pause is its own. A hold on a service that is no longer in the config is cleared by the command for the guard's Tdarr. The last 200 actions and warnings are in `guard.json`; `encode status` shows the hold.

### Settings as code

| Command | Behavior |
|---|---|
| `config export --dir D` M | Writes each app's settings as stable, sorted JSON without secrets, row IDs or runtime state |
| `config diff --dir D` | What `apply` would change. Exit 21 if anything |
| `config apply --dir D --yes` M | Creates and updates. Never deletes. Never turns on Tdarr library processing. Without `--yes`: `input_required` |

**Layout:** `D/<service>/<area>.json`.

- Radarr, Sonarr: tag, customformat, qualityprofile, qualitydefinition, releaseprofile, delayprofile, rootfolder, downloadclient, indexer, notification, config-naming, config-mediamanagement, config-indexer, config-downloadclient.
- Plex: prefs, libraries. Transmission: session. Tdarr: global, libraries.
- Jackett (needs `admin_password` when Jackett has one): server, `indexers/<id>`.

**Identity.** Tag by label, root folder by path, Tdarr library by `_id`, quality size by quality name, delay profile by order, everything else by name. A release profile can be without a name: it belongs to the only one of the app with the same content. When exactly one is left on each side after that, those two belong together, unless the one in the file is a copy of a profile that already has its counterpart. When the app has none left, it is a new one. In all other cases mediactl does not guess: the item is `skipped` with `ambiguous`, and the user gives the profile a name. References to other items are written as names. Apply resolves them in this order: tags, custom formats, quality profiles, the rest. An unresolved reference is `not_found` before anything is sent.

**The result.** Each item has `service`, `area`, `item`, `action` (`create`, `update`, `skip`), `fields`, `runs_program`, `changes_access`, `reason` and `warnings`; `apply` adds `changed` and `problem`. `fields` names what differs and never shows a value, because a value of the app could be a secret that nobody recognized. `reason` says why an item is not completely as the file says: `secret_needed`, `stored_credentials`, `runs_program`, `changes_access`, `different_type`, `unsupported_change`, `unknown_item`, `ambiguous`, `test_failed`, `stopped`. The list has `warnings` for what the files do not cover: items that are only in the app, settings that this version does not have, services without an export.

**Files are input from outside.** `diff` and `apply` read and check all of them before they connect to an app. Not valid is `usage`: a symlink, a file over 4 MiB, an unknown area, a wrong form, a secret in plain text, a `.mediactl-export` of another app or format. Some mistakes show only beside the settings of the app: another type of value than the app has, or a plain text where the app has a secret. They are `usage` too, before anything is sent to any app.

**Export owns only `D/<service>/`.** It never renames, changes or deletes anything else in D.

1. Build every file in memory. Replace each secret with `{"secret": true}`: in Radarr and Sonarr every field whose `privacy` is not `normal`; in Jackett every item whose `id` looks secret, every text except the site link, and every type that mediactl does not know, because Jackett has the same type for a password and a user name. A warning names the ones whose `id` says nothing; elsewhere every key that looks secret, at any depth. A field of Radarr or Sonarr without a known `privacy` is a secret too, and a warning names it. So is a value that looks like one although the app calls it normal: a login or a token in an address, the address of a chat connection, the headers of a webhook.
2. Search each file for every registered secret: one of 6 or more characters anywhere, and any secret that is a whole JSON string value, also a shorter one or one that is equal to a word of mediactl's own. A hit aborts before anything is written, and names the file and key, never the value.
3. Refuse with `conflict` when `D/<service>` is a symlink, or exists without the `.mediactl-export` file that export writes.
4. Write `D/.<service>.new-<random>/`, rename the old directory to `D/.<service>.old`, rename the new one in, then remove the old one. The next export repairs what a crash left.

**Secrets on apply.** On update, a marked field is sent back as the app's own GET returned it, so the app keeps its value. On create, a marker is filled only when the item's address equals the `url` or an `also_known_as` entry of a configured service, and the field is that service's own secret. A field name alone never selects a secret. When the address of an item changes, its secret belongs to the old address, so the item is treated like a new one, and the plan says so. Any other marker makes the item `skipped` with `reason: "secret_needed"`; the rest is applied and the result is `partial`.

**Settings that run programs.** Transmission script settings and Custom Script connections make an app host run a program. `config diff` marks them `runs_program: true`, and `apply` skips them without `--allow-scripts`, because D may come from someone else. The kind of a connection (`implementation`, `configContract`) can have only ASCII letters and digits, so another spelling cannot hide a program. The source and the pinned version of the community plugins of Tdarr count too. So do the settings of a Tdarr library that say what the encoder and the plugins do and to which files: `preset`, `ffmpeg`, `handbrake`, `pluginIDs`, `flowId`, `decisionMaker`, `folder`, `output` and `folderToFolder*`. They are an item of their own, so the other settings are applied without the flag. A new library with one of them needs the flag.

**Settings that change the access.** Some settings weaken the access to an app or decide where logins go, now or later. `config diff` marks them `changes_access: true`, and `apply` skips them without `--allow-access`. The two flags do not include each other. They are an item of their own, so the other settings are applied without the flag. The direction of a change does not count: a file that closes something needs the flag too.

| App | Settings |
|---|---|
| Plex | `customConnections`, because clients send their tokens to each address in it. `secureConnections`, `DisableTLSv1_0`, `customCertificate*`, `DlnaEnabled`, `RelayEnabled`, `TreatWanIpAsLocal`, `LanNetworksBandwidth`, `WebHooksEnabled`, `allowMediaDeletion`, and `ButlerDatabaseBackupPath`, because the database holds tokens. Others with this effect are hidden in the versions that were seen, so a file can't set them. They are on the list in `src/settings/plex.rs` in case another version shows them |
| Transmission | `anti_brute_force_enabled` and `anti_brute_force_threshold`. Its login and its list of allowed addresses can't be changed over RPC |
| Jackett | `flaresolverrurl`, `proxy_type`, `proxy_url`, `proxy_port`, `omdburl` and `baseurloverride`, because the logins that somebody adds later go there too. `cors` |
| Tdarr | `enableUnmappedNodes`, because the server then sends the files of the libraries to nodes |
| Radarr, Sonarr | None: their login, certificate check and proxy are in no area. The secret of a connection never moves to another address, see above |

**What a file cannot set.** Plex: preferences that Plex hides, because they identify the server and Plex refuses some of them; and `allowedNetworks`, because who is in there needs no login. A Plex library is created, but a changed one is `skipped` with `unsupported_change`. Tdarr: the login, the pause switches, and a processing switch that is off. A new library starts with all three off. Jackett: the port and the addresses where it listens; its own API key and admin password, where anything but a marker is `usage`; its proxy or OMDb address while it has a login for the old one; the base of its links, because they carry the API key; and the proxy and FlareSolverr while an indexer in use has a login (`stored_credentials`), because its requests go through them. Without such an indexer they need `--allow-access` and have a warning.

**After a write** to Plex, Tdarr, Transmission or Jackett, mediactl reads the settings again, because these apps can answer with success and keep the old value: `rejected`, with the names of the settings that were not taken. One request can hold several settings, so `changed` is `true` when the app took at least one of them. When that read fails, it is `unknown_outcome`, and `changed` is `null`. Radarr and Sonarr are not read again, but their answer must be empty or JSON: a web page with the status 200 is `bad_response`, and nothing is saved. After a lost answer the rest of that service is not sent and has the reason `stopped`.

An indexer, download client or connection whose test fails is saved disabled and reported. Jackett indexers with stored cookies or credentials are `skipped`. Jackett is applied last, because it may restart.

### Tool

`api <service> <path> [-X M] [-d JSON|@file|-]` M, `schema [command]`, `skill show [file]`, `skill install [--dir D]` M, `completions <shell>`.

- `api` is always `mutating`: a GET on a Plex refresh path starts a scan. The method is GET, or POST with `-d`.
- **`api --read-only`** lets only calls through that are known to change nothing. The list is in `src/commands/api/read_only.rs`, for each app, and the hint of a refusal shows it. It is taken from the source of the apps, and for Plex and Tdarr, which are closed, from calls that were seen. Anything else is `usage`, before a secret is read or anything is sent, and before the body is read when the path can't have one. The method alone never decides. The path must be written like the one in the list: an encoded character, `//`, `..`, `;`, a slash at the end or a capital letter does not fit. Plex takes only known names in the query, because some start work (`checkFiles`), and Jackett exactly one `t` with `caps` or `indexers`, and `configured`. `--data @file` is refused, because the file could be one with secrets. A POST needs a body that only reads: `cruddb` of Tdarr with `getAll` or `getById` on some collections, and `sessions.list` of FlareSolverr. A search of an indexer and calls whose answer is made of secrets are not on the list, although they are reads.
- `mutating` stays `true` for `api`, because the specification has one value for a command, and `false` is a promise for each call of it. `schema` has `read_only_with` beside it: the argument with which the command changes nothing, or `null`. `api` is the only one that has it.
- `path` for each app. Radarr and Sonarr: below `/api/v3/`, unless it starts with `api/`, `ping` or `feed`. Tdarr: below `/api/v2/`, unless it starts with `api/`. Plex, Jackett, FlareSolverr: below the service URL.
- Jackett gets its key added, except on the management API: every path below `api/v2.0/` but the search results (`indexers/<id>/results`). That one gets the login cookie. It needs `admin_password` when Jackett has a password; without it the call is `not_configured`.
- Transmission: the RPC method, `-d` is its arguments, and `-X` is `usage`. The answer is the content only, without the `arguments` or `result` around it. The names in the request and in the answer are those of the protocol: `snake_case` from 4.1 on, `camelCase` and `kebab-case` before.
- A JSON answer is returned as it is, apart from redaction. Any other body is `{"body","content_type"}`. A `-d` body that contains `<redacted>` is refused with `usage`, because sending it would overwrite a real secret.
- A body that holds a credential goes through `-d -` or `-d @file`. The skill says so.
- `skill install` replaces only `<dir>/mediactl/`, and only when the SKILL.md in it is mediactl's own. It writes like `config export`: beside the old one, then a rename, and the next install repairs what a crash left.

## 6. Adapters

An adapter knows one app: type, default port and path, container image names, secret fields and where to find them, key files, fingerprint, `check`, `report`, authenticated requests, and log source. Radarr and Sonarr share one.

- **Radarr and Sonarr** answer the same calls, so `doctor` and `status` compare the `appName` with the configured type. Another name is `bad_response`.
- **Transmission** speaks two protocols. The 409 handshake header `X-Transmission-Rpc-Version` of 6 or more selects JSON-RPC 2.0 with `snake_case`. Anything else gets the original protocol. An expired session ID is renewed once per call. An answer without `result` and without `error` is not from Transmission.
- **Jackett** answers errors with HTTP 200 and an `<error code>` element. Codes below 200 are `auth`. Its management API ignores the API key and needs a cookie from the admin login.
- **Tdarr** may run without a login, so its key is optional. `get-nodes` has one reader for all commands. A node whose entry does not say whether it is paused stays in the list with `paused: null`, and `status` has a warning. A worker that can't be read, or whose job can't be read, is left out and counted: `encode status` has the number in `unread_workers`, and `status` has a warning. The rest of the node stays as it is. In both cases only the guard fails, and only when it is its own node, so it never acts on fewer workers than Tdarr has. A worker without a file and a job is not active.
- **Built-in log sources over HTTP:** Radarr and Sonarr log files (all rotated files), Plex log bundle, Jackett (latest 200 entries, needs `admin_password`), Tdarr server log (latest 100 KB). Transmission and FlareSolverr have none.

## 7. Logs

`LogSource` yields `LogLine { time: Option<Timestamp>, level: Option<Level>, text }`. Sources: `api`, `docker = "name"`, `kubernetes = { namespace, target, context?, kubeconfig? }`, `journald = "unit"`, `file = "path"`, `command = [...]`. A path is relative to the config. Names that start with `-` are rejected. `[logs.sources.<name>]` defines a source that belongs to no app, for example a backup unit; `logs <name>` and `errors` read it.

**Time.** Docker and Kubernetes give UTC timestamps. journald uses `-o short-iso-precise`. `errors` reads Radarr and Sonarr from `/api/v3/log`, in UTC. Everything else is the local time of the app: the zone is `timezone` when set, first the one of a `file` or `command` source, then the one of the service. Otherwise it is derived: a local time of the app is compared with the moment that it stands for, and the difference must be within 2 minutes of a multiple of 15 minutes. Otherwise `--since` is not applied, and the result says so. For Tdarr, the local time comes from its clock. For the others it is the time of the newest line, and when that was written is known from:

| Source | Time of the newest line |
|---|---|
| Radarr, Sonarr | `lastWriteTime` of the log file |
| `file` | The modification time of the file. A copy or a `touch` changes it, and then the difference looks like any zone. So the zone is derived only when it is UTC or the one of this machine |
| Plex | The HTTP `Date` header, but only when the end of the newest file holds a request of this run, see below. Without debug logging it does not, and the zone is not derived |
| Tdarr | Not needed, see below |
| `command` | Not known |

The `Date` header alone is not enough for an idle app: when its newest line is three hours old, that looks like another zone. So mediactl asks Plex for `/diagnostics/logs?mediactl=<16 random hex digits>`, new for each run, and looks for exactly this request in the log. The path alone would also find the request of an earlier run. The value is not a secret. When Plex answers 400 or 404, mediactl asks once more without the parameter, and the zone is not derived. Plex can pack the log before the line about this request is in it. When the line is missing, the service has no `timezone`, Plex took the parameter and its log has lines about other requests, mediactl asks once more after 200 ms, with a new value and within the time limit of the service. The second log is then the result. It has the line about the first request, about the second one, or both, and each is compared with the `Date` of its own answer. When the second request fails, the first log is the result. When no line is there, the zone is not derived. The lines about both requests are not in the result of `logs` and `errors`, and `plex access` does not count them as a request, a user or an address. Requests of earlier runs do count.

An idle Tdarr writes about one line an hour, so nothing tells when its newest line was written. But `POST get-time-now` answers with the local time of the server, in milliseconds as if it were UTC. The offset is the difference to the `Date` header of the same answer. mediactl makes this call only when the service has no `timezone` and the newest line has a local time. The zone is not known when the call fails or gives no such number, and when the newest line would be more than 2 minutes in the future. The log is shown in any case.

A derived zone is a fixed offset. Times from before a change of daylight saving time are one hour off, and the text output says so for each derived zone. With `timezone` such a change is followed.

One log can have times with and without a zone. A time without one uses `timezone`. When that is not set and the newest line has a zone, `since_applied` is false, because lines passed that nobody could check. Radarr, Sonarr and Tdarr write local times, so there the newest local time counts, and not a time with a zone inside a message.

Every `logs` result has `time_zone_source: "source"|"config"|"derived"|null`, `since_applied`, `reaches_since` and `oldest_at`. `reaches_since` is `null` when it can't be told: the zone is not known, the source has no line at all, or a container, a cluster or the journal did not answer the question for its oldest line. For `errors` it is `false` when Radarr or Sonarr has more than 50,000 warnings since `--since`: then `oldest_at` is the oldest one that was counted. `--limit` keeps the newest lines. `--grep` sees the text as it is shown, after redaction, so a pattern can't be used to guess a secret. An item has `cut: true` when its line was too long and the end is missing.

`logs` shows a line as it is, also its links, because the path of a request says what failed. Two things are hidden: what the redactor knows, and the passkey in an announce link, see Secrets. A passkey in another link of a tracker, for example of a feed or a download, stays readable unless its parameter has a name such as `passkey`. In `errors` a link keeps only its host, because its result is what people paste into an issue.

A text that is cut can begin or end inside a secret, and half a secret is not recognized. So every text is cut only after its secrets are hidden: the lines of a log, the words of an app in a message, and a link that is cut to its host. `logs`, `errors` and `encode job` know the secrets of every service by then. Another command knows those of the services that it has used so far, so there the words of an app are also cut between two words, and a single word that is too long is replaced by a note. A secret with spaces that belongs to another service can still be cut in that case. What a log program says about itself is shown from its first whole line. The first line of the Tdarr log is left out when it has no time.

A line without its own time belongs to the line above it. Docker and Kubernetes put a time on each line. There, an indented line belongs to the line above it when both came within 10 ms, or when it is a line of a stack trace (`at ...`). `--errors` keeps warnings and errors, and drops known harmless lines: a built-in list per app, plus `[logs] ignore = ["regex"]`. A pattern of the built-in list counts only where the message of the app begins, so a title or a path that the app repeats can't hide a problem. For Plex it may follow the names in square brackets that Plex writes first, such as `[Req#1d]` or `[MediaProviderManager]`: they have no space and no quote, and the pattern must come directly behind them. A pattern that ends the line too, such as the one for the file that Plex deletes after each answer of its log, leaves no room for other words. A pattern of the user counts anywhere.

Grouping replaces numbers, hex strings, UUIDs and random IDs, then counts. A random ID looks like a name, so it counts only where Tdarr writes one: `[arE8MMo]`, `Job A2YIDou`, and `Tdarr_Server - 5fpszHc:` at the start of a message. Behind `EXTERNAL` it counts also when it looks like a word. A message starts behind the time and the level that the app wrote, also in the log of a container. When the zone of a log is not known, the message in `errors` keeps the local time of the app, because `last_at` is `null` then. Anywhere else, also in a path, only the digits are replaced, so two names or two paths are two groups unless only their numbers differ. The HTTP status and the version in a path (`/api/v2`) stay, so another status is another group.

## 8. Tests

1. **Unit tests** beside the code.
2. **Integration tests** run whole commands against fake apps: success, wrong key, app down, slow app, HTML answer, empty library, one app of several broken. Every mutating command has a test that asserts the exact request it sends, and one that proves it sends nothing when it must not. With `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` set to a fake, the fake gets no connection. A redirect to a second fake causes no connection to it.
3. **Property tests:** redaction never lets a registered secret of 6 or more characters through in any of its forms, and never changes the JSON structure; URL building never leaves the origin; parsers never panic on arbitrary bytes; config edits keep unrelated text.
4. **Contract tests:** the schema validates against The CLI Spec; each JSON result has every declared output field, on every element of `items`; the skill and README name only real commands and flags.
5. **End-to-end tests** against real apps in containers, with writes. Never against a user's stack. They run the oldest supported and the latest version of each app, and `doctor` warns below the oldest.
6. **Guard tests** kill a pass between every two steps and prove that the next pass repairs it.
7. **Platforms.** `ci.yml` runs the tests on Linux x86_64 and arm64 (glibc) and on macOS x86_64. It also builds the static musl program and builds with the `rust-version` of `Cargo.toml`. `release.yml` runs the tests on every target of a release: Linux x86_64 and arm64 with musl, macOS arm64 and x86_64. macOS on arm64 is only there, because its machines are often not available.

## 9. Release

A `v*` tag builds each target on its own kind of machine with `--locked`, runs the tests there, runs the packaged binary, and publishes a GitHub release with one archive per target, `SHA256SUMS`, `install.sh` and a build provenance attestation. The release stays a draft until every file is attached. Every action is pinned by commit, and only the publish job can write. CI runs `cargo deny` for advisories, licenses and sources.

`install.sh` comes from the release, not from a branch. Its body is one function that is called on the last line, so a cut download runs nothing. It checks the SHA-256 and installs with a rename, so an upgrade is safe while mediactl runs. `MEDIACTL_VERSION` can have only digits, letters, `.`, `+` and `-`, because a slash in it could lead to a release of somebody else. `MEDIACTL_BASE_URL` names another place with the same files, only with `https://` or `file://`; the lab uses `file://`. The checksum finds a damaged download. It does not prove the origin, because it comes from the same place; `gh attestation verify` does, and the README shows how. No package registry.

## 10. Not carried over

The private script that came before mediactl also showed Kubernetes pods and warning events, the last backup, and the size of a folder of originals. These belong to one site. `[checks]` and `[logs.sources]` cover them.
