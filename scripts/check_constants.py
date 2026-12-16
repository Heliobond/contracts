#!/usr/bin/env python3
"""Verify that InvestmentVault constants in lib.rs match INTERFACE.md (#1128).

The script parses the CONSTANTS_TABLE_BEGIN … CONSTANTS_TABLE_END block in
INTERFACE.md, then extracts the matching `const <NAME>: i128 = …;` lines from
investment_vault/src/lib.rs, evaluates them as Python expressions (Rust integer
literals use the same digit-separator syntax as Python 3), and compares values.

Exit code 0 when all constants match; non-zero (with a diff printed) on any
mismatch or missing entry.
"""

import ast
import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).parent.parent
LIB_RS = REPO_ROOT / "investment_vault" / "src" / "lib.rs"
INTERFACE_MD = REPO_ROOT / "INTERFACE.md"

# ── Parse INTERFACE.md ────────────────────────────────────────────────────────

def parse_interface_constants(path: Path) -> dict[str, int]:
    """Extract constants from the CONSTANTS_TABLE block in INTERFACE.md."""
    text = path.read_text()
    block_match = re.search(
        r"<!-- CONSTANTS_TABLE_BEGIN -->(.*?)<!-- CONSTANTS_TABLE_END -->",
        text,
        re.DOTALL,
    )
    if not block_match:
        sys.exit(f"ERROR: CONSTANTS_TABLE_BEGIN/END block not found in {path}")

    constants: dict[str, int] = {}
    # Match markdown table rows: | `NAME` | value | description |
    for row in re.finditer(
        r"\|\s*`(\w+)`\s*\|\s*`?(-?\d+)`?\s*\|",
        block_match.group(1),
    ):
        name, value = row.group(1), row.group(2)
        constants[name] = int(value)
    return constants


# ── Parse investment_vault/src/lib.rs ─────────────────────────────────────────

def evaluate_rust_expr(expr: str) -> int:
    """Evaluate a Rust i128 literal expression (supports `_` separators and `*`)."""
    # Rust uses `_` as a digit separator; Python 3 supports the same syntax.
    # We only allow digits, underscores, `*`, and whitespace to be safe.
    sanitized = re.sub(r"[^\d_\*\s]", "", expr).strip()
    if not sanitized:
        raise ValueError(f"Cannot evaluate: {expr!r}")
    # ast.literal_eval cannot handle binary expressions; use a restricted eval.
    # The sanitized string contains only digits, underscores, `*`, and spaces.
    return eval(sanitized, {"__builtins__": {}})  # noqa: S307


def parse_lib_constants(path: Path, names: set[str]) -> dict[str, int]:
    """Extract the requested const i128 values from lib.rs."""
    text = path.read_text()
    constants: dict[str, int] = {}
    for name in names:
        pattern = rf"const {re.escape(name)}\s*:\s*i128\s*=\s*([^;]+);"
        m = re.search(pattern, text)
        if not m:
            sys.exit(f"ERROR: const {name}: i128 not found in {path}")
        try:
            constants[name] = evaluate_rust_expr(m.group(1))
        except Exception as exc:
            sys.exit(f"ERROR: could not evaluate {name} = {m.group(1)!r}: {exc}")
    return constants


# ── Compare ───────────────────────────────────────────────────────────────────

def main() -> None:
    documented = parse_interface_constants(INTERFACE_MD)
    if not documented:
        sys.exit("ERROR: no constants found in INTERFACE.md CONSTANTS_TABLE block")

    actual = parse_lib_constants(LIB_RS, set(documented))

    failures: list[str] = []
    for name, doc_val in sorted(documented.items()):
        code_val = actual[name]
        if doc_val != code_val:
            failures.append(
                f"  {name}: INTERFACE.md={doc_val}  lib.rs={code_val}"
            )

    if failures:
        print("FAIL: constants in INTERFACE.md do not match investment_vault/src/lib.rs:")
        for f in failures:
            print(f)
        print(
            "\nUpdate INTERFACE.md (or lib.rs) so the values agree, "
            "then re-run this check."
        )
        sys.exit(1)

    print(f"OK: {len(documented)} constant(s) verified — INTERFACE.md matches lib.rs")


if __name__ == "__main__":
    main()
