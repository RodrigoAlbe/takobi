#!/bin/bash
# Renders the icons that are built into the app from the SVG files next to this
# script. Needs rsvg-convert (brew install librsvg) and Python with Pillow.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for state in on off; do
    rsvg-convert -w 44 -h 44 macos-$state.svg -o "$tmp/macos-$state.png"
    rsvg-convert -w 32 -h 32 windows-$state.svg -o "$tmp/windows-$state.png"
done
# the details of the app icon are lost in the small sizes
for size in 16 24 32; do rsvg-convert -w $size -h $size windows-on.svg -o "$tmp/$size.png"; done
for size in 48 64 128 256; do rsvg-convert -w $size -h $size app.svg -o "$tmp/$size.png"; done
python3 - "$tmp" <<'EOF'
import sys
from PIL import Image

tmp = sys.argv[1]
for name in ("macos-on", "macos-off", "windows-on", "windows-off"):
    with open(f"{name}.rgba", "wb") as out:
        out.write(Image.open(f"{tmp}/{name}.png").convert("RGBA").tobytes())
sizes = [256, 128, 64, 48, 32, 24, 16]
images = [Image.open(f"{tmp}/{size}.png").convert("RGBA") for size in sizes]
images[0].save("app.ico", sizes=[(size, size) for size in sizes], append_images=images[1:])
EOF
