use std::time::Duration;

use gpui::{
    AnyElement, Context, Div, Entity, FontWeight, Hsla, Render, Subscription, Window, div,
    prelude::*, px, relative,
};

use rewind_capture::Stats;
use rewind_config::{
    Corner, FontColor, Interface, MicMode, OverlayPart, StatsItem, StatsItems, StatsLayout,
};

use crate::platform::frames::Frames;
use crate::platform::sensors::{Limit, Reading};

use crate::assets::{Icon, icon};
use crate::gallery::format_duration;
use crate::motion::{self, Key};
use crate::platform;
use crate::state::{Rewind, TOAST_EXIT, Toast};
use crate::theme::{CONTROL_TEXT, FONT_FAMILY, Palette, SMALL_TEXT, ThemeExt, alpha};

const MARGIN: f32 = 24.0;
const STATS_EDGE: f32 = 0.0;
const TOAST_WIDTH: f32 = 380.0;
const TOAST_BADGE: f32 = 60.0;
const TOAST_TITLE: f32 = 15.0;
const TOAST_ENTER: Duration = Duration::from_millis(650);
const TOAST_SLIDE: f32 = 0.4;
const TOAST_FLOW: [f32; 4] = [0.4, 0.0, 0.2, 1.0];
const INDICATOR: f32 = 22.0;

pub const PARTS: [OverlayPart; 3] = [
    OverlayPart::Stats,
    OverlayPart::Indicators,
    OverlayPart::Notifications,
];

pub struct Hud {
    state: Entity<Rewind>,
    part: OverlayPart,
    captured: bool,
    shown: Shown,
    full: Option<platform::window::Extent>,
    _subscription: Subscription,
}

impl Hud {
    fn fit(&mut self, window: &Window, cx: &gpui::App) {
        if self.shown.visible() {
            if let Some(full) = self.full.take() {
                platform::window::unfold(window, full, cx);
            }
        } else if self.full.is_none() {
            self.full = platform::window::fold(window, cx);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Shown {
    toasts: Vec<Toast>,
    recording: Option<u64>,
    replay: bool,
    mic: Option<bool>,
    stats: Option<StatsShown>,
    interface: Interface,
}

fn gigabytes(megabytes: u32) -> String {
    format!("{:.1}", f64::from(megabytes) / 1024.0)
}

fn megabits(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 * 8.0 / 1_000_000.0)
}

fn clock_time(seconds: u64) -> String {
    format!(
        "{}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

pub struct Readout<'a> {
    pub stats: &'a Stats,
    pub encoding: bool,
    pub sensors: &'a Reading,
    pub frames: Option<&'a Frames>,
    pub clock: (u16, u16),
    pub session: u64,
}

pub fn stat_entries(items: &StatsItems, readout: &Readout) -> Vec<(&'static str, String)> {
    let Readout {
        stats,
        sensors,
        frames,
        ..
    } = readout;
    StatsItem::ALL
        .iter()
        .filter(|item| items.shows(**item))
        .filter_map(|item| {
            Some(match item {
                StatsItem::Fps => ("FPS", stats.display_fps.to_string()),
                StatsItem::Recording => (
                    "REC",
                    readout
                        .encoding
                        .then(|| format!("{} к/с", stats.encoded_fps))?,
                ),
                StatsItem::FrameTime => {
                    let frames = frames.as_ref()?;
                    (
                        "GAME",
                        format!("{} к/с · {:.1} мс", frames.fps, frames.frame_ms),
                    )
                }
                StatsItem::Low1 => ("1%", frames.as_ref()?.low_1?.to_string()),
                StatsItem::Low01 => ("0.1%", frames.as_ref()?.low_01?.to_string()),
                StatsItem::FrameGraph => return None,
                StatsItem::GpuLoad => ("GPU", format!("{}%", sensors.gpu_load?)),
                StatsItem::GpuTemperature => ("TEMP", format!("{}°C", sensors.gpu_temperature?)),
                StatsItem::GpuMemory => {
                    let (used, total) = sensors.gpu_memory_mb?;
                    (
                        "VRAM",
                        format!("{}/{} ГБ", gigabytes(used), gigabytes(total)),
                    )
                }
                StatsItem::GpuClock => ("CLK", format!("{} МГц", sensors.gpu_clock_mhz?)),
                StatsItem::GpuMemoryClock => {
                    ("MCLK", format!("{} МГц", sensors.gpu_memory_clock_mhz?))
                }
                StatsItem::GpuEncoder => ("ENC", format!("{}%", sensors.gpu_encoder?)),
                StatsItem::GpuLimit => (
                    "LIMIT",
                    match sensors.gpu_limit? {
                        Limit::Nothing => "нет",
                        Limit::Heat => "перегрев",
                        Limit::Power => "мощность",
                    }
                    .to_owned(),
                ),
                StatsItem::GpuFan => ("FAN", format!("{}%", sensors.gpu_fan?)),
                StatsItem::GpuPower => ("PWR", format!("{} Вт", sensors.gpu_power_watts?)),
                StatsItem::CpuLoad => ("CPU", format!("{}%", sensors.cpu_load?)),
                StatsItem::CpuBusiestCore => ("CORE", format!("{}%", sensors.cpu_busiest_core?)),
                StatsItem::CpuClock => (
                    "FREQ",
                    format!("{:.2} ГГц", f64::from(sensors.cpu_clock_mhz?) / 1000.0),
                ),
                StatsItem::Memory => {
                    let (used, total) = sensors.memory_mb?;
                    (
                        "RAM",
                        format!("{}/{} ГБ", gigabytes(used), gigabytes(total)),
                    )
                }
                StatsItem::Network => {
                    let (down, up) = sensors.network_bytes?;
                    (
                        "NET",
                        format!("↓{} ↑{} Мбит/с", megabits(down), megabits(up)),
                    )
                }
                StatsItem::Buffer => (
                    "BUF",
                    readout
                        .encoding
                        .then(|| format!("{} с", stats.buffered.as_secs()))?,
                ),
                StatsItem::Dropped => {
                    ("DROP", readout.encoding.then(|| stats.dropped.to_string())?)
                }
                StatsItem::Disk => ("DISK", format!("{} ГБ", sensors.disk_free_gb?)),
                StatsItem::Battery => ("BAT", format!("{}%", sensors.battery?)),
                StatsItem::Clock => (
                    "TIME",
                    format!("{}:{:02}", readout.clock.0, readout.clock.1),
                ),
                StatsItem::Session => ("UP", clock_time(readout.session)),
            })
        })
        .collect()
}

fn local_clock() -> (u16, u16) {
    let now = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (now.wHour, now.wMinute)
}

type StatsShown = (Vec<(&'static str, String)>, Vec<f32>);

fn stats_of(rewind: &Rewind) -> Option<StatsShown> {
    let interface = &rewind.settings.interface;
    if !rewind.settings.stats_visible || interface.stats_corner == Corner::Off {
        return None;
    }
    let entries = stat_entries(
        &interface.stats_items,
        &Readout {
            stats: &rewind.stats,
            encoding: rewind.replay_enabled() || rewind.is_recording(),
            sensors: &rewind.sensors,
            frames: rewind.frames.as_ref(),
            clock: local_clock(),
            session: rewind.started.elapsed().as_secs(),
        },
    );
    let graph = interface
        .stats_items
        .shows(StatsItem::FrameGraph)
        .then(|| rewind.frames.as_ref().map(|frames| frames.graph.clone()))
        .flatten()
        .unwrap_or_default();
    (!entries.is_empty() || !graph.is_empty()).then_some((entries, graph))
}

const GRAPH_HEIGHT: f32 = 36.0;
const GRAPH_BAR: f32 = 2.0;
const GRAPH_FLOOR_MS: f32 = 1000.0 / 30.0;

pub fn bar_heights(graph: &[f32]) -> Vec<f32> {
    let ceiling = graph.iter().copied().fold(GRAPH_FLOOR_MS, f32::max);
    graph
        .iter()
        .map(|frame| (frame / ceiling).clamp(0.03, 1.0) * GRAPH_HEIGHT)
        .collect()
}

impl Shown {
    fn of(rewind: &Rewind, part: OverlayPart) -> Self {
        let interface = rewind.settings.interface.clone();
        let toasts = if part == OverlayPart::Notifications {
            rewind.toasts.clone()
        } else {
            Vec::new()
        };
        let stats = (part == OverlayPart::Stats)
            .then(|| stats_of(rewind))
            .flatten();
        Self {
            toasts,
            recording: rewind.recording.map(|elapsed| elapsed.as_secs()),
            replay: rewind.replay_enabled(),
            mic: (rewind.settings.audio.mic_mode != MicMode::Off).then(|| rewind.mic_enabled()),
            stats,
            interface,
        }
        .only(part)
    }

    fn only(mut self, part: OverlayPart) -> Self {
        if part != OverlayPart::Notifications {
            self.toasts.clear();
        }
        if part != OverlayPart::Indicators {
            self.recording = None;
            self.replay = false;
            self.mic = None;
        }
        if part != OverlayPart::Stats {
            self.stats = None;
        }
        self
    }

    fn visible(&self) -> bool {
        let interface = &self.interface;
        !self.toasts.is_empty()
            || self.stats.is_some()
            || (self.recording.is_some() && interface.recording_indicator != Corner::Off)
            || (self.replay && interface.replay_indicator != Corner::Off)
            || (self.mic.is_some() && interface.mic_indicator != Corner::Off)
    }

    fn raises_over(&self, before: &Shown) -> bool {
        let fresh_toast = self
            .toasts
            .iter()
            .any(|toast| before.toasts.iter().all(|old| old.id != toast.id));
        fresh_toast || (self.visible() && !before.visible())
    }
}

impl Hud {
    pub fn new(
        state: Entity<Rewind>,
        part: OverlayPart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let captured = state.read(cx).settings.captured.shows(part);
        platform::window::prepare_hud(window, captured);
        let shown = Shown::of(state.read(cx), part);
        let subscription = cx.observe_in(&state, window, move |hud, state, window, cx| {
            let captured = state.read(cx).settings.captured.shows(part);
            if captured != hud.captured {
                hud.captured = captured;
                platform::window::show_in_capture(window, captured);
            }
            let shown = Shown::of(state.read(cx), part);
            if shown == hud.shown {
                return;
            }
            if shown.raises_over(&hud.shown) {
                platform::window::keep_on_top(window);
            }
            hud.shown = shown;
            hud.fit(window, cx);
            cx.notify();
        });
        let mut hud = Self {
            state,
            part,
            captured,
            shown,
            full: None,
            _subscription: subscription,
        };
        hud.fit(window, cx);
        hud
    }
}

fn phases(shown: f32) -> (f32, f32) {
    let shown = shown.clamp(0.0, 1.0);
    let slide = (shown / TOAST_SLIDE).min(1.0);
    let wipe = ((shown - TOAST_SLIDE) / (1.0 - TOAST_SLIDE)).max(0.0);
    (slide, wipe)
}

fn font_color(color: FontColor, p: &Palette) -> Hsla {
    match color {
        FontColor::White => p.white,
        FontColor::Green => p.stats_green,
        FontColor::Yellow => p.yellow,
    }
}

fn anchored(corner: Corner, content: Div) -> Option<Div> {
    let (top, left) = match corner {
        Corner::Off => return None,
        Corner::TopLeft => (true, true),
        Corner::TopRight => (true, false),
        Corner::BottomLeft => (false, true),
        Corner::BottomRight => (false, false),
    };
    let base = div().absolute().p(px(MARGIN));
    let base = if top { base.top_0() } else { base.bottom_0() };
    let base = if left { base.left_0() } else { base.right_0() };
    Some(base.child(content))
}

fn spaced(fraction: f32, content: Div, vertical: bool) -> Div {
    let fraction = fraction.clamp(0.0, 1.0);
    let before = div().flex_shrink_1().flex_basis(relative(fraction));
    let after = div().flex_shrink_1().flex_basis(relative(1.0 - fraction));
    let line = if vertical {
        div().size_full().flex().flex_col()
    } else {
        div().size_full().flex()
    };
    line.child(before).child(content.flex_none()).child(after)
}

impl Hud {
    fn toasts(&self, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let toasts = self.state.read(cx).toasts.clone();
        let cards = toasts
            .into_iter()
            .map(|toast| {
                let key = Key::new("toast", toast.id);
                if toast.leaving {
                    motion::drive(key, false, TOAST_EXIT, TOAST_FLOW, window, cx);
                } else if !motion::is_on(key, cx) {
                    motion::drive(key, true, TOAST_ENTER, TOAST_FLOW, window, cx);
                }
                let (slide, wipe) = phases(motion::value(key, cx));
                let tone = if toast.error { p.warning } else { p.accent };
                let cover = TOAST_BADGE + (TOAST_WIDTH - TOAST_BADGE) * (1.0 - wipe);
                div()
                    .relative()
                    .left(px((1.0 - slide) * TOAST_WIDTH))
                    .flex()
                    .min_h(px(TOAST_BADGE))
                    .bg(p.toast)
                    .shadow(p.toast_shadow())
                    .child(div().flex_none().w(px(TOAST_BADGE)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .justify_center()
                            .gap(px(2.0))
                            .px(px(16.0))
                            .py(px(12.0))
                            .child(
                                div()
                                    .text_size(px(TOAST_TITLE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.title)
                                    .child(toast.title),
                            )
                            .when_some(toast.detail, |text, detail| {
                                text.child(
                                    div()
                                        .text_size(px(SMALL_TEXT))
                                        .text_color(p.muted)
                                        .child(detail),
                                )
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .w(px(cover))
                            .bg(tone),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .w(px(TOAST_BADGE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(toast.icon, 26.0, p.stage)),
                    )
            })
            .collect::<Vec<_>>();
        div()
            .absolute()
            .top(px(MARGIN))
            .right(px(0.0))
            .w(px(TOAST_WIDTH))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .children(cards)
    }

    fn indicators(&self, p: &Palette, cx: &Context<Self>) -> Vec<AnyElement> {
        let rewind = self.state.read(cx);
        let interface = &rewind.settings.interface;
        let mut groups: Vec<(Corner, Vec<AnyElement>)> = Vec::with_capacity(3);
        let mut place = |corner: Corner, element: AnyElement| {
            if corner == Corner::Off {
                return;
            }
            match groups.iter_mut().find(|(other, _)| *other == corner) {
                Some((_, elements)) => elements.push(element),
                None => groups.push((corner, vec![element])),
            }
        };
        if let Some(elapsed) = rewind.recording {
            place(
                interface.recording_indicator,
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(Icon::Record, INDICATOR, p.record))
                    .child(
                        div()
                            .text_size(px(CONTROL_TEXT))
                            .text_color(if p.soft { p.white } else { p.title })
                            .child(format_duration(elapsed)),
                    )
                    .into_any_element(),
            );
        }
        if rewind.replay_enabled() {
            place(
                interface.replay_indicator,
                icon(Icon::Replay, INDICATOR, p.accent).into_any_element(),
            );
        }
        if rewind.settings.audio.mic_mode != MicMode::Off {
            let glyph = if rewind.mic_enabled() {
                Icon::Mic
            } else {
                Icon::MicOff
            };
            place(
                interface.mic_indicator,
                icon(glyph, INDICATOR, if p.soft { p.white } else { p.title }).into_any_element(),
            );
        }
        groups
            .into_iter()
            .filter_map(|(corner, elements)| {
                anchored(
                    corner,
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(8.0))
                        .py(px(4.0))
                        .bg(p.indicator)
                        .children(elements),
                )
            })
            .map(IntoElement::into_any_element)
            .collect()
    }

    fn stats(&self, p: &Palette) -> Option<AnyElement> {
        let interface = &self.shown.interface;
        let color = font_color(interface.stats_font_color, p);
        let (entries, graph) = self.shown.stats.as_ref()?;
        let entries = entries.iter().map(|(name, value)| {
            div()
                .flex()
                .gap(px(6.0))
                .child(div().text_color(p.stats_label).child(*name))
                .child(div().text_color(color).child(value.clone()))
        });
        let bars = (!graph.is_empty()).then(|| {
            div()
                .flex()
                .flex_none()
                .items_end()
                .h(px(GRAPH_HEIGHT))
                .children(
                    bar_heights(graph)
                        .into_iter()
                        .map(|height| div().w(px(GRAPH_BAR)).h(px(height)).bg(color)),
                )
        });
        let content = div()
            .flex()
            .when(interface.stats_layout == StatsLayout::Column, |content| {
                content.flex_col()
            })
            .gap(px(14.0))
            .px(px(8.0))
            .py(px(4.0))
            .bg(alpha(
                p.stats_backdrop,
                f32::from(interface.stats_opacity) / 100.0,
            ))
            .text_size(px(interface.stats_font_size.pixels()))
            .children(entries)
            .children(bars);
        let horizontal = spaced(f32::from(interface.stats_x) / 100.0, content, false);
        Some(
            div()
                .absolute()
                .inset_0()
                .p(px(STATS_EDGE))
                .child(spaced(
                    f32::from(interface.stats_y) / 100.0,
                    horizontal.h_auto(),
                    true,
                ))
                .into_any_element(),
        )
    }
}

impl Render for Hud {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.palette();
        let layer = div().font_family(FONT_FAMILY).size_full().relative();
        match self.part {
            OverlayPart::Notifications => {
                let toasts = self.toasts(&p, window, cx);
                motion::keep_alive(window, cx);
                layer.child(toasts)
            }
            OverlayPart::Indicators => layer.children(self.indicators(&p, cx)),
            OverlayPart::Stats | OverlayPart::Panel => layer.children(self.stats(&p)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toast(id: u64) -> Toast {
        Toast {
            id,
            icon: Icon::Check,
            title: String::new(),
            detail: None,
            error: false,
            leaving: false,
            stamp: id,
        }
    }

    fn empty() -> Shown {
        Shown {
            toasts: Vec::new(),
            recording: None,
            replay: false,
            mic: None,
            stats: None,
            interface: Interface::default(),
        }
    }

    #[test]
    fn each_window_keeps_only_its_own_part() {
        let all = Shown {
            toasts: vec![toast(1)],
            recording: Some(3),
            replay: true,
            mic: Some(true),
            stats: Some((vec![("FPS", "60".to_owned())], Vec::new())),
            interface: Interface::default(),
        };
        let toasts = all.clone().only(OverlayPart::Notifications);
        assert_eq!(toasts.toasts.len(), 1);
        assert!(toasts.recording.is_none() && !toasts.replay && toasts.stats.is_none());
        let indicators = all.clone().only(OverlayPart::Indicators);
        assert!(indicators.toasts.is_empty() && indicators.stats.is_none());
        assert!(indicators.replay && indicators.mic.is_some());
        let stats = all.only(OverlayPart::Stats);
        assert!(stats.toasts.is_empty() && !stats.replay && stats.stats.is_some());
    }

    #[test]
    fn a_toast_slides_in_fully_green_and_then_uncovers_its_text() {
        assert_eq!(phases(0.0), (0.0, 0.0));
        let (slide, wipe) = phases(TOAST_SLIDE / 2.0);
        assert!(slide > 0.0 && slide < 1.0 && wipe == 0.0);
        assert_eq!(phases(TOAST_SLIDE), (1.0, 0.0));
        let (slide, wipe) = phases(0.7);
        assert!(slide == 1.0 && wipe > 0.0 && wipe < 1.0);
        assert_eq!(phases(1.0), (1.0, 1.0));
    }

    #[test]
    fn only_the_chosen_and_available_values_are_listed() {
        let stats = Stats {
            display_fps: 144,
            encoded_fps: 60,
            ..Stats::default()
        };
        let sensors = Reading {
            gpu_load: Some(97),
            gpu_temperature: Some(71),
            network_bytes: Some((1_250_000, 125_000)),
            ..Reading::default()
        };
        let frames = Frames {
            fps: 143,
            frame_ms: 7.0,
            low_1: Some(101),
            low_01: None,
            graph: vec![7.0; 4],
        };
        let items = StatsItems {
            shown: vec![
                StatsItem::Network,
                StatsItem::Fps,
                StatsItem::Recording,
                StatsItem::Low1,
                StatsItem::Low01,
                StatsItem::GpuLoad,
                StatsItem::GpuFan,
                StatsItem::Session,
            ],
        };
        let readout = Readout {
            stats: &stats,
            encoding: false,
            sensors: &sensors,
            frames: Some(&frames),
            clock: (9, 5),
            session: 3725,
        };
        assert_eq!(
            stat_entries(&items, &readout),
            vec![
                ("FPS", "144".to_owned()),
                ("1%", "101".to_owned()),
                ("GPU", "97%".to_owned()),
                ("NET", "↓10.0 ↑1.0 Мбит/с".to_owned()),
                ("UP", "1:02:05".to_owned()),
            ]
        );
    }

    #[test]
    fn the_graph_is_scaled_to_its_slowest_frame() {
        let heights = bar_heights(&[10.0, 100.0, 50.0]);
        assert_eq!(heights[1], GRAPH_HEIGHT);
        assert_eq!(heights[2], GRAPH_HEIGHT / 2.0);
        let smooth = bar_heights(&[1000.0 / 144.0]);
        assert!(smooth[0] < GRAPH_HEIGHT / 3.0);
    }

    #[test]
    fn nothing_shown_is_invisible() {
        assert!(!empty().visible());
        let mut hidden = empty();
        hidden.replay = true;
        hidden.interface.replay_indicator = Corner::Off;
        assert!(!hidden.visible());
    }

    #[test]
    fn new_toast_raises_but_leaving_one_does_not() {
        let before = Shown {
            toasts: vec![toast(1)],
            ..empty()
        };
        let fresh = Shown {
            toasts: vec![toast(1), toast(2)],
            ..empty()
        };
        assert!(fresh.raises_over(&before));
        let mut leaving = before.clone();
        leaving.toasts[0].leaving = true;
        assert_ne!(leaving, before);
        assert!(!leaving.raises_over(&before));
    }

    #[test]
    fn becoming_visible_raises_once() {
        let recording = Shown {
            recording: Some(0),
            ..empty()
        };
        assert!(recording.raises_over(&empty()));
        let later = Shown {
            recording: Some(1),
            ..empty()
        };
        assert_ne!(later, recording);
        assert!(!later.raises_over(&recording));
    }
}
