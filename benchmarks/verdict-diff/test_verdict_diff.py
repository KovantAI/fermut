"""Run: python3 benchmarks/verdict-diff/test_verdict_diff.py"""

import tempfile
from pathlib import Path

from verdict_diff import compare, load_allowlist, verdicts


def report(root: str, rows: list[tuple[str, str, str]]) -> dict:
    return {
        "outcomes": [
            {"status": s, "mutant": {"id": f"{root}/{mid}", "operator": op}}
            for mid, op, s in rows
        ]
    }


def main() -> None:
    root = Path(tempfile.mkdtemp())
    base = verdicts(
        report(
            str(root.resolve()),
            [
                ("a.py@1:x:a->b", "x", "killed"),
                ("a.py@2:x:a->b", "x", "killed"),
                ("a.py@3:x:a->b", "x", "survived"),
                ("a.py@4:x:a->b", "x", "error"),
                ("a.py@5:gone:a->b", "gone", "killed"),
            ],
        ),
        root,
    )
    assert "a.py@1:x:a->b" in base, base
    cand = {
        "a.py@1:x:a->b": ("timed_out", "x"),  # detected both: not a flip
        "a.py@2:x:a->b": ("survived", "x"),  # flip
        "a.py@3:x:a->b": ("killed", "x"),  # flip, allowlisted below
        "a.py@4:x:a->b": ("error", "x"),
        "a.py@6:new:a->b": ("killed", "new"),
    }
    allow_file = root / "allow.txt"
    allow_file.write_text("# header\nrepo a.py@3:x:a->b  # fixed false survivor\n\n")
    allow = load_allowlist(allow_file)
    assert allow == {("repo", "a.py@3:x:a->b")}, allow
    r = compare("repo", base, cand, allow)
    assert r["flips"] == [("a.py@2:x:a->b", "killed", "survived")], r["flips"]
    assert r["allowed_flips"] == [("a.py@3:x:a->b", "survived", "killed")], r
    assert r["only_base"] == {"gone": 1} and r["only_cand"] == {"new": 1}, r
    assert r["shared"] == 4
    assert load_allowlist(root / "missing.txt") == set()
    print("ok")


if __name__ == "__main__":
    main()
