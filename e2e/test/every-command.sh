#!/usr/bin/env bash
# Fails when a command of the schema did not run in any suite.
# Usage: every-command.sh DIR, with DIR/<suite>/{commands.txt,schema.json}
set -euo pipefail
lists=("$1"/*/commands.txt)
schemas=("$1"/*/schema.json)
declared=$(jq -r '.commands[].name' "${schemas[0]}" | sort -u)
[ -n "$declared" ] || { echo "the schema has no command" >&2; exit 1; }
missing=$(comm -23 <(echo "$declared") <(sort -u "${lists[@]}"))
if [ -n "$missing" ]; then
  printf 'These commands never worked against the lab:\n%s\n' "$missing" >&2
  exit 1
fi
echo "all $(wc -l <<<"$declared") commands ran"
