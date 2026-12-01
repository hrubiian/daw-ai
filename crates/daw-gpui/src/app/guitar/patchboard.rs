use super::*;
use daw_core::audio::{
    amp::{GuitarRouting, GuitarStage},
    pedals::{DriveMode, GuitarEchoMode, ModulationMode, ReverbMode},
};

#[derive(Clone, Copy)]
struct StageDrag(GuitarStage);

fn mode_label<M: std::fmt::Debug + PartialEq>(mode: M, off: M) -> Option<String> {
    (mode != off).then(|| format!("{mode:?}"))
}

impl DawView {
    fn move_guitar_stage(&mut self, stage: GuitarStage, target: GuitarStage) {
        if stage != target && !self.config.guitar.ampforge_enabled {
            self.edit_amp(|amp| amp.routing.move_stage(stage, target));
        }
    }

    pub(super) fn guitar_patchboard(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme();
        let accent = self.accent();
        let guitar = &self.config.guitar;
        let amp = guitar.amp;
        let stages = amp.routing.stages();
        let incoming = |label: &'static str| {
            div()
                .mt(px(15.))
                .text_xs()
                .flex_shrink_0()
                .text_color(rgb(theme.text_dim))
                .child(label)
        };
        let cable = || {
            div()
                .mt(px(23.))
                .w(px(13.))
                .h(px(2.))
                .flex_shrink_0()
                .bg(rgb(theme.text_dim))
        };
        let mut path = div().flex().items_start().child(incoming("In"));
        for (i, stage) in stages.into_iter().enumerate() {
            let (name, mode) = match stage {
                GuitarStage::Drive => ("Drive", mode_label(amp.pedals.drive.mode, DriveMode::Off)),
                GuitarStage::Amp => (
                    if guitar.nam_path.is_some() {
                        "NAM"
                    } else {
                        "Amp"
                    },
                    amp.amp_on.then(|| "On".into()),
                ),
                GuitarStage::Cabinet => (
                    "Cabinet",
                    match amp.cabinet {
                        Cabinet::Off => None,
                        Cabinet::BuiltIn => Some("Built-in".into()),
                        Cabinet::Ir => Some("A/B IR".into()),
                    },
                ),
                GuitarStage::Modulation => (
                    "Mod",
                    mode_label(amp.pedals.modulation.mode, ModulationMode::Off),
                ),
                GuitarStage::Echo => (
                    "Echo",
                    mode_label(amp.pedals.echo.mode, GuitarEchoMode::Off),
                ),
                GuitarStage::Reverb => (
                    "Reverb",
                    mode_label(amp.pedals.reverb.mode, ReverbMode::Off),
                ),
            };
            let id = format!("guitar-stage-{stage:?}");
            let mut moves = div().flex().justify_center().gap_1().text_xs();
            for (target, arrow, direction) in [
                (
                    i.checked_sub(1).and_then(|index| stages.get(index)),
                    "←",
                    "earlier",
                ),
                (stages.get(i + 1), "→", "later"),
            ] {
                if let Some(&target) = target {
                    moves = moves.child(
                        theme
                            .cell_btn_with_help(
                                format!("{id}-{direction}"),
                                arrow,
                                false,
                                theme.panel_alt,
                                format!("Move {name} {direction}").into(),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.move_guitar_stage(stage, target);
                                cx.notify();
                            })),
                    );
                }
            }
            let jack = || {
                div()
                    .w(px(7.))
                    .h(px(7.))
                    .flex_shrink_0()
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(theme.text_dim))
                    .bg(rgb(theme.bg))
            };
            path = path.child(cable()).child(
                div()
                    .id(("guitar-stage", stage as usize))
                    .debug_selector(move || id.clone())
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(theme.border))
                    .bg(rgb(theme.bg))
                    .on_drop(cx.listener(move |this, drag: &StageDrag, _, cx| {
                        this.move_guitar_stage(drag.0, stage);
                        cx.notify();
                    }))
                    .drag_over(move |style, drag: &StageDrag, _, _| {
                        if drag.0 == stage {
                            style
                        } else {
                            style.border_color(rgb(accent))
                        }
                    })
                    .child(
                        div()
                            .id(("guitar-stage-grip", stage as usize))
                            .debug_selector(move || format!("guitar-stage-grip-{stage:?}"))
                            .cursor(gpui::CursorStyle::OpenHand)
                            .on_drag(StageDrag(stage), move |_, _, _, cx| {
                                cx.new(|_| TextTooltip {
                                    theme,
                                    text: name.into(),
                                })
                            })
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_1()
                            .py_2()
                            .child(
                                div()
                                    .w(px(18.))
                                    .h(px(3.))
                                    .rounded_full()
                                    .bg(rgb(theme.text_dim)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .child(jack())
                                    .child(div().text_xs().child(name))
                                    .child(jack()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(if mode.is_some() {
                                        accent
                                    } else {
                                        theme.text_dim
                                    }))
                                    .child(mode.unwrap_or_else(|| "Bypassed".into())),
                            ),
                    )
                    .child(div().pb_1().child(moves)),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_md()
            .bg(rgb(theme.panel))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().child("Pedalboard"))
                    .when(amp.routing != GuitarRouting::DEFAULT, |header| {
                        header.child(
                            theme
                                .cell_btn(
                                    "guitar-reset-route",
                                    "Reset order",
                                    false,
                                    theme.panel_alt,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.edit_amp(|amp| amp.routing = GuitarRouting::DEFAULT);
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(path.child(cable()).child(incoming("Out")))
            .child(
                div().text_xs().text_color(rgb(theme.text_dim)).child(
                    "Drag a block onto another slot or use the arrows to change signal order.",
                ),
            )
    }
}
