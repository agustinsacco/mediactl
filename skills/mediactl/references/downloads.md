# Movies, shows and downloads

Radarr has the movies, Sonarr has the shows, Transmission downloads. `movie` and `show` have the same commands.

## Add a movie or a show

```bash
mediactl movie find 'big buck bunny'      # gives tmdb_id, and says whether the library has it
mediactl movie add 10378                  # adds it and searches for it
mediactl show find 'pioneer one'          # gives tvdb_id
mediactl show add 170551 --monitor first-season
```

- Two results can have the same title. Show title and year to the user before you add one.
- Exit code 11 lists the quality profiles or the root folders. Ask the user which one, then add `--profile` or `--root`. Do not pick one yourself.
- `changed: false` means that it was there already. A movie without a file is searched again, a show is not.
- `--no-search` only adds it. `--anime` is for shows whose episodes are counted through all seasons.

## What is in the library

`mediactl movie list bunny` and `mediactl show list pioneer` list the titles with this text, or all of them without one. They give the `id` that the commands below take. It is not the TMDB or TVDB ID.

Each movie has the facts of its file: `quality`, `languages`, `video_codec`, `resolution`, `file_size_bytes`, `cutoff_met`. For a show, `mediactl show files 7` or `mediactl show files 7 2` (season 2) has them for each episode file. `show list` does not have them.

To find bad files:

```bash
mediactl movie list --quality CAM --quality TELESYNC --quality WORKPRINT  # one of these
mediactl movie list --without-language English
mediactl movie list --larger-than 15GB --limit 500
mediactl show files 7 --without-language English
```

- Several filters must all fit. Exit code 2 lists the names that the app knows.
- A file whose quality, language or size is not known stays in the list, with `null` or `Unknown`. Do not call it bad: tell the user that it is not known.
- To look at every show, run `show files` once for each. That is three requests each time, so do it one after the other.

## Search, or pick a release

`mediactl movie search 12` and `mediactl show search 7 2` (season 2) let the app choose the release. The search runs in the app: look at `mediactl queue` after a minute. For a show or a season, Sonarr skips what is not monitored. `mediactl show monitor 7 2` monitors a season.

`mediactl movie search 12 15 18` searches for several movies, at most 20 in one call. **Public indexers block who asks too much:** wait until the queue shows the result before you start the next ones. When one ID is unknown, nothing is started.

To choose the release yourself:

```bash
mediactl movie releases 12
mediactl movie grab 3a633e416c61  # the ref from the list
mediactl show releases 7 2 5      # season 2, episode 5
mediactl show grab 9f2c41d07ab3
```

- `releases` downloads nothing and can take 3 minutes. Set the time limit of your shell call to more than that.
- `grab` takes the `ref`, never the position in the list. A ref works for 30 minutes. On `not_found`, run `releases` again.
- `accepted: false` means that the app would not take the release by itself. `rejection` says why. Tell the user before you grab it.
- Exit code 13: the download client is down or refuses the release. The message says which.
- **Exit code 15: do not grab again.** The download may have started. Look at `mediactl queue`.

## Replace a bad file

**Try this first, because it deletes nothing before the new file is there:** `mediactl movie releases 12`, then `mediactl movie grab <ref>`. The app replaces the old file when the new one is imported.

| The new release has | What the app does |
|---|---|
| a better quality, or the same | It imports the new file and removes the old one |
| a lower quality than the file | It downloads it, but does not import it. It stays in the queue as "Not an upgrade" |

The order is the one of the quality profile. So a file that is bad although it counts as "WEBDL-1080p" can be replaced by another WEBDL-1080p release. A normal `movie search` finds nothing when `cutoff_met` is true, or when the profile allows no upgrades.

Only when the old file must go first, for example because every good release has a lower quality:

```bash
mediactl movie replace 12              # shows the file. Changes nothing, exit code 11
mediactl movie replace 12 --yes 345    # deletes file 345 and searches
mediactl show replace 7 2 5            # season 2, episode 5
```

**This deletes a file of the user.** Show the user the preview: `path`, `size_bytes`, `quality`, `languages`, `extra_files`, `release`. Run it with `--yes` only after the user agreed to exactly this file.

- `recycle_bin: null` means that it is gone for good. Say so.
- `episodes` with more than one number: one file holds them all, and all are gone until the search finds them.
- `unmonitors: true`: the app searches once and does not look again by itself. Tell the user.
- `release` goes on the blocklist of the app. The search can still take the same bad release again: from another indexer, or when `release` is `null` and nothing is blocked. The app may then import nothing, and the queue does not show it. So look a few minutes later whether there is a new file: `mediactl movie list <title>` or `mediactl show files 7 2`. When there is none, choose another release with `releases` and `grab`.
- Exit code 9: there is another file now. Look at it again, and ask again.
- Exit code 12: the file is deleted, but the block or the search did not work. `release_blocked` and `search_started` say which. Run the command in the hint, not `replace`.
- One file per call. Do not run it in a loop over a list without the consent of the user for each file.

## A download is stuck

1. `mediactl queue` shows stuck and stalled items first. Read `activity` and `activity_reason`, and the words of the app in `messages`. `summary` counts the whole queue.
   - `status`, `state` and `health` are the words of the app. It says `downloading` and `ok` also for a torrent that waits or is dead.
   - `waiting` is no problem. `stalled` means no data for 24 hours of trying: offer the user `queue retry`.
   - When `activity_reason` says that something is not known, do not tell the user that the download is fine.
2. `mediactl torrents` shows what Transmission says, also about torrents that no app has in its queue.
3. `mediactl history --since 24h --type failed` shows what failed already.
4. `mediactl indexers` lets the apps test their indexers. It can take 3 minutes, and it counts as a change, because the apps keep the result.

To give up a bad download:

```bash
mediactl queue retry 1711814105 --service sonarr
```

**This deletes the download and its data**, blocks the release, and searches for another one. Ask the user first. `--service` comes after `retry`.

- Exit code 12: the download is gone, but a later step failed. Do not run it again. Read `problem` and do what its hint says.
- Exit code 15: look at the queue first. If the item is gone, start the search in the hint, because the app was told not to search by itself.
- `not_found` for an item that is in the queue: the app does not know what it is. The user must remove or import it in the app.
- If the queue "changed each time it was read", try again in a minute.
- `--wait` waits for the search, at most 5 minutes, so set the time limit of your shell call to more than that. `search_result` is `grabbed` (see `new_releases`), `nothing_found`, `failed` or `unknown`. For `unknown`, run the command in the hint, and do not retry again.

## A finished download is not imported

`activity: import_blocked` means that the app needs a decision. `activity_reason` says why.

```bash
mediactl queue import 1711814105 --service sonarr
mediactl queue import 1711814105 --service sonarr --yes --wait
```

1. The first call is a preview. It exits 11 and changes nothing. Show the user each file with its target, and ask. The target can be wrong: a pack of two movies can have both files at the first movie. **Compare the name of each file with its target.**
2. `refusals` says why a file is not imported. `--file <id>` imports only the files that you name. They are imported also when the app rejects them or when they replace a file, so tell the user about `rejections` and `replaces_file` first.
3. A wrong target can't be changed here. The user imports that file in the app itself.
4. With `--wait`, `imported: true` means that the history of the app has it. `null` means not known: run the command in the hint before you try again.

A torrent goes on seeding, because the files are linked or copied and never moved.

## Transmission through `api`

The answer is the content only: `.torrents[]`, not `.arguments.torrents[]`. The names depend on the version, in `fields` and in the answer: `hash_string` from 4.1 on, `hashString` before.

```bash
mediactl api transmission torrent_get -d '{"fields":["name","hash_string"]}'   # 4.1 and newer
mediactl api transmission torrent-get -d '{"fields":["name","hashString"]}'    # older
```

A wrong name gives no error: 4.1 leaves it out, and an older version answers `0`. `Invalid params` can mean that every name in `fields` is wrong. So look at one item before you filter.
