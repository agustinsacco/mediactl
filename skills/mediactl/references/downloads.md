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

## Search, or pick a release

`mediactl movie search 12` and `mediactl show search 7 2` (season 2) let the app choose the release. The search runs in the app: look at `mediactl queue` after a minute. For a show or a season, Sonarr skips what is not monitored. `mediactl show monitor 7 2` monitors a season.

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
