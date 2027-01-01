"""Render the tap's k6-rs.rb from the tagged release's SHA256SUMS."""

import argparse
import re
from pathlib import Path


def render_formula(tag: str, checksums: Path) -> str:
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        raise ValueError(f"expected a stable vX.Y.Z release tag, got {tag!r}")

    hashes = {}
    for line in checksums.read_text().splitlines():
        digest, filename = line.split()
        if not re.fullmatch(r"[0-9a-f]{64}", digest) or filename in hashes:
            raise ValueError(f"invalid checksum entry for {filename}")
        hashes[filename] = digest

    template = Path(__file__).resolve().parents[1] / "Formula/k6-rs.rb"
    formula = re.sub(r'^  version ".*"$', f'  version "{tag[1:]}"', template.read_text(), flags=re.M)

    def replace_digest(match: re.Match) -> str:
        filename = match[2].replace("#{version}", tag[1:])
        return match[1] + hashes[filename]

    formula, count = re.subn(
        r'(url ".*/(k6-rs-[^/"]+\.tar\.gz)"\s+sha256 ")[0-9a-f]{64}',
        replace_digest,
        formula,
    )
    if count != 4 or f'  version "{tag[1:]}"' not in formula:
        raise ValueError("expected a version and four platform URLs in Formula/k6-rs.rb")
    return formula


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("checksums", type=Path)
    args = parser.parse_args()
    print(render_formula(args.tag, args.checksums), end="")
