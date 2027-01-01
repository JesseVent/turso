#!/usr/bin/env python3
"""Tests for diff.sh. Run from any directory: python3 <thisfile>."""

import os
import subprocess
import tempfile
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "diff.sh"


def run_diff(sqlite_prints, turso_prints):
    """Runs diff.sh with a sqlite3 and a cargo that print the given text."""
    with tempfile.TemporaryDirectory() as tmp:
        for name, text in (("sqlite3", sqlite_prints), ("cargo", turso_prints)):
            stub = Path(tmp, name)
            stub.write_text(f"#!/bin/sh\ncat > /dev/null < /dev/null\necho '{text}'\n")
            stub.chmod(0o755)
        env = {**os.environ, "PATH": f"{tmp}:{os.environ['PATH']}"}
        return subprocess.run([SCRIPT, "SELECT 1;"], env=env, capture_output=True, text=True, check=False)


def test_same_output_exits_with_0():
    """Equal results print PASS and exit with status 0."""
    result = run_diff("1", "1")
    assert result.stdout.startswith("PASS"), result
    assert result.returncode == 0, result


def test_different_output_exits_with_1():
    """Different results print FAIL and exit with status 1."""
    result = run_diff("1", "2")
    assert result.stdout.startswith("FAIL"), result
    assert result.returncode == 1, result


if __name__ == "__main__":
    for name, test in list(globals().items()):
        if name.startswith("test_"):
            test()
            print(f"ok {name}")
