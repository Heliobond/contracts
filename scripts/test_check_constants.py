"""Unit tests for check_constants.py (#1128)."""

import sys
import textwrap
from pathlib import Path
from unittest.mock import patch

import pytest

# Add the scripts directory to sys.path so we can import the module directly.
sys.path.insert(0, str(Path(__file__).parent))
import check_constants  # noqa: E402


def _make_lib(tmp_path: Path, constants: dict[str, str]) -> Path:
    lines = [f"const {name}: i128 = {expr};\n" for name, expr in constants.items()]
    p = tmp_path / "lib.rs"
    p.write_text("".join(lines))
    return p


def _make_interface(tmp_path: Path, rows: list[tuple[str, int]]) -> Path:
    rows_md = "\n".join(f"| `{n}` | `{v}` | desc |" for n, v in rows)
    text = textwrap.dedent(f"""\
        # Interface
        <!-- CONSTANTS_TABLE_BEGIN -->
        | Constant | Value | Description |
        |---|---|---|
        {rows_md}
        <!-- CONSTANTS_TABLE_END -->
    """)
    p = tmp_path / "INTERFACE.md"
    p.write_text(text)
    return p


def test_matching_constants_pass(tmp_path: Path) -> None:
    lib = _make_lib(tmp_path, {"MAX_DEPOSIT": "1_000_000_000 * 10_000_000"})
    iface = _make_interface(tmp_path, [("MAX_DEPOSIT", 10_000_000_000_000_000)])

    with patch.object(check_constants, "LIB_RS", lib), \
         patch.object(check_constants, "INTERFACE_MD", iface):
        # Should not raise SystemExit
        check_constants.main()


def test_drifted_constant_fails(tmp_path: Path) -> None:
    lib = _make_lib(tmp_path, {"MAX_DEPOSIT": "1_000_000_000 * 10_000_000"})
    # Intentionally wrong value in the docs
    iface = _make_interface(tmp_path, [("MAX_DEPOSIT", 999)])

    with patch.object(check_constants, "LIB_RS", lib), \
         patch.object(check_constants, "INTERFACE_MD", iface):
        with pytest.raises(SystemExit) as exc_info:
            check_constants.main()
        assert exc_info.value.code == 1
