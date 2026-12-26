# Desktop UI and mixing

Select **Mixer** in the transport to open the channel strips between the
arrangement and the editor. On shorter windows, select a bottom tab to return
to the editor. Drag the divider above a panel to resize it when both are shown.
**Expand ⛶** expands the timeline. Switching views (**Arrange** / **Room**)
preserves playback.

The transport bar centers **Play**, **Stop**, **Rec**, and the live **time / bar**
display. Click the BPM readout to type an exact tempo, or click **Tap** repeatedly
for tap tempo.

Open **Settings** (**Ctrl+,**) for Appearance, Audio, MCP Configuration, MIDI,
Plugins, and Assets. A new default SoundFont is used after a restart.
The samples folder is where file pickers open, and exports go to the exports
folder instead of the project's `renders/` when you set one.

Drag the bottom edge of any track header to resize that track (double-click to
reset), use **Height − / +** or **Ctrl+Shift+Wheel** to scale all track heights,
and drag the vertical divider on the right edge of the track headers to widen or
narrow the header column.

Each channel shows its name, instrument, level in dB, pan, mute/solo, reverb and
echo sends, and a live peak meter. Use +/− or the wheel over a level bar; Shift
makes fine changes. Effects… opens the selected channel's effects overlay.
Shared Reverb/Echo returns expose level, mute and effect settings. The master
shows the actual post-limiter output meter, without an unsupported gain control.
Auto balance runs the existing background analysis and rejects stale results.

The master stays visible. Wide windows also pin the returns; on narrower
screens they scroll with the tracks. Scroll sideways for additional channels
and vertically in short windows. Full names remain available as tooltips.

Hover over **Browse instruments…** in the header or press **Ctrl+K** to search.
The transport, patterns and editors scroll when they overflow. Native
window controls support minimize/maximize/close and resizing. Unsaved work is
protected by a close prompt and conflict-checked saves. Effects/menu overlays
consume pointer events instead of activating covered track controls.

See [Creative effects](creative-effects.md) for inserts, spatial controls and
CLAP limitations, and [Live collaboration](live-collaboration.md) for shared
undo, revision conflicts, diagnostics and recoverable saving.

Run `cargo test -p daw-gpui --lib --locked` for device-free render/interaction
regressions. Coverage includes control isolation, undo, effects navigation,
last-channel access after scrolling/resizing, and playback/pattern preservation.
Hardware playback depends on the selected device and compositor.
After updating the binary, save your work and restart an existing GUI process.

## Audio clip editing & Clip View

Select an **Audio** track, move the playhead to the start position, and choose
**Import** in the toolbar or **File → Import Sample…** to place a WAV or MP3 clip.
On Sampler tracks, use **Load sample** on a pad to trigger a WAV or MP3 with MIDI
notes.

Click an audio clip to select it, or double-click it to open the **Clip** dock:

- **Crop:** Drag the left or right edge handles (respects the toolbar **Grid Snap**
  setting; hold **Alt** while dragging to bypass snap).
- **Squeeze / Expand (Time-Stretch):** Drag the bottom-right accent corner handle
  (or hold **Shift** while dragging the right edge), or use **÷2 Squeeze**,
  **×2 Expand**, and **±10%** in the Clip dock. Toggle between **Pitch-Preserve**
  and **Tape / Varispeed** mode per clip.
- **Reverse, Fades & Gain:** Toggle **Reverse** (`⇄ REV`) in the Clip dock or
  right-click menu. Adjust **Fade In / Fade Out** and clip **Gain** (up to
  +12 dB) in the Clip dock.
- **Split & Clipboard:** Press **Ctrl+E** to split at the playhead, **Ctrl+X** to
  cut, **Ctrl+C** to copy, **Ctrl+V** to paste at the playhead, **Ctrl+D** to
  duplicate, and **Delete / Backspace** to remove. Right-click any audio clip for
  the full action menu.

## Sharing a song

A song file names its sounds but does not contain them. To send a song to someone,
choose **File → Save Copy with Sounds…** and pick a place. daw-ai makes a new folder
with the song, the sounds it uses and a `READ ME.txt`. Send that folder, or a zip of
it. The open song stays where it is.

- Sampled instruments bring only the samples they play, and the license files that
  come with them. Check a library's license before you publish its sounds.
- Plugins cannot be included. `READ ME.txt` lists the ones to install. Tracks on the
  default SoundFont can sound different on another computer.
- Missing sounds, and files that are not sounds, are left out and named in the
  status bar and `READ ME.txt`.

## Laptop keys in the Piano Roll

Open an instrument pattern in **Piano Roll** and click **Laptop keys** or press
`l`. The keys `z x c v b n m` play C4 through B4 and `q w e r t y u` play C5
through B5. The sharps are `s d g h j` and `2 3 5 6 7`.

Each press previews a note and enters it at the highlighted sixteenth-note step.
Click a grid column or use **←** and **→** to move the entry cursor. Press `l`
or **Esc** to return to mouse editing.

## Track comments

Right-click a track header and choose **Add comment** to leave a note about the
whole track. Right-click a clip or an empty spot in the arrangement to pin the
comment to the bar under the pointer. Each location holds one comment. Click the
speech bubble to edit or delete it. **Enter** saves and **Shift+Enter** adds a
line break.

Comments are saved in the project. A connected MCP agent sees them in
`project_summary`. Ask it to read the comments when you want it to act on them.
