#!/usr/bin/env python3
"""Offline 1.8.x or 2.0.0 rollback + 2.0.1 candidate preflight. Never runs installers.

Python 3.11+, PyYAML, cryptography. Each directory has the three unmodified
electron-updater feeds, assets, and detached desktop.sha256.sig (hex Ed25519
signature over the ASCII SHA-256 hex of the canonical feed inventory below).
The inventory is an additional staging check, not an Electron wire change.
"""
import argparse
import base64
import hashlib
import json
import plistlib
import re
import tempfile
import zipfile
from pathlib import Path

import yaml
from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey


FEEDS = {
    "latest.yml": ("Oryva-Setup-{}.exe",),
    "latest-mac.yml": ("Oryva-{}-x64.zip", "Oryva-{}-arm64.zip"),
    "latest-linux.yml": ("Oryva-{}-x86_64.AppImage", "oryva_{}_amd64.deb", "oryva-{}.x86_64.rpm"),
}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def read_small(path, limit=65536):
    require(not path.is_symlink() and path.is_file(), f"expected regular file: {path.name}")
    with path.open("rb") as stream:
        data = stream.read(limit + 1)
    require(0 < len(data) <= limit, f"invalid length: {path.name}")
    return data


def inventory(feeds):
    hashes = {name: hashlib.sha256(data).hexdigest() for name, data in feeds.items()}
    encoded = json.dumps(hashes, sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(encoded).hexdigest().encode("ascii")


def check_mac(path, version):
    prefix = "lane.app/Contents/" if version.startswith("1.") else "Oryva.app/Contents/"
    with zipfile.ZipFile(path) as archive:
        with archive.open(prefix + "Info.plist") as stream:
            data = stream.read(1024 * 1024 + 1)
        require(len(data) <= 1024 * 1024, "oversize Info.plist")
        info = plistlib.loads(data)
        require(info["CFBundleIdentifier"] == "com.therikky.lane"
                and info["CFBundleShortVersionString"] == version, "wrong application or version")
        require(info["CFBundleExecutable"] == ("lane" if version.startswith("1.") else "oryva-native"),
                "wrong executable")
        exe = prefix + "MacOS/" + info["CFBundleExecutable"]
        with archive.open(exe) as binary:
            arch = "0c000001" if path.name.endswith("-arm64.zip") else "07000001"
            require(binary.read(8).hex() == "cffaedfe" + arch, "wrong Mach-O architecture")


def check(root, key, rollback):
    feeds = {name: read_small(root / name) for name in FEEDS}
    signature = bytes.fromhex(read_small(root / "desktop.sha256.sig", 256).decode("ascii"))
    key.verify(signature, inventory(feeds))
    version = None
    for name, raw in feeds.items():
        feed = yaml.safe_load(raw)
        if version is None:
            version = feed["version"]
            require(re.fullmatch(r"1\.8\.(0|[1-9]\d*)|2\.0\.0", version) if rollback else version == "2.0.1",
                    "unexpected handoff version")
        require(feed["version"] == version, "mixed versions")
        files = feed["files"]
        expected = sorted(pattern.format(version) for pattern in FEEDS[name])
        if rollback and name == "latest-mac.yml" and version == "1.8.21":
            expected = sorted(expected + [url.replace(".zip", ".dmg") for url in expected])
        require(sorted(entry["url"] for entry in files) == expected, "missing or ambiguous asset")
        require(feed["path"] == files[0]["url"] and feed["sha512"] == files[0]["sha512"],
                "fallback does not match primary asset")
        for entry in files:
            path = root / entry["url"]
            require(path.is_file() and not path.is_symlink(), "expected local regular file")
            with path.open("rb") as stream:
                require(path.stat().st_size == entry["size"] > 0, "wrong asset length")
                digest = hashlib.file_digest(stream, "sha512").digest()
            require(base64.b64encode(digest).decode() == entry["sha512"], "wrong asset digest")
            if name == "latest-mac.yml" and path.suffix == ".zip":
                check_mac(path, version)
    return version


def self_test():
    # Disposable in-memory test identity, never serialized or trusted by the CLI.
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    test_key = Ed25519PrivateKey.generate()
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder)
        for version in ("1.8.20", "2.0.0", "2.0.1"):
            feeds = {}
            for name, patterns in FEEDS.items():
                files = []
                for pattern in patterns:
                    path = root / pattern.format(version)
                    if path.suffix == ".zip":
                        with zipfile.ZipFile(path, "w") as archive:
                            rollback = version.startswith("1.")
                            prefix = "lane.app/Contents/" if rollback else "Oryva.app/Contents/"
                            exe = "lane" if rollback else "oryva-native"
                            archive.writestr(prefix + "Info.plist", plistlib.dumps({
                                "CFBundleIdentifier": "com.therikky.lane",
                                "CFBundleShortVersionString": version, "CFBundleExecutable": exe}))
                            cpu = "0c000001" if "arm64" in path.name else "07000001"
                            archive.writestr(prefix + "MacOS/" + exe, bytes.fromhex("cffaedfe" + cpu))
                    else:
                        path.write_bytes(b"synthetic, not executable")
                    digest = base64.b64encode(hashlib.sha512(path.read_bytes()).digest()).decode()
                    files.append(dict(url=path.name, size=path.stat().st_size, sha512=digest))
                feeds[name] = yaml.safe_dump(dict(version=version, files=files,
                    path=files[0]["url"], sha512=files[0]["sha512"])).encode()
                (root / name).write_bytes(feeds[name])
            (root / "desktop.sha256.sig").write_text(test_key.sign(inventory(feeds)).hex())
            public = test_key.public_key()
            rollback = version != "2.0.1"
            require(check(root, public, rollback) == version, "valid feed rejected")
            for target, error in [(path, ValueError), (root / "latest.yml", InvalidSignature)]:
                original = target.read_bytes()
                target.write_bytes(original[:-1] + b"!")
                try:
                    check(root, public, rollback)
                except error:
                    pass
                else:
                    raise AssertionError("tampered asset or metadata accepted")
                target.write_bytes(original)
    print("SYNTHETIC_HANDOFF_OK feeds=9 tampering_rejected=6 install=false")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--public-key", help="independently trusted staging Ed25519 public key (hex)")
    parser.add_argument("--rollback", type=Path)
    parser.add_argument("--candidate", type=Path)
    args = parser.parse_args()
    if args.self_test:
        self_test()
    elif args.public_key and args.rollback and args.candidate:
        public = Ed25519PublicKey.from_public_bytes(bytes.fromhex(args.public_key))
        old = check(args.rollback, public, True)
        new = check(args.candidate, public, False)
        print(f"Verified staging feeds and hashes: {old} -> {new}; OS signing and install untested")
    else:
        parser.error("provide --rollback, --candidate and --public-key, or --self-test")
