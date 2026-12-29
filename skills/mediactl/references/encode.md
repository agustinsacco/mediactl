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

## Queue a failed encode again

```bash
mediactl encode retry <id or file>
```

- It takes the `id` or the `file` of an item of `encode errors`. Find and repair the cause first, or it fails again.
- `conflict` means that the file is not in error, or that Tdarr still works on it. `not_found` can mean that the file is not in the library any more. Nothing was changed then.
- `changed: true` means that it is queued. It starts when a node has a free worker, so not while the nodes are paused.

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
- With `cancel_running = true` the guard also cancels encodes that run while Plex transcodes, and queues the files again. When only the CPU is busy (`cpu_command`), it pauses the node and lets them finish. `requeue_pending` counts the files that Tdarr has not confirmed yet.
- `kept` lists encodes that go on although Plex transcodes, because a cancel is not safe at that moment. `not_encoding` is a step after or before the encode, or one that nobody knows. That is normal: the next pass looks again. **Do not cancel them by hand:** the original can be out of the library at that moment.
- **`missing_files` is serious.** The file was not in the library any more after the guard cancelled its encode. Tell the user at once. Look for it where the flow puts originals, and bring it back to its path. The warning then ends by itself. When the user has solved it in another way, `mediactl encode resume` ends it.
- When the user removes the timer while the guard holds the node, run `mediactl encode resume`.
- When the guard says that its state is damaged, run `mediactl encode resume` for its Tdarr. If that fails, run it again. Files that the guard had cancelled may need a requeue by hand.
