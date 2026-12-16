"""Layer 1 helper for fermut's equivalent-mutant detector.

Reads `{"orig": str, "mutated": str}` from stdin, compiles both sources
with CPython, and writes `{"equivalent": bool, "error": str|null}` to
stdout. A `True` verdict means the two sources compile to identical
code-object signatures — strong proof of behavioral equivalence.

Both sources are compiled with the same `<f>` filename so co_filename
(embedded in nested code objects' qualnames) does not introduce
spurious differences.
"""

from __future__ import annotations

import dis
import json
import sys
import types

# 3.14+ marks a docstring in co_consts[0] with this flag; no opcode loads it.
_CO_HAS_DOCSTRING = 0x4000000


def _live_consts(code: types.CodeType) -> tuple:
    """Constants the bytecode loads, in index order.

    3.14 folds constants after building co_consts and never prunes the
    leftovers (`1 + 2` keeps a dead `1`; `LOAD_SMALL_INT` leaves `3` unused),
    so comparing all of co_consts calls identical bytecode different.
    Identical co_code means identical indices, so comparing only the
    referenced slots stays sound. Older versions fold in the AST and leave
    no dead slots, and their unloaded docstring has no flag, so they keep
    the full tuple.
    """
    if sys.version_info < (3, 14):
        return code.co_consts
    used = {i.arg for i in dis.get_instructions(code) if i.opcode in dis.hasconst}
    if code.co_flags & _CO_HAS_DOCSTRING:
        used.add(0)
    return tuple(code.co_consts[i] for i in sorted(used))


def _code_signature(code: types.CodeType) -> tuple:
    nested = []
    scalars = []
    for const in _live_consts(code):
        if isinstance(const, types.CodeType):
            nested.append(_code_signature(const))
        else:
            scalars.append(const)
    return (
        bytes(code.co_code),
        tuple(scalars),
        tuple(code.co_names),
        tuple(code.co_varnames),
        tuple(code.co_freevars),
        tuple(code.co_cellvars),
        code.co_flags,
        code.co_argcount,
        code.co_kwonlyargcount,
        code.co_posonlyargcount,
        tuple(nested),
    )


def main() -> None:
    raw = sys.stdin.read()
    try:
        payload = json.loads(raw)
        orig = payload["orig"]
        mutated = payload["mutated"]
    except (ValueError, KeyError) as exc:
        print(json.dumps({"equivalent": False, "error": f"bad payload: {exc}"}))
        return

    try:
        a = compile(orig, "<f>", "exec")
        b = compile(mutated, "<f>", "exec")
    except SyntaxError as exc:
        # A SyntaxError in the mutated source is its own answer — definitely
        # not equivalent. SyntaxError in the original means caller fed us
        # broken input; still surface as not-equivalent.
        print(json.dumps({"equivalent": False, "error": f"compile: {exc}"}))
        return

    equivalent = _code_signature(a) == _code_signature(b)
    print(json.dumps({"equivalent": equivalent, "error": None}))


if __name__ == "__main__":
    main()
