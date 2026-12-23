#!/usr/bin/env python3
"""Verdict-diff gate: the last release vs a candidate build, same repos.

Clones each pinned repo from ../configs/repos.toml once per fermut binary,
installs it in its own venv (the candidate's venv is constrained to the
base's resolved versions, so both test against the same dependencies),
records per-test coverage with pytest-cov, and runs `fermut run --no-cache
--no-history`. Mutants are matched by their root-relative id. A mutant
present in both runs whose verdict class differs is a *flip*; a flip not in
the allowlist fails the gate (exit 1).

Verdict classes: killed and timed_out are one class ("detected"), so a slow
runner flipping one into the other is not a diff; every other status is its
own class. Mutants only one side generated (operator changes) are reported,
per operator, but don't fail the gate.

Stdlib only; Python >= 3.11 (tomllib).

    verdict_diff.py --base /path/fermut-0.10.0 --cand target/release/fermut \\
        --repo markupsafe --repo pyjwt --work /tmp/vd
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from collections import Counter
from pathlib import Path

import tomllib

HERE = Path(__file__).resolve().parent
REPOS_TOML = HERE.parent / "configs" / "repos.toml"
DEFAULT_ALLOWLIST = HERE / "allowlist.txt"
DETECTED = {"killed", "timed_out"}


def sh(cmd: str | list[str], cwd: Path, env: dict[str, str] | None = None) -> None:
    shell = isinstance(cmd, str)
    print(f"+ {cmd if shell else ' '.join(cmd)}", flush=True)
    subprocess.run(cmd, cwd=cwd, env=env, shell=shell, check=True)


def venv_env(venv: Path) -> dict[str, str]:
    env = dict(os.environ)
    env.pop("PYTHONPATH", None)
    env["VIRTUAL_ENV"] = str(venv)
    env["PATH"] = f"{venv / 'bin'}{os.pathsep}{env['PATH']}"
    return env


def prepare(
    repo: dict, name: str, dest: Path, constraints: Path | None
) -> dict[str, str]:
    """Clone, install and record coverage; returns the venv's environment."""
    if dest.exists():
        shutil.rmtree(dest)
    dest.parent.mkdir(parents=True, exist_ok=True)
    sh(
        [
            "git",
            "clone",
            "--quiet",
            "--depth",
            "1",
            "--branch",
            repo["ref"],
            repo["url"],
            str(dest),
        ],
        cwd=dest.parent,
    )
    venv = dest / ".venv"
    sh([sys.executable, "-m", "venv", str(venv)], cwd=dest)
    env = venv_env(venv)
    if constraints is not None:
        env["PIP_CONSTRAINT"] = str(constraints)
    sh("pip install --quiet -U pip", cwd=dest, env=env)
    sh(f"{repo['install_cmd']} && pip install pytest-cov", cwd=dest, env=env)
    cov = dest / ".coverage"
    # An empty config: a repo's own [coverage] section can break under the
    # unpinned coverage.py (pyjwt 2.13.0's `[paths]` wildcards).
    rc = dest.parent / f"{dest.name}.coveragerc"
    rc.write_text("")
    # ctrace: Python 3.14's default sys.monitoring core drops per-test contexts.
    env_cov = dict(env, COVERAGE_FILE=str(cov), COVERAGE_CORE="ctrace")
    extra = " ".join(repo.get("pytest_extra_args", []))
    sh(
        f"{repo['test_cmd']} {extra} -q --cov={repo['src_path']} --cov-context=test --cov-report= --cov-config={rc}",
        cwd=dest,
        env=env_cov,
    )
    if not cov.exists():
        raise SystemExit(f"{name}: coverage run wrote no {cov}")
    env.pop("PIP_CONSTRAINT", None)
    return env


def freeze(env: dict[str, str], cwd: Path, out: Path) -> Path:
    """The base venv's versions, editable installs (the clone itself) left out."""
    got = subprocess.run(
        ["pip", "freeze", "--exclude-editable"],
        cwd=cwd,
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    out.write_text(got.stdout)
    return out


def run_fermut(
    binary: Path, repo: dict, dest: Path, env: dict[str, str], report: Path
) -> dict:
    """`fermut run` with only flags every release since 0.9 accepts."""
    argv = [
        str(binary),
        "run",
        repo["src_path"],
        "--tests",
        repo["test_path"],
        "--coverage",
        str(dest / ".coverage"),
        "--no-cache",
        "--no-history",
        "--json",
        str(report),
    ]
    argv += [f"--pytest-arg={a}" for a in repo.get("pytest_extra_args", [])]
    report.unlink(missing_ok=True)
    print(f"+ {' '.join(argv)}", flush=True)
    # Exit status is the score gate, not a failure of the run: read the report.
    subprocess.run(argv, cwd=dest, env=env, check=False)
    if not report.exists():
        raise SystemExit(f"{binary} wrote no report for {dest.name}")
    data = json.loads(report.read_text())
    if not data["summary"].get("total"):
        raise SystemExit(f"{binary} scored no mutants in {dest.name}")
    return data


def verdicts(report: dict, root: Path) -> dict[str, tuple[str, str]]:
    """root-relative mutant id -> (status, operator)."""
    out = {}
    prefix = f"{root.resolve()}/"
    for o in report["outcomes"]:
        m = o["mutant"]
        out[m["id"].removeprefix(prefix)] = (o["status"], m["operator"])
    return out


def klass(status: str) -> str:
    return "detected" if status in DETECTED else status


def load_allowlist(path: Path) -> set[tuple[str, str]]:
    """`<repo> <mutant id>` per line; `#` starts a comment (give the reason)."""
    if not path.exists():
        return set()
    out = set()
    for raw in path.read_text().splitlines():
        line = raw.split(" #", 1)[0].strip()
        if line and not line.startswith("#"):
            repo, _, mid = line.partition(" ")
            out.add((repo, mid.strip()))
    return out


def compare(name: str, base: dict, cand: dict, allow: set[tuple[str, str]]) -> dict:
    shared = base.keys() & cand.keys()
    flips = sorted(
        (mid, base[mid][0], cand[mid][0])
        for mid in shared
        if klass(base[mid][0]) != klass(cand[mid][0])
    )
    return {
        "repo": name,
        "base_total": len(base),
        "cand_total": len(cand),
        "shared": len(shared),
        "flips": [f for f in flips if (name, f[0]) not in allow],
        "allowed_flips": [f for f in flips if (name, f[0]) in allow],
        "only_base": dict(Counter(base[m][1] for m in base.keys() - cand.keys())),
        "only_cand": dict(Counter(cand[m][1] for m in cand.keys() - base.keys())),
    }


def markdown(results: list[dict], base: str, cand: str) -> str:
    lines = [f"### Verdict diff: `{base}` vs `{cand}`", ""]
    lines += [
        "| repo | mutants (base / cand) | shared | flips | allowlisted | only base | only cand |",
        "|---|---|---|---|---|---|---|",
    ]
    for r in results:
        lines.append(
            f"| {r['repo']} | {r['base_total']} / {r['cand_total']} | {r['shared']} | "
            f"**{len(r['flips'])}** | {len(r['allowed_flips'])} | "
            f"{sum(r['only_base'].values())} | {sum(r['only_cand'].values())} |"
        )
    for r in results:
        if r["flips"]:
            lines += ["", f"**{r['repo']}: verdicts that changed** (base → cand)", ""]
            lines += [f"- `{mid}`: {b} → {c}" for mid, b, c in r["flips"]]
        for side in ("only_base", "only_cand"):
            if r[side]:
                ops = ", ".join(f"{op} {n}" for op, n in sorted(r[side].items()))
                lines += [
                    "",
                    f"{r['repo']} {side.replace('_', ' ')} (by operator): {ops}",
                ]
    return "\n".join(lines) + "\n"


def version(binary: Path) -> str:
    out = subprocess.run(
        [str(binary), "--version"], check=True, capture_output=True, text=True
    )
    return out.stdout.splitlines()[0].strip()


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument(
        "--base", type=Path, required=True, help="fermut binary of the last release"
    )
    ap.add_argument("--cand", type=Path, required=True, help="fermut binary under test")
    ap.add_argument(
        "--repo", action="append", required=True, help="repos.toml entry; repeatable"
    )
    ap.add_argument(
        "--work", type=Path, required=True, help="scratch dir for clones and reports"
    )
    ap.add_argument("--allowlist", type=Path, default=DEFAULT_ALLOWLIST)
    ap.add_argument("--out", type=Path, help="write the diff as JSON here")
    args = ap.parse_args()

    repos = tomllib.loads(REPOS_TOML.read_text())
    allow = load_allowlist(args.allowlist)
    base_v, cand_v = version(args.base), version(args.cand)
    results = []
    for name in args.repo:
        repo = repos[name]
        work = args.work.resolve() / name
        b_dir, c_dir = work / "base", work / "cand"
        b_env = prepare(repo, name, b_dir, None)
        pins = freeze(b_env, b_dir, work / "constraints.txt")
        c_env = prepare(repo, name, c_dir, pins)
        b = verdicts(
            run_fermut(args.base.resolve(), repo, b_dir, b_env, work / "base.json"),
            b_dir,
        )
        c = verdicts(
            run_fermut(args.cand.resolve(), repo, c_dir, c_env, work / "cand.json"),
            c_dir,
        )
        results.append(compare(name, b, c, allow))

    md = markdown(results, base_v, cand_v)
    print(md)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a") as f:
            f.write(md)
    if args.out:
        args.out.write_text(
            json.dumps({"base": base_v, "cand": cand_v, "repos": results}, indent=1)
        )
    return 1 if any(r["flips"] for r in results) else 0


if __name__ == "__main__":
    sys.exit(main())
