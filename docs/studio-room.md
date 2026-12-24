# Studio Room

[Live sessions](live-collaboration.md) · [Structured `compose` API](compose.md)

**One place to rehearse and one song to keep.** Pick a player, give a cue, hear the answer in the groove, then open the exact notes in Arrange. Room and Arrange show the same song. A proposed take stays separate from it until you choose **Keep**.

![A cue for the bass player, limited to bars 5 to 8](../assets/screenshots/studio-room.png)

## Try a native bass rehearsal

Start with a disposable copy of Quickstart. Run the following from the repository root on a machine with sound output and a working soundfont.

```sh
demo=$(mktemp -d)
cp examples/quickstart.daw.json "$demo/song.daw.json"
cargo run --locked -- --gui "$demo/song.daw.json"
```

1. Switch to **Room**, choose **Bass** and open **Cue player**. Use **Earlier**, **Later** and the length controls to select display bars **5–8**. Leave **This occurrence** selected and choose the drum kit as guide.
2. Enter “Keep the kick alignment. Drop the last bass pickup.” Choose **Copy cue**. This places the direction, scope, selected notes and available guide timing on the clipboard. Included comments are optional. Nothing is sent automatically.
3. Leave the composer open. Give that brief to an external model and copy its plain JSON reply, without code fences, then choose **Paste reply**. If the song or cue changed, copy a fresh cue first.
4. Enable a loop covering all eight bars. Start playback and select **Take B**. It enters on the chosen beat or bar inside the cued range. **Hold band** delays a pending entrance. Switch to **Original** to compare. B should omit only the last bass pickup in the second pass.
5. After the engine reports the switch, use **Keep**. Check the notes in Arrange, undo once, redo, save and reopen. Expect 12 then 11 bass notes with the drums and keys unchanged.

**Live MCP path.** Use **Queue for client** or **Send cue** instead of the clipboard. An external client must claim the cue with `claim_cue` and return typed edits with `return_cue_draft` under the same client ID. The host validates the edits and owns playback confirmation. An empty poll gives no evidence that a model is listening. If the local socket is unavailable, use the clipboard path.

For a shorter reply, use the [compact Studio Room draft format](compose.md#studio-room-drafts). Claim with `compact: true` and return a single `part` for this occurrence. The host supplies the cue range.

For the Quickstart example, use `daw-mcp --live` with a single open session. Inspect the session, claim the request and verify that Bass is still using `bass_phrase` at zero-based bars `[4, 8)`. Take `cue_id` from `claimed_cue.id` and copy its `base_revision` and `base_hash`. Supply one unique reply ID, an actor and a label. Send one `set_notes` edit on `bass_phrase` with the complete 11-note list, relative to bar 5. The host splits the repeated clip. Do not send a track-wide edit or any comparison IDs. If the base changes, request a fresh cue.

**Current scope.** Manual proposals cover arranged piano-roll players and occurrences, up to 512 notes. Large or unavailable guides can be omitted from the brief. Comparison switches live sequenced events, and an engine acknowledgement confirms a scheduled switch.

**Freezing.** Freeze renders a player to audio to save CPU. Edit a frozen player and playback returns to the edited part. A player that is ducked by a sidechain cannot be frozen, because the ducking would be lost. Clear the sidechain first.
