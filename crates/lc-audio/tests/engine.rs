//! The engine's core with a real ring (an `OwnedRing` read by
//! `process_block`, as the APO does), a model of the headphones, and the
//! recorder's tap.
//!
//! Protects: a sound reaches the microphone exactly as its mono mix, at
//! the microphone gain; the voice is muted while a sound is audible only
//! when asked; the push-to-talk key goes down with the sound and up after
//! the delay; the headphones get the sound at their gain without a
//! microphone, and keep getting it without running dry while the
//! microphone, 500 ppm off, sets the pace, the drift correction settling on
//! those 500 ppm; a sound's last frames reach the headphones, a device
//! taking 20 ms at a time included; stalled headphones keep exactly the
//! last 500 ms; a microphone that stops reading shows as one underrun, then
//! the headphones set the pace; the engine rests once everything left; with
//! no output at all, sounds still move on and end; the tap gets every mixed
//! block, stamped; a shutdown leaves the microphone as the APO would
//! without the overlay. A preview reaches the headphones only (even when
//! the sounds are not monitored, at its own gain even when the headphones'
//! is muted), never the ring, the tap, the voice's mute
//! or push-to-talk, and publishes the level a real sound would. The level
//! is the one of the mono mix the microphone gets: silent for a clip whose
//! sides cancel out, the ring's own for a left-only clip, previews alike.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::Arc;

use common::{clip_of, middle, power, rms, stereo_clip_of};
use lc_audio::drift::MAX_CORRECTION;
use lc_audio::engine::{Core, MonitorSink, Settings, Tick, RENDER_FRAMES};
use lc_audio::levels::LevelCell;
use lc_audio::ptt::PttAction;
use lc_audio::tap::{mix_tap, BLOCK_FRAMES};
use lc_mic_ring::{process_block, snapshot, OwnedRing, Reader, SlotTrouble, View};

const QPC: u64 = 10_000_000;

/// Headphones draining their buffer at their own clock.
struct Device {
    rate: u32,
    channels: usize,
    /// Frames kept queued in the device.
    target: f64,
    queued: f64,
    /// Device frames per millisecond of the test clock.
    per_ms: f64,
    last_ms: u64,
    written: Vec<f32>,
    dry_ms: u64,
    /// A stalled stream: takes nothing.
    stalled: bool,
}

impl Device {
    fn new(rate: u32, channels: usize, ppm: f64) -> Device {
        Device {
            rate,
            channels,
            target: f64::from(rate) * 0.02,
            queued: 0.0,
            per_ms: f64::from(rate) / 1000.0 * (1.0 + ppm * 1e-6),
            last_ms: 0,
            written: Vec::new(),
            dry_ms: 0,
            stalled: false,
        }
    }

    /// Lets the device play until `now_ms`.
    fn advance(&mut self, now_ms: u64) {
        let elapsed = now_ms.saturating_sub(self.last_ms);
        self.last_ms = now_ms;
        let played = self.per_ms * elapsed as f64;
        if played > self.queued && !self.written.is_empty() {
            self.dry_ms += elapsed;
        }
        self.queued = (self.queued - played).max(0.0);
    }

    fn left(&self) -> Vec<f32> {
        self.written
            .iter()
            .step_by(self.channels)
            .copied()
            .collect()
    }
}

impl MonitorSink for Device {
    fn format(&self) -> (u32, usize) {
        (self.rate, self.channels)
    }

    fn writable(&mut self) -> usize {
        if self.stalled {
            return 0;
        }
        (self.target - self.queued).max(0.0) as usize
    }

    fn write(&mut self, interleaved: &[f32]) {
        self.queued += (interleaved.len() / self.channels) as f64;
        self.written.extend_from_slice(interleaved);
    }
}

fn ring() -> OwnedRing {
    let ring = OwnedRing::new();
    ring.view().reset();
    ring
}

fn tick<'a>(
    now_ms: u64,
    ring: Option<View<'a>>,
    monitor: Option<&'a mut dyn MonitorSink>,
) -> Tick<'a> {
    Tick {
        now_ms,
        now_qpc: now_ms * (QPC / 1000),
        ring,
        monitor,
        ptt_key_down: false,
    }
}

/// Runs the engine every 5 ms and the APO every 10 ms (480 frames, voice
/// at `voice`) for `ms`; returns the APO's output.
fn run_with_apo(
    core: &mut Core,
    ring: &OwnedRing,
    reader: &mut Reader,
    from: u64,
    ms: u64,
    voice: f32,
) -> Vec<f32> {
    let view = ring.view();
    let mut out = Vec::new();
    for now in (from..from + ms).step_by(5) {
        core.tick(tick(now, Some(view), None));
        if (now - from) % 10 == 5 {
            let mut buf = vec![voice; 480];
            process_block(&view, reader, now, &mut buf);
            out.extend_from_slice(&buf);
        }
    }
    out
}

fn ramp(i: usize) -> f32 {
    ((i % 991) + 1) as f32 / 2048.0
}

#[test]
fn a_sound_reaches_the_microphone_as_its_mono_mix() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(Settings::default(), QPC);
    let frames = 9_600;
    core.mixer().play("a", clip_of(frames, ramp), 1.0);
    let out = run_with_apo(&mut core, &ring, &mut reader, 1, 400, 0.0);
    let played: Vec<f32> = out.into_iter().filter(|&x| x != 0.0).collect();
    let expected: Vec<f32> = (0..frames).map(ramp).collect();
    assert_eq!(played, expected);
    assert_eq!(
        snapshot(&ring.view(), 400).readers[reader.slot()].underrun_frames,
        0
    );
}

#[test]
fn the_microphone_gain_goes_to_the_apo() {
    let ring = ring();
    let mut core = Core::new(
        Settings {
            mic_gain: 1.5,
            ..Settings::default()
        },
        QPC,
    );
    core.tick(tick(1, Some(ring.view()), None));
    assert_eq!(snapshot(&ring.view(), 1).gain, 1.5);
    core.set_settings(Settings {
        mic_gain: 7.0,
        ..Settings::default()
    });
    core.tick(tick(2, Some(ring.view()), None));
    assert_eq!(snapshot(&ring.view(), 2).gain, 4.0, "bounded to 400 %");
}

#[test]
fn the_voice_is_muted_while_a_sound_plays_only_when_asked() {
    for mute in [false, true] {
        let ring = ring();
        let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
        let mut core = Core::new(
            Settings {
                mute_voice: mute,
                ..Settings::default()
            },
            QPC,
        );
        run_with_apo(&mut core, &ring, &mut reader, 1, 50, 0.25);
        assert!(!snapshot(&ring.view(), 50).voice_muted);
        core.mixer().play("a", clip_of(4_800, |_| 0.1), 1.0);
        run_with_apo(&mut core, &ring, &mut reader, 51, 50, 0.25);
        assert_eq!(snapshot(&ring.view(), 100).voice_muted, mute);
        run_with_apo(&mut core, &ring, &mut reader, 101, 300, 0.25);
        assert!(
            !snapshot(&ring.view(), 400).voice_muted,
            "unmuted after the sound"
        );
    }
}

#[test]
fn the_push_to_talk_key_follows_the_sound() {
    let mut core = Core::new(
        Settings {
            ptt: true,
            ptt_release_ms: 100,
            ..Settings::default()
        },
        QPC,
    );
    let mut actions = Vec::new();
    core.mixer().play("a", clip_of(4_800, |_| 0.1), 1.0);
    for now in (1..600).step_by(5) {
        if let Some(action) = core.tick(tick(now, None, None)).ptt {
            actions.push((now, action));
        }
    }
    assert_eq!(actions.len(), 2, "{actions:?}");
    assert_eq!(actions[0], (1, PttAction::Press));
    assert_eq!(actions[1].1, PttAction::Release);
    // 100 ms of sound, then the 100 ms delay.
    assert!((196..=216).contains(&actions[1].0), "{actions:?}");
}

#[test]
fn the_headphones_get_the_sound_at_their_gain_without_a_microphone() {
    let tone = |i: usize| 0.5 * (std::f32::consts::TAU * 1000.0 * i as f32 / 48_000.0).sin();
    let mut levels = Vec::new();
    for gain in [1.0f32, 0.5] {
        let mut device = Device::new(44_100, 2, 0.0);
        let mut core = Core::new(
            Settings {
                monitor_gain: gain,
                ..Settings::default()
            },
            QPC,
        );
        core.mixer().play("a", clip_of(48_000, tone), 1.0);
        for now in (1..1200).step_by(5) {
            device.advance(now);
            core.tick(tick(now, None, Some(&mut device)));
        }
        let left = device.left();
        let sound: Vec<f32> = left.iter().copied().take(44_100).collect();
        assert!(sound.len() > 40_000, "{} frames", sound.len());
        assert!(
            power(middle(&sound), 44_100.0, 1000.0)
                > 100.0 * power(middle(&sound), 44_100.0, 1500.0)
        );
        assert_eq!(device.dry_ms, 0, "the headphones ran dry");
        levels.push(rms(middle(&sound)));
    }
    assert!((levels[0] - 0.354).abs() < 0.04, "{levels:?}");
    assert!((levels[1] / levels[0] - 0.5).abs() < 0.02, "{levels:?}");
}

#[test]
fn the_headphones_keep_up_while_a_drifting_microphone_sets_the_pace() {
    // Two minutes 500 ppm off either way: uncorrected, a slow microphone
    // runs the headphones' buffer dry within one, a fast one fills it.
    for ppm in [500.0, -500.0] {
        let ring = ring();
        let view = ring.view();
        let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
        let mut device = Device::new(48_000, 2, 0.0);
        let mut core = Core::new(Settings::default(), QPC);
        core.mixer().play(
            "a",
            clip_of(48_000 * 130, |i| ((i % 480) as f32 / 480.0) - 0.5),
            1.0,
        );
        let apo_period_us = 10_000.0 / (1.0 + ppm * 1e-6);
        let mut apo_calls = 0u64;
        let mut underruns_after_start = 0;
        let mut settled = (f64::INFINITY, f64::NEG_INFINITY);
        for now in (1..120_000u64).step_by(5) {
            while ((apo_calls + 1) as f64 * apo_period_us) as u64 <= now * 1000 {
                apo_calls += 1;
                let mut buf = vec![0.0f32; 480];
                process_block(&view, &mut reader, now, &mut buf);
            }
            device.advance(now);
            let report = core.tick(tick(now, Some(view), Some(&mut device)));
            if report.monitor_underrun && now > 1000 {
                underruns_after_start += 1;
            }
            if now > 100_000 {
                let correction = core.monitor_correction().unwrap();
                settled.0 = settled.0.min(correction);
                settled.1 = settled.1.max(correction);
            }
        }
        // The correction settled near the drift: more of the mix is read
        // when the microphone runs fast. What is left (±0.2 ‰) swings
        // slowly as the microphone's blocks beat against the ticks.
        let (low, high) = settled;
        assert!(
            (low - ppm * 1e-6).abs() < 3e-4 && (high - ppm * 1e-6).abs() < 3e-4,
            "{ppm} ppm: correction from {low} to {high} over the last 20 s"
        );
        assert_eq!(underruns_after_start, 0, "{ppm} ppm");
        assert_eq!(device.dry_ms, 0, "{ppm} ppm");
        assert_eq!(
            snapshot(&view, 120_000).readers[reader.slot()].underrun_frames,
            0
        );
    }
}

#[test]
fn with_no_output_sounds_still_move_on_and_end() {
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(24_000, |_| 0.1), 1.0);
    core.tick(tick(1000, None, None));
    for now in (1010..1400).step_by(10) {
        core.tick(tick(now, None, None));
    }
    let position = core.mixer_ref().playback()[0].position_ms;
    assert!(
        (380..=410).contains(&position),
        "{position} ms after 400 ms"
    );
    // A long stall is not replayed at once (at most 100 ms per tick).
    core.tick(tick(60_000, None, None));
    assert!(core.mixer_ref().is_active());
    for now in (60_010..60_500).step_by(10) {
        core.tick(tick(now, None, None));
    }
    assert!(!core.mixer_ref().is_active());
    assert!(core.mixer_ref().playback().is_empty());
}

#[test]
fn the_tap_gets_every_mixed_block_stamped() {
    let (writer, mut tap) = mix_tap(64, QPC);
    let mut core = Core::new(Settings::default(), QPC);
    core.attach_tap(writer);
    let frames = 2_400;
    core.mixer().play("a", clip_of(frames, ramp), 1.0);
    core.tick(tick(1000, None, None));
    for now in (1010..1200).step_by(10) {
        core.tick(tick(now, None, None));
    }
    let mut samples = Vec::new();
    let mut stamps = Vec::new();
    while let Some(block) = tap.read() {
        assert_eq!(block.samples.len(), BLOCK_FRAMES * 2);
        stamps.push(block.qpc);
        samples.extend_from_slice(&block.samples);
    }
    assert!(samples.len() >= frames * 2);
    let expected: Vec<f32> = (0..frames).flat_map(|i| [ramp(i), ramp(i)]).collect();
    assert_eq!(&samples[..frames * 2], &expected[..]);
    let step = BLOCK_FRAMES as u64 * QPC / 48_000;
    assert!(stamps.windows(2).all(|w| w[1] == w[0] + step), "{stamps:?}");
}

#[test]
fn a_shutdown_leaves_the_microphone_as_without_the_overlay() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(
        Settings {
            mute_voice: true,
            ptt: true,
            ..Settings::default()
        },
        QPC,
    );
    core.mixer().play("a", clip_of(48_000, |_| 0.1), 1.0);
    run_with_apo(&mut core, &ring, &mut reader, 1, 50, 0.0);
    let before = snapshot(&ring.view(), 50);
    assert!(before.voice_muted && before.readers[reader.slot()].playing);
    assert_eq!(
        core.shutdown(Some(ring.view()), 51),
        Some(PttAction::Release)
    );
    let after = snapshot(&ring.view(), 51);
    assert!(!after.voice_muted);
    assert!(!after.readers[reader.slot()].playing);
    assert_eq!(core.shutdown(Some(ring.view()), 52), None);
}

#[test]
fn the_engine_is_busy_until_the_sound_the_key_and_the_microphone_are_done() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(
        Settings {
            ptt: true,
            ptt_release_ms: 100,
            ..Settings::default()
        },
        QPC,
    );
    assert!(!core.is_busy(0), "nothing to do yet");
    core.mixer().play("a", clip_of(2_400, |_| 0.1), 1.0);
    assert!(core.is_busy(0), "a sound to play");
    let mut idle_at = None;
    for now in (1..400u64).step_by(5) {
        core.tick(tick(now, Some(ring.view()), None));
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0f32; 480];
            process_block(&ring.view(), &mut reader, now, &mut buf);
        }
        if idle_at.is_none() && !core.is_busy(now) {
            idle_at = Some(now);
        }
    }
    // 50 ms of sound, then the key's 100 ms (the microphone's linger ends
    // within it): idle once the key is released, not before.
    let idle_at = idle_at.unwrap();
    assert!((146..=166).contains(&idle_at), "idle at {idle_at} ms");
    assert!(!snapshot(&ring.view(), idle_at).readers[reader.slot()].playing);
}

#[test]
fn the_engine_stays_busy_until_the_microphone_hears_the_sound_ended() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(2_400, |_| 0.1), 1.0);
    let mut idle_at = None;
    for now in (1..400u64).step_by(5) {
        core.tick(tick(now, Some(ring.view()), None));
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0f32; 480];
            process_block(&ring.view(), &mut reader, now, &mut buf);
        }
        if !core.is_busy(now) {
            idle_at = Some(now);
            break;
        }
    }
    // Once idle the thread stops ticking: its last tick must have told the
    // APO the sound ended, or the APO counts the empty ring as underruns
    // until the heartbeat goes stale.
    let idle_at = idle_at.unwrap();
    assert!(
        !snapshot(&ring.view(), idle_at).readers[reader.slot()].playing,
        "idle at {idle_at} ms with the producer still playing"
    );
    assert!(idle_at <= 120, "idle at {idle_at} ms");
}

/// Runs the APO (one 10 ms block of `mic_rate` mono every 10 ms) and the
/// engine every 5 ms, with headphones at 44.1 kHz when `headphones`;
/// returns what the APO gave and the headphones' left channel.
fn run_mic_paced(
    core: &mut Core,
    mic_rate: u32,
    headphones: bool,
    ms: u64,
) -> (Vec<f32>, Vec<f32>) {
    let ring = ring();
    let view = ring.view();
    let mut reader = Reader::claim(&view, 1, std::process::id(), mic_rate, 1).unwrap();
    let mut device = Device::new(44_100, 2, 0.0);
    let block = mic_rate as usize / 100;
    let mut mic = Vec::new();
    for now in (1..ms).step_by(5) {
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0f32; block];
            process_block(&view, &mut reader, now, &mut buf);
            mic.extend_from_slice(&buf);
        }
        device.advance(now);
        let monitor = headphones.then_some(&mut device as &mut dyn MonitorSink);
        core.tick(tick(now, Some(view), monitor));
    }
    assert_eq!(
        snapshot(&view, ms).readers[reader.slot()].underrun_frames,
        0
    );
    (mic, device.left())
}

/// First and last index of a sample above `floor`.
fn span(samples: &[f32], floor: f32) -> (usize, usize) {
    let first = samples.iter().position(|x| x.abs() > floor).unwrap();
    let last = samples.iter().rposition(|x| x.abs() > floor).unwrap();
    (first, last)
}

/// Longest run of samples at about zero.
fn longest_hole(samples: &[f32]) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for x in samples {
        run = if x.abs() < 1e-3 { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    longest
}

fn tone(i: usize) -> f32 {
    0.5 * (std::f32::consts::TAU * 1000.0 * i as f32 / 48_000.0).sin()
}

#[test]
fn the_headphones_get_the_microphones_mix_whole_at_their_gain_after_the_lead() {
    let settings = Settings {
        monitor_gain: 0.5,
        ..Settings::default()
    };
    let mut core = Core::new(settings.clone(), QPC);
    assert_eq!(core.settings(), &settings);
    // Half a second of 1 kHz and a bit, so its end does not fall on a
    // conversion step; the microphone sets the pace.
    core.mixer().play("a", clip_of(24_300, tone), 1.0);
    let (_, left) = run_mic_paced(&mut core, 48_000, true, 1_200);
    let (first, last) = span(&left, 0.01);
    // The buffer's level is the ring's lead (30 ms) plus what the device
    // takes at once (its 20 ms). The first top-up of the ring is already
    // the 30 ms of sound, so 20 ms of silence go before it: the sound starts
    // 20 ms in, then never waits.
    let lead_frames = 0.020 * 44_100.0;
    assert!(
        (first as f64 - lead_frames).abs() < 20.0,
        "the sound starts at frame {first}, not about {lead_frames}"
    );
    let sound = &left[first..=last];
    // Every frame, the last ones included, at 44.1 kHz.
    let expected = 24_300.0 * 44_100.0 / 48_000.0;
    assert!(
        (sound.len() as f64 - expected).abs() < 20.0,
        "{} frames for {expected}",
        sound.len()
    );
    assert!(
        longest_hole(sound) < 4,
        "a hole of {} frames",
        longest_hole(sound)
    );
    assert!(
        (rms(middle(sound)) - 0.177).abs() < 0.01,
        "{}",
        rms(middle(sound))
    );
    assert!(
        power(middle(sound), 44_100.0, 1000.0) > 100.0 * power(middle(sound), 44_100.0, 1500.0)
    );
}

#[test]
fn headphones_taking_20_ms_at_a_time_get_the_end_of_the_sound_in_place() {
    // A device playing by 20 ms periods asks for four conversion steps at
    // once: the sound still comes whole and without holes, its end
    // included, however many of the four the buffer still had.
    for frames in [24_300, 24_540, 24_780, 25_020] {
        let ring = ring();
        let view = ring.view();
        let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
        let mut device = Device::new(48_000, 2, 0.0);
        let mut core = Core::new(Settings::default(), QPC);
        core.mixer().play("a", clip_of(frames, tone), 1.0);
        for now in (1..1_200u64).step_by(5) {
            if (now - 1) % 10 == 5 {
                let mut buf = vec![0.0f32; 480];
                process_block(&view, &mut reader, now, &mut buf);
            }
            if (now - 1) % 20 == 0 {
                device.advance(now);
            }
            core.tick(tick(now, Some(view), Some(&mut device)));
        }
        let left = device.left();
        let (first, last) = span(&left, 0.01);
        let sound = &left[first..=last];
        // Every frame, the last ones included; the drift correction drains
        // the first period's excess level, so the sound is up to 0.2 %
        // shorter.
        let shortest = frames - (frames as f64 * MAX_CORRECTION) as usize - 4;
        assert!(
            (shortest..=frames + 2).contains(&sound.len()),
            "{} frames for {frames}",
            sound.len()
        );
        assert!(
            longest_hole(sound) < 4,
            "{frames}: a hole of {} frames",
            longest_hole(sound)
        );
    }
}

#[test]
fn a_16_khz_microphone_gets_the_whole_sound_in_time() {
    for headphones in [false, true] {
        let mut core = Core::new(Settings::default(), QPC);
        core.mixer().play("a", clip_of(24_000, tone), 1.0);
        let (mic, _) = run_mic_paced(&mut core, 16_000, headphones, 1_200);
        let (first, last) = span(&mic, 0.01);
        let sound = &mic[first..=last];
        assert!(
            (sound.len() as i64 - 8_000).abs() < 40,
            "{} samples for half a second at 16 kHz",
            sound.len()
        );
        assert!(
            longest_hole(sound) < 3,
            "a hole of {} samples",
            longest_hole(sound)
        );
        assert!(
            (rms(middle(sound)) - 0.354).abs() < 0.01,
            "{}",
            rms(middle(sound))
        );
        assert!(
            power(middle(sound), 16_000.0, 1000.0) > 100.0 * power(middle(sound), 16_000.0, 3000.0)
        );
    }
}

#[test]
fn the_voice_comes_back_and_the_producer_stops_as_the_sound_leaves() {
    // At 22.05 or 11.025 kHz the resampler keeps part of a block between
    // ticks: the end still waits only for the sound, whatever is left over.
    for (rate, frames) in [
        (48_000, 4_800),
        (16_000, 4_830),
        (22_050, 4_800),
        (22_050, 4_950),
        (11_025, 4_830),
    ] {
        the_voice_comes_back_as_the_sound_leaves_at(rate, frames);
    }
}

fn the_voice_comes_back_as_the_sound_leaves_at(rate: u32, frames: usize) {
    let ring = ring();
    let view = ring.view();
    let mut reader = Reader::claim(&view, 1, std::process::id(), rate, 1).unwrap();
    let mut core = Core::new(
        Settings {
            mute_voice: true,
            ..Settings::default()
        },
        QPC,
    );
    core.mixer().play("a", clip_of(frames, |_| 0.1), 1.0);
    let mut last_active = None;
    let mut muted = Vec::new();
    let mut playing = Vec::new();
    for now in (1..400u64).step_by(5) {
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0f32; rate as usize / 100];
            process_block(&view, &mut reader, now, &mut buf);
        }
        core.tick(tick(now, Some(view), None));
        if core.mixer_ref().is_active() {
            last_active = Some(now);
        }
        let state = snapshot(&view, now);
        muted.push((now, state.voice_muted));
        playing.push((now, state.readers[reader.slot()].playing));
    }
    // The ring is fed MIC_LINGER_MS (40 ms) past the last tick that mixed.
    let end = last_active.unwrap() + 40;
    let at = |log: &[(u64, bool)], t: u64| log.iter().find(|(now, _)| *now == t).unwrap().1;
    assert!(
        at(&muted, end - 5),
        "{rate} Hz, {frames}: muted until the sound left"
    );
    assert!(
        !at(&muted, end),
        "{rate} Hz, {frames}: the voice is back at {end} ms"
    );
    assert!(at(&playing, end - 5), "{rate} Hz, {frames}");
    assert!(
        !at(&playing, end),
        "{rate} Hz, {frames}: the producer still plays at {end} ms"
    );
    assert!(
        playing
            .iter()
            .filter(|(now, _)| *now >= end)
            .all(|(_, on)| !on),
        "{rate} Hz, {frames}: the producer played again over silence"
    );
}

#[test]
fn the_headphones_alone_get_the_whole_sound_without_holes() {
    // Sounds ending on a mixed block (their last block is all sound, cut
    // short of a conversion step) and inside one.
    for frames in [24_000, 23_760, 24_300] {
        let mut device = Device::new(44_100, 2, 0.0);
        let mut core = Core::new(Settings::default(), QPC);
        core.mixer().play("a", clip_of(frames, tone), 1.0);
        for now in (1..1200).step_by(5) {
            device.advance(now);
            core.tick(tick(now, None, Some(&mut device)));
        }
        let left = device.left();
        let (first, last) = span(&left, 0.01);
        assert!(first < 20, "the sound starts at frame {first}");
        let sound = &left[first..=last];
        let expected = frames as f64 * 44_100.0 / 48_000.0;
        assert!(
            (sound.len() as f64 - expected).abs() < 20.0,
            "{} frames for {expected}",
            sound.len()
        );
        assert!(
            longest_hole(sound) < 4,
            "a hole of {} frames",
            longest_hole(sound)
        );
        assert!(
            (rms(middle(sound)) - 0.354).abs() < 0.01,
            "{}",
            rms(middle(sound))
        );
        assert_eq!(device.dry_ms, 0);
        assert!(!core.is_busy(1200), "{frames}: busy after the sound");
    }
}

#[test]
fn a_microphone_that_stops_reading_starves_the_headphones_until_it_times_out() {
    let ring = ring();
    let view = ring.view();
    let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    let mut device = Device::new(44_100, 2, 0.0);
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(48_000 * 4, tone), 1.0);
    let mut underruns = Vec::new();
    for now in (1..3_000u64).step_by(5) {
        // The APO reads for half a second, then no more: its stream stopped.
        if now < 500 && (now - 1) % 10 == 5 {
            let mut buf = vec![0.0f32; 480];
            process_block(&view, &mut reader, now, &mut buf);
        }
        device.advance(now);
        let report = core.tick(tick(now, Some(view), Some(&mut device)));
        if report.monitor_underrun {
            underruns.push(now);
        }
        if now == 2_001 {
            device.written.clear();
        }
    }
    // The microphone's mix stops coming, the buffer's lead (30 ms) runs
    // out: an underrun, once.
    assert_eq!(underruns.len(), 1, "{underruns:?}");
    assert!((500..600).contains(&underruns[0]), "{underruns:?}");
    // Once the reader timed out (1 s), the headphones set the pace again.
    let left = device.left();
    assert!(left.len() > 40_000, "{} frames", left.len());
    assert!(longest_hole(&left) < 4, "a hole of {}", longest_hole(&left));
}

#[test]
fn the_engine_rests_once_the_headphones_played_the_microphones_sound() {
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(2_400, tone), 1.0);
    let ring = ring();
    let view = ring.view();
    let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    let mut device = Device::new(44_100, 2, 0.0);
    let mut idle_at = None;
    for now in (1..400u64).step_by(5) {
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0f32; 480];
            process_block(&view, &mut reader, now, &mut buf);
        }
        device.advance(now);
        core.tick(tick(now, Some(view), Some(&mut device)));
        if !core.is_busy(now) {
            idle_at = Some(now);
            break;
        }
    }
    // 50 ms of sound, the microphone's 40 ms linger, the headphones' lead:
    // then nothing is left to do.
    let idle_at = idle_at.expect("still busy after 400 ms");
    assert!(idle_at <= 200, "idle at {idle_at} ms");
    let left = device.left();
    let (first, last) = span(&left, 0.01);
    let expected = 2_400.0 * 44_100.0 / 48_000.0;
    assert!(
        ((last - first + 1) as f64 - expected).abs() < 20.0,
        "{} frames for {expected}",
        last - first + 1
    );
}

#[test]
fn stalled_headphones_hold_at_most_half_a_second_of_sound() {
    let ring = ring();
    let view = ring.view();
    let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    let mut device = Device::new(48_000, 2, 0.0);
    let mut core = Core::new(Settings::default(), QPC);
    // Each frame says where it is in the sound (0 to 1 over 3 s).
    let frames = 48_000 * 3;
    core.mixer()
        .play("a", clip_of(frames, |i| i as f32 / frames as f32), 1.0);
    let mut resumed_at = None;
    for now in (1..2_600u64).step_by(5) {
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0f32; 480];
            process_block(&view, &mut reader, now, &mut buf);
        }
        // The stream stalls from 100 ms to 2.1 s, the microphone goes on.
        device.stalled = (100..2_100).contains(&now);
        if now >= 2_100 && resumed_at.is_none() {
            resumed_at = Some(device.written.len() / 2);
        }
        device.advance(now);
        core.tick(tick(now, Some(view), Some(&mut device)));
    }
    let left = device.left();
    // 50 ms after the stream resumed (past what the resampler itself held).
    let after = left[resumed_at.unwrap() + 2_400];
    let position_ms = f64::from(after) * 3_000.0;
    // The mix reached about 2.1 s and the ring's 30 ms lead; the buffer
    // kept its last 500 ms, no more and no less; the sample read is 50 ms
    // past them.
    assert!(
        (position_ms - (2_100.0 + 30.0 - 500.0 + 50.0)).abs() < 30.0,
        "the headphones resume {position_ms} ms into the sound"
    );
}

/// Runs the APO (one 480-frame block every 10 ms, its clock `ppm` off) and
/// the engine every 5 ms from `from` to `to`; returns every tap block with
/// the tick time it was read at.
fn run_tapped(
    core: &mut Core,
    ring: &OwnedRing,
    reader: &mut Reader,
    tap: &mut lc_audio::tap::MixTap,
    (from, to): (u64, u64),
    ppm: f64,
) -> Vec<(u64, lc_audio::tap::TapBlock)> {
    let view = ring.view();
    let period_us = 10_000.0 / (1.0 + ppm * 1e-6);
    let mut calls = (from as f64 * 1000.0 / period_us) as u64;
    let mut blocks = Vec::new();
    for now in (from..to).step_by(5) {
        while ((calls + 1) as f64 * period_us) as u64 <= now * 1000 {
            calls += 1;
            let mut buf = vec![0.0f32; 480];
            process_block(&view, reader, now, &mut buf);
        }
        core.tick(tick(now, Some(view), None));
        while let Some(block) = tap.read() {
            blocks.push((now, block));
        }
    }
    blocks
}

fn qpc(ms: u64) -> u64 {
    ms * (QPC / 1000)
}

#[test]
fn the_tap_stamps_follow_the_clock_and_start_afresh_after_a_pause() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let (writer, mut tap) = mix_tap(512, QPC);
    let mut core = Core::new(Settings::default(), QPC);
    core.attach_tap(writer);
    core.mixer().play("a", clip_of(24_300, |_| 0.25), 1.0);
    let mut blocks = run_tapped(&mut core, &ring, &mut reader, &mut tap, (1_000, 1_900), 0.0);
    core.mixer().play("b", clip_of(4_800, |_| -0.25), 1.0);
    blocks.extend(run_tapped(
        &mut core,
        &ring,
        &mut reader,
        &mut tap,
        (1_900, 2_400),
        0.0,
    ));
    let step = BLOCK_FRAMES as u64 * QPC / 48_000;
    let split = blocks
        .iter()
        .position(|(_, block)| block.samples.iter().any(|&x| x < 0.0))
        .unwrap();
    let (first, second) = blocks.split_at(split);
    for sound in [first, second] {
        assert!(
            sound.windows(2).all(|w| w[1].1.qpc == w[0].1.qpc + step),
            "stamps of one sound run on block by block"
        );
        // Stamped when mixed: before the tick that read it, at most the
        // ring's lead and a block earlier.
        for (now, block) in sound {
            assert!(block.qpc <= qpc(*now), "{} after {now} ms", block.qpc);
            assert!(
                block.qpc + qpc(60) >= qpc(*now),
                "{} long before {now} ms",
                block.qpc
            );
        }
    }
    // The first sound's last block ends in silence; no block holds both.
    let last = &first.last().unwrap().1.samples;
    assert!(last.iter().all(|&x| x >= 0.0));
    assert_eq!(*last.last().unwrap(), 0.0);
    assert!(second[0].1.samples.iter().all(|&x| x <= 0.0));
    assert!(second[0].1.qpc >= qpc(1_900) - qpc(60));
}

#[test]
fn the_tap_stamps_stay_on_the_clock_under_a_drifting_microphone() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let (writer, mut tap) = mix_tap(4_096, QPC);
    let mut core = Core::new(Settings::default(), QPC);
    core.attach_tap(writer);
    core.mixer().play("a", clip_of(48_000 * 130, |_| 0.1), 1.0);
    // 500 ppm fast: the frames run 60 ms ahead of the clock in two minutes.
    let blocks = run_tapped(
        &mut core,
        &ring,
        &mut reader,
        &mut tap,
        (1_000, 121_000),
        500.0,
    );
    assert!(blocks.len() > 11_000);
    let ahead = blocks
        .iter()
        .map(|(now, block)| block.qpc as i64 - qpc(*now) as i64)
        .max()
        .unwrap();
    // Anchored again whenever they drift TAP_REANCHOR_MS (20 ms) off.
    assert!(
        ahead <= qpc(25) as i64,
        "a block stamped {} ms ahead",
        ahead / 10_000
    );
}

/// Ticks every 5 ms from `from` for `ms`, with the APO reading; gives the
/// levels the engine published after each tick.
fn levels_while_running(
    core: &mut Core,
    ring: &OwnedRing,
    reader: &mut Reader,
    from: u64,
    ms: u64,
) -> Vec<Option<f32>> {
    let view = ring.view();
    let cell = core.sound_level();
    let mut levels = Vec::new();
    for now in (from..from + ms).step_by(5) {
        core.tick(tick(now, Some(view), None));
        levels.push(cell.load());
        if (now - from) % 10 == 5 {
            let mut buf = vec![0.0; 480];
            process_block(&view, reader, now, &mut buf);
        }
    }
    levels
}

#[test]
fn the_level_of_a_sound_counts_the_microphone_gain_and_ends_with_it() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(
        Settings {
            mic_gain: 2.0,
            ..Settings::default()
        },
        QPC,
    );
    // 0.5 at gain 2.0 is a full-scale 1.0: 0 dBFS.
    core.mixer().play("a", clip_of(9_600, |_| 0.5), 1.0);
    let levels = levels_while_running(&mut core, &ring, &mut reader, 1, 1_500);
    let heard: Vec<f32> = levels.iter().flatten().copied().collect();
    assert!(!heard.is_empty(), "a level is published while it plays");
    for level in &heard {
        assert!(level.abs() < 0.5, "level {level} dBFS, expected about 0");
    }
    assert_eq!(
        levels.last().copied().flatten(),
        None,
        "no level once the sound and its linger are over"
    );
    assert!(!core.is_audible(), "nothing audible any more");
}

#[test]
fn the_level_is_none_with_a_muted_microphone_gain() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(
        Settings {
            mic_gain: 0.0,
            ..Settings::default()
        },
        QPC,
    );
    core.mixer().play("a", clip_of(9_600, |_| 0.5), 1.0);
    let levels = levels_while_running(&mut core, &ring, &mut reader, 1, 200);
    assert!(levels.iter().all(Option::is_none), "{levels:?}");
}

#[test]
fn the_level_is_none_before_any_sound_and_audibility_follows_the_sound() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(Settings::default(), QPC);
    let levels = levels_while_running(&mut core, &ring, &mut reader, 1, 100);
    assert!(levels.iter().all(Option::is_none));
    assert!(!core.is_audible());
    core.mixer().play("a", clip_of(48_000, |_| 0.25), 1.0);
    core.tick(tick(105, Some(ring.view()), None));
    assert!(core.is_audible(), "a sound is playing");
    let level = core.sound_level().load();
    assert!(
        level.is_some_and(|db| (db + 12.04).abs() < 0.5),
        "{level:?}"
    );
}

#[test]
fn the_microphone_gain_reaches_plus_12_db_in_the_ring_and_the_level() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let gain = 10f32.powf(12.0 / 20.0);
    let mut core = Core::new(
        Settings {
            mic_gain: gain,
            ..Settings::default()
        },
        QPC,
    );
    // 0.25 is -12 dBFS; +12 dB brings it back to 0.
    core.mixer().play("a", clip_of(9_600, |_| 0.25), 1.0);
    let levels = levels_while_running(&mut core, &ring, &mut reader, 1, 100);
    let heard: Vec<f32> = levels.iter().flatten().copied().collect();
    assert!(!heard.is_empty());
    for level in &heard {
        assert!(level.abs() < 0.1, "level {level} dBFS, expected about 0");
    }
    let sent = snapshot(&ring.view(), 100).gain;
    assert!((sent - gain).abs() < 1e-3, "ring gain {sent}");
}

#[test]
fn the_microphone_gain_is_bounded_to_the_apos_maximum() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(
        Settings {
            mic_gain: 10.0,
            ..Settings::default()
        },
        QPC,
    );
    // The engine hands the ring +12 dB at most itself, before the ring's
    // own bound.
    assert_eq!(core.mic_gain(), 4.0);
    core.mixer().play("a", clip_of(9_600, |_| 0.1), 1.0);
    let levels = levels_while_running(&mut core, &ring, &mut reader, 1, 100);
    assert_eq!(snapshot(&ring.view(), 100).gain, 4.0);
    // 0.1 * 4.0 = 0.4: -7.96 dBFS, not 0.1 * 10.
    let last = levels.iter().flatten().last().copied().unwrap();
    assert!((last + 7.96).abs() < 0.1, "{last}");
    // Below 0 or not a number: silence.
    for gain in [-1.0, f32::NAN, f32::NEG_INFINITY] {
        core.set_settings(Settings {
            mic_gain: gain,
            ..Settings::default()
        });
        assert_eq!(core.mic_gain(), 0.0, "{gain}");
    }
    // Inside the bounds, the gain as it is.
    core.set_settings(Settings {
        mic_gain: 3.9,
        ..Settings::default()
    });
    assert_eq!(core.mic_gain(), 3.9);
}

#[test]
fn the_monitor_gain_stays_bounded_to_plus_6_db() {
    let mut levels = Vec::new();
    for gain in [2.0f32, 4.0] {
        let mut device = Device::new(48_000, 2, 0.0);
        let mut core = Core::new(
            Settings {
                monitor_gain: gain,
                ..Settings::default()
            },
            QPC,
        );
        core.mixer().play("a", clip_of(48_000, |_| 0.1), 1.0);
        for now in (1..600).step_by(5) {
            device.advance(now);
            core.tick(tick(now, None, Some(&mut device)));
        }
        let left = device.left();
        levels.push(rms(middle(&left[..24_000.min(left.len())])));
    }
    assert!((levels[0] - 0.2).abs() < 0.01, "{levels:?}");
    assert!((levels[1] - levels[0]).abs() < 1e-4, "{levels:?}");
}

#[test]
fn a_tick_that_mixes_nothing_keeps_the_level_while_a_sound_is_audible() {
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(48_000, |_| 0.5), 1.0);
    let view = ring.view();
    let cell = core.sound_level();
    let mut kept = 0;
    for now in (1..400).step_by(5) {
        core.tick(tick(now, Some(view), None));
        let before = cell.load();
        // The same instant again: the ring is full, nothing is rendered.
        core.tick(tick(now, Some(view), None));
        if before.is_some() && cell.load() == before {
            kept += 1;
        }
        assert!(core.is_audible());
        assert!(cell.load().is_some(), "level lost at {now} ms");
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0; 480];
            process_block(&view, &mut reader, now, &mut buf);
        }
    }
    assert!(kept > 10, "only {kept} unchanged levels");
}

/// Plays `clip` with the APO reading for 600 ms: the levels published
/// after each tick and what the microphone got.
fn level_and_microphone(
    clip: std::sync::Arc<lc_audio::decode::Clip>,
) -> (Vec<Option<f32>>, Vec<f32>) {
    let ring = ring();
    let view = ring.view();
    let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip, 1.0);
    let cell = core.sound_level();
    let (mut levels, mut mic) = (Vec::new(), Vec::new());
    for now in (1..600).step_by(5) {
        core.tick(tick(now, Some(view), None));
        levels.push(cell.load());
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0; 480];
            process_block(&view, &mut reader, now, &mut buf);
            mic.extend_from_slice(&buf);
        }
    }
    (levels, mic)
}

#[test]
fn a_clip_whose_sides_cancel_out_shows_no_level_as_the_microphone_gets_none() {
    let clip = stereo_clip_of(9_600, tone, |i| -tone(i));
    let (levels, mic) = level_and_microphone(clip);
    assert!(
        mic.iter().all(|&x| x.abs() < 1e-6),
        "the microphone got something"
    );
    assert!(
        levels.iter().all(Option::is_none),
        "a level for a silent microphone: {levels:?}"
    );
}

#[test]
fn a_left_only_clip_shows_the_level_the_microphone_gets() {
    let clip = stereo_clip_of(19_200, tone, |_| 0.0);
    let (levels, mic) = level_and_microphone(clip.clone());
    let (first, last) = span(&mic, 0.01);
    let ring_dbfs = 20.0 * rms(middle(&mic[first..=last])).log10() as f32;
    // Half the left side: a 1 kHz tone at 0.25, −15.05 dBFS (not −12.04,
    // the stereo pair's).
    assert!(
        (ring_dbfs + 15.05).abs() < 0.1,
        "the ring at {ring_dbfs} dBFS"
    );
    let shown = median_level(&levels);
    assert!(
        (shown - ring_dbfs).abs() < 0.1,
        "the bar at {shown} dBFS, the ring at {ring_dbfs}"
    );
    // A preview of the same clip shows the same level.
    let mut core = Core::new(Settings::default(), QPC);
    core.preview().play("p", clip, 1.0);
    let run = run_preview(&mut core, true, 0.0, 600, |_, _| {});
    let previewed = median_level(&run.levels);
    assert!(
        (previewed - ring_dbfs).abs() < 0.1,
        "the preview at {previewed} dBFS, the ring at {ring_dbfs}"
    );
}

#[test]
fn a_preview_moves_on_with_the_microphone_when_the_headphones_cannot_be_served() {
    let ring = ring();
    let view = ring.view();
    let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    // A device with no channel: no resampler can serve it.
    let mut device = Device::new(48_000, 0, 0.0);
    let mut core = Core::new(Settings::default(), QPC);
    // A real sound of 1 s sets the microphone's pace; a preview of 200 ms
    // plays meanwhile.
    core.mixer().play("a", clip_of(48_000, tone), 1.0);
    core.preview().play("p", clip_of(9_600, tone), 1.0);
    let cell = core.sound_level();
    let mut levels = Vec::new();
    for now in (1..500).step_by(5) {
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0; 480];
            process_block(&view, &mut reader, now, &mut buf);
        }
        core.tick(tick(now, Some(view), Some(&mut device)));
        levels.push(cell.load());
    }
    assert!(core.mixer_ref().is_active(), "the real sound ended early");
    assert!(
        !core.preview_ref().is_active(),
        "the preview waited for the real sound"
    );
    // While both played, the level counted the preview: the two tones add
    // up in phase, 6 dB over the real sound alone (−9.03 dBFS).
    let both = median_level(&levels[..30]);
    assert!((both + 3.01).abs() < 0.3, "both at {both} dBFS");
}

/// What a run with the APO reading, headphones and the tap gave.
struct PreviewRun {
    /// What the APO gave (the voice and what the ring added).
    mic: Vec<f32>,
    /// The headphones' left channel.
    left: Vec<f32>,
    /// Every sample the tap got.
    tapped: Vec<f32>,
    /// The levels published after each tick.
    levels: Vec<Option<f32>>,
    /// The voice was muted or the producer played at some tick.
    muted: bool,
    producing: bool,
    /// Push-to-talk actions asked for.
    ptt: Vec<PttAction>,
    /// Ticks after which the engine was audible, and busy.
    audible: usize,
    busy_at_end: bool,
}

/// Runs the engine every 5 ms for `ms`, the APO reading 10 ms of `voice`
/// every 10 ms and 48 kHz headphones when `headphones`; `at_ms` plays
/// sounds mid-run.
fn run_preview(
    core: &mut Core,
    headphones: bool,
    voice: f32,
    ms: u64,
    at_ms: impl FnMut(u64, &mut Core),
) -> PreviewRun {
    run_preview_every(core, headphones, voice, ms, 5, at_ms)
}

/// [`run_preview`] with headphones that play by `period_ms` periods.
fn run_preview_every(
    core: &mut Core,
    headphones: bool,
    voice: f32,
    ms: u64,
    period_ms: u64,
    mut at_ms: impl FnMut(u64, &mut Core),
) -> PreviewRun {
    let ring = ring();
    let view = ring.view();
    let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    let mut device = Device::new(48_000, 2, 0.0);
    let (writer, mut tap) = mix_tap(4_096, QPC);
    core.attach_tap(writer);
    let cell = core.sound_level();
    let mut run = PreviewRun {
        mic: Vec::new(),
        left: Vec::new(),
        tapped: Vec::new(),
        levels: Vec::new(),
        muted: false,
        producing: false,
        ptt: Vec::new(),
        audible: 0,
        busy_at_end: true,
    };
    for now in (1..ms).step_by(5) {
        at_ms(now, core);
        if (now - 1) % 10 == 5 {
            let mut buf = vec![voice; 480];
            process_block(&view, &mut reader, now, &mut buf);
            run.mic.extend_from_slice(&buf);
        }
        if (now - 1) % period_ms == 0 {
            device.advance(now);
        }
        let monitor = headphones.then_some(&mut device as &mut dyn MonitorSink);
        let report = core.tick(tick(now, Some(view), monitor));
        run.ptt.extend(report.ptt);
        run.levels.push(cell.load());
        let state = snapshot(&view, now);
        run.muted |= state.voice_muted;
        run.producing |= state.readers.iter().any(|reader| reader.playing);
        if core.is_audible() {
            run.audible += 1;
        }
        while let Some(block) = tap.read() {
            run.tapped.extend_from_slice(&block.samples);
        }
        run.busy_at_end = core.is_busy(now);
    }
    run.left = device.left();
    run
}

fn previewing(settings: Settings) -> Core {
    let mut core = Core::new(settings, QPC);
    core.preview().play("p", clip_of(9_600, tone), 1.0);
    core
}

#[test]
fn a_preview_reaches_the_headphones_and_never_the_microphone_nor_the_tap() {
    let mut core = previewing(Settings {
        preview_gain: 0.5,
        mute_voice: true,
        ptt: true,
        ..Settings::default()
    });
    let run = run_preview(&mut core, true, 0.25, 600, |_, _| {});
    // The microphone gives the voice untouched: nothing in the ring, the
    // voice never muted, the producer never playing, no key pressed.
    assert!(
        run.mic.iter().all(|&x| x == 0.25),
        "the preview reached the microphone"
    );
    assert!(!run.muted, "the voice was muted");
    assert!(!run.producing, "the producer played");
    assert!(run.ptt.is_empty(), "push-to-talk: {:?}", run.ptt);
    assert!(
        run.tapped.iter().all(|&x| x == 0.0),
        "the preview reached the tap"
    );
    // The headphones get all of it at their gain.
    let (first, last) = span(&run.left, 0.01);
    let sound = &run.left[first..=last];
    assert!(
        (sound.len() as i64 - 9_600).abs() < 20,
        "{} frames in the headphones",
        sound.len()
    );
    assert!(
        (rms(middle(sound)) - 0.177).abs() < 0.01,
        "{}",
        rms(middle(sound))
    );
    // Audible (its leak in the microphone is not the voice) while it plays,
    // then the engine rests.
    assert!(run.audible >= 35, "audible for {} ticks", run.audible);
    assert!(!core.is_audible());
    assert!(!run.busy_at_end, "busy after the preview");
}

#[test]
fn a_preview_is_heard_when_the_sounds_are_not_monitored() {
    let settings = Settings {
        monitor: false,
        ..Settings::default()
    };
    // A real sound: not in the headphones.
    let mut core = Core::new(settings.clone(), QPC);
    core.mixer().play("a", clip_of(9_600, tone), 1.0);
    let run = run_preview(&mut core, true, 0.0, 600, |_, _| {});
    assert!(
        run.left.iter().all(|&x| x == 0.0),
        "an unmonitored sound reached the headphones"
    );
    assert!(run.mic.iter().any(|&x| x.abs() > 0.1), "nor the microphone");
    // A preview: in them.
    let mut core = previewing(settings);
    let run = run_preview(&mut core, true, 0.0, 600, |_, _| {});
    let (first, last) = span(&run.left, 0.01);
    assert!(
        (last - first + 1) as i64 > 9_500,
        "{} frames of the preview",
        last - first + 1
    );
}

#[test]
fn a_preview_plays_at_its_own_gain_and_the_sounds_at_the_headphones() {
    // Muted headphones: the sounds are silent there, a preview is heard at
    // the preview gain.
    let settings = Settings {
        monitor_gain: 0.0,
        preview_gain: 1.0,
        ..Settings::default()
    };
    let mut core = previewing(settings.clone());
    let run = run_preview(&mut core, true, 0.0, 600, |_, _| {});
    let (first, last) = span(&run.left, 0.01);
    let heard = rms(middle(&run.left[first..=last]));
    // A 1 kHz tone at 0.5: an RMS of 0.354.
    assert!((heard - 0.354).abs() < 0.01, "the preview at {heard}");
    let mut core = Core::new(settings, QPC);
    core.mixer().play("a", clip_of(9_600, tone), 1.0);
    let run = run_preview(&mut core, true, 0.0, 600, |_, _| {});
    assert!(
        run.left.iter().all(|&x| x == 0.0),
        "a sound reached muted headphones"
    );
    // The preview gain is bounded like the headphones' (+6 dB).
    let mut core = previewing(Settings {
        preview_gain: 8.0,
        ..Settings::default()
    });
    let run = run_preview(&mut core, true, 0.0, 600, |_, _| {});
    let (first, last) = span(&run.left, 0.01);
    let loud = rms(middle(&run.left[first..=last]));
    assert!((loud - 0.707).abs() < 0.02, "the preview at {loud}");
}

/// The median of the levels published while something was heard (the
/// sound's last tick, half silence, left aside).
fn median_level(levels: &[Option<f32>]) -> f32 {
    let mut heard: Vec<f32> = levels.iter().flatten().copied().collect();
    assert!(heard.len() > 10, "{} levels", heard.len());
    heard.sort_by(f32::total_cmp);
    heard[heard.len() / 2]
}

#[test]
fn a_preview_publishes_the_level_a_real_sound_would_in_the_microphone() {
    let settings = Settings {
        mic_gain: 0.5,
        monitor_gain: 2.0,
        ..Settings::default()
    };
    let mut real = Core::new(settings.clone(), QPC);
    real.mixer().play("a", clip_of(9_600, tone), 1.0);
    let real = run_preview(&mut real, true, 0.0, 600, |_, _| {});
    for headphones in [true, false] {
        let mut core = previewing(settings.clone());
        let preview = run_preview(&mut core, headphones, 0.0, 600, |_, _| {});
        let (want, got) = (median_level(&real.levels), median_level(&preview.levels));
        // A 1 kHz tone at 0.5 is -9.03 dBFS, at gain 0.5 -15.05.
        assert!((want + 15.05).abs() < 0.3, "real sound at {want} dBFS");
        assert!(
            (got - want).abs() < 0.1,
            "headphones {headphones}: preview at {got} dBFS, a real sound at {want}"
        );
    }
    // A muted microphone: no level, even for a preview.
    let mut core = previewing(Settings {
        mic_gain: 0.0,
        ..Settings::default()
    });
    let run = run_preview(&mut core, true, 0.0, 300, |_, _| {});
    assert!(run.levels.iter().all(Option::is_none), "{:?}", run.levels);
}

#[test]
fn a_real_sound_during_a_preview_still_reaches_the_microphone_and_the_tap_alone() {
    let mut core = Core::new(Settings::default(), QPC);
    core.preview().play("p", clip_of(48_000, tone), 1.0);
    let frames = 9_600;
    let run = run_preview(&mut core, true, 0.0, 800, |now, core| {
        if now == 101 {
            core.mixer().play("a", clip_of(frames, ramp), 1.0);
        }
    });
    let expected: Vec<f32> = (0..frames).map(ramp).collect();
    let played: Vec<f32> = run.mic.into_iter().filter(|&x| x != 0.0).collect();
    assert_eq!(played, expected, "the microphone got more than the sound");
    let tapped: Vec<f32> = run.tapped.into_iter().filter(|&x| x != 0.0).collect();
    let stereo: Vec<f32> = expected.iter().flat_map(|&x| [x, x]).collect();
    assert_eq!(tapped, stereo, "the tap got more than the sound");
    assert!(run.producing);
    // The headphones get both: peaks over what either reaches alone (0.5
    // for the preview, 0.48 for the sound).
    let peak = run.left.iter().fold(0.0f32, |peak, x| peak.max(x.abs()));
    assert!(peak > 0.6, "peak {peak}");
}

/// Last index of a sample of `samples` above `floor`, if any.
fn last_above(samples: &[f32], floor: f32) -> Option<usize> {
    samples.iter().rposition(|x| x.abs() > floor)
}

#[test]
fn a_preview_outliving_a_real_sound_ends_and_the_engine_rests() {
    let mut core = Core::new(Settings::default(), QPC);
    core.preview().play("p", clip_of(48_000, tone), 1.0);
    let frames = 9_600;
    let run = run_preview(&mut core, true, 0.0, 1_600, |now, core| {
        if now == 101 {
            core.mixer().play("a", clip_of(frames, ramp), 1.0);
        }
    });
    // The microphone got the sound, and nothing after it.
    let end = last_above(&run.mic, 0.0).expect("the sound reached the microphone");
    let played: Vec<f32> = run.mic[..=end]
        .iter()
        .copied()
        .filter(|&x| x != 0.0)
        .collect();
    let expected: Vec<f32> = (0..frames).map(ramp).collect();
    assert_eq!(played, expected);
    assert!(run.mic[end + 1..].iter().all(|&x| x == 0.0));
    // The preview played to its end in the headphones: about its second.
    let (first, last) = span(&run.left, 0.01);
    let heard = last - first + 1;
    assert!(
        (heard as i64 - 48_000).abs() < 4_800,
        "{heard} frames of a 48 000-frame preview"
    );
    // Then the engine rests.
    assert!(!run.busy_at_end, "busy after the preview");
    assert!(!core.is_audible());
}

#[test]
fn a_real_sound_starting_and_ending_leaves_no_hole_in_the_preview() {
    // The sounds are not monitored: the headphones carry the preview alone.
    // Headphones taking 20 ms at a time ask for more than the ring's lead.
    for (start, period) in [
        (101u64, 5),
        (106, 5),
        (246, 5),
        (401, 5),
        (101, 20),
        (106, 20),
    ] {
        let mut core = Core::new(
            Settings {
                monitor: false,
                ..Settings::default()
            },
            QPC,
        );
        core.preview().play("p", clip_of(48_000, tone), 1.0);
        let frames = 9_600;
        let run = run_preview_every(&mut core, true, 0.0, 1_600, period, |now, core| {
            if now == start {
                core.mixer().play("a", clip_of(frames, ramp), 1.0);
            }
        });
        let (first, last) = span(&run.left, 0.01);
        let preview = &run.left[first..=last];
        // Whole and without a hole: no silence put in, no frame dropped
        // (a hole of a few frames is the tone crossing zero).
        assert!(
            (preview.len() as i64 - 48_000).abs() <= 20,
            "start {start} every {period} ms: {} frames of a 48 000-frame preview",
            preview.len()
        );
        assert!(
            longest_hole(preview) < 4,
            "start {start} every {period} ms: a hole of {} frames",
            longest_hole(preview)
        );
        // The microphone and the tap stay exact.
        let expected: Vec<f32> = (0..frames).map(ramp).collect();
        let played: Vec<f32> = run.mic.iter().copied().filter(|&x| x != 0.0).collect();
        assert_eq!(
            played, expected,
            "start {start} every {period} ms: the microphone"
        );
        let tapped: Vec<f32> = run.tapped.iter().copied().filter(|&x| x != 0.0).collect();
        let stereo: Vec<f32> = expected.iter().flat_map(|&x| [x, x]).collect();
        assert_eq!(tapped, stereo, "start {start} every {period} ms: the tap");
        assert!(
            !run.busy_at_end,
            "start {start} every {period} ms: busy at the end"
        );
    }
}

/// A sound of 0.4 asked for at `start` ms, over a preview of 0.5 playing at
/// 0.5 since the start when `preview`, with 48 kHz headphones that play by
/// `period_ms` periods: their left channel, and the frames they had played
/// when the sound was asked for.
fn sound_onset_run(preview: bool, start: u64, period_ms: u64) -> (Vec<f32>, f64) {
    let mut core = Core::new(
        Settings {
            preview_gain: 0.5,
            ..Settings::default()
        },
        QPC,
    );
    if preview {
        core.preview().play("p", clip_of(48_000, |_| 0.5), 1.0);
    }
    let ring = ring();
    let view = ring.view();
    let mut reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    let mut device = Device::new(48_000, 2, 0.0);
    let mut played_at_start = 0.0;
    for now in (1..800).step_by(5) {
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0; 480];
            process_block(&view, &mut reader, now, &mut buf);
        }
        if (now - 1) % period_ms == 0 {
            device.advance(now);
        }
        if now == start {
            core.mixer().play("a", clip_of(9_600, |_| 0.4), 1.0);
            played_at_start = (device.written.len() / device.channels) as f64 - device.queued;
        }
        core.tick(tick(now, Some(view), Some(&mut device)));
    }
    (device.left(), played_at_start)
}

#[test]
fn a_sound_starting_during_a_preview_is_heard_as_late_as_without_one() {
    // The microphone takes the pace over from the headphones: their buffer
    // is brought to its level, a preview playing or not. With one, its next
    // frames fill the lead, at the preview gain, so the sound lands as late
    // after its start as it would alone, or later by what the headphones
    // left queued (less than a step: the preview's frames are never
    // dropped). Headphones taking 20 ms at a time need most of that lead.
    for (start, period) in [(101u64, 20u64), (106, 20), (101, 5)] {
        let (alone, played_alone) = sound_onset_run(false, start, period);
        let (over, played_over) = sound_onset_run(true, start, period);
        let heard_alone = alone.iter().position(|&x| x > 0.3).unwrap();
        let onset = over.iter().position(|&x| x > 0.45).unwrap();
        let lag_alone = heard_alone as f64 - played_alone;
        let lag_over = onset as f64 - played_over;
        assert!(
            lag_over > lag_alone - 10.0 && lag_over < lag_alone + RENDER_FRAMES as f64 + 10.0,
            "start {start} every {period} ms: heard {lag_over} frames after its start over \
             a preview, {lag_alone} alone"
        );
        // Before the sound, the preview alone, at its gain (0.25), up to the
        // few frames the resampler blends into the sound's edge.
        let (first, _) = span(&over, 0.01);
        let off: Vec<(usize, f32)> = over[first..onset - 8]
            .iter()
            .enumerate()
            .filter(|&(_, &x)| (x - 0.25).abs() >= 0.02)
            .map(|(i, &x)| (first + i, x))
            .collect();
        assert!(
            off.is_empty(),
            "start {start} every {period} ms: the preview off its gain before the sound \
             (first {first}, onset {onset}): {:?}",
            &off[..off.len().min(40)]
        );
        // Then the headphones get the sound as they would alone, with the
        // preview at its gain: mixed beside the microphone's frames.
        let sound = alone[heard_alone + 480];
        let both = over[onset + 480];
        assert!(
            (both - (sound + 0.25)).abs() < 0.02,
            "start {start} every {period} ms: {both} over the preview, {sound} alone"
        );
    }
}

#[test]
fn a_preview_moves_on_with_the_clock_without_any_output() {
    // No microphone and no headphones: the engine keeps time on the clock,
    // and a preview of 200 ms ends after 200 ms of it, as if heard.
    let mut core = Core::new(Settings::default(), QPC);
    core.preview().play("p", clip_of(9_600, tone), 1.0);
    let mut now = 1;
    core.tick(tick(now, None, None));
    while now < 151 {
        now += 10;
        core.tick(tick(now, None, None));
    }
    assert!(
        core.preview_ref().is_active(),
        "ended after 150 ms of the clock"
    );
    while now < 261 {
        now += 10;
        core.tick(tick(now, None, None));
    }
    assert!(
        !core.preview_ref().is_active(),
        "still playing after 260 ms of the clock"
    );
}

#[test]
fn the_headphones_stay_wanted_while_a_preview_plays_or_its_end_waits() {
    // The overlay keeps the headphones open for a preview even when the
    // sounds are not monitored.
    let mut core = Core::new(
        Settings {
            monitor: false,
            ..Settings::default()
        },
        QPC,
    );
    assert!(!core.preview_pending(), "nothing plays");
    core.preview().play("p", clip_of(4_800, tone), 1.0);
    assert!(core.preview_ref().is_active(), "the preview is not playing");
    assert!(core.preview_pending(), "a preview before any headphones");
    // After each tick: the preview playing, and the headphones wanted.
    let mut states = Vec::new();
    let run = run_preview(&mut core, true, 0.0, 400, |_, core| {
        states.push((core.preview_ref().is_active(), core.preview_pending()));
    });
    assert!(
        states.iter().all(|&(playing, wanted)| !playing || wanted),
        "a preview playing without the headphones: {states:?}"
    );
    assert!(
        states.contains(&(false, true)),
        "the preview's end did not wait for the headphones: {states:?}"
    );
    assert_eq!(
        states.last(),
        Some(&(false, false)),
        "the headphones still wanted once the preview left"
    );
    assert!(!run.busy_at_end);
    // A real sound alone, monitored: while it is mixed, the headphones are
    // its own business (the end of what they got still waits, whatever it
    // was).
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(9_600, tone), 1.0);
    let mut states = Vec::new();
    let run = run_preview(&mut core, true, 0.0, 400, |_, core| {
        states.push((core.mixer_ref().is_active(), core.preview_pending()));
    });
    assert!(
        run.left.iter().any(|&x| x.abs() > 0.1),
        "the sound reached the headphones"
    );
    assert!(
        states.iter().all(|&(mixing, wanted)| !(mixing && wanted)),
        "a real sound being mixed counted as a preview: {states:?}"
    );
    assert_eq!(states.last(), Some(&(false, false)));
}

#[test]
fn the_level_goes_to_the_cell_it_is_shared_with() {
    // The overlay hands the engine the cell its level meter reads.
    let ring = ring();
    let mut reader = Reader::claim(&ring.view(), 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(Settings::default(), QPC);
    let meter = Arc::new(LevelCell::default());
    core.share_sound_level(Arc::clone(&meter));
    core.mixer().play("a", clip_of(9_600, |_| 0.5), 1.0);
    for now in (1..100).step_by(5) {
        core.tick(tick(now, Some(ring.view()), None));
        if (now - 1) % 10 == 5 {
            let mut buf = vec![0.0; 480];
            process_block(&ring.view(), &mut reader, now, &mut buf);
        }
    }
    let level = meter.load().expect("no level in the shared cell");
    // 0.5 at gain 1.0: −6.02 dBFS.
    assert!((level + 6.02).abs() < 0.5, "level {level} dBFS");
}

#[test]
fn a_claim_stuck_in_the_ring_is_reported_once_while_sounds_play() {
    let ring = ring();
    let view = ring.view();
    // An APO stopped in the middle of its claim of slot 0.
    let lease = lc_mic_ring::header_layout()
        .iter()
        .position(|(name, _)| *name == "lease")
        .unwrap();
    view.fields()[lease].store(0xdead << 32 | 1 << 31 | 7);
    let _reader = Reader::claim(&view, 1, std::process::id(), 48_000, 1).unwrap();
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(48_000 * 3, |_| 0.1), 1.0);
    let told: Vec<_> = (1..3_000)
        .step_by(5)
        .filter_map(|now| {
            let report = core.tick(tick(now, Some(view), None));
            report.slot_trouble.map(|trouble| (now, trouble))
        })
        .collect();
    let stuck = SlotTrouble {
        stuck_claims: 1,
        full: false,
    };
    // Stuck once it outlived the reader timeout (1 s), and told once.
    assert_eq!(told, [(1_006, stuck)]);
}
