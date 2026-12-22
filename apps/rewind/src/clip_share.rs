use std::path::Path;
use std::time::Duration;

use rewind_config::QuickShare;
use rewind_media::{AUDIO_BITS_PER_SECOND, Edit, Span, audio_tracks, export, probe};

use crate::editor_files::{SharePlan, share_file, share_plan};

pub mod text {
    pub const PREPARING: &str = "Готовлю клип…";
    pub const FAILED: &str = "Не удалось подготовить клип";
    pub const HINT: &str =
        "Обрежет выбранный отрезок, сожмёт его под лимит и положит файл в буфер обмена.";

    pub const READY: &str = "Клип в буфере обмена — вставьте его в мессенджер (Ctrl+V)";

    pub fn size(megabytes: f64, over: bool) -> String {
        if over {
            format!("{megabytes:.1} МБ — чуть больше лимита, обрежьте клип ещё немного")
        } else {
            format!("{megabytes:.1} МБ")
        }
    }

    pub fn too_long(app: &str, seconds: u32) -> String {
        format!("Слишком длинный клип для {app}: обрежьте его примерно до {seconds} с")
    }
}

pub enum ShareError {
    TooLong(u32),
    Failed(String),
}

pub struct SharedClip {
    pub bytes: u64,
    pub over: bool,
}

struct Source {
    size: u64,
    length: Duration,
    height: u32,
    tracks: usize,
}

fn plan(limit: u64, source: &Source, edit: &Edit) -> SharePlan {
    let plan = |edited| {
        share_plan(
            limit,
            source.size,
            source.length,
            edit.span.length(),
            source.height,
            edited,
            AUDIO_BITS_PER_SECOND,
        )
    };
    let wanted = plan(edit.needs_render());
    if wanted != SharePlan::Copy || source.tracks < 2 {
        return wanted;
    }
    match plan(true) {
        SharePlan::Encode { bitrate, .. } => SharePlan::Encode {
            bitrate,
            height: None,
        },
        _ => SharePlan::Copy,
    }
}

pub fn share_clip(
    source: &Path,
    edit: Option<Edit>,
    target: QuickShare,
    report: &dyn Fn(f32),
) -> Result<SharedClip, ShareError> {
    let _runtime = rewind_media::Runtime::enter();
    let info = probe(source).map_err(|error| ShareError::Failed(error.to_string()))?;
    let mut edit = edit.unwrap_or_else(|| Edit::new(Span::whole(info.duration)));
    edit.merge_audio = true;
    let source_height = {
        let mut whole = edit.clone();
        whole.height = None;
        whole.output_size(info.width, info.height).1.1
    };
    let limit = target.limit_bytes();
    let file_size = std::fs::metadata(source).map_or(0, |meta| meta.len());
    let known = Source {
        size: file_size,
        length: info.duration,
        height: source_height,
        tracks: audio_tracks(source).unwrap_or(1),
    };
    match plan(limit, &known, &edit) {
        SharePlan::Copy if !edit.needs_render() && edit.span == Span::whole(info.duration) => {
            crate::platform::clipboard::copy_file(source).map_err(ShareError::Failed)?;
            return Ok(SharedClip {
                bytes: file_size,
                over: file_size > limit,
            });
        }
        SharePlan::Copy => {}
        SharePlan::Encode { bitrate, height } => {
            edit.bitrate = Some(bitrate);
            if let Some(height) = height.filter(|height| *height < source_height) {
                edit.height = Some(height);
            }
        }
        SharePlan::TooLong { max_seconds } => return Err(ShareError::TooLong(max_seconds)),
    }
    let destination = share_file(source);
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|error| ShareError::Failed(error.to_string()))?;
    }
    std::fs::remove_file(&destination).ok();
    export(source, &edit, &destination, report)
        .map_err(|error| ShareError::Failed(error.to_string()))?;
    crate::platform::clipboard::copy_file(&destination).map_err(ShareError::Failed)?;
    let bytes = std::fs::metadata(&destination).map_or(0, |meta| meta.len());
    Ok(SharedClip {
        bytes,
        over: bytes > limit,
    })
}

pub fn outcome_toast(
    target: QuickShare,
    outcome: &Result<SharedClip, ShareError>,
) -> (String, Option<String>, bool) {
    match outcome {
        Ok(clip) => (
            text::READY.to_owned(),
            Some(text::size(clip.bytes as f64 / 1_000_000.0, clip.over)),
            false,
        ),
        Err(ShareError::TooLong(seconds)) => (text::too_long(target.app(), *seconds), None, true),
        Err(ShareError::Failed(reason)) => (text::FAILED.to_owned(), Some(reason.clone()), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: u64 = 10_000_000;

    fn of(size: u64, seconds: u64, tracks: usize) -> SharePlan {
        let length = Duration::from_secs(seconds);
        let source = Source {
            size,
            length,
            height: 1080,
            tracks,
        };
        plan(LIMIT, &source, &Edit::new(Span::whole(length)))
    }

    #[test]
    fn a_small_clip_is_copied_only_with_a_single_audio_track() {
        assert_eq!(of(1_000_000, 10, 0), SharePlan::Copy);
        assert_eq!(of(1_000_000, 10, 1), SharePlan::Copy);
        assert!(matches!(of(1_000_000, 10, 2), SharePlan::Encode { .. }));
    }

    #[test]
    fn merging_tracks_of_a_clip_that_fits_never_shrinks_or_refuses_it() {
        assert!(matches!(
            of(9_000_000, 120, 3),
            SharePlan::Encode { height: None, .. }
        ));
        assert_eq!(of(9_000_000, 3_600, 3), SharePlan::Copy);
    }

    #[test]
    fn a_clip_over_the_limit_is_planned_the_same_for_any_number_of_tracks() {
        for seconds in [30, 120, 3_600] {
            assert_eq!(of(90_000_000, seconds, 1), of(90_000_000, seconds, 3));
        }
    }
}
