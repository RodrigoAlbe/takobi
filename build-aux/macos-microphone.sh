#!/bin/bash
# Builds the driver of the virtual microphone for macOS into the given directory.
# Needs Xcode. The driver is BlackHole (GPL-3.0, Existential Audio Inc.) with two
# devices: a microphone, and an output for Takobi that is not offered as speaker.
# To install it, copy it to /Library/Audio/Plug-Ins/HAL and restart the Mac.
set -euo pipefail

out=${1:?usage: $0 <directory> [name of the microphone]}
name=${2:-Takobi Microphone}
commit=fd80bb03a7e64de91f95698acff67168d28ab195
id=io.github.rodrigoalbe.LanMouse.Microphone

mkdir -p "$out"
out=$(cd "$out" && pwd)
icon=$(cd "$(dirname "$0")" && pwd)/../lan-mouse-tray/icons/app.ico
src=$(mktemp -d)
trap 'rm -rf "$src"' EXIT
git clone --quiet https://github.com/ExistentialAudio/BlackHole.git "$src/BlackHole"
cd "$src/BlackHole"
git checkout --quiet "$commit"
# only the microphone may become a default device
sed -i '' -E 's/= (kCanBeDefault(System)?Device);/= inObjectID == kObjectID_Device \&\& \1;/' BlackHole/BlackHole.c
[ "$(grep -c 'inObjectID == kObjectID_Device && kCanBeDefault' BlackHole/BlackHole.c)" = 2 ]
# drivers are told apart by this id
sed -i '' "s/e395c745-4eea-4d94-bb92-46224221047c/6d1f5b1e-0c0e-4b7e-9d53-5b7e2f4a9c31/g" BlackHole/BlackHole.plist

# a header, as names with spaces do not survive the command line of xcodebuild
# the name and the logo of BlackHole are not for modified versions
sed -i '' -E 's/CFSTR\("BlackHole( Box)?"\)/CFSTR("Takobi\1")/' BlackHole/BlackHole.c
sips -s format icns "$icon" --out BlackHole/BlackHole.icns > /dev/null
cat > "$src/names.h" <<EOF
#define kDriver_Name "LanMouseMicrophone"
#define kHas_Driver_Name_Format false
#define kPlugIn_BundleID "$id"
#define kManufacturer_Name "Takobi"
#define kDevice_Name "$name"
#define kDevice_HasInput true
#define kDevice_HasOutput false
#define kDevice2_Name "Takobi"
#define kDevice2_IsHidden false
#define kDevice2_HasInput false
#define kDevice2_HasOutput true
#define kSampleRates 48000
EOF
xcodebuild -quiet -project BlackHole.xcodeproj -target BlackHole -configuration Release \
    CONFIGURATION_BUILD_DIR="$src/build" PRODUCT_BUNDLE_IDENTIFIER="$id" \
    PRODUCT_NAME=LanMouseMicrophone \
    OTHER_CFLAGS="-include $src/names.h" \
    CODE_SIGN_IDENTITY=- CODE_SIGN_STYLE=Manual DEVELOPMENT_TEAM=
ditto --noextattr --norsrc "$src/build/LanMouseMicrophone.driver" "$out/LanMouseMicrophone.driver"
codesign --verify --strict "$out/LanMouseMicrophone.driver"
echo "$out/LanMouseMicrophone.driver"
