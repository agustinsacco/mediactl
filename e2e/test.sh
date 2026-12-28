#!/usr/bin/env bash
# Runs the real mediactl against the lab, with every kind of write, and asks the apps themselves what happened.
# Usage: test.sh SUITE, with a suite of e2e/test/: apps, encode or settings.
# Needs a running stack, seeded with `seed.sh --no-titles`, and MEDIACTL_BINARY.
# shellcheck source=e2e/test/lib.sh
source "$(dirname "$0")/test/lib.sh"
load_secrets
[ -x "${MEDIACTL_BINARY:-}" ] || die "set MEDIACTL_BINARY to the program"
suite=${1:?which suite}
[ -f "$E2E_DIR/test/$suite.sh" ] || die "there is no suite $suite"
install_mediactl
# shellcheck source=/dev/null
source "$E2E_DIR/test/$suite.sh"
finish
