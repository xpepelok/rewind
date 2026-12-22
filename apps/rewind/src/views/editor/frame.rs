use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{AnyElement, Context, MouseButton, MouseDownEvent, Pixels, Point, Window};
use image::{ImageFormat, RgbaImage};
use rewind_media::{Frame, frame_at};
use rewind_trace::{Traced, trace};

use super::Editor;
use crate::assets::Icon;
use crate::motion::Key;
use crate::platform::clipboard;
use crate::ui::menu::{self, Entry, entry};

const AREA: &str = "editor";
const MENU_KEY: Key = Key::of("editor.frame-menu");
const EXTENSION: &str = "png";

mod msg {
    pub const COPIED: &str = "Кадр скопирован в буфер обмена";
    pub const SAVED: &str = "Кадр сохранён";
    pub const COPY_FAILED: &str = "Не удалось скопировать кадр";
    pub const SAVE_FAILED: &str = "Не удалось сохранить кадр";
    pub const FILTER: &str = "Картинка PNG";
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Copy,
    Save,
    SaveAs,
}

fn entries() -> Vec<Entry<Action>> {
    vec![
        entry(Action::Copy, Icon::Copy, "Скопировать кадр"),
        entry(Action::Save, Icon::Photo, "Сохранить кадр"),
        entry(Action::SaveAs, Icon::Save, "Сохранить кадр как…"),
    ]
}

#[derive(Clone, Copy)]
pub(super) struct FrameMenu {
    at: Point<Pixels>,
    position: f64,
}

fn frame_name(stem: &str, number: u32) -> String {
    format!("{stem}-frame-{number}.{EXTENSION}")
}

fn free_frame_path(video: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let stem = video
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let folder = video.parent().unwrap_or(Path::new("."));
    let mut number = 1;
    loop {
        let path = folder.join(frame_name(&stem, number));
        if !taken(&path) {
            return path;
        }
        number += 1;
    }
}

fn with_extension(mut path: PathBuf) -> PathBuf {
    let named = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(EXTENSION));
    if !named {
        path.as_mut_os_string().push(format!(".{EXTENSION}"));
    }
    path
}

fn png_of(frame: Frame) -> Result<Vec<u8>, String> {
    let (width, height) = (frame.width, frame.height);
    let mut pixels = frame.pixels;
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = u8::MAX;
    }
    let image = RgbaImage::from_raw(width, height, pixels).ok_or("кадр прочитан не целиком")?;
    let mut out = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(out)
}

fn deliver(source: &Path, at: Duration, target: Option<&Path>) -> Result<(), String> {
    let _runtime = rewind_media::Runtime::enter().map_err(|error| error.to_string())?;
    let frame = frame_at(source, at)
        .traced(AREA, "read the frame under the playhead")
        .map_err(|error| error.to_string())?;
    trace!(
        AREA,
        "frame at {at:?} read, {}x{}, going to {target:?}", frame.width, frame.height
    );
    let png = png_of(frame)?;
    match target {
        Some(path) => std::fs::write(path, png).map_err(|error| error.to_string()),
        None => clipboard::copy_image(&png),
    }
}

impl Editor {
    pub(super) fn on_stage_right(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let inside = self
            .picture
            .is_none_or(|picture| picture.contains(&event.position));
        if self.frame.is_none() || !inside || self.busy {
            return;
        }
        cx.stop_propagation();
        window.focus(&self.focus, cx);
        if let Some(player) = &self.player {
            player.pause();
        }
        self.picker = None;
        self.frame_menu = Some(FrameMenu {
            at: event.position,
            position: self.player_state().position.max(0.0),
        });
        menu::open(MENU_KEY, window, cx);
        cx.notify();
    }

    fn reopens(&self, event: &MouseDownEvent) -> bool {
        event.button == MouseButton::Right
            && self
                .picture
                .is_none_or(|picture| picture.contains(&event.position))
    }

    pub(super) fn close_frame_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let open = self.frame_menu.take().is_some();
        if open {
            menu::close(MENU_KEY, window, cx);
            cx.notify();
        }
        open
    }

    fn run_frame(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.frame_menu else {
            return;
        };
        self.close_frame_menu(window, cx);
        let source = self.path.clone();
        let at = Duration::from_secs_f64(menu.position);
        let suggested = free_frame_path(&source, |path| path.exists());
        let picking = (action == Action::SaveAs).then(|| {
            let mut dialog = rfd::AsyncFileDialog::new()
                .add_filter(msg::FILTER, &[EXTENSION])
                .set_parent(window);
            if let Some(folder) = suggested.parent() {
                dialog = dialog.set_directory(folder);
            }
            if let Some(name) = suggested.file_name() {
                dialog = dialog.set_file_name(name.to_string_lossy());
            }
            dialog.save_file()
        });
        cx.spawn(async move |this, cx| {
            let target = match (action, picking) {
                (Action::Copy, _) => None,
                (_, Some(picking)) => match picking.await {
                    Some(file) => Some(with_extension(file.path().to_path_buf())),
                    None => return,
                },
                (_, None) => Some(suggested),
            };
            let written = target.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move { deliver(&source, at, written.as_deref()) })
                .await;
            this.update(cx, |editor, cx| {
                editor.state.update(cx, |rewind, cx| {
                    let name = target.as_deref().and_then(Path::file_name);
                    let name = name.map(|name| name.to_string_lossy().into_owned());
                    match (outcome, target.is_some()) {
                        (Ok(()), true) => {
                            rewind.toast(Icon::Photo, msg::SAVED, name, false, cx);
                            rewind.refresh_gallery_later(cx);
                        }
                        (Ok(()), false) => rewind.toast(Icon::Photo, msg::COPIED, None, false, cx),
                        (Err(error), true) => {
                            rewind.toast(Icon::Photo, msg::SAVE_FAILED, Some(error), true, cx);
                        }
                        (Err(error), false) => {
                            rewind.toast(Icon::Photo, msg::COPY_FAILED, Some(error), true, cx);
                        }
                    }
                });
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn frame_menu_layer(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let at = self.frame_menu?.at;
        Some(menu::context_menu(
            menu::Menu {
                id: "frame-menu",
                key: MENU_KEY,
                at,
                entries: entries(),
            },
            |editor: &mut Self, action, window, cx| editor.run_frame(action, window, cx),
            |editor: &mut Self, event: &MouseDownEvent, window, cx| {
                if !editor.reopens(event) {
                    editor.close_frame_menu(window, cx);
                }
            },
            window,
            cx,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use rewind_media::Frame;

    use super::{free_frame_path, png_of, with_extension};

    #[test]
    fn a_frame_is_named_after_its_video_with_the_first_free_number() {
        let video = Path::new("gallery")
            .join("Game")
            .join("Game 2026.12.16.mp4");
        let first = video.with_file_name("Game 2026.12.16-frame-1.png");
        let second = video.with_file_name("Game 2026.12.16-frame-2.png");
        assert_eq!(free_frame_path(&video, |_| false), first);
        assert_eq!(free_frame_path(&video, |path| path == first), second);
    }

    #[test]
    fn a_chosen_name_gets_the_extension_once() {
        assert_eq!(
            with_extension(PathBuf::from("shot")),
            PathBuf::from("shot.png")
        );
        assert_eq!(
            with_extension(PathBuf::from("shot.v2")),
            PathBuf::from("shot.v2.png")
        );
        assert_eq!(
            with_extension(PathBuf::from("shot.PNG")),
            PathBuf::from("shot.PNG")
        );
    }

    #[test]
    fn the_picture_is_opaque_with_the_colours_in_place() {
        let frame = Frame {
            width: 2,
            height: 1,
            pixels: vec![10, 20, 30, 0, 40, 50, 60, 0],
        };
        let png = png_of(frame).expect("the frame is encoded");
        let decoded = image::load_from_memory(&png)
            .expect("the picture is read back")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.as_raw(), &[30, 20, 10, 255, 60, 50, 40, 255]);
    }

    #[test]
    fn a_frame_cut_short_is_refused() {
        let frame = Frame {
            width: 2,
            height: 2,
            pixels: vec![0; 8],
        };
        assert!(png_of(frame).is_err());
    }
}
