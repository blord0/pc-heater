#!/usr/bin/env bash
# Builds "PC Heater.app" for Apple silicon and packs it into
# target/macos/pc-heater-macos-arm64.zip. Run on a Mac with Xcode or its
# command line tools installed.
set -euo pipefail
cd "$(dirname "$0")/.."

# Oldest macOS the app will start on.
export MACOSX_DEPLOYMENT_TARGET=27.0
target=aarch64-apple-darwin

cargo build --release --locked --target "$target"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
out=target/macos
app="$out/PC Heater.app"
zip="$out/pc-heater-macos-arm64.zip"

rm -rf "$app" "$zip"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "target/$target/release/pc-heater" "$app/Contents/MacOS/"
cp assets/icon.icns "$app/Contents/Resources/"
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>PC Heater</string>
    <key>CFBundleDisplayName</key>
    <string>PC Heater</string>
    <key>CFBundleIdentifier</key>
    <string>io.github.blord0.pc-heater</string>
    <key>CFBundleExecutable</key>
    <string>pc-heater</string>
    <key>CFBundleIconFile</key>
    <string>icon</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>LSMinimumSystemVersion</key>
    <string>$MACOSX_DEPLOYMENT_TARGET</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist"

# Apple silicon refuses to run unsigned code. An ad-hoc signature satisfies
# that without a paid developer account.
codesign --force --sign - "$app"
codesign --verify --strict "$app"

# ditto keeps the executable bit and the bundle layout intact.
ditto -c -k --keepParent "$app" "$zip"
echo "Built $zip"
