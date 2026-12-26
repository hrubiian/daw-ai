#!/usr/bin/env bash
# Build a Debian/Ubuntu package: target/debian/daw-ai_<version>_<arch>.deb
#
# Uses only dpkg tools that ship with Debian and Ubuntu (dpkg-deb,
# dpkg-shlibdeps). Install the result with:
#   sudo apt install ./target/debian/daw-ai_<version>_<arch>.deb
#
# Layout: the program lives in /usr/lib/daw-ai with its soundfont link beside
# it (daw-ai finds assets/GeneralUser.sf2 next to its install folder), and
# /usr/bin/daw-ai points to it. The agent server daw-mcp is installed the same
# way. The package also installs the launcher, icons
# and the .daw.json file type, so projects open in daw-ai by double-click.
#
# Usage: packaging/build-deb.sh [--nam]
set -euo pipefail
# Standard package permissions (755 folders, 644 files) whatever the shell umask.
umask 022
cd "$(dirname "$0")/.."
REPO="$(pwd)"

features=()
mcp_features=()
suffix=""
if [[ ${1:-} == --nam ]]; then
  features=(--features nam)
  mcp_features=(--features daw-mcp/nam)
  suffix="+nam"
elif [[ -n ${1:-} ]]; then
  echo "usage: $0 [--nam]" >&2
  exit 2
fi

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="$(dpkg --print-architecture)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target}"
OUT_DIR="$TARGET_DIR/debian"
NAME="daw-ai_${VERSION}${suffix}_${ARCH}"
DEB="$OUT_DIR/$NAME.deb"
# Stage in a temporary directory: the package contains symlinks, which not
# every filesystem holding target/ supports.
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
STAGE="$WORK/$NAME"

echo "Building daw-ai $VERSION ($ARCH)…"
# Keep build-machine paths (home folder, Cargo cache, toolchain) out of the
# panic messages compiled into a package meant for other machines.
CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
RUSTUP_HOME_DIR="${RUSTUP_HOME:-$HOME/.rustup}"
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$CARGO_HOME_DIR=/cargo --remap-path-prefix=$RUSTUP_HOME_DIR=/rustup --remap-path-prefix=$REPO=/daw-ai"
cargo build --release --locked "${features[@]}"
cargo build --release --locked -p daw-mcp "${mcp_features[@]}"

mkdir -p "$OUT_DIR"
# The agent server sits beside daw-ai, where Settings > MCP Configuration looks.
for program in daw-ai daw-mcp; do
  install -Dm755 "$TARGET_DIR/release/$program" "$STAGE/usr/lib/daw-ai/bin/$program"
  strip --strip-unneeded "$STAGE/usr/lib/daw-ai/bin/$program"
done
mkdir -p "$STAGE/usr/lib/daw-ai/assets" "$STAGE/usr/bin"
ln -s /usr/share/sounds/sf2/FluidR3_GM.sf2 "$STAGE/usr/lib/daw-ai/assets/GeneralUser.sf2"
ln -s ../lib/daw-ai/bin/daw-ai "$STAGE/usr/bin/daw-ai"
ln -s ../lib/daw-ai/bin/daw-mcp "$STAGE/usr/bin/daw-mcp"

sed -e "s|__DAW_AI_BIN__|/usr/bin/daw-ai|g" packaging/daw-ai.desktop.in \
  | install -Dm644 /dev/stdin "$STAGE/usr/share/applications/daw-ai.desktop"
install -Dm644 packaging/daw-ai-mime.xml "$STAGE/usr/share/mime/packages/daw-ai.xml"
for sz in 256 128 64 48 32; do
  install -Dm644 "assets/icons/daw-ai-${sz}.png" "$STAGE/usr/share/icons/hicolor/${sz}x${sz}/apps/daw-ai.png"
done
install -Dm644 assets/icons/daw-ai.svg "$STAGE/usr/share/icons/hicolor/scalable/apps/daw-ai.svg"

DOC="$STAGE/usr/share/doc/daw-ai"
install -Dm644 README.md "$DOC/README.md"
{
  echo "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/"
  echo "Upstream-Name: daw-ai"
  echo "Source: https://github.com/hrubiian/daw-ai"
  echo
  echo "Files: *"
  echo "License: MIT or Apache-2.0"
  echo
  echo "License: MIT or Apache-2.0"
  sed 's/^/ /; s/^ $/ ./' LICENSE-MIT
  echo " ."
  echo " The Apache License 2.0 text is in /usr/share/common-licenses/Apache-2.0."
} > "$DOC/copyright"

# Libraries the binary links, found by dpkg-shlibdeps, plus the ones it loads
# at runtime (Vulkan for rendering, Wayland client libraries).
SHLIBS_DIR="$WORK/shlibs"
mkdir -p "$SHLIBS_DIR/debian"
printf 'Source: daw-ai\n\nPackage: daw-ai\nArchitecture: any\n' > "$SHLIBS_DIR/debian/control"
LINKED="$(cd "$SHLIBS_DIR" && dpkg-shlibdeps -O "$STAGE"/usr/lib/daw-ai/bin/* 2>/dev/null \
  | sed -n 's/^shlibs:Depends=//p')"
DEPENDS="$LINKED, libvulkan1, libwayland-client0, libwayland-cursor0"
INSTALLED_KB="$(du -sk --exclude=DEBIAN "$STAGE" | cut -f1)"

mkdir -p "$STAGE/DEBIAN"
cat > "$STAGE/DEBIAN/control" <<EOF
Package: daw-ai
Version: $VERSION
Architecture: $ARCH
Maintainer: Nazarii Hrubiian <nazariihrubiian@gmail.com>
Installed-Size: $INSTALLED_KB
Depends: $DEPENDS
Recommends: fluid-soundfont-gm, mesa-vulkan-drivers | vulkan-icd
Suggests: ffmpeg, surge-xt
Section: sound
Priority: optional
Homepage: https://github.com/hrubiian/daw-ai
Description: LLM-native digital audio workstation
 daw-ai is an experimental digital audio workstation with a desktop and a
 terminal interface, and an MCP server that lets AI agents compose, mix and
 listen to a project. Songs are plain-text .daw.json files.
 .
 fluid-soundfont-gm provides the default General MIDI instruments; ffmpeg
 enables MP3 export.
EOF

dpkg-deb --root-owner-group --build "$STAGE" "$DEB" >/dev/null
echo
echo "Built $DEB ($(du -h "$DEB" | cut -f1), $((INSTALLED_KB / 1024)) MB installed)"
echo "Install:   sudo apt install $DEB"
echo "Uninstall: sudo apt remove daw-ai"
