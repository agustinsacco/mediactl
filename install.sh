#!/bin/sh
# Installs mediactl on Linux or macOS from the GitHub release.
#   curl -fsSL https://github.com/agustinsacco/mediactl/releases/latest/download/install.sh | sh
# Options (environment variables):
#   MEDIACTL_VERSION       a version such as 0.1.0. Default: the latest release
#   MEDIACTL_INSTALL_DIR   default: ~/.local/bin
#   MEDIACTL_BASE_URL      another place with the files of a release: https:// or file://
set -eu

# Everything is in a function, so a download that stops halfway runs nothing.
main() {
  repo=https://github.com/agustinsacco/mediactl/releases
  dir=${MEDIACTL_INSTALL_DIR:-$HOME/.local/bin}

  case $(uname -s) in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) fail "this script supports Linux and macOS, not $(uname -s)" ;;
  esac
  case $(uname -m) in
    x86_64 | amd64) arch=x64 ;;
    aarch64 | arm64) arch=arm64 ;;
    *) fail "there is no build for $(uname -m)" ;;
  esac
  # A shell under Rosetta reports x86_64 on an Apple silicon Mac.
  if [ "$os" = macos ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ]; then arch=arm64; fi

  if [ -n "${MEDIACTL_VERSION:-}" ]; then
    version=${MEDIACTL_VERSION#v}
    # It becomes a part of the address. A slash could lead to a release of somebody else, and its checksum would fit.
    case $version in
      '' | [!0-9]* | *[!0-9A-Za-z.+-]*) fail "MEDIACTL_VERSION is not a version such as 0.1.0" ;;
    esac
    base=$repo/download/v$version
  else
    base=$repo/latest/download
  fi
  base=${MEDIACTL_BASE_URL:-$base}
  case $base in
    https://* | file://*) ;;
    *) fail "MEDIACTL_BASE_URL must start with https:// or file://" ;;
  esac
  file=mediactl-$os-$arch.tar.gz

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM
  echo "Downloading $file"
  download "$tmp/$file" "$base/$file" || fail "could not download $base/$file"
  download "$tmp/SHA256SUMS" "$base/SHA256SUMS" || fail "could not download the checksums"

  want=$(awk -v f="$file" '$2 == f { print $1 }' "$tmp/SHA256SUMS")
  [ -n "$want" ] || fail "$file has no checksum in the release"
  if command -v sha256sum >/dev/null 2>&1; then
    have=$(sha256sum "$tmp/$file" | cut -d ' ' -f 1)
  else
    have=$(shasum -a 256 "$tmp/$file" | cut -d ' ' -f 1)
  fi
  [ "$want" = "$have" ] || fail "the checksum of $file is wrong. Nothing was installed"

  tar -xzf "$tmp/$file" -C "$tmp" mediactl
  mkdir -p "$dir"
  # Copy beside the target, then rename: an upgrade never leaves half a file, even while mediactl runs.
  new=$dir/.mediactl.$$
  cp "$tmp/mediactl" "$new"
  chmod 755 "$new"
  mv -f "$new" "$dir/mediactl"

  echo "Installed $("$dir/mediactl" --version) in $dir"
  case :$PATH: in
    *":$dir:"*) echo "Next: mediactl init" ;;
    *) echo "Add it to your PATH: export PATH=\"$dir:\$PATH\"" ;;
  esac
}

# A redirect must not leave https either.
download() { # TARGET URL
  curl -fsSL --proto '=https,file' --proto-redir '=https' --retry 3 -o "$1" "$2"
}

fail() {
  echo "mediactl install: $1" >&2
  exit 1
}

main
