# Compose editable parts in one MCP call

Use `compose` to write a passage across existing instrument tracks. The Rust host expands compact notation into ordinary piano-roll notes and arrangement clips. A player can edit the result immediately. No generator script, new project format or model provider is required.

## Try a drum and bass loop

Use a disposable default song. The default song has starter clips on `t1` and `t2`, so this example explicitly replaces both. For another song, get the actual track IDs with `inspect_context` and omit `replace` unless the musician wants to change an occupied passage.

Build the server with `cargo build --locked -p daw-mcp`. After upgrading, restart the server and the live DAW so they both understand the new edit. Configure the MCP client with `target/debug/daw-mcp my-song.daw.json` for file mode or `target/debug/daw-mcp --live` for the desktop session.

Pass this object as the arguments to `compose` in file mode.

```json
{
  "bars": [1, 8],
  "parts": [
    {"track": "t1", "mini": "bd*4, ~ sd ~ sd, hh*8", "replace": true},
    {"track": "t2", "root": "A", "scale": "minor", "rhythm": "1..13..15..13..1", "humanize": 0.12, "follow": "kick", "replace": true}
  ],
  "preview": true
}
```

The preview returns counts of 112 drum notes and 64 bass notes. It validates the entire edit without saving or playing audio. A commit produces the same 176 notes with an unchanged base. Receipts contain track IDs, pattern IDs and counts. Use the existing listening tools to audition the result.

| Mode | How to commit |
|---|---|
| File | Remove `preview` and pass the preview's `hash` as `expected_hash` to detect intervening edits. The value `"missing"` means a new file. Writes use the normal checked atomic save and backup path. |
| Live | Include `expected_revision` from the latest inspection and a unique `operation_id` for **each** request. To commit, remove `preview` and use a fresh ID. A network retry of the same operation uses the same ID and payload. All parts share one undo step. Save the DAW session normally. |

A revision conflict requires a fresh inspection. Check `applied_revision` before assuming playback reflects a live commit. A successful preview reserves no bars. Direct composition commits immediately unless previewed. For a Studio Room proposal awaiting a musician's approval, use the separate cue workflow.

## Writing parts

**Bar numbers are one-based and inclusive.** `[5, 8]` selects four display bars, equivalent to zero-based `[4, 8)` in range tools. Each part repeats its written cycle to fill the range. Use `|` between bars. A written cycle cannot exceed the requested length.

| Field | Meaning |
|---|---|
| `track` | Existing unfrozen MIDI or drum track ID. Each target appears once. |
| `rhythm` | Equal divisions of each bar. Digits 1–9 are scale degrees, `.` is rest and `-` extends the preceding note. `1-3.\|5..8` alternates two bars. |
| `root`, `scale` | Defaults to the song key in octave 2 and the song scale. Use `Eb3` to specify an octave. Supports major, minor, modes, harmonic minor, major/minor pentatonic, blues and chromatic scales. Use underscores in multiword names. |
| `mini` | Alternative to degree notation. Use drum names, pitches or MIDI numbers. Spaces divide a bar, `~` rests, commas layer parts, `*n` repeats and brackets subdivide. `a3, c4, e4` plays a chord. `bd(3,8)` distributes three hits over eight steps. Do not combine with root, scale, rhythm or follow. |
| `follow` | `"kick"` uses pitches 35 and 36 on the single drum track. A track ID uses all distinct note starts on that track. Put a newly written guide first. Without a rhythm, play the root at every guide attack. With a rhythm, snap each onset to the nearest attack in its bar within half a step. Unmatched notes stay in place. |
| `vel`, `humanize` | Base velocity 1–127, default 96. Deterministic velocity variation 0–1, default 0. The guide uses pattern swing before global playback timing variation. |
| `replace` | Defaults to false. Allows one existing clip to be replaced from its start or a subrange of one bar-aligned piano roll to be isolated. Other placements of a reused source remain intact. Multiple intersecting clips, partial edge cuts and ambiguous guides are rejected. |

For example, add a bass line following an existing kick in bars 9–12.

```json
{"bars":[9,12],"parts":[{"track":"t2","root":"A1","follow":"kick","vel":88}]}
```

Each request accepts 1–16 parts, 1–64 bars, up to 2,048 notation bytes per part and 8,192 notes total. Invalid parts roll back the whole request. Arrange implicit looping patterns before composing. For exact offsets, controller data, or changes spanning multiple existing clips, use the dedicated editing tools.

## Studio Room drafts

For a musician's cue, claim it using `claim_cue` with `{"client_id":"player","compact":true}`. This omits the rest of the queue from the model's reply. If the claim is empty, wait for a new cue. For **This occurrence**, call `return_cue_draft` with the usual claim identifiers, actor and label. Supply one `part` instead of `edits`. Replace the example identifiers and base values below with the real claim.

```json
{
  "cue_id": "cue-7", "client_id": "player", "reply_id": "take-1",
  "base_revision": 5, "base_hash": "<claimed base_hash>",
  "actor": "player:bass", "label": "Bass on kick",
  "part": {"track": "bass", "root": "A1", "follow": "kick"}
}
```

The host takes the range from the cue, checks the player and any selected guide, and creates a private candidate. The response contains only the status, IDs and revision. The musician must audition and Keep the candidate to change the song. Use the original typed edits for all-repeats requests. Existing callers that provide `edits` keep the original response format.

## Request size and regression checks

For the first example in live mode, omit `preview`, set `expected_revision` to 0 and `operation_id` to `groove-1`. The compact tool name and arguments occupy 281 UTF-8 bytes. The equivalent explicit batch uses 8,896 bytes, with two piano rolls and two clip placements. Using the o200k_base vocabulary, that is 95 versus 3,096 tokens for this particular example. The test compares final project hashes. This measures a request, excluding schemas, transport envelopes and replies. Actual end-to-end time depends on the client, model and session.

```sh
cargo test --locked -p daw-core --lib composition::tests
cargo test --locked -p daw-mcp --lib compose::tests -- --nocapture
cargo build --locked -p daw-mcp
python3 scripts/test-mcp-protocol.py
```
