//! The lanes of a replay together: each stream's blocks are placed on the
//! common timeline and added to its lane's ring; a save takes the same
//! window of every lane.

use std::collections::BTreeMap;

use crate::lanes::{Assigned, Lane, LaneAllocator};
use crate::placer::Placer;
use crate::sample::{is_silent, to_i16};
use crate::timeline::TimelineRing;
use crate::{clamp_seconds, frames_of, MAX_LANES};

/// Label of lane A1.
pub const MIC_LABEL: &str = "Micro";
/// Label of lane A2.
pub const SOUNDBOARD_LABEL: &str = "Soundboard";
/// An application's lane goes to another only once its last sound is older
/// than the replay by this margin (milliseconds): clearing the lane then
/// loses nothing a save could still take.
pub const EVICTION_MARGIN_MS: u64 = 1_000;

/// One source of blocks, with its own placement on the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StreamId {
    /// The clean microphone (lane A1).
    Mic,
    /// The soundboard mix (lane A2).
    Soundboard,
    /// The loopback of one process tree (the lane of its executable).
    Process(u32),
}

/// One lane of a saved replay: every lane of a save covers the same
/// window, so they line up from their first frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub lane: Lane,
    pub label: String,
    pub channels: usize,
    /// Interleaved 16-bit frames at 48 kHz.
    pub samples: Vec<i16>,
}

impl Track {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1)
    }
}

/// What a lane holds, for the settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneStatus {
    pub lane: Lane,
    pub label: String,
    /// One past the newest position it received.
    pub head: u64,
}

#[derive(Debug)]
struct LaneState {
    ring: TimelineRing,
    label: String,
}

/// Every lane of the replay being kept.
#[derive(Debug)]
pub struct Recorder {
    seconds: u32,
    lanes: [Option<LaneState>; MAX_LANES],
    apps: LaneAllocator,
    placers: BTreeMap<StreamId, Placer>,
}

impl Recorder {
    /// A recorder keeping `seconds` (brought into the accepted range).
    pub fn new(seconds: u32) -> Recorder {
        let seconds = clamp_seconds(seconds);
        Recorder {
            seconds,
            lanes: Default::default(),
            apps: LaneAllocator::new(u64::from(seconds) * 1_000 + EVICTION_MARGIN_MS),
            placers: BTreeMap::new(),
        }
    }

    pub fn seconds(&self) -> u32 {
        self.seconds
    }

    /// Frames each lane keeps.
    pub fn capacity(&self) -> u64 {
        frames_of(self.seconds)
    }

    /// Mono blocks of the clean microphone, the first frame captured at
    /// timeline position `stamp`.
    pub fn push_mic(&mut self, stamp: u64, samples: &[f32]) {
        let block = convert(samples);
        if !is_silent(&block) {
            self.ensure(Lane::MIC, 1, MIC_LABEL);
        }
        self.write(StreamId::Mic, Lane::MIC, stamp, &block);
    }

    /// Interleaved stereo blocks of the soundboard mix.
    pub fn push_soundboard(&mut self, stamp: u64, samples: &[f32]) {
        let block = convert(samples);
        if !is_silent(&block) {
            self.ensure(Lane::SOUNDBOARD, 2, SOUNDBOARD_LABEL);
        }
        self.write(StreamId::Soundboard, Lane::SOUNDBOARD, stamp, &block);
    }

    /// Interleaved stereo blocks of the loopback of process `pid`, whose
    /// executable is `key` (shown as `label`). `now_ms` (a monotonic clock
    /// in milliseconds) orders the applications' activity. A process takes
    /// a lane only once it makes sound, and only when one is free or was
    /// quiet for the whole replay and [`EVICTION_MARGIN_MS`].
    pub fn push_process(
        &mut self,
        pid: u32,
        key: &str,
        label: &str,
        stamp: u64,
        samples: &[f32],
        now_ms: u64,
    ) {
        let block = convert(samples);
        let lane = if is_silent(&block) {
            self.apps.lane_of(key)
        } else {
            let assigned = self.apps.assign(key, now_ms);
            if let Some(lane) = assigned.lane() {
                if matches!(assigned, Assigned::Evicted { .. }) {
                    // Nothing of the previous application may stay on its
                    // lane (it held only silence by then).
                    if let Some(state) = self.state_mut(lane) {
                        state.ring.clear();
                    }
                }
                self.ensure(lane, 2, label);
                if let Some(state) = self.state_mut(lane) {
                    label.clone_into(&mut state.label);
                }
            }
            assigned.lane()
        };
        match lane {
            Some(lane) => self.write(StreamId::Process(pid), lane, stamp, &block),
            // No lane (yet): keep the stream's placement going all the same.
            None => {
                self.placer(StreamId::Process(pid))
                    .place(stamp, block.len() / 2);
            }
        }
    }

    /// The stream ended (its capture stopped): its next block, if it ever
    /// comes back, anchors on its own stamp.
    pub fn end_stream(&mut self, stream: StreamId) {
        self.placers.remove(&stream);
    }

    /// The lanes holding sound in the window of the replay ending at
    /// position `end`, in lane order.
    pub fn snapshot(&self, end: u64) -> Vec<Track> {
        let from = end.saturating_sub(self.capacity());
        self.lanes
            .iter()
            .enumerate()
            .filter_map(|(index, state)| {
                let state = state.as_ref()?;
                let samples = state.ring.read(from, end);
                (!is_silent(&samples)).then(|| Track {
                    lane: Lane::from_index(index).unwrap_or(Lane::MIC),
                    label: state.label.clone(),
                    channels: state.ring.channels(),
                    samples,
                })
            })
            .collect()
    }

    /// The lanes in use.
    pub fn lanes(&self) -> Vec<LaneStatus> {
        self.lanes
            .iter()
            .enumerate()
            .filter_map(|(index, state)| {
                let state = state.as_ref()?;
                Some(LaneStatus {
                    lane: Lane::from_index(index).unwrap_or(Lane::MIC),
                    label: state.label.clone(),
                    head: state.ring.head(),
                })
            })
            .collect()
    }

    /// Bytes of samples kept by every lane.
    pub fn memory_bytes(&self) -> usize {
        self.lanes
            .iter()
            .flatten()
            .map(|state| state.ring.memory_bytes())
            .sum()
    }

    /// Allocates `lane` with `channels` channels if it has no ring yet.
    fn ensure(&mut self, lane: Lane, channels: usize, label: &str) {
        let capacity = self.capacity();
        if let Some(slot) = self.lanes.get_mut(lane.index()) {
            slot.get_or_insert_with(|| LaneState {
                ring: TimelineRing::new(channels, capacity),
                label: label.to_owned(),
            });
        }
    }

    fn state_mut(&mut self, lane: Lane) -> Option<&mut LaneState> {
        self.lanes.get_mut(lane.index())?.as_mut()
    }

    fn placer(&mut self, stream: StreamId) -> &mut Placer {
        self.placers.entry(stream).or_default()
    }

    /// Places a block of `stream` and adds it to `lane` (nothing written
    /// while the lane has no ring). A lane has its stream's channels: one
    /// for the microphone, two for the others.
    fn write(&mut self, stream: StreamId, lane: Lane, stamp: u64, block: &[i16]) {
        let channels = if stream == StreamId::Mic { 1 } else { 2 };
        let placement = self.placer(stream).place(stamp, block.len() / channels);
        if let Some(state) = self.state_mut(lane) {
            let kept = block.get(placement.skip * channels..).unwrap_or_default();
            state.ring.add(placement.at, kept);
        }
    }
}

/// Float samples as 16-bit ones.
fn convert(samples: &[f32]) -> Vec<i16> {
    samples.iter().map(|sample| to_i16(*sample)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SILENCE_PEAK;

    const SECOND: u64 = 48_000;
    const BLOCK: usize = 480;

    fn lane(index: usize) -> Lane {
        Lane::from_index(index).unwrap()
    }

    /// A block with a click (full scale) at frame `click`, silent elsewhere.
    fn click(frames: usize, channels: usize, click: usize) -> Vec<f32> {
        let mut samples = vec![0.0; frames * channels];
        for channel in 0..channels {
            samples[click * channels + channel] = 1.0;
        }
        samples
    }

    fn tone(frames: usize, channels: usize) -> Vec<f32> {
        (0..frames * channels)
            .map(|index| ((index / channels) as f32 * 0.05).sin() * 0.5)
            .collect()
    }

    /// Feeds `blocks` blocks of `BLOCK` frames to a stream from `start`.
    fn feed(start: u64, blocks: usize, mut push: impl FnMut(u64)) {
        for index in 0..blocks {
            push(start + (index * BLOCK) as u64);
        }
    }

    fn click_position(track: &Track) -> Option<usize> {
        track
            .samples
            .chunks(track.channels)
            .position(|frame| frame[0] > 30_000)
    }

    #[test]
    fn a_late_stereo_block_drops_whole_frames() {
        // A block stamped 10 000 frames before where its stream is: the
        // frames already written are dropped and its click still lands where
        // its stamp says.
        let mut recorder = Recorder::new(5);
        let start = 10 * SECOND;
        recorder.push_soundboard(start, &tone(BLOCK, 2));
        let next = start + BLOCK as u64;
        let stamp = next - 10_000;
        recorder.push_soundboard(stamp, &click(12_000, 2, 11_000));
        let end = next + 2_000;
        let tracks = recorder.snapshot(end);
        assert_eq!(tracks.len(), 1);
        let expected = (stamp + 11_000 - (end - 5 * SECOND)) as usize;
        assert_eq!(click_position(&tracks[0]), Some(expected));
    }

    #[test]
    fn the_length_is_brought_into_range() {
        assert_eq!(Recorder::new(1).seconds(), 5);
        assert_eq!(Recorder::new(30).seconds(), 30);
        assert_eq!(Recorder::new(10_000).seconds(), 120);
        assert_eq!(Recorder::new(10).capacity(), 10 * SECOND);
    }

    #[test]
    fn a_click_lines_up_on_every_lane() {
        let mut recorder = Recorder::new(5);
        let start = 6 * SECOND;
        // Every source hears the same click at 6.5 s.
        let at = start + SECOND / 2;
        for (index, stamp) in (0..).zip((start..start + SECOND).step_by(BLOCK)) {
            let hit = (stamp..stamp + BLOCK as u64).contains(&at);
            let offset = (at.saturating_sub(stamp)) as usize;
            let mono = if hit {
                click(BLOCK, 1, offset)
            } else {
                vec![0.0; BLOCK]
            };
            let stereo = if hit {
                click(BLOCK, 2, offset)
            } else {
                vec![0.0; BLOCK * 2]
            };
            recorder.push_mic(stamp, &mono);
            recorder.push_soundboard(stamp, &stereo);
            recorder.push_process(42, r"C:\Game\game.exe", "game", stamp, &stereo, index);
        }
        let end = start + SECOND;
        let tracks = recorder.snapshot(end);
        assert_eq!(
            tracks
                .iter()
                .map(|track| (track.lane, track.label.as_str(), track.channels))
                .collect::<Vec<_>>(),
            vec![
                (Lane::MIC, "Micro", 1),
                (Lane::SOUNDBOARD, "Soundboard", 2),
                (lane(2), "game", 2)
            ]
        );
        let expected = (at - (end - 5 * SECOND)) as usize;
        for track in &tracks {
            assert_eq!(track.frames(), 5 * SECOND as usize);
            assert_eq!(click_position(track), Some(expected), "{}", track.label);
        }
    }

    #[test]
    fn silent_lanes_are_left_out() {
        let mut recorder = Recorder::new(5);
        feed(0, 50, |stamp| {
            recorder.push_mic(stamp, &tone(BLOCK, 1));
            recorder.push_soundboard(stamp, &[0.0; BLOCK * 2]);
        });
        let tracks = recorder.snapshot(50 * BLOCK as u64);
        assert_eq!(
            tracks.iter().map(|track| track.lane).collect::<Vec<_>>(),
            vec![Lane::MIC]
        );
    }

    #[test]
    fn a_lane_whose_sound_left_the_window_is_left_out() {
        let mut recorder = Recorder::new(5);
        recorder.push_soundboard(0, &tone(BLOCK, 2));
        feed(BLOCK as u64, 10, |stamp| {
            recorder.push_mic(stamp, &tone(BLOCK, 1))
        });
        assert_eq!(recorder.snapshot(SECOND).len(), 2);
        // Ten seconds later the soundboard's sound is gone, the microphone's too.
        assert!(recorder.snapshot(10 * SECOND).is_empty());
    }

    #[test]
    fn a_process_takes_a_lane_only_once_it_makes_sound() {
        let mut recorder = Recorder::new(5);
        feed(0, 20, |stamp| {
            recorder.push_process(7, "a.exe", "a", stamp, &[0.0; BLOCK * 2], stamp)
        });
        assert!(recorder.lanes().is_empty());
        assert_eq!(recorder.memory_bytes(), 0);
        recorder.push_process(7, "a.exe", "a", 20 * BLOCK as u64, &tone(BLOCK, 2), 99);
        assert_eq!(
            recorder.lanes(),
            vec![LaneStatus {
                lane: lane(2),
                label: "a".to_owned(),
                head: 21 * BLOCK as u64
            }]
        );
    }

    #[test]
    fn a_silent_process_keeps_its_placement_until_it_sounds() {
        // Every other stamp comes 100 frames late (poll jitter): placed
        // block after block, the click stays where the stream's own
        // timing puts it, not on the late stamp of its block.
        let mut recorder = Recorder::new(5);
        for index in 0..10u64 {
            let stamp = index * BLOCK as u64 + if index % 2 == 1 { 100 } else { 0 };
            recorder.push_process(1, "a.exe", "a", stamp, &[0.0; BLOCK * 2], index);
        }
        recorder.push_process(
            1,
            "a.exe",
            "a",
            10 * BLOCK as u64 + 100,
            &click(BLOCK, 2, 5),
            10,
        );
        let track = &recorder.snapshot(SECOND)[0];
        assert_eq!(click_position(track), Some(10 * BLOCK + 5));
    }

    #[test]
    fn a_seventh_application_waits_while_the_others_are_in_the_replay() {
        let mut recorder = Recorder::new(5);
        let keys = ["a", "b", "c", "d", "e", "f"];
        for (index, key) in keys.iter().enumerate() {
            let stamp = (index * BLOCK) as u64;
            recorder.push_process(index as u32, key, key, stamp, &tone(BLOCK, 2), index as u64);
        }
        // "a" was heard 5.999 s before: its sound may still be saved.
        let idle = 5_000 + EVICTION_MARGIN_MS;
        recorder.push_process(
            100,
            "g",
            "g",
            10 * BLOCK as u64,
            &[0.25; BLOCK * 2],
            idle - 1,
        );
        let tracks = recorder.snapshot(11 * BLOCK as u64);
        let labels: Vec<&str> = tracks.iter().map(|track| track.label.as_str()).collect();
        assert_eq!(labels, keys);
        let a3 = &tracks[0];
        assert_eq!(a3.lane, lane(2));
        assert!(a3.samples[..BLOCK * 2].iter().any(|sample| *sample != 0));
        assert!(a3.samples[BLOCK * 2..].iter().all(|sample| *sample == 0));
    }

    #[test]
    fn a_seventh_application_takes_the_lane_of_the_quietest_and_clears_it() {
        let mut recorder = Recorder::new(5);
        let keys = ["a", "b", "c", "d", "e", "f"];
        for (index, key) in keys.iter().enumerate() {
            let stamp = (index * BLOCK) as u64;
            recorder.push_process(index as u32, key, key, stamp, &tone(BLOCK, 2), index as u64);
        }
        // "a" is the oldest and was quiet for the replay and its margin:
        // "g" takes A3 and nothing of "a" is left there.
        let idle = 5_000 + EVICTION_MARGIN_MS;
        recorder.push_process(100, "g", "g", 10 * BLOCK as u64, &[0.25; BLOCK * 2], idle);
        let tracks = recorder.snapshot(11 * BLOCK as u64);
        let a3 = tracks.iter().find(|track| track.lane == lane(2)).unwrap();
        assert_eq!(a3.label, "g");
        let first_sound = a3
            .samples
            .chunks(2)
            .position(|frame| frame[0] != 0)
            .unwrap();
        assert_eq!(first_sound, 10 * BLOCK);
        assert_eq!(tracks.len(), 6);
    }

    #[test]
    fn two_processes_of_one_executable_share_its_lane() {
        let mut recorder = Recorder::new(5);
        let quiet: Vec<f32> = vec![0.25; BLOCK * 2];
        recorder.push_process(1, "app.exe", "app", 0, &quiet, 1);
        recorder.push_process(2, "APP.EXE", "app", 0, &quiet, 1);
        let tracks = recorder.snapshot(BLOCK as u64);
        assert_eq!(tracks.len(), 1);
        // 0.25 + 0.25, as 16-bit.
        assert_eq!(tracks[0].samples[0], 2 * 8_192);
    }

    #[test]
    fn an_ended_stream_anchors_on_its_stamp_when_it_returns() {
        let mut recorder = Recorder::new(5);
        recorder.push_mic(0, &tone(BLOCK, 1));
        recorder.end_stream(StreamId::Mic);
        // 100 frames after the end of the first block: within the
        // tolerance, yet the stream starts over on its stamp.
        recorder.push_mic(BLOCK as u64 + 100, &click(BLOCK, 1, 0));
        let track = &recorder.snapshot(SECOND)[0];
        assert_eq!(click_position(track), Some(BLOCK + 100));
    }

    #[test]
    fn a_replay_shorter_than_the_length_starts_at_zero() {
        let mut recorder = Recorder::new(5);
        recorder.push_mic(100, &click(BLOCK, 1, 10));
        let track = &recorder.snapshot(SECOND)[0];
        assert_eq!(track.frames(), SECOND as usize);
        assert_eq!(click_position(track), Some(110));
    }

    #[test]
    fn lanes_are_allocated_when_they_first_sound() {
        let mut recorder = Recorder::new(10);
        assert_eq!(recorder.memory_bytes(), 0);
        recorder.push_mic(0, &tone(BLOCK, 1));
        let mono = 10 * SECOND as usize * 2;
        assert_eq!(recorder.memory_bytes(), mono);
        recorder.push_soundboard(0, &tone(BLOCK, 2));
        assert_eq!(recorder.memory_bytes(), mono * 3);
        recorder.push_process(3, "x.exe", "x", 0, &tone(BLOCK, 2), 0);
        assert_eq!(recorder.memory_bytes(), mono * 5);
    }

    #[test]
    fn quiet_noise_does_not_take_a_lane() {
        let mut recorder = Recorder::new(5);
        let hiss = f32::from(SILENCE_PEAK) / 32_767.0;
        recorder.push_process(1, "a.exe", "a", 0, &vec![hiss; BLOCK * 2], 0);
        assert!(recorder.lanes().is_empty());
        let louder = f32::from(SILENCE_PEAK + 2) / 32_767.0;
        recorder.push_process(1, "a.exe", "a", BLOCK as u64, &vec![louder; BLOCK * 2], 1);
        assert_eq!(recorder.lanes().len(), 1);
    }

    #[test]
    fn a_partial_trailing_frame_is_ignored() {
        let mut recorder = Recorder::new(5);
        recorder.push_soundboard(0, &[0.5, 0.5, 0.5]);
        assert_eq!(recorder.lanes()[0].head, 1);
    }
}
