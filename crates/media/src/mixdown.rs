use std::ops::Range;
use std::time::Duration;

use crate::edit::{Mix, Window};

pub const CHANNELS: usize = 2;
const FADE: Duration = Duration::from_millis(10);
const MUTE_MARGIN: Duration = Duration::from_millis(500);

fn mute_gain(at: Duration, mutes: &[Window]) -> f32 {
    let fade = FADE.as_secs_f32();
    mutes
        .iter()
        .map(|window| {
            let before = window.start.as_secs_f32() - at.as_secs_f32();
            let after = at.as_secs_f32() - window.end.as_secs_f32();
            (before.max(after) / fade).clamp(0.0, 1.0)
        })
        .fold(1.0, f32::min)
}

pub fn mixdown(
    tracks: &[Vec<f32>],
    rate: u32,
    origin: Duration,
    mix: &Mix,
    mutes: &[Window],
) -> Vec<f32> {
    let parts: Vec<(&[f32], f32)> = tracks
        .iter()
        .enumerate()
        .map(|(index, track)| (track.as_slice(), mix.track_gain(index)))
        .collect();
    blend(&parts, rate, origin, mutes)
}

pub fn separate(
    tracks: &[Vec<f32>],
    rate: u32,
    origin: Duration,
    mix: &Mix,
    mutes: &[Window],
) -> Vec<Vec<f32>> {
    let length = tracks.iter().map(Vec::len).max().unwrap_or(0);
    tracks
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let part = [(track.as_slice(), mix.track_gain(index))];
            let mut out = blend(&part, rate, origin, mutes);
            out.resize(length, 0.0);
            out
        })
        .collect()
}

fn touched(mutes: &[Window], rate: u32, origin: Duration, frames: usize) -> Vec<Range<usize>> {
    let frame_of = |at: Duration| {
        let offset = at.saturating_sub(origin).as_secs_f64() * f64::from(rate);
        (offset as usize).min(frames)
    };
    let mut ranges: Vec<Range<usize>> = mutes
        .iter()
        .map(|window| {
            let start = frame_of(window.start.saturating_sub(MUTE_MARGIN));
            start..frame_of(window.end.saturating_add(MUTE_MARGIN))
        })
        .filter(|range| !range.is_empty())
        .collect();
    ranges.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

fn blend(parts: &[(&[f32], f32)], rate: u32, origin: Duration, mutes: &[Window]) -> Vec<f32> {
    let length = parts
        .iter()
        .map(|(track, _)| track.len())
        .max()
        .unwrap_or(0);
    let mut out = vec![0.0f32; length];
    for (track, gain) in parts {
        if *gain == 0.0 {
            continue;
        }
        for (sample, value) in out.iter_mut().zip(*track) {
            *sample += value * gain;
        }
    }
    for range in touched(mutes, rate, origin, length.div_ceil(CHANNELS)) {
        let end = (range.end * CHANNELS).min(length);
        let samples = &mut out[range.start * CHANNELS..end];
        for (frame, samples) in range.zip(samples.chunks_mut(CHANNELS)) {
            let at = origin + Duration::from_secs_f64(frame as f64 / f64::from(rate));
            let gain = mute_gain(at, mutes);
            if gain < 1.0 {
                samples.iter_mut().for_each(|sample| *sample *= gain);
            }
        }
    }
    out.iter_mut()
        .for_each(|sample| *sample = sample.clamp(-1.0, 1.0));
    out
}

pub fn to_stereo(samples: Vec<f32>, channels: usize) -> Vec<f32> {
    match channels {
        0 => Vec::new(),
        1 => samples.iter().flat_map(|value| [*value, *value]).collect(),
        2 => samples,
        _ => samples
            .chunks_exact(channels)
            .flat_map(|frame| [frame[0], frame[1]])
            .collect(),
    }
}

pub fn resample(samples: Vec<f32>, from: u32, to: u32) -> Vec<f32> {
    if from == to || from == 0 {
        return samples;
    }
    let frames = samples.len() / CHANNELS;
    let out_frames = (frames as u64 * u64::from(to) / u64::from(from)) as usize;
    let ratio = f64::from(from) / f64::from(to);
    let mut out = Vec::with_capacity(out_frames * CHANNELS);
    for index in 0..out_frames {
        let position = index as f64 * ratio;
        let base = position as usize;
        let fraction = (position - base as f64) as f32;
        let next = (base + 1).min(frames.saturating_sub(1));
        for channel in 0..CHANNELS {
            let a = samples[base * CHANNELS + channel];
            let b = samples[next * CHANNELS + channel];
            out.push(a + (b - a) * fraction);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 1000;

    #[test]
    fn tracks_are_weighted_by_their_faders() {
        let game = vec![0.5; 20];
        let mic = vec![0.25; 20];
        let mix = Mix {
            game: 0.0,
            mic: 2.0,
            ..Mix::default()
        };
        let out = mixdown(&[game, mic], RATE, Duration::ZERO, &mix, &[]);
        assert!(out.iter().all(|sample| (*sample - 0.5).abs() < 1e-6));
    }

    #[test]
    fn separate_tracks_keep_their_own_fader_and_share_the_mutes() {
        let game = vec![0.5; 2 * RATE as usize];
        let mic = vec![0.25; RATE as usize];
        let mix = Mix {
            game: 0.5,
            mic: 2.0,
            ..Mix::default()
        };
        let mutes = [Window {
            start: Duration::from_millis(200),
            end: Duration::from_millis(600),
        }];
        let out = separate(&[game, mic], RATE, Duration::ZERO, &mix, &mutes);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].len(), out[1].len());
        assert_eq!(
            (out[0][100 * CHANNELS], out[1][100 * CHANNELS]),
            (0.25, 0.5)
        );
        assert_eq!((out[0][400 * CHANNELS], out[1][400 * CHANNELS]), (0.0, 0.0));
        assert_eq!(out[1][800 * CHANNELS], 0.0);
    }

    #[test]
    fn muted_windows_are_silent_with_soft_edges() {
        let game = vec![0.5; 2 * RATE as usize];
        let mutes = [Window {
            start: Duration::from_millis(200),
            end: Duration::from_millis(600),
        }];
        let out = mixdown(&[game], RATE, Duration::ZERO, &Mix::default(), &mutes);
        let at = |ms: usize| out[ms * CHANNELS];
        assert_eq!(at(400), 0.0);
        assert_eq!(at(100), 0.5);
        assert!(at(195) > 0.0 && at(195) < 0.5);
        assert_eq!(at(700), 0.5);
    }

    fn mute_every_frame(track: &[f32], origin: Duration, mutes: &[Window]) -> Vec<f32> {
        let mut out = track.to_vec();
        for (frame, samples) in out.chunks_mut(CHANNELS).enumerate() {
            let at = origin + Duration::from_secs_f64(frame as f64 / f64::from(RATE));
            let gain = mute_gain(at, mutes);
            if gain < 1.0 {
                samples.iter_mut().for_each(|sample| *sample *= gain);
            }
        }
        out
    }

    #[test]
    fn muting_only_near_the_windows_matches_muting_frame_by_frame() {
        let window = |start: u64, end: u64| Window {
            start: Duration::from_millis(start),
            end: Duration::from_millis(end),
        };
        let track: Vec<f32> = (0..20_001).map(|i| (i as f32 * 0.37).sin() * 0.9).collect();
        for origin in [0, 700, 3_600_000, 90_000_000].map(Duration::from_millis) {
            let base = origin.as_millis() as u64;
            let sets = [
                vec![],
                vec![window(base + 200, base + 600)],
                vec![window(base + 6000, base + 6100), window(base, base + 40)],
                vec![
                    window(base + 3000, base + 5000),
                    window(base + 3500, base + 4000),
                ],
                vec![window(base + 9990, base + 30_000)],
                vec![window(base + 40_000, base + 41_000)],
                vec![window(0, 5), window(base + 1000, base + 1001)],
            ];
            for mutes in sets {
                let tracks = [track.clone()];
                let out = mixdown(&tracks, RATE, origin, &Mix::default(), &mutes);
                let expected = mute_every_frame(&track, origin, &mutes);
                assert_eq!(out, expected, "{origin:?} {mutes:?}");
            }
        }
    }

    #[test]
    fn mono_and_rate_are_normalized() {
        assert_eq!(to_stereo(vec![0.1, 0.2], 1), vec![0.1, 0.1, 0.2, 0.2]);
        let doubled = resample(vec![0.0, 0.0, 1.0, 1.0], 1, 2);
        assert_eq!(doubled.len(), 8);
        assert!((doubled[2] - 0.5).abs() < 1e-6);
    }
}
