"""Behaviour tests for the leak scan, through its public entry points only.

Every violating string is assembled at test time and written into a fixture
tree under ``tmp_path``. None is committed: this file ships with the scanner and
the scanner is run over its own directory, so a literal leak here would fail
the very scan it tests. The digest-matched rules (employer, tailnet name, Pi
hostname, home path) are exercised by swapping in the digest of a dummy word.
"""
import hashlib
import os
import shutil
from pathlib import Path

import pytest

import leakscan

PACKAGE_DIR = Path(leakscan.__file__).parent
REPO_ROOT = PACKAGE_DIR.parent


def _tree(root: Path, files: dict) -> Path:
    for rel, body in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(body, bytes):
            p.write_bytes(body)
        else:
            p.write_text(body, encoding="utf-8")
    return root


def _rules(findings):
    return {(f.path, f.line, f.rule) for f in findings}


def _sha(word):
    return hashlib.sha256(word.encode("utf-8")).hexdigest()


@pytest.fixture
def dummy_digests(monkeypatch):
    """Point every digest rule at harmless dummy words instead of the real ones."""
    for rule, word in {
        "employer-name": "zorblaxwidgets",
        "tailnet-name": "tailq9q9q9",
        "pi-hostname": "gizmo",
        "home-path": "quentin",
    }.items():
        monkeypatch.setitem(leakscan.PRIVATE_DIGESTS, rule, frozenset({_sha(word)}))
    monkeypatch.setitem(leakscan.SUBSTRING_LENGTHS, "employer-name",
                        frozenset({len("zorblaxwidgets")}))


# --- one fixture tree per rule ---------------------------------------------

def test_a_cgnat_address_is_reported_with_path_line_and_rule(tmp_path):
    ip = ".".join(["100", "64", "1", "2"])
    _tree(tmp_path, {"docs/notes.md": "first line\nssh to " + ip + "\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {("docs/notes.md", 2, "cgnat-address")}


def test_an_address_just_outside_cgnat_is_not_reported(tmp_path):
    _tree(tmp_path, {"a.txt": ".".join(["100", "128", "1", "2"]) + " and 100.4%\n"})
    assert leakscan.scan_tree(tmp_path) == []


def test_a_lan_address_is_reported(tmp_path):
    _tree(tmp_path, {"cfg/env.example": "HOST=" + ".".join(["192", "168", "50", "9"]) + "\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {("cfg/env.example", 1, "lan-address")}


def test_a_tailnet_hostname_is_reported(tmp_path):
    _tree(tmp_path, {"r.md": "reach box." + "tailxyz" + ".ts" + ".net now\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {("r.md", 1, "tailnet-hostname")}


def test_the_real_tailnet_name_is_reported_bare(tmp_path, dummy_digests):
    _tree(tmp_path, {"r.md": "the tailnet is TAILQ9Q9Q9 today\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {("r.md", 1, "tailnet-name")}


def test_the_pi_hostname_is_reported_in_a_host_position_only(tmp_path, dummy_digests):
    _tree(tmp_path, {
        "ops.md": "ssh gizmo\nopen http://gizmo:3000/health\nping gizmo.local\n",
        "prose.md": "the gizmo runs everything\n",
    })
    assert _rules(leakscan.scan_tree(tmp_path)) == {
        ("ops.md", 1, "pi-hostname"),
        ("ops.md", 2, "pi-hostname"),
        ("ops.md", 3, "pi-hostname"),
    }


def test_the_operator_home_path_is_reported(tmp_path, dummy_digests):
    _tree(tmp_path, {"a.sh": "cd /home/quentin/app\n", "b.json": '{"p": "C:\\\\Users\\\\Quentin\\\\x"}\n',
                     "c.sh": "cd /home/someoneelse\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {
        ("a.sh", 1, "home-path"),
        ("b.json", 1, "home-path"),
    }


def test_a_personal_email_is_reported_but_allowlisted_forms_pass(tmp_path):
    at = "@"
    _tree(tmp_path, {
        "bad.md": "mail jane.doe" + at + "corp-mail.io\n"
                  "jane.noreply" + at + "gmail.com\n"
                  "jane" + at + "noreply-mail.ru\n",
        "ok.md": "bot" + at + "users.noreply.github.com\nnoreply" + at + "anthropic.com\n"
                 "me" + at + "example.com\nyou" + at + "mail.example.org\nicon" + at + "2x.png\n",
    })
    assert _rules(leakscan.scan_tree(tmp_path)) == {
        ("bad.md", n, "email-address") for n in (1, 2, 3)
    }


@pytest.mark.parametrize("spelling", ["Zorblax Widgets", "zorblax-widgets", "ZorblaxWidgets"])
def test_the_employer_name_is_reported_in_any_spelling(tmp_path, dummy_digests, spelling):
    _tree(tmp_path, {"CONTEXT.md": "realm for " + spelling + " data\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {("CONTEXT.md", 1, "employer-name")}


@pytest.mark.parametrize("token", ["ZorblaxWidgetsInc", "zorblaxwidgets2024", "XZORBLAXWIDGETS019"])
def test_the_employer_name_is_reported_inside_longer_tokens(tmp_path, dummy_digests, token):
    _tree(tmp_path, {"a.md": "tag " + token + " here\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {("a.md", 1, "employer-name")}


def test_a_tailscale_ipv6_address_is_reported(tmp_path):
    addr = ":".join(["fd7a", "115c", "a1e0", "ab12", "", "1"])
    _tree(tmp_path, {"n.md": "v6 " + addr + "\nfd00::1 is fine\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {("n.md", 1, "tailscale-ipv6-address")}


SECRETS = {
    "github-token": "gh" + "p_" + "A1b2C3d4" * 5,
    "jwt": "ey" + "J" + "hbGciOiJIUzI1NiJ9" + ".ey" + "J" + "zdWIiOiIxMjM0NSJ9" + ".c2lnbmF0dXJlLXZhbHVl",
    "private-key": "-----BEGIN " + "RSA PRIVATE" + " KEY-----",
    "pgp-private-key": "-----BEGIN " + "PGP PRIVATE" + " KEY BLOCK-----",
    "cloud-access-key": "AK" + "IA" + "QWERTY2345678901",
    "base64-key-material": "Zm9v" + "Q3x9" * 10 + "aB==",
    "urlsafe-base64": "Zm9v" + "Q3-_x9" * 8 + "aB",
}

_RULE_OF = {"pgp-private-key": "private-key", "urlsafe-base64": "base64-key-material"}


@pytest.mark.parametrize("kind", sorted(SECRETS))
def test_a_secret_shaped_string_is_reported(tmp_path, kind):
    rule = _RULE_OF.get(kind, kind)
    _tree(tmp_path, {"src/conf.py": "x = 1\nKEY = '" + SECRETS[kind] + "'\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {("src/conf.py", 2, rule)}


def test_hex_digests_and_long_identifiers_are_not_mistaken_for_key_material(tmp_path):
    _tree(tmp_path, {
        "Cargo.lock": 'checksum = "' + _sha("anything") + '"\n',
        "t.rs": "fn a_near_miss_of_an_allowlisted_fixture_is_still_caught_2() {}\n"
                "// docs/adr/0002-cortex-core-is-a-fresh-history-snapshot.md\n"
                "id = 123e4567-e89b-12d3-a456-426614174000-123e4567-e89b\n",
    })
    assert leakscan.scan_tree(tmp_path) == []


def test_a_file_over_the_size_threshold_is_reported(tmp_path):
    _tree(tmp_path, {"dump.json": "x" * 101, "small.json": "x" * 100})
    assert _rules(leakscan.scan_tree(tmp_path, max_bytes=100)) == {("dump.json", 0, "file-too-large")}


def test_a_path_outside_the_ship_set_is_reported(tmp_path):
    tree = _tree(tmp_path / "tree", {"api/src/main.rs": "fn main() {}\n", "README.md": "hi\n",
                                     "scripts/run.sh": "echo\n"})
    ship = tmp_path / "ship-set.txt"
    ship.write_text("# shipped\napi/\nREADME.md\n", encoding="utf-8")
    assert _rules(leakscan.scan_tree(tree, ship_set=leakscan.load_ship_set(ship))) == {
        ("scripts/run.sh", 0, "not-in-ship-set"),
    }


def test_without_a_ship_set_that_rule_is_off(tmp_path):
    _tree(tmp_path, {"anything/at/all.txt": "fine\n"})
    assert leakscan.scan_tree(tmp_path) == []


def test_a_self_hosted_runner_label_in_a_workflow_is_reported(tmp_path):
    label = "self" + "-hosted"
    _tree(tmp_path, {
        ".github/workflows/ci.yml": "jobs:\n  a:\n    runs-on: [" + label + ", box]\n"
                                    "  b:\n    runs-on: ubuntu-24.04-arm\n"
                                    "  c:\n    runs-on: my-box\n"
                                    "  d:\n    runs-on:\n      - ubuntu-24.04\n      - big-box\n",
        "docs/ci.md": "we used " + label + " runners once\n",
    })
    assert _rules(leakscan.scan_tree(tmp_path)) == {
        (".github/workflows/ci.yml", 3, "self-hosted-runner"),
        (".github/workflows/ci.yml", 7, "self-hosted-runner"),
        (".github/workflows/ci.yml", 11, "self-hosted-runner"),
    }


# --- encodings and unreadable files ----------------------------------------

@pytest.mark.parametrize("codec", ["utf-16", "utf-16-le", "utf-16-be"])
def test_utf16_text_is_decoded_and_scanned(tmp_path, codec):
    body = "contact jane" + "@" + "corp-mail.io\nhost " + ".".join(["192", "168", "4", "4"]) + "\n"
    _tree(tmp_path, {"notes.txt": body.encode(codec)})
    assert _rules(leakscan.scan_tree(tmp_path)) == {
        ("notes.txt", 1, "email-address"),
        ("notes.txt", 2, "lan-address"),
    }


def test_printable_runs_inside_a_binary_are_scanned(tmp_path):
    ip = ".".join(["100", "64", "9", "9"]).encode()
    blob = b"\x00\x01\x02header\x00\n\x00\xff" + b"addr=" + ip + b"\x00\x00\x10ab\x00"
    _tree(tmp_path, {"img.bin": blob})
    assert _rules(leakscan.scan_tree(tmp_path)) == {("img.bin", 2, "cgnat-address")}


def test_a_broken_symlink_is_reported_as_unreadable(tmp_path):
    _tree(tmp_path, {"ok.txt": "fine\n"})
    try:
        os.symlink(tmp_path / "missing", tmp_path / "dangling")
    except (OSError, NotImplementedError):
        pytest.skip("symlinks not available here")
    assert _rules(leakscan.scan_tree(tmp_path)) == {("dangling", 0, "unreadable")}


def test_a_file_that_cannot_be_read_is_reported_and_the_scan_goes_on(tmp_path, monkeypatch):
    lan = ".".join(["192", "168", "7", "7"])
    _tree(tmp_path, {"locked.txt": "secret\n", "z.txt": lan + "\n"})
    real_read = Path.read_bytes

    def read_bytes(self):
        if self.name == "locked.txt":
            raise PermissionError(13, "Permission denied")
        return real_read(self)

    monkeypatch.setattr(Path, "read_bytes", read_bytes)
    assert _rules(leakscan.scan_tree(tmp_path)) == {
        ("locked.txt", 0, "unreadable"),
        ("z.txt", 1, "lan-address"),
    }


# --- whole-tree behaviour ---------------------------------------------------

def test_a_clean_tree_passes_with_exit_code_0(tmp_path, capsys):
    _tree(tmp_path, {"README.md": "# Cortex\nRuns on a Pi on the LAN.\n",
                     "api/src/lib.rs": "pub fn ok() -> u8 { 1 }\n",
                     ".github/workflows/ci.yml": "jobs:\n  t:\n    runs-on: ubuntu-24.04\n"})
    assert leakscan.main([str(tmp_path)]) == 0
    assert capsys.readouterr().out == ""


def test_every_violation_is_reported_not_just_the_first(tmp_path, capsys):
    ip = ".".join(["100", "100", "1", "1"])
    lan = ".".join(["192", "168", "1", "1"])
    _tree(tmp_path, {
        "a.md": ip + "\nnothing\n" + lan + "\n",
        "b/c.py": "TOKEN = '" + SECRETS["github-token"] + "'\n",
        "big.bin": b"\0" * 200,
    })
    tree_findings = _rules(leakscan.scan_tree(tmp_path, max_bytes=100))
    assert tree_findings == {
        ("a.md", 1, "cgnat-address"),
        ("a.md", 3, "lan-address"),
        ("b/c.py", 1, "github-token"),
        ("big.bin", 0, "file-too-large"),
    }
    assert leakscan.main([str(tmp_path), "--max-bytes", "100"]) == 1
    out = capsys.readouterr().out.splitlines()
    assert sorted(out) == sorted(["a.md:1: cgnat-address", "a.md:3: lan-address",
                                  "b/c.py:1: github-token", "big.bin:0: file-too-large"])


def test_findings_never_echo_the_matched_text(tmp_path, capsys):
    secret = SECRETS["cloud-access-key"]
    _tree(tmp_path, {"k.txt": secret + "\n"})
    leakscan.main([str(tmp_path)])
    captured = capsys.readouterr()
    assert secret not in captured.out + captured.err


# --- the exact-match fixture allowlist -------------------------------------

def test_the_sequestering_fixtures_are_allowed_by_exact_string(tmp_path):
    body = "".join("        " + line + "\n" for line in sorted(leakscan.FIXTURE_ALLOWLIST))
    _tree(tmp_path, {"api/src/sequester.rs": "for content in [\n" + body + "] {}\n"})
    assert leakscan.scan_tree(tmp_path) == []


@pytest.mark.parametrize("fixture", sorted(leakscan.FIXTURE_ALLOWLIST))
def test_a_near_miss_of_an_allowlisted_fixture_is_still_caught(tmp_path, fixture):
    # Change one character inside the matched span, keeping the secret's shape.
    i = len(fixture) // 2 if "BEGIN" not in fixture else fixture.index("OPENSSH")
    swap = {"O": "R"}.get(fixture[i], "Z" if fixture[i] != "Z" else "Y")
    near = fixture[:i] + swap + fixture[i + 1:]
    assert near != fixture
    others = sorted(leakscan.FIXTURE_ALLOWLIST)
    _tree(tmp_path, {"api/src/sequester.rs": "\n".join(others) + "\n" + near + "\n"})
    findings = leakscan.scan_tree(tmp_path)
    assert [(f.path, f.line) for f in findings] == [("api/src/sequester.rs", len(others) + 1)]


def test_an_allowlisted_secret_on_any_other_line_is_still_caught(tmp_path):
    # The bare key header, as in a real key file, and the same fake access key
    # in a different sentence: only the fixtures' exact lines are allowed.
    header = "-----BEGIN OPENSSH " + "PRIVATE KEY-----"
    access = "AK" + "IAIOSFODNN7EXAMPLE"
    _tree(tmp_path, {"id_key": header + "\n", "notes.md": "use " + access + " here\n"})
    assert _rules(leakscan.scan_tree(tmp_path)) == {
        ("id_key", 1, "private-key"),
        ("notes.md", 1, "cloud-access-key"),
    }


# --- the scanner ships, so it must pass itself ------------------------------

def test_the_scanner_package_passes_its_own_scan(tmp_path):
    # The sources as they ship, without local bytecode caches.
    shutil.copytree(PACKAGE_DIR, tmp_path / "leakscan",
                    ignore=shutil.ignore_patterns("__pycache__"))
    assert leakscan.scan_tree(tmp_path) == []


def test_the_real_sequestering_fixtures_pass_so_the_allowlist_cannot_drift():
    source = REPO_ROOT / "api" / "src" / "sequester.rs"
    assert leakscan.scan_text(source.read_text(encoding="utf-8"), "api/src/sequester.rs") == []


def test_the_digest_table_holds_only_digests():
    for rule, digests in leakscan.PRIVATE_DIGESTS.items():
        assert digests, rule
        for d in digests:
            assert len(d) == 64 and set(d) <= set("0123456789abcdef"), rule
