#!/usr/bin/env bash
# Install daw-ai as a regular desktop application for the current user (no sudo).
#
# It builds a release binary and copies it, with its soundfont, into
# ~/.local/share/daw-ai, so the installed app keeps working when the repository
# moves or is rebuilt. It then adds:
#   - a launcher in the applications menu (Activities on GNOME), which can be
#     pinned to the dash;
#   - `daw-ai` and `daw-mcp` (the agent server) commands in ~/.local/bin;
#   - the daw-ai project file type, so double-clicking a .daw.json file opens it
#     in daw-ai.
#
# Usage:
#   ./install-desktop.sh              build, install, make daw-ai the default for .daw.json
#   ./install-desktop.sh --nam        the same, with Neural Amp Modeler support
#   ./install-desktop.sh --uninstall  remove everything this script installed
#
# Re-run the script after pulling changes to update the installed copy.
set -euo pipefail
cd "$(dirname "$0")"
REPO="$(pwd)"

DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
PREFIX="$DATA_HOME/daw-ai"
APP_DIR="$DATA_HOME/applications"
ICON_DIR="$DATA_HOME/icons/hicolor"
MIME_DIR="$DATA_HOME/mime"
BIN_LINK="$HOME/.local/bin/daw-ai"
MCP_LINK="$HOME/.local/bin/daw-mcp"
MIME_TYPE="application/x-daw-ai-project"

refresh_caches() {
  update-desktop-database "$APP_DIR" 2>/dev/null || true
  update-mime-database "$MIME_DIR" 2>/dev/null || true
  gtk-update-icon-cache -f -t "$ICON_DIR" 2>/dev/null || true
}

if [[ ${1:-} == --uninstall ]]; then
  # Only what this script installed: the same folder also holds the user's
  # imported Flow Music plugins (flow-plugins/), which must survive.
  rm -rf "$PREFIX/bin" "$PREFIX/assets"
  rmdir "$PREFIX" 2>/dev/null || true
  rm -f "$APP_DIR/daw-ai.desktop" "$MIME_DIR/packages/daw-ai.xml"
  [[ -L $BIN_LINK ]] && rm -f "$BIN_LINK"
  [[ -L $MCP_LINK ]] && rm -f "$MCP_LINK"
  for sz in 256 128 64 48 32; do rm -f "$ICON_DIR/${sz}x${sz}/apps/daw-ai.png"; done
  rm -f "$ICON_DIR/scalable/apps/daw-ai.svg"
  refresh_caches
  echo "daw-ai uninstalled. Your projects, settings and imported plugins were not touched."
  exit 0
fi

features=()
mcp_features=()
if [[ ${1:-} == --nam ]]; then
  features=(--features nam)
  mcp_features=(--features daw-mcp/nam)
elif [[ -n ${1:-} ]]; then
  echo "usage: $0 [--nam | --uninstall]" >&2
  exit 2
fi

echo "Building the release binary…"
cargo build --release --locked "${features[@]}"
cargo build --release --locked -p daw-mcp "${mcp_features[@]}"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target}"
BUILT="$TARGET_DIR/release/daw-ai"
[[ -x $BUILT ]] || { echo "error: the build did not produce $BUILT" >&2; exit 1; }

echo "Installing into $PREFIX…"
mkdir -p "$PREFIX/bin" "$PREFIX/assets"
install -m755 "$BUILT" "$PREFIX/bin/daw-ai.new"
mv -f "$PREFIX/bin/daw-ai.new" "$PREFIX/bin/daw-ai"
# Settings > MCP Configuration looks for the agent server beside daw-ai.
install -m755 "$TARGET_DIR/release/daw-mcp" "$PREFIX/bin/daw-mcp.new"
mv -f "$PREFIX/bin/daw-mcp.new" "$PREFIX/bin/daw-mcp"

# daw-ai looks for assets/GeneralUser.sf2 next to its install folder. Prefer
# the distribution's FluidR3 GM package (shared, no extra disk space).
SF2="$PREFIX/assets/GeneralUser.sf2"
SYSTEM_SF2=/usr/share/sounds/sf2/FluidR3_GM.sf2
rm -f "$SF2"
if [[ -f $SYSTEM_SF2 ]]; then
  ln -s "$SYSTEM_SF2" "$SF2"
elif [[ -f $REPO/assets/GeneralUser.sf2 ]]; then
  cp -L "$REPO/assets/GeneralUser.sf2" "$SF2"
else
  echo "warning: no General MIDI soundfont found. Install fluid-soundfont-gm," >&2
  echo "         or put a .sf2 file at $SF2" >&2
fi

mkdir -p "$(dirname "$BIN_LINK")"
ln -sfn "$PREFIX/bin/daw-ai" "$BIN_LINK"
# Leave a daw-mcp that someone put there themselves.
if [[ -L $MCP_LINK || ! -e $MCP_LINK ]]; then ln -sfn "$PREFIX/bin/daw-mcp" "$MCP_LINK"; fi

echo "Installing icons, the launcher and the project file type…"
for sz in 256 128 64 48 32; do
  install -Dm644 "assets/icons/daw-ai-${sz}.png" "$ICON_DIR/${sz}x${sz}/apps/daw-ai.png"
done
install -Dm644 assets/icons/daw-ai.svg "$ICON_DIR/scalable/apps/daw-ai.svg"
install -Dm644 packaging/daw-ai-mime.xml "$MIME_DIR/packages/daw-ai.xml"
mkdir -p "$APP_DIR"
sed -e "s|__DAW_AI_BIN__|$PREFIX/bin/daw-ai|g" packaging/daw-ai.desktop.in \
  > "$APP_DIR/daw-ai.desktop"
chmod 644 "$APP_DIR/daw-ai.desktop"
refresh_caches
xdg-mime default daw-ai.desktop "$MIME_TYPE" 2>/dev/null || true

SIZE="$(du -sh "$PREFIX" | cut -f1)"
cat <<EOF

daw-ai is installed ($SIZE in $PREFIX).

- Open Activities and search "daw-ai". Right-click its icon in the dash and
  choose "Pin to Dash" to keep it there.
- Double-click any .daw.json file to open it in daw-ai.
- Run "daw-ai --gui song.daw.json" from a terminal (needs ~/.local/bin on PATH).

If the launcher or file association doesn't appear at once, log out and back in.
To update, pull the latest code and run this script again.
To remove it: $0 --uninstall
EOF
