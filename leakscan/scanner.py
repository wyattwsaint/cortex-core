"""The leak scan's rules and tree walk. See the package docstring for the design."""
import argparse
import hashlib
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path

DEFAULT_MAX_BYTES = 1024 * 1024

# SHA-256 of the lowercase literal, per rule. Never the literal itself.
PRIVATE_DIGESTS = {
    "employer-name": frozenset({
        "256668e09eba3173cc8d5ea2aebc15755da5625364be5081e83d64c209defa2d",
        "1f5c6bb57795c5633278dc4a4d85611f92f5155f6f7608ba9de086e81430dd94",
    }),
    "tailnet-name": frozenset({
        "80b9a0c5e7c11f3d5dcf67999558f7f2bde5be7e1860701c27d39b83e0f237f6",
    }),
    "pi-hostname": frozenset({
        "85b42e1702877c851eb7412fe958c8fb447c3207b4798fadab42ea8539046ce1",
    }),
    "home-path": frozenset({
        "85b42e1702877c851eb7412fe958c8fb447c3207b4798fadab42ea8539046ce1",
        "2ae4f2da880796d39d4ee87c8a9896a8208e0e6d616656d1a951dc01a651e4e3",
    }),
}

# Rules whose digested words are also sought inside longer tokens ("<name>Inc",
# CamelCase, "<name>019"): every window of these lengths over the line's
# alphanumerics, separators removed, is hashed. The lengths of the digested
# words, nothing more.
SUBSTRING_LENGTHS = {
    "employer-name": frozenset({6, 21}),
}

# The known-fake credentials the sequestering tests (api/src/sequester.rs) feed
# to the credential detector, as the exact source lines that carry them
# (stripped of indentation). A secret match is allowed only when its whole line
# is one of these, so the generic key header alone, in a real key file, is still
# caught. Assembled from pieces so this file holds no secret shape itself.
FIXTURE_ALLOWLIST = frozenset({
    '"' + "gh" + "p_16C7e42F292c6912E7710c838347Ae178B4a" + '",',
    '"' + "AK" + "IAIOSFODNN7EXAMPLE is the access id" + '",',
    '"' + "-----BEGIN OPENSSH " + "PRIVATE KEY-----" + '",',
})

_NGRAM_MAX = 3

@dataclass(frozen=True)
class _ShapeRule:
    name: str
    pattern: "re.Pattern"
    is_secret: bool = False  # waived on a FIXTURE_ALLOWLIST line


# Content rules that are plain shapes. The base64 rule (below) yields to any
# secret match on the same span, so a token is reported once, by its own name.
_SHAPE_RULES = [
    _ShapeRule("cgnat-address", re.compile(
        r"(?<![\d.])100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d{1,3}(?![\d])")),
    _ShapeRule("lan-address", re.compile(r"(?<![\d.])192\.168\.\d{1,3}(?![\d])")),
    # Tailscale's IPv6 ULA /48 prefix (colons escaped so the pattern's own source
    # does not match it).
    _ShapeRule("tailscale-ipv6-address", re.compile(
        r"(?<![0-9A-Fa-f:])fd7a\:115c\:a1e0\:", re.IGNORECASE)),
    _ShapeRule("tailnet-hostname", re.compile(
        r"\b[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.ts\.net\b", re.IGNORECASE)),
    _ShapeRule("github-token", re.compile(
        r"\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{22,})"), is_secret=True),
    _ShapeRule("jwt", re.compile(
        r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}"), is_secret=True),
    _ShapeRule("private-key", re.compile(
        r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----"), is_secret=True),
    _ShapeRule("cloud-access-key", re.compile(
        r"\b(?:(?:AKIA|ASIA)[A-Z0-9]{16}|AIza[A-Za-z0-9_-]{35})\b"), is_secret=True),
]

# Standard and URL-safe base64 alphabets.
_BASE64 = re.compile(r"(?<![A-Za-z0-9+/_=-])[A-Za-z0-9+/_-]{40,}={0,2}")
_EMAIL = re.compile(
    r"[A-Za-z0-9._%+-]+@([A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.([A-Za-z]{2,}))\b")
_NOT_A_TLD = {"png", "jpg", "jpeg", "gif", "svg", "webp"}
_EXAMPLE_DOMAIN = re.compile(r"(?:^|\.)example\.(?:com|org|net)$", re.IGNORECASE)
_TOKEN = re.compile(r"[a-z0-9]+")
_HOST_POSITION = re.compile(
    r"@([A-Za-z0-9-]+)"
    r"|\b([A-Za-z0-9-]+)\.local\b"
    r"|//([A-Za-z0-9-]+)(?=[:/])"
    r"|\bssh\s+(?:-\S+\s+)*(?:[\w.-]+@)?([A-Za-z0-9-]+)")
_HOME_PATH = re.compile(
    r"(?:/home/|/Users/|\b[A-Za-z]:[\\/]+Users[\\/]+)([A-Za-z0-9._-]+)", re.IGNORECASE)

_WORKFLOW = re.compile(r"^\.github/workflows/[^/]+\.ya?ml$")
_RUNS_ON = re.compile(r"^(\s*)(?:-\s*)?runs-on:\s*(.*)$")
_HOSTED_LABEL = re.compile(r"^(?:ubuntu|windows|macos)-[\w.-]+$")


@dataclass(frozen=True, order=True)
class Finding:
    """One rule hit. ``line`` is 1-based; 0 means the whole file."""

    path: str
    line: int
    rule: str

    def __str__(self):
        return f"{self.path}:{self.line}: {self.rule}"


def _digest(word):
    return hashlib.sha256(word.lower().encode("utf-8")).hexdigest()


def _ngrams(line):
    tokens = _TOKEN.findall(line.lower())
    for i in range(len(tokens)):
        for n in range(1, _NGRAM_MAX + 1):
            if i + n <= len(tokens):
                yield "".join(tokens[i:i + n])


def _email_allowed(match):
    """``noreply@…``, ``…@<x>.noreply.<y>`` and ``…@example.com`` forms only."""
    local = match.group(0).split("@", 1)[0].lower()
    domain, tld = match.group(1), match.group(2)
    if tld.lower() in _NOT_A_TLD:
        return True
    return (local in ("noreply", "no-reply")
            or "noreply" in domain.lower().split(".")
            or bool(_EXAMPLE_DOMAIN.search(domain)))


def _has_mixed_charset(s):
    return any(c.isupper() for c in s) and any(c.islower() for c in s) and any(c.isdigit() for c in s)


def _shape_hits(line):
    """Plain-regex rules; secret rules are waived on an allowlisted fixture line."""
    hits = set()
    fixture_line = line.strip() in FIXTURE_ALLOWLIST
    secret_spans = []
    for rule in _SHAPE_RULES:
        for m in rule.pattern.finditer(line):
            if rule.is_secret:
                secret_spans.append(m.span())
                if fixture_line:
                    continue
            hits.add(rule.name)
    for m in _BASE64.finditer(line):
        start, end = m.span()
        if any(s < end and start < e for s, e in secret_spans):
            continue
        if _has_mixed_charset(m.group(0)) and not fixture_line:
            hits.add("base64-key-material")
    if any(not _email_allowed(m) for m in _EMAIL.finditer(line)):
        hits.add("email-address")
    return hits


def _windows(line, lengths):
    joined = "".join(_TOKEN.findall(line.lower()))
    for n in lengths:
        for i in range(len(joined) - n + 1):
            yield joined[i:i + n]


def _digest_hits(line):
    """Rules matched by hashing candidates against ``PRIVATE_DIGESTS``."""
    grams = list(_ngrams(line))
    candidates = {
        "employer-name": grams,
        "tailnet-name": grams,
        "pi-hostname": (next(g for g in m.groups() if g is not None)
                        for m in _HOST_POSITION.finditer(line)),
        "home-path": (m.group(1) for m in _HOME_PATH.finditer(line)),
    }
    hits = set()
    for rule, words in candidates.items():
        digests = PRIVATE_DIGESTS.get(rule, frozenset())
        lengths = SUBSTRING_LENGTHS.get(rule, ())
        if any(_digest(w) in digests for w in words) or \
                any(_digest(w) in digests for w in _windows(line, lengths)):
            hits.add(rule)
    return hits


def _line_rules(line):
    return _shape_hits(line) | _digest_hits(line)


def _uncomment(text):
    return text.split("#", 1)[0].strip()


def _names_custom_runner(value):
    """Whether a ``runs-on`` value (scalar or flow list) names a non-hosted label."""
    value = _uncomment(value)
    if value.startswith("[") and value.endswith("]"):
        value = value[1:-1]
    labels = [v.strip().strip("'\"") for v in value.split(",") if v.strip()]
    return any(not _HOSTED_LABEL.match(label) and "${{" not in label for label in labels)


def _runner_findings(lines):
    """Line numbers in a workflow that name a non-GitHub-hosted runner."""
    flagged = set()
    i = 0
    while i < len(lines):
        if "self-hosted" in lines[i].lower():
            flagged.add(i + 1)
        m = _RUNS_ON.match(lines[i])
        if not m:
            i += 1
            continue
        indent, value = len(m.group(1)), m.group(2)
        if _uncomment(value):
            if _names_custom_runner(value):
                flagged.add(i + 1)
            i += 1
            continue
        # Block form: list items, or a group/labels mapping.
        j = i + 1
        while j < len(lines) and (not lines[j].strip()
                                  or len(lines[j]) - len(lines[j].lstrip()) > indent):
            item = lines[j].strip()
            if item.startswith("group:"):
                flagged.add(j + 1)
            elif item.startswith("labels:") or item.startswith("- "):
                rest = item.split(":", 1)[1] if item.startswith("labels:") else item[2:]
                if _names_custom_runner(rest):
                    flagged.add(j + 1)
            j += 1
        i = j
    return flagged


def scan_text(text, path="<text>"):
    """Every content-rule finding in ``text``, reported against ``path``."""
    findings = set()
    lines = text.splitlines()
    for n, line in enumerate(lines, start=1):
        for rule in _line_rules(line):
            findings.add(Finding(path, n, rule))
    if _WORKFLOW.match(path):
        for n in _runner_findings(lines):
            findings.add(Finding(path, n, "self-hosted-runner"))
    return sorted(findings)


def load_ship_set(path):
    """Ship-set entries from a file: one relative path per line, ``#`` comments.

    An entry names a file, or a directory whose whole subtree ships.
    """
    entries = []
    for raw in Path(path).read_text(encoding="utf-8").splitlines():
        entry = _uncomment(raw).strip("/")
        if entry:
            entries.append(entry)
    return entries


def _in_ship_set(rel, entries):
    return any(rel == e or rel.startswith(e + "/") for e in entries)


_PRINTABLE_RUN = re.compile(rb"[\t\x20-\x7e]{6,}")


def _utf16_codec(data):
    """The UTF-16 codec for ``data`` if it has a BOM or alternating NULs, else None."""
    if data[:2] in (b"\xff\xfe", b"\xfe\xff"):
        return "utf-16"
    sample = data[:8192]
    half = len(sample) // 2
    if not half:
        return None
    even_nuls, odd_nuls = sample[0::2].count(0), sample[1::2].count(0)
    if odd_nuls >= 0.6 * half and even_nuls <= 0.1 * half:
        return "utf-16-le"
    if even_nuls >= 0.6 * half and odd_nuls <= 0.1 * half:
        return "utf-16-be"
    return None


def _scan_bytes(data, rel):
    if b"\0" not in data[:8192]:
        return scan_text(data.decode("utf-8", errors="replace"), rel)
    codec = _utf16_codec(data)
    if codec:
        return scan_text(data.decode(codec, errors="replace"), rel)
    # Other binary: the content rules over each printable run, on its line.
    findings = set()
    for m in _PRINTABLE_RUN.finditer(data):
        line = data.count(b"\n", 0, m.start()) + 1
        for rule in _line_rules(m.group(0).decode("ascii")):
            findings.add(Finding(rel, line, rule))
    return sorted(findings)


def scan_tree(root, *, ship_set=None, max_bytes=DEFAULT_MAX_BYTES):
    """Every finding under ``root``. ``ship_set`` None turns that rule off.

    A file that cannot be stat'd or read (broken symlink, permissions) is
    reported as ``unreadable`` rather than stopping the scan.
    """
    root = Path(root)
    findings = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d != ".git")
        for name in sorted(filenames):
            full = Path(dirpath) / name
            rel = full.relative_to(root).as_posix()
            if ship_set is not None and not _in_ship_set(rel, ship_set):
                findings.append(Finding(rel, 0, "not-in-ship-set"))
            try:
                if full.stat().st_size > max_bytes:
                    findings.append(Finding(rel, 0, "file-too-large"))
                    continue
                data = full.read_bytes()
            except OSError:
                findings.append(Finding(rel, 0, "unreadable"))
                continue
            findings.extend(_scan_bytes(data, rel))
    return sorted(findings)


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="python -m leakscan",
        description="Report every private-infra, PII or secret leak in a tree.")
    parser.add_argument("tree", help="directory to scan")
    parser.add_argument("--ship-set", metavar="FILE",
                        help="allowlist of shippable paths; without it that rule is off")
    parser.add_argument("--max-bytes", type=int, default=DEFAULT_MAX_BYTES,
                        help=f"largest allowed file (default {DEFAULT_MAX_BYTES})")
    args = parser.parse_args(argv)
    if not Path(args.tree).is_dir():
        parser.error(f"not a directory: {args.tree}")
    ship_set = load_ship_set(args.ship_set) if args.ship_set else None
    findings = scan_tree(args.tree, ship_set=ship_set, max_bytes=args.max_bytes)
    for f in findings:
        print(f)
    print(f"leakscan: {len(findings)} finding(s)", file=sys.stderr)
    return 1 if findings else 0
