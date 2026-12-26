# Install daw-ai

Set up daw-ai for your platform and play **First Light**, the included demo.

## Linux

Building on Linux needs a recent stable Rust and a few system libraries
(Debian/Ubuntu names):

```bash
sudo apt-get install -y libasound2-dev libxkbcommon-x11-dev libwayland-dev \
  libvulkan-dev libxcb1-dev libfontconfig1-dev libssl-dev pkg-config fluid-soundfont-gm
```

From the repository, open **First Light**, an eight-bar demo that uses only
the default General MIDI SoundFont:

```bash
./fetch-assets.sh --quickstart
cargo run --release --locked -- --gui examples/quickstart.daw.json
```

The setup links the distribution's FluidR3 GM SoundFont to `assets/GeneralUser.sf2`
if needed. On other Linux distributions, put a General MIDI `.sf2` file at that
location. Press **Space** to play the demo.

If you hear silence, run `cargo run --release --locked -- doctor examples/quickstart.daw.json`
to check the project, SoundFont, output configuration, MIDI inputs and CLAP paths.
Use `doctor --headless` to skip hardware checks. For a render without audio hardware,
run `cargo run --release --locked -- examples/quickstart.daw.json --export-wav first-light.wav`.

`ffmpeg` is optional (needed for MP3 export); Surge XT is optional
(sound design from words through the MCP server).

### Install as a desktop app

To start daw-ai from the applications menu instead of a terminal, run:

```bash
./install-desktop.sh
```

It builds a release binary and installs it for your user, without `sudo`:

- the app, in `~/.local/share/daw-ai` (it keeps working if you move or rebuild
  the repository);
- a **daw-ai** launcher in the applications menu, which you can pin to the dash;
- `daw-ai` and `daw-mcp` (the server that agents use) commands in `~/.local/bin`;
- the `.daw.json` file type, with daw-ai as its default app, so double-clicking
  a project opens it.

The install takes about the size of the binary. The soundfont is linked from
the distribution's `fluid-soundfont-gm` package rather than copied. Add `--nam`
to include Neural Amp Modeler support. Run the script again after pulling
changes to update the installed copy, and `./install-desktop.sh --uninstall` to
remove it (your projects and settings stay).

### Build a .deb package (Debian, Ubuntu)

To install system-wide with your package manager, or to give daw-ai to someone
without a Rust toolchain, build a package:

```bash
packaging/build-deb.sh
sudo apt install ./target/debian/daw-ai_0.2.6_amd64.deb
```

The package is about 13 MB (45 MB installed). It provides the same launcher,
`daw-ai` and `daw-mcp` commands and `.daw.json` file type as `install-desktop.sh`, and `apt`
pulls in the libraries and the recommended General MIDI soundfont. Remove it
with `sudo apt remove daw-ai`. Use either the package or `install-desktop.sh`,
not both: a per-user install takes precedence over the package's launcher, so
run `./install-desktop.sh --uninstall` first. Add `--nam` to build with Neural
Amp Modeler support.

- GNOME/Wayland: the launcher and `./run-gui.sh` both run under XWayland for a
  normal resizable window. Native Wayland also has client window controls.
- Terminal UI: `cargo run --release --locked -- examples/quickstart.daw.json` ([TUI guide](tui.md)).
- See [Examples](../examples/README.md) for the longer, sample-based MCP demo.

## macOS

1. Install [stable Rust](https://rust-lang.org/tools/install/) and [Xcode](https://developer.apple.com/xcode/).
   Open Xcode once to finish installing its components. Select its developer
   tools in Terminal. The desktop build uses Xcode's Metal shader compiler.

   ```sh
   sudo xcode-select --switch /Applications/Xcode.app/Contents/Developer
   ```

   If Xcode reports a missing Metal Toolchain, install it with
   `xcodebuild -downloadComponent MetalToolchain`.
2. From the repository root, download [GeneralUser-GS.sf2](https://github.com/mrbumpy409/GeneralUser-GS/blob/main/GeneralUser-GS.sf2)
   and save it as `assets/GeneralUser.sf2`. An existing General MIDI `.sf2`
   at that path also works.
3. Build the app, then launch **First Light**. Press **Space** to play.

   ```sh
   cargo build --release --locked -p daw-ai
   ./target/release/daw-ai --gui examples/quickstart.daw.json
   ```

## Windows

For the portable x64 build, extract the ZIP and double-click `Open daw-ai.cmd`.
Keep `assets` next to `daw-ai.exe` so the included SoundFont is available.

To build from source, install [stable Rust for Windows](https://rust-lang.org/tools/install/)
and the [Visual Studio C++ build tools](https://rust-lang.github.io/rustup/installation/windows-msvc.html)
with a Windows SDK. The native release build needs the SDK's x64 `fxc.exe`.
Set `GPUI_FXC_PATH` to its full path if the build cannot find it. Place a General
MIDI `.sf2` at `assets/GeneralUser.sf2`, then run this in PowerShell from the
repository root.

```powershell
cargo build --release --locked -p daw-ai -p daw-mcp
.\target\release\daw-ai.exe --gui .\examples\quickstart.daw.json
```

On Windows, run `daw-mcp.exe` from the folder containing `assets` and pass a
saved `.daw.json` file for file-based collaboration. Live sessions use Unix
sockets and are available on Linux and macOS.

[Continue with the basic workflow](../README.md#basic-workflow).
