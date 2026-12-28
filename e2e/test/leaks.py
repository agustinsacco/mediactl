#!/usr/bin/env python3
"""Look for the secrets of the lab in everything that mediactl printed or wrote.

Usage: leaks.py TEST_DIR SECRETS_ENV STORE
Searches TEST_DIR/runs and TEST_DIR/settings*. Names the file and the secret, never the value. STORE is the secret
store of mediactl: every secret must be found there, else the search itself is broken.
"""

import json
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
from scrub import forms  # noqa: E402

# What the seed typed into the indexer of Jackett.
TRACKER = {"tracker password": "lab-tracker-password", "tracker passkey": "lab-tracker-passkey"}


def files_below(directory):
    for folder, _, names in os.walk(directory):
        for name in names:
            yield os.path.join(folder, name)


def main(test, secrets_file, store_file):
    with open(secrets_file) as file:
        secrets = dict(line.rstrip("\n").split("=", 1) for line in file)
    del secrets["TRANSMISSION_USER"]
    with open(store_file) as file:
        store = file.read()
    unseen = [name for name in ("RADARR_KEY", "TDARR_KEY", "PLEX_TOKEN") if secrets[name] not in store]
    if unseen:
        sys.exit(f"the search is broken, or init did not store: {', '.join(unseen)}")
    json.loads(store)
    secrets.update(TRACKER)
    searched, leaks = 0, []
    folders = [name for name in sorted(os.listdir(test)) if name == "runs" or name.startswith("settings")]
    for folder in folders:
        for path in files_below(os.path.join(test, folder)):
            searched += 1
            with open(path, encoding="utf-8", errors="replace") as file:
                text = file.read()
            leaks += [f"{os.path.relpath(path, test)}: {name}" for name, value in secrets.items() if any(form in text for form in forms(value))]
    if not searched:
        sys.exit("there is no output to search")
    if leaks:
        sys.exit("a secret is in the output:\n  " + "\n  ".join(leaks))
    print(f"no secret in {searched} files", file=sys.stderr)


if __name__ == "__main__":
    main(*sys.argv[1:])
