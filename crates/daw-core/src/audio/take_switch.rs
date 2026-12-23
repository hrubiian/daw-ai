//! H4 · Beat/bar-quantized take switching across pre-aligned immutable stereo
//! excerpts prepared off the audio callback. Shared by GPUI and TUI frontends.
//!
//! Invariants:
//! - Excerpts are prepared and aligned off-callback (`AlignedTakeDeck::prepare`).
//! - `render_block` performs zero heap allocations and zero file I/O.
//! - Switching between takes happens at the exact next beat or bar boundary on
//!   the shared continuous playhead — no seek, no gap, no transport restart,
//!   and no doubled playback (only a brief 3 ms linear crossfade at the join).

use anyhow::{ensure, Result};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchQuantize {
    NextBeat,
    NextBar,
}

#[derive(Clone, Debug)]
pub struct AlignedTake {
    pub id: String,
    pub label: String,
    pub draft_hash: String,
    pub left: Arc<Vec<f32>>,
    pub right: Arc<Vec<f32>>,
    pub sample_rate: u32,
}

struct PendingSwitch {
    target_idx: usize,
    at_frame: u64,
}

struct ActiveCrossfade {
    from_idx: usize,
    frames_done: usize,
    total_frames: usize,
}

/// Real-time-safe synchronized take switcher over aligned stereo loop excerpts.
pub struct AlignedTakeDeck {
    takes: Vec<AlignedTake>,
    common_frames: usize,
    sample_rate: u32,
    frames_per_beat: usize,
    frames_per_bar: usize,
    fade_frames: usize,
    active_idx: usize,
    /// Monotonic total frames rendered (never resets on take switch!).
    total_frames_rendered: u64,
    /// Current loop sample cursor inside `[0, common_frames)`.
    cursor: usize,
    pending: Option<PendingSwitch>,
    crossfade: Option<ActiveCrossfade>,
    switch_count: u64,
}

impl AlignedTakeDeck {
    /// Prepare aligned take excerpts off the audio callback. All takes must
    /// share the same positive sample rate and have at least one frame.
    pub fn prepare(
        takes: Vec<AlignedTake>,
        bpm: f64,
        time_signature: [u8; 2],
    ) -> Result<Self> {
        ensure!(!takes.is_empty(), "AlignedTakeDeck requires at least one take");
        let sr = takes[0].sample_rate;
        ensure!(sr > 0, "sample_rate must be positive");
        let mut common_frames = usize::MAX;
        for take in &takes {
            ensure!(
                take.sample_rate == sr,
                "take '{}' sample rate {} != expected {}",
                take.id,
                take.sample_rate,
                sr
            );
            let len = take.left.len().min(take.right.len());
            ensure!(len > 0, "take '{}' has zero frames", take.id);
            common_frames = common_frames.min(len);
        }
        let bpm = bpm.clamp(20.0, 400.0);
        let beat_sec = 60.0 / bpm * (4.0 / f64::from(time_signature[1].max(1)));
        let bar_sec = beat_sec * f64::from(time_signature[0].max(1));
        let frames_per_beat = ((beat_sec * f64::from(sr)).round() as usize).max(1);
        let frames_per_bar = ((bar_sec * f64::from(sr)).round() as usize).max(frames_per_beat);
        let fade_frames = ((f64::from(sr) * 0.003).round() as usize).clamp(1, 512);
        Ok(Self {
            takes,
            common_frames,
            sample_rate: sr,
            frames_per_beat,
            frames_per_bar,
            fade_frames,
            active_idx: 0,
            total_frames_rendered: 0,
            cursor: 0,
            pending: None,
            crossfade: None,
            switch_count: 0,
        })
    }

    pub fn active_index(&self) -> usize {
        self.active_idx
    }

    pub fn active_take(&self) -> &AlignedTake {
        &self.takes[self.active_idx]
    }

    pub fn switch_count(&self) -> u64 {
        self.switch_count
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn common_frames(&self) -> usize {
        self.common_frames
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Queue a synchronized switch to `target_idx` at the next beat or bar
    /// boundary on the continuous playhead. Repeated calls before the boundary
    /// cleanly update the pending target without seeking or doubling playback.
    /// Returns the monotonic frame index where the switch will occur.
    pub fn queue_switch(&mut self, target_idx: usize, quantize: SwitchQuantize) -> Result<u64> {
        ensure!(
            target_idx < self.takes.len(),
            "take index {target_idx} out of range ({} takes)",
            self.takes.len()
        );
        let grid = match quantize {
            SwitchQuantize::NextBeat => self.frames_per_beat as u64,
            SwitchQuantize::NextBar => self.frames_per_bar as u64,
        };
        let next_boundary = ((self.total_frames_rendered / grid) + 1) * grid;
        self.pending = Some(PendingSwitch {
            target_idx,
            at_frame: next_boundary,
        });
        Ok(next_boundary)
    }

    /// Render `frames` samples into `out_l`/`out_r` (RT-safe: zero allocations).
    pub fn render_block(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = out_l.len().min(out_r.len());
        for i in 0..frames {
            if let Some(pending) = &self.pending {
                if self.total_frames_rendered >= pending.at_frame {
                    let next_idx = pending.target_idx;
                    self.pending = None;
                    if next_idx != self.active_idx {
                        let prev = self.active_idx;
                        self.active_idx = next_idx;
                        self.switch_count += 1;
                        self.crossfade = Some(ActiveCrossfade {
                            from_idx: prev,
                            frames_done: 0,
                            total_frames: self.fade_frames,
                        });
                    }
                }
            }

            let cur_take = &self.takes[self.active_idx];
            let mut l = cur_take.left[self.cursor];
            let mut r = cur_take.right[self.cursor];

            if let Some(mut cf) = self.crossfade.take() {
                let t = cf.frames_done as f32 / cf.total_frames as f32;
                let from_take = &self.takes[cf.from_idx];
                l = from_take.left[self.cursor] * (1.0 - t) + l * t;
                r = from_take.right[self.cursor] * (1.0 - t) + r * t;
                cf.frames_done += 1;
                if cf.frames_done < cf.total_frames {
                    self.crossfade = Some(cf);
                }
            }

            out_l[i] = l;
            out_r[i] = r;
            self.total_frames_rendered += 1;
            self.cursor += 1;
            if self.cursor >= self.common_frames {
                self.cursor = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn constant_take(id: &str, val: f32, sr: u32, frames: usize) -> AlignedTake {
        AlignedTake {
            id: id.into(),
            label: id.into(),
            draft_hash: format!("hash-{id}"),
            left: Arc::new(vec![val; frames]),
            right: Arc::new(vec![val; frames]),
            sample_rate: sr,
        }
    }

    #[test]
    fn repeated_beat_and_bar_switches_keep_exact_alignment_with_no_gap_or_doubling() {
        // 120 BPM, 4/4 at 44100 Hz -> beat = 22050 frames, bar = 88200 frames.
        let sr = 44_100u32;
        let len = 88_200 * 2; // 2 bars
        let takes = vec![
            constant_take("base", 0.25, sr, len),
            constant_take("melodic", 0.50, sr, len),
            constant_take("space", 0.75, sr, len),
        ];

        for block_size in [128usize, 257, 1024] {
            let mut deck = AlignedTakeDeck::prepare(takes.clone(), 120.0, [4, 4]).unwrap();
            let mut out_l = Vec::new();
            let mut lb = vec![0.0f32; block_size];
            let mut rb = vec![0.0f32; block_size];

            // Queue switch to take 1 at next beat (frame 22050), then supersede before
            // boundary with take 2 -> must switch cleanly to take 2 at 22050 without doubling.
            assert_eq!(deck.queue_switch(1, SwitchQuantize::NextBeat).unwrap(), 22_050);
            assert_eq!(deck.queue_switch(2, SwitchQuantize::NextBeat).unwrap(), 22_050);

            let mut rendered = 0usize;
            while rendered < 44_100 {
                let n = block_size.min(44_100 - rendered);
                deck.render_block(&mut lb[..n], &mut rb[..n]);
                out_l.extend_from_slice(&lb[..n]);
                rendered += n;
            }
            assert_eq!(deck.active_index(), 2);
            assert_eq!(deck.switch_count(), 1);
            // Before frame 22050: pure take 0 (0.25).
            assert!(out_l[..22_050].iter().all(|&s| (s - 0.25).abs() < 1e-6));
            // During 3 ms crossfade: strictly monotonic between 0.25 and 0.75 (no gap, no doubling > 0.75!).
            for &s in &out_l[22_050..22_050 + deck.fade_frames] {
                assert!((0.249..=0.751).contains(&s), "unexpected crossfade sample {s}");
            }
            // After crossfade: pure take 2 (0.75).
            assert!(out_l[22_050 + deck.fade_frames..].iter().all(|&s| (s - 0.75).abs() < 1e-6));

            // Queue switch back to take 1 at next bar (frame 88200), render across loop wrap!
            assert_eq!(deck.queue_switch(1, SwitchQuantize::NextBar).unwrap(), 88_200);
            while rendered < len + 10_000 {
                let n = block_size.min(len + 10_000 - rendered);
                deck.render_block(&mut lb[..n], &mut rb[..n]);
                out_l.extend_from_slice(&lb[..n]);
                rendered += n;
            }
            assert_eq!(deck.active_index(), 1);
            assert_eq!(deck.switch_count(), 2);
            assert_eq!(deck.cursor(), 10_000, "loop wrapped seamlessly without seek or restart");
            // Never silent (gap) and never doubled (> 0.75).
            assert!(out_l.iter().all(|&s| (0.249..=0.751).contains(&s)));
        }
    }
}
