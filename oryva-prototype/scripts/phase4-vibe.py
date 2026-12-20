"""Linux offline My Vibe A/B. Compare unclocked ALSA null with clocked CPAL.

Requires Weston GL, PipeWire with ALSA plugin, psutil. No microphone or
system output recording: capture only a temporary named virtual sink.
"""
import argparse
import array
import contextlib
import math
import os
from pathlib import Path
import psutil
import re
import subprocess as sp
import tempfile
import time
import wave


ROOT = Path(__file__).resolve().parents[1]


@contextlib.contextmanager
def worker(command, **kwargs):
    with sp.Popen(command, **kwargs) as proc:
        try:
            yield proc
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except sp.TimeoutExpired:
                proc.kill()


def threads(process):
    values = {}
    for t in process.threads():
        try:
            name = Path(f"/proc/{process.pid}/task/{t.id}/comm").read_text().strip()
        except FileNotFoundError:
            continue
        values[t.id] = (name, t.user_time + t.system_time)
    return values


def measure(folder, mode, env, seconds, run=""):
    label = mode + run
    log = folder / f"{label}.log"
    options = dict(env, ORYVA_SLINT_DATA_DIR=str(folder / label),
                   ORYVA_UI_DURATION_MS=str((seconds + 6) * 1000),
                   ALSA_CONFIG_PATH=str(folder / f"{mode}.conf"),
                   ORYVA_UI_SCENARIO="idle" if mode == "idle" else env["ORYVA_UI_SCENARIO"])
    with log.open("w") as stream, worker(
        [ROOT / "target/release/oryva-native"], env=options, stdout=stream, stderr=sp.STDOUT
    ) as app:
        proc = psutil.Process(app.pid)
        time.sleep(3)
        before = threads(proc)
        start = time.monotonic()
        proc.cpu_percent()
        memory = []
        with (folder / f"{label}.tsv").open("w") as trace:
            print("seconds\trss\tpss\tuss", file=trace)
            interval = 1 if seconds > 60 else .2
            while time.monotonic() - start < seconds:
                time.sleep(interval)
                m = proc.memory_full_info()
                memory.append((m.rss, m.pss, m.uss))
                print(round(time.monotonic() - start, 3), *memory[-1], sep="\t", file=trace, flush=True)
        total = proc.cpu_percent()
        elapsed = time.monotonic() - start
        cpu = {}
        for tid, (name, t) in threads(proc).items():
            if tid in before:
                cpu[name] = cpu.get(name, 0) + 100 * (t - before[tid][1]) / elapsed
        if app.wait(timeout=15):
            raise RuntimeError(log.read_text()[-1500:])
    text = log.read_text()
    if mode != "idle" and ("stage=first_pcm" not in text or "cpal_alsa_out" not in cpu):
        raise RuntimeError(f"Missing native PCM callback: {log}")
    print(label, "CPU", total, "CPAL", round(cpu.get("cpal_alsa_out", 0), 2),
          "Vibe", round(cpu.get("oryva-vibe-rende", 0), 2),
          "peak RSS/PSS/USS MiB", [round(max(col)/2**20, 1) for col in zip(*memory)],
          re.search(r"FRAME_STATS label=scenario-final .*", text)[0], flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--soak", action="store_true", help="three sequential 30 minute clocked playback runs")
    parser.add_argument("--paced-only", action="store_true", help="omit unclocked diagnostics")
    parser.add_argument("--background", action="store_true", help="simulate focus loss during playback")
    args = parser.parse_args()
    soak = args.soak
    seconds = 1800 if soak else 6
    folder = Path(tempfile.mkdtemp(prefix="oryva-vibe-"))
    print(folder, flush=True)
    name = f"oryva_test_{os.getpid()}"
    assets = ROOT / "oryva-ui/assets"
    env = dict(PATH=os.environ["PATH"], HOME=str(folder), XDG_RUNTIME_DIR=str(folder),
               PIPEWIRE_RUNTIME_DIR=os.environ["XDG_RUNTIME_DIR"], WAYLAND_DISPLAY="bench",
               ORYVA_UI_SCENARIO="background-playback" if args.background else "vibe-playback",
               ORYVA_UI_WINDOW_SIZE="1200x780", ORYVA_UI_OFFLINE="1", ORYVA_UI_PROFILE="1",
               ORYVA_PLAYBACK_DEBUG="1", ORYVA_UI_ASSETS=str(assets),
               ORYVA_UI_HOME_SNAPSHOT=str(assets / "home-fixture"), ORYVA_UI_AUDIO_FILE=str(folder / "tone.wav"))
    with wave.open(env["ORYVA_UI_AUDIO_FILE"], "wb") as wav:
        wav.setparams((2, 2, 48000, 0, "NONE", "NONE"))
        tone = array.array("h", (int(4096 * math.sin(math.tau * 110 * (i//2) / 48000)) for i in range(96000)))
        for _ in range(seconds + 14):
            wav.writeframesraw(tone.tobytes())
    for mode in ("idle", "null"):
        (folder / f"{mode}.conf").write_text("pcm.!default { type null }\n")
    (folder / "paced.conf").write_text(f'pcm.!default {{ type pipewire playback_node "{name}" }}\n')
    with (folder / "weston.log").open("w") as log, worker(
        ["weston", "-B", "headless", "--renderer=gl", "--socket=bench",
         "--width=1600", "--height=1000", "--idle-time=0"], env=env, stderr=log
    ), worker(["pw-cli"], stdin=sp.PIPE, stdout=sp.DEVNULL, text=True) as node:
        node.stdin.write("create-node adapter { factory.name=support.null-audio-sink "
                         f"node.name={name} media.class=Audio/Sink audio.position=[ FL FR ] priority.session=1 }}\n")
        node.stdin.flush()
        for _ in range(50):
            if (folder / "bench").is_socket() and name in sp.check_output(["pw-cli", "ls", "Node"], text=True):
                break
            time.sleep(.1)
        else:
            raise RuntimeError("Missing Weston socket or virtual output")
        if not soak and not args.paced_only:
            measure(folder, "idle", env, seconds)
            measure(folder, "null", env, seconds)
        for i in range(3 if soak else 1):
            check_monitor(folder, name, env, seconds, f"-{i+1}" if soak else "")
    (folder / "tone.wav").unlink()


def check_monitor(folder, name, env, seconds, run):
    with tempfile.TemporaryFile() as raw, worker([
            "pw-record", "--target", name, "-P", "{ stream.capture.sink=true node.dont-fallback=true }",
            "--raw", "--format", "s16", "--channels", "2", "--rate", "48000", "-"
    ], stdout=raw) as recorder:
        measure(folder, "paced", env, seconds, run)
        recorder.terminate()
        recorder.wait(timeout=3)
        raw.seek(0)
        # Downsample the synthetic 110 Hz tone to 1 kHz to bound analysis cost.
        basis = [complex(math.cos(math.tau * .11 * i), math.sin(math.tau * .11 * i))
                 for i in range(1000)]
        matches = 0
        while len(data := raw.read(48000 * 4)) == 48000 * 4:
            block = array.array("h", data)[::96]
            amplitude = abs(sum(x * z for x, z in zip(block, basis))) / 500
            matches += amplitude > 100
        print("110 Hz monitor blocks (1 s):", matches, flush=True)
        if matches < seconds:
            raise RuntimeError("Virtual output did not reproduce the test tone")


if __name__ == "__main__":
    main()
