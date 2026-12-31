"""fermut schemata helper: build a mutant schema, then serve mutants by fork.

Embedded in the fermut binary (`include_str!`) and run with the project's
interpreter; stdlib only (plus pytest, which the pytest runner already needs).

    python _fermut_schema.py schematize <mirror_root>   < mutants.json
    python _fermut_schema.py serve <mirror_root> <schema.json> [pytest args...]
    python _fermut_schema.py serve-unittest <mirror_root> <schema.json> <tests> <pattern> [<top> <cwd>]

schematize
    stdin: [{"id", "file", "start", "end", "replacement"}] — file relative to
    <mirror_root>, start/end byte offsets. A higher-order mutant gives
    "edits": [{"start", "end", "replacement"}, ...] instead, and goes in the
    innermost function holding all of them. Edits that share no function
    (a *split* mutant) get one index and, in each of their functions, a
    `case _ if _fm_b._fm_active in {idx, ...}:` shared by every split mutant
    with the same edits there; the gate also tests that set.
    Every mutant inside a function body becomes one case of a switch in its
    *innermost* function:

        def f(self, x):
            "doc"                         # kept first: __doc__ unchanged
            global g                      # hoisted: must precede any use
            if 17 <= _fm_b._fm_active <= 19:   # this def's contiguous idx range
                match _fm_b._fm_active:
                    case 17: <body with mutant 17 spliced in>
                    ...
            else:
                <original body>

    Switching *inside* the function keeps the function object, its __class__
    cell (zero-arg super), closures, decorators and generator/async-ness
    unchanged. Innermost, so a closure built at import time (decorator
    factories) still switches when called. The active index lives on the
    builtins module, which every module can import whatever the layout.

    Mutants outside a function body (module, class body, signature), touching
    the docstring, or raising a compile-time warning are reported as
    fallbacks for the caller to run the normal way. Rewritten files replace
    the mirror file (new inode — the mirror may hardlink the user's tree).
    fermut then precompiles the mirror, so every Python subprocess a test
    spawns skips recompiling the (much larger) schema source.

    stdout: {"mutants": {id: {"idx": n} | {"fallback": why}},
             "functions": {realpath: [[co_firstlineno, lo, hi], ...]}}

serve, serve-unittest
    The template: one pytest session (or `unittest discover -s <tests> -p
    <pattern>`) that imports and collects the suite once, then forks one
    child per request. Protocol on the original
    stdin/stdout (fds 0/1 are redirected to /dev/null for pytest's output),
    one JSON object per line:

        -> {"ready": true, "unsafe": [[lo, hi], ...], "data": bytes | null}
                                                        once, after collection
        <- {"id": r, "idx": n, "ids": [nodeid, ...] | null, "all": false,
            "timeout": secs | null, "ceiling": secs (optional),
            "db_suffix": s (optional)}
        -> {"id": r, "pid": p}
        -> {"id": r, "status": <raw waitpid status>, "timed_out": bool,
            "failed": [nodeid, ...], "why": {nodeid: first line of its error},
            "out": tail of the first failure's text (optional),
            "test_secs": s, "unfinished": nodeid | null,
            "unfinished_since": Unix time it began | null,
            "extended": total budget a slow run was extended to | null,
            "ran": [nodeid, ...],
            "error": traceback (only when the child itself broke: exit 3)}

    Requests are served side by side: each forks at once, and its answers
    carry its `id`.

    `db_suffix`: the sending worker's test-DB name suffix, set as
    `DB_SUFFIX_ENV` in the child (pytest-django reads it when it creates the
    test DB, after the fork), so side-by-side children don't share one.

    `unfinished` is the test a child was in when it was killed (a timeout).
    `ceiling`: a child still starting tests at `timeout` gets more time, once,
    up to `ceiling` in all (see `Run.extend`); `extended` says how much.
    Exit codes are pytest's under both runners: 0 passed, 1 failed, 4 an id
    that wasn't collected, 5 nothing ran; a unittest child interrupted by
    KeyboardInterrupt dies of SIGINT, as a cold `python -m unittest` does.

    `unsafe`: index ranges of switched functions that already ran in the
    template (SUT import, conftest, collection). Whatever they built from the
    original branch outlives the fork, so the caller must run those mutants the
    normal way. `ids: null` runs every collected item; `all: true` drops -x.
    The template enforces `timeout` itself by killing the child's process
    group (the child leads its own): only it knows the child is not yet
    reaped, so only it can kill the group without hitting a recycled pid. A
    child reports its exit code in its last event, `end`; the template then
    sweeps its group before reaping it, so a helper process a test left
    behind can't hold the event pipe open. EOF on stdin kills every child and
    ends the template — pytest's own session wrap-up is skipped.
"""

import ast
import builtins
import gc
import getpass
import glob
import json
import os
import selectors
import shutil
import signal
import sys
import tempfile
import threading
import time
import traceback
import warnings
from collections import defaultdict
from itertools import pairwise

ACTIVE = "_fm_active"  # attribute on the builtins module
# Set by fermut (`runner::PRIVATE_HOME_ENV`) when tests run with a private home;
# then each fork gets its own. XDG dirs as in `runner::XDG_DIRS`.
PRIVATE_HOME_ENV = "FERMUT_PRIVATE_HOME"
# Set by fermut when the runner is rstest: run on rstest's vendored pytest,
# which it puts first on `sys.path` and uses even beside an installed one.
RSTEST_ENV = "FERMUT_RSTEST"
# pytest-django's test-DB name suffix; `runner::DB_SUFFIX_ENV`.
DB_SUFFIX_ENV = "TOX_PARALLEL_ENV"
XDG_DIRS = (
    ("XDG_CONFIG_HOME", ".config"),
    ("XDG_CACHE_HOME", ".cache"),
    ("XDG_DATA_HOME", ".local/share"),
    ("XDG_STATE_HOME", ".local/state"),
)


def active_dir(mirror_root):
    """Beside the mirror (out of the project): one file per template child,
    named by its process group, holding its index. Python subprocesses that
    lost FM_ACTIVE (`env={...}`) look themselves up there."""
    return os.path.join(os.path.dirname(os.path.realpath(mirror_root)), "fermut-active")


SCOPES = (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda, ast.ClassDef)

# --- schematize ------------------------------------------------------------------


def line_starts(src):
    return [0] + [i + 1 for i, b in enumerate(src) if b == 0x0A]


def span(node, starts):
    return starts[node.lineno - 1] + node.col_offset, starts[
        node.end_lineno - 1
    ] + node.end_col_offset


def kids(node):
    """Statement-level children. Index paths over these survive a mutation
    inside a function body: nothing above the function changes."""
    return [
        c
        for c in ast.iter_child_nodes(node)
        if isinstance(c, (ast.stmt, ast.excepthandler, ast.match_case))
    ]


def innermost_function(tree, starts, lo):
    """(index path to the innermost def whose *body* holds byte `lo`, None),
    else (None, reason). A nested def's decorators, defaults and annotations
    and a class's bases run in the enclosing body, so they belong to it."""
    path, node, best, why = [], tree, None, "module"
    while True:
        for i, child in enumerate(kids(node)):
            if not hasattr(child, "lineno"):
                continue  # match_case carries no position
            a, b = span(child, starts)
            if a <= lo < b:
                break
        else:
            break
        path.append(i)
        node = child
        if isinstance(node, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)):
            if lo < span(node.body[0], starts)[0]:
                why = "signature"
                break
            if isinstance(node, ast.ClassDef):
                why = "class"
            else:
                best = list(path)
    return (best, None) if best else (None, why)


def resolve(tree, path):
    node = tree
    for i in path:
        node = kids(node)[i]
    return node


def docstring(body):
    first = body[0] if body else None
    if (
        isinstance(first, ast.Expr)
        and isinstance(first.value, ast.Constant)
        and isinstance(first.value.value, str)
    ):
        return first
    return None


def dump(node):
    return node and ast.dump(node)


def scope_decls(body):
    """global/nonlocal statements anywhere in this function's own scope."""
    found, stack = [], list(body)
    while stack:
        n = stack.pop()
        if isinstance(n, (ast.Global, ast.Nonlocal)):
            found.append(n)
        elif not isinstance(n, SCOPES):
            stack.extend(ast.iter_child_nodes(n))
    return found


class StripDecls(ast.NodeTransformer):
    def visit_Global(self, node):
        return ast.Pass()

    visit_Nonlocal = visit_Global

    def generic_visit(self, node):
        if isinstance(node, SCOPES):
            return node  # inner scopes keep their own declarations
        return super().generic_visit(node)


def is_generator(fn):
    """Whether `fn`'s own scope yields: removing its only `yield` turns a
    spliced mutant into a plain function, but its schema stays a generator."""
    stack = list(fn.body)
    while stack:
        n = stack.pop()
        if isinstance(n, (ast.Yield, ast.YieldFrom)):
            return True
        if not isinstance(n, SCOPES):
            stack.extend(ast.iter_child_nodes(n))
    return False


def branch_body(body):
    """Body minus docstring and global/nonlocal (hoisted), never empty."""
    body = body[1:] if docstring(body) else list(body)
    return [StripDecls().visit(s) for s in body] or [ast.Pass()]


def hoisted(decls):
    names = defaultdict(list)
    for d in decls:
        for n in d.names:
            if n not in names[type(d)]:
                names[type(d)].append(n)
    return [cls(names=ns) for cls, ns in names.items()]


def active_expr():
    return ast.Attribute(ast.Name("_fm_b", ast.Load()), ACTIVE, ast.Load())


def compile_problem(src):
    """ "warning" / "error" when compiling `src` warns / fails, else None."""
    try:
        with warnings.catch_warnings():
            warnings.simplefilter("error")
            compile(src, "<mutant>", "exec")
    except Warning:
        return "warning"
    except (SyntaxError, ValueError):
        return "error"
    return None


def edits_of(m):
    """A mutant's edits, ascending: `edits`, or its own start/end/replacement."""
    return sorted(m.get("edits") or [m], key=lambda e: e["start"])


def splice(src, edits, offset=0):
    """`src` (starting at byte `offset` of the file) with `edits` applied,
    last first so earlier offsets stay valid."""
    for e in reversed(edits):
        a, b = e["start"] - offset, e["end"] - offset
        src = src[:a] + e["replacement"].encode() + src[b:]
    return src


def placement(tree, starts, edits):
    """(index path to the innermost def whose body holds every edit, None),
    else (None, reason). One edit: its innermost function."""
    found = [innermost_function(tree, starts, e["start"]) for e in edits]
    for path, why in found:
        if path is None:
            return None, why
    common = found[0][0]
    for path, _ in found[1:]:
        n = 0
        while n < min(len(common), len(path)) and common[n] == path[n]:
            n += 1
        common = common[:n]
    while common and not isinstance(
        resolve(tree, common), (ast.FunctionDef, ast.AsyncFunctionDef)
    ):
        common = common[:-1]
    return (common, None) if common else (None, "split")


def parts(tree, starts, edits):
    """([(path, edits)], None): the defs to switch and the edits in each, one
    unless the edits share no def; else (None, reason). An edit in a def
    nested in another part's def joins that part: its case holds the inner
    def's source."""
    path, why = placement(tree, starts, edits)
    if path is not None:
        return [(tuple(path), edits)], None
    if why != "split":
        return None, why
    groups = defaultdict(list)
    for e in edits:
        groups[tuple(innermost_function(tree, starts, e["start"])[0])].append(e)
    merged = defaultdict(list)
    for p in sorted(groups, key=len):
        outer = next((q for q in merged if p[: len(q)] == q), p)
        merged[outer].extend(groups[p])
    return [(p, sorted(es, key=lambda e: e["start"])) for p, es in merged.items()], None


def variant(src, starts, fn, edits):
    """(the mutated def, None) if it can be a case of `fn`'s switch, else
    (None, why)."""
    try:
        mut_fn, problem = mutated_function(src, starts, fn, edits)
    except (SyntaxError, ValueError, IndexError):
        return None, "unparsable"
    # A compile-time warning (`x is ''`) is an import *error* under
    # `filterwarnings = error`. Cold, that kills one mutant; in a shared
    # schema it would break every mutant in the file.
    # (A warning made an error surfaces as SyntaxError on 3.12+, so
    # both kinds of problem land here.)
    if problem:
        return None, "compile-warning"
    if dump(docstring(mut_fn.body)) != dump(docstring(fn.body)):
        return None, "docstring"
    if (
        type(mut_fn) is not type(fn)
        or mut_fn.name != fn.name
        or is_generator(mut_fn) != is_generator(fn)
    ):
        return None, "structure"
    return mut_fn, None


def in_set(idxs):
    """`_fm_b._fm_active in {...}`: one frozenset constant, an O(1) test."""
    return ast.Compare(
        active_expr(), [ast.In()], [ast.Set([ast.Constant(i) for i in idxs])]
    )


def gate(lo, hi, extra):
    """`lo <= active <= hi` (this def's own contiguous indices), or-ed with
    `active in {...}` for the split mutants it holds."""
    tests = []
    if lo is not None:
        tests.append(
            ast.Compare(
                ast.Constant(lo),
                [ast.LtE(), ast.LtE()],
                [active_expr(), ast.Constant(hi)],
            )
        )
    if extra:
        tests.append(in_set(extra))
    return tests[0] if len(tests) == 1 else ast.BoolOp(ast.Or(), tests)


def gate_ranges(test):
    """The [(lo, hi)] a `gate` covers; [] for any other test."""
    found = []
    for t in test.values if isinstance(test, ast.BoolOp) else [test]:
        if not isinstance(t, ast.Compare):
            return []
        if (
            len(t.comparators) == 2
            and getattr(t.comparators[0], "attr", None) == ACTIVE
        ):
            found.append((t.left.value, t.comparators[1].value))
        elif (
            isinstance(t.ops[0], ast.In)
            and getattr(t.left, "attr", None) == ACTIVE
            and isinstance(t.comparators[0], ast.Set)
        ):
            for i in sorted(c.value for c in t.comparators[0].elts):
                if found and found[-1][1] == i - 1:
                    found[-1] = (found[-1][0], i)
                else:
                    found.append((i, i))
        else:
            return []
    return found


def mutated_function(src, starts, fn, edits):
    """(the mutated def parsed on its own, its compile problem). Parsing one
    function instead of the whole file keeps schematizing linear in mutants,
    not mutants x file size. An `if 1:` header lets an indented def stand
    alone; a def that only compiles inside its file (`nonlocal`) is checked
    against the whole mutated file instead."""
    start, end = starts[fn.lineno - 1], span(fn, starts)[1]
    seg = splice(src[start:end], edits, start)
    text = b"if 1:\n" + seg if fn.col_offset else seg
    tree = ast.parse(text)
    mut_fn = tree.body[0].body[0] if fn.col_offset else tree.body[0]
    problem = compile_problem(text)
    if problem == "error":
        problem = compile_problem(splice(src, edits))
    return mut_fn, problem


def schematize_file(src, mutants, next_idx, active_dir=os.devnull):
    """(new source | None, {id: entry}, [(co_firstlineno, lo, hi)])."""
    tree, starts = ast.parse(src), line_starts(src)
    entries, by_fn, variants = {}, defaultdict(list), {}
    for m in mutants:
        edits = edits_of(m)
        if any(a["end"] > b["start"] for a, b in pairwise(edits)):
            entries[m["id"]] = {"fallback": "overlap"}
            continue
        ps, why = parts(tree, starts, edits)
        built = []
        for path, es in ps or []:
            # A split pair's parts recur across pairs (one first-order edit
            # each): build each once. Cases may share the result; the tree is
            # only unparsed.
            key = (path, tuple((e["start"], e["end"], e["replacement"]) for e in es))
            if key not in variants:
                variants[key] = variant(src, starts, resolve(tree, path), es)
            mut_fn, why = variants[key]
            if why:
                break
            built.append((path, key, mut_fn))
        if why:
            entries[m["id"]] = {"fallback": why}
            continue
        for path, key, mut_fn in built:
            by_fn[path].append((m["id"], key, mut_fn, len(built) > 1))

    # Deepest first: an enclosing def's original branch then carries its
    # already-switched inner defs. Its mutant branches come from the plain
    # spliced source, which is right — only one mutant is ever active.
    # A def numbers its own mutants consecutively. A split mutant keeps the
    # index its first def gave it (after that def's own), and each of its
    # defs runs its part under a guard listing every split mutant that shares
    # the part: one body per distinct part, not one per pair.
    for path, ms in sorted(by_fn.items(), key=lambda kv: -len(kv[0])):
        fn = resolve(tree, path)
        orig_doc = docstring(fn.body)
        cases, own, split, parts_of = [], [], [], {}
        for mid, key, mut_fn, is_split in ms:
            if not is_split:
                idx = next_idx()
                entries[mid] = {"idx": idx}
                own.append(idx)
                cases.append(
                    ast.match_case(
                        pattern=ast.MatchValue(ast.Constant(idx)),
                        body=branch_body(mut_fn.body),
                    )
                )
        for mid, key, mut_fn, is_split in ms:
            if is_split:
                entries.setdefault(mid, {"idx": next_idx()})
                split.append(entries[mid]["idx"])
                parts_of.setdefault(key, (mut_fn, []))[1].append(entries[mid]["idx"])
        for mut_fn, idxs in parts_of.values():
            cases.append(
                ast.match_case(
                    pattern=ast.MatchAs(),
                    guard=in_set(idxs),
                    body=branch_body(mut_fn.body),
                )
            )
        # `match` tests cases one by one, so gate on this def's contiguous idx
        # range first: an unmutated call pays one chained compare, not N.
        lo, hi = (own[0], own[-1]) if own else (None, None)
        # Before `branch_body(fn.body)`: StripDecls edits nested statements in
        # place, so afterwards a `nonlocal` inside a try/if would be gone.
        decls = hoisted(scope_decls(fn.body))
        switch = ast.If(
            test=gate(lo, hi, split),
            body=[ast.Match(subject=active_expr(), cases=cases)],
            orelse=branch_body(fn.body),
        )
        fn.body = ([orig_doc] if orig_doc else []) + decls + [switch]

    if not any("idx" in e for e in entries.values()):
        return None, entries, []
    # After the module docstring and __future__ imports:
    #   _fm_b = __import__('builtins')   (no import statement: click's
    #   test_light_imports audits the imports its modules make)
    #   if not hasattr(_fm_b, '_fm_active'): _fm_b._fm_active = int(os.environ...)
    # The env default lets Python subprocesses a test spawns see the mutant;
    # without FM_ACTIVE, the file for their process group (see `active_dir`).
    at = 1 if docstring(tree.body) else 0
    while (
        at < len(tree.body)
        and isinstance(tree.body[at], ast.ImportFrom)
        and tree.body[at].module == "__future__"
    ):
        at += 1
    prelude = ast.parse(
        "_fm_b = __import__('builtins')\n"
        f"if not hasattr(_fm_b, {ACTIVE!r}):\n"
        f"    _fm_b.{ACTIVE} = int(__import__('os').environ.get('FM_ACTIVE', 0))\n"
        "    if 'FM_ACTIVE' not in __import__('os').environ:\n"
        "        try:\n"
        f"            with open({active_dir!r} + '/' + str(__import__('os').getpgrp())) as _fm_f:\n"
        f"                _fm_b.{ACTIVE} = int(_fm_f.read())\n"
        "            del _fm_f\n"
        "        except (OSError, ValueError, AttributeError):\n"
        "            pass\n"
    ).body
    tree.body[at:at] = prelude
    out = ast.unparse(ast.fix_missing_locations(tree))
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        final = ast.parse(out)
        compile(final, "<schema>", "exec")
    return out, entries, switched_functions(final)


def switched_functions(tree):
    """[(co_firstlineno, lo, hi)] per switched def in the schema's `tree`, one
    more per run of split mutants it holds; co_firstlineno is the first
    decorator's line when decorated."""
    found = []
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            for stmt in node.body:
                if isinstance(stmt, ast.If):
                    first = min([d.lineno for d in node.decorator_list] + [node.lineno])
                    found += [(first, lo, hi) for lo, hi in gate_ranges(stmt.test)]
    return found


def replace_file(path, text):
    """Write via a sibling temp file + rename: a new inode, so a hardlinked
    mirror never writes through to the user's tree."""
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=".fermut-schema-")
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        f.write(text)
    os.replace(tmp, path)


def schematize(mirror_root, mutants):
    by_file = defaultdict(list)
    for m in mutants:
        by_file[m["file"]].append(m)
    counter = iter(range(1, 1 << 62))
    entries, functions = {}, {}
    files = active_dir(mirror_root)
    for rel, ms in sorted(by_file.items()):
        path = os.path.join(mirror_root, rel)
        try:
            with open(path, "rb") as f:
                out, file_entries, fns = schematize_file(
                    f.read(), ms, lambda: next(counter), files
                )
        except (OSError, SyntaxError, ValueError, RecursionError) as e:
            file_entries, out = (
                {m["id"]: {"fallback": f"file: {type(e).__name__}"} for m in ms},
                None,
            )
        entries.update(file_entries)
        if out is not None:
            replace_file(path, out)
            functions[os.path.realpath(path)] = fns
    return {"mutants": entries, "functions": functions}


# --- serve -----------------------------------------------------------------------


def collect_errors(count, reports, shown=3, lines=15):
    """`N errors during collection`, then the first `shown` failed collectors'
    node ids and the last `lines` lines of each error, a blank line apart."""
    parts = [f"{count} errors during collection"]
    for r in reports[:shown]:
        text = "\n".join(r.longreprtext.strip().splitlines()[-lines:])
        parts.append(f"{r.nodeid}:\n{text}")
    if len(reports) > shown:
        parts.append(f"... and {len(reports) - shown} more")
    return "\n\n".join(parts)


class Template:
    def __init__(self, mirror_root, schema_path):
        self.mirror_root = mirror_root
        self.pid = os.getpid()  # children's parent, checked after they fork
        self.active_dir = active_dir(mirror_root)
        os.makedirs(self.active_dir, exist_ok=True)
        with open(schema_path) as f:
            functions = json.load(f)["functions"]
        self.switched = {}
        for path, fns in functions.items():
            by_first = self.switched[path] = defaultdict(list)
            for first, lo, hi in fns:
                by_first[first].append((lo, hi))
        self.by_filename = {}  # co_filename -> switched map (realpath memo)
        # Schematized files in the traceback of the error that refused.
        self.culprits = []
        self.ran = set()
        self.allowed_threads = []
        # Protocol on the original stdin/stdout; pytest's stdout goes to
        # /dev/null. stderr stays: fermut shows its tail if the template
        # never becomes ready.
        self.req = os.fdopen(os.dup(0), "r", encoding="utf-8")
        self.resp = os.dup(1)
        devnull = os.open(os.devnull, os.O_RDWR)
        for fd in (0, 1):
            os.dup2(devnull, fd)
        os.set_inheritable(self.resp, False)
        os.set_inheritable(self.req.fileno(), False)
        # Each child gets its own pytest-of-<user> (see `child`); the seed
        # gives its counter the digit count a cold run would have now.
        self.user = getpass.getuser()
        # pytest's own root: fermut points it at the mirror's.
        self.temproot = os.environ.get("PYTEST_DEBUG_TEMPROOT") or tempfile.gettempdir()
        nums = [
            d.rsplit("-", 1)[1]
            for d in glob.glob(
                os.path.join(self.temproot, f"pytest-of-{self.user}", "pytest-*")
            )
        ]
        self.seed = max((int(n) for n in nums if n.isdigit()), default=-1) + 1

    def send(self, obj):
        os.write(self.resp, (json.dumps(obj) + "\n").encode())

    # Record every switched function that runs before the fork.
    def saw(self, code):
        fns = self.by_filename.get(code.co_filename)
        if fns is None:
            fns = self.by_filename[code.co_filename] = self.switched.get(
                os.path.realpath(code.co_filename), {}
            )
        self.ran.update(fns.get(code.co_firstlineno, ()))

    def profile(self, frame, event, arg):
        if event == "call":
            self.saw(frame.f_code)

    def on_start(self, code, offset):
        self.saw(code)
        # Seen once is enough: the event goes off for this code object, so
        # the rest of import and collection runs untraced (a setprofile hook
        # on every call doubled a large suite's ready time).
        return sys.monitoring.DISABLE

    def trace(self):
        """Start recording; `sys.monitoring` on 3.12+ unless another tool
        holds the profiler slot, `setprofile` otherwise."""
        mon = getattr(sys, "monitoring", None)
        self.tool = None
        if mon is not None and mon.get_tool(mon.PROFILER_ID) is None:
            self.tool = mon.PROFILER_ID
            mon.use_tool_id(self.tool, "fermut")
            mon.register_callback(self.tool, mon.events.PY_START, self.on_start)
            mon.set_events(self.tool, mon.events.PY_START)  # global: every thread
        else:
            sys.setprofile(self.profile)
            threading.setprofile(self.profile)

    def untrace(self):
        if self.tool is not None:
            mon = sys.monitoring
            mon.set_events(self.tool, 0)
            mon.register_callback(self.tool, mon.events.PY_START, None)
            mon.free_tool_id(self.tool)
            self.tool = None
        else:
            sys.setprofile(None)
            threading.setprofile(None)

    def threads(self):
        """The template's other threads, described, as (allowed, refused).

        A daemon thread running third-party code (sqlmesh's analytics
        flusher) is allowed: such threads rarely call back into the code under
        test (the survivor audit is the net if one does), and a lock one holds
        at fork time only hangs or crashes a child, which goes to the spawn
        path like any served timeout or crash. A thread running project
        code, a non-daemon thread, or one whose code can't be found is refused.
        """
        root = os.path.realpath(self.mirror_root) + os.sep
        allowed, refused = [], []
        for t in threading.enumerate():
            if t is threading.main_thread():
                continue
            origin, path = thread_code(t)
            third_party = path is not None and (
                not os.path.realpath(path).startswith(root)
                or "site-packages" in path.split(os.sep)
            )
            desc = f"{t.name} ({origin})" if origin else t.name
            (allowed if t.daemon and third_party else refused).append(desc)
        return allowed, refused

    def run_pytest(self, pytest_args):
        os.chdir(self.mirror_root)
        setattr(builtins, ACTIVE, 0)
        self.trace()
        if os.environ.pop(RSTEST_ENV, None):
            use_rstest_pytest()
        import pytest

        # Parametrize ids as a spawned run gets them from `-p _fermut_reporter`
        # (fermut writes it beside this script): ids recorded in the project
        # resolve. Without it an id may not; that run exits 4 and the mutant
        # runs normally.
        try:
            import _fermut_reporter  # noqa: F401
        except ImportError:
            pass

        template = self
        broken = []

        class Plugin:
            def pytest_collectreport(self, report):
                # pytest prints these on stdout, which carries the protocol
                # here, so the refusal has to name them itself.
                if report.failed:
                    broken.append(report)

            def pytest_exception_interact(self, node, call, report):
                # The first collection error only: the rest are usually its
                # echo (a registry half-filled by the import that failed).
                if report.when == "collect" and not template.culprits:
                    template.culprits = template.schematized_in(call.excinfo.value)

            @pytest.hookimpl(tryfirst=True)
            def pytest_runtestloop(self, session):
                # Collection errors: a cold run would stop here too.
                error = session.testsfailed and collect_errors(
                    session.testsfailed, broken
                )
                template.ready(
                    PytestDriver(template, session),
                    error or prewarm_django(session),
                )

        rc = pytest.main(list(pytest_args), plugins=[Plugin()])
        # Only reached when pytest stopped before the test loop (collection
        # errors, usage errors): the caller falls back to spawning.
        self.untrace()
        self.refuse(f"pytest exited {int(rc)} before the test loop")

    def run_unittest(self, tests, pattern, top="", cwd=""):
        """`python -m unittest discover -s <tests> -p <pattern> [-t <top>]`
        from `cwd` (default: the mirror root), up to the point where it would
        start running tests."""
        os.chdir(cwd or self.mirror_root)
        # `python -m` puts the working directory first on sys.path; this
        # script's own directory is there instead.
        sys.path[0] = os.getcwd()
        setattr(builtins, ACTIVE, 0)
        self.trace()
        import unittest

        loader = unittest.TestLoader()
        items = list(flatten(loader.discover(tests, pattern, top or None)))
        # Import errors (each also a `_FailedTest` item): a cold run would
        # fail the baseline there anyway.
        broken = len(loader.errors)
        self.ready(
            UnittestDriver(items), broken and f"{broken} errors during collection"
        )

    def schematized_in(self, exc):
        """The schematized files with a frame in `exc`'s traceback, its causes'
        and contexts' (pytest's `ConftestImportFailure` keeps the import error
        as `cause`): code that reads its own source while importing (a
        decorator checking a function's body with `inspect.getsource`) sees
        every mutant's variant there, and fermut puts those files back."""
        files, seen = [], set()
        while exc is not None and id(exc) not in seen:
            seen.add(id(exc))
            for frame, _ in traceback.walk_tb(exc.__traceback__):
                path = os.path.realpath(frame.f_code.co_filename)
                if path in self.switched and path not in files:
                    files.append(path)
            exc = getattr(exc, "cause", None) or exc.__cause__ or exc.__context__
        return files

    def refuse(self, error):
        # fermut shows stderr's tail with the refusal: pytest's reason is there.
        sys.stderr.flush()
        self.send({"ready": False, "error": error, "files": self.culprits})
        os._exit(0)

    def ready(self, driver, error=None):
        """Collected: refuse, or serve `driver`'s suite. Never returns."""
        self.untrace()
        allowed, refused = self.threads()
        if refused:
            # A thread running project code keeps calling switched functions
            # in the template after `unsafe` was sent, and a non-daemon one is
            # something the suite waits on.
            self.refuse("threads running in the template: " + ", ".join(refused))
        self.allowed_threads = allowed
        if error:
            self.refuse(error)
        self.serve(driver)
        os._exit(0)

    def serve(self, driver):
        freeze_macos_proxies()
        # Children gc-collect at session end (see `child`); frozen, the
        # collected suite isn't rescanned on every one of those passes.
        gc.freeze()
        self.send(
            {
                "ready": True,
                "unsafe": sorted(self.ran),
                "threads": self.allowed_threads,
                "data": data_size(),
            }
        )
        # One template serves every worker: each request forks at once and its
        # result goes back, tagged with the request's id, when its child ends.
        sel = selectors.DefaultSelector()
        req_fd = self.req.fileno()
        sel.register(req_fd, selectors.EVENT_READ)
        running = {}  # pid -> Run
        try:
            self.serve_loop(driver, sel, req_fd, running)
        except BaseException:  # noqa: BLE001 - fermut gone (EPIPE), Ctrl-C, a bug
            traceback.print_exc()
        finally:
            # Only the template ends a child: one left behind spins forever in
            # a hanging mutant.
            for pid in running:
                try:
                    os.killpg(pid, signal.SIGKILL)
                except OSError:
                    pass
            os._exit(0)

    def serve_loop(self, driver, sel, req_fd, running):
        pending, eof = b"", False
        while not eof or running:
            wait = None
            deadlines = [c.deadline for c in running.values() if c.deadline]
            if deadlines:
                wait = max(0.0, min(deadlines) - time.monotonic())
            if any(c.fd is None for c in running.values()):
                wait = 0.01 if wait is None else min(wait, 0.01)  # polling exits
            for key, _ in sel.select(wait):
                if key.fd == req_fd:
                    data = os.read(req_fd, 1 << 16)
                    if not data:
                        eof = True
                        sel.unregister(req_fd)
                        for pid in running:
                            try:
                                os.killpg(pid, signal.SIGKILL)  # the caller is gone
                            except OSError:
                                pass
                        continue
                    pending += data
                    *lines, pending = pending.split(b"\n")
                    for line in filter(None, lines):
                        req = json.loads(line)
                        r, pid = self.fork(driver, req)
                        running[pid] = Run(pid, r, req)
                        sel.register(r, selectors.EVENT_READ, pid)
                        self.send({"id": req.get("id"), "pid": pid})
                    continue
                c = running[key.data]
                data = os.read(c.fd, 1 << 16)
                if data:
                    c.buf += data
                    end = end_event(c.buf)
                    if end:
                        self.finish(sel, running, c, end=end)
                    continue
                # EOF without `end`: the child crashed, or a test closed the
                # pipe and may still be running. Keep its deadline.
                sel.unregister(c.fd)
                os.close(c.fd)
                c.fd = None
            now = time.monotonic()
            for c in list(running.values()):
                if c.fd is None:
                    exited, status = poll_exit(c.pid)
                    if exited:
                        self.finish(sel, running, c, status=status)
                        continue
                if c.deadline and now >= c.deadline and not c.extend():
                    self.finish(sel, running, c, timed_out=True)

    def finish(self, sel, running, c, end=None, timed_out=False, status=None):
        """Answer `c`'s request and reap its child."""
        if c.fd is not None:
            sel.unregister(c.fd)
            os.close(c.fd)
        del running[c.pid]
        if status is None:
            # Not reaped yet, so the group id can't have been recycled. After
            # `end` this only sweeps processes the child left behind; its own
            # exit code came with `end`.
            try:
                os.killpg(c.pid, signal.SIGKILL)
            except OSError:
                pass
            _, status = os.waitpid(c.pid, 0)
        if end:
            # Raw wait status of exit(code), or of death by signal -code.
            code = end["code"]
            status = code << 8 if code >= 0 else -code
        # Answer first: cleanup must not eat into the caller's deadline.
        self.send(
            {
                "id": c.id,
                "status": status,
                "timed_out": timed_out,
                "extended": c.extended,
                **summarize(c.buf),
            }
        )
        shutil.rmtree(self.child_temp(c.pid), ignore_errors=True)
        shutil.rmtree(self.child_home(c.pid), ignore_errors=True)
        try:
            os.unlink(self.active_file(c.pid))  # before a later fork reuses the pid
        except FileNotFoundError:
            pass  # the child died before writing it

    def child_home(self, pid):
        return os.path.join(self.temproot, f"h-{pid}")

    def active_file(self, pid):
        return os.path.join(self.active_dir, str(pid))

    def fork(self, driver, req):
        """Fork a child for `req`; returns its event pipe's read end and pid."""
        r, w = os.pipe()
        pid = os.fork()
        if pid == 0:
            os.close(r)
            self.child(driver, req, w)
        os.close(w)
        # Also set from this side: the caller may kill the group as soon as
        # it reads the pid, possibly before the child ran its own setpgid.
        try:
            os.setpgid(pid, pid)
        except OSError:
            pass  # the child already did
        return r, pid

    def child_temp(self, pid):
        # Same length as the real user name when the pid fits, so tmp_path is
        # exactly as long as a cold run's: tests that assert on width-wrapped
        # text holding the path (typer) see the same wrap.
        return os.path.join(self.temproot, f"pytest-of-{self.fake_user(pid)}")

    def fake_user(self, pid):
        return f"f{pid:0{len(self.user) - 1}d}"

    def child(self, driver, req, w):
        """Runs in the forked child; never returns. Streams events to `w` as
        they happen, so a child killed mid-test still names the test it hung
        in."""
        code = 3

        def emit(**event):
            try:
                os.write(w, (json.dumps(event) + "\n").encode())
            except OSError:
                pass  # a test closed the pipe: the template reads EOF instead

        try:
            os.setpgid(0, 0)
            die_with_parent(self.pid)
            cap_memory()
            os.close(self.resp)
            self.req.close()
            # Python's own handler, as in a cold run: SIG_DFL would turn a
            # test's self-sent SIGINT (trio) into a dead child.
            signal.signal(signal.SIGINT, signal.default_int_handler)
            driver.child_start()
            fresh_testcontainers_session()
            if os.environ.get(PRIVATE_HOME_ENV) == "1":
                # Siblings run at once: one shared private home would race
                # like the real one (an app dir one test removes under
                # another). HOME is read at call time, so tests see this one.
                home = self.child_home(os.getpid())
                os.makedirs(home, exist_ok=True)
                os.environ["HOME"] = home
                for var, rel in XDG_DIRS:
                    os.environ[var] = os.path.join(home, rel)
            if req.get("db_suffix"):
                os.environ[DB_SUFFIX_ENV] = req["db_suffix"]
            setattr(builtins, ACTIVE, req["idx"])
            os.environ["FM_ACTIVE"] = str(req["idx"])  # Python subprocesses
            # ...and those that drop the environment: they stay in this group.
            with open(self.active_file(os.getpid()), "w") as f:
                f.write(str(req["idx"]))
            try:
                code = driver.run_items(req, emit)
            except KeyboardInterrupt:
                # Escaped a test (a mutant that raises it): whatever a cold
                # run does then (see the drivers).
                code = driver.interrupted()
            code = driver.session_end(code)
            # A cold run's interpreter exit: run threading's atexit hooks
            # (executors stop their workers), then wait on every non-daemon
            # thread a test left running. One that never ends hangs the
            # child, which times out like the cold run (trio: a mutant that
            # drops `daemon=True`). `os._exit` below would skip this.
            threading._shutdown()
        except BaseException:  # noqa: BLE001 - nothing may escape a forked child
            code = 3
            emit(ev="error", tb=traceback.format_exc())
        finally:
            try:
                emit(ev="end", code=code)
            finally:  # even if the pipe is gone: never return into the template
                if code < 0:  # die of signal -code, as the cold run would
                    signal.signal(-code, signal.SIG_DFL)
                    os.kill(os.getpid(), -code)
                os._exit(code)


def in_memory_test_dbs(after_setup):
    """Whether every Django database's test DB is in-memory SQLite: a fork
    then gets its own copy of it. Any other DB would be one DB shared by
    side-by-side children (and a socket shared across fork)."""
    from django.db import connections

    for alias in connections:
        c = connections[alias]
        name = (
            c.settings_dict["NAME"] if after_setup else c.creation._get_test_db_name()
        )
        if c.vendor != "sqlite" or not c.creation.is_in_memory_db(name):
            return False
    return True


def prewarm_django(session):
    """Build pytest-django's test DB (`django_db_setup`) once, here, instead of
    in every fork: it is created on the first DB test, after the fork, and
    migrating it is most of a child's time (healthchecks: 1.0 s of 1.5 s).
    Only for in-memory SQLite, which each fork then inherits as its own copy.
    Runs traced, so a switched function migrations or signals call lands in
    `unsafe`. Returns a refusal when the setup itself failed (its cached error
    would fail every test in every fork; a cold run fails the same way);
    None otherwise, also when it doesn't apply."""
    if not session.config.pluginmanager.has_plugin("django") or not session.items:
        return None
    try:
        if not in_memory_test_dbs(after_setup=False):
            return None
        fm, first = session._fixturemanager, session.items[0]
        try:
            defs = fm.getfixturedefs("django_db_setup", first)
        except Exception:  # noqa: BLE001 - pytest < 8.1 takes the node id
            defs = fm.getfixturedefs("django_db_setup", first.nodeid)
        # A conftest override may do anything (use an existing DB, load data
        # per worker): leave it to the children, as before.
        if not defs or defs[-1].func.__module__ != "pytest_django.fixtures":
            return None
        state = session._setupstate
        if state.stack:
            return None
        # Session-scoped finalizers go on the session node; a child's
        # `SetupState.setup` takes it as already set up, as after a cold
        # run's first test.
        state.stack[session] = ([session.teardown], None)
        request = first._request
    except Exception:  # noqa: BLE001 - pytest 6, another Django: children build it
        return None
    try:
        request.getfixturevalue("django_db_setup")
    except BaseException:  # noqa: BLE001
        return "django_db_setup failed in the template: " + traceback.format_exc()
    if not in_memory_test_dbs(after_setup=True):
        return "django_db_setup in the template built a test DB that isn't in memory"
    return None


def pick(items, by_id, req):
    """The items `req` asks for: slice `chunk` = (k, n) of the suite (the
    no-mutant check, split across workers), its `ids`, or every item. None
    when an id wasn't collected."""
    if req.get("chunk"):
        k, n = req["chunk"]
        return items[k * len(items) // n : (k + 1) * len(items) // n]
    ids = req.get("ids")
    if ids is None:
        return list(items)
    picked = [by_id.get(i) for i in dict.fromkeys(ids)]
    return None if None in picked else picked


def resume(items, after, name):
    """Resume a slice past test `after`, whose fork crashed (macOS: system
    frameworks aren't fork-safe); the caller records that test."""
    if after:
        names = [name(i) for i in items]
        if after in names:
            return items[names.index(after) + 1 :]
    return items


class PytestDriver:
    """Runs a forked child's selection the way a cold `pytest [-x] <ids>`
    would."""

    def __init__(self, template, session):
        self.template, self.session = template, session
        self.by_id = {item.nodeid: item for item in session.items}

    def child_start(self):
        # Private basetemp: siblings sharing pytest-of-<user> would prune
        # each other's tmp_path. Seeded so pytest-<N> has cold digits.
        t = self.template
        user = t.fake_user(os.getpid())
        os.makedirs(
            os.path.join(t.child_temp(os.getpid()), f"pytest-{t.seed - 1}"),
            exist_ok=True,
        )
        os.environ["USER"] = os.environ["LOGNAME"] = user

    def interrupted(self):
        # pytest stops and exits 2, "interrupted", which fermut scores as a
        # kill.
        return 2

    def session_end(self, code):
        # A cold run's session end: pytest >= 8.4 gc-collects there and fails
        # the run on a leaked resource's unraisable warning (click: a mutant
        # that never closes a file). Exit 1, as pytest would.
        try:
            self.session.config._ensure_unconfigure()
        except BaseException:  # noqa: BLE001
            code = code or 1
        return code

    def run_items(self, req, emit):
        """Exit code a cold `pytest [-x] <ids>` would give."""
        session = self.session
        items = pick(session.items, self.by_id, req)
        if items is None:
            return 4  # pytest: "not found"
        # A cold run reorders its selection (fixtures.py groups items by
        # parametrized higher-scope fixtures); skipping that moves module and
        # session teardowns and can flip order-dependent tests.
        session.config.hook.pytest_collection_modifyitems(
            session=session, config=session.config, items=items
        )
        # A cold run's session holds only its selection. Fixtures read it:
        # an autouse session fixture starting the containers "the session's
        # tests" need (kovant-agent-tools) started all of them in every fork.
        session.items = items
        items = resume(items, req.get("after"), lambda item: item.nodeid)
        if not items:
            return 0 if req.get("chunk") else 5  # an empty slice checks nothing
        failed, stop_first = [], not req.get("all")

        class Listen:
            def pytest_runtest_logstart(self, nodeid, location):
                emit(ev="begin", nodeid=nodeid, t=time.time())

            def pytest_runtest_logreport(self, report):  # pluggy matches by name
                if report.failed:
                    failed.append(report.nodeid)
                    crash = getattr(report.longrepr, "reprcrash", None)
                    why = crash.message if crash else str(report.longrepr or "")
                    emit(
                        ev="fail",
                        nodeid=report.nodeid,
                        why=first_line(why),
                        out=tail(report.longreprtext),
                    )
                if report.when == "call" or report.failed:
                    emit(ev="dur", dur=report.duration)

        session.config.pluginmanager.register(Listen())
        hook = session.config.hook
        for i, item in enumerate(items):
            nxt = items[i + 1] if i + 1 < len(items) else None
            hook.pytest_runtest_protocol(item=item, nextitem=nxt)
            if failed and stop_first:
                # Like `pytest -x`: session/module fixtures are still torn
                # down (pytest does it in pytest_sessionfinish).
                teardown_all(session)
                break
        return 1 if failed else 0


class UnittestDriver:
    """Runs a forked child's selection the way a cold `python -m unittest
    discover -f` would: one flat suite in discovery order, so `TestSuite.run`
    still sets up and tears down classes and modules around their tests."""

    def __init__(self, items):
        self.items = items
        self.by_id = {t.id(): t for t in items}

    def child_start(self):
        pass

    def interrupted(self):
        # unittest doesn't catch it: the interpreter exits and dies of
        # SIGINT. Exit 2 would be a usage error to fermut.
        return -signal.SIGINT

    def session_end(self, code):
        return code

    def run_items(self, req, emit):
        """Exit code a cold `python -m unittest discover [-f]` would give
        (pytest's codes: 4 an unknown id, 5 nothing ran)."""
        import unittest
        import unittest.main as program

        items = pick(self.items, self.by_id, req)
        if items is None:
            return 4
        items = resume(items, req.get("after"), lambda t: t.id())
        if not items:
            return 0 if req.get("chunk") else 5
        timed = hasattr(unittest.TestResult, "addDuration")  # 3.12+

        class Listen(unittest.TextTestResult):
            def startTest(self, test):
                emit(ev="begin", nodeid=test.id())
                self.started = time.perf_counter()
                super().startTest(test)

            def stopTest(self, test):
                super().stopTest(test)
                if not timed:
                    emit(ev="dur", dur=time.perf_counter() - self.started)

            def addDuration(self, test, elapsed):
                super().addDuration(test, elapsed)
                emit(ev="dur", dur=elapsed)

            def failed_in(self, test, err=None):
                if not isinstance(test, unittest.TestCase):
                    # A class or module fixture failed (`_ErrorHolder`): no
                    # test began. Naming it among the tests run makes a
                    # kill's confirmation ask for an id that wasn't collected,
                    # so the kill goes to the spawn path.
                    emit(ev="begin", nodeid=test.id())
                why = exception_line(err) if err else "unexpected success"
                emit(ev="fail", nodeid=test.id(), why=first_line(why))

            def addError(self, test, err):
                self.failed_in(test, err)
                super().addError(test, err)

            def addFailure(self, test, err):
                self.failed_in(test, err)
                super().addFailure(test, err)

            def addUnexpectedSuccess(self, test):
                self.failed_in(test)
                super().addUnexpectedSuccess(test)

            def addSubTest(self, test, subtest, err):
                if err is not None:
                    self.failed_in(test, err)
                super().addSubTest(test, subtest, err)

        with open(os.devnull, "w") as out:
            result = unittest.TextTestRunner(
                stream=out,
                failfast=not req.get("all"),
                resultclass=Listen,
                # As TestProgram: `default` unless -W was given.
                warnings=None if sys.warnoptions else "default",
            ).run(unittest.TestSuite(items))
        if not result.wasSuccessful():
            return 1
        none = getattr(program, "_NO_TESTS_EXITCODE", None)  # 3.12+
        if none and result.testsRun == 0 and not result.skipped:
            return none
        return 0


def flatten(suite):
    """The test cases in `suite`, in run order."""
    import unittest

    for t in suite:
        if isinstance(t, unittest.TestSuite):
            yield from flatten(t)
        else:
            yield t


def die_with_parent(parent):
    """Linux: SIGKILL this child when the template dies, however it dies (it
    alone enforces timeouts; an orphan in a hanging mutant spins forever)."""
    if not sys.platform.startswith("linux"):
        # ponytail: macOS has no PDEATHSIG; serve()'s sweep covers every exit
        # but a SIGKILLed template. kqueue NOTE_EXIT needs a thread tests see.
        return
    try:
        import ctypes

        ctypes.CDLL(None, use_errno=True).prctl(1, signal.SIGKILL)  # PR_SET_PDEATHSIG
    except (OSError, AttributeError):
        return
    if os.getppid() != parent:  # died before the prctl took
        os._exit(3)


def cap_memory():
    """Cap this forked child's data size at FM_MEM_CAP bytes, as fermut caps a
    normal run (runner/memory.rs): a runaway mutant gets MemoryError instead
    of growing until its timeout. The template itself stays uncapped. Linux
    only: macOS ignores the limit, fermut's watchdog caps the child there."""
    cap = os.environ.get("FM_MEM_CAP")
    if not cap or not sys.platform.startswith("linux"):
        return
    import resource

    _, hard = resource.getrlimit(resource.RLIMIT_DATA)
    cap = int(cap) if hard == resource.RLIM_INFINITY else min(int(cap), hard)
    resource.setrlimit(resource.RLIMIT_DATA, (cap, cap))


class Run:
    """A child serving one request."""

    def __init__(self, pid, fd, req):
        self.id, self.pid, self.fd, self.buf = req.get("id"), pid, fd, b""
        self.start = time.monotonic()
        self.budget = req.get("timeout")
        self.deadline = None if self.budget is None else self.start + self.budget
        self.ceiling = req.get("ceiling")
        self.selected = len(req.get("ids") or ())
        self.extended = None  # the total budget, once extended

    def extend(self):
        """At the deadline: more time, once, for a run still making progress.
        Mirrors `Stall::slow` / `Stall::extended_budget` in
        src/runner/stall.rs: the current test began less than half the budget
        ago; the new total is 1.5x the projected run, at least twice the
        budget, at most the ceiling."""
        if self.extended is not None or not self.ceiling:
            return False
        s = summarize(self.buf)
        since, began = s["unfinished_since"], len(s["ran"])
        if not began or since is None or time.time() - since >= self.budget / 2:
            return False
        projected = 1.5 * self.budget * self.selected / began
        total = min(max(projected, 2 * self.budget), self.ceiling)
        if total <= self.budget:
            return False
        self.extended = total
        self.deadline = self.start + total
        return True


def end_event(buf):
    """The child's `end` event when it is the last complete line, else None.
    The child is done at `end`, not at EOF: a process it started may still
    hold the pipe."""
    if not buf.endswith(b"\n"):
        return None
    try:
        last = json.loads(buf[buf.rfind(b"\n", 0, -1) + 1 :])
    except ValueError:
        return None
    return last if isinstance(last, dict) and last.get("ev") == "end" else None


def poll_exit(pid):
    """(exited?, raw status if it had to be reaped to tell). With waitid (not
    on macOS before 3.13) an exited child stays unreaped, so the caller can
    still sweep its group safely."""
    if hasattr(os, "waitid"):
        exited = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        return exited is not None, None
    done, status = os.waitpid(pid, os.WNOHANG)
    return bool(done), status if done else None


def teardown_all(session):
    state = session._setupstate
    try:
        try:
            state.teardown_exact(None)
        except TypeError:  # pytest < 7: teardown_exact(item, nextitem)
            state.teardown_all()
    except Exception:  # noqa: BLE001, S110 - a cold run reports it outside the verdict
        pass


def thread_code(t):
    """`module.qualname` of the function thread `t` runs, and its source file;
    (None, None) when unknown (a builtin target such as `time.sleep`)."""
    if type(t).run is not threading.Thread.run:
        fn = type(t).run
    else:
        fn = getattr(t, "_target", None)  # CPython; deleted once run() ends
    fn = getattr(fn, "__func__", fn)  # a bound method
    code = getattr(fn, "__code__", None)
    if code is None:
        return None, None
    origin = (
        f"{getattr(fn, '__module__', '?')}.{getattr(fn, '__qualname__', code.co_name)}"
    )
    return origin, code.co_filename


def fresh_testcontainers_session():
    """testcontainers names its reaper container after a session id drawn at
    import (`testcontainers.core.labels.SESSION_ID`) and copied into the
    modules that use it. Forks of one template share it, so concurrent
    children all create `testcontainers-ryuk-<id>` and all but one fail with
    409 Conflict (kovant-agent-tools: whole slices failing at setup). Give
    each child its own, as a cold run has."""
    labels = sys.modules.get("testcontainers.core.labels")
    old = getattr(labels, "SESSION_ID", None)
    if old is None:
        return
    import uuid

    new = str(uuid.uuid4())
    for name, mod in list(sys.modules.items()):
        if (
            name.startswith("testcontainers")
            and getattr(mod, "SESSION_ID", None) == old
        ):
            mod.SESSION_ID = new


def freeze_macos_proxies():
    """macOS reads system proxy settings through CoreFoundation, which isn't
    fork-safe: a child that looks them up (aiohttp/httpx/requests do, per
    request) aborts. Read them once here, before any fork, and serve the
    same values to every child."""
    if sys.platform != "darwin":
        return
    import urllib.request as ur

    try:
        settings, proxies = ur._get_proxy_settings(), ur._get_proxies()
    except Exception:  # noqa: BLE001 - no _scproxy: nothing to freeze
        return
    ur._get_proxy_settings = lambda: settings
    ur._get_proxies = lambda: proxies


def exception_line(err):
    """The `Type: message` line of a unittest `(type, value, tb)`, without the
    `__notes__` 3.11+ appends after it (Hypothesis' "Falsifying example: …"),
    so failures group by the error as they do on the pytest path."""
    exc = traceback.TracebackException(err[0], err[1], None)
    exc.__notes__ = None
    return list(exc.format_exception_only())[-1]


def tail(text, lines=15, limit=1500):
    """The last lines of a failure, enough to see what raised (reported with
    the killing test)."""
    text = "\n".join(text.strip().splitlines()[-lines:])
    return text[-limit:]


def first_line(why):
    """A failure's first line, kept short: enough to tell a MemoryError from
    an assertion in fermut's log."""
    line = why.strip().splitlines()[0] if why.strip() else ""
    return line[:200]


def data_size():
    """This process's private writable memory (VmData, bytes), which each
    fork inherits and its `RLIMIT_DATA` cap counts (see `cap_memory`). None
    off Linux, where no such cap applies."""
    try:
        with open("/proc/self/status") as f:
            for line in f:
                if line.startswith("VmData:"):
                    return int(line.split()[1]) * 1024
    except OSError:
        pass
    return None


def summarize(events):
    """Fold a child's event stream into one result."""
    out = {
        "failed": [],
        "why": {},
        "test_secs": 0.0,
        "unfinished": None,
        "unfinished_since": None,
        "ran": [],
    }
    ended = False
    for line in events.decode(errors="replace").splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue  # a kill can truncate the last line
        ev = e.get("ev")
        if ev == "begin":
            out["unfinished"] = e["nodeid"]
            out["unfinished_since"] = e.get("t")  # Unix time: hang or slow run
            if e["nodeid"] not in out["ran"]:
                out["ran"].append(
                    e["nodeid"]
                )  # in run order, for a kill's confirmation
        elif ev == "fail" and e["nodeid"] not in out["failed"]:
            out["failed"].append(e["nodeid"])
            if e.get("why"):
                out["why"][e["nodeid"]] = e["why"]
            if e.get("out") and "out" not in out:
                out["out"] = e["out"]  # the first failure: the killer's
        elif ev == "dur":
            out["test_secs"] += e["dur"]
        elif ev == "error":
            out["error"] = e["tb"]
        elif ev == "end":
            ended = True
    if ended:
        out["unfinished"] = None  # only a killed child leaves one behind
        out["unfinished_since"] = None
    return out


def use_rstest_pytest():
    """Shadow any installed pytest with rstest's vendored one, as rstest's
    worker does (`rstest_worker/__main__.py`), without importing rstest."""
    import importlib.util

    spec = importlib.util.find_spec("rstest_worker")
    if spec is None or not spec.submodule_search_locations:
        raise ImportError(f"rstest_worker isn't importable from {sys.executable}")
    vendor = os.path.join(spec.submodule_search_locations[0], "_vendor")
    if vendor not in sys.path:
        sys.path.insert(0, vendor)


def main(argv):
    cmd = argv[1] if len(argv) > 1 else ""
    if cmd == "schematize":
        json.dump(schematize(argv[2], json.load(sys.stdin)), sys.stdout)
        return 0
    if cmd == "serve":
        Template(argv[2], argv[3]).run_pytest(argv[4:])
        return 0
    if cmd == "serve-unittest":
        Template(argv[2], argv[3]).run_unittest(*argv[4:8])
        return 0
    sys.stderr.write(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
