"""Package only the tested Native binary and tracked UI assets on CI."""
import hashlib
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import zipfile


def linux_packages(stage, output, stem):
    tools = Path(os.environ["RUNNER_TEMP"])
    app = stage / "Oryva Native"
    subprocess.run(["tar", "czf", output / f"{stem}.tar.gz", "-C", stage, app.name], check=True)
    tree = stage / "AppDir"
    dest = tree / "opt/oryva-native-preview"
    dest.parent.mkdir(parents=True)
    app.rename(dest)
    desktop = tree / "usr/share/applications/oryva-native.desktop"
    desktop.parent.mkdir(parents=True)
    desktop.write_text("""[Desktop Entry]
Type=Application
Name=Oryva Native
Exec=/opt/oryva-native-preview/oryva-native
Icon=oryva-native-preview
StartupWMClass=oryva-native
Categories=AudioVideo;Audio;Player;
""")
    icon = tree / "usr/share/pixmaps/oryva-native-preview.png"
    icon.parent.mkdir(parents=True)
    shutil.copyfile("oryva-ui/ui/icons/oryva.png", icon)
    config = Path(__file__).resolve().with_name("nfpm.yaml")
    for kind in ("deb", "rpm"):
        subprocess.run([
            tools / "nfpm", "package", "--config", config, "--packager", kind,
            "--target", output / f"{stem}.{kind}",
        ], cwd=tree, check=True)
    (tree / desktop.name).write_text(desktop.read_text().replace("/opt/oryva-native-preview/", ""))
    shutil.copyfile(icon, tree / icon.name)
    launcher = tree / "AppRun"
    launcher.write_text('#!/bin/sh\nexec "$APPDIR/opt/oryva-native-preview/oryva-native" "$@"\n')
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
    if "Native 2.0.0-dev;" not in version or os.environ["GITHUB_SHA"][:12] not in version or "-dirty" in version:
        raise SystemExit("Refusing to package a mismatched client")
    output = root / "target/desktop-release"
    output.mkdir(exist_ok=False)
    os_name = {"darwin": "macOS", "win32": "Windows", "linux": "Linux"}[sys.platform]
    stem = f"Oryva-Native-release-{os_name}-{os.environ['RUNNER_ARCH']}-{os.environ['GITHUB_RUN_NUMBER']}"
    archive = output / f"{stem}.zip"
    base = "Oryva Native.app/Contents/MacOS/" if mac else "Oryva Native/"
    assets = subprocess.check_output(
        ["git", "ls-files", "-z", "--", "oryva-ui/assets"], cwd=root
    ).decode().split("\0")
    with zipfile.ZipFile(archive, "x", compression=zipfile.ZIP_DEFLATED) as package:
        package.write(binary, base + binary.name)
        for path in filter(None, assets):
            package.write(root / path, base + path.removeprefix("oryva-ui/"))
        if mac:
            package.write(root / "oryva-ui/ui/icons/oryva.icns",
                          "Oryva Native.app/Contents/Resources/oryva.icns")
            package.writestr("Oryva Native.app/Contents/Info.plist", plistlib.dumps({
                "CFBundleIconFile": "oryva.icns",
                "CFBundleExecutable": binary.name,
                "CFBundleIdentifier": "app.oryva.nativepreview",
                "CFBundleName": "Oryva Native",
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
    sums = []
    for path in sorted(output.iterdir()):
        with path.open("rb") as stream:
            sums.append(f"{hashlib.file_digest(stream, 'sha256').hexdigest()}  {path.name}\n")
    (output / "SHA256SUMS").write_text("".join(sums), encoding="ascii")


if __name__ == "__main__":
    main()
