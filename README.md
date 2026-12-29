# mediactl

One CLI for a self-hosted media stack: **Radarr, Sonarr, Transmission, Jackett, FlareSolverr, Plex and Tdarr**. For people and AI agents. Use it with all of these apps, or only the ones you have.

```console
$ mediactl status
plex  up  1.41.0.8992  streams=3  transcoding=1
radarr  up  5.14.0.9383  free=2.5TB  queued=3
  ! warning: Indexer is slow
tdarr  up  2.35.02  active_jobs=2  nodes=2  paused_nodes=["cpu"]
transmission  up  4.1.0  active=2  down=1.5MB/s  torrents=9  up=0B/s
```

> **Early version.** Commands, flags and JSON fields can still change before 1.0. The release notes say when they do.

## Install

Linux and macOS, x86_64 and arm64:

```bash
curl -fsSL https://github.com/agustinsacco/mediactl/releases/latest/download/install.sh | sh
```

The script checks the SHA-256 of the download, and installs to `~/.local/bin`. It needs no root.

**By hand:** download the archive for your machine from [Releases](https://github.com/agustinsacco/mediactl/releases), unpack it with `tar -xzf`, and move `mediactl` to a directory in your `PATH`.

**Where does the file come from?** The checksum finds a damaged download, but does not prove its origin. The GitHub CLI does:

```bash
gh attestation verify mediactl-linux-x64.tar.gz --repo agustinsacco/mediactl
```

**macOS:** the program is not notarized by Apple. If you downloaded the archive with a browser, macOS refuses to start it. After you verified the file, remove the mark of the browser: `xattr -d com.apple.quarantine mediactl`. The install script does not have this problem.

### From source

With [Rust](https://rustup.rs) 1.95 or newer and a C compiler, in a copy of this repository:

```bash
cargo install --locked --path .
```

## Start

```bash
mediactl init      # finds your apps, asks for their keys, and tests them
mediactl doctor    # says what is wrong with an address or a key, and how to fix it
mediactl errors    # everything that went wrong in the last 24 hours
```

`init` looks at the default ports of this machine, and asks Docker and Kubernetes when their tools are there. It does not scan your network. Add an app on another machine by its address:

```bash
mediactl init --add radarr=http://192.0.2.10:7878
mediactl secret set radarr.api_key
```

## What it does

### Find out what is wrong

`errors` reads the health of the apps, stuck and failed downloads, torrents, encodes and logs, and says it once with a count.

```console
$ mediactl errors
health    sonarr  1x  -                     No indexers available with RSS sync enabled, Sonarr will not grab new releases automatically
queue     sonarr  1x  -                     Pioneer.One.S01E03.1080p.WEB-DL.DD5.1.H264-SHORT: No audio tracks detected; Sample
log       sonarr  1x  2026-12-27T23:06:31Z  SonarrErrorPipeline: Request Failed. POST /api/v3/release: Resource temporarily unavailable (transmission:9091)
```

`mediactl logs <service>` shows the log of one app. `mediactl check` runs your own checks from the config.

### Movies, shows and downloads

```console
$ mediactl show find 'pioneer one'
tvdb=170551  in library, id=1  ended  Pioneer One (2010)
tvdb=71547   -                 ended  One by One (1984)

$ mediactl queue --service radarr --limit 1
radarr  id=1209783419  import_blocked  100%  eta=-  Tears.of.Steel.2012.1080p.WEB-DL.DD5.1.H264-SHORT.mkv
  ! One or more movies expected in this release were not imported or missing
  ! Sample
1 downloading, 1 stalled, 1 import_blocked
1 of 3. Add --limit for more
```

`movie add` and `show add` add a title and search for it. `movie releases` and `movie grab` let you pick the release. `movie list --quality CAM`, `--without-language English` and `--larger-than 15GB` find bad files, and `movie replace` deletes one and searches again. `queue` asks Transmission too, so it tells a dead torrent from one that waits for a slot. `queue retry` gives up a bad download and searches for another one. `queue import` imports a finished download that the app holds back, after a preview.

### Plex

```console
$ mediactl plex sessions
Ann  Lab Test Film (2020)  2%  state=playing  device=Lab Device  route=lan  bandwidth=87.3kB/s  video=transcode  audio=transcode

$ mediactl plex access --since 1h
Ann  requests=30  first=2026-06-15T11:00:00Z  last=2026-06-15T11:29:00Z
```

Also: `plex history`, `plex users` and `plex scan`.

### Encodes

```console
$ mediactl encode status
lab-node  running  workers=1
  0%  transcodecpu  /media/tdarr/long.mkv
Films  processing=on  files=3  queued=0  transcoded=1  not_required=1  errors=1  saved=99.4kB
saved in total: 99.4kB
```

`encode errors` says why an encode failed, and `encode retry` queues the file again. `encode guard` keeps a Tdarr node idle while Plex transcodes.

### Settings as files

```console
$ mediactl config diff --dir settings
radarr  update  indexer Lab  priority
radarr  update  config-naming config-naming  standardMovieFormat
```

`config export` writes the settings of your apps to files without secrets, for example for git. `config apply` brings them back. It never deletes anything.

### Everything else

`mediactl api radarr 'movie?tmdbId=603'` calls any endpoint of an app, with the credential added. With `--read-only` it sends only calls that are known to change nothing. Every command has `--help`, and `mediactl completions <shell>` prints a completion script. For bash: `source <(mediactl completions bash)`.

## AI agents and scripts

Give your agent the skill:

```bash
mediactl skill install                        # ~/.agents/skills
mediactl skill install --dir .claude/skills   # another place
```

In a pipe, the output is JSON, except for texts such as the skill and the completions. Errors are JSON too, with a stable `kind` and exit code, and a hint. `mediactl schema` describes every command, and says whether it changes something, so you can allow the ones that only read. It follows [The CLI Spec](https://clispec.dev).

## Config

`mediactl init` writes `~/.config/mediactl/config.toml`. You can also write it yourself:

```toml
version = 1

[services.radarr]
url = "http://192.0.2.10:7878"
api_key = { env = "RADARR_API_KEY" }

[services.plex]
url = "http://192.0.2.10:32400"
token = { command = ["op", "read", "op://home/plex/token"] }

[guard]
node = "my-gpu-node"
```

Every key is in [the config file](skills/mediactl/references/config.md).

## Versions

The tests run every command against the real apps, in the oldest and the latest version below. Older versions may work. `doctor` warns about them.

| App | Oldest | Latest |
|---|---|---|
| Radarr | 5.0.3 | 7.1.2 |
| Sonarr | 4.0.0 | 4.0.20 |
| Transmission | 3.00 | 4.1.5 |
| Jackett | 0.21.1594 | 0.25.295 |
| FlareSolverr | 3.3.13 | 3.5.2 |
| Plex | 1.32.8 | 1.43.6 |
| Tdarr | 2.17.01 | 3.14.00 |

## Security

- The config can point at an environment variable, a file, or a password manager. `mediactl secret set` stores a value in a file that only you can read. That file is not encrypted.
- mediactl does not take a secret as an argument, and hides the secrets that it knows in its output.
- It sends a credential only to the address of its app. The one exception: `mediactl plex users` sends the Plex token to plex.tv, to ask for your shares. `--local` turns that off.
- On a machine with other users, another program can take the port of an app that is stopped, and mediactl then sends the key of the app to it. `https` with a certificate that you trust prevents that.
- It refuses a config that another user can change, because a config can run programs.
- Use `https` or a trusted network. With `http`, others on the way can read the keys.
- It sends nothing about you or your stack to anybody else.

## Uninstall

```bash
rm ~/.local/bin/mediactl
rm -r ~/.config/mediactl ~/.cache/mediactl ~/.local/state/mediactl   # config, stored secrets, cache, state of the guard
rm -r ~/.agents/skills/mediactl                                      # the skill, if you installed it
```

## License

MIT
