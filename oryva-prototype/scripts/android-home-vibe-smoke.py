"""SM-A175F, 1080x2340 at 421 dpi. Dark Home at the top, no active chips.

Run once per app. Use --archive BUILD to keep private, labelled frames under
~/Pictures/Oryva/Home. Use --replay DIRECTORY to check the saved images
offline. Do not select preferences or trigger playback. Requires Pillow.
"""
import argparse
import datetime
import io
from pathlib import Path
import re
import subprocess
import time

from PIL import Image, ImageChops, ImageStat


def adb(*command):
    if args.replay:
        raise RuntimeError("Device input disabled during replay")
    return subprocess.check_output(["adb", "-e" if args.emulator else "-d", *map(str, command)])


def foreground():
    focus = next(line for line in adb("shell", "dumpsys", "window").splitlines()
                 if b"mCurrentFocus=" in line)
    for pkg in ("com.therikky.lane.preview", "com.therikky.lane", "app.oryva.nativepreview",
                "app.oryva.nativepreview.fixture"):
        if (pkg + "/").encode() in focus:
            return pkg
    return None


def check_focus():
    if not package or foreground() != package:
        raise RuntimeError("Expected the same Oryva app in foreground")


def capture(label):
    name = label.replace(" ", "-") + ".png"
    if args.replay:
        return Image.open(args.replay / name)
    check_focus()
    data = adb("exec-out", "screencap", "-p")
    if archive:
        path = archive / name
        if not path.exists():
            path.write_bytes(data)
            path.chmod(0o600)
            with (archive / "index.tsv").open("a") as index:
                print(package, label, path.name, sep="\t", file=index)
    return Image.open(io.BytesIO(data))


def sheet_visible(label, grid=None):
    with capture(label) as image:
        if image.size != (1080, 2340):
            raise RuntimeError("Unexpected display size")
        if label == "home":
            # A cold start can still be restoring the session. Don't send
            # coordinates to a login screen or a scrolled feed.
            sliders = image.crop((514, 757, 566, 810)).convert("L")
            title = image.crop((300, 608, 780, 716)).convert("L")
            if not (150 < sum(sliders.histogram()[171:]) < 1600
                    and sum(title.histogram()[171:]) > 2000):
                raise RuntimeError("Expected My Vibe title and settings icon at top of Home")
        if grid is not None:
            grid.append(image.crop((100, 610, 970, 1780)).convert("RGB"))
        if label == "open language picker":
            # German flag in the first column.
            red, green, blue = image.getpixel((158, 690))[:3]
            if red < 130 or green > 100 or blue > 100:
                raise RuntimeError("First language tile missing")
        # Sample the four mood circles, allowing for renderer and inset differences.
        for x, target in zip((159, 411, 669, 921),
                             ((255, 71, 78), (255, 178, 44), (158, 181, 177), (114, 101, 246))):
            if not any(max(abs(a - b) for a, b in zip(image.getpixel((x, y)), target)) < 45
                       for y in range(1750, 1960, 10)):
                return False
        return True


def step(label, expected, *gesture, grid=None):
    if not args.replay:
        check_focus()
        adb("shell", "input", *gesture)
        time.sleep(0.65)  # Let opening/closing and elastic return animations settle.
    if sheet_visible(label, grid) != expected:
        raise RuntimeError(f"{label}: expected sheet {'open' if expected else 'closed'}")
    print("PASS", label)


def open_sheet():
    step("open settings", True, "tap", 540, 784)


def check_language_picker():
    grid = []
    step("open language picker", False, "tap", 636, 2188, grid=grid)
    step("scroll languages", False, "swipe", 514, 1570, 514, 750, 450, grid=grid)
    if max(ImageStat.Stat(ImageChops.difference(*grid)).mean) < 5:
        raise RuntimeError("Language grid did not move")
    step("close language picker", True, "tap", 956, 444)


def background_and_resume():
    check_focus()
    adb("shell", "input", "keyevent", "BACK")
    time.sleep(0.65)
    if foreground() == package:
        raise RuntimeError("Android Back did not minimize Home")
    activity = ("android.app.NativeActivity" if package.startswith("app.oryva.nativepreview")
                else "com.therikky.lane.MainActivity")
    adb("shell", "am", "start", "-W", "-n", f"{package}/{activity}")
    time.sleep(0.65)
    check_focus()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--archive", metavar="BUILD")
    mode.add_argument("--replay", type=Path, metavar="DIRECTORY")
    parser.add_argument("--emulator", action="store_true")
    args = parser.parse_args()
    if not args.replay:
        package = foreground()
        check_focus()
    archive = None
    if args.archive:
        if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]*", args.archive):
            parser.error("Use a build name, not a path")
        base = (Path.home() / "Pictures/Oryva/Home").resolve()
        archive = base / datetime.date.today().isoformat() / f"{package}-{args.archive}"
        if Path(__file__).resolve().parents[2] in archive.resolve().parents:
            parser.error("Captures must stay outside the repository")
        archive.mkdir(mode=0o700, parents=True, exist_ok=True)
        print(archive)
    if sheet_visible("home"):
        raise RuntimeError("Close settings first")
    open_sheet()
    step("short slow drag returns", True, "swipe", 498, 1690, 498, 1870, 550)
    step("drag from content", False, "swipe", 498, 1690, 498, 2180, 320)
    open_sheet()
    step("short fast flick", False, "swipe", 540, 1190, 540, 1430, 85)
    open_sheet()
    step("tap outside", False, "tap", 300, 930)
    open_sheet()
    check_language_picker()
    if not args.replay:
        background_and_resume()
    if not sheet_visible("resume"):
        raise RuntimeError("Sheet lost on resume")
    print("PASS saved resume frame" if args.replay else "PASS Android Back and resume")
    step("dismiss after resume", False, "tap", 300, 930)
