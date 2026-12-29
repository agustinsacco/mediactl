# The config file

`~/.config/mediactl/config.toml`, or the file in `MEDIACTL_CONFIG`. mediactl never reads a config from the current directory, because a config can run commands. Prefer `mediactl init` over editing the file. It keeps comments.

```toml
version = 1
ca_file = "/etc/ssl/home-ca.pem"            # optional: trust a private certificate authority

[services.radarr]                           # the name starts with the app, or set type = "radarr"
url = "http://192.0.2.10:7878"
api_key = { env = "RADARR_API_KEY" }

[services.transmission]
url = "http://192.0.2.10:9091/transmission/rpc"
username = "admin"
password = { file = "/run/secrets/transmission" }

[services.plex]
url = "https://plex.example.com"
token = { command = ["op", "read", "op://home/plex/token"] }
headers = { CF-Access-Client-Id = { env = "CF_ID" } }   # for a proxy in front of the app
timeout_seconds = 10
```

An unknown key is an error. Leave out the apps that the user does not have.

## Secrets

| App | Its secrets |
|---|---|
| Radarr, Sonarr, Tdarr | `api_key` |
| Plex | `token` |
| Transmission | `username`, `password` |
| Jackett | `api_key`, and `admin_password` for `config`, `logs` and the version, when Jackett has one |
| FlareSolverr | None |

A secret is read from the first of these that is there:

1. The field in the config.
2. The variable `MEDIACTL_<NAME>_<FIELD>`, for example `MEDIACTL_RADARR_4K_API_KEY` for `api_key` of `radarr-4k`.
3. The private file that `mediactl secret set` writes.

| Form in the config | Meaning |
|---|---|
| `{ env = "NAME" }` | An environment variable. Checks and log commands do not get this variable |
| `{ file = "/path" }` | A file. A relative path starts at the directory of the config |
| `{ command = ["program", "argument"] }` | The output of a program. There is no shell |

A file or a program can give more than the secret. Add `match` with one group to pick it out, and `encoding = "base64"` to decode it:

```toml
api_key = { file = "/srv/radarr/config.xml", match = "<ApiKey>([^<]+)" }
```

## More than one of an app

Give each a name that starts with the app: `radarr`, `radarr-4k`. For a command that needs one of them, set `default = true` on the usual one. `enabled = false` turns a service off without removing it.

## Files

The config and its directory must not be writable by other users. A config that holds a secret itself must also not be readable by them: `chmod 600`. Otherwise every command fails with `insecure_config`.

## Useful keys of a service

| Key | Use |
|---|---|
| `defaults = { profile = "HD-1080p", root_folder = "/movies" }` | Radarr and Sonarr: what `movie add` and `show add` use without a question |
| `timezone = "Europe/Madrid"` | The zone of the app, when `logs` can't tell it |
| `logs = { docker = "transmission" }` | Where the log is. Also `{ kubernetes = { namespace = "media", target = "deploy/plex" } }` (add `kubeconfig = "/path"` when `kubectl` does not find the cluster by itself, and `context = "name"` for one that is not its default), `{ journald = "plexmediaserver" }`, `{ file = "/var/log/app.log" }` or `{ command = ["program", "argument"] }`. The last two can also have `timezone`. Each can have `timeout_seconds`, the default is 60 |
| `also_known_as = ["http://jackett:9117"]` | The address that other apps use for this service. `config apply` needs it to fill in a secret |
| `plex_tv = false` | Plex: never ask plex.tv |
| `stalled_after_seconds = 172800` | Transmission: how long a torrent tries without any data before it counts as stalled. The default is 24 hours |
| `timeout_seconds = 60` | For a slow app. The default is 30 |
| `proxy = "http://192.0.2.1:3128"` | The proxy to the app, `http` or `socks5`, without a login. mediactl ignores `HTTP_PROXY` and similar variables |

## Optional parts

```toml
[guard]                                     # for `mediactl encode guard`
node = "my-gpu-node"
cancel_running = true                       # while Plex transcodes, also cancel encodes that run, and queue them again

[checks.disk]                               # for `mediactl check` and `mediactl errors`
command = ["/usr/local/bin/check-disk"]     # exit code 0 is a pass
timeout_seconds = 10                        # the default is 60

[logs.sources.backup]                       # for `mediactl logs backup` and `mediactl errors`
journald = "backup.service"                 # or file = "/path" with timezone = "Europe/Madrid"

[logs]
ignore = ["Known and harmless: .*"]         # regular expressions, for --errors

[[encode.causes]]
match = "moov atom not found"
cause = "the source file is damaged"
```

More keys of `[guard]`:

| Key | Use |
|---|---|
| `tdarr`, `plex` | The names of the services, when there is more than one of an app |
| `quiet_seconds` | How long nothing must need the machine before the node goes on. The default is 300 |
| `interval_seconds` | The time between two passes of `--watch`. The default is 60 |
| `cpu_command`, `max_cpu_percent` | A program that prints the CPU use of everything but Tdarr, from 0 to 100. Above the limit the node is paused. Both or none |
| `resume_cpu_percent` | Below this the node may go on. The default is `max_cpu_percent` |
| `refresh_plex_seconds` | Refresh the libraries of Plex after new encodes, at most this often. Off without it |

A command here runs with the rights of the user, and must only read. Ask the user before you add one.
