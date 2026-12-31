"""The per-run reporter fermut injects with ``-p _fermut_reporter``.

Runs pytest in a subprocess (the reporter reads ``FERMUT_RESULT`` at import
time, so an in-process run would reuse the first test's path).
"""

import json
import os

import pytest

PLUGIN_DIR = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "pytest_fermut"
)


@pytest.fixture
def report(pytester, monkeypatch, tmp_path):
    """Run pytest with the reporter on; return (exit code, parsed events)."""
    result_path = tmp_path / "result.jsonl"
    monkeypatch.setenv("FERMUT_RESULT", str(result_path))
    monkeypatch.setenv("PYTHONPATH", os.pathsep.join([PLUGIN_DIR, str(pytester.path)]))
    # An outer `--cov` run (fermut coverage) exports COVERAGE_FILE; the inner
    # pytest-cov would erase the outer's live data file and corrupt it.
    monkeypatch.delenv("COVERAGE_FILE", raising=False)
    # Likewise its children's config, which would point at the outer data file.
    monkeypatch.delenv("COVERAGE_PROCESS_CONFIG", raising=False)
    monkeypatch.delenv("FERMUT_SUBPROCESS_COVERAGE", raising=False)

    def run(*args):
        if result_path.exists():
            result_path.unlink()
        res = pytester.runpytest_subprocess(
            "-p", "_fermut_reporter", "-p", "no:cacheprovider", *args
        )
        events = []
        if result_path.exists():
            events = [json.loads(line) for line in result_path.read_text().splitlines()]
        return res.ret, events

    return run


def kinds(events):
    return [e["ev"] for e in events]


def test_passing_run_records_session_and_durations(pytester, report):
    pytester.makepyfile(test_a="def test_ok():\n    pass\n")
    ret, events = report()
    assert ret == 0
    assert events[0]["ev"] == "start" and events[0]["v"] == 1
    assert kinds(events) == ["start", "begin", "dur", "finish"]
    assert events[0]["pytest"] == pytest.__version__
    assert events[1]["nodeid"] == events[2]["nodeid"] == "test_a.py::test_ok"
    assert isinstance(events[2]["dur"], float)
    assert events[-1]["exit"] == 0
    assert all("pid" in e for e in events)
    # Unix start time: a timed-out run tells a hang from a slow run.
    assert isinstance(events[1]["t"], float)


def test_failures_name_the_test_and_phase(pytester, report):
    pytester.makepyfile(
        test_a="""
import pytest

@pytest.fixture
def broken():
    raise RuntimeError("setup")

def test_fails():
    assert False

def test_setup_error(broken):
    pass
"""
    )
    ret, events = report()
    assert ret == 1
    failed = [(e["nodeid"], e["when"]) for e in events if e["ev"] == "test"]
    assert failed == [
        ("test_a.py::test_fails", "call"),
        ("test_a.py::test_setup_error", "setup"),
    ]
    assert all(isinstance(e["dur"], float) for e in events if e["ev"] == "test")
    # Each failure carries the tail of its text: what raised.
    out = {e["nodeid"]: e["out"] for e in events if e["ev"] == "test"}
    assert "assert False" in out["test_a.py::test_fails"]
    assert "RuntimeError: setup" in out["test_a.py::test_setup_error"]


def test_import_error_under_node_ids_is_a_collect_event(pytester, report):
    pytester.makepyfile(
        test_a="import nonexistent_module_xyz\n\ndef test_x():\n    pass\n"
    )
    ret, events = report("-x", "test_a.py::test_x")
    assert ret == 4
    assert any(e["ev"] == "collect" and e["nodeid"] == "test_a.py" for e in events)


def test_stale_node_id_has_no_collect_failure(pytester, report):
    pytester.makepyfile(test_a="def test_x():\n    pass\n")
    ret, events = report("test_a.py::test_missing")
    assert ret == 4
    assert [e for e in events if e["ev"] == "collect" and e["nodeid"]] == []


def test_conftest_import_failure_is_reported_before_any_session(pytester, report):
    pytester.makeconftest("import nonexistent_module_xyz\n")
    pytester.makepyfile(test_a="def test_x():\n    pass\n")
    ret, events = report()
    assert ret == 4
    assert kinds(events) == ["conftest_error"]
    assert events[0]["exc"] == "ModuleNotFoundError"
    assert events[0]["path"].endswith("conftest.py")


# pytest 9.2 applies warning filters before importing `-p` plugins, so a
# filter that fails ends the run before the reporter loads (fermut's probe
# reads pytest's output instead). If a later pytest loads plugins first again,
# the "no events" assertion fails and the events can be relied on again.
PYTEST_MAJOR = int(pytest.__version__.split(".")[0])
FILTERS_BEFORE_PLUGINS = tuple(int(p) for p in pytest.__version__.split(".")[:2]) >= (
    9,
    2,
)
# pytest 6 lets a broken filter's exception escape: a traceback and exit 1.
CONFIG_ERROR_EXIT = 4 if PYTEST_MAJOR >= 7 else 1


def test_config_error_from_project_code_is_flagged(pytester, report):
    # A filterwarnings entry naming a warning class in the project imports it
    # while pytest configures; if that module raises, the run dies there.
    pytester.makepyfile(
        proj="raise ValueError('broken at import')\nclass W(Warning):\n    pass\n"
    )
    pytester.makeini("[pytest]\nfilterwarnings = ignore::proj.W\n")
    pytester.makepyfile(test_a="def test_x():\n    pass\n")
    ret, events = report()
    assert ret == CONFIG_ERROR_EXIT
    if FILTERS_BEFORE_PLUGINS:
        assert events == []
        return
    assert kinds(events) == ["config_error"]
    assert events[0]["project"] is True


def test_config_error_outside_project_is_not_flagged(pytester, report):
    pytester.makepyfile(test_a="def test_x():\n    pass\n")
    ret, events = report("-W", "ignore::NoSuchWarningClass")
    assert ret == CONFIG_ERROR_EXIT
    if FILTERS_BEFORE_PLUGINS:
        assert events == []
        return
    assert kinds(events) == ["config_error"]
    assert events[0]["project"] is False


def test_systemexit_while_importing_project_code_is_a_project_internal_error(
    pytester, report
):
    # Collection only catches Exception: a module-level sys.exit in the code
    # a test module imports reaches pytest's internal-error path (exit 3).
    pytester.makepyfile(proj="import sys\nsys.exit(2)\n")
    pytester.makepyfile(test_a="import proj\n\ndef test_x():\n    pass\n")
    ret, events = report()
    if PYTEST_MAJOR < 8:
        # pytest 7 reports it as an interrupted session (exit 2): a kill.
        assert ret == 2
        return
    assert ret == 3
    errors = [e for e in events if e["ev"] == "internal_error"]
    assert [(e["exc"], e["project"]) for e in errors] == [("SystemExit", True)]


def test_internal_error_outside_project_is_not_flagged(
    pytester, report, monkeypatch, tmp_path_factory
):
    outside = tmp_path_factory.mktemp("outside")
    (outside / "badplug.py").write_text(
        "def pytest_collection_modifyitems(items):\n    raise RuntimeError('bug')\n"
    )
    monkeypatch.setenv(
        "PYTHONPATH", os.pathsep.join([PLUGIN_DIR, str(pytester.path), str(outside)])
    )
    pytester.makepyfile(test_a="def test_x():\n    pass\n")
    ret, events = report("-p", "badplug")
    assert ret == 3
    errors = [e for e in events if e["ev"] == "internal_error"]
    assert [(e["exc"], e["project"]) for e in errors] == [("RuntimeError", False)]


def test_inert_without_result_env(pytester, monkeypatch, tmp_path):
    monkeypatch.delenv("FERMUT_RESULT", raising=False)
    monkeypatch.setenv("PYTHONPATH", PLUGIN_DIR)
    pytester.makepyfile(test_a="def test_ok():\n    pass\n")
    res = pytester.runpytest_subprocess(
        "-p", "_fermut_reporter", "-p", "no:cacheprovider"
    )
    assert res.ret == 0
    assert list(pytester.path.glob("*.jsonl")) == []


def test_collect_context_attributes_import_time_lines_then_restores(
    pytester, report, monkeypatch
):
    pytest.importorskip("pytest_cov")
    coverage = pytest.importorskip("coverage")
    monkeypatch.setenv("FERMUT_COLLECT_CONTEXT", "1")
    pytester.makepyfile(proj="X = 1\n\n\ndef f():\n    return 2\n")
    # Runs after collection, before any test: back in the "" context.
    pytester.makeconftest(
        "def pytest_collection_finish(session):\n    import proj\n    proj.f()\n"
    )
    pytester.makepyfile(
        test_a="import proj\n\n\ndef test_x():\n    assert proj.X == 1\n"
    )
    ret, _ = report("--cov=.", "--cov-context=test", "--cov-report=")
    assert ret == 0
    data = coverage.CoverageData(str(pytester.path / ".coverage"))
    data.read()
    by_line = data.contexts_by_lineno(str(pytester.path / "proj.py"))
    assert by_line[1] == ["test_a.py|collect"]
    assert by_line[5] == [""]


CHILD_TESTS = """\
import os
import subprocess
import sys


def _run(*argv):
    env = {**os.environ, "PYTHONPATH": os.getcwd()}
    subprocess.run([sys.executable, *argv], check=True, env=env)


def test_plain():
    _run("-c", "import proj; proj.plain()")


def test_coverage_run():
    _run("-m", "coverage", "run", "--parallel-mode", "--context=x", "child.py")
"""


@pytest.mark.parametrize("opt_in", [True, False])
def test_collect_context_credits_child_processes_to_their_test(
    pytester, report, monkeypatch, opt_in
):
    pytest.importorskip("pytest_cov")
    coverage = pytest.importorskip("coverage")
    if not hasattr(coverage.Coverage, "current"):
        pytest.skip("coverage too old to switch contexts")
    monkeypatch.setenv("FERMUT_COLLECT_CONTEXT", "1")
    if opt_in:
        monkeypatch.setenv("FERMUT_SUBPROCESS_COVERAGE", "1")
    pytester.makepyfile(
        proj="def plain():\n    return 1\n\n\ndef explicit():\n    return 2\n",
        child="import proj\n\nproj.explicit()\n",
    )
    pytester.makepyfile(test_a=CHILD_TESTS)
    ret, _ = report("--cov=.", "--cov-context=test", "--cov-report=")
    assert ret == 0
    data = coverage.CoverageData(str(pytester.path / ".coverage"))
    data.read()
    by_line = data.contexts_by_lineno(str(pytester.path / "proj.py"))
    if not opt_in:  # off by default: children keep their own context
        assert "test_a.py::test_coverage_run|run" not in by_line.get(6, [])
        return
    # A child started by the test itself with `coverage run` is credited even
    # though its own `--context` says otherwise.
    assert by_line[6] == ["test_a.py::test_coverage_run|run"]
    # A plain child is measured only where coverage's `.pth` hook is installed.
    import importlib.metadata

    files = importlib.metadata.files("coverage") or []
    if any(f.name == "a1_coverage.pth" for f in files):
        assert by_line[2] == ["test_a.py::test_plain|run"]


def _long_str_ids_or_skip():
    import _pytest.python

    id_maker = getattr(_pytest.python, "IdMaker", None)  # none before pytest 7.1
    if not hasattr(id_maker, "_apply_long_str_strategy"):
        pytest.skip("pytest < 9.2: parametrize ids don't depend on length")


# One str parameter: the copy's root plus padding to `n` characters.
PADDED_PARAM = """\
import pytest


@pytest.mark.parametrize("path", ["/copy/" + "x" * ({n} - 6)])
def test_p(path):
    pass
"""


def _collected(pytester, monkeypatch, project, n):
    monkeypatch.setenv("PYTHONPATH", PLUGIN_DIR)
    monkeypatch.setenv("FERMUT_MIRROR_ROOT", "/copy")
    if project is None:
        monkeypatch.delenv("FERMUT_PROJECT_ROOT", raising=False)
    else:
        monkeypatch.setenv("FERMUT_PROJECT_ROOT", project)
    pytester.makepyfile(test_a=PADDED_PARAM.format(n=n))
    res = pytester.runpytest_subprocess(
        "-p", "_fermut_reporter", "-p", "no:cacheprovider", "--collect-only", "-q"
    )
    return [line for line in res.outlines if line.startswith("test_a.py::")]


def test_long_param_ids_follow_the_project_when_only_it_crosses_100(
    pytester, monkeypatch
):
    # 90 characters here, 140 in the project: pytest names it there by
    # argument and index, so it must here too.
    _long_str_ids_or_skip()
    project = "/" + "p" * 54
    assert _collected(pytester, monkeypatch, project, 90) == [
        "test_a.py::test_p[path0]"
    ]


def test_long_param_ids_keep_the_value_when_only_the_copy_crosses_100(
    pytester, monkeypatch
):
    # 102 characters here, 99 in the project (`/p` for `/copy`): pytest ids
    # it by value there, so it keeps the value (this copy's path, which
    # fermut maps back to the project's).
    _long_str_ids_or_skip()
    value = "/copy/" + "x" * 96
    assert _collected(pytester, monkeypatch, "/p", 102) == [
        f"test_a.py::test_p[{value}]"
    ]


def test_long_param_ids_untouched_outside_fermuts_copy(pytester, monkeypatch):
    _long_str_ids_or_skip()
    assert _collected(pytester, monkeypatch, None, 110) == ["test_a.py::test_p[path0]"]


@pytest.mark.parametrize("cls", ["", "TestC::"])
def test_an_id_with_colons_selects_that_test_alone(pytester, report, cls):
    # pytest 6 splits the id on `::` too and exits 4 without the reporter.
    pytester.makepyfile(
        test_a="""
        import pytest

        each = pytest.mark.parametrize("u", ["http://fe80::1[x]", "other"])

        @each
        def test_p(u):
            pass

        class TestC:
            @each
            def test_p(self, u):
                pass
        """
    )
    nodeid = f"test_a.py::{cls}test_p[http://fe80::1[x]]"
    ret, events = report(nodeid)
    assert ret == 0
    assert [e["nodeid"] for e in events if e["ev"] == "begin"] == [nodeid]
