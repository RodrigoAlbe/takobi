#!/bin/bash
# Builds "Takobi.app" into the given directory: the menu bar app together with
# the daemon that it turns on and off. Needs rsvg-convert (brew install librsvg).
# It is signed ad hoc, so macOS asks for the permissions again after every build.
set -euo pipefail

out=${1:?usage: $0 <directory>}
id=io.github.rodrigoalbe.Takobi

mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cargo build --release --no-default-features -p lan-mouse -p lan-mouse-tray
target=${CARGO_TARGET_DIR:-target}

app="$out/Takobi.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$target/release/lan-mouse" "$target/release/lan-mouse-tray" "$app/Contents/MacOS/"

iconset=$(mktemp -d)/icon.iconset
trap 'rm -rf "$(dirname "$iconset")"' EXIT
mkdir "$iconset"
# with the margin that icons have in the Dock and in Finder
icon=$(dirname "$iconset")/icon.svg
sed 's/viewBox="0 0 1024 1024"/viewBox="-124 -124 1272 1272"/' lan-mouse-tray/icons/app.svg > "$icon"
for size in 16 32 128 256 512; do
    rsvg-convert -w $size -h $size "$icon" -o "$iconset/icon_${size}x$size.png"
    rsvg-convert -w $((size * 2)) -h $((size * 2)) "$icon" -o "$iconset/icon_${size}x$size@2x.png"
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/icon.icns"

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>$id</string>
  <key>CFBundleName</key>
  <string>Takobi</string>
  <key>CFBundleExecutable</key>
  <string>lan-mouse-tray</string>
  <key>CFBundleIconFile</key>
  <string>icon</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>$version</string>
  <key>CFBundleVersion</key>
  <string>$version</string>
  <key>LSMinimumSystemVersion</key>
  <string>14.4</string>
  <key>LSMultipleInstancesProhibited</key>
  <true/>
  <key>LSUIElement</key>
  <true/>
  <key>NSAppSleepDisabled</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAudioCaptureUsageDescription</key>
  <string>To play the sound of this Mac on the other device.</string>
  <key>NSLocalNetworkUsageDescription</key>
  <string>To talk to the other device in your network.</string>
  <key>NSInputMonitoringUsageDescription</key>
  <string>To notice the cursor at the edge of the screen and give it back to the other device.</string>
</dict>
</plist>
EOF
plutil -lint -s "$app/Contents/Info.plist"
codesign --force --sign - --identifier "$id.daemon" "$app/Contents/MacOS/lan-mouse"
codesign --force --sign - "$app"
codesign --verify --strict --deep "$app"
echo "$app"
