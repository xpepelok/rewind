use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Anchor, AnyElement, Context, MouseDownEvent, Pixels, Point, Size, Window, anchored, deferred,
    div, prelude::*, px, size,
};

use crate::assets::{Icon, icon};
use crate::motion::{self, DECELERATE, Key};
use crate::theme::{CONTROL_TEXT, ThemeExt};

const WIDTH: f32 = 248.0;
const ITEM: f32 = 40.0;
const EDGE: f32 = 8.0;
const PADDING: f32 = 6.0;
const ROUNDING: f32 = 10.0;
const START: f32 = 0.5;
const OPENING: Duration = Duration::from_millis(180);

pub struct Entry<A> {
    pub action: A,
    pub glyph: Icon,
    pub label: &'static str,
}

pub fn entry<A>(action: A, glyph: Icon, label: &'static str) -> Entry<A> {
    Entry {
        action,
        glyph,
        label,
    }
}

pub fn open(key: Key, window: &mut Window, cx: &mut gpui::App) {
    motion::stop(key, window, cx);
    motion::drive(key, true, OPENING, DECELERATE, window, cx);
}

pub fn close(key: Key, window: &mut Window, cx: &mut gpui::App) {
    motion::stop(key, window, cx);
}

fn height(entries: usize) -> f32 {
    ITEM * entries as f32 + PADDING * 2.0
}

pub fn opening_corner(at: Point<Pixels>, menu: Size<Pixels>, viewport: Size<Pixels>) -> Anchor {
    let room_right = viewport.width - at.x >= menu.width + px(EDGE);
    let room_below = viewport.height - at.y >= menu.height + px(EDGE);
    match (room_below, room_right) {
        (true, true) => Anchor::TopLeft,
        (true, false) => Anchor::TopRight,
        (false, true) => Anchor::BottomLeft,
        (false, false) => Anchor::BottomRight,
    }
}

type Pick<V, A> = Rc<dyn Fn(&mut V, A, &mut Window, &mut Context<V>)>;

pub struct Menu<A> {
    pub id: &'static str,
    pub key: Key,
    pub at: Point<Pixels>,
    pub entries: Vec<Entry<A>>,
}

pub fn context_menu<V: 'static, A: Copy + 'static>(
    menu: Menu<A>,
    pick: impl Fn(&mut V, A, &mut Window, &mut Context<V>) + 'static,
    dismiss: impl Fn(&mut V, &MouseDownEvent, &mut Window, &mut Context<V>) + 'static,
    window: &Window,
    cx: &mut Context<V>,
) -> AnyElement {
    let Menu {
        id,
        key,
        at,
        entries,
    } = menu;
    let p = cx.palette();
    let shown = motion::value(key, cx);
    let full = size(px(WIDTH), px(height(entries.len())));
    let corner = opening_corner(at, full, window.viewport_size());
    let grown = START + (1.0 - START) * shown;
    let pick: Pick<V, A> = Rc::new(pick);
    let items = entries.into_iter().enumerate().map(|(index, entry)| {
        let pick = pick.clone();
        let action = entry.action;
        div()
            .id((id, index))
            .flex_none()
            .w(px(WIDTH))
            .h(px(ITEM))
            .flex()
            .items_center()
            .gap(px(14.0))
            .px(px(14.0))
            .cursor_pointer()
            .hover(|style| style.bg(p.dots))
            .child(icon(entry.glyph, 20.0, p.icon))
            .child(
                div()
                    .text_size(px(CONTROL_TEXT))
                    .text_color(p.text)
                    .child(entry.label),
            )
            .on_click(cx.listener(move |view, _, window, cx| {
                cx.stop_propagation();
                pick(view, action, window, cx);
            }))
    });
    let column = div()
        .absolute()
        .w(px(WIDTH))
        .py(px(PADDING))
        .flex()
        .flex_col()
        .children(items);
    let column = match corner {
        Anchor::TopLeft => column.top_0().left_0(),
        Anchor::TopRight => column.top_0().right_0(),
        Anchor::BottomLeft => column.bottom_0().left_0(),
        _ => column.bottom_0().right_0(),
    };
    deferred(
        anchored().position(at).anchor(corner).child(
            div()
                .id(id)
                .relative()
                .w(full.width * grown)
                .h(full.height * grown)
                .overflow_hidden()
                .rounded(px(ROUNDING))
                .opacity(shown)
                .bg(p.header)
                .shadow(p.toast_shadow())
                .occlude()
                .child(column)
                .on_mouse_down_out(cx.listener(dismiss)),
        ),
    )
    .with_priority(1)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::{Anchor, point, px, size};

    use super::opening_corner;

    #[test]
    fn the_menu_opens_away_from_the_edges_it_would_cross() {
        let menu = size(px(248.0), px(132.0));
        let viewport = size(px(1000.0), px(700.0));
        let corner = |x: f32, y: f32| opening_corner(point(px(x), px(y)), menu, viewport);
        assert_eq!(corner(100.0, 100.0), Anchor::TopLeft);
        assert_eq!(corner(900.0, 100.0), Anchor::TopRight);
        assert_eq!(corner(100.0, 650.0), Anchor::BottomLeft);
        assert_eq!(corner(900.0, 650.0), Anchor::BottomRight);
    }
}
