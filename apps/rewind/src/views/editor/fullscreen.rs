use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Bounds, Context, Hsla, KeyDownEvent, MouseButton, Pixels, Point, Window,
    canvas, div, fill, linear_color_stop, linear_gradient, point, prelude::*, px, size,
};
use rewind_media::PlayerState;
use windows::Win32::UI::WindowsAndMessaging::{IDC_ARROW, LoadCursorW, SetCursor};

use super::{Editor, SEEK_STEP, Tool};
use crate::motion::{self, EASE, Key};
use crate::theme::{ICON, alpha};
use crate::ui::Tooltip;

const HIDE_AFTER: Duration = Duration::from_millis(2500);
const FADE_IN: Duration = Duration::from_millis(100);
const FADE_OUT: Duration = Duration::from_millis(200);
const CONTROLS: Key = Key::of("editor.fullscreen-controls");
const SHADE: f32 = 0.85;
const SHADE_RISE: f32 = 48.0;
const GLYPH_ARM: f32 = 6.0;
const GLYPH_LINE: f32 = 2.0;
const GLYPH_INSET: f32 = 4.0;

mod msg {
    pub const ENTER: &str = "Во весь экран";
    pub const LEAVE: &str = "Выйти из полноэкранного режима";
}

struct Blank;

impl Blank {
    fn new() -> Self {
        let blank = Self;
        blank.keep();
        blank
    }

    fn keep(&self) {
        unsafe { SetCursor(None) };
    }
}

impl Drop for Blank {
    fn drop(&mut self) {
        unsafe { SetCursor(LoadCursorW(None, IDC_ARROW).ok()) };
    }
}

pub(super) struct Fullscreen {
    tool: Tool,
    active: Instant,
    pointer: Point<Pixels>,
    controls: Option<Bounds<Pixels>>,
    shown: bool,
    blank: Option<Blank>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Scene {
    playing: bool,
    hovered: bool,
    dragging: bool,
    menu: bool,
}

impl Scene {
    fn holds(self) -> bool {
        !self.playing || self.hovered || self.dragging || self.menu
    }

    fn shows(self, idle: Duration) -> bool {
        self.holds() || idle < HIDE_AFTER
    }
}

fn corners(bounds: Bounds<Pixels>, inward: bool) -> [Bounds<Pixels>; 8] {
    let side = f32::from(bounds.size.width).min(f32::from(bounds.size.height));
    let far = side - GLYPH_INSET;
    let bar = |x: f32, y: f32, w: f32, h: f32| {
        Bounds::new(
            point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
            size(px(w), px(h)),
        )
    };
    let start = GLYPH_INSET;
    let (near_line, far_line) = if inward {
        (start + GLYPH_ARM - GLYPH_LINE, far - GLYPH_ARM)
    } else {
        (start, far - GLYPH_LINE)
    };
    let arm = far - GLYPH_ARM;
    [
        bar(start, near_line, GLYPH_ARM, GLYPH_LINE),
        bar(near_line, start, GLYPH_LINE, GLYPH_ARM),
        bar(arm, near_line, GLYPH_ARM, GLYPH_LINE),
        bar(far_line, start, GLYPH_LINE, GLYPH_ARM),
        bar(start, far_line, GLYPH_ARM, GLYPH_LINE),
        bar(near_line, arm, GLYPH_LINE, GLYPH_ARM),
        bar(arm, far_line, GLYPH_ARM, GLYPH_LINE),
        bar(far_line, arm, GLYPH_LINE, GLYPH_ARM),
    ]
}

impl Editor {
    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen.is_some()
    }

    fn menu_open(&self) -> bool {
        self.frame_menu.is_some() || self.picker.is_some() || self.confirm.is_some()
    }

    fn dragging_something(&self, cx: &App) -> bool {
        self.dragging.is_some()
            || self.lane_drag.is_some()
            || self.stage_drag.is_some()
            || cx.has_active_drag()
    }

    pub(super) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.leave_fullscreen(cx) {
            return;
        }
        if self.busy || self.player.is_none() || self.menu_open() || self.dragging_something(cx) {
            return;
        }
        window.focus(&self.focus, cx);
        self.fullscreen = Some(Fullscreen {
            tool: std::mem::replace(&mut self.tool, Tool::Pointer),
            active: Instant::now(),
            pointer: window.mouse_position(),
            controls: None,
            shown: true,
            blank: None,
        });
        motion::stop(CONTROLS, window, cx);
        motion::drive(CONTROLS, true, FADE_IN, EASE, window, cx);
        cx.notify();
    }

    pub fn leave_fullscreen(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(fullscreen) = self.fullscreen.take() else {
            return false;
        };
        self.tool = fullscreen.tool;
        cx.notify();
        true
    }

    pub(super) fn wake_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(fullscreen) = &mut self.fullscreen else {
            return;
        };
        fullscreen.active = Instant::now();
        fullscreen.blank = None;
        if !fullscreen.shown {
            fullscreen.shown = true;
            motion::drive(CONTROLS, true, FADE_IN, EASE, window, cx);
            cx.notify();
        }
    }

    pub(super) fn pointer_moved(
        &mut self,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(fullscreen) = &mut self.fullscreen
            && fullscreen.pointer != at
        {
            fullscreen.pointer = at;
            self.wake_controls(window, cx);
        }
    }

    pub(super) fn tend_controls(
        &mut self,
        playing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu = self.menu_open();
        let dragging = self.dragging_something(cx);
        let Some(fullscreen) = &mut self.fullscreen else {
            return;
        };
        let over = window.is_window_hovered();
        let scene = Scene {
            playing,
            hovered: over
                && fullscreen
                    .controls
                    .is_some_and(|controls| controls.contains(&window.mouse_position())),
            dragging,
            menu,
        };
        if scene.holds() {
            fullscreen.active = Instant::now();
        }
        let shows = scene.shows(fullscreen.active.elapsed());
        if shows != fullscreen.shown {
            fullscreen.shown = shows;
            let duration = if shows { FADE_IN } else { FADE_OUT };
            motion::drive(CONTROLS, shows, duration, EASE, window, cx);
        }
        if shows || !over {
            fullscreen.blank = None;
        } else if let Some(blank) = &fullscreen.blank {
            blank.keep();
        } else {
            fullscreen.blank = Some(Blank::new());
        }
    }

    pub(super) fn click_stage(
        &mut self,
        clicks: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if clicks > 0
            && clicks.is_multiple_of(2)
            && let Some(before) = self.before_click.take()
        {
            self.undo_click(before);
            self.toggle_fullscreen(window, cx);
        } else {
            self.before_click = Some(self.player_state());
            self.toggle_play(cx);
        }
    }

    fn undo_click(&mut self, before: PlayerState) {
        self.flash = None;
        let Some(player) = &self.player else {
            return;
        };
        if before.playing {
            player.play();
        } else {
            player.pause();
            player.seek(before.position.max(0.0));
        }
    }

    pub fn shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let pressed = !event.is_held && !event.keystroke.modifiers.modified();
        match event.keystroke.key.as_str() {
            "space" => self.toggle_play(cx),
            "left" => self.seek_by(-SEEK_STEP, cx),
            "right" => self.seek_by(SEEK_STEP, cx),
            key @ ("up" | "down") if self.audio_tracks > 0 => {
                self.listen(self.listening.nudged(key == "up"), cx)
            }
            "m" | "ь" if pressed && self.audio_tracks > 0 => {
                self.listen(self.listening.toggled(), cx)
            }
            "f" | "а" if pressed => self.toggle_fullscreen(window, cx),
            _ => return false,
        }
        self.wake_controls(window, cx);
        true
    }

    pub(super) fn fullscreen_button(&self, color: Hsla, cx: &mut Context<Self>) -> AnyElement {
        let inward = self.is_fullscreen();
        div()
            .id("fullscreen")
            .flex_none()
            .p(px(6.0))
            .cursor_pointer()
            .tooltip(Tooltip::text(if inward { msg::LEAVE } else { msg::ENTER }))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
                        for bar in corners(bounds, inward) {
                            window.paint_quad(fill(bar, color));
                        }
                    },
                )
                .size(px(ICON)),
            )
            .on_click(cx.listener(|editor, _, window, cx| editor.toggle_fullscreen(window, cx)))
            .into_any_element()
    }

    pub(super) fn fullscreen_layer(
        &self,
        stage: AnyElement,
        state: PlayerState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let shown = motion::value(CONTROLS, cx);
        let controls = (shown > 0.0).then(|| self.fullscreen_controls(state, shown, cx));
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(gpui::black())
            .child(stage)
            .children(controls)
            .into_any_element()
    }

    fn fullscreen_controls(
        &self,
        state: PlayerState,
        shown: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity().downgrade();
        let probe = canvas(
            move |bounds, _, cx| {
                entity
                    .update(cx, |editor, _| {
                        if let Some(fullscreen) = &mut editor.fullscreen {
                            fullscreen.controls = Some(bounds);
                        }
                    })
                    .ok();
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        let transport = self.transport(state, cx);
        let timeline = self.timeline(state, cx);
        let lane = self.has_effects().then(|| self.lane(cx));
        div()
            .id("fullscreen-controls")
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .pt(px(SHADE_RISE))
            .flex()
            .flex_col()
            .opacity(shown)
            .bg(linear_gradient(
                0.0,
                linear_color_stop(alpha(gpui::black(), SHADE), 0.0),
                linear_color_stop(alpha(gpui::black(), 0.0), 1.0),
            ))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(probe)
            .child(transport)
            .child(timeline)
            .children(lane)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYING: Scene = Scene {
        playing: true,
        hovered: false,
        dragging: false,
        menu: false,
    };

    #[test]
    fn the_controls_hide_only_after_a_quiet_while_of_playback() {
        assert!(PLAYING.shows(Duration::ZERO));
        assert!(PLAYING.shows(HIDE_AFTER - Duration::from_millis(1)));
        assert!(!PLAYING.shows(HIDE_AFTER));
    }

    #[test]
    fn a_pause_the_pointer_a_drag_or_a_menu_keeps_the_controls() {
        let long = HIDE_AFTER * 10;
        for scene in [
            Scene {
                playing: false,
                ..PLAYING
            },
            Scene {
                hovered: true,
                ..PLAYING
            },
            Scene {
                dragging: true,
                ..PLAYING
            },
            Scene {
                menu: true,
                ..PLAYING
            },
        ] {
            assert!(scene.shows(long), "{scene:?}");
        }
    }

    #[test]
    fn the_button_glyph_stays_inside_its_box_both_ways() {
        let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(ICON), px(ICON)));
        for inward in [false, true] {
            for bar in corners(bounds, inward) {
                assert!(bounds.contains(&bar.origin));
                assert!(bounds.contains(&bar.bottom_right()));
            }
        }
        assert_ne!(corners(bounds, false), corners(bounds, true));
    }
}
