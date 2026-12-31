#!/usr/bin/env bash
# Preview stays isolated. Stable must upgrade the signed Capacitor installation.
set -euo pipefail
cd "$(dirname "$0")/.."
sdk=${ANDROID_HOME:-"$HOME/Android/Sdk"}
signing_dir=${ORYVA_PREVIEW_SIGNING_DIR:-"$HOME/.local/share/oryva-preview-signing"}
stable=${ORYVA_ANDROID_STABLE:-0}
if [[ $stable == 1 ]]; then
    [[ ${ORYVA_PREVIEW_RELEASE:-0} == 1 && ( $# == 0 || $1 == --package-only ) &&
        ${ORYVA_PREVIEW_ARM64_ONLY:-0} == 0 && ${ORYVA_PREVIEW_EMULATOR_ONLY:-0} == 0 ]] || exit 2
    signing_dir=${ORYVA_RELEASE_SIGNING_DIR:?Missing Android release signing directory}
    for file in release.p12 password lineage; do
        [[ -s "$signing_dir/$file" ]] || { echo "Missing release signing material" >&2; exit 1; }
    done
    signing_dir=$(realpath "$signing_dir")
elif [[ $stable != 0 ]]; then
    exit 2
elif [[ ${1:-} != --build-only ]]; then
    if [[ ! -s "$signing_dir/preview.p12" || ! -s "$signing_dir/password" ]]; then
        echo "Missing Android preview signing files. Restore the existing key or use --build-only." >&2
        exit 1
    fi
    signing_dir=$(realpath "$signing_dir")
fi
export CARGO_PROFILE_DEV_DEBUG=0
package=app.oryva.nativepreview
name=oryva-native-preview
features=()
if [[ ${1:-} == --fixture ]]; then
    package+=.fixture
    name+=-fixture
    features=(--features android-fixture)
fi
declare -A targets=([arm64-v8a]=aarch64-linux-android [armeabi-v7a]=armv7-linux-androideabi)
abis=(arm64-v8a armeabi-v7a)
if [[ ${ORYVA_PREVIEW_ARM64_ONLY:-0} == 1 ]]; then abis=(arm64-v8a); fi
if [[ ${ORYVA_PREVIEW_EMULATOR_ONLY:-0} == 1 ]]; then
    targets[x86_64]=x86_64-linux-android
    abis=(x86_64)
    name+=-emulator
fi
if [[ ${1:-} == --build-only ]]; then
    case ${2:-} in
        arm64-v8a|armeabi-v7a) abis=("$2") ;;
        *) echo "Expected an ARM ABI" >&2; exit 2 ;;
    esac
elif [[ ${1:-} == --package-only ]]; then
    # CI must never silently ship a partial APK due to a local ABI override.
    abis=(arm64-v8a armeabi-v7a)
    [[ ${ORYVA_PREVIEW_RELEASE:-0} == 1 && ${GITHUB_RUN_NUMBER:-} =~ ^[1-9][0-9]*$ ]] || {
        echo "CI packaging requires release libraries and a numeric run number" >&2
        exit 1
    }
    # Local releases reached 300 before workflow run 251. Keep this offset
    # stable across runs and fail closed if local numbering overtakes CI again.
    version_code=$((GITHUB_RUN_NUMBER + 50))
    local_code=$(sed -nE 's/.*android:versionCode="([0-9]+)".*/\1/p' android/AndroidManifest.xml)
    if [[ $stable != 1 ]] && { [[ ! $local_code =~ ^[0-9]+$ ]] || (( version_code <= local_code )); }; then
        echo "CI version $version_code must exceed local version $local_code" >&2
        exit 1
    fi
    name="Oryva-Native-release-arm64-armv7-$version_code"
fi
version_name="2.0.0.${version_code:-local}"
if [[ $stable == 1 ]]; then
    package=com.therikky.lane
    version_code=20005
    version_name=2.0.0
    name=Oryva-latest
fi
if [[ ${1:-} != --package-only ]]; then
    export ANDROID_NDK_HOME=${ANDROID_NDK_HOME:-"$sdk/ndk/28.2.13676358"}
    export ANDROID_NDK="$ANDROID_NDK_HOME"
    llvm="$ANDROID_NDK/toolchains/llvm/prebuilt/linux-x86_64"
    export LIBCLANG_PATH="$llvm/lib"
    # Precompiled Skia may link but fail to load against the NDK's libc++.
    export FORCE_SKIA_BUILD=1
    resource_dir=$("$llvm/bin/clang" -print-resource-dir)
    export BINDGEN_EXTRA_CLANG_ARGS="-resource-dir=$resource_dir"
    # Skia's Android C++ bindings require API 26 (including strtod_l).
    profile=debug
    flags=()
    if [[ ${ORYVA_PREVIEW_RELEASE:-0} == 1 ]]; then profile=release; flags=(--release); fi
    for abi in "${abis[@]}"; do
        cargo ndk -t "$abi" -p 26 rustc --locked -p oryva-ui "${flags[@]}" "${features[@]}" --lib --crate-type cdylib -j 2
    done
    if [[ ${1:-} == --build-only ]]; then exit 0; fi
fi
tools="$sdk/build-tools/35.0.0"
jar="$sdk/platforms/android-35/android.jar"
out=${CARGO_TARGET_DIR:-"$PWD/target"}/android-preview
if [[ ${1:-} == --package-only ]]; then out=${CARGO_TARGET_DIR:-"$PWD/target"}/android-release; fi
mkdir -p "$out"
out=$(realpath "$out")
stage=$(mktemp -d "$out/build.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/classes"
javac --release 8 -classpath "$jar" -d "$stage/classes" android/*.java
dex_mode=--debug
if [[ ${ORYVA_PREVIEW_RELEASE:-0} == 1 ]]; then dex_mode=--release; fi
"$tools/d8" "$dex_mode" --min-api 26 --lib "$jar" --output "$stage" "$stage"/classes/app/oryva/*.class
for abi in "${abis[@]}"; do
    if [[ ${1:-} == --package-only ]]; then
        library="${CARGO_TARGET_DIR:-target}/android-libs/lib-$abi/liboryva_ui.so"
    else
        library="${CARGO_TARGET_DIR:-target}/${targets[$abi]}/$profile/liboryva_ui.so"
    fi
    install -Dm755 "$library" "$stage/lib/$abi/liboryva_ui.so"
    if [[ ${profile:-} == release ]]; then
        "$llvm/bin/llvm-strip" --strip-unneeded "$stage/lib/$abi/liboryva_ui.so"
    fi
done
cp -R android/res "$stage/res"
sed -i "s/app\\.oryva\\.nativepreview/$package/g" "$stage/res/xml/shortcuts.xml"
# getIdentifier resolves against the resource package, not just the installed
# manifest name. Use the fixture name for both when linking the test APK.
sed "s/app\\.oryva\\.nativepreview/$package/g" android/AndroidManifest.xml > "$stage/AndroidManifest.xml"
if [[ ${1:-} == --package-only || $stable == 1 ]]; then
    sed -i -E "s/android:versionCode=\"[0-9]+\"/android:versionCode=\"$version_code\"/; s/android:versionName=\"[^\"]+\"/android:versionName=\"$version_name\"/" "$stage/AndroidManifest.xml"
fi
if [[ $stable == 1 ]]; then
    jar="$sdk/platforms/android-36/android.jar"
    sed -i 's/minSdkVersion="26"/minSdkVersion="33"/;s/targetSdkVersion="35"/targetSdkVersion="36"/' "$stage/AndroidManifest.xml"
fi
"$tools/aapt2" compile --dir "$stage/res" -o "$stage/res.zip"
mkdir -p "$stage/assets/licenses"
cp oryva-ui/assets/fonts/Lobster-OFL.txt "$stage/assets/licenses/"
"$tools/aapt2" link -I "$jar" -A "$stage/assets" \
    --manifest "$stage/AndroidManifest.xml" -o "$stage/base.apk" "$stage/res.zip"
cd "$stage"
for abi in "${abis[@]}"; do
    readelf -Ws "lib/$abi/liboryva_ui.so" > "$abi.symbols"
    grep -Eq 'GLOBAL +DEFAULT +[0-9]+ ANativeActivity_onCreate$' "$abi.symbols"
    if grep -E 'UND +_ZNSt6__ndk1' "$abi.symbols"; then
        echo "Unresolved Android libc++ dependency in $abi" >&2
        exit 1
    fi
done
zip -q -r base.apk lib classes.dex
"$tools/zipalign" -f -P 16 4 base.apk aligned.apk
if [[ $stable == 1 ]]; then
    expected=96d841358dfcc54f602cf18be3f17fa28cd6c839e80e9dc1963058d3c6a39a5e
    "$tools/apksigner" sign --ks "$signing_dir/release.p12" --ks-key-alias lane \
        --ks-pass "file:$signing_dir/password" --lineage "$signing_dir/lineage" \
        --min-sdk-version 33 --rotation-min-sdk-version 28 --v1-signing-enabled false \
        --v2-signing-enabled false --v3-signing-enabled true --out preview.apk aligned.apk
    "$tools/apksigner" lineage --in preview.apk --print-certs > lineage.txt
    grep -Fxq 'Signer #1 in lineage certificate SHA-256 digest: 5751ec882b132c0f967fe4e6309f6e62d8441dcd419da10904ab5d1c0d1afc69' lineage.txt
    grep -Fxq "Signer #2 in lineage certificate SHA-256 digest: $expected" lineage.txt
else
    expected=9ff2ac3b2d8e4482690d3b1c869beb3cc78f84289326e46c1018e7adeb928ae4
    "$tools/apksigner" sign --ks "$signing_dir/preview.p12" --ks-key-alias preview \
        --ks-pass "file:$signing_dir/password" --out preview.apk aligned.apk
fi
"$tools/apksigner" verify --verbose --print-certs preview.apk | tee verification.txt
grep -Fxq 'Number of signers: 1' verification.txt
grep -Fxq "Signer #1 certificate SHA-256 digest: $expected" verification.txt || {
    echo "Unexpected Android preview signing certificate" >&2
    exit 1
}
unzip -tq preview.apk
"$tools/zipalign" -c -P 16 4 preview.apk
if [[ ${1:-} == --package-only || $stable == 1 ]]; then
    "$tools/aapt2" dump badging preview.apk > badging.txt
    grep -Fq "package: name='$package' versionCode='$version_code' versionName='$version_name'" badging.txt
    if grep -q '^application-debuggable' badging.txt; then exit 1; fi
fi
mv preview.apk "$out/$name.apk"
