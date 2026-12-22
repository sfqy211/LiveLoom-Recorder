"""Align only the Recorder's own lockfile entry before a locked release build."""
import re
import sys
from pathlib import Path

version = sys.argv[1]
if not re.fullmatch(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?", version):
    raise SystemExit("Invalid release version")
path = Path("Cargo.lock")
before = path.read_text(encoding="utf-8")
updated, count = re.subn(
    r'(?m)^(name = "liveloom-recorder"\nversion = ")[^"]+"$',
    lambda match: match[1] + version + '"',
    before,
)
if count != 1:
    raise SystemExit("Expected exactly one liveloom-recorder entry in Cargo.lock")
if updated != before:
    path.write_text(updated, encoding="utf-8", newline="\n")
