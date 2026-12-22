use gpui::{AnyElement, Context, Global, ScrollDelta, ScrollEvent, div, prelude::*, px};

use super::Editor;
use crate::assets::{Icon, icon};
use crate::theme::{ICON, ThemeExt};
use crate::ui::{Slider, Tooltip};

const PERCENT: f32 = 100.0;
const FULL: u32 = 100;
const STEP: u32 = 5;
const SLIDER_WIDTH: f32 = 110.0;
const WHEEL_STEP: f32 = 20.0;

mod msg {
    pub const MUTE: &str = "Выключить звук (M)";
    pub const UNMUTE: &str = "Включить звук (M)";
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Listening {
    level: u32,
    muted: bool,
}

impl Default for Listening {
    fn default() -> Self {
        Self {
            level: FULL,
            muted: false,
        }
    }
}

impl Global for Listening {}

impl Listening {
    pub(super) fn gain(self) -> f32 {
        self.shown() as f32 / PERCENT
    }

    fn shown(self) -> u32 {
        if self.muted { 0 } else { self.level }
    }

    fn at(level: u32) -> Self {
        Self {
            level: level.min(FULL),
            muted: false,
        }
    }

    pub(super) fn nudged(self, louder: bool) -> Self {
        if louder {
            Self::at(self.level + STEP)
        } else {
            Self {
                level: self.level.saturating_sub(STEP),
                ..self
            }
        }
    }

    pub(super) fn toggled(self) -> Self {
        if self.shown() > 0 {
            Self {
                muted: true,
                ..self
            }
        } else if self.level == 0 {
            Self::default()
        } else {
            Self::at(self.level)
        }
    }
}

fn wheel_steps(carried: f32, delta: f32) -> (i32, f32) {
    let total = if carried * delta < 0.0 {
        delta
    } else {
        carried + delta
    };
    let steps = (total / WHEEL_STEP).trunc();
    (steps as i32, total - steps * WHEEL_STEP)
}

impl Editor {
    pub(super) fn listen(&mut self, listening: Listening, cx: &mut Context<Self>) {
        self.listening = listening;
        cx.set_global(listening);
        self.sync_audio();
        cx.notify();
    }

    fn on_volume_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.audio_tracks == 0 {
            return;
        }
        let delta = match event.delta {
            ScrollDelta::Lines(lines) => lines.y.clamp(-1.0, 1.0) * WHEEL_STEP,
            ScrollDelta::Pixels(pixels) => f32::from(pixels.y),
        };
        let (steps, rest) = wheel_steps(self.volume_wheel, delta);
        self.volume_wheel = rest;
        let mut next = self.listening;
        for _ in 0..steps.unsigned_abs() {
            next = next.nudged(steps > 0);
        }
        if next != self.listening {
            self.listen(next, cx);
        }
    }

    pub(super) fn volume(&self, over: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = cx.palette();
        let enabled = self.audio_tracks > 0;
        let level = self.listening.shown();
        let silent = level == 0;
        let color = match (enabled, silent, over) {
            (false, ..) => p.disabled,
            (_, true, _) => p.record,
            (_, _, true) => p.white,
            _ => p.icon,
        };
        let entity = cx.entity();
        div()
            .id("listening")
            .flex_none()
            .flex()
            .items_center()
            .gap(px(10.0))
            .on_scroll(cx.listener(|editor, event, _, cx| editor.on_volume_wheel(event, cx)))
            .child(
                div()
                    .id("listening-mute")
                    .flex_none()
                    .child(icon(
                        if silent { Icon::MicOff } else { Icon::Audio },
                        ICON,
                        color,
                    ))
                    .when(enabled, |toggle| {
                        toggle
                            .cursor_pointer()
                            .tooltip(Tooltip::text(if silent { msg::UNMUTE } else { msg::MUTE }))
                            .on_click(cx.listener(|editor, _, _, cx| {
                                editor.listen(editor.listening.toggled(), cx)
                            }))
                    }),
            )
            .child(
                div().w(px(SLIDER_WIDTH)).flex().child(
                    Slider::new("listening-level", level, 0, FULL, STEP)
                        .disabled(!enabled)
                        .on_input(move |level, _, cx| {
                            entity.update(cx, |editor, cx| editor.listen(Listening::at(level), cx))
                        }),
                ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_level_moves_in_steps_and_stays_within_its_limits() {
        let full = Listening::default();
        assert_eq!(full.nudged(true), full);
        assert_eq!(full.nudged(false).level, 95);
        assert_eq!(Listening::at(3).nudged(false).level, 0);
        assert_eq!(Listening::at(400).level, FULL);
    }

    #[test]
    fn muting_keeps_the_level_and_making_it_louder_brings_the_sound_back() {
        let muted = Listening::at(40).toggled();
        assert_eq!(muted.gain(), 0.0);
        assert_eq!(muted.toggled(), Listening::at(40));
        assert_eq!(muted.nudged(true), Listening::at(45));
        assert_eq!(muted.nudged(false).gain(), 0.0);
        assert_eq!(Listening::at(0).toggled(), Listening::default());
    }

    #[test]
    fn small_wheel_moves_add_up_and_a_turn_back_starts_over() {
        assert_eq!(wheel_steps(0.0, 20.0), (1, 0.0));
        assert_eq!(wheel_steps(12.0, 10.0), (1, 2.0));
        assert_eq!(wheel_steps(12.0, -5.0), (0, -5.0));
    }
}
