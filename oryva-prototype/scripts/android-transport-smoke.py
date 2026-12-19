#!/usr/bin/env python3
"""SM-A175F 421 dpi, fresh --fixture APK only. Plays a short synthetic WAV."""
import re
import subprocess
import time

PACKAGE = "app.oryva.nativepreview.fixture"


def shell(*args):
    return subprocess.check_output(["adb", "shell", *args], text=True)


def foreground():
    if PACKAGE + "/" not in shell("dumpsys window | grep mCurrentFocus"):
        raise RuntimeError("Fixture not foreground; refusing to send input")


def tap(x, y):
    foreground()
    shell("input", "tap", str(x), str(y))
    time.sleep(0.7)


def session():
    # Never print metadata or identifiers belonging to other applications.
    for block in shell("dumpsys", "media_session").split("SUMMARY:")[1:]:
        if block.startswith(" package=" + PACKAGE + ","):
            return block
    return ""


def expect(state, title):
    start = time.monotonic()
    deadline = start + 10
    while time.monotonic() < deadline:
        block = session()
        if "state=" + state + "(" in block and title in block:
            match = re.search(r"\bposition=(\d+)", block)
            print(state, title, "position_ms:", match[1] if match else "?",
                  "observation_ms:", round((time.monotonic() - start) * 1000))
            return
        time.sleep(0.15)
    raise RuntimeError("Fixture never reached " + state + " / " + title)


def dispatch(key):
    foreground()
    # Global media keys follow the audio stack, not necessarily the top Activity.
    target = shell("dumpsys media_session | grep 'Media button session is'")
    if PACKAGE not in target:
        raise RuntimeError("Fixture doesn't own media buttons")
    shell("cmd", "media_session", "dispatch", key)


if __name__ == "__main__":
    if "1080x2340" not in shell("wm", "size") or not shell("wm", "density").strip().endswith("421"):
        raise RuntimeError("Expected 1080x2340 at 421 dpi")
    shell("am", "start", "-W", "-n", PACKAGE + "/android.app.NativeActivity")
    time.sleep(1.5)
    try:
        tap(675, 2220)  # library
        tap(175, 434)   # likes
        tap(370, 1685)  # first track below tag filters
        expect("PLAYING", "synthetic test track")
        dispatch("pause")
        expect("PAUSED", "synthetic test track")
        dispatch("play")
        expect("PLAYING", "synthetic test track")
        dispatch("next")
        expect("PLAYING", "Fixture Track 0002")
        dispatch("previous")
        expect("PLAYING", "synthetic test track")
        dispatch("pause")
        expect("PAUSED", "synthetic test track")
        tap(675, 2220)
    except Exception:
        shell("am", "force-stop", "--user", "0", PACKAGE)
        raise
