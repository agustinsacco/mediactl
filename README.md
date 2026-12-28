# mediactl

One CLI for a self-hosted media stack: **Radarr, Sonarr, Transmission, Jackett, FlareSolverr, Plex and Tdarr**. For people and AI agents. Use it with all of these apps, or only the ones you have.

> **Early version.** Setup, health and raw API access work. The other commands in the [design](docs/design.md) are being written.

## Install

Linux and macOS, x86_64 and arm64:

```bash
curl -fsSL https://github.com/agustinsacco/mediactl/releases/latest/download/install.sh | sh
```

The script checks the SHA-256 of the download, and installs to `~/.local/bin`. It needs no root and no other software. You can also download an archive from [Releases](https://github.com/agustinsacco/mediactl/releases) and unpack it yourself.

The checksum finds a damaged download, but does not prove where it came from. To check that, use the GitHub CLI on the archive: `gh attestation verify <archive> --repo agustinsacco/mediactl`.

## Start

```bash
mediactl init      # finds your apps, asks for their keys, and tests them
mediactl status    # one line for each app
```

`init` looks at the default ports of this machine, and asks Docker and Kubernetes when their tools are there. It does not scan your network. Add an app on another machine by its address:

```bash
mediactl init --add radarr=http://192.0.2.10:7878
mediactl secret set radarr.api_key
```

When something does not work, `mediactl doctor` says what is wrong and how to fix it.

## Commands

| Command | What it does |
|---|---|
| `mediactl discover` | Finds media apps. Sends no credential |
| `mediactl init` | Creates or extends the config |
| `mediactl doctor` | Tests every address and credential |
| `mediactl status` | Shows what every app is doing, with its warnings |
| `mediactl secret set`, `mediactl secret list`, `mediactl secret rm` | Manages the stored secrets |
| `mediactl api <service> <path>` | Calls any endpoint of an app, with the credential added |
| `mediactl schema` | Describes every command as JSON |
| `mediactl completions <shell>` | Prints a completion script. For bash: `source <(mediactl completions bash)` |

Every command has `--help`.

## Agents and scripts

In a pipe, the output is JSON, except for texts such as the skill and the completions. Errors are JSON too, with a stable `kind` and exit code, and a hint. `mediactl schema` says for each command whether it changes something. It follows [The CLI Spec](https://clispec.dev).

Give your agent the skill:

```bash
mediactl skill install                        # ~/.agents/skills
mediactl skill install --dir .claude/skills   # another place
```

## Secrets

- The config can point at an environment variable, a file, or a password manager. See [the config file](skills/mediactl/references/config.md).
- `mediactl secret set` stores a value in a file that only you can read. The file is not encrypted.
- mediactl does not take a secret as an argument, hides secrets in its output, and sends a credential only to the address of its app.
- It refuses a config that another user can change, because a config can run programs.

## License

MIT
