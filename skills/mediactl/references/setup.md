# Set up mediactl

## 1. Look

```bash
mediactl discover --json
```

It tries the default ports on this machine, and asks Docker and Kubernetes when their tools are there. It sends no credential, changes nothing, and does not scan the network. For apps on another machine, ask the user for the address:

```bash
mediactl discover --host 192.0.2.10
```

`reachable: false` means that a container or service was found, but does not answer. Tell the user what you found, and ask which apps to add.

## 2. Add the apps

`init` changes the config, so ask first. Add everything that was found on this machine:

```bash
mediactl init --yes
```

Or add apps by address. The name starts with the app, so `radarr-4k` is a second Radarr:

```bash
mediactl init --add radarr=http://192.0.2.10:7878 --add radarr-4k=http://192.0.2.10:7879
```

`init` is safe to run again. It does not change an entry that is there. A different value is a `conflict`, unless you add `--replace`. To see the result first, add `--dry-run`.

## 3. Connect the credentials

The answer of `init` lists in `missing` what is still needed, and where to find each value. Offer the user these choices:

| Where the secret is | How |
|---|---|
| The user types it, and you never see it | The user runs `mediactl secret set radarr.api_key` in their own terminal |
| In an environment variable | `mediactl init --secret-ref radarr.api_key=env:RADARR_API_KEY` |
| In a file | `mediactl init --secret-ref radarr.api_key=file:/run/secrets/radarr` |
| In a password manager | `mediactl init --secret-ref 'plex.token={"command":["op","read","op://home/plex/token"]}'` |
| In the app's own file on this machine | `mediactl init --yes --local-keys` |

For the last one, `discover` shows the files in `local_keys`. A file that names another port than the address of the app is left out. **Ask the user before you use `--local-keys`.** mediactl then reads the key from that file each time, so there is no copy, and a key that changes keeps working.

The fields are `api_key` (Radarr, Sonarr, Jackett, Tdarr), `token` (Plex), `username` and `password` (Transmission) and `admin_password` (Jackett, only for its version and its management API). FlareSolverr needs none. Tdarr and Transmission need theirs only when their login is on. `discover` then shows them as `required`.

`mediactl secret list` shows where each secret comes from, and never a value. `mediactl secret rm radarr.api_key` removes a stored one, so ask first.

## 4. Test

```bash
mediactl doctor
```

| `problem.kind` | What to do |
|---|---|
| `not_configured` | A secret is missing or can't be read. The hint names the command |
| `auth` | The credential is wrong, or a login proxy protects the address. Use the direct address of the app |
| `unreachable`, `timeout` | Wrong address or port, the app is down, or a firewall is in between |
| `bad_response` | The address belongs to something else, or needs a path such as `/radarr` |
| `tls` | The certificate is not trusted. Set `ca_file`, see [config.md](config.md) |
| `insecure_config` | Another user can change or read the config. The hint has the `chmod` command |
