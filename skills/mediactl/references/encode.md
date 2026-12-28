# Encodes in Tdarr, and the guard

## Look

`mediactl encode status`, `mediactl encode errors` and `mediactl encode job` change nothing.

- `encode status` shows nodes, workers, libraries, the space saved, and the hold of the guard. `saved_bytes` can be negative, when the new files are larger. `eta` is Tdarr's own text. `unread_workers` above 0 means that jobs are missing in the list, so do not call the node free.
- `encode errors` lists every file that is still in error, whatever its age, and then the failed jobs since `--since`.
  - `file_in_error: true` needs attention. `false` means that a later run fixed it.
  - The cause "cancelled by a person or the guard" is normal while Plex is in use.
  - `cause: null` means that no rule knows it. Read the report: `mediactl encode job <id>`, then with `--full`.
- An ID is the job, or `<footprint>/<job>`. The second form is the only one on an old Tdarr, which has no list of jobs.
- Times inside a report end with `Z`, but are the local time of the Tdarr server. `started_at` and `ended_at` are UTC.

The user can add causes with `[[encode.causes]]` in the config. They come before the built-in ones.

## Pause and resume

```bash
mediactl encode pause
mediactl encode resume
```

- `pause` stops new jobs on all nodes. Jobs that run go on to their end. The guard never undoes it.
- **To keep a node paused, use `encode pause`, not the page of Tdarr.** The guard can take a pause made in the page for its own.
- **A paused node is often the work of the guard.** Look at `guard.hold` in `mediactl encode status` before you resume anything.
- The result shows what Tdarr has after the change. A node with a `problem` is not as asked. `paused: null` means that it could not be read: look with `mediactl encode status`.
- `resume` starts all nodes and ends the hold of the guard. While Plex transcodes, the guard can pause its node again within a minute.
- When a node is not connected, `resume` keeps the hold on it and says so. Run it again when the node is back.

## The guard

`mediactl encode guard` keeps one node idle while Plex transcodes. It needs `node` below `[guard]` in the config, and has no `--service`. One run is one pass. Run it every minute from a timer, or with `--watch`.

- `skipped` says why a pass left the node alone: `locked`, `global_pause`, `node_not_connected` or `paused_by_someone_else`. That is no error.
- An error means that nothing was decided. It never means that Plex is quiet.
- With `cancel_running = true` the guard also cancels transcodes that run, and queues the files again. `requeue_pending` counts the files that Tdarr has not confirmed yet.
- When the user removes the timer while the guard holds the node, run `mediactl encode resume`.
- When the guard says that its state is damaged, run `mediactl encode resume` for its Tdarr. If that fails, run it again. Files that the guard had cancelled may need a requeue by hand.
