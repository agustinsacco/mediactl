#!/usr/bin/env python3
"""Turn raw recordings into fixtures: replace keys, IDs and addresses, trim long lists, then prove that nothing leaked.

Usage: scrub.py RAW_DIR FIXTURE_DIR VERSION SECRETS_ENV
RAW_DIR/<app>/<name>.<ext> becomes FIXTURE_DIR/<app>/<version>/<name>.<ext>.
Exits 1, and names the file but not the value, when a secret survives.
"""

import base64
import ipaddress
import json
import os
import re
import shutil
import sys
from urllib.parse import quote

FAKE = {
    "RADARR_KEY": "11111111111111111111111111111111",
    "SONARR_KEY": "22222222222222222222222222222222",
    "JACKETT_KEY": "33333333333333333333333333333333",
    "INDEXER_KEY": "44444444444444444444444444444444",
    "JACKETT_PASSWORD": "fake-jackett-password",
    "TRANSMISSION_PASS": "fake-transmission-password",
    "TDARR_ADMIN_PASSWORD": "fake-tdarr-password",
    "PLEX_TOKEN": "fake-plex-token",
    "TDARR_KEY": "tapi_55555555555555555555555555555555",
}
# Long random values that the apps make up themselves, as (pattern with one group, replacement).
MADE_UP = [
    (r"X-Transmission-Session-Id: ([A-Za-z0-9]{40,})", "FakeTransmissionSessionId0000000000000000000000"),
    (r'"session[-_]id": ?"([A-Za-z0-9]{40,})"', "FakeTransmissionSessionId0000000000000000000000"),
    (r'(?:machineIdentifier|MachineIdentifier|serverMachineIdentifier)[\\"=: ]+([0-9a-f]{40})', "a" * 40),
    (r'(?:AnonymousMachineIdentifier|anonymousMachineIdentifier)[\\"=: ]+([0-9a-f-]{36})', "00000000-0000-4000-8000-000000000001"),
    (r'"(?:ProcessedMachineIdentifier|CertificateUUID)"[^}]*?"value": ?"([0-9a-f-]{16,})"', "b" * 32),
    (r'"instance_id": ?"([0-9a-f]{40})"', "c" * 40),
    (r"jackett_apikey=([A-Za-z0-9]{20,})", FAKE["JACKETT_KEY"]),
    (r'"authSecretKey": ?"([^"]{8,})"', "fake-auth-secret-key"),
    (r"[?&;]path=(Q2ZESj[A-Za-z0-9_-]+)", "ZmFrZS1wcm90ZWN0ZWQtbGluaw"),
    (r"(CfDJ8[A-Za-z0-9_-]{40,})", "fake-protected-value"),
    (r'"local_bind_address"[^}]*?"password": ?"([0-9a-f]{10})"', "0" * 10),
    (r'"AdminPassword": ?"([0-9a-f]{64,})"', "0" * 128),
    (r"X-Plex-Token=([A-Za-z0-9_-]{10,})", "fake-plex-token"),
]
IPV4 = re.compile(r"(?<!Chrome/)(?<![\w.])(?:\d{1,3}\.){3}\d{1,3}(?![\w.])")
IPV6 = re.compile(r"(?<![\w:])(?:[0-9a-fA-F]{1,4}:){2,7}(?::?[0-9a-fA-F]{1,4}){1,7}(?![\w:])")
MAC = re.compile(r"(?<![\w:])(?:[0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}(?![\w:])")


def fake_address(match):
    try:
        address = ipaddress.ip_address(match.group())
    except ValueError:
        return match.group()
    if not address.is_global:
        return match.group()
    return "192.0.2.10" if address.version == 4 else "2001:db8::10"


def forms(secret):
    """Every form in which a secret could be in an answer."""
    yield secret
    yield quote(secret, safe="")
    for prefix in ("", "labuser:"):
        yield base64.b64encode((prefix + secret).encode()).decode().rstrip("=")


def trim(value, keep):
    """Shorten the main list of an answer, and the 168 hours of a Tdarr schedule."""
    if isinstance(value, list):
        for item in value:
            if isinstance(item, dict) and isinstance(item.get("schedule"), list):
                item["schedule"] = item["schedule"][:3]
        return value[:keep]
    if isinstance(value, dict):
        for key in ("records", "array", "Results", "Indexers", "Metadata", "Setting", "torrents"):
            if isinstance(value.get(key), list):
                value[key] = value[key][:keep]
        for key in ("MediaContainer", "result", "arguments"):
            if isinstance(value.get(key), dict):
                trim(value[key], keep)
    return value


def main(raw, fixtures, version, secrets_file):
    with open(secrets_file) as file:
        secrets = dict(line.rstrip("\n").split("=", 1) for line in file)
    secrets.pop("TRANSMISSION_USER")
    replacements = [(form, FAKE[name]) for name, value in secrets.items() for form in forms(value)]

    texts = {}
    for app in sorted(os.listdir(raw)):
        for name in sorted(os.listdir(os.path.join(raw, app))):
            with open(os.path.join(raw, app, name), encoding="utf-8", errors="replace") as file:
                texts[app, name] = file.read()
    # An ID that one answer names must also go from the answers that hold it without its name.
    for text in texts.values():
        for pattern, fake in MADE_UP:
            replacements += [(match, fake) for match in re.findall(pattern, text)]
    replacements = sorted(set(replacements), key=lambda pair: -len(pair[0]))

    leaks = []
    for (app, name), text in texts.items():
        keep = 1000
        if name.endswith(".json"):
            index_keep = re.search(r"\.keep(\d+)\.json$", name)
            if index_keep:
                keep = int(index_keep.group(1))
                name = re.sub(r"\.keep\d+\.json$", ".json", name)
            text = json.dumps(trim(json.loads(text), keep), indent=1, ensure_ascii=False) + "\n"
        for real, fake in replacements:
            text = text.replace(real, fake)
        text = MAC.sub("02:00:00:00:00:01", text)
        text = IPV6.sub(fake_address, IPV4.sub(fake_address, text))
        if any(form in text for value in secrets.values() for form in forms(value)):
            leaks.append(f"{app}/{name}")
        target = os.path.join(fixtures, app, version, name)
        os.makedirs(os.path.dirname(target), exist_ok=True)
        with open(target, "w", encoding="utf-8") as file:
            file.write(text)
    if leaks:
        shutil.rmtree(fixtures)
        sys.exit(f"a secret is still in: {', '.join(leaks)}")
    print(f"{len(texts)} files written to {fixtures}")


if __name__ == "__main__":
    main(*sys.argv[1:])
