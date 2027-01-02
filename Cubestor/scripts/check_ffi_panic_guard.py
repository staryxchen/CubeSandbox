#!/usr/bin/env python3
"""Static checker ensuring non-test `extern "C" fn` entries in Cubestor catch panics.

Scans `Cubestor/src/` and `Cubestor/plugins/` (or user-supplied paths) for all
non-test `extern "C" fn` definitions. Every managed entry point must either
invoke `catch_unwind` directly or delegate to a file-local `ffi_catch_*`
wrapper whose own definition invokes `catch_unwind`.

Async-signal-safe handlers explicitly listed in `EXEMPT_FUNCTIONS` (currently
`src/bin/cubestord.rs::on_term_signal`) are excluded.
"""

from __future__ import annotations

import pathlib
import re
import sys
from typing import Dict, List, Set, Tuple

# (relative_path_suffix, function_name): async-signal-safe handlers that must
# not invoke catch_unwind or allocate.
EXEMPT_FUNCTIONS: Set[Tuple[str, str]] = {
    ("src/bin/cubestord.rs", "on_term_signal"),
}

EXTERN_C_FN_RE = re.compile(
    r"\bextern\s+\"C\"\s+fn\s+([A-Za-z_][A-Za-z0-9_]*)\b"
)
FN_DEF_RE = re.compile(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)\b")
CATCH_UNWIND_RE = re.compile(r"\b(?:std::panic::|panic::)?catch_unwind\s*\(")
WRAPPER_CALL_RE = re.compile(r"\b(ffi_catch_[A-Za-z0-9_]*)\s*\(")
CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")


def strip_comments_and_strings(src: str) -> str:
    """Replace Rust comments and string/char literals with spaces, preserving newlines."""
    out: List[str] = []
    i = 0
    n = len(src)
    while i < n:
        ch = src[i]
        # Line comment
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            out.append("  ")
            i += 2
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        # Block comment (supports nesting in Rust)
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        # Raw string / byte raw string / C raw string: r#"..."#, br#"..."#, cr#"..."#
        if ch in ("r", "b", "c"):
            j = i
            if ch in ("b", "c") and j + 1 < n and src[j + 1] == "r":
                j += 1
            if src[j] == "r":
                k = j + 1
                while k < n and src[k] == "#":
                    k += 1
                if k < n and src[k] == '"':
                    hashes = k - (j + 1)
                    # Only treat as raw string if preceded by non-identifier char
                    if i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"):
                        end_delim = '"' + ("#" * hashes)
                        end_idx = src.find(end_delim, k + 1)
                        if end_idx == -1:
                            end_idx = n
                        else:
                            end_idx += len(end_delim)
                        for c in src[i:end_idx]:
                            out.append("\n" if c == "\n" else " ")
                        i = end_idx
                        continue
        # Normal / byte / C string literal: "...", b"...", c"..."
        if ch == '"' or (
            ch in ("b", "c")
            and i + 1 < n
            and src[i + 1] == '"'
            and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))
        ):
            # Keep "C" intact when immediately following `extern ` so EXTERN_C_FN_RE matches.
            if ch == '"' and src[i : i + 3] == '"C"':
                out.append('"C"')
                i += 3
                continue
            start = i
            if ch != '"':
                out.append(" ")
                i += 1
            out.append(" ")
            i += 1
            while i < n:
                if src[i] == "\\" and i + 1 < n:
                    out.append(" ")
                    out.append("\n" if src[i + 1] == "\n" else " ")
                    i += 2
                elif src[i] == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        # Char literal (avoid lifetimes like `'a`)
        if ch == "'":
            if i + 2 < n and src[i + 1] == "\\":
                end_q = src.find("'", i + 2)
                if end_q != -1 and end_q - i <= 12 and "\n" not in src[i:end_q]:
                    out.append(" " * (end_q - i + 1))
                    i = end_q + 1
                    continue
            elif i + 2 < n and src[i + 2] == "'" and src[i + 1] != "\n":
                out.append("   ")
                i += 3
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def find_matching_brace(text: str, open_idx: int) -> int:
    """Return index of matching '}' for '{' at `open_idx`, or -1 if unmatched."""
    depth = 0
    for idx in range(open_idx, len(text)):
        c = text[idx]
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return idx
    return -1


def mask_cfg_test_items(cleaned: str) -> str:
    """Replace `#[cfg(test)]` items (modules/functions/blocks) with spaces."""
    chars = list(cleaned)
    for match in CFG_TEST_RE.finditer(cleaned):
        pos = match.end()
        # Skip whitespace and any stacked attributes
        while pos < len(cleaned):
            while pos < len(cleaned) and cleaned[pos].isspace():
                pos += 1
            if pos < len(cleaned) and cleaned[pos] == "#":
                bracket = cleaned.find("]", pos)
                if bracket == -1:
                    break
                pos = bracket + 1
            else:
                break
        # Find the first '{' or ';' ending this item
        brace_idx = cleaned.find("{", pos)
        semi_idx = cleaned.find(";", pos)
        if brace_idx != -1 and (semi_idx == -1 or brace_idx < semi_idx):
            close_idx = find_matching_brace(cleaned, brace_idx)
            if close_idx != -1:
                for k in range(match.start(), close_idx + 1):
                    if chars[k] != "\n":
                        chars[k] = " "
        elif semi_idx != -1:
            for k in range(match.start(), semi_idx + 1):
                if chars[k] != "\n":
                    chars[k] = " "
    return "".join(chars)


def extract_function_body(cleaned: str, start_idx: int) -> Tuple[int, str] | None:
    """From after function name, find opening '{' of body (ignoring `;` declarations)."""
    n = len(cleaned)
    paren_depth = 0
    angle_depth = 0
    i = start_idx
    while i < n:
        c = cleaned[i]
        if c == "(":
            paren_depth += 1
        elif c == ")":
            paren_depth = max(0, paren_depth - 1)
        elif c == "<" and paren_depth == 0:
            angle_depth += 1
        elif c == ">" and paren_depth == 0 and angle_depth > 0:
            angle_depth -= 1
        elif paren_depth == 0 and angle_depth == 0:
            if c == ";":
                return None
            if c == "{":
                close_idx = find_matching_brace(cleaned, i)
                if close_idx == -1:
                    return None
                return (i, cleaned[i : close_idx + 1])
        i += 1
    return None


def find_verified_wrappers(cleaned: str) -> Set[str]:
    """Find `ffi_catch_*` helper functions in the file whose body calls `catch_unwind`."""
    verified: Set[str] = set()
    for m in FN_DEF_RE.finditer(cleaned):
        name = m.group(1)
        if not name.startswith("ffi_catch_"):
            continue
        body_info = extract_function_body(cleaned, m.end())
        if body_info is None:
            continue
        _, body = body_info
        if CATCH_UNWIND_RE.search(body):
            verified.add(name)
    return verified


def is_exempt(rel_path: str, fn_name: str) -> bool:
    norm = rel_path.replace("\\", "/")
    for suffix, exempt_fn in EXEMPT_FUNCTIONS:
        if fn_name == exempt_fn and (norm == suffix or norm.endswith("/" + suffix)):
            return True
    return False


def check_file(path: pathlib.Path, root: pathlib.Path) -> Tuple[int, List[str]]:
    """Check one Rust file. Returns (checked_count, list_of_errors)."""
    src = path.read_text(encoding="utf-8")
    cleaned = strip_comments_and_strings(src)
    non_test = mask_cfg_test_items(cleaned)
    verified_wrappers = find_verified_wrappers(non_test)

    try:
        rel_path = str(path.relative_to(root))
    except ValueError:
        rel_path = str(path)

    checked = 0
    errors: List[str] = []

    for m in EXTERN_C_FN_RE.finditer(non_test):
        fn_name = m.group(1)
        body_info = extract_function_body(non_test, m.end())
        if body_info is None:
            continue
        _, body = body_info
        line_no = src.count("\n", 0, m.start()) + 1

        if is_exempt(rel_path, fn_name):
            continue

        checked += 1
        if CATCH_UNWIND_RE.search(body):
            continue
        called_wrappers = set(WRAPPER_CALL_RE.findall(body))
        if called_wrappers & verified_wrappers:
            continue

        errors.append(
            f"{rel_path}:{line_no}: extern \"C\" fn `{fn_name}` is missing a "
            f"`catch_unwind` or verified `ffi_catch_*` panic guard"
        )

    return checked, errors


def collect_rs_files(targets: List[pathlib.Path]) -> List[pathlib.Path]:
    files: List[pathlib.Path] = []
    for target in targets:
        if target.is_file() and target.suffix == ".rs":
            files.append(target)
        elif target.is_dir():
            for p in sorted(target.rglob("*.rs")):
                if "target" in p.parts:
                    continue
                files.append(p)
    return files


def main(argv: List[str]) -> int:
    cubestor_root = pathlib.Path(__file__).resolve().parent.parent
    if argv:
        targets = [pathlib.Path(arg).resolve() for arg in argv]
    else:
        targets = [cubestor_root / "src", cubestor_root / "plugins"]

    rs_files = collect_rs_files(targets)
    total_checked = 0
    all_errors: List[str] = []

    for rs_file in rs_files:
        checked, errors = check_file(rs_file, cubestor_root)
        total_checked += checked
        all_errors.extend(errors)

    if all_errors:
        for err in all_errors:
            print(f"ERROR: {err}", file=sys.stderr)
        print(
            f"FAILED: {len(all_errors)} unprotected extern \"C\" function(s) "
            f"out of {total_checked} checked.",
            file=sys.stderr,
        )
        return 1

    if total_checked == 0:
        print("WARNING: no managed extern \"C\" functions found.", file=sys.stderr)
        return 1

    print(
        f"OK: verified {total_checked} managed extern \"C\" function(s) "
        f"across {len(rs_files)} Rust file(s)."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
