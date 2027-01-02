"""``set_protected_content_reads`` and ``XA11Y_PROTECTED_CONTENT_READS``.

Every case runs in a process of its own: the setting is process-wide, and the
variable is read once at import.
"""

from __future__ import annotations

import os
import subprocess
import sys

import pytest

SHOW = "print(xa11y.get_protected_content_reads())"


def _run(code: str, env_value: str | None = None) -> subprocess.CompletedProcess:
    env = dict(os.environ)
    env.pop("XA11Y_PROTECTED_CONTENT_READS", None)
    if env_value is not None:
        env["XA11Y_PROTECTED_CONTENT_READS"] = env_value
    return subprocess.run(
        [sys.executable, "-c", f"import xa11y; {code}"],
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )


@pytest.mark.parametrize(
    ("env_value", "code", "expected"),
    [
        (None, SHOW, "True"),
        ("1", SHOW, "True"),
        ("0", SHOW, "False"),
        ("false", SHOW, "False"),
        (None, f"xa11y.set_protected_content_reads(False); {SHOW}", "False"),
        ("1", f"xa11y.set_protected_content_reads(False); {SHOW}", "False"),
        # Code cannot turn back on what the environment turned off.
        ("0", f"xa11y.set_protected_content_reads(True); {SHOW}", "False"),
        (
            None,
            "xa11y.set_protected_content_reads(False); "
            f"xa11y.set_protected_content_reads(True); {SHOW}",
            "True",
        ),
    ],
)
def test_either_side_turns_reads_off(env_value, code, expected):
    result = _run(code, env_value)
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == expected


def test_an_invalid_variable_fails_the_import():
    result = _run("pass", "nope")
    assert result.returncode != 0
    assert "XA11Y_PROTECTED_CONTENT_READS" in result.stderr


def test_the_argument_must_be_a_bool():
    result = _run("xa11y.set_protected_content_reads('no')")
    assert result.returncode != 0
    assert "TypeError" in result.stderr
