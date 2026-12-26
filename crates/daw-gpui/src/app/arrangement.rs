use super::*;
use super::comments::CommentLocation;

struct TimelineScrollDrag;

/// Visible track interval derived once per frame from variable row heights,
/// vertical scroll offset, and viewport height (shared across headers & lanes).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct VisibleTrackWindow {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) top_spacer_h: f32,
    pub(super) bottom_spacer_h: f32,
    pub(super) total_h: f32,
}

pub(super) fn compute_visible_track_window(
    heights: &[f32],
    scroll_y: f32,
    viewport_h: f32,
) -> VisibleTrackWindow {
    let total_h: f32 = heights.iter().copied().sum();
    if heights.is_empty() {
        return VisibleTrackWindow {
            start: 0,
            end: 0,
            top_spacer_h: 0.0,
            bottom_spacer_h: 0.0,
            total_h: 0.0,
        };
    }
    let y0 = scroll_y.max(0.0);
    let y1 = y0 + viewport_h.max(1.0);
    let mut cum = 0.0f32;
    let mut first_vis = heights.len();
    let mut last_vis = 0usize;
    for (i, &h) in heights.iter().enumerate() {
        let row_top = cum;
        let row_bot = cum + h;
        cum = row_bot;
        if row_bot > y0 && row_top < y1 {
            if first_vis == heights.len() {
                first_vis = i;
            }
            last_vis = i + 1;
        }
    }
    if first_vis == heights.len() {
        first_vis = heights.len() - 1;
        last_vis = heights.len();
    }
    // One row of overscan above and below so drags across edges & wheel scrolls stay smooth.
    let start = first_vis.saturating_sub(1);
    let end = (last_vis + 1).min(heights.len());
    let top_spacer_h: f32 = heights[..start].iter().copied().sum();
    let bottom_spacer_h: f32 = heights[end..].iter().copied().sum();
    VisibleTrackWindow {
        start,
        end,
        top_spacer_h,
        bottom_spacer_h,
        total_h,
    }
}

impl DawView {
    pub(super) fn visible_track_window(&self, viewport_h: f32) -> VisibleTrackWindow {
        let heights: Vec<f32> = self
            .st
            .project
            .tracks
            .iter()
            .map(|t| self.track_h(&t.id))
            .collect();
        compute_visible_track_window(&heights, self.st.arrange_scroll_y, viewport_h)
    }
    /// One drag event on audio clip `idx` at window x `mouse_x`: snapshot for
    /// undo when the drag starts, map pointer through musical time (scroll and
    /// zoom aware), place the clip from its anchor, and push the edit live.
    fn drag_audio_clip(
        &mut self,
        idx: usize,
        kind: AudioDragKind,
        mouse_x: f32,
        bypass_snap: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.st.is_audio_drag(idx, kind) {
            let label = match kind {
                AudioDragKind::Move => "move audio clip",
                AudioDragKind::CropStart | AudioDragKind::CropEnd => "crop clip",
                AudioDragKind::StretchEnd => "stretch clip",
            };
            self.undo.record(label, &self.st.project);
        }
        let timeline_x =
            f64::from(mouse_x - self.st.track_header_w) + f64::from(self.st.arrange_scroll_x);
        let bw = self.bar_w();
        if self
            .st
            .drag_audio_clip_musical_snapped(idx, kind, timeline_x, bw, bypass_snap)
        {
            self.push_live();
            cx.notify();
        }
    }

    pub(super) fn track_h(&self, id: &str) -> f32 {
        self.st
            .track_heights
            .get(id)
            .copied()
            .unwrap_or(self.st.default_track_h)
    }

    /// Effective per-bar pixel width at the current zoom (clamped).
    pub(super) fn bar_w(&self) -> f32 {
        (BAR_W * self.st.arrange_zoom).clamp(MIN_BAR_W, MAX_BAR_W)
    }

    fn timeline_bar_at_x(&self, x: gpui::Pixels) -> f64 {
        let timeline_x = f64::from(f32::from(x) - self.st.track_header_w)
            + f64::from(self.st.arrange_scroll_x);
        timeline_x / f64::from(self.bar_w())
    }

    fn seek_at_timeline_x(&mut self, x: gpui::Pixels) {
        let tick = (self.timeline_bar_at_x(x) * f64::from(self.st.project.ticks_per_bar())).round();
        self.seek_to_tick(tick as u32);
    }

    /// Total pixel height of all track rows stacked (the scrollable content).
    pub(super) fn tracks_content_h(&self) -> f32 {
        self.st.project.tracks.iter().map(|t| self.track_h(&t.id)).sum()
    }

    /// Visible height of the track lanes below the ruler.
    pub(super) fn tracks_vis_h(&self, window_h: f32) -> f32 {
        let effective_h = (window_h - self.jam_hud.panel_height()).max(0.);
        let banner = if self.sf2_missing { SOUNDFONT_BANNER_H } else { 0. };
        let layout = layout::PanelLayout::new(effective_h, &self.st, self.sf2_missing);
        (effective_h - ARRANGE_CHROME_H - banner - layout.bottom_height()).max(0.)
    }

    /// Largest valid vertical scroll offset: content taller than the viewport,
    /// else 0 (everything fits, no scrolling).
    pub(super) fn tracks_max_scroll_y(&self, window_h: f32) -> f32 {
        (self.tracks_content_h() - self.tracks_vis_h(window_h)).max(0.0)
    }

    fn timeline_bars(&self, width: f32) -> u32 {
        let viewport_bars = (width / self.bar_w()).ceil() as u32;
        let comment_end = self.st.project.tracks.iter().flat_map(|track| &track.comments)
            .filter_map(|comment| comment.bar).max().map_or(0, |bar| bar + 1);
        self.st.project.song_bars()
            .max(comment_end)
            .max(self.st.project.loop_region.end_bar)
            .max(viewport_bars)
            .saturating_add(8)
    }

    pub(super) fn timeline_max_scroll(&self, width: f32) -> f32 {
        (self.timeline_bars(width) as f32 * self.bar_w() - width).max(0.)
    }

    pub(super) fn arrangement_end_offset(&self, window: &Window) -> f32 {
        (self.st.project.song_bars() as f32 * self.bar_w() - self.timeline_width(window)).max(0.)
    }

    pub(super) fn scroll_timeline_to(&mut self, offset: f32, window: &Window) {
        self.st.arrange_scroll_x = offset.clamp(0., self.timeline_max_scroll(self.timeline_width(window)));
        // Explicit navigation can leave the playhead offscreen during playback.
        let x = self.st.playhead() as f32 / self.st.project.ticks_per_bar() as f32 * self.bar_w();
        self.playhead_was_visible = (self.st.arrange_scroll_x..=self.st.arrange_scroll_x + self.timeline_width(window)).contains(&x);
    }

    fn scroll_tracks(&mut self, delta: f32, window: &Window) {
        let limit = self.tracks_max_scroll_y(window_frame::content_height(window));
        self.st.arrange_scroll_y = (self.st.arrange_scroll_y - delta).clamp(0., limit);
    }

    fn timeline_wheel(&mut self, event: &gpui::ScrollWheelEvent, window: &Window, over_ruler: bool) {
        let delta = event.delta.pixel_delta(px(48.));
        let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
        if event.control && event.shift {
            if dy != 0. {
                self.adjust_global_track_height(if dy > 0. { 8.0 } else { -8.0 });
            }
        } else if event.control {
            if dy == 0. { return; }
            let mouse_x = (f32::from(event.position.x) - self.st.track_header_w)
                .clamp(0., self.timeline_width(window));
            let bar = (self.st.arrange_scroll_x + mouse_x) / self.bar_w();
            let factor = if dy > 0. { 1.1 } else { 1. / 1.1 };
            self.st.arrange_zoom = (self.st.arrange_zoom * factor)
                .clamp(MIN_BAR_W / BAR_W, MAX_BAR_W / BAR_W);
            self.scroll_timeline_to(bar * self.bar_w() - mouse_x, window);
        } else if event.shift || over_ruler {
            let horizontal = if dx.abs() >= dy.abs() { dx } else { dy };
            self.scroll_timeline_to(self.st.arrange_scroll_x - horizontal, window);
        } else {
            self.scroll_tracks(dy, window);
            if dx != 0. {
                self.scroll_timeline_to(self.st.arrange_scroll_x - dx, window);
            }
        }
    }

    fn drag_timeline_scrollbar(&mut self, x: f32, window: &Window) {
        let Some(grab) = self.timeline_scroll_grab else { return; };
        let width = self.timeline_width(window);
        let max = self.timeline_max_scroll(width);
        let travel = width - scrollbar_thumb(width, max);
        if travel > 0. {
            self.scroll_timeline_to((x - grab) / travel * max, window);
        }
    }

    fn timeline_scrollbar(&self, width: f32, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        use gpui::MouseButton::Left;

        let theme = self.theme();
        let max = self.timeline_max_scroll(width);
        let thumb = scrollbar_thumb(width, max);
        let left = if max > 0. { self.st.arrange_scroll_x / max * (width - thumb) } else { 0. };
        div()
            .id("timeline-scrollbar")
            .debug_selector(|| "timeline-scrollbar".into())
            .relative()
            .h(px(ARRANGE_SCROLLBAR_H))
            .flex_shrink_0()
            .bg(rgb(theme.panel))
            .border_t_1()
            .border_color(rgb(theme.border))
            .cursor_pointer()
            .tooltip(move |_, cx| cx.new(|_| TextTooltip {
                theme,
                text: "Drag or Shift+scroll to move through bars".into(),
            }).into())
            .child(div().debug_selector(|| "timeline-scrollbar-thumb".into())
                .absolute().top(px(3.)).left(px(left)).w(px(thumb)).h(px(9.))
                .rounded_full().bg(rgb(theme.text_dim)))
            .on_mouse_down(Left, cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                let x = f32::from(event.position.x) - this.st.track_header_w;
                let within_thumb = x - left;
                this.timeline_scroll_grab = Some(if (0.0..=thumb).contains(&within_thumb) {
                    within_thumb
                } else {
                    thumb / 2.
                });
                this.drag_timeline_scrollbar(x, window);
                cx.notify();
            }))
            .on_drag(TimelineScrollDrag, |_, _, _, cx| cx.new(|_| EmptyDrag))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<TimelineScrollDrag>, window, cx| {
                this.drag_timeline_scrollbar(f32::from(event.event.position.x - event.bounds.left()), window);
                cx.notify();
            }))
            .on_mouse_up(Left, cx.listener(|this, _, _, _| this.timeline_scroll_grab = None))
            .on_mouse_up_out(Left, cx.listener(|this, _, _, _| this.timeline_scroll_grab = None))
    }

    /// The track header column: one row per visible track (plus one row of overscan)
    /// with select / mute / solo / volume / pan steppers / instrument label.
    pub(super) fn track_headers(
        &self,
        win: VisibleTrackWindow,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let theme = self.theme();
        let accent = self.accent();
        let selected = self.st.selected_track.clone();
        let rows: Vec<_> = (win.start..win.end).map(|ti| {
            let t = &self.st.project.tracks[ti];
            let id = t.id.clone();
            let is_sel = selected.as_deref() == Some(id.as_str());
            let muted = t.muted;
            let soloed = self.st.soloed.contains(&id);
            let vol = self.shown_volume(t);
            let pan = t.pan;
            let name = t.name.clone();
            let badge = track_type_badge(t);
            let instr = instrument_label(t);
            // The plugged instrument shows in the accent color so it's an
            // obvious, always-visible confirmation of what's loaded.
            let instr_color = match &t.instrument {
                daw_core::project::Instrument::Soundfont { bank: 0, .. }
                | daw_core::project::Instrument::Sfz { .. } => accent,
                _ => theme.text_dim,
            };
            let missing = self.missing_sounds.iter().find(|m| m.track_id == id);
            let (instr, instr_color, instr_help) = match missing {
                Some(m) => ("⚠ Sound not found".to_string(), METER_WARN, format!("Not on this computer: {}", m.files.join(", "))),
                None => (instr.clone(), instr_color, instr),
            };
            let is_missing = missing.is_some();
            let tcolor = track_color(ti);
            let th = self.track_h(&id);

            div()
                .id(SharedString::from(format!("trk-{id}")))
                .relative()
                .flex()
                .items_center()
                .gap_1()
                .h(px(th))
                .flex_shrink_0()
                .bg(rgb(if is_sel { theme.panel_alt } else { theme.panel }))
                .border_b_1()
                .border_color(rgb(theme.border))
                .cursor_pointer()
                .on_mouse_down(gpui::MouseButton::Right, cx.listener({
                    let id = id.clone();
                    move |this, event: &gpui::MouseDownEvent, _, cx| {
                        this.open_comment_menu(CommentLocation { track_id: id.clone(), bar: None }, event.position);
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .on_click(cx.listener({
                    let id = id.clone();
                    move |this, _e, _w, cx| {
                        this.st.select_track(&id);
                        this.sync_midi_strip();
                        cx.notify();
                    }
                }))
                // Ableton-style per-track color stripe at the left edge.
                .child(div().w(px(4.)).h(px(th)).flex_shrink_0().bg(rgb(tcolor)))
                .child(
                    div().flex_1().min_w(px(0.)).flex().flex_col().gap_1().pr_2()
                        .child(div().flex().items_center().gap_1()
                            .child(div().pl_1().w(px(40.)).flex_shrink_0().whitespace_nowrap().text_color(rgb(tcolor)).child(badge))
                            .child(if self.st.renaming == Some(RenameTarget::Track(id.clone())) {
                                div().flex_1().min_w(px(60.)).child(self.rename_editor(cx)).into_any_element()
                            } else {
                                let (idr, namer) = (id.clone(), name.clone());
                                div()
                                    .id(SharedString::from(format!("trkname-{id}")))
                                    .tooltip({
                                        let text = SharedString::from(format!("{name} · Double-click to rename"));
                                        move |_w, cx| cx.new(|_| TextTooltip { theme, text: text.clone() }).into()
                                    })
                                    .flex_1()
                                    .min_w(px(60.))
                                    .truncate()
                                    .text_color(rgb(theme.text))
                                    .child(name.clone())
                                    .on_click(cx.listener(move |this, e: &gpui::ClickEvent, w, cx| {
                                        if e.click_count() >= 2 {
                                            this.start_rename(RenameTarget::Track(idr.clone()), namer.clone());
                                            this.rename_focus.clone().focus(w);
                                            cx.notify();
                                        }
                                    }))
                                    .into_any_element()
                            })
                            .children(t.comment(None).map(|text| self.comment_pin(
                                CommentLocation { track_id: id.clone(), bar: None }, text, 22., cx,
                            )))
                            .child(theme.cell_btn(format!("m-{id}"), "M", muted, RECORD).on_click(cx.listener({
                                let id = id.clone();
                                move |this, _e, _w, cx| {
                                    this.toggle_mute(&id);
                                    cx.notify();
                                }
                            })))
                            .child(theme.cell_btn(format!("s-{id}"), "S", soloed, accent).on_click(cx.listener({
                                let id = id.clone();
                                move |this, _e, _w, cx| {
                                    this.toggle_solo(&id);
                                    cx.notify();
                                }
                            })))
                            .child(theme.cell_btn(format!("tt-{id}"), "T", false, theme.panel_alt).on_click(cx.listener({
                                let id = id.clone();
                                move |this, _e, _w, cx| { this.cycle_track_type(&id); cx.notify(); }
                            })))
                            .child(theme.cell_btn(format!("tp-{id}"), "+P", false, theme.panel_alt).on_click(cx.listener({
                                let id = id.clone();
                                move |this, _e, _w, cx| { this.add_pattern(&id); cx.notify(); }
                            })))
                            .child(theme.cell_btn(format!("tx-{id}"), "✕", false, RECORD).on_click(cx.listener({
                                let id = id.clone();
                                move |this, _e, _w, cx| { this.remove_track(&id); cx.notify(); }
                            })))
                        )
                        .child(div().flex().items_center().gap_1().pl_1().text_size(px(12.))
                            .child(theme.cell_btn(format!("vd-{id}"), "−", false, theme.panel_alt).on_click(cx.listener({
                                let id = id.clone();
                                move |this, _e, _w, cx| {
                                    this.nudge_volume(&id, -0.05);
                                    cx.notify();
                                }
                            })))
                            .child(div().w(px(46.)).flex_shrink_0().whitespace_nowrap().text_color(rgb(theme.text_dim)).child(format!("{:.0}%", vol * 100.0)))
                            .child(theme.cell_btn(format!("vu-{id}"), "+", false, theme.panel_alt).on_click(cx.listener({
                                let id = id.clone();
                                move |this, _e, _w, cx| {
                                    this.nudge_volume(&id, 0.05);
                                    cx.notify();
                                }
                            })))
                            .child(theme.cell_btn(format!("pd-{id}"), "−", false, theme.panel_alt).on_click(cx.listener({
                                let id = id.clone();
                                move |this, _e, _w, cx| {
                                    this.nudge_pan(&id, -0.1);
                                    cx.notify();
                                }
                            })))
                            .child(div().w(px(46.)).flex_shrink_0().whitespace_nowrap().text_color(rgb(theme.text_dim)).child(pan_label(pan)))
                            .child(theme.cell_btn(format!("pu-{id}"), "+", false, theme.panel_alt).on_click(cx.listener({
                                let id = id.clone();
                                move |this, _e, _w, cx| {
                                    this.nudge_pan(&id, 0.1);
                                    cx.notify();
                                }
                            })))
                            .child(self.track_input_button(t, cx))
                            .children((t.track_type == daw_core::project::TrackType::Audio).then(|| self.track_monitor_button(t, cx)))
                            .child(div().id(SharedString::from(format!("instrument-{id}")))
                                .debug_selector({
                                    let id = id.clone();
                                    move || format!("{}-{id}", if is_missing { "missing-sound" } else { "instrument" })
                                })
                                .tooltip({
                                    let text = SharedString::from(instr_help);
                                    move |_w, cx| cx.new(|_| TextTooltip { theme, text: text.clone() }).into()
                                })
                                .flex_1().min_w(px(0.)).truncate().text_color(rgb(instr_color)).child(instr))
                        )
                )
                // Bottom-edge resize handle: dragging adjusts this track's height;
                // double-click resets it to the default track height.
                .child(
                    div()
                        .id(SharedString::from(format!("rzh-{id}")))
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .h(px(6.))
                        .cursor(gpui::CursorStyle::ResizeUpDown)
                        .bg(rgb(theme.border))
                        .hover(move |s| s.bg(rgb(accent)))
                        .tooltip(move |_, cx| {
                            cx.new(|_| TextTooltip {
                                theme,
                                text: "Drag to resize track height · Double-click to reset".into(),
                            })
                            .into()
                        })
                        .on_click(cx.listener({
                            let id = id.clone();
                            move |this, e: &gpui::ClickEvent, _w, cx| {
                                cx.stop_propagation();
                                if e.click_count() >= 2 {
                                    this.st.track_heights.remove(&id);
                                    cx.notify();
                                }
                            }
                        }))
                        .on_drag(TrackResize { track: id.clone() }, |_, _, _, cx| cx.new(|_| EmptyDrag))
                        .on_drag_move(cx.listener({
                            let id = id.clone();
                            move |this, e: &DragMoveEvent<TrackResize>, _w, cx| {
                                let dragged = { e.drag(cx).track.clone() };
                                if dragged != id { return; }
                                let handle_y = f32::from(e.bounds.origin.y);
                                let mouse_y = f32::from(e.event.position.y);
                                let cur = this.track_h(&id);
                                let new = (cur + (mouse_y - handle_y)).clamp(44.0, 260.0);
                                this.st.track_heights.insert(id.clone(), new);
                                cx.notify();
                            }
                        })),
                )
        }).collect();

        let scroll_y = self.st.arrange_scroll_y;
        let header_w = self.st.track_header_w;
        div()
            .relative()
            .flex()
            .flex_col()
            .w(px(header_w))
            .flex_shrink_0()
            .overflow_hidden()
            .bg(rgb(theme.panel))
            // Top spacer aligns header rows with the timeline lanes (below the ruler);
            // includes global Track Height zoom controls (− / +).
            .child(
                div()
                    .h(px(RULER_H + LOOP_LANE_H))
                    .flex_shrink_0()
                    .px_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .text_size(px(11.))
                    .text_color(rgb(theme.text_dim))
                    .border_b_1()
                    .border_color(rgb(theme.border))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child("TRACKS  ·  double-click to rename"),
                    )
                    .child(
                        header_group()
                            .child(div().text_size(px(10.)).child("Height"))
                            .child(
                                theme
                                    .cell_btn_with_help(
                                        "trk-h-down",
                                        "−",
                                        false,
                                        theme.panel_alt,
                                        "Decrease all track heights (Ctrl+Shift+Wheel)".into(),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.adjust_global_track_height(-12.0);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                theme
                                    .cell_btn_with_help(
                                        "trk-h-up",
                                        "+",
                                        false,
                                        theme.panel_alt,
                                        "Increase all track heights (Ctrl+Shift+Wheel)".into(),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.adjust_global_track_height(12.0);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Scrollable rows: a bounded viewport that clips, with the row stack
            // shifted up by `arrange_scroll_y`. Vertical wheel drives the shared
            // offset (the arrange lanes read the same value, staying in sync).
            .child(
                track_viewport()
                    .id("track-rows")
                    .on_scroll_wheel(cx.listener(|this, e: &gpui::ScrollWheelEvent, w, cx| {
                        let dy = f32::from(e.delta.pixel_delta(px(48.)).y);
                        if e.control && e.shift {
                            if dy != 0. {
                                this.adjust_global_track_height(if dy > 0. { 8.0 } else { -8.0 });
                            }
                        } else {
                            this.scroll_tracks(dy, w);
                        }
                        cx.notify();
                    }))
                    .child(
                        scroll_document(header_w, win.total_h, 0.0, scroll_y)
                            .children((win.top_spacer_h > 0.0).then(|| div().h(px(win.top_spacer_h)).flex_shrink_0()))
                            .children(rows)
                            .children((win.bottom_spacer_h > 0.0).then(|| div().h(px(win.bottom_spacer_h)).flex_shrink_0())),
                    ),
            )
            .child(
                div()
                    .h(px(ARRANGE_SCROLLBAR_H))
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(rgb(theme.border)),
            )
            // Draggable vertical splitter on the right edge to resize track header column width.
            .child(
                div()
                    .id("rz-track-headers")
                    .debug_selector(|| "rz-track-headers".into())
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(5.))
                    .cursor(gpui::CursorStyle::ResizeLeftRight)
                    .bg(rgb(theme.border))
                    .hover(move |s| s.bg(rgb(accent)))
                    .tooltip(move |_, cx| {
                        cx.new(|_| TextTooltip {
                            theme,
                            text: "Drag to resize track header column · Double-click to reset".into(),
                        })
                        .into()
                    })
                    .on_click(cx.listener(|this, e: &gpui::ClickEvent, _, cx| {
                        cx.stop_propagation();
                        if e.click_count() >= 2 {
                            this.st.track_header_w = TRACK_HEADER_W;
                            cx.notify();
                        }
                    }))
                    .on_drag(TrackHeaderResize, |_, _, _, cx| cx.new(|_| EmptyDrag))
                    .on_drag_move(cx.listener(|this, e: &DragMoveEvent<TrackHeaderResize>, _, cx| {
                        let next = f32::from(e.event.position.x).clamp(260.0, 540.0);
                        if (this.st.track_header_w - next).abs() > 0.5 {
                            this.st.track_header_w = next;
                            cx.notify();
                        }
                    })),
            )
    }

    /// The arrangement timeline: a clickable bar ruler, one lane per visible track
    /// (plus one row of overscan) with clip blocks from the project's arrangement,
    /// and a continuous green playhead.
    pub(super) fn timeline(
        &self,
        win: VisibleTrackWindow,
        cx: &mut Context<Self>,
        vis_w: f32,
    ) -> gpui::Div {
        let theme = self.theme();
        let accent = self.accent();
        let bars = self.timeline_bars(vis_w);
        let cur_bar = self.st.current_bar();
        let tpb_u32 = self.st.project.ticks_per_bar();
        let bpb = self.st.project.beats_per_bar();
        let meter_beat_ticks = self.st.project.ticks_per_meter_beat();
        let spb_steps = self.st.project.steps_per_bar();
        let bw = self.bar_w();
        let scroll_x = self.st.arrange_scroll_x;
        let playhead_x = self.st.playhead() as f32
            / tpb_u32 as f32 * bw - scroll_x;
        let document_w = (bars as f32 * bw).max(vis_w);

        // Virtualize: only build the bars within the visible scroll window (plus a
        // small margin), so render cost is O(visible bars), not O(song length).
        let first_bar = ((scroll_x / bw).floor() as u32).min(bars);
        let vis_count = (vis_w / bw).ceil() as u32 + 2;
        let last_bar = first_bar.saturating_add(vis_count).min(bars);

        // Loop-region row: a thin clickable lane above the ruler. Click left
        // of the region to move its start, right of it to extend the end,
        // inside it to shrink to that bar (toolbar ⟳ enables looping).
        let lr = self.st.project.loop_region.clone();
        let region_row = div()
            .flex()
            .h(px(LOOP_LANE_H))
            .flex_shrink_0()
            .bg(rgb(theme.panel))
            .child(div().w(px(first_bar as f32 * bw)).flex_shrink_0())
            .children((first_bar..last_bar).map(|b| {
                let inside = b >= lr.start_bar && b < lr.end_bar;
                let bg = if inside && lr.enabled {
                    accent
                } else if inside {
                    0x666666
                } else {
                    theme.panel_alt
                };
                div()
                    .id(SharedString::from(format!("loopbar-{b}")))
                    .w(px(bw))
                    .h_full()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .border_r_1()
                    .border_color(rgb(theme.panel))
                    .bg(rgb(bg))
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        this.click_loop_bar(b);
                        cx.notify();
                    }))
            }));

        // Hide labels first and then ticks as the available space per beat shrinks.
        let beat_w = bw / bpb as f32;
        let active_beat = (self.st.playhead() % tpb_u32) / meter_beat_ticks;
        let label_stride = if bw >= 32. { 1 } else if bw >= 16. { 2 } else { 4 };
        let ruler = div()
            .flex()
            .h(px(RULER_H))
            .flex_shrink_0()
            .bg(rgb(theme.panel))
            .border_b_1()
            .border_color(rgb(theme.border))
            // leading spacer for the bars scrolled off the left
            .child(div().w(px(first_bar as f32 * bw)).flex_shrink_0())
            .children((first_bar..last_bar).map(|b| {
                div()
                    .id(SharedString::from(format!("bar-{b}")))
                    .w(px(bw))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .cursor_pointer()
                    .border_r_1()
                    .border_color(rgb(theme.border))
                    .bg(rgb(if b == cur_bar { theme.panel_alt } else { theme.panel }))
                    .child(div().h(px(17.)).px_1().text_size(px(11.)).line_height(px(16.))
                        .text_color(rgb(if b == cur_bar { accent } else { theme.text }))
                        .children(b.is_multiple_of(label_stride).then(|| (b + 1).to_string())))
                    .children((beat_w >= 4.).then(|| {
                        div().flex().border_t_1().border_color(rgb(theme.border)).children(
                            (0..bpb).map(|beat| {
                                let active = b == cur_bar && beat == active_beat;
                                div().w(px(beat_w)).h(px(14.)).flex_shrink_0()
                                    .border_l_1().border_color(rgb(if active { accent } else { theme.border }))
                                    .px_1().text_size(px(9.)).line_height(px(13.))
                                    .debug_selector(move || format!("timeline-beat-{b}-{beat}"))
                                    .text_color(rgb(if active { accent } else { theme.text_dim }))
                                    .children((beat_w >= 13.).then(|| (beat + 1).to_string()))
                            }),
                        )
                    }))
                    .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                        this.seek_at_timeline_x(event.position().x);
                        cx.notify();
                    }))
            }));

        let tpb = tpb_u32 as f32;
        // Index patterns by ID and group placements/audio clips by visible track once
        // in original arrangement order so lane building is O(visible tracks + clips).
        let pattern_by_id: std::collections::HashMap<&str, &daw_core::project::Pattern> = self
            .st
            .project
            .patterns
            .iter()
            .map(|p| (p.id(), p))
            .collect();
        let mut placements_by_track: std::collections::HashMap<
            &str,
            Vec<&daw_core::project::ArrangementSlot>,
        > = std::collections::HashMap::with_capacity(win.end.saturating_sub(win.start));
        let mut audio_by_track: std::collections::HashMap<
            &str,
            Vec<(usize, &daw_core::project::AudioClip)>,
        > = std::collections::HashMap::with_capacity(win.end.saturating_sub(win.start));
        for ti in win.start..win.end {
            let tid = self.st.project.tracks[ti].id.as_str();
            placements_by_track.insert(tid, Vec::new());
            audio_by_track.insert(tid, Vec::new());
        }
        for slot in &self.st.project.arrangement {
            if let Some(list) = placements_by_track.get_mut(slot.track.as_str()) {
                list.push(slot);
            }
        }
        for (idx, clip) in self.st.project.audio_clips.iter().enumerate() {
            if let Some(list) = audio_by_track.get_mut(clip.track.as_str()) {
                list.push((idx, clip));
            }
        }

        // One lane per visible track; clip blocks span their bars (in document flow),
        // empty bars are grid cells. A clip's sub-bar `offset_ticks` is shown as a small
        // left margin so off-grid starts are visible; the engine plays the true
        // offset regardless.
        let lanes: Vec<_> = (win.start..win.end).map(|ti| {
            let t = &self.st.project.tracks[ti];
            let color = clip_color(ti);
            let th = self.track_h(&t.id);
            // (bar, offset_ticks, span_bars, pattern_name, pattern_id, &Pattern)
            let blocks: Vec<(u32, u32, u32, &str, &str, &daw_core::project::Pattern)> =
                placements_by_track
                    .get(t.id.as_str())
                    .into_iter()
                    .flat_map(|slots| slots.iter().copied())
                    .filter_map(|s| {
                        let pat = *pattern_by_id.get(s.pattern.as_str())?;
                        let span = s.len_bars.unwrap_or_else(|| pat.bars_in(spb_steps).max(1)).max(1);
                        Some((s.bar, s.offset_ticks, span, pat.name(), s.pattern.as_str(), pat))
                    })
                    .collect();

            let tid = t.id.clone();
            // Start at the first visible bar, but back up to the start of any clip
            // that straddles it so a clip extending into view still renders.
            let start_bar = blocks.iter()
                .find(|(s, _, span, _, _, _)| *s <= first_bar && first_bar < *s + *span)
                .map(|(s, _, _, _, _, _)| *s)
                .unwrap_or(first_bar);
            let mut cells: Vec<gpui::AnyElement> = Vec::new();
            if start_bar > 0 {
                cells.push(div().w(px(start_bar as f32 * bw)).flex_shrink_0().into_any_element());
            }
            let mut bar = start_bar;
            while bar < last_bar {
                if let Some((_start, coff, span, name_str, pid_str, pat)) =
                    blocks.iter().find(|(s, _, _, _, _, _)| *s == bar).copied()
                {
                    let name = name_str.to_string();
                    let pid = pid_str.to_string();
                    let tid_c = tid.clone();
                    let tid_x = tid.clone();
                    let tid_cyc = tid.clone();
                    let bx = bar;
                    let drag = ClipDrag { track: tid.clone(), bar, name: name.clone(), color };
                    let drop_tid = tid.clone();
                    let drop_bar = bar;
                    let off_px = coff as f32 / tpb * bw;
                    let off_label = if coff != 0 { format!(" · +{coff}t") } else { String::new() };
                    cells.push(
                        div()
                            .id(SharedString::from(format!("clip-{tid}-{bar}")))
                            .debug_selector(|| format!("clip-{tid}-{bar}"))
                            .ml(px(off_px))
                            .w(px(bw * span as f32))
                            .flex_shrink_0()
                            .h(px(th - 8.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(rgb(color))
                            .text_color(rgb(ON_CLIP))
                            .px_2()
                            .overflow_hidden()
                            .relative()
                            // Mini content preview (absolute underlay; the
                            // name + buttons row paints on top).
                            .child({
                                let clip_x = bar as f32 * bw + off_px;
                                let marks = clip_preview_marks_in(
                                    pat,
                                    bw * span as f32,
                                    th - 8.0,
                                    span * tpb_u32,
                                    scroll_x - clip_x - 16.0,
                                    scroll_x - clip_x + vis_w + 16.0,
                                );
                                div().absolute().inset_0().children(marks.into_iter().map(|(x, y, w, h)| {
                                    div().absolute().left(px(x)).top(px(y)).w(px(w)).h(px(h)).rounded_sm().bg(rgb(theme.bg))
                                }))
                            })
                            // Hover: full pattern name even on 1-bar slivers.
                            .tooltip({
                                let tip: SharedString = format!(
                                    "{name} · {pid} · {span} bar{}{off_label}",
                                    if span == 1 { "" } else { "s" }
                                )
                                .into();
                                move |_w, cx| cx.new(|_| TextTooltip { theme, text: tip.clone() }).into()
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .child(name),
                            )
                            // Cycle this clip to the track's next pattern, in place.
                            .child(
                                div()
                                    .id(SharedString::from(format!("clipcyc-{tid}-{bar}")))
                                    .px_1()
                                    .text_color(rgb(ON_CLIP))
                                    .cursor_pointer()
                                    .child("⟳")
                                    .on_click(cx.listener(move |this, _e, _w, cx| {
                                        this.undo.record("pattern", &this.st.project);
                                        this.st.project.cycle_clip_pattern(&tid_cyc, bx);
                                        this.push_live();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("clipx-{tid}-{bar}")))
                                    .px_1()
                                    .text_color(rgb(ON_CLIP))
                                    .cursor_pointer()
                                    .child("✕")
                                    .on_click(cx.listener(move |this, _e, _w, cx| {
                                        this.undo.record("remove clip", &this.st.project);
                                        this.st.project.remove_clip(&tid_x, bx);
                                        this.push_live();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("rzc-{tid}-{bar}")))
                                    .w(px(6.))
                                    .h(px(th - 8.0))
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .bg(rgb(theme.bg))
                                    .on_drag(ResizeClip { track: tid.clone(), bar }, |_, _, _, cx| cx.new(|_| EmptyDrag))
                                    .on_drag_move(cx.listener({
                                        let tr = tid.clone();
                                        move |this, e: &DragMoveEvent<ResizeClip>, _w, cx| {
                                            // Only the clip actually being dragged should resize:
                                            // on_drag_move fires for every ResizeClip handler.
                                            let (dt, db) = { let p = e.drag(cx); (p.track.clone(), p.bar) };
                                            if dt != tr || db != bar { return; }
                                            // handle's left edge ≈ clip's right edge; how far the
                                            // cursor is past it (in bars) is the length delta. The
                                            // handle re-renders at the new edge each step, so this
                                            // converges to the cursor without feedback.
                                            let handle_x = f32::from(e.bounds.origin.x);
                                            let mouse_x = f32::from(e.event.position.x);
                                            let delta = ((mouse_x - handle_x) / bw).round() as i32;
                                            if delta != 0 {
                                                if let Some(cur) = this.st.project.clip_len_bars(&tr, bar) {
                                                    let new = (cur as i32 + delta).max(1) as u32;
                                                    this.undo.record("resize clip", &this.st.project);
                                                    if this.st.project.resize_clip(&tr, bar, new) {
                                                        this.push_live();
                                                        cx.notify();
                                                    }
                                                }
                                            }
                                        }
                                    })),
                            )
                            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                                this.st.select_track(&tid_c);
                                this.sync_midi_strip();
                                this.st.select_pattern(&pid);
                                this.seek_at_timeline_x(event.position().x);
                                cx.notify();
                            }))
                            .on_drag(drag, |d, _off, _win, cx| {
                                cx.new(|_| ClipDragPreview { name: d.name.clone(), color: d.color })
                            })
                            .on_drop(cx.listener(move |this, d: &ClipDrag, _w, cx| {
                                this.undo.record("move clip", &this.st.project);
                                if this.st.project.move_clip(&d.track, d.bar, &drop_tid, drop_bar, 0) {
                                    this.push_live();
                                }
                                cx.notify();
                            }))
                            .into_any_element(),
                    );
                    bar += span.max(1);
                } else {
                    let here = bar == cur_bar;
                    let tid_c = tid.clone();
                    let drop_tid = tid.clone();
                    let b = bar;
                    cells.push(
                        div()
                            .id(SharedString::from(format!("cell-{tid}-{bar}")))
                            .w(px(bw))
                            .flex_shrink_0()
                            .h(px(th))
                            .cursor_pointer()
                            .border_r_1()
                            .border_color(rgb(if (b + 1).is_multiple_of(4) { theme.border } else { theme.panel }))
                            .bg(rgb(if here { theme.panel_alt } else { theme.bg }))
                            .on_click(cx.listener(move |this, _e, _w, cx| {
                                this.place_in_arrange(&tid_c, b);
                                cx.notify();
                            }))
                            .on_drop(cx.listener(move |this, d: &ClipDrag, _w, cx| {
                                this.undo.record("move clip", &this.st.project);
                                if this.st.project.move_clip(&d.track, d.bar, &drop_tid, b, 0) {
                                    this.push_live();
                                }
                                cx.notify();
                            }))
                            .into_any_element(),
                    );
                    bar += 1;
                }
            }

            let audio_blocks: Vec<gpui::AnyElement> = audio_by_track
                .get(t.id.as_str())
                .into_iter()
                .flat_map(|clips| clips.iter().copied())
                // skip clips entirely outside the visible scroll window
                .filter(|(_, c)| {
                    let left = self.st.seconds_to_timeline_x(c.start_sec, bw);
                    let right = self.st.seconds_to_timeline_x(c.start_sec + c.len_sec, bw).max(left + 2.0);
                    right >= scroll_x && left <= scroll_x + vis_w
                })
                .map(|(idx, c)| {
                    let left = self.st.seconds_to_timeline_x(c.start_sec, bw);
                    let right = self.st.seconds_to_timeline_x(c.start_sec + c.len_sec, bw);
                    let width = (right - left).max(2.0);
                    let h = th - 8.0;
                    let dur = self.st.peaks_dur_cache.get(&c.path).copied()
                        .unwrap_or(c.offset_sec + c.len_sec * f64::from(c.effective_rate()));
                    let rate = c.effective_rate();
                    let src_span = c.len_sec * f64::from(rate);
                    let cols = ((width / 2.0) as usize).clamp(1, 400);
                    let mut mags = match self.st.peaks_cache.get(&c.path) {
                        Some(pk) => {
                            if self.st.project.tempo_changes.is_empty() {
                                let start_frac = if dur > 0.0 { c.offset_sec / dur } else { 0.0 };
                                let end_frac = if dur > 0.0 { (c.offset_sec + src_span) / dur } else { 1.0 };
                                waveform_columns(pk, start_frac, end_frac, cols)
                            } else {
                                waveform_columns_mapped(
                                    pk,
                                    dur,
                                    c.offset_sec,
                                    c.start_sec,
                                    src_span,
                                    left,
                                    width,
                                    cols,
                                    |x| self.st.timeline_x_to_seconds(x, bw),
                                )
                            }
                        }
                        None => Vec::new(),
                    };
                    if c.reversed {
                        mags.reverse();
                    }
                    let name = std::path::Path::new(&c.path).file_name()
                        .map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                    let selected = self.st.selected_audio_clip == Some(idx);
                    let rate_badge = ((rate - 1.0).abs() > 0.01).then(|| {
                        format!(
                            "{rate:.2}× {}",
                            if c.preserve_pitch { "Pitch" } else { "Tape" }
                        )
                    });
                    div()
                        .id(SharedString::from(format!("aclip-{idx}")))
                        .debug_selector(|| format!("aclip-{idx}"))
                        .absolute()
                        .left(px(left))
                        .top(px(4.))
                        .w(px(width))
                        .h(px(h))
                        .rounded_md()
                        .bg(rgb(theme.panel_alt))
                        .when(selected, |d| d.border_2().border_color(rgb(accent)))
                        .when(!selected, |d| d.border_1().border_color(rgb(theme.border)))
                        .overflow_hidden()
                        .cursor_pointer()
                        .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, _| {
                            this.st.end_audio_drag();
                        }))
                        .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            this.select_audio_clip(idx);
                            this.clip_context_menu = Some((idx, ev.position));
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                            this.select_audio_clip(idx);
                            this.seek_at_timeline_x(event.position().x);
                            if event.click_count() >= 2 {
                                this.st.active_dock = DockTab::Clip;
                                this.st.arrange_full = false;
                            }
                            cx.notify();
                        }))
                        .on_drag(AudioMove { idx }, |_, _, _, cx| cx.new(|_| EmptyDrag))
                        .on_drag_move(cx.listener(move |this, e: &DragMoveEvent<AudioMove>, _w, cx| {
                            if e.drag(cx).idx != idx { return; }
                            this.drag_audio_clip(
                                idx,
                                AudioDragKind::Move,
                                f32::from(e.event.position.x),
                                e.event.modifiers.alt,
                                cx,
                            );
                        }))
                        .child(
                            div().absolute().inset_0().flex().items_center()
                                .children(mags.into_iter().map(|m|
                                    div().w(px(1.)).h(px((m * h).max(1.0))).mr(px(1.)).bg(rgb(accent))
                                ))
                        )
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .left(px(7.))
                                .right(px(20.))
                                .flex()
                                .items_center()
                                .gap_1()
                                .overflow_hidden()
                                .text_size(px(10.))
                                .child(div().truncate().text_color(rgb(theme.text)).child(name))
                                .children(c.reversed.then(|| {
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .flex_shrink_0()
                                        .bg(rgb(accent))
                                        .text_color(rgb(theme::contrast_text(accent)))
                                        .child("⇄ REV")
                                }))
                                .children(rate_badge.map(|badge| {
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .flex_shrink_0()
                                        .bg(rgb(theme.bg))
                                        .text_color(rgb(theme.text))
                                        .child(badge)
                                })),
                        )
                        .child(
                            div().id(SharedString::from(format!("aclipx-{idx}")))
                                .absolute().top_0().right(px(6.)).px_1().cursor_pointer()
                                .text_color(rgb(theme.text)).child("✕")
                                .on_click(cx.listener(move |this, _e, _w, cx| {
                                    cx.stop_propagation();
                                    this.delete_audio_clip(idx);
                                    cx.notify();
                                }))
                        )
                        // Left crop handle
                        .child(
                            div()
                                .id(SharedString::from(format!("acl-{idx}")))
                                .absolute().top_0().left_0().bottom_0()
                                .w(px(6.))
                                .cursor(gpui::CursorStyle::ResizeLeftRight)
                                .bg(rgb(theme.border))
                                .hover(move |s| s.bg(rgb(accent)))
                                .tooltip(move |_, cx| cx.new(|_| TextTooltip {
                                    theme,
                                    text: "Drag to crop clip start · Hold Alt to bypass snap".into(),
                                }).into())
                                .on_drag(AudioCropL { idx }, |_, _, _, cx| cx.new(|_| EmptyDrag))
                                .on_drag_move(cx.listener(move |this, e: &DragMoveEvent<AudioCropL>, _w, cx| {
                                    if e.drag(cx).idx != idx { return; }
                                    this.drag_audio_clip(
                                        idx,
                                        AudioDragKind::CropStart,
                                        f32::from(e.event.position.x),
                                        e.event.modifiers.alt,
                                        cx,
                                    );
                                }))
                        )
                        // Right crop handle (Shift+drag stretches instead of cropping)
                        .child(
                            div()
                                .id(SharedString::from(format!("acr-{idx}")))
                                .absolute().top_0().right_0().bottom(px(14.))
                                .w(px(6.))
                                .cursor(gpui::CursorStyle::ResizeLeftRight)
                                .bg(rgb(theme.border))
                                .hover(move |s| s.bg(rgb(accent)))
                                .tooltip(move |_, cx| cx.new(|_| TextTooltip {
                                    theme,
                                    text: "Drag to crop end · Shift+drag to squeeze/expand · Alt bypasses snap".into(),
                                }).into())
                                .on_drag(AudioCropR { idx }, |_, _, _, cx| cx.new(|_| EmptyDrag))
                                .on_drag_move(cx.listener(move |this, e: &DragMoveEvent<AudioCropR>, _w, cx| {
                                    if e.drag(cx).idx != idx { return; }
                                    let kind = if e.event.modifiers.shift {
                                        AudioDragKind::StretchEnd
                                    } else {
                                        AudioDragKind::CropEnd
                                    };
                                    this.drag_audio_clip(
                                        idx,
                                        kind,
                                        f32::from(e.event.position.x),
                                        e.event.modifiers.alt,
                                        cx,
                                    );
                                }))
                        )
                        // Bottom-right dedicated time-stretch (squeeze/expand) handle
                        .child(
                            div()
                                .id(SharedString::from(format!("acs-{idx}")))
                                .debug_selector(move || format!("acs-{idx}"))
                                .absolute().bottom_0().right_0()
                                .w(px(10.)).h(px(14.))
                                .cursor(gpui::CursorStyle::ResizeLeftRight)
                                .bg(rgb(accent))
                                .opacity(0.8)
                                .hover(|s| s.opacity(1.0))
                                .tooltip(move |_, cx| cx.new(|_| TextTooltip {
                                    theme,
                                    text: "Drag to squeeze (shrink) or expand (stretch) clip · Right-click for Pitch/Tape mode".into(),
                                }).into())
                                .on_drag(AudioStretchR { idx }, |_, _, _, cx| cx.new(|_| EmptyDrag))
                                .on_drag_move(cx.listener(move |this, e: &DragMoveEvent<AudioStretchR>, _w, cx| {
                                    if e.drag(cx).idx != idx { return; }
                                    this.drag_audio_clip(
                                        idx,
                                        AudioDragKind::StretchEnd,
                                        f32::from(e.event.position.x),
                                        e.event.modifiers.alt,
                                        cx,
                                    );
                                }))
                        )
                        .into_any_element()
                }).collect();

            div()
                .id(SharedString::from(format!("track-lane-{tid}")))
                .relative()
                .flex()
                .items_center()
                .h(px(th))
                .flex_shrink_0()
                .border_b_1()
                .border_color(rgb(theme.border))
                .on_mouse_down(gpui::MouseButton::Right, cx.listener({
                    let tid = tid.clone();
                    move |this, event: &gpui::MouseDownEvent, _, cx| {
                        let bar = this.timeline_bar_at_x(event.position.x).floor() as u32;
                        this.open_comment_menu(CommentLocation { track_id: tid.clone(), bar: Some(bar) }, event.position);
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .children(cells)
                .children(audio_blocks)
                .children(self.volume_automation_open.then(|| self.volume_lane(t, vis_w, cx)))
                .children(t.comments.iter().filter_map(|comment| {
                    let bar = comment.bar.filter(|bar| (first_bar..last_bar).contains(bar))?;
                    let pin_width = bw.min(22.);
                    Some(div().absolute().left(px((bar + 1) as f32 * bw - pin_width)).bottom_1()
                        .child(self.comment_pin(
                            CommentLocation { track_id: tid.clone(), bar: Some(bar) },
                            &comment.text, pin_width, cx,
                        )))
                }))
        }).collect();

        // Shift the document within stationary viewports so the ruler, lanes
        // and headers stay aligned during horizontal and vertical scrolling.
        let scroll_y = self.st.arrange_scroll_y;
        div()
            .flex_1()
            .flex()
            .flex_col()
            .bg(rgb(theme.bg))
            .min_w(px(0.))
            .child(
                div()
                    .id("arrange-scroll")
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .on_scroll_wheel(cx.listener(|this, event: &gpui::ScrollWheelEvent, window, cx| {
                        this.timeline_wheel(event, window, false);
                        cx.notify();
                        cx.stop_propagation();
                    }))
                    .child(
                        div().id("timeline-ruler").relative().h(px(RULER_H + LOOP_LANE_H))
                            .flex_shrink_0().overflow_hidden()
                            .on_scroll_wheel(cx.listener(|this, event: &gpui::ScrollWheelEvent, window, cx| {
                                this.timeline_wheel(event, window, true);
                                cx.notify();
                                cx.stop_propagation();
                            }))
                            .child(scroll_document(document_w, RULER_H + LOOP_LANE_H, scroll_x, 0.0)
                                .child(region_row).child(ruler)),
                    )
                    .child(
                        track_viewport()
                            .child(
                                scroll_document(document_w, win.total_h, scroll_x, scroll_y)
                                    .children((win.top_spacer_h > 0.0).then(|| div().h(px(win.top_spacer_h)).flex_shrink_0()))
                                    .children(lanes)
                                    .children((win.bottom_spacer_h > 0.0).then(|| div().h(px(win.bottom_spacer_h)).flex_shrink_0())),
                            ),
                    )
                    // Paint above the clips in viewport coordinates: horizontal
                    // scrolling and zoom affect x, while vertical track scrolling
                    // leaves the line spanning the entire visible track area.
                    // No occlusion or handlers: clips and ruler remain clickable.
                    .child(
                        div().id("arrangement-playhead")
                            .absolute().left(px(playhead_x))
                            .top(px(LOOP_LANE_H)).bottom_0().w(px(2.))
                            .bg(rgb(theme.playhead))
                            .child(div().absolute().top_0().left(px(-3.))
                                .w(px(8.)).h(px(5.)).bg(rgb(theme.playhead))),
                    ),
            )
            .child(self.timeline_scrollbar(vis_w, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_track_window_handles_variable_heights_scroll_overscan_and_narrow_viewports() {
        let heights: Vec<f32> = (0..24).map(|i| if i % 4 == 0 { 120.0 } else { TRACK_H }).collect();
        let total: f32 = heights.iter().sum();

        // Top of 24-track list with 200 px viewport builds far fewer than 24 rows, preserving total height.
        let top = compute_visible_track_window(&heights, 0.0, 200.0);
        assert_eq!(top.start, 0);
        assert!(top.end < 10, "expected virtualized window at top, got {top:?}");
        assert_eq!(top.top_spacer_h, 0.0);
        let vis_h: f32 = heights[top.start..top.end].iter().sum();
        assert!((top.top_spacer_h + vis_h + top.bottom_spacer_h - total).abs() < 1e-3);

        // Middle scroll includes 1 row of overscan above and below and keeps spacer sum exact.
        let mid = compute_visible_track_window(&heights, 650.0, 180.0);
        assert!(mid.start > 0 && mid.end < 24, "{mid:?}");
        let mid_vis_h: f32 = heights[mid.start..mid.end].iter().sum();
        assert!((mid.top_spacer_h + mid_vis_h + mid.bottom_spacer_h - total).abs() < 1e-3);

        // Bottom scroll reaches row 23 and has zero bottom spacer.
        let bot = compute_visible_track_window(&heights, total - 150.0, 150.0);
        assert_eq!(bot.end, 24);
        assert_eq!(bot.bottom_spacer_h, 0.0);
        assert!(bot.start > 15, "{bot:?}");

        // Very narrow/short viewport (10 px) and out-of-range scroll still return valid non-empty window.
        let tiny = compute_visible_track_window(&heights, 999_999.0, 10.0);
        assert_eq!(tiny.end, 24);
        assert!(tiny.start <= 23);
    }

    #[gpui::test]
    fn arrangement_virtualizes_24_tracks_and_preserves_clips_across_scroll_and_resize(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, _commands, _audio) = Host::headless();
        let mut project = Project::default_project();
        for i in 2..24 {
            let tid = project.add_track(daw_core::project::TrackType::Melodic);
            project.arrangement.push(daw_core::project::ArrangementSlot {
                track: tid.clone(),
                pattern: "p2".into(),
                bar: 0,
                len_bars: Some(8),
                offset_ticks: if i == 23 { 120 } else { 0 },
                gain: 1.0,
            });
        }
        let last_tid = project.tracks[23].id.clone();
        assert_eq!(last_tid, "t24");
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut v = DawView::new(host, project, None, String::new(), cx);
            v.sf2_missing = false;
            v.st.mixer_open = true;
            v
        });
        cx.simulate_resize(size(px(900.), px(620.)));
        cx.run_until_parked();

        // At scroll_y = 0, top clip is built and bottom track 23 clip is virtualized away.
        let win_top = view.read_with(cx, |v, _| v.visible_track_window(220.0));
        assert!(win_top.end - win_top.start < 12, "expected <12 constructed rows, got {win_top:?}");
        assert!(cx.debug_bounds("clip-t1-0").is_some());
        assert!(cx.debug_bounds("clip-t24-0").is_none());

        // Scroll horizontally into bar 2 (clip starting left of view at bar 0 still renders)
        // and vertically to the bottom so the 24th track's clip appears while t1 hides.
        view.update(cx, |v, cx| {
            v.st.arrange_scroll_x = v.bar_w() * 2.0;
            v.st.arrange_scroll_y = 10_000.0;
            v.st.select_track(&last_tid);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("clip-t24-0").is_some(),
            "last track's clip starting left of view must render after bottom scroll"
        );
        let win_bot = view.read_with(cx, |v, _| v.visible_track_window(220.0));
        assert!(win_bot.start > 10 && win_bot.end == 24, "top tracks must be outside constructed range: {win_bot:?}");
        assert_eq!(
            view.read_with(cx, |v, _| v.st.selected_track.clone()),
            Some(last_tid)
        );
    }
}
