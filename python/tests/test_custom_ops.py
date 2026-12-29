"""Tests for `src/mutator/custom.py`, which runs a project's `custom_ops`.

Embedded in the fermut binary and run as `python -c`; loaded by path here.
"""

import ast
import importlib.util
import json
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[2] / "src" / "mutator" / "custom.py"


@pytest.fixture(scope="module")
def custom():
    path = list(sys.path)  # the script edits it on import
    spec = importlib.util.spec_from_file_location("_fermut_custom", SCRIPT)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    sys.path[:] = path
    return mod


@pytest.fixture
def mutate(custom, monkeypatch):
    """Every patched source `op` gives for `source`, and the raw reply."""

    def _mutate(op, source):
        monkeypatch.setattr(sys, "path", list(sys.path))
        monkeypatch.setattr(custom, "load", lambda name, target: op)
        reply = custom.run(
            {
                "cwd": ".",
                "ops": {"op": "m:f"},
                "files": [{"path": "f.py", "source": source}],
            }
        )
        data = source.encode()
        patched = [
            (data[:start] + text.encode() + data[end:]).decode()
            for _, start, end, text in reply["files"][0]
        ]
        return patched, reply

    return _mutate


def names(replacement, name="x"):
    """An operator replacing each read of `name`."""

    def op(node):
        if isinstance(node, ast.Name) and node.id == name:
            yield replacement

    return op


@pytest.mark.parametrize(
    ("source", "replacement", "expected"),
    [
        # Precedence survives, atoms and parenthesized text stay as written.
        ("y = x * 2\n", "a + b", "y = (a + b) * 2\n"),
        ("y = x * 2\n", "(a + b)", "y = (a + b) * 2\n"),
        ("y = x * 2\n", "(a) + (b)", "y = ((a) + (b)) * 2\n"),
        ("y = x * 2\n", "f(a)", "y = f(a) * 2\n"),
        ("y = x\n", "()", "y = ()\n"),
        ("f(x)\n", ast.parse("a, b").body[0].value, "f((a, b))\n"),
        # Byte offsets, not characters; every newline style.
        ("é = 'ü'; y = x\n", "1", "é = 'ü'; y = 1\n"),
        ("a = 1\r\ny = x\r\n", "2", "a = 1\r\ny = 2\r\n"),
        ("a = '''\f\n'''\ny = x\n", "2", "a = '''\f\n'''\ny = 2\n"),
    ],
)
def test_replacement_fits_its_place(mutate, source, replacement, expected):
    assert mutate(names(replacement), source)[0] == [expected]


def test_neighbouring_words_dont_fuse(mutate):
    def op(node):
        if isinstance(node, ast.UnaryOp):
            yield node.operand.id

    source = "def f(x):\n    return~x\n"
    assert mutate(op, source)[0] == ["def f(x):\n    return x\n"]


def test_a_generator_argument_keeps_the_calls_parentheses(mutate):
    def op(node):
        if isinstance(node, ast.GeneratorExp):
            yield "[]"

    assert mutate(op, "f(x for x in y)\n")[0] == ["f([])\n"]


def test_a_child_and_a_multiline_statement_can_be_replaced(mutate):
    def op(node):
        if isinstance(node, ast.Call):
            for kw in node.keywords:
                yield kw.value, "None"
        if isinstance(node, ast.Return):
            yield ast.parse("if a:\n    return 1\nelse:\n    return 2").body[0]

    source = "def f():\n    g(t=5)\n    return 0\n"
    assert mutate(op, source)[0] == [
        "def f():\n    g(t=None)\n    return 0\n",
        "def f():\n    g(t=5)\n    if a:\n        return 1\n    else:\n        return 2\n",
    ]


def test_fstring_text_is_left_alone(mutate):
    def op(node):
        if isinstance(node, ast.Constant):
            yield "'z'"

    source = "a = f'text{x:>3}'\nb = 'y'\n"
    assert mutate(op, source)[0] == ["a = f'text{x:>3}'\nb = 'z'\n"]
    interior = mutate(names("w"), "a = f'text{x}'\n")[0]
    supported = sys.version_info >= (3, 12)
    assert interior == (["a = f'text{w}'\n"] if supported else [])


def test_broken_and_warning_mutants_are_dropped_with_a_reason(mutate):
    patched, reply = mutate(names("1 +"), "y = x\n")
    assert patched == []
    assert "f.py:1: `1 +` doesn't compile" in reply["rejected"]["op"]

    patched, reply = mutate(names("''"), "y = x is z\n")
    assert patched == []
    assert "compiles with a warning" in reply["rejected"]["op"]

    patched, reply = mutate(names("x"), "y = x\n")
    assert patched == []
    assert reply["yielded"] == {"op": 1}
    assert "same as the original" in reply["rejected"]["op"]


def test_a_file_that_already_warns_still_gets_mutants(mutate):
    source = "a = z is ''\ny = x\n"
    assert mutate(names("1"), source)[0] == ["a = z is ''\ny = 1\n"]


def test_duplicates_collapse_and_unparsable_files_are_named(mutate):
    def twice(node):
        if isinstance(node, ast.Name) and node.id == "x":
            yield "1"
            yield " 1 "

    assert mutate(twice, "f(x)\n")[0] == ["f(1)\n"]
    patched, reply = mutate(twice, "def\n")
    assert patched == []
    assert reply["unparsed"][0].startswith("f.py: ")


def test_operators_that_yield_nothing_or_return_none_are_fine(mutate):
    patched, reply = mutate(lambda node: None, "y = x\n")
    assert patched == []
    assert reply["yielded"] == {"op": 0}


@pytest.mark.parametrize(
    ("result", "says"),
    [
        ("1", "`yield` it instead"),
        ([3], "yielded 3; expected source text"),
        ([(ast.Name("q"), "1")], "isn't a node of this file"),
    ],
)
def test_misused_operators_are_errors(custom, mutate, result, says):
    op = lambda node: result if isinstance(node, ast.Name) else None
    with pytest.raises(custom.OperatorError, match=says) as e:
        mutate(op, "\ny = x\n")
    assert "`op` at f.py:2 (ast.Name)" in str(e.value)


def test_positionless_nodes_and_exceptions_are_errors(custom, mutate):
    def add(node):
        if isinstance(node, ast.Add):
            yield "-"

    with pytest.raises(custom.OperatorError, match=r"ast\.Add has no position"):
        mutate(add, "a + b\n")
    with pytest.raises(custom.OperatorError, match="AttributeError"):
        mutate(lambda node: node.nope, "a\n")


def run_script(cwd, ops):
    request = {
        "cwd": str(cwd),
        "ops": ops,
        "files": [{"path": "f.py", "source": "y = x\n"}],
    }
    proc = subprocess.run(
        [sys.executable, "-c", SCRIPT.read_text(encoding="utf-8")],
        input=json.dumps(request),
        capture_output=True,
        text=True,
        check=True,
        cwd=cwd,
    )
    return json.loads(proc.stdout), proc.stderr


def test_runs_as_a_script_with_the_project_on_the_path(tmp_path):
    (tmp_path / "json.py").write_text("raise RuntimeError('shadowed the stdlib')\n")
    (tmp_path / "ops.py").write_text(
        "import ast\n\nprint('loaded')\n\n\n"
        "class Ops:\n"
        "    @staticmethod\n"
        "    def one(node):\n"
        "        print('called')\n"
        "        if isinstance(node, ast.Name) and node.id == 'x':\n"
        "            yield '1'\n"
    )
    reply, stderr = run_script(tmp_path, {"one": "ops:Ops.one"})
    assert reply["files"] == [[["one", 4, 5, "1"]]]
    assert "loaded" in stderr
    assert "called" in stderr


@pytest.mark.parametrize(
    ("target", "says"),
    [
        ("missing_mod:f", "No module named 'missing_mod'"),
        ("ops:nope", "has no attribute 'nope'"),
        ("ops:value", "isn't a function"),
    ],
)
def test_an_operator_that_cant_be_loaded_is_an_error(tmp_path, target, says):
    (tmp_path / "ops.py").write_text("value = 3\n")
    reply, _ = run_script(tmp_path, {"one": target})
    assert "custom operator `one`" in reply["error"]
    assert says in reply["error"]
