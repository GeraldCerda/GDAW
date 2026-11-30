#!/usr/bin/env bash
set -euo pipefail

kit_dir="${GDAW_KIT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)}"
verify=0
commit=""
for argument in "$@"; do
    case "$argument" in
        --revision=*) commit="${argument#--revision=}" ;;
        --verify) verify=1 ;;
        --verify-ui) verify=2 ;;
        *) printf 'Unknown option: %s\n' "$argument" >&2; exit 2 ;;
    esac
done

if [ "$(uname -s)" != "Darwin" ]; then
    printf 'Run this kit on your Mac.\n' >&2
    exit 2
fi

if [ -z "$commit" ] && [ -f "$kit_dir/SOURCE_COMMIT" ]; then
    IFS= read -r commit < "$kit_dir/SOURCE_COMMIT"
fi
if [ "${#commit}" -ne 40 ] || [[ "$commit" == *[!0-9a-f]* ]]; then
    printf 'Use the matching package SOURCE_COMMIT or pass --revision=<full Git commit>.\n' >&2
    exit 2
fi
mkdir -p "$kit_dir/logs"
build_log="$kit_dir/logs/build-$(date +%Y%m%d-%H%M%S).log"
exec > >(tee -a "$build_log") 2>&1
trap 'printf "\nStopped at line %s. Build log: %s\n" "$LINENO" "$build_log" >&2' ERR

printf 'GDAW revision: %s\nBuild log: %s\n' "$commit" "$build_log"
if ! /usr/bin/xcode-select -p >/dev/null 2>&1 || ! /usr/bin/xcrun --find clang >/dev/null 2>&1; then
    /usr/bin/xcode-select --install || true
    printf 'Finish installing Apple Command Line Tools, then run this command again.\n'
    exit 2
fi

export PATH="$HOME/.cargo/bin:$PATH"
if ! command -v rustup >/dev/null 2>&1; then
    curl --fail --location --retry 3 --proto '=https' --tlsv1.2 https://sh.rustup.rs -o "$kit_dir/rustup-init.sh"
    sh "$kit_dir/rustup-init.sh" -y --profile minimal --default-toolchain stable
fi
rustup toolchain install stable --profile minimal

if [ "$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null || true)" = "1" ]; then
    target="aarch64-apple-darwin"
else
    target="x86_64-apple-darwin"
fi
rustup target add "$target" --toolchain stable
printf 'Target: %s\n' "$target"
cargo +stable --version
rustc +stable --version

source_dir="$kit_dir/source/GDAW-$commit"
if [ ! -f "$source_dir/Cargo.toml" ]; then
    mkdir -p "$kit_dir/source"
    archive="$kit_dir/source/GDAW-$commit.zip"
    curl --fail --location --retry 3 --proto '=https' --tlsv1.2 "https://github.com/GeraldCerda/GDAW/archive/$commit.zip" -o "$archive.partial"
    mv "$archive.partial" "$archive"
    /usr/bin/ditto -x -k "$archive" "$kit_dir/source"
fi
if [ ! -f "$source_dir/Cargo.lock" ] || [ ! -f "$source_dir/apps/soundcraft/Cargo.toml" ]; then
    printf 'The pinned source archive is incomplete.\n' >&2
    exit 1
fi

export CARGO_TARGET_DIR="$kit_dir/target"
export MACOSX_DEPLOYMENT_TARGET=11.0
cd "$source_dir"

if [ "$verify" != "0" ]; then
    rustup component add rustfmt --toolchain stable
    format_log="$kit_dir/logs/format-$commit.log"
    if cargo +stable fmt --all -- --check > "$format_log" 2>&1; then
        printf 'Formatting check passed.\n'
    else
        printf 'Formatting differences recorded in %s; continuing to compile and run the regression suites.\n' "$format_log"
    fi
    if [ "$verify" = "2" ]; then
        CARGO_PROFILE_RELEASE_LTO=off cargo +stable test --no-fail-fast --locked --release --target "$target" -p soundcraft-ui-egui
    else
        CARGO_PROFILE_RELEASE_LTO=off cargo +stable test --no-fail-fast --locked --release --target "$target" -p soundcraft-dsp -p soundcraft-model -p soundcraft-engine -p soundcraft-mix -p soundcraft-playback -p soundcraft-ui-egui
    fi
fi

cargo +stable build --locked --release --target "$target" -p soundcraft
binary="$CARGO_TARGET_DIR/$target/release/soundcraft"
test -x "$binary"

version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$source_dir/Cargo.toml" | head -n 1)"
test -n "$version"
stage="$(mktemp -d "$kit_dir/app-stage.XXXXXX")"
app="$stage/GDAW.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/GDAW"
bash "$source_dir/packaging/macos/make-g-icon.sh" "$source_dir/Purple G icon with transparent background.png" "$app/Contents/Resources/GDAW.icns"
cp "$source_dir/LICENSE-MIT" "$source_dir/LICENSE-APACHE" "$source_dir/NOTICE" "$source_dir/ATTRIBUTION.md" "$app/Contents/Resources/"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
<key>CFBundleName</key><string>GDAW</string>
<key>CFBundleDisplayName</key><string>GDAW</string>
<key>CFBundleExecutable</key><string>GDAW</string>
<key>CFBundleIdentifier</key><string>com.geraldcerda.gdaw.test</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
<key>CFBundleShortVersionString</key><string>$version</string>
<key>CFBundleVersion</key><string>$version</string>
<key>CFBundleIconFile</key><string>GDAW</string>
<key>LSMinimumSystemVersion</key><string>11.0</string>
<key>LSApplicationCategoryType</key><string>public.app-category.music</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSSupportsAutomaticGraphicsSwitching</key><true/>
<key>NSRequiresAquaSystemAppearance</key><false/>
<key>NSMicrophoneUsageDescription</key><string>GDAW records audio from the input you choose.</string>
<key>GDAWBuildCommit</key><string>$commit</string>
</dict>
</plist>
PLIST
printf 'APPL????' > "$app/Contents/PkgInfo"
/usr/bin/plutil -lint "$app/Contents/Info.plist"
/usr/bin/xattr -cr "$app"
/usr/bin/codesign --force --sign - --timestamp=none --entitlements "$source_dir/packaging/macos/entitlements.plist" "$app/Contents/MacOS/GDAW"
/usr/bin/codesign --force --sign - --timestamp=none --entitlements "$source_dir/packaging/macos/entitlements.plist" "$app"
/usr/bin/codesign --verify --strict --deep "$app"
staged_hash="$(/usr/bin/shasum -a 256 "$app/Contents/MacOS/GDAW" | /usr/bin/awk '{print $1}')"

destination="/Applications/GDAW.app"
legacy="/Applications/GDAW Test.app"
if /usr/bin/pgrep -x GDAW >/dev/null || /usr/bin/pgrep -x GDAW-Test >/dev/null; then
    printf 'Quit GDAW before installation. The existing application is unchanged.\n' >&2
    exit 1
fi
backup_dir="$kit_dir/application-backups"
mkdir -p "$backup_dir"
backup=""
install_move() {
    if [ -w /Applications ]; then
        /bin/mv "$1" "$2"
    else
        sudo /bin/mv "$1" "$2"
    fi
}
if [ -e "$destination" ] || [ -L "$destination" ]; then
    backup="$backup_dir/GDAW Backup $(date +%Y%m%d-%H%M%S)-$.app"
    if [ -e "$backup" ] || [ -L "$backup" ]; then
        printf 'Backup destination already exists: %s\n' "$backup" >&2
        exit 1
    fi
    install_move "$destination" "$backup"
    printf 'Previous application kept at: %s\n' "$backup"
fi
if ! install_move "$app" "$destination"; then
    if [ -n "$backup" ] && [ ! -e "$destination" ] && [ ! -L "$destination" ]; then
        install_move "$backup" "$destination"
    fi
    printf 'Installation failed. Staged application: %s\n' "$app" >&2
    exit 1
fi
installed=$(/usr/libexec/PlistBuddy -c 'Print :GDAWBuildCommit' "$destination/Contents/Info.plist" 2>/dev/null || true)
installed_hash="$(/usr/bin/shasum -a 256 "$destination/Contents/MacOS/GDAW" | /usr/bin/awk '{print $1}' || true)"
if [ "$installed" != "$commit" ] || [ "$installed_hash" != "$staged_hash" ] || ! /usr/bin/codesign --verify --strict --deep "$destination"; then
    install_move "$destination" "$stage/Failed GDAW.app"
    if [ -n "$backup" ]; then install_move "$backup" "$destination"; fi
    printf 'Installed application verification failed. Previous installation preserved.\n' >&2
    exit 1
fi
if [ -e "$legacy" ] || [ -L "$legacy" ]; then
    legacy_backup="$backup_dir/GDAW Test Backup $(date +%Y%m%d-%H%M%S)-$.app"
    if ! install_move "$legacy" "$legacy_backup"; then
        printf 'GDAW installed, but the legacy application could not be archived.\n' >&2
        exit 1
    fi
fi
rmdir "$stage"
printf '\nINSTALLATION VERIFIED\nApplication: %s\nRevision: %s\n' "$destination" "$installed"
printf 'Application signature and executable verified. GDAW was not launched.\n'
