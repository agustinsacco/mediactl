#!/bin/sh
# Installs mediactl on Linux or macOS from the GitHub release.
#   curl -fsSL https://github.com/agustinsacco/mediactl/releases/latest/download/install.sh | sh
# Options (environment variables):
#   MEDIACTL_VERSION       a version such as 0.1.0. Default: the latest release
#   MEDIACTL_INSTALL_DIR   default: ~/.local/bin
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
    base=${MEDIACTL_BASE_URL:-$repo/download/v${MEDIACTL_VERSION#v}}
  else
    base=${MEDIACTL_BASE_URL:-$repo/latest/download}
  fi
  file=mediactl-$os-$arch.tar.gz

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM
  echo "Downloading $file"
  curl -fsSL --retry 3 -o "$tmp/$file" "$base/$file" || fail "could not download $base/$file"
  curl -fsSL --retry 3 -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" || fail "could not download the checksums"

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

fail() {
  echo "mediactl install: $1" >&2
  exit 1
}

main
