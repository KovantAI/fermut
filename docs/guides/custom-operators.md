# Custom operators

Add mutations that fermut doesn't have: write a Python function, name it in the
config. No Rust and no rebuild. Needs a fermut release newer than 0.11.0.

Use one for mistakes that are specific to your code: a dropped timeout, a
skipped permission check, a query without its tenant filter.

## Write one

```python
# acme_ops.py, in the project root
import ast


def drop_timeout(node):
    """get(url, timeout=5) -> get(url, timeout=None)"""
    if isinstance(node, ast.Call):
        for kw in node.keywords:
            if kw.arg == "timeout":
                yield kw.value, "None"
```

```toml
# fermut.toml ([tool.fermut.custom_ops] in pyproject.toml)
[custom_ops]
drop-timeout = "acme_ops:drop_timeout"
```

See what it generates, without running a test:

```sh
fermut list --ops custom:drop-timeout
```

fermut calls the function once for each node of each source file, as parsed by
the standard library's [`ast`](https://docs.python.org/3/library/ast.html).
Every `yield` is one mutant:

| Yield | Mutant |
|---|---|
| `replacement` | Replaces the node the function was called with |
| `(child, replacement)` | Replaces another node of the same file |

A replacement is source text or an `ast` node. To change a node, copy it first
(`copy.deepcopy(node)`) and yield the copy: the original is shared with the
rest of the run.

## Select it

The operator is called `custom:drop-timeout` in ids, reports, `--ops`,
`--skip-ops`, `[[overrides]]` and `# fermut: ignore[custom:drop-timeout]`.
Listing it in `custom_ops` turns it on. If the config has an `ops` allowlist
(the `pr-gate` profile does), add the name there too.

Its mutants go through the same filters, test selection, cache and score as the
built-in ones. Adding or removing an operator changes the set of mutants, so
`fermut trend` shows it as a config change.

## What fermut does for you

- Puts an expression in parentheses where it needs them: `a + b` in place of
  `x` in `x * 2` gives `(a + b) * 2`.
- Drops a mutant that doesn't compile or compiles with a new warning. It would
  fail whatever your tests check, and count as a kill. If none of an operator's
  mutants is usable, fermut warns with the reason for the first.
- Drops a mutant that equals the original, and any mutant of a docstring.
- Skips the literal text inside f-strings. Before Python 3.12 it skips
  everything inside them.
- Warns when an operator finds nothing to mutate.

A broken operator stops the run with exit code 3: one that can't be imported,
raises, or yields something fermut can't place. Skipping it would mean fewer
mutants, and a better score for no reason. Some nodes, such as `ast.Add`, have
no position in the source; replace the node around them (`ast.BinOp`).

## Share it

An operator can live in any package installed in the environment the tests run
in. Publish it like any other package, and each project adds its config line:

```toml
[custom_ops]
drop-timeout = "acme_fermut.http:drop_timeout"
```

fermut never turns on an operator because a package is installed: that would
change your score without a change in your repository.

## Good to know

- fermut runs the functions with the tests' Python, from the project root,
  which is on `sys.path`. A module under `src/` needs the package installed.
- If the source root is the project root, `exclude` the operator file, or
  fermut mutates it too.
- The code is imported whenever fermut generates mutants, so also by
  `fermut list` and `fermut cache why`. See
  [untrusted repositories](https://github.com/KovantAI/fermut/blob/main/SECURITY.md).
- An operator must give the same mutants every time. CI shards each generate
  the whole set and take their slice.
- Editing an operator never makes a cached verdict wrong: the cache key holds
  the replacement text. But `trend` can't tell that the set of mutants changed.
- Every mutant is compiled once to check it. In a 100 KB file that is about
  7 ms each.
- There are no hooks around a mutant's test run. Use an autouse fixture to
  reset state.
