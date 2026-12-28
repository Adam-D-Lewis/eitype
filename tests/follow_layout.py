"""Checks that an open connection notices what the EI server does between two calls.

Run by python_follows_a_layout_switch in close.rs, against its fake EI server:
follow_layout.py SOCKET
"""

import faulthandler
import os
import sys
import threading
import time
from pathlib import Path

from eitype import EiType, EiTypeConfig

path = sys.argv[1]
# The server writes every key here: its code when pressed, and 128 more when released.
keys = Path(path).with_name("keys")
Y, Z, SHIFT, F1, F2 = 21, 44, 42, 59, 60


def taps(*codes):
    return b"".join(bytes([code, code + 128]) for code in codes)


def press(name, code):
    """Press a key that makes the server do something, and wait until it has."""
    typer.press_key(name)
    while code + 128 not in keys.read_bytes():
        time.sleep(0.001)


def desktop_answers(answer):
    (keys.with_name("new-answer")).write_text(answer + "\n")
    (keys.with_name("new-answer")).rename(keys.with_name("answer"))


ticks = 0


def tick():
    global ticks
    while True:
        time.sleep(0.01)
        ticks += 1


faulthandler.dump_traceback_later(30, exit=True)
threading.Thread(target=tick, daemon=True).start()

# The server doesn't report the active layout at first, so eitype asks the desktop: this
# program stands in for the one that asks KDE.
program = keys.with_name("qdbus6")
program.write_text(
    '#!/bin/sh\ncd "${0%/*}"\nread answer then < answer\n'
    "[ $answer = never ] && exec /bin/sleep 30\n"
    '[ "$then" ] && echo $then > answer\necho $answer\n'
)
program.chmod(0o755)
os.environ.update(XDG_CURRENT_DESKTOP="KDE", PATH=str(program.parent))
desktop_answers("0")
typer = EiType.connect_socket(path, EiTypeConfig(layout="us,de", delay_ms=5))

# A switch from US to German, where z and y have changed places.
typer.type_text("z")
desktop_answers("1")
typer.type_text("z")

# If the desktop never answers, other threads run while this one waits for it, also while
# a modifier is held. Then the last known layout is used.
typer.hold_modifier("shift")
# From the start, and in the middle. An answer is used for 10 times as long as it took to
# get, so this text is long enough for a slow computer to ask again before it ends.
LONG = 300
for answer, text in (("never", "z"), ("1 never", "z" * LONG)):
    desktop_answers(answer)
    ticks_before = ticks
    typer.type_text(text)
    assert ticks > ticks_before + 20, f"no other thread ran meanwhile ({answer})"
typer.release_modifiers()
desktop_answers("0")
typer.type_text("z")

# F1 makes the server report the switch to German.
press("F1", F1)
typer.type_text("z")

# F2 pauses the keyboard. The server would drop what is typed then, so it's an error,
# after giving the server time to resume. Other threads run meanwhile.
press("F2", F2)
for call in (
    lambda: typer.type_text("z"),
    lambda: typer.press_key("z"),
    lambda: typer.hold_modifier("shift"),
):
    start, ticks_before = time.monotonic(), ticks
    try:
        call()
    except RuntimeError as e:
        assert "paused" in str(e), e
    else:
        raise AssertionError("no error while the keyboard is paused")
    waited = time.monotonic() - start
    assert 2.5 < waited < 10, f"gave up after {waited:.1f} s"
    assert ticks > ticks_before + 20, "the other thread didn't run meanwhile"

typer.close()
expected = taps(Z, Y) + bytes([SHIFT]) + taps(Y) * (1 + LONG) + bytes([SHIFT + 128])
expected += taps(Z, F1, Y, F2)
assert keys.read_bytes() == expected, list(keys.read_bytes())
