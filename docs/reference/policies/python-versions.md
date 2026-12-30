# Python versions

fermut supports the same Python versions that the underlying
`ty` / `ruff_python_parser` support. As of writing: **Python ≥ 3.10**.

What fermut's CI runs on each version:

| Python | In CI |
|---|---|
| 3.12 | The full end-to-end suite, on every PR |
| 3.14 | The coverage end-to-end tests, because coverage.py works differently there ([why](../cli/coverage.md#python-314)) |
| 3.10, 3.11, 3.13 | Supported, with no end-to-end job |

Dropping a Python version is treated as a breaking change and
follows the standard minor-bump rule. See
**[Versioning](versioning.md)**.

When a Python version reaches end-of-life upstream, we usually drop
it in the *following* minor release, not immediately — gives
projects on the last-supported version time to upgrade.
