use super::*;
use daw_core::project::{Track, VolumePoint, MAX_VOLUME_POINTS};
use gpui::{Bounds, ClickEvent, MouseButton, Pixels, Point};
use std::{cell::Cell, rc::Rc};

const INSET: f32 = 7.0;

#[derive(Clone)]
struct VolumeDrag {
    track_id: String,
    point: VolumePoint,
}

fn gain_y(gain: f32, height: f32) -> f32 {
    INSET + (1.0 - gain * 0.5) * (height - 2.0 * INSET).max(1.0)
}

fn point_at(
    position: Point<Pixels>,
    bounds: Bounds<Pixels>,
    scroll: f32,
    px_per_tick: f32,
) -> VolumePoint {
    let x = f32::from(position.x - bounds.origin.x);
    let y = f32::from(position.y - bounds.origin.y);
    let height = f32::from(bounds.size.height);
    VolumePoint {
        tick: ((f64::from(x) + f64::from(scroll)) / f64::from(px_per_tick)).round() as u32,
        gain: 2.0 * (1.0 - ((y - INSET) / (height - 2.0 * INSET).max(1.0)).clamp(0.0, 1.0)),
    }
}

impl DawView {
    pub(super) fn volume_lane(
        &self,
        track: &Track,
        width: f32,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let accent = self.accent();
        let scroll = self.st.arrange_scroll_x;
        let px_per_tick = self.bar_w() / self.st.project.ticks_per_bar() as f32;
        let track_id = &track.id;
        let height = self.track_h(track_id);
        let start_tick = (scroll / px_per_tick).floor() as u32;
        let end_tick = ((scroll + width) / px_per_tick).ceil() as u32;
        let x_for_tick = move |tick| (f64::from(tick) * f64::from(px_per_tick) - f64::from(scroll)) as f32;
        let points = &track.volume_automation;
        let first = points.partition_point(|point| point.tick < start_tick);
        let last = points.partition_point(|point| point.tick <= end_tick);
        let visible = &points[first..last];
        let path_point = |x, gain| gpui::point(px(x), px(gain_y(gain, height)));
        let start = path_point(x_for_tick(start_tick), VolumePoint::segment_at(points, start_tick).0);
        let mut curves = Vec::new();
        let mut tick = start_tick;
        while tick < end_tick {
            let Some(segment) = VolumePoint::curve_at(points, tick) else { break; };
            let end = segment.end.tick.min(end_tick);
            let [_, a, b, gain] = segment.bezier_gains(tick, end);
            let x = x_for_tick(tick);
            let right = x_for_tick(end);
            let third = (right - x) / 3.0;
            curves.push([
                path_point(right, gain),
                path_point(x + third, a),
                path_point(right - third, b),
            ]);
            tick = end;
        }
        let held_end = (tick < end_tick).then(|| {
            path_point(x_for_tick(end_tick), VolumePoint::segment_at(points, tick).0)
        });

        let bounds = Rc::new(Cell::new(Bounds::default()));
        let painted = bounds.clone();
        let click_bounds = bounds.clone();
        let click_track = track_id.clone();
        let drop_track = track_id.clone();
        let arm_track = track_id.clone();
        let is_armed = self.volume_auto_recorder.is_armed(track_id);
        let is_writing = self.volume_auto_recorder.is_active();
        let selector = format!("volume-lane-{track_id}");
        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .absolute()
            .left(px(scroll))
            .top_0()
            .bottom_0()
            .w(px(width))
            .occlude()
            .bg(gpui::rgba((theme.bg << 8) | 0xa0))
            .cursor(gpui::CursorStyle::Crosshair)
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                let point = point_at(event.position(), click_bounds.get(), scroll, px_per_tick);
                this.edit_volume_point(&click_track, None, Some(point), cx);
                cx.stop_propagation();
            }))
            .on_drop(cx.listener(move |this, drag: &VolumeDrag, window, cx| {
                if drag.track_id == drop_track {
                    let point =
                        point_at(window.mouse_position(), bounds.get(), scroll, px_per_tick);
                    this.edit_volume_point(&drop_track, Some(drag.point), Some(point), cx);
                }
            }))
            .child(
                gpui::canvas(
                    move |bounds, _, _| painted.set(bounds),
                    move |bounds, _, window, _| {
                        let mut path = gpui::PathBuilder::stroke(px(1.5));
                        path.move_to(bounds.origin + start);
                        for &[to, a, b] in &curves {
                            path.cubic_bezier_to(bounds.origin + to, bounds.origin + a, bounds.origin + b);
                        }
                        if let Some(end) = held_end {
                            path.line_to(bounds.origin + end);
                        }
                        if let Ok(path) = path.build() {
                            window.paint_path(path, rgb(accent));
                        }
                    },
                )
                .size_full(),
            )
            .children(visible.iter().copied().map(|point| {
                let drag = VolumeDrag {
                    track_id: track_id.clone(),
                    point,
                };
                let remove_track = track_id.clone();
                let hint: SharedString = format!("{:.0}%", point.gain * 100.0).into();
                div()
                    .id(SharedString::from(format!("volume-point-{track_id}-{}", point.tick)))
                    .absolute()
                    .left(px(x_for_tick(point.tick) - 5.0))
                    .top(px(gain_y(point.gain, height) - 5.0))
                    .size(px(10.0))
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(theme.bg))
                    .bg(rgb(accent))
                    .cursor_pointer()
                    .tooltip(move |_, cx| {
                        cx.new(|_| TextTooltip {
                            theme,
                            text: hint.clone(),
                        })
                        .into()
                    })
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _, _, cx| {
                            this.edit_volume_point(&remove_track, Some(point), None, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .on_drag(drag, |_, _, _, cx| cx.new(|_| EmptyDrag))
            }))
            .child(
                div()
                    .id(SharedString::from(format!("auto-controls-{track_id}")))
                    .absolute()
                    .top_1()
                    .right_1()
                    .flex()
                    .items_center()
                    .gap_1()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        theme
                            .cell_btn(
                                SharedString::from(format!("auto-arm-{track_id}")),
                                if is_armed { "Auto: Armed" } else { "Arm Auto" },
                                is_armed,
                                accent,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_volume_automation_arm(&arm_track, cx);
                                if this.volume_auto_recorder.is_armed(&arm_track)
                                    && !this.volume_auto_recorder.is_active()
                                {
                                    this.start_volume_automation_pass(None);
                                }
                                cx.stop_propagation();
                            })),
                    )
                    .children((is_armed && is_writing).then(|| {
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                theme
                                    .cell_btn(
                                        SharedString::from(format!("auto-commit-{track_id}")),
                                        "Commit Auto",
                                        false,
                                        0x6cc18e,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.commit_volume_automation_pass(cx);
                                        cx.stop_propagation();
                                    })),
                            )
                            .child(
                                theme
                                    .cell_btn(
                                        SharedString::from(format!("auto-cancel-{track_id}")),
                                        "Cancel",
                                        false,
                                        theme.panel_alt,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_volume_automation_pass(cx);
                                        cx.stop_propagation();
                                    })),
                            )
                    })),
            )
    }

    fn edit_volume_point(
        &mut self,
        track_id: &str,
        original: Option<VolumePoint>,
        mut replacement: Option<VolumePoint>,
        cx: &mut Context<Self>,
    ) {
        let Some(track) = self
            .st
            .project
            .tracks
            .iter()
            .find(|track| track.id == track_id)
        else {
            return;
        };
        let mut points = track.volume_automation.clone();
        if let Some(original) = original {
            let Ok(index) = points.binary_search_by_key(&original.tick, |point| point.tick) else {
                return;
            };
            if points[index] != original {
                return;
            }
            if let Some(point) = &mut replacement {
                let min = index
                    .checked_sub(1)
                    .map_or(0, |previous| points[previous].tick + 1);
                let max = points.get(index + 1).map_or(u32::MAX, |next| next.tick - 1);
                point.tick = point.tick.clamp(min, max);
            }
            points.remove(index);
        }
        if let Some(point) = replacement {
            match points.binary_search_by_key(&point.tick, |p| p.tick) {
                Ok(index) => points[index] = point,
                Err(index) if points.len() < MAX_VOLUME_POINTS => points.insert(index, point),
                Err(_) => {
                    self.st.set_status(format!(
                        "Volume automation supports up to {MAX_VOLUME_POINTS} points per track"
                    ));
                    cx.notify();
                    return;
                }
            }
        }
        if points != track.volume_automation {
            self.undo.record("volume automation", &self.st.project);
            match self.st.project.set_volume_automation(track_id, points) {
                Ok(()) => self.push_live(),
                Err(error) => self.st.set_status(error),
            }
            cx.notify();
        }
    }

    /// Arm/disarm a track's volume fader for live automation pass writing (K3).
    pub(super) fn toggle_volume_automation_arm(&mut self, track_id: &str, cx: &mut Context<Self>) {
        let armed = self.volume_auto_recorder.toggle_arm(track_id);
        if !armed && self.volume_auto_recorder.forget_track(track_id) {
            self.release_faders([track_id.to_owned()]);
        }
        self.st.set_status(if armed {
            format!("Volume automation armed on {track_id}")
        } else {
            format!("Volume automation disarmed on {track_id}")
        });
        cx.notify();
    }

    /// Start capturing armed volume fader gestures for a pass (K3).
    pub(super) fn start_volume_automation_pass(&mut self, punch_window: Option<(u32, u32)>) {
        self.volume_auto_recorder
            .start_pass(&self.st.project, punch_window);
    }

    /// Put faders that were writing automation back to the song's own volumes.
    fn release_faders(&self, tracks: impl IntoIterator<Item = String>) {
        for id in tracks {
            if let Some(t) = self.st.project.tracks.iter().find(|t| t.id == id) {
                self.play_track_volume(&id, t.volume);
            }
        }
    }

    /// Commit captured armed volume fader gestures as one undoable pass (K3).
    pub(super) fn commit_volume_automation_pass(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.st.project.clone();
        match self.volume_auto_recorder.commit_pass(&mut self.st.project) {
            Ok(tracks) if !tracks.is_empty() => {
                self.release_faders(tracks.iter().cloned());
                self.undo.record("volume automation pass", &snapshot);
                self.push_live();
                self.st.set_status(format!(
                    "Committed volume automation pass ({})",
                    tracks.join(", ")
                ));
            }
            Ok(_) => {}
            Err(err) => {
                self.st.set_status(err);
            }
        }
        cx.notify();
    }

    /// Cancel an active volume automation pass without altering the project (K3).
    pub(super) fn cancel_volume_automation_pass(&mut self, cx: &mut Context<Self>) {
        self.release_faders(self.volume_auto_recorder.written_tracks());
        self.volume_auto_recorder.cancel_pass();
        self.st.set_status("Volume automation pass cancelled");
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use daw_core::project::Project;
    use daw_io::Host;

    #[gpui::test]
    fn k3_volume_automation_arm_write_cancel_and_commit_one_undo_step(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, _c, _a) = Host::headless();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut v = DawView::new(host, Project::default_project(), None, String::new(), cx);
            v.sf2_missing = false;
            v
        });
        view.update(cx, |v, cx| {
            assert!(v.st.project.tracks[1].volume_automation.is_empty());

            // Arm & start pass, write fader gestures, then CANCEL -> project stays untouched!
            v.toggle_volume_automation_arm("t2", cx);
            v.start_volume_automation_pass(Some((0, 960)));
            v.volume_auto_recorder.record_fader("t2", 120, 0.6);
            v.volume_auto_recorder.record_fader("t2", 480, 1.2);
            v.cancel_volume_automation_pass(cx);
            assert!(v.st.project.tracks[1].volume_automation.is_empty());

            // Start second pass, write gestures, COMMIT -> one undoable pass!
            v.toggle_volume_automation_arm("t2", cx);
            v.start_volume_automation_pass(Some((0, 960)));
            v.volume_auto_recorder.record_fader("t2", 120, 0.6);
            v.volume_auto_recorder.record_fader("t2", 480, 1.2);
            v.commit_volume_automation_pass(cx);
            assert!(v.st.project.tracks[1].volume_automation.len() >= 2);

            // Single undo restores the original empty automation lane!
            v.undo();
            assert!(v.st.project.tracks[1].volume_automation.is_empty());
        });
    }

    #[gpui::test]
    fn automation_moves_the_fader_only_while_recording_and_plays_back_as_heard(
        cx: &mut gpui::TestAppContext,
    ) {
        for with_session in [false, true] {
            let (mut host, commands, _a) = Host::headless();
            let song = Project::default_project();
            if with_session {
                host.session = Some(daw_io::session::LiveSession::local(song.clone(), None, &host).unwrap());
            }
            let (view, cx) = cx.add_window_view(|_, cx| {
                let mut v = DawView::new(host, song, None, String::new(), cx);
                v.sf2_missing = false;
                v
            });
            view.update(cx, |v, cx| {
                let heard = || commands.try_iter().filter_map(|c| match c {
                    daw_core::sequencer::SequencerCommand::SetTrackVolume { track_id, volume } if track_id == "t2" => Some(volume),
                    _ => None,
                }).last();
                let base = v.st.project.tracks[1].volume;
                let untouched = daw_core::project::format::project_revision(&v.st.project).unwrap();
                let same = |v: &DawView| daw_core::project::format::project_revision(&v.st.project).unwrap() == untouched;
                let shown = |v: &DawView| v.shown_volume(&v.st.project.tracks[1]);
                heard();

                v.toggle_volume_automation_arm("t2", cx);
                v.start_volume_automation_pass(None);
                v.nudge_volume("t2", -0.2);
                v.nudge_volume("t2", -0.1);
                assert!((heard().unwrap() - (base - 0.3)).abs() < 1e-5, "the move is audible");
                assert!((shown(v) - (base - 0.3)).abs() < 1e-5, "and visible");
                assert!(same(v), "but not saved yet");
                v.cancel_volume_automation_pass(cx);
                assert_eq!(heard(), Some(base));
                assert_eq!(shown(v), base);
                assert!(same(v));
                assert!(!v.volume_auto_recorder.is_armed("t2"), "the button no longer says armed");

                // Fader and curve multiply, so the saved curve must give the level that was heard.
                v.toggle_volume_automation_arm("t2", cx);
                v.start_volume_automation_pass(None);
                v.nudge_volume("t2", -0.3);
                v.commit_volume_automation_pass(cx);
                let track = &v.st.project.tracks[1];
                assert_eq!(track.volume, base);
                assert!((track.volume * track.volume_automation[0].gain - (base - 0.3)).abs() < 1e-5);
                v.undo();
                assert!(same(v));

                assert!(!v.volume_auto_recorder.is_armed("t2"));

                // A second pass turns down the curve that is playing, as far as the song played.
                v.st.project.set_volume_automation("t2", vec![VolumePoint { tick: 0, gain: 0.5 }]).unwrap();
                v.playhead_moved(480);
                v.toggle_volume_automation_arm("t2", cx);
                v.start_volume_automation_pass(None);
                v.nudge_volume("t2", -base / 2.0);
                assert!((heard().unwrap() - base / 2.0).abs() < 1e-5);
                v.playhead_moved(700);
                v.playhead_moved(0);
                v.commit_volume_automation_pass(cx);
                let level = |v: &DawView, tick| VolumePoint::segment_at(&v.st.project.tracks[1].volume_automation, tick).0;
                for (tick, gain) in [(479, 0.5), (480, 0.25), (700, 0.25), (701, 0.5)] {
                    assert!((level(v, tick) - gain).abs() < 1e-5, "tick {tick}: {}", level(v, tick));
                }
                v.undo();
                v.st.project.set_volume_automation("t2", Vec::new()).unwrap();
                assert!(same(v));

                // Another song starts with nothing armed.
                v.toggle_volume_automation_arm("t2", cx);
                v.start_volume_automation_pass(None);
                v.reset_studio_room_for_document_switch();
                assert!(!v.volume_auto_recorder.is_armed("t2"));

                // Leaving the pass by disarming puts the fader back as well.
                v.toggle_volume_automation_arm("t2", cx);
                v.start_volume_automation_pass(None);
                v.nudge_volume("t2", -0.3);
                heard();
                v.toggle_volume_automation_arm("t2", cx);
                assert_eq!(heard(), Some(base));
                assert_eq!(shown(v), base);
                v.nudge_volume("t2", 0.05);
                assert!((v.st.project.tracks[1].volume - base - 0.05).abs() < 1e-5, "an ordinary fader move again");
            });
        }
    }
}
