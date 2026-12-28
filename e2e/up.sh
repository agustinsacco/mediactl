#!/usr/bin/env bash
# Generates throwaway credentials, media and app settings, then starts the stack and waits until it is healthy.
# shellcheck source=e2e/lib.sh
source "$(dirname "$0")/lib.sh"

[ ! -e "$WORK" ] || die "$WORK exists. Remove it to start from nothing."
umask 077
mkdir -p "$WORK"

random_hex() { od -An -N16 -tx1 /dev/urandom | tr -d ' \n'; }

make_secrets() {
  local name
  for name in RADARR_KEY SONARR_KEY JACKETT_KEY JACKETT_PASSWORD TRANSMISSION_PASS INDEXER_KEY TDARR_ADMIN_PASSWORD PLEX_TOKEN; do
    printf '%s=%s\n' "$name" "$(random_hex)"
  done >"$WORK/secrets.env"
  printf 'TRANSMISSION_USER=labuser\nTDARR_KEY=tapi_%s\n' "$(random_hex)" >>"$WORK/secrets.env"
  load_secrets
  if [ "${GITHUB_ACTIONS:-}" = true ]; then
    sed -n 's/^[A-Z_]*\(KEY\|PASS\|PASSWORD\|TOKEN\)=/::add-mask::/p' "$WORK/secrets.env"
  fi
}

make_headers() {
  mkdir "$WORK/headers"
  printf 'X-Api-Key: %s\n' "$RADARR_KEY" >"$WORK/headers/radarr"
  printf 'X-Api-Key: %s\n' "$SONARR_KEY" >"$WORK/headers/sonarr"
  printf 'x-api-key: %s\n' "$TDARR_KEY" >"$WORK/headers/tdarr"
  printf 'Accept: application/json\n' >"$WORK/headers/plex"
  printf 'Accept: application/json\n' >"$WORK/headers/flaresolverr"
  printf 'Authorization: Basic %s\n' "$(printf '%s:%s' "$TRANSMISSION_USER" "$TRANSMISSION_PASS" | base64 -w0)" \
    >"$WORK/headers/transmission"
}

ffmpeg_make() { compose run --rm -T ffmpeg -hide_banner -loglevel error -y "$@"; }

make_media() {
  mkdir -p "$WORK/make" "$WORK/media/plex/Lab Test Film (2020)" "$WORK/media/tdarr" "$WORK/www"
  compose pull -q ffmpeg
  # Ten minutes at one frame a second: long enough that Radarr and Sonarr do not call it a sample.
  ffmpeg_make -f lavfi -i testsrc=size=1920x1080:rate=1:duration=600 -f lavfi -i sine=duration=600 \
    -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac -b:a 32k -metadata title=Lab /make/good.mkv
  ffmpeg_make -f lavfi -i testsrc=size=640x360:rate=5:duration=10 -c:v libx264 -preset ultrafast \
    -pix_fmt yuv420p /make/short.mkv
  ffmpeg_make -f lavfi -i testsrc2=size=1280x720:rate=24:duration=300 -f lavfi -i sine=duration=300 \
    -c:v libx264 -preset ultrafast -b:v 3M -pix_fmt yuv420p -c:a aac -b:a 96k /make/plex.mkv
  # Noise is expensive to encode, so this file keeps a worker busy long enough to cancel it.
  ffmpeg_make -f lavfi -i testsrc2=size=1920x1080:rate=30:duration=180 -vf noise=alls=20:allf=t \
    -c:v libx264 -preset ultrafast -b:v 20M -maxrate 20M -bufsize 20M -pix_fmt yuv420p /make/long.mkv
  head -c $((40 * 1024 * 1024)) /dev/urandom >"$WORK/make/slow.bin"
  python3 "$E2E_DIR/fake/build.py" "$WORK/make" "$WORK/www"
  cp "$WORK/make/plex.mkv" "$WORK/media/plex/Lab Test Film (2020)/Lab Test Film (2020).mkv"
  cp "$WORK/make/short.mkv" "$WORK/media/tdarr/quick.mkv"
  cp "$WORK/make/short.mkv" "$WORK/media/tdarr/broken.mkv"
  cp "$WORK/make/long.mkv" "$WORK/media/tdarr/long.mkv"
}

arr_config() { # NAME PORT KEY
  mkdir -p "$WORK/$1"
  cat >"$WORK/$1/config.xml" <<XML
<Config>
  <BindAddress>*</BindAddress>
  <Port>$2</Port>
  <ApiKey>$3</ApiKey>
  <AuthenticationMethod>Forms</AuthenticationMethod>
  <AuthenticationRequired>Enabled</AuthenticationRequired>
  <AnalyticsEnabled>False</AnalyticsEnabled>
  <UpdateAutomatically>False</UpdateAutomatically>
  <LogLevel>info</LogLevel>
</Config>
XML
}

make_configs() {
  sed "s/__INDEXER_KEY__/$INDEXER_KEY/" "$E2E_DIR/fake/nginx.conf.in" >"$WORK/nginx.conf"
  mkdir -p "$WORK"/data/{torrents,movies,shows} "$WORK/transmission" "$WORK/jackett/Jackett"
  mkdir -p "$WORK"/tdarr/{server,configs,logs,cache,node-configs,node-logs}
  arr_config radarr 7878 "$RADARR_KEY"
  arr_config sonarr 8989 "$SONARR_KEY"
  # No DHT, no peer exchange, no port mapping: the lab talks to nobody but its own web seed.
  # The login is written here too: the oldest image sets it only when the keys are already in the file.
  jq -n '{"rpc-authentication-required": true, "rpc-username": env.TRANSMISSION_USER, "rpc-password": env.TRANSMISSION_PASS,
    "download-dir": "/data/torrents", "incomplete-dir-enabled": false, "dht-enabled": false,
    "pex-enabled": false, "lpd-enabled": false, "utp-enabled": false, "port-forwarding-enabled": false,
    "watch-dir-enabled": false, "rpc-enabled": true, "rpc-bind-address": "0.0.0.0", "rpc-port": 9091,
    "rpc-whitelist-enabled": false, "rpc-host-whitelist-enabled": true, "rpc-host-whitelist": "transmission",
    "message-level": 2, "umask": 2}' >"$WORK/transmission/settings.json"
  jq -n --arg key "$JACKETT_KEY" '{Port: 9117, AllowExternal: true, APIKey: $key, UpdateDisabled: true}' \
    >"$WORK/jackett/Jackett/ServerConfig.json"
  local plex="$WORK/plex/Library/Application Support/Plex Media Server"
  mkdir -p "$plex"
  # Without an account, only the address of the host side of the lab network may use the server.
  cat >"$plex/Preferences.xml" <<'XML'
<?xml version="1.0" encoding="utf-8"?>
<Preferences AcceptedEULA="1" FriendlyName="lab" allowedNetworks="172.30.99.1/255.255.255.255" sendCrashReports="0" PublishServerOnPlexOnlineKey="0" ManualPortMappingMode="1"/>
XML
}

# The containers run as other users. They may read media and pages, but not the credentials.
open_to_containers() {
  chmod -R a+rX "$WORK/www" "$WORK/media" "$WORK/data"
  chmod 755 "$WORK"
  chmod 644 "$WORK/nginx.conf"
}

# Plex takes any token from this network, but the oldest version then shows an empty history. It has a token of its own
# for local tools. The latest version refuses that one, and shows everything.
use_token_of_plex() {
  local file="$WORK/plex/Library/Application Support/Plex Media Server/.LocalAdminToken" token
  wait_for 60 "token of Plex" test -s "$file"
  token=$(cat "$file")
  [[ $token =~ ^[A-Za-z0-9_-]{8,}$ ]] || die "the token of Plex has another form than expected"
  [ "${GITHUB_ACTIONS:-}" != true ] || echo "::add-mask::$token"
  sed -i "s/^PLEX_TOKEN=.*/PLEX_TOKEN=$token/" "$WORK/secrets.env"
}

make_secrets
make_headers
make_configs
log "generating media"
make_media
open_to_containers
log "starting the stack ($E2E_VERSION)"
compose up -d --quiet-pull --wait --wait-timeout 420
[ "$E2E_VERSION" = latest ] || use_token_of_plex
