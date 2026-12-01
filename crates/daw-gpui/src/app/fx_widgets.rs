use super::*;
use daw_core::project::{EffectParam, ReturnParam};
use std::f32::consts::PI;

#[derive(Clone)]
pub(super) struct KnobDrag {
    pub(super) id: SharedString,
    pub(super) start_norm: f32,
    pub(super) origin_y: std::cell::Cell<Option<gpui::Pixels>>,
}

pub(super) struct KnobSpec {
    pub(super) id: SharedString,
    pub(super) label: SharedString,
    pub(super) readout: String,
    pub(super) norm: f32,
    pub(super) default_norm: f32,
    pub(super) bipolar: bool,
    pub(super) color: u32,
    pub(super) size: f32,
    pub(super) help: SharedString,
}

impl KnobSpec {
    pub(super) fn new(
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        readout: String,
        norm: f32,
        default_norm: f32,
        color: u32,
    ) -> Self {
        let label = label.into();
        let help = SharedString::from(format!(
            "{label}: Drag up/down or scroll · Shift for fine · Double-click to reset"
        ));
        Self {
            id: id.into(),
            label,
            readout,
            norm: norm.clamp(0.0, 1.0),
            default_norm: default_norm.clamp(0.0, 1.0),
            bipolar: false,
            color,
            size: 38.0,
            help,
        }
    }
}

fn knob_angle(t: f32) -> f32 {
    (0.75 + 1.5 * t.clamp(0.0, 1.0)) * PI
}

fn stroke_arc(
    window: &mut Window,
    center: gpui::Point<gpui::Pixels>,
    radius: f32,
    t0: f32,
    t1: f32,
    width: f32,
    color: u32,
) {
    let (a, b) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
    if (b - a).abs() < 0.005 {
        return;
    }
    let steps = 20usize;
    let mut path = gpui::PathBuilder::stroke(px(width));
    for i in 0..=steps {
        let t = a + (b - a) * (i as f32 / steps as f32);
        let ang = knob_angle(t);
        let pt = center + gpui::point(px(radius * ang.cos()), px(radius * ang.sin()));
        if i == 0 {
            path.move_to(pt);
        } else {
            path.line_to(pt);
        }
    }
    if let Ok(built) = path.build() {
        window.paint_path(built, rgb(color));
    }
}

pub(super) fn rotary_knob<FSet>(
    theme: Theme,
    spec: KnobSpec,
    on_set: FSet,
    cx: &mut Context<DawView>,
) -> gpui::Stateful<gpui::Div>
where
    FSet: Fn(&mut DawView, f32) + Clone + 'static,
{
    let id = spec.id.clone();
    let drag_id = id.clone();
    let move_id = id.clone();
    let norm = spec.norm.clamp(0.0, 1.0);
    let default_norm = spec.default_norm.clamp(0.0, 1.0);
    let bipolar = spec.bipolar;
    let arc_color = spec.color;
    let dial_size = spec.size;
    let help = spec.help.clone();

    let on_drag = on_set.clone();
    let on_wheel = on_set.clone();
    let on_reset = on_set;

    let canvas_el = gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let side = f32::from(bounds.size.width).min(f32::from(bounds.size.height));
            if side <= 4.0 {
                return;
            }
            let cx_pt = bounds.origin + gpui::point(bounds.size.width * 0.5, bounds.size.height * 0.5);
            let outer_r = side * 0.42;
            let track_w = (side * 0.095).clamp(2.2, 3.6);

            // Background 270° track ring
            stroke_arc(window, cx_pt, outer_r, 0.0, 1.0, track_w, theme.panel_alt);

            // Active value arc
            let start_t = if bipolar { 0.5 } else { 0.0 };
            stroke_arc(window, cx_pt, outer_r, start_t, norm, track_w, arc_color);

            // Inner cap ring
            let inner_r = outer_r * 0.72;
            let mut ring = gpui::PathBuilder::stroke(px(1.2));
            for i in 0..=24 {
                let ang = (i as f32 / 24.0) * std::f32::consts::TAU;
                let pt = cx_pt + gpui::point(px(inner_r * ang.cos()), px(inner_r * ang.sin()));
                if i == 0 {
                    ring.move_to(pt);
                } else {
                    ring.line_to(pt);
                }
            }
            if let Ok(built) = ring.build() {
                window.paint_path(built, rgb(theme.border));
            }

            // Indicator needle
            let ang = knob_angle(norm);
            let inner_n = inner_r * 0.25;
            let outer_n = outer_r * 0.85;
            let mut needle = gpui::PathBuilder::stroke(px((track_w * 0.7).clamp(1.6, 2.4)));
            needle.move_to(cx_pt + gpui::point(px(inner_n * ang.cos()), px(inner_n * ang.sin())));
            needle.line_to(cx_pt + gpui::point(px(outer_n * ang.cos()), px(outer_n * ang.sin())));
            if let Ok(built) = needle.build() {
                window.paint_path(built, rgb(arc_color));
            }
        },
    )
    .w(px(dial_size))
    .h(px(dial_size))
    .flex_shrink_0();

    div()
        .id(id.clone())
        .debug_selector(move || id.to_string())
        .flex()
        .flex_col()
        .items_center()
        .gap(px(2.))
        .min_w(px((dial_size + 18.).max(52.)))
        .px_1()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme.panel_alt)))
        .tooltip(move |_, cx| {
            cx.new(|_| TextTooltip {
                theme,
                text: help.clone(),
            })
            .into()
        })
        .on_drag(
            KnobDrag {
                id: drag_id,
                start_norm: norm,
                origin_y: std::cell::Cell::new(None),
            },
            |drag, _, window, cx| {
                drag.origin_y.set(Some(window.mouse_position().y));
                cx.new(|_| EmptyDrag)
            },
        )
        .on_drag_move(cx.listener(move |this, e: &DragMoveEvent<KnobDrag>, _, cx| {
            let drag = e.drag(cx);
            if drag.id != move_id {
                return;
            }
            if let Some(origin_y) = drag.origin_y.get() {
                let dy = f32::from(origin_y - e.event.position.y);
                let sensitivity = if e.event.modifiers.shift { 560.0 } else { 140.0 };
                let next = (drag.start_norm + dy / sensitivity).clamp(0.0, 1.0);
                on_drag(this, next);
                cx.notify();
            }
        }))
        .on_scroll_wheel(cx.listener(move |this, e: &gpui::ScrollWheelEvent, _, cx| {
            let delta = e.delta.pixel_delta(px(16.));
            let dy = f32::from(delta.y);
            if dy.abs() > 0.01 {
                cx.stop_propagation();
                let step = if e.modifiers.shift { 0.008 } else { 0.04 };
                let next = (norm + dy.signum() * step).clamp(0.0, 1.0);
                on_wheel(this, next);
                cx.notify();
            }
        }))
        .on_click(cx.listener(move |this, e: &gpui::ClickEvent, _, cx| {
            cx.stop_propagation();
            if e.click_count() >= 2 {
                on_reset(this, default_norm);
                cx.notify();
            }
        }))
        .child(canvas_el)
        .child(
            div()
                .text_size(px(10.))
                .line_height(px(12.))
                .text_color(rgb(theme.text_dim))
                .whitespace_nowrap()
                .child(spec.label),
        )
        .child(
            div()
                .font_family("monospace")
                .text_size(px(10.))
                .line_height(px(12.))
                .text_color(rgb(theme.text))
                .whitespace_nowrap()
                .child(spec.readout),
        )
}

fn log_norm(val: f32, min: f32, max: f32) -> f32 {
    let val = val.clamp(min, max);
    ((val / min).ln() / (max / min).ln()).clamp(0.0, 1.0)
}

fn from_log_norm(norm: f32, min: f32, max: f32) -> f32 {
    min * (max / min).powf(norm.clamp(0.0, 1.0))
}

pub(super) fn effect_param_bounds(p: EffectParam) -> (f32, f32, f32, bool, bool) {
    // (min, max, default, is_log, is_bipolar)
    match p {
        EffectParam::Reverb
        | EffectParam::Chorus
        | EffectParam::Resonance
        | EffectParam::LfoDepth
        | EffectParam::SendDelay
        | EffectParam::DelayMix
        | EffectParam::Drive => (0.0, 1.0, 0.0, false, false),
        EffectParam::Cutoff => (0.0, 1.0, 1.0, false, false),
        EffectParam::DelayTimeMs => (0.0, 2000.0, 0.0, false, false),
        EffectParam::DelayFeedback => (0.0, 0.95, 0.4, false, false),
        EffectParam::EqLowGain | EffectParam::EqMidGain | EffectParam::EqHighGain => {
            (-12.0, 12.0, 0.0, false, true)
        }
        EffectParam::EqMidFreq => (200.0, 8000.0, 1000.0, true, false),
        EffectParam::CompThreshold => (-60.0, 0.0, 0.0, false, false),
        EffectParam::CompRatio => (1.0, 20.0, 1.0, false, false),
        EffectParam::CompAttackMs => (0.5, 100.0, 10.0, false, false),
        EffectParam::CompReleaseMs => (10.0, 1000.0, 100.0, false, false),
    }
}

pub(super) fn effect_param_to_norm(p: EffectParam, value: f32) -> f32 {
    let (min, max, _, is_log, _) = effect_param_bounds(p);
    if is_log {
        log_norm(value, min, max)
    } else {
        ((value - min) / (max - min)).clamp(0.0, 1.0)
    }
}

pub(super) fn effect_param_from_norm(p: EffectParam, norm: f32) -> f32 {
    let (min, max, _, is_log, _) = effect_param_bounds(p);
    if is_log {
        from_log_norm(norm, min, max)
    } else {
        min + (max - min) * norm.clamp(0.0, 1.0)
    }
}

pub(super) fn effect_param_default_norm(p: EffectParam) -> f32 {
    let (_, _, def, _, _) = effect_param_bounds(p);
    effect_param_to_norm(p, def)
}

pub(super) fn effect_param_bipolar(p: EffectParam) -> bool {
    effect_param_bounds(p).4
}

pub(super) fn format_hz(hz: f32) -> String {
    if hz >= 1000.0 {
        format!("{:.1} kHz", hz / 1000.0)
    } else {
        format!("{hz:.0} Hz")
    }
}

pub(super) fn format_effect_value(p: EffectParam, val: f32) -> String {
    match p {
        EffectParam::Reverb
        | EffectParam::Chorus
        | EffectParam::Cutoff
        | EffectParam::Resonance
        | EffectParam::LfoDepth
        | EffectParam::SendDelay
        | EffectParam::DelayFeedback
        | EffectParam::DelayMix
        | EffectParam::Drive => format!("{:.0}%", val * 100.0),
        EffectParam::DelayTimeMs | EffectParam::CompReleaseMs => format!("{val:.0} ms"),
        EffectParam::CompAttackMs => format!("{val:.1} ms"),
        EffectParam::EqLowGain | EffectParam::EqMidGain | EffectParam::EqHighGain => {
            format!("{val:+.1} dB")
        }
        EffectParam::EqMidFreq => format_hz(val),
        EffectParam::CompThreshold => format!("{val:.1} dB"),
        EffectParam::CompRatio => {
            if val <= 1.01 {
                "Off".into()
            } else {
                format!("{val:.1}:1")
            }
        }
    }
}

pub(super) fn return_param_bounds(p: ReturnParam) -> (f32, f32, f32, bool) {
    // (min, max, default, is_log)
    match p {
        ReturnParam::RevGain | ReturnParam::DlyGain => (0.0, 1.25, 1.0, false),
        ReturnParam::RevRoomSize | ReturnParam::RevDamping => (0.0, 1.0, 0.5, false),
        ReturnParam::RevWidth | ReturnParam::DlyWidth => (0.0, 1.0, 1.0, false),
        ReturnParam::DlyTimeMs => (10.0, 2000.0, 300.0, false),
        ReturnParam::DlyFeedback => (0.0, 0.95, 0.35, false),
        ReturnParam::RevPredelay => (0.0, 250.0, 0.0, false),
        ReturnParam::RevLowCut | ReturnParam::DlyLowCut => (20.0, 2000.0, 20.0, true),
        ReturnParam::RevHighCut | ReturnParam::DlyHighCut => (500.0, 20000.0, 20000.0, true),
        ReturnParam::DlyModDepth => (0.0, 20.0, 0.0, false),
        ReturnParam::DlyModRate => (0.05, 8.0, 0.3, false),
    }
}

pub(super) fn return_param_to_norm(p: ReturnParam, value: f32) -> f32 {
    let (min, max, _, is_log) = return_param_bounds(p);
    if is_log {
        log_norm(value.max(min), min, max)
    } else {
        ((value - min) / (max - min)).clamp(0.0, 1.0)
    }
}

pub(super) fn return_param_from_norm(p: ReturnParam, norm: f32) -> f32 {
    let (min, max, _, is_log) = return_param_bounds(p);
    let raw = if is_log {
        from_log_norm(norm, min, max)
    } else {
        min + (max - min) * norm.clamp(0.0, 1.0)
    };
    if matches!(p, ReturnParam::RevLowCut | ReturnParam::DlyLowCut) && raw <= 22.0 {
        0.0
    } else {
        raw
    }
}

pub(super) fn return_param_default_norm(p: ReturnParam) -> f32 {
    let (_, _, def, _) = return_param_bounds(p);
    return_param_to_norm(p, def)
}

pub(super) fn format_return_value(p: ReturnParam, val: f32) -> String {
    match p {
        ReturnParam::RevGain
        | ReturnParam::RevRoomSize
        | ReturnParam::RevDamping
        | ReturnParam::RevWidth
        | ReturnParam::DlyGain
        | ReturnParam::DlyFeedback
        | ReturnParam::DlyWidth => format!("{:.0}%", val * 100.0),
        ReturnParam::DlyTimeMs | ReturnParam::RevPredelay => format!("{val:.0} ms"),
        ReturnParam::RevLowCut | ReturnParam::DlyLowCut => {
            if val <= 20.0 {
                "Off".into()
            } else {
                format_hz(val)
            }
        }
        ReturnParam::RevHighCut | ReturnParam::DlyHighCut => format_hz(val),
        ReturnParam::DlyModDepth => format!("{val:.1} ms"),
        ReturnParam::DlyModRate => format!("{val:.2} Hz"),
    }
}
