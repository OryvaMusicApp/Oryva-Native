#!/usr/bin/env python3
"""Foreground Library → Home → Library benchmark on the audit SM-A175F.

Start on the Library grid with playback paused. No cold start, data resets,
animation changes, or recording of screen content. Keep traces outside git.
"""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import time
import uuid


def shell(*args):
    return subprocess.check_output(["adb", "shell", *args], text=True).strip()


def check_foreground(package):
    focus = shell("dumpsys window | grep mCurrentFocus")
    if " u0 " + package + "/" not in focus:
        raise RuntimeError("Unexpected foreground window; aborting navigation")


def memory(package):
    # Main process only: WebView renderers have independent PIDs and lifetimes.
    pid = shell("pidof", "-s", package)
    stats = shell("dumpsys", "meminfo", pid)
    total = re.search(r"^\s*TOTAL\s+(\d+)\s+(\d+)\s+(\d+)\s+", stats, re.M)
    rss = re.search(r"TOTAL RSS:\s*(\d+)", stats)
    if not (total and rss):
        raise RuntimeError("Unrecognized dumpsys meminfo format")
    return dict(pid=int(pid), pss_kib=int(total[1]), rss_kib=int(rss[1]),
                uss_kib=int(total[2]) + int(total[3]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", choices=["com.therikky.lane", "app.oryva.nativepreview",
                                            "app.oryva.nativepreview.fixture"])
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    package = args.package
    directory = args.directory.resolve()
    if Path(__file__).resolve().parents[2] in [directory, *directory.parents]:
        parser.error("Choose a private directory outside the repository")
    device = {key: shell("getprop", key) for key in
              ("ro.product.model", "ro.build.version.sdk", "persist.sys.locale")}
    device["scale"] = shell("settings", "get", "system", "font_scale")
    device["size"] = shell("wm", "size")
    device["density"] = shell("wm", "density")
    if (device["ro.product.model"] != "SM-A175F" or not device["size"].endswith("1080x2340")
            or not device["density"].endswith("421")):
        parser.error("Coordinates require SM-A175F at 1080x2340 and 421 dpi")
    check_foreground(package)
    os.umask(0o077)
    directory.mkdir(parents=True, exist_ok=True)
    name = package + "-" + uuid.uuid4().hex[:12]
    remote = "/data/misc/perfetto-traces/" + name + ".pftrace"
    result = dict(package=package, device=device, before=memory(package))
    config = b"""
    buffers { size_kb: 32768 fill_policy: RING_BUFFER }
    duration_ms: 16000
    data_sources { config { name: "android.surfaceflinger.frametimeline" } }
    data_sources { config { name: "linux.process_stats"
        process_stats_config { scan_all_processes_on_start: true } } }
    data_sources { config { name: "linux.ftrace" ftrace_config {
        ftrace_events: "sched/sched_switch" atrace_categories: "gfx"
        atrace_categories: "view" } } }
    """
    try:
        with subprocess.Popen(["adb", "shell", "perfetto", "--txt", "-c", "-", "-o", remote],
                              stdin=subprocess.PIPE) as trace:
            trace.stdin.write(config)
            trace.stdin.close()
            start = time.monotonic()
            taps = []
            for idx, x in enumerate([135, 675] * 3):
                time.sleep(max(0, start + 2 + idx * 2 - time.monotonic()))
                check_foreground(package)
                taps.append(round((time.monotonic() - start) * 1000))
                shell("input", "tap", str(x), "2220")
            if trace.wait(timeout=25):
                raise RuntimeError("Perfetto capture failed")
        check_foreground(package)
        result.update(after=memory(package), host_tap_ms=taps)
        if result["before"]["pid"] != result["after"]["pid"]:
            raise RuntimeError("Main PID changed during capture")
        subprocess.run(["adb", "pull", remote, str(directory / (name + ".pftrace"))], check=True)
        data = json.dumps(result, indent=2)
        (directory / (name + ".json")).write_text(data + "\n")
        print(data)
    finally:
        shell("rm", "-f", remote)


if __name__ == "__main__":
    main()
