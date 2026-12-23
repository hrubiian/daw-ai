# Musical collaboration workflow

## Compose, render, revise

Use `compose` for a set of parts in the same display bars. Supply the guide
first, then its followers. Prefer native edits to intermediate scripts. Use
`edit_batch` for exact tick-level edits. See [composition examples](compose.md).

1. Turn the brief into a testable musical intent. Describe who carries the
   pulse, who carries the melody, and what changes by the end of the phrase.
   Write an original motif of two to four bars and an answer. Save the
   pitches, chord movement, rests, and phrasing in editable clips.
2. Make an eight- to sixteen-bar passage. Give each part a job. Establish the
   pulse with a few strong anchors and use deliberate accents, note lengths,
   and timing for weaker notes. Check kick and bass with `compare_groove` if
   the intended relationship is unclear. Use a dry render when an audible
   attack might come from an envelope or echo.
3. Render the passage with `start_listen` and keep its job ID. If your MCP
   client passes audio to your model, use `audition_excerpt` to investigate a
   specific moment. A client may display the excerpt to the user without
   passing sound to the model. In that case, use the render as a listening
   artifact and ask the musician what they hear.
4. Form one hypothesis and make an alternative from the same passage. For
   example, give the flute the second half of a sung phrase. Keep tempo,
   source assets, render bars, and unrelated parts stable. Use
   `prepare_audition` with a question the listener can answer. Present both
   clips as A and B and keep the assigned revisions out of the question.
5. Call `record_audition_choice` only after the listener responds. Use their
   choice and wording, including a tie or neither. Keep the preferred
   revision, or refine the specific problem. Try the next agreed alternative
   before expanding the arrangement. Keep revision hashes and audio so an
   edit can be traced back to the listening result.

### Listening tools

`listen` renders a bar range and returns numerical technical measurements (peak/RMS dBFS, clipping, per-bar loudness, stereo correlation, mono-fold and stereo spectral balance). Treat these as technical diagnostics, not musical judgment.

`audition_excerpt` takes a completed render ID, `offset_seconds` from the start
of the render and `duration_seconds` up to six seconds. It returns mono PCM WAV
audio by default, or stereo PCM WAV when `stereo: true` is passed (use stereo
when checking wide mixes or phase/mono cancellation).

`prepare_audition` takes `first`, `second` (completed render IDs), an
`offset_seconds`, a `duration_seconds` from 5 to 30, and a `question`. It
requires FFmpeg. The clips receive identical short fades at their edges. The
louder clip is attenuated and both clips are lowered as needed for headroom.
The tool remeasures the stereo WAVs, requiring a difference of at most 0.5 LU
and true peaks at or below −2 dBTP. Files and source mappings live in the
project's `auditions/` directory. The listener sees randomized A/B labels.

`record_audition_choice` accepts the audition `id`, `preference` (`a`, `b`,
`tie`, or `neither`), and the listener's optional `comment`. It logs the vote
alongside the render IDs and project hashes. Votes help choose revisions in
this project and do not update a model's weights.

## Task branches

Pick the branch that matches the musician's actual request; do not force
composition rules onto unrelated tasks.

### Administrative edits

For direct housekeeping (changing tempo, renaming, muting/unmuting, fixing a
clip boundary, trimming a region, deleting a track), skip composition exercises
and apply the requested change directly using a checked live batch
(`edit_batch`) or the specific tool. Reinspect if a conflict occurs.

### Melody (Two-Stave Gate)

Use for lead-oriented music (songs, themes, solos, melodic hooks):

1. Write a two-stave reduction first: lead melody + chord/bass foundation.
2. Author rests, varied note durations, anacrusis/pickups, and a two-to-four
   bar motif with a clear answer instead of wall-to-wall uniform notes.
3. Add phrasing with `set_notes` (120 ticks per quarter note; bar length is the
   project's `ticks_per_bar`), `set_pattern_cc`, and `set_legato`.
4. Check technical contour and balance with `analyze_melody` and `listen`
   before orchestrating additional layers.
5. Keep one foreground protagonist clear per section using
   `set_volume_automation`, `set_clip_gain`, and `analyze_mix(lead_track_id=...)`.

### Groove

Use for rhythm-first, beat, or pocket work:

1. Establish the pulse with a small set of strong rhythmic anchors (kick, snare,
   bass) before adding fills or percussion layers.
2. Shape feel through deliberate velocity contrast, ghost notes, note lengths,
   and intentional tick offsets (`set_notes` / `set_steps`) rather than heavy
   random humanization.
3. Use `set_sampler_pad` (`gate=true` when the sample should follow note
   duration) and `set_sampler_variants` for velocity layers and alternate takes.
4. Check scheduled onset alignment with `compare_groove`; use `start_listen`
   with `dry=true` when investigating whether an attack comes from the score or
   an envelope/echo.

### Texture

Use for ambient beds, evolving pads, drones, or arrangement-shape work:

1. Plan section density and dynamic arc across bars rather than stacking every
   part from bar 0; verify shape with `analyze_arrangement`.
2. Create movement over time with `set_modulators` (filter/volume/pan LFOs),
   `set_volume_automation`, `set_clip_gain`, and `apply_spatial_preset`.
3. Leave frequency and stereo space between layers; confirm stereo width and
   mono compatibility with `listen` and `analyze_mix`.

### Sound design

Use when shaping or designing an instrument patch (Surge XT CLAP):

1. Follow the five-step loop: `find_patches` → `load_patch` →
   `describe_sound` → `shape_sound` → `audition_sound`.
2. Use `audition_sound` trait numbers to guide the next tweak, then let the
   musician judge by ear.
3. Use `sound_history` / `revert_sound` to backtrack safely and `print_sound`
   when freezing a rendered audio clip onto the timeline.

### Mix repair

Use when diagnosing mud, harshness, buried leads, quiet bars, or phase issues:

1. Run `check_tracks` over the problem bar range to spot muted/quiet bars,
   sudden level jumps, render errors, and negative stereo correlation.
2. Use `listen_track` for an isolated stereo excerpt of any suspect track
   (including muted tracks without changing saved mute state).
3. Run `analyze_mix` (pass `lead_track_id` when checking foreground clarity) to
   inspect masking, stereo RMS vs mono-cancellation warnings, and LAR.
4. For sustained bowed/wind/brass leads, aim for `+0.5` to `+4.5 dB` LAR, roll
   off harshness (`2–3 kHz`), share room reverb, and tame peaks with gentle
   per-track compression (`set_effects`).

## Research and evaluation

YuE2 reported that experts preferred score-first generation over generation
without symbolic planning in a comparison using the same checkpoint. Its
audio rendering stage is a learned model trained for music. In daw-ai we
can apply the score-first idea and retain edits, while the instruments and
performances still determine what the score sounds like.
[YuE2 technical report](https://arxiv.org/abs/2609.33757)

MusicRL reports that human pairwise preferences improved a music generation
model's listener appeal. Music Arena collects anonymous pair choices with
listener comments. Studies of automatic music metrics find weak agreement on
some human judgments. For daw-ai, these results support comparable listening
examples and measured feedback, with beat, loudness and clipping checks used
for specific production problems.
[MusicRL](https://arxiv.org/abs/2402.04229) · [Music Arena](https://arxiv.org/abs/2507.20900) ·
[Music metric preference study](https://arxiv.org/abs/2506.19085)

Music Flamingo demonstrates specialized audio understanding across harmony,
structure, and timbre tasks. A listener model can offer a second opinion if
it receives the sound, but its reliability for judging a performance or mix
needs to be tested on those decisions. Check observed playback before
attributing a timing problem to either the score or the performer.
[Music Flamingo](https://research.nvidia.com/labs/adlr/MF/)

To measure progress toward human work, use fresh briefs across styles and
equivalent instrument and time budgets. Compare the workflow with and without
iteration before comparing it with musician-made references. Randomize pair
order, match listening level, collect judgments from more than one musician,
and track groove, phrasing, development, timbre, and overall preference. A
single local A/B verifies the workflow and supplies one musical observation.

## Performance notes

The musician's recorded idea and listening feedback should guide development.
When starting from scratch, create an editable 8–16-bar performance before
expanding it into a song. Preserve each accepted version and its audio artifact.

A first passage should establish a groove, a melodic intention and space for an
answer. Write dynamics deliberately: strong arrivals, quieter inner voices,
ghost notes and pickups that lead to an accent. Vary articulation with note
length, repetition, register and rests. Intentional timing can be authored in
note ticks; turn global random humanization down when the phrasing is already
specified. Repeating a pattern while adding layers is only one arrangement
technique, not a default substitute for development.

Use the shared session for live edits and undo. Read the current revision before
changing notes so musician edits are retained. Use granular musical edits or a
validated transaction rather than blindly replacing an old project snapshot.
Label accepted versus engine-applied changes accurately. A late agent response
should not be treated as a real-time note scheduler.

Sampler pads can carry soft/hard velocity layers and alternate takes through
set_sampler_variants. Different attacks and articulations are preferable to
turning down one identical sample for every ghost note. Recorded performances
can supply those takes; synthesized variants remain synthesized sounds. The GUI
exposes these choices in FX and supports velocity adjustment on notes/steps.
SoundFont/CLAP instruments still depend on their own sample/articulation quality.

Render an excerpt with start_listen and let the musician audition it. If making
an A/B comparison, identify whether it tests one variable or a complete musical
rewrite, and use comparable delivery gain without flattening the dynamics.
Analysis can identify clipping, gross level imbalance and other technical
problems; it cannot verify feeling or musical quality. Record only the user's
own ratings. Ask for focused feedback on groove, phrasing or timbre, then make
one coherent revision.

### Blending sustained leads (violin, sax, trumpet)

Sustained bowed, woodwind, and brass instruments concentrate continuous energy
in the 1.5–6 kHz ear-sensitivity region, so they read much louder and harsher
than decaying rhythm instruments (drums, bass, piano, harp) at the same peak
or RMS level:

- **Aim for the `+0.5` to `+4.5 dB` LAR sweet spot** in `analyze_mix`:
  higher ratios (`> +4.5 dB`) feel pasted on top of the rhythm section rather
  than playing inside the same room.
- **Prefer `p` / `mp` velocity layers and warm filtering**: avoid close-miked
  `f` glare or upper-mid EQ boosts; roll off gently (`cutoff` `0.65–0.82`) and
  dip `2–3 kHz` (`-1.5` to `-3.0 dB`) so the bow, reed, or brass edge melts
  into the piano and bass bed.
- **Share the room**: give sustained leads slightly more send reverb than the
  rhythm pulse so they sit back into a natural acoustic stage.
- **Smooth peaks with gentle per-track compression**: use `set_effects` (e.g.
  `comp_threshold: -26..-18`, `comp_ratio: 2.5..4.0`, `comp_attack_ms: 8..15`,
  `comp_release_ms: 120..180`) on dynamic solo leads so resonant high notes and
  bow/breath surges are tucked down smoothly without forcing the whole fader
  down.

Current limits include persisted sustain/expression curves, plugin
transport/latency support and hardware MIDI timing qualification. These should
be addressed through specific musical use cases and playback tests. A framework
rewrite alone does not solve performance or composition quality.
