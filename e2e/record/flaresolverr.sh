# shellcheck shell=bash disable=SC2154 # record.sh sources this file and sets its variables
rec flaresolverr root.json GET /
rec flaresolverr health.json GET /health
rec flaresolverr v1-get-method.json GET /v1
rec flaresolverr unknown-command.json POST /v1 "${json_type[@]}" --data '{"cmd": "no.such.command"}'
rec flaresolverr sessions-list.json POST /v1 "${json_type[@]}" --data '{"cmd": "sessions.list"}'
rec flaresolverr request-get.json POST /v1 "${json_type[@]}" --data '{"cmd": "request.get", "url": "http://indexer/html", "maxTimeout": 60000}'
rec flaresolverr request-get-unreachable.json POST /v1 "${json_type[@]}" --data '{"cmd": "request.get", "url": "http://indexer:81/", "maxTimeout": 20000}'
rec flaresolverr unknown-path.txt GET /nothing
