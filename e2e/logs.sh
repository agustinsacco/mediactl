#!/usr/bin/env bash
# Prints the state and the last lines of every container of the lab, for a run that failed.
# shellcheck source=e2e/lib.sh
source "$(dirname "$0")/lib.sh"
docker ps -a --format '{{.Names}} {{.Image}} {{.Status}}'
for name in $(docker ps -a --format '{{.Names}}'); do
  echo "::group::$name"
  docker logs --tail 60 "$name" 2>&1 || true
  echo "::endgroup::"
done
tail -n 60 "$WORK/plex/Library/Application Support/Plex Media Server/Logs/Plex Media Server.log" || true
