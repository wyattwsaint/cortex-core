"""Leak scan: walk a tree and report every private-infra, PII or secret finding.

Stdlib only, so it runs anywhere Python 3.9+ does — the private repo's CI, the
snapshot script, and ``cortex-core``'s own CI all run this same module.

Entry points:

* ``scan_tree(root, ship_set=None, max_bytes=...)`` — every finding in a tree.
* ``scan_text(text, path)`` — the content rules over one string (the eval
  corpus check uses this).
* ``python -m leakscan TREE [--ship-set FILE] [--max-bytes N]`` — prints one
  ``path:line: rule`` per finding and exits 1 if there are any, 0 if clean.

Findings never carry the matched text, so a scan log is safe to publish.

How private literals are kept out of this module
------------------------------------------------
The scanner ships publicly and must pass a scan of itself, so the employer's
name, the Pi's hostname, the Operator's home-path username and the real
tailnet name never appear here in plaintext. Each is stored as the SHA-256 hex
digest of its lowercase form (``PRIVATE_DIGESTS``), and candidates drawn from
the text are hashed and compared:

* ``employer-name`` / ``tailnet-name``: every run of 1-3 adjacent alphanumeric
  tokens, joined without separators — so ``Foo Bar``, ``foo-bar`` and
  ``FooBar`` all normalise to ``foobar``. The employer is also sought inside
  longer tokens (``FooBarInc``, ``FOOBAR019``): every window of the lengths in
  ``SUBSTRING_LENGTHS`` over the line's alphanumerics is hashed too.
* ``pi-hostname``: words in a host position only (``user@HOST``,
  ``HOST.local``, ``//HOST:`` or ``//HOST/``, ``ssh [user@]HOST``), because the
  hostname is an ordinary word that prose uses freely.
* ``home-path``: the username segment of ``/home/USER``, ``/Users/USER`` and
  ``X:\\Users\\USER``.

The digests hide the literals from grep and from the scan, not from a
determined guesser: they are obscurity, not secrecy, which is all this needs.

Generic shapes (CGNAT, Tailscale IPv6 and 192.168 addresses, ``*.ts.net``,
emails, secret shapes) are plain regexes.

Files are read as UTF-8; UTF-16 (BOM or alternating NULs) is decoded as such,
and any other binary has its printable runs of 6+ characters scanned. A file
that cannot be read is reported as ``unreadable``.

The known-fake credentials the sequestering tests depend on are allowed by
exact string — the whole source line that carries each, indentation stripped
(``FIXTURE_ALLOWLIST``) — and never by file: a near-miss of one, the generic
key header on a line of its own, or a real credential in the same file, is
still reported.
"""
from .scanner import (
    DEFAULT_MAX_BYTES,
    FIXTURE_ALLOWLIST,
    PRIVATE_DIGESTS,
    SUBSTRING_LENGTHS,
    Finding,
    load_ship_set,
    main,
    scan_text,
    scan_tree,
)

__all__ = [
    "DEFAULT_MAX_BYTES",
    "FIXTURE_ALLOWLIST",
    "PRIVATE_DIGESTS",
    "SUBSTRING_LENGTHS",
    "Finding",
    "load_ship_set",
    "main",
    "scan_text",
    "scan_tree",
]
