//! Several APO instances read the ring at once, as they do with the
//! component set on several microphones: one instance per processing mode
//! of each microphone, each at the format of its stream (48 kHz stereo,
//! 16 kHz mono, 44.1 kHz…), calling `process_block` every 10 ms of its own
//! clock, out of step with the others.
//!
//! Protects: every one of them gets the whole sound, at its own rate, on
//! every channel, without a hole or an underrun, whatever order they came
//! in; a microphone whose clock runs slower than the others still gets the
//! whole sound, its delay bounded; one that stalls lags by at most
//! `MAX_BACKLOG_MS` once it reads again; one leaving during a sound does not
//! cut the others; one coming during a sound gets the rest of it, with a
//! lead of its own, and the others lose nothing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{clip_of, middle, power, rms};
use lc_audio::engine::{Core, Settings, Tick, MAX_BACKLOG_MS};
use lc_audio::fill::BASE_LEAD_MS;
use lc_audio::fill::MAX_LEAD_MS;
use lc_mic_ring::{process_block, snapshot, OwnedRing, Reader, View};

const QPC: u64 = 10_000_000;

/// Frames of the test sound at 48 kHz: half a second of 1 kHz.
const FRAMES: usize = 24_000;

fn tone(i: usize) -> f32 {
    0.5 * (std::f32::consts::TAU * 1000.0 * i as f32 / 48_000.0).sin()
}

fn ring() -> OwnedRing {
    let ring = OwnedRing::new();
    ring.view().reset();
    ring
}

fn tick(now_ms: u64, ring: View<'_>) -> Tick<'_> {
    Tick {
        now_ms,
        now_qpc: now_ms * (QPC / 1000),
        ring: Some(ring),
        monitor: None,
        ptt_key_down: false,
    }
}

/// One APO instance: its stream's format, when in each 10 ms it processes
/// a block, and what it gave the applications (every channel).
struct Apo {
    reader: Option<Reader>,
    rate: u32,
    channels: usize,
    /// When its stream started, and how many milliseconds into each 10 ms
    /// period it processes.
    start: u64,
    phase: u64,
    /// How much faster its clock runs, in ppm.
    ppm: f64,
    /// Its blocks due before then are lost (silence): a stalled stream.
    stalled_until: u64,
    /// Blocks due so far.
    blocks: u64,
    heard: Vec<f32>,
}

impl Apo {
    fn new(rate: u32, channels: usize, phase: u64) -> Apo {
        Apo {
            reader: None,
            rate,
            channels,
            start: 0,
            phase,
            ppm: 0.0,
            stalled_until: 0,
            blocks: 0,
            heard: Vec::new(),
        }
    }

    fn claim(&mut self, view: &View<'_>, now: u64) {
        let channels = u32::try_from(self.channels).unwrap();
        self.reader =
            Some(Reader::claim(view, now, std::process::id(), self.rate, channels).unwrap());
        self.start = now;
    }

    /// Processes the blocks due by `now` (a silent microphone).
    fn run_until(&mut self, view: &View<'_>, now: u64) {
        let Some(reader) = self.reader.as_mut() else {
            return;
        };
        let period = 10.0 / (1.0 + self.ppm * 1e-6);
        loop {
            let due = (self.start + self.phase) as f64 + self.blocks as f64 * period;
            if due > now as f64 {
                return;
            }
            let frames = self.rate as usize / 100;
            let mut buf = vec![0.0f32; frames * self.channels];
            if due >= self.stalled_until as f64 {
                process_block(view, reader, now, &mut buf);
            }
            self.heard.extend_from_slice(&buf);
            self.blocks += 1;
        }
    }

    /// Channel 0 of what it gave, after checking every channel carries
    /// the same.
    fn mono(&self) -> Vec<f32> {
        for frame in self.heard.chunks(self.channels) {
            assert!(
                frame.iter().all(|&x| x == frame[0]),
                "{} Hz: channels differ: {frame:?}",
                self.rate
            );
        }
        self.heard.iter().step_by(self.channels).copied().collect()
    }

    fn underruns(&self, view: &View<'_>, now: u64) -> u64 {
        let slot = self.reader.as_ref().unwrap().slot();
        snapshot(view, now).readers[slot].underrun_frames
    }

    /// When, on the engine's clock, it gave the last sample of the sound.
    fn sound_ends_at(&self) -> f64 {
        let mono = self.mono();
        let (_, last) = span(&mono, 0.01).unwrap();
        let stream_ms = last as f64 * 1000.0 / f64::from(self.rate);
        (self.start + self.phase) as f64 + stream_ms / (1.0 + self.ppm * 1e-6)
    }
}

/// Runs the engine every 5 ms and each APO every 10 ms of its clock from
/// `from` to `to`.
fn run(core: &mut Core, view: &View<'_>, apos: &mut [Apo], from: u64, to: u64) {
    for now in from..to {
        for apo in apos.iter_mut() {
            apo.run_until(view, now);
        }
        if now % 5 == 1 {
            core.tick(tick(now, *view));
        }
    }
}

/// First and last index of a sample above `floor`.
fn span(samples: &[f32], floor: f32) -> Option<(usize, usize)> {
    let first = samples.iter().position(|x| x.abs() > floor)?;
    let last = samples.iter().rposition(|x| x.abs() > floor)?;
    Some((first, last))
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

/// The tone as `apo` gave it: `expected` samples long (± a resampler's
/// edges), without a hole, at its level and pitch.
fn assert_tone(apo: &Apo, expected: f64) {
    let rate = apo.rate;
    let mono = apo.mono();
    let (first, last) =
        span(&mono, 0.01).unwrap_or_else(|| panic!("{rate} Hz: the sound never came"));
    let sound = &mono[first..=last];
    let edges = 2.5 * f64::from(rate) / 1000.0;
    assert!(
        (sound.len() as f64 - expected).abs() < edges,
        "{rate} Hz: {} samples for {expected}",
        sound.len()
    );
    assert!(
        longest_hole(sound) < 4,
        "{rate} Hz: a hole of {} samples",
        longest_hole(sound)
    );
    assert!(
        (rms(middle(sound)) - 0.354).abs() < 0.01,
        "{rate} Hz: level {}",
        rms(middle(sound))
    );
    let rate = f64::from(rate);
    assert!(
        power(middle(sound), rate, 1000.0) > 100.0 * power(middle(sound), rate, 3000.0),
        "{rate} Hz: the pitch moved"
    );
}

/// `frames` of the tone at 48 kHz, as `apo` gave them.
fn assert_tone_of(apo: &Apo, frames: f64) {
    assert_tone(apo, frames * f64::from(apo.rate) / 48_000.0);
}

/// The whole sound at `rate`.
fn whole(rate: u32) -> f64 {
    FRAMES as f64 * f64::from(rate) / 48_000.0
}

#[test]
fn every_microphone_gets_the_whole_sound_whatever_order_they_came_in() {
    let orders: [&[(u32, usize)]; 3] = [
        &[(48_000, 2), (16_000, 1)],
        &[(16_000, 1), (48_000, 2)],
        &[(44_100, 2), (48_000, 1), (16_000, 1)],
    ];
    for formats in orders {
        let ring = ring();
        let view = ring.view();
        let mut apos: Vec<Apo> = formats
            .iter()
            .enumerate()
            .map(|(i, &(rate, channels))| Apo::new(rate, channels, 3 * i as u64))
            .collect();
        for apo in &mut apos {
            apo.claim(&view, 1);
        }
        let mut core = Core::new(Settings::default(), QPC);
        core.mixer().play("a", clip_of(FRAMES, tone), 1.0);
        run(&mut core, &view, &mut apos, 1, 1_200);
        for apo in &apos {
            assert_tone(apo, whole(apo.rate));
            assert_eq!(apo.underruns(&view, 1_200), 0, "{formats:?}");
        }
        let report = core.tick(tick(1_201, view));
        assert_eq!(report.mic_readers, formats.len(), "{formats:?}");
    }
}

#[test]
fn a_slower_microphone_still_gets_the_whole_sound_its_delay_bounded() {
    // Ten seconds of sound; one microphone's clock runs 2 000 ppm slower
    // than the other's (far more than real clocks drift): 20 ms behind at
    // the end. It still gets every sample, never later than the lead
    // allows past the fast one.
    let frames = 480_000;
    let ring = ring();
    let view = ring.view();
    let mut fast = Apo::new(48_000, 1, 0);
    let mut slow = Apo::new(16_000, 1, 4);
    slow.ppm = -2_000.0;
    fast.claim(&view, 1);
    slow.claim(&view, 1);
    let mut apos = [fast, slow];
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(frames, tone), 1.0);
    run(&mut core, &view, &mut apos, 1, 10_600);
    let [fast, slow] = &apos;
    for apo in [fast, slow] {
        let mono = apo.mono();
        let (first, last) = span(&mono, 0.01).unwrap();
        let sound = &mono[first..=last];
        let expected = frames as f64 * f64::from(apo.rate) / 48_000.0;
        assert!(
            (sound.len() as f64 - expected).abs() < 2.5 * f64::from(apo.rate) / 1000.0,
            "{} Hz: {} samples for {expected}",
            apo.rate,
            sound.len()
        );
        assert!(longest_hole(sound) < 4, "{} Hz: a hole", apo.rate);
        assert_eq!(apo.underruns(&view, 10_600), 0);
    }
    let behind = slow.sound_ends_at() - fast.sound_ends_at();
    assert!(
        behind < f64::from(MAX_LEAD_MS) + 20.0,
        "the slow microphone ends {behind} ms after the fast one"
    );
}

#[test]
fn a_microphone_leaving_during_a_sound_does_not_cut_the_others() {
    let ring = ring();
    let view = ring.view();
    let mut apos = [Apo::new(48_000, 2, 0), Apo::new(16_000, 1, 5)];
    for apo in &mut apos {
        apo.claim(&view, 1);
    }
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(FRAMES, tone), 1.0);
    run(&mut core, &view, &mut apos, 1, 200);
    // The application closes the second microphone.
    let gone = apos[1].reader.take().unwrap();
    gone.release(&view);
    run(&mut core, &view, &mut apos, 200, 1_200);
    assert_tone(&apos[0], whole(48_000));
    assert_eq!(apos[0].underruns(&view, 1_200), 0);
}

#[test]
fn a_microphone_coming_during_a_sound_gets_the_rest_and_the_others_lose_nothing() {
    let ring = ring();
    let view = ring.view();
    let mut apos = [Apo::new(48_000, 1, 0), Apo::new(16_000, 2, 7)];
    apos[0].claim(&view, 1);
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(FRAMES, tone), 1.0);
    run(&mut core, &view, &mut apos, 1, 200);
    apos[1].claim(&view, 200);
    run(&mut core, &view, &mut apos, 200, 1_200);
    assert_tone(&apos[0], whole(48_000));
    assert_eq!(apos[0].underruns(&view, 1_200), 0);
    // About the last 300 ms of the sound, at 16 kHz, from its first block.
    let mono = apos[1].mono();
    let (first, last) = span(&mono, 0.01).unwrap();
    let sound = &mono[first..=last];
    let rest = 0.3 * 16_000.0;
    let lead = f64::from(MAX_LEAD_MS) * 16.0;
    assert!(
        (sound.len() as f64 - rest).abs() < lead,
        "{} samples for about {rest}",
        sound.len()
    );
    assert!(longest_hole(sound) < 4, "a hole");
    assert!(
        first < 16 * 60,
        "the sound starts {} ms after the stream",
        first / 16
    );
    assert_eq!(apos[1].underruns(&view, 1_200), 0);
}

#[test]
fn a_stalled_microphone_lags_by_the_backlog_bound_at_most() {
    // The 16 kHz stream gives no block for half a second during a sound of
    // a second and a half (still live: it stalls for less than
    // `READER_TIMEOUT_MS`). The mix waiting for it is bounded: once it reads
    // again, it is at most `MAX_BACKLOG_MS` and its lead behind the other.
    let frames = 72_000;
    let ring = ring();
    let view = ring.view();
    let mut apos = [Apo::new(48_000, 1, 0), Apo::new(16_000, 1, 5)];
    apos[1].stalled_until = 800;
    for apo in &mut apos {
        apo.claim(&view, 1);
    }
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(frames, tone), 1.0);
    run(&mut core, &view, &mut apos, 1, 2_400);
    assert_tone_of(&apos[0], frames as f64);
    let behind = apos[1].sound_ends_at() - apos[0].sound_ends_at();
    let bound = f64::from(MAX_BACKLOG_MS + MAX_LEAD_MS);
    assert!(
        (f64::from(MAX_BACKLOG_MS) / 2.0..=bound).contains(&behind),
        "the stalled microphone ends {behind} ms after the other"
    );
    // From where it reads again to the end: the sound, without a hole.
    let mono = apos[1].mono();
    let resumed = (800 - 6) * 16;
    let (first, last) = span(&mono[resumed..], 0.01).unwrap();
    assert!(
        first < 16 * 20,
        "{} ms of silence after the stall",
        first / 16
    );
    let sound = &mono[resumed + first..=resumed + last];
    assert!(longest_hole(sound) < 4, "a hole of {}", longest_hole(sound));
}

#[test]
fn a_new_reader_starts_its_lead_afresh() {
    let ring = ring();
    let view = ring.view();
    let mut apos = [Apo::new(48_000, 1, 4)];
    apos[0].claim(&view, 1);
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(96_000, tone), 1.0);
    run(&mut core, &view, &mut apos, 1, 100);
    // The APO drains 150 ms at once: the engine raises its lead.
    let reader = apos[0].reader.as_mut().unwrap();
    let mut burst = vec![0.0f32; 48 * 150];
    process_block(&view, reader, 101, &mut burst);
    run(&mut core, &view, &mut apos, 101, 140);
    let stats = snapshot(&view, 140).readers[apos[0].reader.as_ref().unwrap().slot()];
    let queued = stats.write_pos - stats.played_frames;
    assert!(
        queued > u64::from(BASE_LEAD_MS) * 48 * 3 / 2,
        "{queued} samples queued: the lead did not grow"
    );
    // The application leaves; another opens a microphone at 16 kHz and
    // gets the same slot.
    let gone = apos[0].reader.take().unwrap();
    gone.release(&view);
    let second = Reader::claim(&view, 141, std::process::id(), 16_000, 1).unwrap();
    assert_eq!(second.slot(), gone.slot());
    let before = snapshot(&view, 141).readers[second.slot()].write_pos;
    core.tick(tick(141, view));
    let after = snapshot(&view, 141).readers[second.slot()].write_pos;
    assert_eq!(after - before, u64::from(BASE_LEAD_MS) * 16);
}

#[test]
fn a_microphone_stalled_less_than_the_backlog_bound_loses_nothing() {
    // The 16 kHz stream gives no block for the first 180 ms of the sound:
    // the mix waits for it, and it gets the whole sound that much later.
    let ring = ring();
    let view = ring.view();
    let mut apos = [Apo::new(48_000, 1, 0), Apo::new(16_000, 1, 5)];
    apos[1].stalled_until = 180;
    for apo in &mut apos {
        apo.claim(&view, 1);
    }
    let mut core = Core::new(Settings::default(), QPC);
    core.mixer().play("a", clip_of(FRAMES, tone), 1.0);
    run(&mut core, &view, &mut apos, 1, 1_400);
    for apo in &apos {
        assert_tone(apo, whole(apo.rate));
    }
    let behind = apos[1].sound_ends_at() - apos[0].sound_ends_at();
    assert!(
        (150.0..=f64::from(180 + MAX_LEAD_MS)).contains(&behind),
        "the stalled microphone ends {behind} ms after the other"
    );
}
