#!/usr/bin/env python3
"""Build the static site of the fake indexer: torrents, Torznab feeds and a page for Jackett.

Usage: build.py SOURCE_DIR WWW_DIR
SOURCE_DIR holds good.mkv (long enough to import), short.mkv (looks like a sample) and slow.bin.
"""

import hashlib
import os
import shutil
import sys
from datetime import datetime, timedelta, timezone
from email.utils import format_datetime
from html import escape

SITE = "http://indexer"
PIECE = 256 * 1024
GIB = 1024**3

# (title, category, size in the feed, seeders, kind)
# good: downloads and imports. short: downloads, then the app refuses to import a sample.
# slow: still downloads when a test looks. stalled: no source. refused: Transmission rejects the torrent.
# html: the download link answers with a web page.
RELEASES = [
    ("Big.Buck.Bunny.2008.1080p.WEB-DL.DD5.1.H264-LAB", "movie", 1 * GIB, 50, "good"),
    ("Big.Buck.Bunny.2008.720p.WEB-DL.DD5.1.H264-SLOW", "movie", 1 * GIB // 2, 40, "slow"),
    ("Big.Buck.Bunny.2008.1080p.WEB-DL.DD5.1.H264-DEAD", "movie", 1 * GIB, 0, "stalled"),
    ("Sintel.2010.1080p.WEB-DL.DD5.1.H264-LAB", "movie", 1 * GIB, 30, "good"),
    ("Sintel.2010.1080p.WEB-DL.DD5.1.H264-REFUSED", "movie", 1 * GIB, 20, "refused"),
    ("Sintel.2010.1080p.WEB-DL.DD5.1.H264-HTML", "movie", 1 * GIB, 10, "html"),
    ("Tears.of.Steel.2012.1080p.WEB-DL.DD5.1.H264-SHORT", "movie", 1 * GIB, 30, "short"),
    ("Tears.of.Steel.2012.720p.WEB-DL.DD5.1.H264-STALLED", "movie", 1 * GIB // 2, 5, "stalled"),
    ("Pioneer.One.S01E01.1080p.WEB-DL.DD5.1.H264-LAB", "episode", 1 * GIB, 50, "good"),
    ("Pioneer.One.S01E01.720p.WEB-DL.DD5.1.H264-SLOW", "episode", 1 * GIB // 2, 40, "slow"),
    ("Pioneer.One.S01E02.1080p.WEB-DL.DD5.1.H264-REFUSED", "episode", 1 * GIB, 20, "refused"),
    ("Pioneer.One.S01E02.1080p.WEB-DL.DD5.1.H264-HTML", "episode", 1 * GIB, 10, "html"),
    ("Pioneer.One.S01E03.1080p.WEB-DL.DD5.1.H264-SHORT", "episode", 1 * GIB, 30, "short"),
    ("Pioneer.One.S01E03.720p.WEB-DL.DD5.1.H264-STALLED", "episode", 1 * GIB // 2, 5, "stalled"),
    # For a title that has its -LAB file already: the next one that a search takes, one of the same quality, and one of a
    # lower quality. The app takes the resolution from the picture, so only the source is lower.
    # Radarr refuses more than 800 MB for this short film in a search, so -NEXT is smaller.
    # It has more seeders than -LAB, because the second indexer still offers -LAB when the first one is blocked.
    ("Big.Buck.Bunny.2008.1080p.WEB-DL.DD5.1.H264-NEXT", "movie", 3 * GIB // 4, 5000, "good"),
    ("Big.Buck.Bunny.2008.1080p.HDTV.H264-LOWER", "movie", 1 * GIB, 4, "good"),
    ("Big.Buck.Bunny.2008.1080p.WEB-DL.DD5.1.H264-SAME", "movie", 1 * GIB, 3, "good"),
    ("Pioneer.One.S01E01.1080p.WEB-DL.DD5.1.H264-NEXT", "episode", 1 * GIB, 5000, "good"),
    ("Pioneer.One.S01E01.1080p.HDTV.H264-LOWER", "episode", 1 * GIB, 4, "good"),
    ("Pioneer.One.S01E01.1080p.WEB-DL.DD5.1.H264-SAME", "episode", 1 * GIB, 3, "good"),
]
CATEGORY = {"movie": 2040, "episode": 5040}
SITE_CATEGORY = {"movie": 1, "episode": 2}
SOURCE = {"good": "good.mkv", "short": "short.mkv", "slow": "slow.bin", "stalled": "slow.bin", "refused": "short.mkv"}


def bencode(value):
    if isinstance(value, int):
        return b"i%de" % value
    if isinstance(value, str):
        value = value.encode()
    if isinstance(value, bytes):
        return b"%d:%s" % (len(value), value)
    if isinstance(value, list):
        return b"l" + b"".join(map(bencode, value)) + b"e"
    return b"d" + b"".join(bencode(k) + bencode(value[k]) for k in sorted(value)) + b"e"


def torrent(title, kind, path):
    pieces = b""
    with open(path, "rb") as file:
        while block := file.read(PIECE):
            pieces += hashlib.sha1(block).digest()
    if kind == "refused":
        # Radarr and Sonarr read this torrent, but Transmission finds too few piece hashes.
        pieces = pieces[:-20]
    name = f"{title}.mkv"
    info = {"name": name, "length": os.path.getsize(path), "piece length": PIECE, "pieces": pieces, "private": 1}
    data = {"info": info, "created by": "mediactl lab", "creation date": 1700000000}
    if kind != "stalled":
        folder = "slow" if kind == "slow" else "files"
        data["url-list"] = f"{SITE}/{folder}/{name}"
    return bencode(data)


def feed_item(release, published):
    title, category, size, seeders, kind = release
    link = f"{SITE}/html" if kind == "html" else f"{SITE}/torrents/{title}.torrent"
    attributes = {"category": CATEGORY[category], "seeders": seeders, "peers": seeders + 2, "size": size}
    return "\n".join(
        [
            "    <item>",
            f"      <title>{escape(title)}</title>",
            f"      <guid>{SITE}/details/{escape(title)}</guid>",
            f"      <link>{escape(link)}</link>",
            f"      <comments>{SITE}/details/{escape(title)}</comments>",
            f"      <pubDate>{format_datetime(published)}</pubDate>",
            f"      <size>{size}</size>",
            f'      <enclosure url="{escape(link)}" length="{size}" type="application/x-bittorrent" />',
            *(f'      <torznab:attr name="{name}" value="{value}" />' for name, value in attributes.items()),
            "    </item>",
        ]
    )


def feed(items):
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">\n'
        "  <channel>\n    <title>Lab</title>\n" + "\n".join(items) + "\n  </channel>\n</rss>\n"
    )


CAPS = """<?xml version="1.0" encoding="UTF-8"?>
<caps>
  <server title="Lab" />
  <limits max="100" default="100" />
  <searching>
    <search available="yes" supportedParams="q" />
    <tv-search available="yes" supportedParams="q,season,ep" />
    <movie-search available="yes" supportedParams="q" />
  </searching>
  <categories>
    <category id="2000" name="Movies"><subcat id="2040" name="Movies/HD" /></category>
    <category id="5000" name="TV"><subcat id="5040" name="TV/HD" /></category>
  </categories>
</caps>
"""
WRONG_KEY = '<?xml version="1.0" encoding="UTF-8"?>\n<error code="100" description="Invalid API Key" />\n'


def site_row(release, published):
    title, category, size, seeders, kind = release
    link = "/html" if kind == "html" else f"/torrents/{title}.torrent"
    cells = {
        "category": SITE_CATEGORY[category],
        "title": f'<a href="/details/{escape(title)}">{escape(title)}</a>',
        "download": f'<a href="{escape(link)}">get</a>',
        "size": f"{size} B",
        "seeders": seeders,
        "leechers": 2,
        "date": published.strftime("%Y-%m-%d %H:%M:%S +00:00"),
    }
    return "<tr>" + "".join(f'<td class="{name}">{value}</td>' for name, value in cells.items()) + "</tr>"


def write(path, content):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as file:
        file.write(content if isinstance(content, bytes) else content.encode())


def main(source, www):
    now = datetime.now(timezone.utc).replace(microsecond=0)
    dated = [(release, now - timedelta(days=2, minutes=index)) for index, release in enumerate(RELEASES)]
    for (title, _, _, _, kind), _ in dated:
        if kind == "html":
            continue
        path = os.path.join(source, SOURCE[kind])
        write(f"{www}/torrents/{title}.torrent", torrent(title, kind, path))
        if kind != "stalled":
            os.makedirs(f"{www}/files", exist_ok=True)
            shutil.copyfile(path, f"{www}/files/{title}.mkv")
    for name, category in (("all", None), ("movies", "movie"), ("episodes", "episode")):
        items = [feed_item(release, date) for release, date in dated if category in (None, release[1])]
        write(f"{www}/torznab/{name}.xml", feed(items))
    write(f"{www}/torznab/caps.xml", CAPS)
    write(f"{www}/torznab/wrong-key.xml", WRONG_KEY)
    rows = "\n".join(site_row(release, date) for release, date in dated)
    page = f'<!doctype html><title>Lab</title>\n<table id="releases"><tbody>\n{rows}\n</tbody></table>\n'
    write(f"{www}/site/index.html", page)


if __name__ == "__main__":
    main(*sys.argv[1:])
