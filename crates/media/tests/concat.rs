#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rewind_media::{
    Edit, MediaError, Runtime, Span, audio_tracks, concat, export, frame_at, frames_at, probe, trim,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncMPVDefaultBPictureCount, IMFAttributes, IMFMediaType, IMFSinkWriter,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READERF_ENDOFSTREAM, MF_TRANSCODE_CONTAINERTYPE,
    MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL,
    MFMediaType_Audio, MFMediaType_Video, MFSampleExtension_DecodeTimestamp,
    MFTranscodeContainerType_MPEG4, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoFormat_RGB32,
    MFVideoInterlace_Progressive, eAVEncH264VProfile_High,
};
use windows::core::{GUID, HSTRING};

const HNS: i64 = 10_000_000;
const FPS: u32 = 30;
const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;

fn pack(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn video_type(subtype: &GUID, width: u32, height: u32) -> IMFMediaType {
    unsafe {
        let media_type = MFCreateMediaType().unwrap();
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .unwrap();
        media_type.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))
            .unwrap();
        media_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack(FPS, 1))
            .unwrap();
        media_type
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))
            .unwrap();
        media_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .unwrap();
        media_type
    }
}

fn audio_type(subtype: &GUID, bytes_per_second: u32) -> IMFMediaType {
    unsafe {
        let media_type = MFCreateMediaType().unwrap();
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .unwrap();
        media_type.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
        media_type
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .unwrap();
        media_type
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)
            .unwrap();
        media_type
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)
            .unwrap();
        media_type
            .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_second)
            .unwrap();
        if *subtype == MFAudioFormat_PCM {
            media_type
                .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CHANNELS * 2)
                .unwrap();
        }
        media_type
    }
}

fn write(writer: &IMFSinkWriter, stream: u32, bytes: &[u8], time: i64, duration: i64) {
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes.len() as u32).unwrap();
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None).unwrap();
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        buffer.Unlock().unwrap();
        buffer.SetCurrentLength(bytes.len() as u32).unwrap();
        let sample = MFCreateSample().unwrap();
        sample.AddBuffer(&buffer).unwrap();
        sample.SetSampleTime(time).unwrap();
        sample.SetSampleDuration(duration).unwrap();
        writer.WriteSample(stream, &sample).unwrap();
    }
}

fn make_clip(path: &Path, width: u32, height: u32, frames: u32, audio: &[u32]) {
    encode_clip(path, (width, height), frames, audio, 0);
}

fn encode_clip(
    path: &Path,
    (width, height): (u32, u32),
    frames: u32,
    audio: &[u32],
    b_frames: u32,
) {
    unsafe {
        let mut attributes: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attributes, 3).unwrap();
        let attributes = attributes.unwrap();
        attributes
            .SetUINT32(
                &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                u32::from(b_frames == 0),
            )
            .unwrap();
        attributes
            .SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)
            .unwrap();
        attributes
            .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
            .unwrap();
        let writer =
            MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attributes).unwrap();
        let encoded = video_type(&MFVideoFormat_H264, width, height);
        encoded.SetUINT32(&MF_MT_AVG_BITRATE, 2_000_000).unwrap();
        if b_frames > 0 {
            encoded
                .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)
                .unwrap();
        }
        let video = writer.AddStream(&encoded).unwrap();
        let input = video_type(&MFVideoFormat_RGB32, width, height);
        input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4).unwrap();
        let mut encoding: Option<IMFAttributes> = None;
        if b_frames > 0 {
            MFCreateAttributes(&mut encoding, 1).unwrap();
            encoding
                .as_ref()
                .unwrap()
                .SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, b_frames)
                .unwrap();
        }
        writer
            .SetInputMediaType(video, &input, encoding.as_ref())
            .unwrap();
        let audio: Vec<u32> = audio
            .iter()
            .map(|rate| {
                let track = writer
                    .AddStream(&audio_type(&MFAudioFormat_AAC, *rate))
                    .unwrap();
                writer
                    .SetInputMediaType(
                        track,
                        &audio_type(&MFAudioFormat_PCM, RATE * CHANNELS * 2),
                        None,
                    )
                    .unwrap();
                track
            })
            .collect();
        writer.BeginWriting().unwrap();

        let frame_hns = HNS / i64::from(FPS);
        let samples_per_frame = (RATE / FPS) as usize;
        for index in 0..frames {
            let shade = (index * 255 / frames.max(1)) as u8;
            let pixels: Vec<u8> = (0..width * height)
                .flat_map(|_| [shade, 255 - shade, 128, 255])
                .collect();
            let time = i64::from(index) * frame_hns;
            write(&writer, video, &pixels, time, frame_hns);
            let pcm: Vec<u8> = (0..samples_per_frame * CHANNELS as usize)
                .flat_map(|sample| {
                    let value = ((sample as f32 * 0.05).sin() * 8_000.0) as i16;
                    value.to_le_bytes()
                })
                .collect();
            for track in &audio {
                write(&writer, *track, &pcm, time, frame_hns);
            }
        }
        writer.Finalize().unwrap();
    }
}

#[test]
#[ignore = "needs media foundation encoder"]
fn joins_clips_without_reencoding() {
    let _runtime = Runtime::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first.mp4");
    let second = temp.path().join("second.mp4");
    let other = temp.path().join("other.mp4");
    make_clip(&first, 640, 360, 30, &[24_000]);
    make_clip(&second, 640, 360, 45, &[24_000]);
    make_clip(&other, 320, 240, 15, &[24_000]);
    let sources: Vec<PathBuf> = vec![first.clone(), second.clone()];
    let expected = probe(&first).unwrap().duration + probe(&second).unwrap().duration;

    let joined = temp.path().join("joined.mp4");
    let progress = Mutex::new(Vec::new());
    concat(&sources, &joined, &|value| {
        progress.lock().unwrap().push(value)
    })
    .unwrap();

    let info = probe(&joined).unwrap();
    assert_eq!((info.width, info.height), (640, 360));
    let gap = info.duration.abs_diff(expected);
    assert!(
        gap <= Duration::from_millis(150),
        "{info:?} vs {expected:?}"
    );
    assert_eq!(audio_tracks(&joined).unwrap(), 1);
    let frames = frames_at(
        &joined,
        &[Duration::from_millis(500), Duration::from_millis(2000)],
        Some((64, 36)),
    )
    .unwrap();
    assert_eq!(frames.len(), 2);
    let progress = progress.into_inner().unwrap();
    assert_eq!(progress.first(), Some(&0.0));
    assert_eq!(progress.last(), Some(&1.0));
    assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));

    let mismatch = concat(&[first, other], &temp.path().join("bad.mp4"), &|_| {});
    match mismatch {
        Err(MediaError::Incompatible(message)) => assert_eq!(
            message,
            "Клипы записаны с разными настройками: разрешение 640×360 и 320×240"
        ),
        other => panic!("{other:?}"),
    }
    assert!(!temp.path().join("bad.mp4").exists());
}

fn audio_rates(path: &Path) -> Vec<u32> {
    let reader =
        unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None) }.unwrap();
    (0..)
        .map_while(|index| unsafe { reader.GetNativeMediaType(index, 0) }.ok())
        .filter(|native| unsafe { native.GetGUID(&MF_MT_MAJOR_TYPE) }.unwrap() == MFMediaType_Audio)
        .map(|native| unsafe { native.GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND) }.unwrap())
        .collect()
}

#[test]
#[ignore = "needs media foundation encoder"]
fn trimming_and_joining_keep_the_audio_tracks_in_their_order() {
    let _runtime = Runtime::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.mp4");
    make_clip(&source, 640, 360, 60, &[12_000, 16_000, 24_000]);
    let rates = audio_rates(&source);
    assert_eq!(rates.len(), 3);
    assert_ne!(rates[0], rates[2]);

    let trimmed = temp.path().join("trimmed.mp4");
    let span = Span {
        start: Duration::ZERO,
        end: Duration::from_secs(1),
    };
    trim(&source, span, &trimmed).unwrap();
    assert_eq!(audio_rates(&trimmed), rates);

    let joined = temp.path().join("joined.mp4");
    concat(&[source, trimmed], &joined, &|_| {}).unwrap();
    assert_eq!(audio_rates(&joined), rates);
}

#[test]
#[ignore = "needs media foundation encoder"]
fn the_frame_under_the_playhead_is_the_one_read() {
    const FRAMES: u32 = 60;
    let _runtime = Runtime::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let clip = temp.path().join("clip.mp4");
    make_clip(&clip, 640, 360, FRAMES, &[24_000]);
    let frame_hns = HNS / i64::from(FPS);
    for index in [0u32, 1, 7, 29, 30, 31, 44, 59] {
        let middle = i64::from(index) * frame_hns + frame_hns / 2;
        let at = Duration::from_nanos(middle as u64 * 100);
        let frame = frame_at(&clip, at).unwrap();
        assert_eq!((frame.width, frame.height), (640, 360));
        assert_eq!(frame.pixels.len(), 640 * 360 * 4);
        let shade = f64::from(frame.pixels[(180 * 640 + 320) * 4]);
        let read = (shade * f64::from(FRAMES) / 255.0).round() as u32;
        let near = read.abs_diff(index) <= 1;
        assert!(
            near,
            "asked for frame {index}, shade {shade} is frame {read}"
        );
    }
    let past = frame_at(&clip, Duration::from_secs(30)).unwrap();
    assert_eq!(past.pixels.len(), 640 * 360 * 4);
    let last = f64::from(past.pixels[(180 * 640 + 320) * 4]) * 60.0 / 255.0;
    assert!(last.round() >= 58.0, "the last frame is {last}");
}

struct Shot {
    time: i64,
    reordered: bool,
    bytes: Vec<u8>,
}

fn video_samples(path: &Path, visible: Option<usize>) -> Vec<Shot> {
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None).unwrap();
        let stream = (0..)
            .find(|index| {
                let native = reader.GetNativeMediaType(*index, 0).unwrap();
                native.GetGUID(&MF_MT_MAJOR_TYPE).unwrap() == MFMediaType_Video
            })
            .unwrap();
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .unwrap();
        reader.SetStreamSelection(stream, true).unwrap();
        if visible.is_some() {
            let wanted = MFCreateMediaType().unwrap();
            wanted
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .unwrap();
            wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).unwrap();
            reader.SetCurrentMediaType(stream, None, &wanted).unwrap();
        }
        let mut shots = Vec::new();
        loop {
            let (mut flags, mut time, mut sample) = (0u32, 0i64, None);
            reader
                .ReadSample(
                    stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )
                .unwrap();
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return shots;
            }
            let Some(sample) = sample else {
                continue;
            };
            let decode = sample.GetUINT64(&MFSampleExtension_DecodeTimestamp);
            let buffer = sample.ConvertToContiguousBuffer().unwrap();
            let (mut data, mut length) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut length)).unwrap();
            let length = visible.unwrap_or(length as usize);
            shots.push(Shot {
                time,
                reordered: decode.is_ok_and(|decode| decode as i64 != time),
                bytes: std::slice::from_raw_parts(data, length).to_vec(),
            });
            buffer.Unlock().unwrap();
        }
    }
}

#[test]
#[ignore = "needs media foundation encoder"]
fn trimming_keeps_every_frame_of_a_clip_with_reordered_frames() {
    const LUMA: usize = 640 * 360;
    let _runtime = Runtime::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.mp4");
    for b_frames in [0, 2] {
        encode_clip(&source, (640, 360), 60, &[24_000], b_frames);
        let reordered = video_samples(&source, None)
            .iter()
            .any(|shot| shot.reordered);
        assert_eq!(reordered, b_frames > 0);
        let whole = video_samples(&source, Some(LUMA));
        assert_eq!(whole.len(), 60);
        for end in [1000, 1034, 1067, 1100, 1134, 5000] {
            let end = Duration::from_millis(end);
            let trimmed = temp.path().join("trimmed.mp4");
            let span = Span {
                start: Duration::ZERO,
                end,
            };
            trim(&source, span, &trimmed).unwrap();
            let limit = Span::hns(end);
            let wanted: Vec<_> = whole.iter().filter(|shot| shot.time < limit).collect();
            let kept = video_samples(&trimmed, Some(LUMA));
            let extra = if b_frames > 0 { 1 } else { 0 };
            assert!(
                (wanted.len()..=wanted.len() + extra).contains(&kept.len()),
                "{b_frames} b-frames to {end:?}: {} of {} frames",
                kept.len(),
                wanted.len()
            );
            for (index, (shot, wanted)) in kept.iter().zip(&wanted).enumerate() {
                assert!(
                    shot.bytes == wanted.bytes && shot.time.abs_diff(wanted.time) < 1000,
                    "{b_frames} b-frames to {end:?}: frame {index}"
                );
            }
        }
    }
}

fn second() -> Span {
    Span {
        start: Duration::ZERO,
        end: Duration::from_secs(1),
    }
}

fn sound_only(path: &Path) {
    unsafe {
        let writer =
            MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, None).unwrap();
        let track = writer
            .AddStream(&audio_type(&MFAudioFormat_AAC, 24_000))
            .unwrap();
        writer
            .SetInputMediaType(
                track,
                &audio_type(&MFAudioFormat_PCM, RATE * CHANNELS * 2),
                None,
            )
            .unwrap();
        writer.BeginWriting().unwrap();
        for index in 0..20 {
            write(&writer, track, &[0; 19_200], index * HNS / 10, HNS / 10);
        }
        writer.Finalize().unwrap();
    }
}

fn spoil_media(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    let start = bytes.windows(4).position(|tag| tag == b"mdat").unwrap();
    let size = u32::from_be_bytes(bytes[start - 4..start].try_into().unwrap()) as usize;
    let end = start - 4 + size;
    assert!(size > 16 && end <= bytes.len());
    bytes[start + (end - start) / 2..end].fill(0xff);
    std::fs::write(path, bytes).unwrap();
}

#[test]
#[ignore = "needs media foundation encoder"]
fn failed_exports_leave_no_partial_file() {
    let _runtime = Runtime::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.mp4");
    let sound = temp.path().join("sound.mp4");
    let broken = temp.path().join("broken.mp4");
    let target = temp.path().join("target.mp4");
    make_clip(&source, 640, 360, 60, &[24_000]);
    sound_only(&sound);
    std::fs::copy(&source, &broken).unwrap();
    spoil_media(&broken);

    let mut tiny = Edit::new(second());
    tiny.crop = Some(rewind_media::Area {
        x: 0.0,
        y: 0.0,
        width: 0.001,
        height: 0.001,
    });
    let whole = Span {
        start: Duration::ZERO,
        end: Duration::from_secs(2),
    };

    let failures: [(&str, &dyn Fn() -> rewind_media::Result<()>); 3] = [
        ("no picture to trim", &|| trim(&sound, second(), &target)),
        ("a frame too small to encode", &|| {
            export(&source, &tiny, &target, &|_| {})
        }),
        ("a source that turns to rubbish halfway", &|| {
            trim(&broken, whole, &target)
        }),
    ];
    for (name, run) in failures {
        let error = run().expect_err(name);
        assert!(!target.exists(), "{name}: {error}");
    }
}

#[test]
#[ignore = "needs media foundation encoder"]
fn exports_that_never_start_leave_existing_files_alone() {
    let _runtime = Runtime::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.mp4");
    let sound = temp.path().join("sound.mp4");
    let missing = temp.path().join("missing.mp4");
    let target = temp.path().join("target.mp4");
    make_clip(&source, 640, 360, 30, &[24_000]);
    sound_only(&sound);
    std::fs::write(&target, b"kept").unwrap();
    let mut edit = Edit::new(second());
    edit.bitrate = Some(1_000_000);
    let empty = Span {
        start: Duration::ZERO,
        end: Duration::ZERO,
    };
    assert!(trim(&missing, second(), &target).is_err());
    assert!(trim(&source, empty, &target).is_err());
    assert!(export(&missing, &edit, &target, &|_| {}).is_err());
    let blind = export(&sound, &edit, &target, &|_| {});
    assert!(matches!(blind, Err(MediaError::NoVideo)), "{blind:?}");
    assert_eq!(std::fs::read(&target).unwrap(), b"kept");

    let original = std::fs::read(&source).unwrap();
    assert!(trim(&source, second(), &source).is_err());
    assert!(export(&source, &edit, &source, &|_| {}).is_err());
    assert_eq!(std::fs::read(&source).unwrap(), original);
}
