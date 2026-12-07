//! A saved replay: the lanes of the recorder that hold sound, each encoded as
//! a FLAC file, kept until the board opens them in the montage editor.
//!
//! Only the latest replay waits: saving again replaces it. The board reads
//! each file once ([`ReplayStore::track`]) then discards the replay.

use lc_recorder::{encode_flac, Track, SAMPLE_RATE};
use serde::Serialize;

/// Sources a guild may keep for its montages at once (the server's
/// `MAX_MONTAGE_SOURCES_PER_GUILD`): one per file of the replay.
const MAX_MONTAGE_SOURCES: usize = 50;
/// Longest montage the server composes, in seconds (`MAX_PROJECT_SEC`).
const MAX_MONTAGE_SECONDS: u64 = 3600;
/// Longest label kept in a file name, in characters.
const MAX_NAME_LABEL: usize = 48;

// Whatever the settings, a replay of the recorder fits a montage: never more
// lanes than a guild may keep sources, never longer than a montage. The
// sources other montages of the guild hold, and their six-hour expiry, are
// only known to the server (`429 montage_sources_full` at the upload).
const _: () = assert!(lc_recorder::MAX_LANES <= MAX_MONTAGE_SOURCES);
const _: () = assert!(lc_recorder::MAX_SECONDS as u64 <= MAX_MONTAGE_SECONDS);

/// Why no replay was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayError {
    /// The recorder is turned off.
    Disabled,
    /// The recorder does not run on this system.
    Unavailable,
    /// Every lane was silent for the whole replay.
    NothingHeard,
    /// A lane could not be encoded.
    Encoding,
}

impl ReplayError {
    /// The code the board receives.
    pub fn code(self) -> &'static str {
        match self {
            ReplayError::Disabled => "disabled",
            ReplayError::Unavailable => "unavailable",
            ReplayError::NothingHeard => "nothing_heard",
            ReplayError::Encoding => "encoding",
        }
    }
}

/// What the board is told of a save the shortcut could not make.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SaveFailed {
    /// [`ReplayError::code`].
    pub code: &'static str,
}

impl From<ReplayError> for SaveFailed {
    fn from(error: ReplayError) -> SaveFailed {
        SaveFailed { code: error.code() }
    }
}

/// One lane of a replay, encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayTrack {
    /// `A1`…`A8`.
    pub lane: String,
    /// Shown as the montage lane's name.
    pub label: String,
    pub file_name: String,
    /// Frames at [`SAMPLE_RATE`].
    pub frames: usize,
    pub bytes: Vec<u8>,
}

/// What the board learns of one file of the replay.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayTrackInfo {
    pub lane: String,
    pub label: String,
    pub file_name: String,
    pub seconds: f64,
    pub bytes: usize,
}

/// What the board learns of a replay: it then reads each file by its index.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayInfo {
    pub id: u64,
    /// When it was saved, in milliseconds since the Unix epoch.
    pub saved_at_ms: u64,
    pub tracks: Vec<ReplayTrackInfo>,
}

/// The file name of a lane: `A3-Discord.flac`. The label keeps letters,
/// digits, spaces, `-` and `_` (anything else becomes `_`), at most
/// [`MAX_NAME_LABEL`] characters.
pub fn file_name(lane: &str, label: &str) -> String {
    let safe: String = label
        .trim()
        .chars()
        .take(MAX_NAME_LABEL)
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim();
    if safe.is_empty() {
        format!("{lane}.flac")
    } else {
        format!("{lane}-{safe}.flac")
    }
}

/// Encodes each lane as FLAC; a replay with no lane is refused.
pub fn encode_tracks(tracks: &[Track]) -> Result<Vec<ReplayTrack>, ReplayError> {
    if tracks.is_empty() {
        return Err(ReplayError::NothingHeard);
    }
    tracks
        .iter()
        .map(|track| {
            let lane = track.lane.name();
            Ok(ReplayTrack {
                file_name: file_name(&lane, &track.label),
                lane,
                label: track.label.clone(),
                frames: track.frames(),
                bytes: encode_flac(&track.samples, track.channels, SAMPLE_RATE)
                    .map_err(|_| ReplayError::Encoding)?,
            })
        })
        .collect()
}

/// The replay waiting for the board.
#[derive(Debug, Default)]
pub struct ReplayStore {
    next_id: u64,
    pending: Option<Pending>,
    /// Times [`ReplayStore::clear`] ran.
    clears: u64,
}

#[derive(Debug)]
struct Pending {
    info: ReplayInfo,
    tracks: Vec<ReplayTrack>,
}

impl ReplayStore {
    /// Keeps `tracks` as the replay waiting, in place of any other.
    pub fn put(&mut self, tracks: Vec<ReplayTrack>, saved_at_ms: u64) -> ReplayInfo {
        self.next_id = self.next_id.saturating_add(1);
        let info = ReplayInfo {
            id: self.next_id,
            saved_at_ms,
            tracks: tracks
                .iter()
                .map(|track| ReplayTrackInfo {
                    lane: track.lane.clone(),
                    label: track.label.clone(),
                    file_name: track.file_name.clone(),
                    seconds: seconds_of(track.frames),
                    bytes: track.bytes.len(),
                })
                .collect(),
        };
        self.pending = Some(Pending {
            info: info.clone(),
            tracks,
        });
        info
    }

    /// The replay waiting, if any.
    pub fn pending(&self) -> Option<ReplayInfo> {
        self.pending.as_ref().map(|pending| pending.info.clone())
    }

    /// The file `index` of replay `id`, while it waits.
    pub fn track(&self, id: u64, index: usize) -> Option<&[u8]> {
        let pending = self.pending.as_ref().filter(|p| p.info.id == id)?;
        pending
            .tracks
            .get(index)
            .map(|track| track.bytes.as_slice())
    }

    /// Forgets the replay waiting, whatever its id: the recorder was
    /// turned off.
    pub fn clear(&mut self) {
        self.pending = None;
        self.clears = self.clears.wrapping_add(1);
    }

    /// Times the store was cleared: a save begun before a clear is not
    /// kept after it.
    pub fn clears(&self) -> u64 {
        self.clears
    }

    /// Forgets replay `id`; `false` when another one waits (or none).
    pub fn discard(&mut self, id: u64) -> bool {
        if self.pending.as_ref().is_some_and(|p| p.info.id == id) {
            self.pending = None;
            true
        } else {
            false
        }
    }
}

fn seconds_of(frames: usize) -> f64 {
    frames as f64 / f64::from(SAMPLE_RATE)
}

#[cfg(test)]
mod tests {
    use lc_recorder::Lane;

    use super::*;

    #[test]
    fn a_save_the_shortcut_could_not_make_tells_its_code() {
        for error in [
            ReplayError::Disabled,
            ReplayError::Unavailable,
            ReplayError::NothingHeard,
            ReplayError::Encoding,
        ] {
            assert_eq!(
                serde_json::to_value(SaveFailed::from(error)).unwrap(),
                serde_json::json!({ "code": error.code() })
            );
        }
    }

    fn track(lane: usize, label: &str, channels: usize, seconds: f64) -> Track {
        let frames = (seconds * f64::from(SAMPLE_RATE)) as usize;
        let samples = (0..frames * channels)
            .map(|i| ((i % 200) as i16 - 100) * 50)
            .collect();
        Track {
            lane: Lane::from_index(lane).unwrap(),
            label: label.to_owned(),
            channels,
            samples,
        }
    }

    #[test]
    fn every_lane_holding_sound_becomes_a_flac_file() {
        let tracks = vec![
            track(0, "Micro", 1, 0.5),
            track(1, "Soundboard", 2, 0.5),
            track(4, "Discord", 2, 0.25),
        ];
        let encoded = encode_tracks(&tracks).unwrap();
        assert_eq!(encoded.len(), 3);
        let names: Vec<_> = encoded.iter().map(|t| t.file_name.as_str()).collect();
        assert_eq!(
            names,
            ["A1-Micro.flac", "A2-Soundboard.flac", "A5-Discord.flac"]
        );
        let labels: Vec<_> = encoded.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["Micro", "Soundboard", "Discord"]);
        let lanes: Vec<_> = encoded.iter().map(|t| t.lane.as_str()).collect();
        assert_eq!(lanes, ["A1", "A2", "A5"]);
        assert_eq!(encoded[2].frames, 12_000);
        for (file, source) in encoded.iter().zip(&tracks) {
            // Each file plays back its own lane, with its own channels.
            let (rate, channels, samples) = decoded(&file.bytes);
            assert_eq!((rate, channels), (SAMPLE_RATE, source.channels));
            assert_eq!(samples, source.samples, "{}", file.file_name);
        }
    }

    /// The sample rate, channels and interleaved samples of a FLAC file.
    fn decoded(bytes: &[u8]) -> (u32, usize, Vec<i16>) {
        let mut reader = claxon::FlacReader::new(bytes).unwrap();
        let info = reader.streaminfo();
        let channels = info.channels as usize;
        let mut samples = Vec::new();
        let mut blocks = reader.blocks();
        let mut buffer = Vec::new();
        while let Some(block) = blocks.read_next_or_eof(buffer).unwrap() {
            for frame in 0..block.duration() {
                for channel in 0..block.channels() {
                    samples.push(i16::try_from(block.sample(channel, frame)).unwrap());
                }
            }
            buffer = block.into_buffer();
        }
        (info.sample_rate, channels, samples)
    }

    #[test]
    fn a_replay_with_no_sound_is_refused() {
        assert_eq!(encode_tracks(&[]), Err(ReplayError::NothingHeard));
    }

    #[test]
    fn file_names_keep_only_safe_characters() {
        assert_eq!(file_name("A1", "Micro"), "A1-Micro.flac");
        assert_eq!(file_name("A3", "obs64"), "A3-obs64.flac");
        assert_eq!(file_name("A4", "Mon jeu_2-b"), "A4-Mon jeu_2-b.flac");
        assert_eq!(file_name("A5", "a/b\\c:d*e?.exe"), "A5-a_b_c_d_e__exe.flac");
        assert_eq!(file_name("A6", "Éditeur"), "A6-Éditeur.flac");
        assert_eq!(file_name("A7", "  "), "A7.flac");
        assert_eq!(file_name("A8", ""), "A8.flac");
        let long = "x".repeat(100);
        assert_eq!(
            file_name("A3", &long),
            format!("A3-{}.flac", "x".repeat(48))
        );
        assert_eq!(file_name("A3", " Jeu "), "A3-Jeu.flac");
        // Leading spaces do not count against the length kept.
        let padded = format!("    {}", "y".repeat(60));
        assert_eq!(
            file_name("A3", &padded),
            format!("A3-{}.flac", "y".repeat(48))
        );
    }

    #[test]
    fn error_codes_are_the_ones_the_board_knows() {
        let codes = [
            ReplayError::Disabled,
            ReplayError::Unavailable,
            ReplayError::NothingHeard,
            ReplayError::Encoding,
        ]
        .map(ReplayError::code);
        assert_eq!(
            codes,
            ["disabled", "unavailable", "nothing_heard", "encoding"]
        );
    }

    fn encoded(label: &str, bytes: &[u8]) -> ReplayTrack {
        ReplayTrack {
            lane: "A3".to_owned(),
            label: label.to_owned(),
            file_name: format!("A3-{label}.flac"),
            frames: 24_000,
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn the_board_reads_the_waiting_replay_by_id_and_index() {
        let mut store = ReplayStore::default();
        assert_eq!(store.pending(), None);
        let info = store.put(
            vec![encoded("Jeu", b"one"), encoded("Discord", b"three")],
            1_700_000_000_000,
        );
        assert_eq!(info.saved_at_ms, 1_700_000_000_000);
        assert_eq!(
            info.tracks,
            vec![
                ReplayTrackInfo {
                    lane: "A3".to_owned(),
                    label: "Jeu".to_owned(),
                    file_name: "A3-Jeu.flac".to_owned(),
                    seconds: 0.5,
                    bytes: 3,
                },
                ReplayTrackInfo {
                    lane: "A3".to_owned(),
                    label: "Discord".to_owned(),
                    file_name: "A3-Discord.flac".to_owned(),
                    seconds: 0.5,
                    bytes: 5,
                },
            ]
        );
        assert_eq!(store.pending(), Some(info.clone()));
        assert_eq!(store.track(info.id, 0), Some(&b"one"[..]));
        assert_eq!(store.track(info.id, 1), Some(&b"three"[..]));
        assert_eq!(store.track(info.id, 2), None);
        assert_eq!(store.track(info.id + 1, 0), None);
        // Reading does not consume: the board may read again after a reload.
        assert_eq!(store.track(info.id, 0), Some(&b"one"[..]));
    }

    #[test]
    fn a_new_replay_replaces_the_one_waiting() {
        let mut store = ReplayStore::default();
        let first = store.put(vec![encoded("Jeu", b"1")], 10);
        let second = store.put(vec![encoded("Jeu", b"2")], 20);
        assert_ne!(first.id, second.id);
        assert_eq!(store.track(first.id, 0), None);
        assert_eq!(store.track(second.id, 0), Some(&b"2"[..]));
        // The old id cannot discard the new replay.
        assert!(!store.discard(first.id));
        assert_eq!(store.pending(), Some(second.clone()));
        assert!(store.discard(second.id));
        assert_eq!(store.pending(), None);
        assert_eq!(store.track(second.id, 0), None);
        assert!(!store.discard(second.id));
        // Ids never come back, even once nothing waits.
        let third = store.put(vec![encoded("Jeu", b"3")], 30);
        assert!(third.id > second.id && second.id > first.id);
        assert!(first.id > 0);
    }

    #[test]
    fn clearing_forgets_the_replay_waiting_and_is_counted() {
        let mut store = ReplayStore::default();
        assert_eq!(store.clears(), 0);
        let first = store.put(vec![encoded("Jeu", b"1")], 10);
        store.clear();
        assert_eq!(store.pending(), None);
        assert_eq!(store.track(first.id, 0), None);
        assert!(!store.discard(first.id));
        assert_eq!(store.clears(), 1);
        store.clear();
        assert_eq!(store.clears(), 2);
        // Ids keep growing after a clear.
        let second = store.put(vec![encoded("Jeu", b"2")], 20);
        assert!(second.id > first.id);
        assert_eq!(store.track(second.id, 0), Some(&b"2"[..]));
    }

    #[test]
    fn the_board_receives_camel_case_fields() {
        let mut store = ReplayStore::default();
        let info = store.put(vec![encoded("Jeu", b"abc")], 42);
        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["savedAtMs"], 42);
        assert_eq!(value["tracks"][0]["fileName"], "A3-Jeu.flac");
        assert_eq!(value["tracks"][0]["seconds"], 0.5);
        assert_eq!(value["tracks"][0]["bytes"], 3);
        assert_eq!(value["tracks"][0]["lane"], "A3");
        assert_eq!(value["tracks"][0]["label"], "Jeu");
    }
}
