"""Runs a project's own mutation operators (`custom_ops`) for fermut.

Reads `{"cwd", "ops": {name: "module:function"}, "files": [{"path", "source"}]}`
from stdin and writes one JSON object to stdout:

- `files`: per input file, `[name, start, end, replacement]` with byte offsets;
- `yielded`: how many replacements each operator proposed;
- `rejected`: per operator, why the first dropped replacement was dropped;
- `unparsed`: files this interpreter can't parse;
- `error`: set instead of the rest when an operator is broken.
"""

import sys

# `python -c` puts the working directory first on the path, where a project's
# own `ast.py` or `json.py` would shadow the stdlib. It is added back below.
sys.path[:] = [p for p in sys.path if p]

import ast
import collections
import importlib
import json
import os
import re
import traceback
import warnings

# Text pieces and `{...}` wrappers of these have positions, but no place where
# source text could go.
_FSTRINGS = tuple(
    getattr(ast, name) for name in ("JoinedStr", "TemplateStr") if hasattr(ast, name)
)
# Expressions that keep their meaning next to any operator. (A generator
# expression only parses on its own with its parentheses.)
_ATOMS = (
    ast.Attribute,
    ast.Call,
    ast.Constant,
    ast.Dict,
    ast.DictComp,
    ast.GeneratorExp,
    ast.JoinedStr,
    ast.List,
    ast.ListComp,
    ast.Name,
    ast.Set,
    ast.SetComp,
    ast.Subscript,
)


class OperatorError(Exception):
    """An operator that can't be used; the message is for its author."""


def load(name, target):
    module, _, attr = target.partition(":")
    try:
        fn = importlib.import_module(module)
        for part in attr.split("."):
            fn = getattr(fn, part)
    except Exception:  # noqa: BLE001 - the project's code
        raise OperatorError(
            f"custom operator `{name}`: can't load `{target}`\n{traceback.format_exc()}"
        ) from None
    if not callable(fn):
        raise OperatorError(f"custom operator `{name}`: `{target}` isn't a function")
    return fn


def parse(source, mode="exec"):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        return ast.parse(source, mode=mode)


def parses_alone(text):
    try:
        return parse(text, "eval").body
    except (SyntaxError, ValueError, RecursionError, MemoryError):
        return None


def compile_warnings(source, path):
    """The warnings compiling `source` gives; raises when it doesn't compile."""
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        compile(source, path, "exec", dont_inherit=True)
    return collections.Counter((w.category, str(w.message)) for w in caught)


def parenthesized(text):
    """`text` in parentheses, if it's an expression that may need them."""
    body = parses_alone(text)
    if body is None or isinstance(body, _ATOMS):
        return text
    if text.startswith("(") and text.endswith(")"):
        inner = text[1:-1]
        if not inner.strip() or parses_alone(inner) is not None:
            return text
    return f"({text})"


def is_word(char):
    return char.isalnum() or char == "_"


class File:
    def __init__(self, path, source):
        self.path = path
        self.source = source
        self.data = source.encode()
        self.tree = parse(source)
        self.warnings = compile_warnings(source, path)
        # As the tokenizer splits lines; `splitlines` also splits at `\f`.
        self.lines = [0] + [m.end() for m in re.finditer(rb"\r\n|\r|\n", self.data)]
        self.nodes = list(ast.walk(self.tree))
        self.known = {id(n) for n in self.nodes}
        self.unreachable = set()
        for node in self.nodes:
            if not isinstance(node, _FSTRINGS):
                continue
            if sys.version_info < (3, 12):
                # No usable positions, and quotes can't be reused inside.
                self.unreachable.update(id(d) for d in ast.walk(node) if d is not node)
                continue
            for value in node.values:
                self.unreachable.add(id(value))
                self.unreachable.add(id(getattr(value, "format_spec", None)))

    def span(self, node):
        start = self.lines[node.lineno - 1] + node.col_offset
        end = self.lines[node.end_lineno - 1] + node.end_col_offset
        return start, end

    def text(self, node, replacement):
        """`replacement` as source text that fits where `node` is."""
        start, end = self.span(node)
        if isinstance(replacement, ast.AST):
            replacement = ast.unparse(replacement)
            if isinstance(node, ast.stmt):
                indent = self.data[start - node.col_offset : start].decode()
                if indent.isspace():
                    replacement = replacement.replace("\n", "\n" + indent)
        text = replacement.strip()
        if isinstance(node, ast.GeneratorExp):
            # `f(x for x in y)`: the call's own parentheses are in its span.
            text = f"({text})"
        elif isinstance(node, ast.expr):
            text = parenthesized(text)
        # Don't fuse with a neighbouring word: `return~x` -> `return x`.
        before = self.data[:start].decode()[-1:]
        after = self.data[end:].decode()[:1]
        pad_left = is_word(before or " ") and is_word((text or after or " ")[0])
        pad_right = is_word(after or " ") and is_word((text or " ")[-1])
        return f"{' ' * pad_left}{text}{' ' * pad_right}"

    def problem(self, start, end, text):
        """Why this mutant would fail whatever the tests check, if it would."""
        patched = (self.data[:start] + text.encode() + self.data[end:]).decode()
        if patched == self.source:
            return "same as the original"
        try:
            added = compile_warnings(patched, self.path) - self.warnings
        except Exception as e:  # noqa: BLE001 - any failure rules it out
            return f"doesn't compile: {e}"
        # An error under `filterwarnings = error`.
        for _, message in added:
            return f"compiles with a warning: {message}"
        return None


def proposals(file, name, fn):
    """Every `(node, replacement)` the operator yields for `file`."""

    def fail(what):
        line = getattr(node, "lineno", None)
        where = f"{file.path}:{line}" if line else file.path
        return OperatorError(
            f"custom operator `{name}` at {where} (ast.{type(node).__name__}): {what}"
        )

    for node in file.nodes:
        if id(node) in file.unreachable:
            continue
        try:
            result = fn(node)
            if result is None:
                continue
            if isinstance(result, (str, ast.AST)):
                raise fail("returned a replacement; `yield` it instead")
            for item in result:
                pair = (
                    isinstance(item, tuple)
                    and len(item) == 2
                    and isinstance(item[0], ast.AST)
                )
                target, replacement = item if pair else (node, item)
                if not isinstance(replacement, (str, ast.AST)):
                    raise fail(
                        f"yielded {item!r}; expected source text or an ast node, "
                        "or a (node, replacement) pair"
                    )
                if id(target) not in file.known:
                    raise fail(
                        f"yielded a replacement for an ast.{type(target).__name__} "
                        "that isn't a node of this file"
                    )
                if id(target) in file.unreachable:
                    continue
                if getattr(target, "end_col_offset", None) is None:
                    raise fail(
                        f"ast.{type(target).__name__} has no position in the source; "
                        "replace a node around it"
                    )
                yield target, file.text(target, replacement)
        except OperatorError:
            raise
        except Exception:  # noqa: BLE001 - the project's code
            raise fail(f"raised\n{traceback.format_exc()}") from None


def run(request):
    sys.path.insert(0, request["cwd"])
    ops = [(name, load(name, target)) for name, target in request["ops"].items()]
    yielded = {name: 0 for name, _ in ops}
    rejected = {}
    unparsed = []
    files = []
    for entry in request["files"]:
        found = set()
        files.append(found)
        try:
            file = File(entry["path"], entry["source"])
        except (SyntaxError, ValueError, RecursionError, MemoryError) as e:
            unparsed.append(f"{entry['path']}: {e}")
            continue
        for name, fn in ops:
            tried = set()
            for node, text in proposals(file, name, fn):
                yielded[name] += 1
                candidate = (*file.span(node), text)
                if candidate in tried:
                    continue
                tried.add(candidate)
                problem = file.problem(*candidate)
                if problem is None:
                    found.add((name, *candidate))
                else:
                    rejected.setdefault(
                        name, f"{file.path}:{node.lineno}: `{text}` {problem}"
                    )
    return {
        "files": [sorted(found) for found in files],
        "yielded": yielded,
        "rejected": rejected,
        "unparsed": unparsed,
    }


def main():
    # An operator that prints must not end up in the JSON.
    out = os.fdopen(os.dup(1), "w", encoding="utf-8")
    os.dup2(2, 1)
    try:
        reply = run(json.loads(sys.stdin.buffer.read()))
    except OperatorError as e:
        reply = {"error": str(e)}
    with out:
        json.dump(reply, out)


if __name__ == "__main__":
    main()
