# Settings of the apps as files

`config export` writes the settings of every app to files without secrets. `config diff` compares the files with the apps. `config apply` changes the apps.

```bash
mediactl config export --dir settings
mediactl config diff --dir settings
mediactl config apply --dir settings --yes
```

1. **Always run `diff` first** and show the user what would change. Exit code 21 means that there are differences. It is not an error.
2. `apply` sends nothing without `--yes`. Add it only after the user agreed to this diff.
3. **Never add `--allow-scripts` without asking the user.** An item with `runs_program: true` can make an app run a program. The files may come from somebody else.
4. **Never add `--allow-access` without asking the user.** An item with `changes_access: true` can weaken the access to an app, or send logins to another address. Name each setting in `fields` and let the user look at its value in the file. `customConnections` of Plex, for example, tells clients where to send their tokens.

Apply creates and updates. It never deletes, and never turns on the processing of a Tdarr library: after a new library, the user does that in Tdarr. Export replaces only the directory of each service in `--dir`, and refuses one that it did not write.

## The files

`{"secret": true}` stands for a secret. Do not replace it with the real value: a secret in plain text is refused. For an update the app keeps its own secret.

## The result

Exit code 12 means that some items are not as the files say. Each has a `reason`:

| `reason` | What to do |
|---|---|
| `secret_needed` | The user adds the item or the secret in the app. If the item points to one of the user's own services under another address, add that address to `also_known_as` of the service |
| `stored_credentials` | The user changes this in Jackett, because it holds a login |
| `runs_program` | Ask the user, then add `--allow-scripts` |
| `changes_access` | Show the user the setting and its value in the file. If they agree, add `--allow-access` |
| `test_failed` | The item is saved, but switched off. Fix the cause, then apply again. For an indexer of Radarr, the user restarts Radarr before that, because Radarr can remember the failed test |
| `ambiguous` | The profile has no name and fits more than one. The user gives it a name in the app |
| `unsupported_change`, `unknown_item`, `different_type` | The user changes it in the app |
| `stopped` | An earlier change had no clear answer. Run `mediactl config diff` before you apply again |

`changed` can be `true` beside a `problem`: the app took some of the settings, and the message names the others. `changed: null` means that nobody knows whether the change happened.

After `unknown_outcome`, also run `mediactl config diff` before another apply.

Jackett needs `admin_password` when it has a password. It is the last one, because it may restart.

## Settings for a new, empty stack

Radarr and Sonarr test their indexers when they are saved, so the indexers must be in Jackett first:

1. `mediactl config apply --dir settings --service jackett --yes`. The address of FlareSolverr and a proxy need `--allow-access` too, because the logins of the indexers go through them.
2. The user adds the indexers that need a login in Jackett.
3. `mediactl config apply --dir settings --yes` for the rest.

If Radarr was first and has indexers with `test_failed`: restore Jackett, let the user restart Radarr, then apply again.
