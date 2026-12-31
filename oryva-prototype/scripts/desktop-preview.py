"""Package only the tested Native binary and tracked UI assets on CI."""
import base64
import datetime
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import zipfile

STABLE = os.environ.get("ORYVA_DESKTOP_STABLE") == "true"


def migration_runtime(app, mac):
    dist = Path(os.environ["RUNNER_TEMP"]) / "upgrade/node_modules/electron/dist"
    if (dist / "version").read_text().strip() != "44.12.1":
        raise SystemExit("Unexpected migration runtime")
    target = app / ("Contents/Helpers/Electron.app" if mac else "migration")
    shutil.copytree(dist / "Electron.app" if mac else dist, target, symlinks=True)
    resources = target / ("Contents/Resources" if mac else "resources")
    (resources / "default_app.asar").unlink()
    shutil.copytree(Path(__file__).with_name("migration"), resources / "app")


def stable_windows(stage, output, stem):
    # Keep 1.8.21's NSIS upgrade key, install scope, shortcuts and executable.
    app = stage / "Oryva Native"
    (app / "oryva-native.exe").rename(app / "Lane.exe")
    # NSIS copies elevate.exe here even for a prepackaged native application.
    (app / "resources").mkdir(exist_ok=True)
    config = {
        "appId": "com.therikky.lane", "productName": "Oryva", "electronVersion": "44.12.1",
        "win": {"executableName": "Lane", "icon": "oryva.ico"},
        "nsis": {"oneClick": False, "allowToChangeInstallationDirectory": True,
                 "perMachine": False, "shortcutName": "Oryva", "uninstallDisplayName": "Oryva",
                 "artifactName": "Oryva-Setup-2.0.0.exe"},
    }
    (stage / "package.json").write_text(json.dumps({
        "name": "lane", "version": "2.0.0", "build": config,
    }))
    builder = Path(os.environ["RUNNER_TEMP"]) / "upgrade/node_modules/electron-builder/cli.js"
    subprocess.run(["node", builder, "--win", "nsis", "--x64", "--prepackaged", app,
                    "--publish", "never"], cwd=stage, check=True)
    shutil.copyfile(stage / "dist/Oryva-Setup-2.0.0.exe", output / f"{stem}-setup.exe")


def electron_manifest(output, name, installers):
    files = []
    for filename in installers:
        path = output / filename
        with path.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha512").digest()
        files.append({"url": filename, "size": path.stat().st_size,
                      "sha512": base64.b64encode(digest).decode("ascii")})
    # JSON is a YAML subset. Keep path/sha512 for older Electron clients.
    manifest = {"version": "2.0.0", "files": files, "path": files[0]["url"],
                "sha512": files[0]["sha512"], "releaseDate": datetime.datetime.now(datetime.timezone.utc).isoformat()}
    (output / name).write_text(json.dumps(manifest, indent=2), encoding="utf-8")


def linux_packages(stage, output, stem):
    tools = Path(os.environ["RUNNER_TEMP"])
    app = stage / "Oryva Native"
    subprocess.run(["tar", "czf", output / f"{stem}.tar.gz", "-C", stage, app.name], check=True)
    tree = stage / "AppDir"
    name = "lane" if STABLE else "oryva-native-preview"
    dest = tree / "opt" / name
    dest.parent.mkdir(parents=True)
    app.rename(dest)
    desktop = tree / "usr/share/applications" / ("lane.desktop" if STABLE else "oryva-native.desktop")
    desktop.parent.mkdir(parents=True)
    desktop.write_text(f"""[Desktop Entry]
Type=Application
Name={"Oryva" if STABLE else "Oryva Native"}
Exec=/opt/{name}/oryva-native
Icon={name}
StartupWMClass=oryva-native
Categories=AudioVideo;Audio;Player;
""")
    icon = tree / f"usr/share/pixmaps/{name}.png"
    icon.parent.mkdir(parents=True)
    shutil.copyfile("oryva-ui/ui/icons/oryva.png", icon)
    config = stage / "nfpm.yaml"
    template = Path(__file__).with_name("nfpm.yaml").read_text()
    config.write_text(template.replace("${ORYVA_PACKAGE_NAME}", name)
                      .replace("${ORYVA_DESKTOP_FILE}", desktop.name))
    for kind in ("deb", "rpm"):
        subprocess.run([
            tools / "nfpm", "package", "--config", config, "--packager", kind,
            "--target", output / f"{stem}.{kind}",
        ], cwd=tree, check=True)
    (tree / desktop.name).write_text(desktop.read_text().replace(f"/opt/{name}/", ""))
    shutil.copyfile(icon, tree / icon.name)
    launcher = tree / "AppRun"
    launcher.write_text(f'#!/bin/sh\nexec "$APPDIR/opt/{name}/oryva-native" "$@"\n')
    launcher.chmod(0o755)
    image = output / f"{stem}.AppImage"
    subprocess.run([tools / "appimagetool", "--appimage-extract-and-run",
                    "--runtime-file", tools / "runtime", tree, image],
                   env={**os.environ, "ARCH": "x86_64"}, check=True)
    subprocess.run([image, "--appimage-extract-and-run", "--version"], check=True)


def main():
    if sys.platform not in ("win32", "darwin", "linux"):
        raise SystemExit("Unsupported desktop platform")
    mac = sys.platform == "darwin"
    win = sys.platform == "win32"
    root = Path(__file__).resolve().parents[1]
    binary = root / "target/release" / ("oryva-native.exe" if win else "oryva-native")
    version = subprocess.check_output([binary, "--version"], text=True)
    if "Native 2.0.0;" not in version or os.environ["GITHUB_SHA"][:12] not in version or "-dirty" in version:
        raise SystemExit("Refusing to package a mismatched client")
    output = root / "target/desktop-release"
    output.mkdir(exist_ok=False)
    os_name = {"darwin": "macOS", "win32": "Windows", "linux": "Linux"}[sys.platform]
    stem = f"Oryva-Native-release-{os_name}-{os.environ['RUNNER_ARCH']}-{os.environ['GITHUB_RUN_NUMBER']}"
    archive = output / f"{stem}.zip"
    base = "Oryva.app/Contents/MacOS/" if mac else "Oryva Native/"
    assets = subprocess.check_output(
        ["git", "ls-files", "-z", "--", "oryva-ui/assets"], cwd=root
    ).decode().split("\0")
    with zipfile.ZipFile(archive, "x", compression=zipfile.ZIP_DEFLATED) as package:
        package.write(binary, base + binary.name)
        for path in filter(None, assets):
            package.write(root / path, base + path.removeprefix("oryva-ui/"))
        if mac:
            package.write(root / "oryva-ui/ui/icons/oryva.icns",
                          "Oryva.app/Contents/Resources/oryva.icns")
            package.writestr("Oryva.app/Contents/Info.plist", plistlib.dumps({
                "CFBundleIconFile": "oryva.icns",
                "CFBundleExecutable": binary.name,
                "CFBundleIdentifier": "com.therikky.lane",
                "CFBundleName": "Oryva",
                "CFBundlePackageType": "APPL",
                "CFBundleShortVersionString": "2.0.0",
                "CFBundleVersion": os.environ["GITHUB_RUN_NUMBER"],
                "NSHighResolutionCapable": True,
            }))
    with zipfile.ZipFile(archive) as package:
        if package.testzip() is not None:
            raise SystemExit("Archive verification failed")
    with tempfile.TemporaryDirectory() as tmp, zipfile.ZipFile(archive) as package:
        stage = Path(tmp)
        package.extractall(stage)
        (stage / base / binary.name).chmod(0o755)
        if STABLE:
            migration_runtime(stage / "Oryva.app" if mac else stage / base, mac)
            if mac:
                subprocess.run(["codesign", "--force", "--deep", "--sign", "-", stage / "Oryva.app"], check=True)
                archive.unlink()
                subprocess.run(["ditto", "-c", "-k", "--keepParent", stage / "Oryva.app", archive], check=True)
        if mac:
            (stage / "Applications").symlink_to("/Applications")
            dmg = output / f"{stem}.dmg"
            subprocess.run(["hdiutil", "create", "-volname", "Oryva Native",
                            "-srcfolder", stage, "-format", "UDZO", dmg], check=True)
            subprocess.run(["hdiutil", "verify", dmg], check=True)
        elif win:
            nsis = Path(os.environ["ProgramFiles(x86)"]) / "NSIS/makensis.exe"
            shutil.copyfile(root / "oryva-ui/ui/icons/oryva.ico", stage / "oryva.ico")
            # Only remove files shipped by this build, even in a custom directory.
            files = sorted((stage / base / "assets").rglob("*"), reverse=True)
            (stage / "remove-assets.nsh").write_text("".join(
                ('RMDir' if path.is_dir() else 'Delete') +
                f' "$INSTDIR\\{path.relative_to(stage / base)}"\n' for path in files
            ) + 'RMDir "$INSTDIR\\assets"\n', encoding="utf-8-sig")
            if STABLE:
                stable_windows(stage, output, stem)
                (stage / base / "Lane.exe").rename(stage / base / binary.name)
            else:
                subprocess.run([nsis, "/NOCD", f"/DOUTPUT={output / stem}-setup.exe",
                                f"/DBUILD_NUMBER={os.environ['GITHUB_RUN_NUMBER']}",
                                root / "scripts/preview.nsi"], cwd=stage, check=True)
            portable = output / f"{stem}-portable.zip"
            prefix = portable.stem + "/"
            with zipfile.ZipFile(portable, "x", compression=zipfile.ZIP_DEFLATED) as bundle:
                for name in package.namelist():
                    bundle.write(stage / name, prefix + name.removeprefix(base))
                bundle.mkdir(prefix + "data/")
                bundle.writestr(prefix + "portable.txt", "Oryva Native\r\n")
                bundle.writestr(prefix + "README.md",
                    "Распакуйте папку целиком. Профиль и кэш находятся в data. "
                    "Не передавайте эту папку другим людям. Учётные данные защищены Windows; "
                    "на другом компьютере может потребоваться повторный вход.\n")
            with zipfile.ZipFile(portable) as bundle:
                if bundle.testzip() or not all(prefix + p in bundle.namelist()
                        for p in (binary.name, "data/", "portable.txt", "assets/interface.tsv")):
                    raise SystemExit("Portable archive verification failed")
        else:
            linux_packages(stage, output, stem)
    # Stable aliases consumed by Native and the existing public release channel.
    if mac:
        arch = {"ARM64": "arm64", "X64": "x64"}[os.environ["RUNNER_ARCH"]]
        (output / f"Oryva-2.0.0-{arch}.zip").hardlink_to(archive)
        (output / f"Oryva-latest-{arch}.dmg").hardlink_to(dmg)
    elif win:
        (output / "Oryva-latest-setup.exe").hardlink_to(output / f"{stem}-setup.exe")
        (output / "Oryva-Setup-2.0.0.exe").hardlink_to(output / f"{stem}-setup.exe")
        electron_manifest(output, "latest.yml", ["Oryva-Setup-2.0.0.exe"])
    else:
        names = {
            "AppImage": ("Oryva-2.0.0-x86_64.AppImage", "Oryva-latest.AppImage"),
            "deb": ("oryva_2.0.0_amd64.deb", "oryva-latest_amd64.deb"),
            "rpm": ("oryva-2.0.0.x86_64.rpm", "oryva-latest.x86_64.rpm"),
        }
        for suffix, aliases in names.items():
            for name in aliases:
                (output / name).hardlink_to(output / f"{stem}.{suffix}")
        electron_manifest(output, "latest-linux.yml", [pair[0] for pair in names.values()])
    sums = []
    for path in sorted(output.iterdir()):
        with path.open("rb") as stream:
            sums.append(f"{hashlib.file_digest(stream, 'sha256').hexdigest()}  {path.name}\n")
    (output / "SHA256SUMS").write_text("".join(sums), encoding="ascii")


if __name__ == "__main__":
    main()
