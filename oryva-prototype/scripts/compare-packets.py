"""Offline check: compare an audit_packet_fixtures --nocapture trace with ffprobe.

Run the ignored test with ORYVA_PACKET_TRACE=1, ORYVA_PACKET_FIXTURES=<folder>
and a test sink. Pass the captured stderr log and fixture folder to this script.
"""
import json
import re
import subprocess
import sys
from fractions import Fraction
from pathlib import Path


def reference(path, hashes):
    args = ["ffprobe", "-v", "error", "-select_streams", "a:0", "-show_packets",
            "-show_streams", "-show_data_hash", "sha256", "-of", "json"]
    if path.suffix == ".wav":
        args += ["-max_size", "4608"]  # Match the 1152-frame stereo s16 test packets.
    result = json.loads(subprocess.check_output([*args, path]))
    packets = result["packets"]
    stream = result["streams"][0]
    assert hashes == [p["data_hash"].split(":")[1] for p in packets], path
    rate = int(stream["sample_rate"])
    tick = Fraction(stream["time_base"]) * rate
    bits = frames = Fraction(0)
    for i, packet in enumerate(packets):
        trims = packet.get("side_data_list", [])
        start = sum(t.get("skip_samples", 0) for t in trims)
        end = sum(t.get("discard_padding", 0) for t in trims)
        coded = int(packet["duration"]) * tick
        # MP4/WebM final timestamps may already be clipped. The reference Opus
        # packets are 20 ms, AAC-LC access units are 1024 samples.
        if stream["codec_name"] == "opus":
            coded = rate // 50
        elif stream["codec_name"] == "aac":
            coded = 1024
        elif stream["codec_name"] == "vorbis":
            if not i:  # overlap setup, no output samples
                continue
            if i + 1 < len(packets):
                coded = (int(packets[i+1]["pts"]) - int(packet["pts"])) * tick
        used = coded - start - end
        assert 0 <= used <= coded and coded > 0
        bits += Fraction(int(packet["size"]) * 8 * used, coded)
        frames += used
    return float(bits * rate / frames), float(frames / rate)


def main(trace, root):
    checked = 0
    failed = []
    for line in Path(trace).read_text().splitlines():
        if line.startswith("FIXTURE "):
            hashes = []
        elif line.startswith("PACKET "):
            hashes.append(line.split()[-1])
        elif line.startswith("AUDIT "):
            name, actual = re.match(r"AUDIT (\S+) avg=(\d+)", line).groups()
            expected, seconds = reference(Path(root) / name, hashes)
            delta = abs(int(actual) / expected - 1) * 100
            print(f"{name} {len(hashes)} packets {seconds:.6f}s "
                  f"ffprobe={expected:.3f} player={actual} diff={delta:.5f}%")
            if delta > 1:
                failed.append(name)
            checked += 1
    assert checked == 8 and not failed, (checked, failed)


if __name__ == "__main__":
    main(*sys.argv[1:])
