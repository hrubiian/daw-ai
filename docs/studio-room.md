# Studio Room

[Live sessions](live-collaboration.md) · [Structured `compose` API](compose.md)

**Give the musician one place to rehearse and one song to keep.** Pick a player, give a cue, hear the answer in the groove, then open the exact notes in Arrange. A room should feel like a rehearsal because the band listens, waits for the right entrance and remembers what the musician asked it to preserve.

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

| Try this | What to listen for |
|---|---|
| Choose **Add player → Start with drums only**. Press **Play**. Try “half-time with a fill” and **Keep B**. | Does the fill land without restarting the beat? |
| Add Bass. Choose **Lock to kick**, then **Try this part**. Switch A/B, keep one take and click the blue clip. | Do the bass attacks land with the new kick? Change one step in Arrange, switch back to Room and undo. |
| Add Keys and Guitar. Ask the Producer to **Trade phrases**, then try **Wider mix** with the Engineer. | Is the musical answer clearer? Does the center hold? Compare these changes separately. |
| Choose **Follow me → Try a riff → Rhythm + melody → Try with band**. Then use Record keys, MIDI input, a mic or an imported clip. | Listen to the guide alone and then with the kick and bass. Vary Feel. The guide should retain its timing even at 0% follow strength. |
| Export after keeping a take. Open the downloaded `.daw.json` in daw-ai. | Check note positions, instruments, pans and the loop. The DAW soundfont will differ from the browser synth. |

The demo uses four bars in 4/4, an A minor progression and one seat per instrument. It starts with a trio. A new player enters with an editable starter part. The ruler seeks, a clip opens its bar, and Space controls the transport outside text fields. Ctrl/Cmd+Z undoes a kept edit. Use Shift to redo. The history lasts for this tab and stores up to 50 undo steps.

Microphone and MIDI access depend on the browser and device. The prototype requests access only from the matching button. Play a clean solo phrase. The first detected attack becomes the start of the loop. Audio analysis estimates attacks and single pitches, with A as a marked fallback in the take summary. A distorted chord can produce a convincing wrong note. **Keep the original recording separately.** The demo exports editable note sketches and mixer settings. Raw recordings, audition drafts, history and solo stay out of the export. To move a loop into daw-ai, export it and open the saved project.

## Changes worth making in the existing GUI

| Priority | Interaction today | Proposed change | Test with a musician |
|---|---|---|---|
| 1 | The transport mixes playback, key, loop, sync and view controls in a scrolling row. | Pin Play, Record, bar/beat and the loop. Give Arrange and Room one persistent switch. Keep Mixer as a panel that can open under either. Move setup and rare commands into an overflow menu. | At 800 × 480 record, stop and change views without scrolling the transport. |
| 2 | A 460 px track header competes with the timeline. Many actions need a small target. | Offer a compact row with color, name, meter, mute, solo and arm. Show routing, effects and instrument details for the selected track. Preserve a full row option. | At 1280 × 800 the musician can see an eight-bar phrase and adjust one channel without closing the editor. |
| 3 | Comments describe intent but the next agent action lives elsewhere. | Add **Cue this player** to the clip and track context menus. Pin the target, bars, guide and protected parts above the input. A comment remains a note until explicitly sent. | Start on Bass at bars 9–12, click Keys, then send. Keep the original target visible or ask the musician to retarget. Never send to Keys by accident. |
| 4 | A status line carries several kinds of information. Receiving an edit and hearing it happen at different times. | Show a small status on the affected part. Use **Preparing**, **Next bar 9**, **Auditioning**, **Kept** and **Needs review**. Keep errors visible with a recovery action. | Delay a reply by a bar. The current loop continues and no indicator claims the new part has sounded yet. |
| 5 | Composer, mix and recording actions share the same workspace. | Provide a focus mode with just players, one large cue field and transport. Restore the original zoom, dock heights, selection and playhead on return. Offer a keyboard list with the same controls as the stage. | Space in a cue inserts a space. Esc cancels a draft. Leaving Room while recording preserves the armed track. |
| 6 | Similar-looking clips can be repeated instances of one pattern. | Every generated edit defaults to **This occurrence**. Show repeat count and offer an explicit **All repeats** action. History entries jump to their exact range. | Change the third chorus. Compare the first and second chorus note events before and after undo, save and reopen. |

Keep the current track colors, gain gestures, instrument browser, stereo meters and keyboard navigation. On small screens the stage can collapse to a player list. Stage positions are visual by default. A separate, clearly labeled spatial editing mode can map left/right to pan and distance to a proposed level and room-send change. Always show the values and audition before keeping a spatial move.

## How a rehearsal should behave

### Everyone gets the same brief

> Bars 9–12. My guitar is the lead. Preserve the first pickup and the rest before bar 12. Drums, follow my accents without filling the pause. Bass, answer the kick and stay out of the upper register. Keys, sit out until bar 11.

Pin this brief once. Each player sees the shared pulse, chords, foreground, recent decisions, protected material and only the neighboring parts needed to answer. A lock protects the named events or mix parameters even when an agent proposes a group change. The musician can always edit the source.

| Role | Musical decision | What it may propose | What stays fixed by default |
|---|---|---|---|
| Player | What should I play, and where should I leave space? | One assigned part, articulation, velocity and timing within the selected range | Other players, source performance, master and global tempo |
| Producer | What deserves attention? Would removing something help? | Section order, entrances, rests, accent patterns, instrument handoffs and coordinated alternatives | Protected takes, recorded source bytes and mix settings |
| Engineer | What is hiding an intended accent or obscuring depth? | Gain, pan, EQ, ambience, automation, mono compatibility and headroom for the approved arrangement | Notes, tempo, form and creative intent |
| Musician | Does this serve the song? | Keep, revise, reject, protect or invite another response | No preference is inferred from silence |

**The producer should sometimes recommend leaving the loop alone.** Start with one observation and one reversible change. For example, let the guitar pickup carry bar 12 by resting the bass for the last two beats. Compare that against the original at matched levels. Ask whether the pause feels intentional. Then have the engineer check the kept arrangement. Discard an earlier mix proposal if its arrangement changed.

### Two directions of collaboration

- **Direct the band.** The engine can start a prepared local drum pattern immediately. A free-text cue requests a draft for a later musical boundary. Show its target entrance. If the answer is late, repeat the existing part and offer the next valid boundary. The player must be able to cancel before entry.
- **Follow the musician.** Record one complete pass to a protected source. Start with MIDI timing and dynamics. For audio, propose beat anchors and an optional single-note contour. Let the musician move the first downbeat, mark a pickup, halve or double the pulse and preview the guide. For uncertain pitch use rhythm only or ask for the chord. Keep project tempo fixed until the musician explicitly accepts a tempo map.
- **Choose how to follow.** Offer **Accents**, **Groove**, **Chords** and **Answer melody**. A drummer can use only onsets. A bassist can lock to the approved kick. A pianist can leave space around the melody. Distinguish variation strength from how tightly to follow the guide. Preserve the lead and rests. Start with phrase-by-phrase response. Continuous live tempo following needs a separate latency and stability study.
- **Stay in control.** Default to temporary auditions. An optional continuous rehearsal mode can let proposals rotate through an audition buffer while the loop plays. **Keep last pass** commits exactly what was heard. **Hold band** suspends future responses. The transport and emergency stop always work locally.

## One project, two views

Room and Arrange should subscribe to the same session, track IDs, transport and revision. Both display the same temporary overlay during an audition. Use a dotted outline and an A/B label in Arrange. A local edit remains available during rehearsal. If it invalidates the comparison, return to the last committed audio and retain the draft for review.

```mermaid
flowchart TD
    Cue["Player cue or finished take"] --> Scope["Pin source, range and locks"]
    Scope --> Draft["Prepare an editable proposal"]
    Draft --> Valid{"Source still current?"}
    Valid -->|No| Review["Keep current loop and refresh"]
    Review --> Scope
    Valid -->|Yes| Ready{"Prepared in time?"}
    Ready -->|No| Wait["Repeat and select next boundary"]
    Wait --> Valid
    Ready -->|Yes| Compare["Audition in both views"]
    Compare --> Decision{"Musician chooses"}
    Decision -->|Discard| Clear["Clear draft only"]
    Decision -->|Revise| Scope
    Decision -->|Keep| Check{"Commit still valid?"}
    Check -->|No| Review
    Check -->|Yes| Commit["One shared undo step"]
    Commit --> Applied["Show applied after engine acknowledgement"]
```

### Agent and engine contract

1. **Give the agent a way to receive a cue.** The existing stdio MCP server exposes tools to a client. Saving a track comment does not wake a model. First support **Copy cue** with the assignment, selected range and constraints for a connected client. Next introduce an opt-in bridge that claims pending cues and returns structured drafts. Show connection state, cancel and timeout. Keep the DAW useful without the bridge. No provider credentials in songs.
2. **Use one coordinator initially.** Give a single model the roles it needs for the cue. Inspect the song once with `inspect_context`. Reuse the same bounded context for a whole group. If bass depends on a new kick, supply the candidate kick events before generating bass. Independent answers can run concurrently. Assemble one proposal and reject conflicting edits. Individual role sessions must never race to replace the song.
3. **Pin the work.** A proposal needs a cue ID, document generation, base revision, target track IDs, start/end ticks, protected regions, source take and render IDs, role, typed edits, requested entry, expiry and short rationale. Use project musical time. In 4/4 with 480 ticks per bar, display bars 9–12 are `[3840,5760)`. Store explicit listener choices separately from project edits.
4. **Separate validation, audition and commitment.** The existing `edit_batch` preview can validate supported live edits. Audible, nonpersistent draft playback requires a separate implementation. Use pinned `listen_section` jobs for the committed source and add immutable draft rendering with the same lead-in, effects and asset checks. Provide dry and full-mix evidence. Test mono and stereo. Label measurements alone and require real listening for claims of taste.
5. **Keep the engine in charge.** Prepare data away from the callback. Validate document, revision, transport generation, scope and resources again at entry and commit. Queue only complete proposals. A resource change that currently requires pause stays pending until paused and prepared. A repeated operation ID cannot create a second edit. A late, disconnected or cancelled agent cannot stop recording or silently edit the file.
6. **Track the difference.** Each kept change shows actor, brief, affected bars, added or removed notes, controller or mix changes, base and resulting revision, and whether the engine applied it. One accepted group produces one undo operation. Keep optional room layout separate from musical state. Never store raw model conversations, microphone streams or audio buffers inside a project JSON document.
