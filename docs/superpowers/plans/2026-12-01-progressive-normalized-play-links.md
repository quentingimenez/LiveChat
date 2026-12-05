# Progressive Normalized Play — Plan 1: Links Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every video or audio link the server accepts (YouTube, TikTok, X/Twitter video, direct
media, other yt-dlp sites) plays on the overlays from a loudness-normalized fragmented MP4 written
while the source is still arriving, with seeking kept during that first playback.

**Architecture:** `lc-media` gains four building blocks: a growing file readable while written
(`growing`), a live loudness meter and the gain decision (`loudness_live`), the fragmented
normalized output (`fragmented`) and the source acquisition (`acquire`). `lc-server` composes them
into a `NormalizingSource` that replaces today's raw `ProgressiveStream` behind the existing
`ProgressiveRegistry`; the media route serves it, and a `startCs` query restarts the output at a
position for seeks. The overlay reloads its element with `startCs` when a seek goes beyond what
is playable.

**Tech Stack:** Rust (tokio, axum, reqwest), ffmpeg 5.1 / ffprobe, yt-dlp, vanilla JS overlay
(node:test).

**Spec:** `docs/superpowers/specs/2026-12-01-progressive-normalized-play-design.md`

**Scope:** links only. Uploads (spec section 4.4) are **Plan 2**, written after this one merges;
this plan's `AcquirePlan::Growing` is the entry point Plan 2 will use.

## Global Constraints

- Loudness target: `config.video.loudnorm` (`-18` LUFS, TP `-1.5` dBTP); the gain and limiter
  come from `transcode::level_for` (filter `volume={gain}dB,alimiter=limit={limit}:level=false:latency=true`).
- Live measurement uses `ebur128=peak=sample:framelog=verbose` with `-loglevel verbose` (true
  peak is too slow: 5.1 s vs 2.0 s on 10 min of audio).
- Gain policy (spec 4.3): measurement budget **4 s** from the first received byte; estimate only
  with at least **20 s** of measured audio (or the whole track if shorter); an estimated gain
  never boosts more than **+6 dB**; cuts are never capped.
- Split sources (YouTube and sites whose audio is a separate track) always wait for the whole
  audio track (exact gain): the audio track is small and downloaded on its own. Estimation applies
  to single-file sources only.
- Output: fragmented MP4 `-movflags empty_moov+default_base_moof -frag_duration 500000` written to
  ffmpeg's stdout; audio AAC `192k` (`transcode::AUDIO_BITRATE`); audio-only sources produce MP3
  (`libmp3lame`, `transcode::AUDIO_MIME`).
- Video is copied only when `transcode::video_stream_is_normalized` would accept it (H.264,
  yuv420p, height ≤ `config.video.max_height`); otherwise encoded with `resolve_video_encoder`
  (NVENC when available).
- yt-dlp: always `--` before the URL; reuse `config.tools.ytdlp_concurrent_fragments`; never an
  unranged single GET for YouTube.
- All HTTP fetches go through `lc_media::http::send_guarded` (SSRF guard) with the size cap
  `config.download.max_size_bytes`.
- Concurrency (spec 4.7): new config `MEDIA_PROGRESSIVE_MAX_PIPELINES` (default 6) and
  `MEDIA_PROGRESSIVE_MAX_NVENC` (default 3), separate from `MEDIA_MAX_CONCURRENT_INGESTIONS`;
  no free slot → fall back to the full ingestion.
- No backward compatibility: the raw `ProgressiveStream` path is removed, not kept beside.
- Tests needing ffmpeg/ffprobe are `#[ignore = "nécessite ffmpeg/ffprobe installés"]` and each
  one is added to `scripts/release/ignored-nightly-tests.json` with category `local`; they run on
  every PR touching media code in the `media-ffmpeg` workflow (Task 0), with production's ffmpeg
  (Debian bookworm, 5.1). Tests touching the internet use category `network` and stay nightly.
  Orchestration logic is tested without ffmpeg (fakes) in the normal `test` job.
- Repo rules: code, comments and commit messages in English; Conventional Commits; no
  `Co-Authored-By`; verification command `cargo xtask verify`; overlay JS tests
  `node --test apps/lc-overlay/dev/tests/*.test.mjs`; test first, sabotage each new test, mutation
  of the diff before "done" (`cargo mutants --in-diff`, scratch copy, `-j 3`).

## Review Focus

1. **The source fails or stalls after the play was dispatched** (CDN cut, yt-dlp exits non-zero
   mid-video): the board item is removed / the job fails exactly as today, and no reader hangs
   forever. Test in Task 7 (`a_source_failing_after_dispatch_fails_the_stream`).
2. **A media with no audio track, or silence**: no measurement wait, `AudioLevel::Keep`, video
   still streamed. Tests in Task 2 (`silence_keeps_the_level`) and Task 7
   (`a_video_without_audio_starts_without_measuring`).
3. **A direct MP4 with `moov` at the end that is long**: the meter cannot read it from a pipe; the
   progressive start fails and the full ingestion runs (not slower than today). Test in Task 7
   (`an_unreadable_single_source_falls_back`).
4. **Two overlays of different guilds start the same link at once**: one acquisition, both
   joined, both served the same bytes. Existing `Joined` tests adapted in Task 8.
5. **A seek request while the window at that position is still being produced, and a `startCs`
   past the media's end**: the reader waits for bytes; a position ≥ duration is answered `416`.
   Tests in Task 9.

---

### Task 0: PR job running the ffmpeg tests with production's ffmpeg

Today the `local` ignored tests (real ffmpeg, no internet) only run nightly, on `ubuntu-latest`
whose ffmpeg is 6.1 while production runs Debian bookworm's 5.1 (`deploy/server.Dockerfile`,
`DEBIAN_RELEASE`). This feature lives in ffmpeg's real behaviour, so those tests must gate PRs,
on the same ffmpeg as production. `ci-gate` already waits for every check run created on the PR,
so a path-filtered workflow gates the merge without touching branch protection.

**Files:**
- Create: `.github/workflows/media-ffmpeg.yml`
- Modify: `scripts/release/tests/IgnoredNightly.Tests.ps1` only if it must learn the new workflow

**Interfaces:**
- Produces: check `media-ffmpeg / local ffmpeg tests` on PRs and pushes to `main` touching
  `crates/lc-media/**`, `apps/lc-server/src/media/**`, `apps/lc-server/src/http/overlay/media*.rs`,
  `apps/lc-server/src/http/overlay/ingestion*.rs`, `Cargo.lock`, `deploy/server.Dockerfile`,
  `scripts/release/ignored-nightly-tests.json`, the workflow itself.

- [ ] **Step 1: Write the workflow:** job in `container: rust:bookworm` (the repo's
  `rust-toolchain.toml` pins the toolchain), actions pinned by SHA like `rust.yml`; steps:
  checkout; `apt-get install -y --no-install-recommends ffmpeg jq pkg-config libfontconfig1-dev`;
  **assert the version**: `ffmpeg -version | head -n1 | grep -E '^ffmpeg version 5\.1'` (fails
  loudly if Debian or the Dockerfile moves, so the job is updated with production);
  `Swatinem/rust-cache`; nextest `0.9.151` (same pin as `verification-nightly.yml`); build the
  filter from the `local` entries: `jq -r '[.tests[] | select(.category=="local") | "test(=\(.filter))"] | join(" or ")' scripts/release/ignored-nightly-tests.json`;
  `cargo nextest run -p lc-media -p lc-server --locked --run-ignored only -E "$FILTER"`;
  `LC_ADMIN_WEB_BUILD: "0"` like the nightly job. `concurrency` cancels superseded runs.
- [ ] **Step 2: Check it locally** in Docker: `docker run --rm -v "${PWD}:/w" -w /w rust:bookworm sh -c "apt-get update && apt-get install -y ffmpeg && ffmpeg -version | head -n1"` — expected: `ffmpeg version 5.1.x`.
- [ ] **Step 3: Sabotage:** in a throwaway commit on the PR, break one existing `local` test's
  ffmpeg argument (e.g. `loudness_args` filter name); confirm the job fails and `ci-gate` stays
  red; revert.
- [ ] **Step 4: Commit** `ci(media): run the ffmpeg tests on media PRs with production's ffmpeg`

### Task 1: Growing file

Extract the "spool readable while written" mechanism of `crates/lc-media/src/stream.rs`
(`Inner`, `StreamState`, `read_at`, `finish`, `abort`, flush-before-publish) into a reusable type.

**Files:**
- Create: `crates/lc-media/src/growing.rs`
- Modify: `crates/lc-media/src/lib.rs` (add `pub mod growing;`)

**Interfaces:**
- Produces:
  - `pub fn growing_file(path: PathBuf) -> MediaResult<(GrowingWriter, GrowingFile)>` (creates the
    file).
  - `GrowingWriter`: `async fn append(&mut self, bytes: &[u8]) -> MediaResult<()>` (writes,
    flushes, then publishes the new length), `fn complete(self)`, `fn fail(self, error: MediaError)`.
    Dropping a writer without `complete` fails the file with `DownloadFailed`.
  - `GrowingFile` (`Clone`, `Arc` inside): `fn path(&self) -> &Path`, `fn received(&self) -> u64`,
    `fn is_finished(&self) -> bool`, `async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>>`
    (same contract as `ProgressiveStream::read_at`), `async fn wait_finished(&self) -> MediaResult<u64>`,
    `async fn wait_for(&self, bytes: u64) -> MediaResult<()>`, `fn abort(&self)` (removes the file).
  - `GrowingFile::reader(&self, start: u64) -> impl AsyncRead + Send + Unpin` — sequential reader
    that waits for bytes and ends at the finished length (used to feed ffmpeg's stdin).

- [ ] **Step 1: Write the failing tests** in `growing.rs` `mod tests`:
  `read_at_waits_for_appended_bytes`, `read_at_after_complete_returns_empty_at_end`,
  `failed_file_returns_its_error_past_received_bytes`, `dropped_writer_fails_the_file`,
  `abort_wakes_readers_with_empty_and_removes_the_file`,
  `reader_streams_every_byte_then_ends` (append `[1,2,3]`, `[4]`, complete → reader yields
  `[1,2,3,4]` then EOF), `append_flushes_before_publishing` (port the `DeferredSpoolWriter` test
  from `stream.rs`).
- [ ] **Step 2: Run** `cargo nextest run -p lc-media growing` — expected: compile failure.
- [ ] **Step 3: Implement** `growing.rs` by moving the logic from `stream.rs` (watch channel,
  `OnceLock` failure, aborted flag). `stream.rs` keeps working on top of it for now (it is
  removed in Task 11): make `ProgressiveStream` hold a `GrowingFile` + writer instead of `Inner`.
- [ ] **Step 4: Run** `cargo nextest run -p lc-media growing stream` — expected: all pass.
- [ ] **Step 5: Sabotage** — publish the length before `flush` in `append`; confirm
  `append_flushes_before_publishing` fails; restore.
- [ ] **Step 6: Commit** `refactor(media): extract a growing file readable while written`

### Task 2: Live loudness parsing and gain decision (pure)

**Files:**
- Create: `crates/lc-media/src/loudness_live.rs`
- Modify: `crates/lc-media/src/lib.rs`, `crates/lc-media/tests/properties.rs`

**Interfaces:**
- Consumes: `transcode::{AudioLevel, Loudness, level_for}`, `config::LoudnormTargets`.
- Produces:
  - `pub struct FrameReading { pub t_sec: f64, pub integrated_lufs: f64, pub sample_peak_dbfs: Option<f64> }`
  - `pub fn parse_frame_line(line: &str) -> Option<FrameReading>` — reads one verbose `ebur128`
    frame line (`... t: 12.3  TARGET:-23 LUFS  M: -19.1 S: -18.7  I: -18.9 LUFS  LRA: 3.1 LU  SPK: -2.1 -2.4 dBFS ...`).
  - `pub struct LoudnessProgress { pub measured_sec: f64, pub integrated_lufs: Option<f64>, pub sample_peak_dbfs: Option<f64>, pub complete: bool, pub failed: bool }`
  - `pub struct GainPolicy { pub budget: Duration, pub min_estimate_sec: f64, pub max_estimated_boost_db: f64 }`
    with `GainPolicy::DEFAULT` = 4 s, 20.0, 6.0.
  - `pub enum GainDecision { Wait, Exact(AudioLevel), Estimated(AudioLevel), Unmeasurable }`
  - `pub fn decide_gain(progress: &LoudnessProgress, elapsed: Duration, track_sec: Option<f64>, split: bool, policy: &GainPolicy, targets: &LoudnormTargets) -> GainDecision`

Decision rules (the algorithm the tests pin):
1. `failed` → `Unmeasurable` (caller falls back to the full ingestion).
2. `complete` → `Exact(level_for(Loudness { integrated_lufs, true_peak_dbtp: sample_peak }, targets))`
   (`integrated_lufs: None` → `Exact(AudioLevel::Keep)`).
3. `split` → `Wait` until complete.
4. `elapsed < budget` → `Wait`.
5. `measured_sec >= min(policy.min_estimate_sec, track_sec.unwrap_or(f64::INFINITY))` →
   `Estimated(level)` where a `Gain { gain_db, .. }` above `max_estimated_boost_db` is clamped to it.
6. Otherwise `Wait`.

- [ ] **Step 1: Write the failing tests** (unit, in the module):
  - `parses_a_verbose_frame_line` — the line above gives `t_sec 12.3`, `integrated_lufs -18.9`,
    `sample_peak_dbfs Some(-2.1)` (the loudest channel).
  - `ignores_summary_and_unrelated_lines` — `"  I:  -18.7 LUFS"`, `""`, `"frame=  10 fps"` → `None`.
  - `complete_measurement_is_exact` — I = -24 → `Exact(Gain { gain_db: 6.0, .. })`.
  - `split_source_waits_for_the_whole_track` — `split = true`, elapsed 10 s, 60 s measured,
    not complete → `Wait`.
  - `single_source_waits_within_the_budget` — elapsed 3.9 s, 60 s measured → `Wait`.
  - `estimates_after_the_budget_with_enough_audio` — elapsed 4 s, 20 s measured, I = -21 →
    `Estimated(Gain { gain_db: 3.0, .. })`.
  - `keeps_waiting_without_enough_audio` — elapsed 30 s, 19.9 s measured, track 600 s → `Wait`.
  - `a_short_track_is_estimated_on_what_exists` — track 12 s, 12 s measured, elapsed 4 s → `Estimated`.
  - `estimated_boost_is_capped_at_six_db` — I = -40 → `Estimated(Gain { gain_db: 6.0, .. })`.
  - `estimated_cut_is_not_capped` — I = -2 → `Estimated(Gain { gain_db: -16.0, .. })`.
  - `silence_keeps_the_level` — complete, I = -70 → `Exact(Keep)`.
  - `failed_measurement_is_unmeasurable`.
- [ ] **Step 2: Property tests** in `crates/lc-media/tests/properties.rs`, module `loudness_live`:
  `parse_frame_line_never_panics` (any `String`), `decided_estimated_gain_never_exceeds_cap`
  (any finite I in -100..20, any measured ≥ 20 → if `Estimated(Gain{gain_db,..})` then
  `gain_db <= 6.0`).
- [ ] **Step 3: Run** `cargo nextest run -p lc-media loudness_live` — expected: compile failure.
- [ ] **Step 4: Implement** `loudness_live.rs`.
- [ ] **Step 5: Run** the tests — expected: pass.
- [ ] **Step 6: Sabotage** — remove the clamp; confirm the two cap tests fail; restore.
- [ ] **Step 7: Commit** `feat(media): decide the progressive gain from a live loudness reading`

### Task 3: Live loudness meter (process)

**Files:**
- Modify: `crates/lc-media/src/loudness_live.rs`
- Test: same module (`#[ignore]` ffmpeg test) + `scripts/release/ignored-nightly-tests.json`

**Interfaces:**
- Consumes: `GrowingFile` (Task 1), `parse_frame_line` (Task 2), `process` helpers.
- Produces:
  - `pub fn meter_args() -> Vec<String>` = `-hide_banner -nostats -loglevel verbose -i pipe:0 -map 0:a:0 -af ebur128=peak=sample:framelog=verbose -f null -`
  - `pub struct LoudnessMeter` with `pub fn spawn(config: &MediaConfig, input: GrowingFile) -> MediaResult<LoudnessMeter>`,
    `pub fn progress(&self) -> watch::Receiver<LoudnessProgress>`, `pub fn abort(&self)`.
    It pipes `input.reader(0)` into ffmpeg's stdin, parses stderr line by line into
    `LoudnessProgress` (`measured_sec` = last `t_sec`), and on exit sets `complete` (exit 0 and
    the input finished) or `failed`; the final summary `I:` overrides the last frame value.

- [ ] **Step 1: Write the failing tests:** `meter_args_read_stdin_and_sample_peak` (unit, asserts
  the exact vector above); `#[ignore]` `measures_a_generated_tone_while_it_is_written` — generate
  a 30 s 1 kHz sine at -24 LUFS (`ffmpeg -f lavfi -i sine=... -af volume=... out.m4a`), append it
  to a growing file in 64 KiB chunks with 10 ms pauses, assert that `progress` reports
  `measured_sec > 0` before the writer completes, and ends `complete` with
  `integrated_lufs` within ±0.5 of the measured reference (`transcode::parse_loudness` on the
  same file).
- [ ] **Step 2: Run** — expected: compile failure.
- [ ] **Step 3: Implement** `LoudnessMeter`.
- [ ] **Step 4: Run** `cargo nextest run -p lc-media loudness_live --run-ignored all` — expected: pass.
- [ ] **Step 5: Register** the ignored test in `scripts/release/ignored-nightly-tests.json` (category `local`).
- [ ] **Step 6: Sabotage** — never set `complete`; confirm the ignored test fails; restore.
- [ ] **Step 7: Commit** `feat(media): measure loudness while the source arrives`

### Task 4: Fragmented normalized output

**Files:**
- Create: `crates/lc-media/src/fragmented.rs`
- Modify: `crates/lc-media/src/lib.rs`, `crates/lc-media/src/transcode.rs` (make
  `video_stream_is_normalized` and `push_audio_level` `pub(crate)`)

**Interfaces:**
- Consumes: `GrowingFile`/`GrowingWriter` (Task 1), `AudioLevel`, `resolve_video_encoder`, `ProbeInfo`.
- Produces:
  - `pub enum OutputInputs { Single { from: InputFeed }, Split { video: InputFeed, audio: PathBuf } }`
    where `pub enum InputFeed { Stdin(GrowingFile), File(PathBuf) }` (at most one `Stdin`).
  - `pub enum VideoTreatment { Copy, Encode { encoder: String, preset: String }, NoVideo }`
  - `pub struct FragmentedJob { pub inputs: OutputInputs, pub start_cs: u64, pub video: VideoTreatment, pub level: AudioLevel }`
  - `pub fn plan_video_treatment(probed: &ProbeInfo, config: &MediaConfig, nvenc_available: bool) -> VideoTreatment`
  - `pub fn build_fragmented_args(job: &FragmentedJob) -> Vec<String>` — output always `pipe:1`;
    `start_cs > 0` adds `-ss <sec>` **before** a `File` input and **after** a `Stdin` input;
    MP3 (`-f mp3 -c:a libmp3lame -b:a 192k`) when `video == NoVideo`, else fMP4 per Global Constraints.
  - `pub struct FragmentedOutput` with `pub fn spawn(config: &MediaConfig, job: FragmentedJob, out: GrowingWriter) -> MediaResult<FragmentedOutput>`,
    `pub async fn first_fragment(&self) -> MediaResult<()>` (resolves once the output holds a
    `moof` box, or ≥ 64 KiB for MP3), `pub fn abort(&self)`.

- [ ] **Step 1: Write the failing unit tests:** `copy_split_args_map_video_and_gained_audio`
  (asserts `-map 0:v:0 -map 1:a:0 -c:v copy`, the `volume=…,alimiter=…` filter, `-c:a aac -b:a 192k`,
  `-movflags empty_moov+default_base_moof`, `-frag_duration 500000`, `-f mp4 pipe:1`),
  `file_seek_goes_before_the_input`, `stdin_seek_goes_after_the_input`,
  `audio_only_outputs_mp3`, `hevc_is_encoded_and_h264_is_copied` (`plan_video_treatment`),
  `keep_level_adds_no_audio_filter`.
- [ ] **Step 2: Write the failing `#[ignore]` test** `writes_a_playable_fragment_before_the_end`:
  generate a 20 s `testsrc2`+`sine` H.264/AAC MP4, run a `Single{Stdin}` copy job with
  `Gain{gain_db: 6.0, ..}`, assert `first_fragment()` resolves while the input writer is not yet
  complete (feed it slowly), and that ffprobe of the finished output reports h264 + aac and a
  duration within 0.2 s of 20 s.
- [ ] **Step 3: Run** — expected: compile failure.
- [ ] **Step 4: Implement** `fragmented.rs` (stdout pumped into the `GrowingWriter`; `moof` detected
  by scanning box headers of the written bytes).
- [ ] **Step 5: Run** `cargo nextest run -p lc-media fragmented --run-ignored all` — expected: pass.
- [ ] **Step 6: Register** the ignored test (category `local`). **Sabotage:** drop
  `-frag_duration`; confirm the first-fragment test fails (no fragment before the end); restore.
- [ ] **Step 7: Commit** `feat(media): write a normalized fragmented MP4 while the source arrives`

### Task 5: TikTok resolver prefers an H.264 variant

User's decision (2026-12-02): an H.264 variant within `config.video.max_height` (height, also for
vertical videos) comes first so the video is copied. Real pages (checked 2026-12-02) carry
`bitrateInfo[]` entries `{ "GearName", "Bitrate", "CodecType": "h264" | "h265_hvc1", "PlayAddr": { "Width", "Height", "UrlList": [...] } }`;
H.264 stops at 1024 tall, 1920 tall is HEVC only (it would be scaled to 1080 and re-encoded).
Superseded on 2026-12-03: the limit applies to the short side for H.264 (see spec §4.5).

**Files:**
- Modify: `crates/lc-media/src/resolve/tiktok.rs` (`collect_video_urls`, `collect_play_addrs`,
  `MediaCandidate`, the ordering before `truncate(8)`)
- Test: `crates/lc-media/src/resolve/tiktok.rs` tests, `crates/lc-media/tests/fixtures/tiktok_video.html`

**Interfaces:**
- Produces: `MediaCandidate` gains `codec: Option<String>` (from `CodecType`) and
  `height: Option<i64>` (from `PlayAddr.Height`). `page.video_candidates` order:
  1. H.264 with a known height ≤ max height, highest first;
  2. other codecs with a known height ≤ max height, highest first;
  3. candidates with an unknown height (e.g. bare `playAddr`), in their current order;
  4. candidates above the max height, lowest first.
  Ties keep the current order. `downloadAddr` stays excluded. The max height reaches the ordering
  from the call site that has `MediaConfig` (`None` = no limit).

- [ ] **Step 1: Write the failing tests:** `prefers_h264_within_the_max_height`
  (max 1080; `bitrateInfo` `[{CodecType:"h265_hvc1", PlayAddr:{UrlList:["…/hevc1080.mp4"],Height:1920}}, {CodecType:"h265_hvc1", PlayAddr:{UrlList:["…/hevc540.mp4"],Height:1024}}, {CodecType:"h264", PlayAddr:{UrlList:["…/avc540.mp4"],Height:1024}}]`
  plus a `playAddr` → order `avc540, hevc540, <playAddr>, hevc1080`);
  `without_a_limit_h264_still_comes_first` (same payload, max `None` → order
  `avc540, hevc1080, hevc540, <playAddr>`);
  keep `parses_video_page_payload` and the watermark exclusion passing.
- [ ] **Step 2: Run** `cargo nextest run -p lc-media tiktok` — expected: FAIL.
- [ ] **Step 3: Implement** the ordering.
- [ ] **Step 4: Run** — expected: pass. **Sabotage:** put other codecs before H.264; confirm the
  first test fails; restore.
- [ ] **Step 5: Commit** `feat(tiktok): prefer an h264 variant so the video can be copied`

### Task 6: Source acquisition

**Files:**
- Create: `crates/lc-media/src/acquire.rs`
- Modify: `crates/lc-media/src/download.rs` (extract the common yt-dlp prefix of
  `build_ytdlp_args` into `fn ytdlp_common_args(config, format, options) -> Vec<String>`),
  `crates/lc-media/src/lib.rs`, `crates/lc-media/src/config.rs`

**Interfaces:**
- Consumes: `MediaSource`, `SourceKind`, `ResolvedMedia`, `tiktok::fetch_tiktok_page`,
  `tiktok::media_headers`, `twitter::tweet_video_variants`, `http::send_guarded`, Task 1.
- Produces:
  - Config: `ToolsConfig.ytdlp_progressive_video_format` (default
    `bv*[vcodec^=avc1][height<=1080][ext=mp4]/bv*[height<=1080]`) and
    `ytdlp_progressive_audio_format` (default `ba[ext=m4a]/ba`), env
    `MEDIA_YTDLP_PROGRESSIVE_VIDEO_FORMAT` / `MEDIA_YTDLP_PROGRESSIVE_AUDIO_FORMAT`.
  - `pub enum AcquirePlan { Split { url: String }, Http { url: String, headers: Vec<(String, String)> }, YtdlpSingle { url: String }, Growing(GrowingFile) }`
  - `pub async fn plan_acquisition(source: &MediaSource, resolved: Option<&ResolvedMedia>, config: &MediaConfig) -> MediaResult<AcquirePlan>`:
    YouTube → `Split`; TikTok video page → `Http` (first candidate, with its headers); Twitter with
    a video variant → `Http` (best mp4 variant); `DirectMedia` → `Http`; other pages that
    `web::allows_ytdlp_fallback` → `YtdlpSingle`; everything else (images, GIFs, Tenor, tweet
    cards without video, TikTok carousels/comments, music pages) →
    `Err(MediaErrorCode::UnsupportedSource)` (caller falls back).
  - `pub fn build_ytdlp_stream_args(config: &MediaConfig, url: &str, format: &str) -> Vec<String>`
    (common prefix + `-o -` + `--` + url; no `--merge-output-format`).
  - `pub struct Acquired { pub main: GrowingFile, pub audio: Option<GrowingFile>, pub title: Option<String> }`
  - `pub async fn start_acquisition(plan: AcquirePlan, config: &MediaConfig, dir: &Path) -> MediaResult<Acquired>` —
    `Split` spawns two yt-dlp stdout processes at once (video → `main`, audio → `audio`); `Http`
    pumps the guarded response; `YtdlpSingle` one yt-dlp stdout process with `-f b`; `Growing`
    passes through. Returns once every process has started (not finished).

- [ ] **Step 1: Write the failing tests:** `youtube_is_acquired_as_two_tracks`,
  `direct_media_is_fetched_over_http`, `tiktok_video_uses_the_first_candidate_and_its_headers`
  (fake page data), `a_tweet_without_video_is_not_progressive`,
  `stream_args_write_to_stdout_after_the_terminator` (asserts `-o`,`-`,`--`,url are the last four
  and no `--merge-output-format`), `http_pump_appends_every_chunk_and_completes` (port the
  `ChunkSource` fake from `stream.rs`), `http_pump_fails_past_the_size_cap`.
- [ ] **Step 2: Run** — expected: compile failure.
- [ ] **Step 3: Implement** `acquire.rs` (move the `ChunkSource`/`pump` code from `stream.rs`,
  writing into a `GrowingWriter`).
- [ ] **Step 4: Run** `cargo nextest run -p lc-media acquire download` — expected: pass.
- [ ] **Step 5: Sabotage** — swap the two yt-dlp formats in `Split`; confirm
  `youtube_is_acquired_as_two_tracks` fails; restore.
- [ ] **Step 6: Commit** `feat(media): acquire a source into growing files`

### Task 7: Normalizing source (server orchestration)

**Files:**
- Create: `apps/lc-server/src/media/normalizing.rs`, `apps/lc-server/src/media/normalizing_tests.rs`
- Modify: `apps/lc-server/src/media/mod.rs`, `apps/lc-server/src/media/progressive.rs`
  (`ProgressiveSource` trait)

**Interfaces:**
- Consumes: Tasks 1–4 and 6.
- Produces:
  - `ProgressiveSource` changes: `head()` keeps `ProgressiveHead` (`total_bytes: None`,
    `duration_cs` from a probe of the acquired input or the resolver, `content_type` `video/mp4` or
    `audio/mpeg`); add `async fn window(&self, start_cs: u64) -> MediaResult<Arc<dyn ProgressiveSource>>`
    (a new output generation starting at `start_cs`, reusing the decided level) and
    `fn outcome(&self) -> Option<NormalizedOutcome>`.
  - `pub enum NormalizedOutcome { Exact { level: AudioLevel }, Estimated { level: AudioLevel } }`
  - `#[async_trait] pub trait MediaProcesses: Send + Sync` — `start_acquisition`, `spawn_meter`,
    `probe_growing(&GrowingFile) -> MediaResult<ProbeInfo>`, `spawn_fragmented`; real impl
    `FfmpegProcesses`, fake in tests (writes canned bytes, scripted progress).
  - `pub struct NormalizingSource` with
    `pub async fn open(processes: Arc<dyn MediaProcesses>, config: &MediaConfig, plan: AcquirePlan, spool_dir: &Path, policy: GainPolicy) -> MediaResult<Arc<NormalizingSource>>`:
    start acquisition → meter on `audio.unwrap_or(main)` → probe `main` → loop `decide_gain` on
    each progress change and every 100 ms (`tokio::time`) → spawn the output → return after
    `first_fragment()`. `Unmeasurable` or any error before the first fragment → `Err` (caller
    falls back). A media without audio skips the meter (`AudioLevel::Keep`).
  - Logs (`tracing::info!`): `progressive: first fragment` with `source_kind`, `elapsed_ms`,
    `decision` (`exact`/`estimated`), `gain_db`, `video` (`copy`/`encode`).

- [ ] **Step 1: Write the failing tests** (fakes, no ffmpeg, `tokio::time::pause`):
  `a_split_source_starts_once_the_audio_is_measured`,
  `a_single_source_is_estimated_after_four_seconds`,
  `a_video_without_audio_starts_without_measuring`,
  `an_unreadable_single_source_falls_back` (meter `failed` → `open` is `Err`),
  `a_source_failing_after_dispatch_fails_the_stream` (`read_at` past received returns the error,
  `finish` is `Err`), `a_window_restarts_the_output_at_its_position` (fake records `start_cs`
  and the same level), `abort_stops_every_process`.
- [ ] **Step 2: Run** `cargo nextest run -p lc-server normalizing` — expected: compile failure.
- [ ] **Step 3: Implement** `normalizing.rs` and `FfmpegProcesses`.
- [ ] **Step 4: Run** — expected: pass. **Sabotage:** start the output before the decision is
  `Exact` for split sources; confirm `a_split_source_starts_once_the_audio_is_measured` fails; restore.
- [ ] **Step 5: Commit** `feat(server): normalize a progressive source before its first fragment`

### Task 8: Registry, ingestion wiring, concurrency and finalization

**Files:**
- Modify: `apps/lc-server/src/media/progressive.rs`, `apps/lc-server/src/media/service.rs`
  (`finish_progressive` → `finalize_progressive`), `apps/lc-server/src/http/overlay/media_ingestion.rs`,
  `apps/lc-server/src/app.rs`, `crates/lc-media/src/config.rs` (limits), tests in
  `apps/lc-server/src/media/progressive_tests.rs`, `apps/lc-server/src/http/overlay/ingestion_tests.rs`,
  `apps/lc-server/src/http/overlay/media_progressive_tests.rs`

**Interfaces:**
- Consumes: Task 7.
- Produces:
  - `ProgressiveOpener::open(&self, config: &MediaConfig, source: &MediaSource, resolved: Option<&ResolvedMedia>, spool_dir: &Path) -> MediaResult<Arc<dyn ProgressiveSource>>`
    (real: `plan_acquisition` + `NormalizingSource::open`).
  - `ProgressiveLimits { pipelines: Arc<Semaphore>, nvenc: Arc<Semaphore> }` built from
    `MediaConfig.progressive_max_pipelines` / `progressive_max_nvenc`; `start` takes a pipeline
    permit with `try_acquire` (none → `stream_unavailable` → full ingestion); an `Encode` with
    NVENC also needs an NVENC permit, and without one the start fails and falls back to the full
    ingestion (never `libx264` for a first fragment: 3.5–4.5 s, spec 4.5). Permits live as long
    as the entry.
  - `MediaService::finalize_progressive(&self, asset_id: MediaAssetId, output: &Path, outcome: NormalizedOutcome, source_main: &Path, source_audio: Option<&Path>) -> MediaServiceResult<MediaAsset>`:
    `Exact` → `ffmpeg -i output -c copy -movflags +faststart final.mp4`; `Estimated` → measure the
    complete source (`transcode::measure_audio_level`) and remux video copied from `output` with
    the source audio at the exact level; then probe, cover, `ReadyAsset`, quota, `mark_ready` as
    `finish_progressive` does today. Logs `estimated_gain_db`, `exact_gain_db`, their difference.

- [ ] **Step 1: Adapt the existing registry tests** to the new opener signature (fake opener
  returning a fake `ProgressiveSource`); all of `Joined`, waiters, drain, stale spool cleanup,
  `mark_failed` keep their assertions.
- [ ] **Step 2: Write the failing tests:** `no_free_pipeline_falls_back_to_full_ingestion`,
  `nvenc_permits_bound_encoded_streams`, `permits_return_when_the_entry_retires`;
  `#[ignore]` `finalized_exact_output_is_faststart_and_ready` (moov before mdat in the final
  file); `#[ignore]` `finalized_estimated_output_reaches_the_exact_level` (source whose first 20 s
  are 12 dB quieter than the rest; final file measures within ±0.5 LU of -18).
- [ ] **Step 3: Run** `cargo nextest run -p lc-server progressive ingestion` — expected: FAIL.
- [ ] **Step 4: Implement**; wire `run_ingestion` (`media_ingestion.rs:201-239`) to pass the
  resolved source; `spawn_progressive_finish` calls `finalize_progressive`.
- [ ] **Step 5: Run** `cargo nextest run -p lc-server --run-ignored all -E 'test(progressive) or test(ingestion)'` — expected: pass.
- [ ] **Step 6: Register** the ignored tests; **Sabotage:** skip the audio re-render for
  `Estimated`; confirm the estimated finalization test fails; restore.
- [ ] **Step 7: Commit** `feat(server): play every link from a normalized progressive stream`

### Task 9: Media route windows (`startCs`) and play payload

**Files:**
- Modify: `apps/lc-server/src/http/overlay/media.rs` (`get_media`, `serve_progressive`,
  `SignedMediaQuery`), `crates/lc-protocol/src/lib.rs` (`MediaPayload`), the job → payload builder
  (`grep -rn "start_offset_cs:" apps/lc-server/src`), protocol contract tests
- Test: `apps/lc-server/src/http/overlay/media_progressive_tests.rs`

**Interfaces:**
- Produces:
  - `SignedMediaQuery.start_cs: Option<String>` (`startCs`, unsigned: it selects a position,
    not an access).
  - `MediaPayload.progressive_start_cs: Option<u64>` — present only when the play is served by a
    progressive source: the URL's media begins at that position (`= start_offset_cs.unwrap_or(0)`),
    and the URL already carries `startCs` when it is > 0.
  - Route: `startCs` present on an audio/video asset → serve `source.window(cs)` (progressive
    entry) or a window remuxed from the final file (`-ss` before `-i`, `-c copy`, fragmented) when
    the entry is gone; `cs >= duration_cs` → `416`; unparsable → `400`; absent → unchanged.

- [ ] **Step 1: Write the failing tests:** `start_cs_serves_a_window_from_the_progressive_source`
  (fake source records `window(1234)`), `start_cs_on_a_ready_asset_serves_a_remuxed_window`
  (`#[ignore]`, ffprobe first pts ≈ 12.34 s ±0.5), `start_cs_past_the_end_is_unsatisfiable`,
  `unparsable_start_cs_is_a_bad_request`, `signature_still_covers_asset_and_client_only`
  (a valid signature with any `startCs` passes, a bad signature with `startCs` fails),
  `play_payload_marks_a_progressive_media` (protocol round trip with and without the field).
- [ ] **Step 2: Run** — expected: FAIL. **Step 3: Implement.** **Step 4: Run** — expected: pass.
- [ ] **Step 5: Sabotage** — ignore `startCs` for progressive sources; confirm the first test
  fails; restore. Register the ignored test.
- [ ] **Step 6: Commit** `feat(server): serve a progressive media from any position`

### Task 10: Overlay seeks by reloading a window

**Files:**
- Create: `apps/lc-overlay/web/app/core/progressive-window.js`,
  `apps/lc-overlay/dev/tests/progressive-window.test.mjs`
- Modify: `apps/lc-overlay/web/overlay.js` (`onSeek`, play start),
  `apps/lc-overlay/web/dist/renderer/overlay/legacy-media-offset-utils.js` (start offset),
  every overlay place that reads `element.currentTime` to report a position
  (`grep -rn "currentTime" apps/lc-overlay/web/overlay.js apps/lc-overlay/web/dist/renderer/overlay`)

**Interfaces:**
- Consumes: `MediaPayload.progressiveStartCs` (Task 9).
- Produces (pure ES module):
  - `windowUrl(url, startCs)` → the URL with `startCs` set (replaced if present; `0` removes it).
  - `isPlayable(element, targetSec, baseSec)` → `true` when `targetSec - baseSec` lies inside one
    of `element.seekable`/`element.buffered` ranges.
  - `mediaPosition(element, baseSec)` → `baseSec + element.currentTime`.
  - Behaviour: a play with `progressiveStartCs` sets `baseSec = progressiveStartCs / 100` and does
    **not** apply the start offset again; a seek to `positionMs` on a progressive play either sets
    `currentTime = positionMs/1000 - baseSec` when playable, or reloads `src` with
    `windowUrl(url, round(positionMs/10))` and sets `baseSec` to it; positions reported back use
    `mediaPosition`.

- [ ] **Step 1: Write the failing tests** (`node:test`): `window_url_sets_and_replaces_start_cs`,
  `window_url_zero_removes_start_cs`, `a_target_inside_buffered_is_playable`,
  `a_target_past_buffered_needs_a_window`, `position_adds_the_window_base`.
- [ ] **Step 2: Run** `node --test apps/lc-overlay/dev/tests/progressive-window.test.mjs` — expected: FAIL.
- [ ] **Step 3: Implement** the module and wire `overlay.js` / the offset util.
- [ ] **Step 4: Run** `node --test apps/lc-overlay/dev/tests/*.test.mjs` — expected: pass.
- [ ] **Step 5: Check in the board mock** (`apps/lc-overlay/dev/board-mock.js`): a progressive play
  seeks past the buffered end and resumes from the new position. **Sabotage:** drop the base in
  `mediaPosition`; confirm the test fails; restore.
- [ ] **Step 6: Commit** `feat(overlay): seek a progressive media by reloading a window`

### Task 11: Remove the raw direct-MP4 stream

**Files:**
- Modify/delete: `crates/lc-media/src/stream.rs` (remove `ProgressiveStream`, `run_pump`,
  `read_mp4_head`, `is_streamable_mp4`; keep `parse_head` only if a caller remains, else remove it
  with `fuzz/fuzz_targets/mp4_head.rs`, its `fuzz/src/lib.rs` entry, `fuzz/Cargo.toml` bin and the
  `parse_head` properties), `apps/lc-server/src/media/progressive.rs` (`StreamOpener`), module docs
  of `progressive.rs` (lines 1–16) rewritten for the new behaviour.

- [ ] **Step 1:** `cargo build --workspace --all-targets` after the removal — expected: no
  remaining caller (fix any).
- [ ] **Step 2:** `cargo xtask verify` — expected: pass.
- [ ] **Step 3: Commit** `refactor(media): drop the raw direct-mp4 progressive stream`

### Task 12: Verification and latency check

- [ ] **Step 1:** `cargo xtask verify` and `node --test apps/lc-overlay/dev/tests/*.test.mjs` — expected: pass.
- [ ] **Step 2:** The `media-ffmpeg` check (Task 0) is green on the PR; also locally: `cargo nextest run -p lc-media -p lc-server --run-ignored only -E 'test(loudness_live) or test(fragmented) or test(progressive) or test(start_cs) or test(finalized)'` — expected: pass.
- [ ] **Step 3:** Mutation of the diff per the `verification-pipeline` skill (scratch copy,
  `cargo mutants --in-diff <diff> --test-tool nextest -j 3 --timeout 300`); kill or justify each
  survivor.
- [ ] **Step 4:** After a canary deploy (release skill), read the `progressive: first fragment`
  logs on the host for: a TikTok with an H.264 variant, a HEVC-only TikTok, YouTube `aqz-KE-bpKQ`
  and a non-popular 10-minute YouTube video, an X video. Expected: TikTok < 2 s (HEVC: a few
  tenths over accepted), YouTube ≤ 20 s. Report the numbers to the user; tune
  `MEDIA_PROGRESSIVE_MAX_PIPELINES` / `_NVENC` from the observed CPU/GPU load.
