//! The soundboard mixer, on constant and ramp clips whose expected output
//! is known sample by sample.
//!
//! Protects: voices add with their gain; a sound ends with its clip; a cut
//! fades the previous sound out linearly over `FADE_FRAMES` while the new
//! one starts as it is; stop fades everything out; pause holds the
//! position and resume continues from it with a fade in; replay starts the
//! last sound again, also after its end; a paused sound that is stopped
//! leaves nothing to play; a sound resuming goes on when another starts;
//! overlap is capped at `MAX_VOICES`; `forget` drops a sound that left the
//! soundboard; playback reports positions in milliseconds.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{clip_of, constant_clip};
use lc_audio::mixer::{Mixer, Mode, FADE_FRAMES, MAX_VOICES};

fn render(mixer: &mut Mixer, frames: usize) -> Vec<f32> {
    let mut out = vec![f32::NAN; frames * 2];
    mixer.render(&mut out);
    out
}

fn left(out: &[f32]) -> Vec<f32> {
    out.iter().step_by(2).copied().collect()
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-5
}

#[test]
fn voices_add_with_their_gain() {
    let mut mixer = Mixer::new(Mode::Overlap);
    mixer.play("a", constant_clip(1000, 0.1), 1.0);
    mixer.play("b", constant_clip(1000, 0.2), 0.5);
    let out = render(&mut mixer, 100);
    assert!(out.iter().all(|&x| close(x, 0.2)), "{:?}", &out[..4]);
    let playing: Vec<String> = mixer.playback().into_iter().map(|v| v.item_id).collect();
    assert_eq!(playing, ["a", "b"]);
}

#[test]
fn the_gain_is_bounded_and_the_output_clamped() {
    let mut mixer = Mixer::new(Mode::Overlap);
    mixer.play("a", constant_clip(100, 0.3), 9.0);
    assert!(
        render(&mut mixer, 10).iter().all(|&x| close(x, 0.6)),
        "gain capped at 2"
    );
    mixer.play("b", constant_clip(100, 0.9), 2.0);
    assert!(
        render(&mut mixer, 10).iter().all(|&x| x == 1.0),
        "sum clamped"
    );
    let mut mixer = Mixer::new(Mode::Overlap);
    mixer.play("c", constant_clip(100, 0.3), -1.0);
    assert!(
        render(&mut mixer, 10).iter().all(|&x| x == 0.0),
        "negative gain is 0"
    );
}

#[test]
fn a_sound_ends_with_its_clip() {
    let mut mixer = Mixer::new(Mode::Cut);
    mixer.play("a", constant_clip(1000, 0.25), 1.0);
    let first = render(&mut mixer, 600);
    assert!(first.iter().all(|&x| x == 0.25));
    assert!(mixer.is_active());
    let second = render(&mut mixer, 600);
    assert!(second[..800].iter().all(|&x| x == 0.25));
    assert!(second[800..].iter().all(|&x| x == 0.0));
    assert!(!mixer.is_active());
    assert!(mixer.playback().is_empty());
}

#[test]
fn a_cut_fades_the_previous_sound_out() {
    let mut mixer = Mixer::new(Mode::Cut);
    mixer.play("a", constant_clip(10_000, 0.5), 1.0);
    render(&mut mixer, 100);
    mixer.play("b", constant_clip(10_000, 0.25), 1.0);
    let out = left(&render(&mut mixer, FADE_FRAMES + 10));
    for (i, &x) in out.iter().enumerate().take(FADE_FRAMES) {
        let fading = 0.5 * (1.0 - i as f32 / FADE_FRAMES as f32);
        assert!(close(x, 0.25 + fading), "frame {i}: {x}");
    }
    assert!(out[FADE_FRAMES..].iter().all(|&x| close(x, 0.25)));
    let playing: Vec<String> = mixer.playback().into_iter().map(|v| v.item_id).collect();
    assert_eq!(playing, ["b"], "the cut sound leaves the playback at once");
}

#[test]
fn stop_fades_everything_out() {
    let mut mixer = Mixer::new(Mode::Overlap);
    mixer.play("a", constant_clip(10_000, 0.2), 1.0);
    mixer.play("b", constant_clip(10_000, 0.2), 1.0);
    render(&mut mixer, 10);
    mixer.stop();
    assert!(mixer.playback().is_empty());
    assert!(mixer.is_active(), "still fading");
    let out = left(&render(&mut mixer, FADE_FRAMES + 10));
    assert!(close(out[0], 0.4));
    assert!(
        out.windows(2).all(|w| w[1] <= w[0] + 1e-7),
        "monotonic fade"
    );
    assert!(out[FADE_FRAMES..].iter().all(|&x| x == 0.0));
    assert!(!mixer.is_active());
}

#[test]
fn pause_holds_the_position_and_resume_continues_from_it() {
    let frames = 20_000;
    let ramp = |i: usize| i as f32 / 40_000.0;
    let mut mixer = Mixer::new(Mode::Cut);
    mixer.play("a", clip_of(frames, ramp), 1.0);
    render(&mut mixer, 1000);
    mixer.pause_toggle();
    let fade = left(&render(&mut mixer, FADE_FRAMES));
    // The fade out plays the clip on, scaled down.
    for (i, &x) in fade.iter().enumerate() {
        let gain = 1.0 - i as f32 / FADE_FRAMES as f32;
        assert!(close(x, ramp(1000 + i) * gain), "fade {i}");
    }
    assert!(!mixer.is_active());
    assert!(render(&mut mixer, 5000).iter().all(|&x| x == 0.0));
    let state = mixer.playback();
    assert_eq!(state.len(), 1);
    assert!(state[0].paused);
    assert_eq!(
        state[0].position_ms,
        (1000 + FADE_FRAMES as u64) * 1000 / 48_000
    );
    mixer.pause_toggle();
    assert!(!mixer.playback()[0].paused);
    let resumed = left(&render(&mut mixer, FADE_FRAMES + 10));
    let at = 1000 + FADE_FRAMES;
    for (i, &x) in resumed.iter().enumerate() {
        let gain = (i as f32 / FADE_FRAMES as f32).min(1.0);
        assert!(close(x, ramp(at + i) * gain), "resume {i}: {x}");
    }
}

#[test]
fn a_paused_sound_that_is_stopped_leaves_nothing_to_play() {
    let mut mixer = Mixer::new(Mode::Overlap);
    mixer.play("a", constant_clip(10_000, 0.5), 1.0);
    render(&mut mixer, 100);
    mixer.pause_toggle();
    render(&mut mixer, FADE_FRAMES);
    mixer.stop();
    // Silent already: nothing fades out, the mixing thread may rest.
    assert!(!mixer.is_active());
    assert!(mixer.playback().is_empty());
}

#[test]
fn a_sound_resuming_goes_on_when_another_starts() {
    let mut mixer = Mixer::new(Mode::Overlap);
    mixer.play("a", constant_clip(10_000, 0.5), 1.0);
    render(&mut mixer, 100);
    mixer.pause_toggle();
    render(&mut mixer, FADE_FRAMES);
    // Fading in from silence when "b" starts.
    mixer.pause_toggle();
    mixer.play("b", constant_clip(10_000, 0.25), 1.0);
    let playing: Vec<String> = mixer.playback().into_iter().map(|v| v.item_id).collect();
    assert_eq!(playing, ["a", "b"]);
    let out = left(&render(&mut mixer, FADE_FRAMES + 10));
    assert!(out[FADE_FRAMES..].iter().all(|&x| close(x, 0.75)));
}

#[test]
fn pause_toggle_with_nothing_playing_does_nothing() {
    let mut mixer = Mixer::new(Mode::Cut);
    mixer.pause_toggle();
    assert!(!mixer.is_active());
    assert!(mixer.playback().is_empty());
    mixer.play("a", constant_clip(100, 0.1), 1.0);
    render(&mut mixer, 200);
    mixer.pause_toggle();
    assert!(
        mixer.playback().is_empty(),
        "an ended sound cannot be paused"
    );
}

#[test]
fn replay_starts_the_last_sound_again() {
    let ramp = |i: usize| (i % 1000) as f32 / 2000.0 + 0.1;
    let mut mixer = Mixer::new(Mode::Overlap);
    assert!(!mixer.replay(), "nothing played yet");
    mixer.play("a", clip_of(5000, ramp), 1.0);
    mixer.play("b", constant_clip(5000, 0.0), 1.0);
    assert_eq!(mixer.last_item(), Some("b"));
    mixer.play("a", clip_of(5000, ramp), 1.0);
    render(&mut mixer, 3000);
    assert!(mixer.replay());
    let state = mixer.playback();
    let a: Vec<_> = state.iter().filter(|v| v.item_id == "a").collect();
    assert_eq!(a.len(), 1, "the replayed sound's older voices fade out");
    assert_eq!(a[0].position_ms, 0);
    assert!(
        state.iter().any(|v| v.item_id == "b"),
        "overlap keeps the others"
    );
    // After its end, replay plays it once more.
    let mut mixer = Mixer::new(Mode::Cut);
    mixer.play("c", constant_clip(100, 0.3), 0.5);
    render(&mut mixer, 500);
    assert!(!mixer.is_active());
    assert!(mixer.replay());
    let out = render(&mut mixer, 10);
    assert!(out.iter().all(|&x| close(x, 0.15)), "same gain as its play");
}

#[test]
fn overlap_keeps_at_most_max_voices() {
    let mut mixer = Mixer::new(Mode::Overlap);
    for i in 0..MAX_VOICES + 3 {
        mixer.play(&format!("s{i}"), constant_clip(10_000, 0.01), 1.0);
    }
    let state = mixer.playback();
    assert_eq!(state.len(), MAX_VOICES);
    assert_eq!(state[0].item_id, "s3", "the oldest go first");
}

#[test]
fn a_new_mode_applies_to_the_next_sounds() {
    let mut mixer = Mixer::new(Mode::Overlap);
    mixer.play("a", constant_clip(10_000, 0.1), 1.0);
    mixer.set_mode(Mode::Cut);
    assert_eq!(mixer.mode(), Mode::Cut);
    assert_eq!(mixer.playback().len(), 1);
    mixer.play("b", constant_clip(10_000, 0.1), 1.0);
    let playing: Vec<String> = mixer.playback().into_iter().map(|v| v.item_id).collect();
    assert_eq!(playing, ["b"]);
}

#[test]
fn a_forgotten_sound_stops_and_cannot_be_replayed() {
    let mut mixer = Mixer::new(Mode::Overlap);
    mixer.play("a", constant_clip(10_000, 0.1), 1.0);
    mixer.play("b", constant_clip(10_000, 0.1), 1.0);
    mixer.forget("b");
    let playing: Vec<String> = mixer.playback().into_iter().map(|v| v.item_id).collect();
    assert_eq!(playing, ["a"]);
    assert_eq!(mixer.last_item(), None);
    assert!(!mixer.replay());
    mixer.forget("zzz");
    assert_eq!(mixer.playback().len(), 1);
}

#[test]
fn playback_reports_milliseconds() {
    let mut mixer = Mixer::new(Mode::Cut);
    mixer.play("a", constant_clip(96_000, 0.1), 1.0);
    render(&mut mixer, 24_000);
    let state = mixer.playback();
    assert_eq!(state[0].position_ms, 500);
    assert_eq!(state[0].duration_ms, 2000);
    assert!(!state[0].paused);
}
