"""Build the public update index from paginated GitHub releases."""
import json
import re
import sys
from pathlib import Path

TAG = re.compile(r"v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)")


def latest(pages):
    stable = {}
    for page in pages:
        for release in page:
            match = TAG.fullmatch(release["tag_name"])
            if match and not release["draft"] and not release["prerelease"]:
                stable[tuple(map(int, match.groups()))] = release
    if not stable:
        return None
    release = stable[max(stable)]
    summary = []
    for line in (release.get("body") or "").splitlines():
        if line.startswith(("- ", "* ")):
            text = re.sub(r" by @\S+ in https://.*$", "", line[2:].strip())
            summary.append(text[:160])
    return {
        "version": release["tag_name"][1:],
        "release_url": release["html_url"],
        "published_at": release["published_at"],
        "summary": summary[:5],
    }


if __name__ == "__main__":
    index = latest(json.load(sys.stdin))
    if index:
        Path(sys.argv[1]).write_text(json.dumps(index, ensure_ascii=False) + "\n", encoding="utf-8")

