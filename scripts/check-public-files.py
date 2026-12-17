#!/usr/bin/env python3
"""Check the files of the public repository.

1. Every file (tracked, or untracked and not ignored) matches a provenance.toml
   [[files]] rule, and no matched rule is still `status = "unconfirmed"`.
2. Every rule matches at least one file, so the record does not go stale.
3. No file contains a credential or a personal e-mail address.
"""
import pathlib
import re
import subprocess
import sys
import tomllib

root = pathlib.Path(__file__).resolve().parent.parent
record = tomllib.loads((root / "provenance.toml").read_text(encoding="utf-8"))


def pattern(glob):
    regex = ""
    i = 0
    while i < len(glob):
        if glob.startswith("**/", i):
            regex += "(?:.*/)?"
            i += 3
        elif glob.startswith("**", i):
            regex += ".*"
            i += 2
        elif glob[i] == "*":
            regex += "[^/]*"
            i += 1
        elif glob[i] == "?":
            regex += "[^/]"
            i += 1
        else:
            regex += re.escape(glob[i])
            i += 1
    return re.compile(regex + r"\Z")


rules = [(rule, [pattern(glob) for glob in rule["paths"]]) for rule in record["files"]]
tracked = subprocess.run(
    ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], cwd=root, check=True, capture_output=True, text=True
).stdout.split("\0")
# Paths deleted from the working tree but still in the index are not shipped.
files = sorted(
    path
    for path in tracked
    if path and (root / path).is_file()
)

errors = []
used = [0] * len(rules)
unconfirmed = []
for path in files:
    for index, (rule, patterns) in enumerate(rules):
        if any(p.match(path) for p in patterns):
            used[index] += 1
            if rule.get("status", "confirmed") != "confirmed":
                unconfirmed.append(path)
            break
    else:
        errors.append(f"{path}: no provenance rule; add its origin and license to provenance.toml")
for (rule, _), count in zip(rules, used):
    if count == 0:
        errors.append(f"provenance rule {rule['paths']} matches no public file")
if unconfirmed:
    folders = sorted({path.rsplit("/", 1)[0] for path in unconfirmed})
    errors.append(
        f"{len(unconfirmed)} public files have unconfirmed origin: " + ", ".join(folders)
    )

# Credentials and personal addresses. Upstream author addresses are expected in vendor/
# and in the third-party license texts that exported games carry.
THIRD_PARTY_TEXT = ("vendor/", "scripts/license-texts/", "crates/mir-project/src/export/THIRD-PARTY-NOTICES.txt")
SECRETS = [
    ("private key", re.compile(rb"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("AWS access key", re.compile(rb"\bAKIA[0-9A-Z]{16}\b")),
    ("GitHub token", re.compile(rb"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{40,})\b")),
    ("Slack token", re.compile(rb"\bxox[abprs]-[A-Za-z0-9-]{10,}")),
    ("Google API key", re.compile(rb"\bAIza[0-9A-Za-z_-]{35}\b")),
    ("API secret key", re.compile(rb"\bsk-(?:ant-|proj-|live_)?[A-Za-z0-9_-]{24,}")),
    ("assigned secret", re.compile(rb"(?i)\b(?:password|passwd|secret|api_key|apikey|token)\s*[:=]\s*[\"'][^\"'\s]{12,}[\"']")),
]
EMAIL = re.compile(rb"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}")
ALLOWED_EMAIL = re.compile(rb"(?:@users\.noreply\.github\.com|@example\.(?:com|org|net)|@\d+x\.png)\Z")
for path in files:
    data = (root / path).read_bytes()
    if b"\0" in data[:8192]:
        continue
    for name, secret in SECRETS:
        if secret.search(data):
            errors.append(f"{path}: looks like it contains a {name}")
    if not path.startswith(THIRD_PARTY_TEXT):
        for match in EMAIL.finditer(data):
            if not ALLOWED_EMAIL.search(match.group()):
                errors.append(f"{path}: contains the e-mail address {match.group().decode()}")

if errors:
    print("Public file check failed:", file=sys.stderr)
    for error in errors:
        print(f"  - {error}", file=sys.stderr)
    sys.exit(1)
print(f"{len(files)} public files have a recorded origin and no credentials.")
