# Progressive Normalized Play Design

**Date:** 2026-12-01 · **Status:** approved by the user on 2026-12-01
**Approach chosen by the user:** "A avec estimation (C)"

## 1. Intent

A media sent to the overlays (play-once) or added to the board must start playing quickly, and its
**first playback must already be loudness-normalized**. Normalization is not optional: the user
measured that waiting for it is most of today's delay, and that the current progressive play is
not acceptable for two reasons:

1. it plays the raw bytes, so the first playback is **not normalized**;
2. it only works for direct MP4 links (`moov` before `mdat`), not for YouTube, TikTok, other
   yt-dlp sites or uploaded files.

The user wants progressive, normalized playback for **every link the server accepts and for
uploaded files**, for both a play-once and a board add.

### Latency targets (set by the user)

Measured from the click to the first normalized media bytes the overlay can play:

| Source | Target |
|---|---|
| TikTok | under 2 s |
| YouTube, 10-minute video | 20 s at most |

Uploads have no numeric target: their first bytes cannot play before they reach the server, so
the user's upload bandwidth sets the floor. The goal there is "playback starts while the upload is
still running", not a number.

## 2. Goals, non-goals, anti-goals

**Goals**

- One pipeline for all video and audio sources: YouTube, TikTok, direct links, any yt-dlp site,
  uploaded files.
- The first playback is normalized: exactly when the whole audio track can be measured within a
  short budget; with a gain **estimated** on the beginning of the audio otherwise (section 4.3).
- The finished asset in the cache is always **exactly** normalized (full-track measurement), as
  today, whatever the first playback used.
- Play-once and board add (new item) both use it. Board replace and edits keep the current full
  ingestion.
- Every entry point that takes a link uses it: the overlay board, `POST /ingest` (browser
  extension, iOS Shortcut) and the Discord commands `/send`, `/hidesend` and `/media-add`. A
  forced refresh, and a file sent to `POST /ingest/file`, keep the full ingestion.
- A link or file found in the cache needs no stream; like the full ingestion, it asks for the cover
  a cached video may still lack.

**Non-goals**

- Images and GIFs: they are small and already fast, they keep the current path.
- Live streams (`feat/live-streams` relays lives separately).
- Normalizing on the overlay (Web Audio gain): rejected as approach B, see section 3.
- Reordering an upload on the client (sending the audio or the `moov` first).

**Anti-goals** (would make it a failure even if it "works")

- A first playback that is louder or quieter than the cache's normalized file by a noticeable
  amount, without the limiter catching it.
- Any regression of the existing guarantees of `media::progressive`: one download per source
  (`Joined`), the board item the add created removed when the stream fails, the spool kept while
  a body still reads it, the stale spool cleanup.
- Losing the seeking that works today during a direct-MP4 first playback (section 4.6).
- A playback that freezes on the overlays because an upload is too slow (section 4.4).
- A slower path than today for any source (when the progressive path cannot start, fall back to
  the full ingestion, as today).

## 3. Approaches considered

Measured on the production Unraid container (56 cores, ffmpeg 5.1, yt-dlp 2026.10.26), with
throwaway scripts; nothing here is product code yet.

| | Approach | Trade-off | Decision |
|---|---|---|---|
| A | The server measures the loudness, then writes a **normalized fragmented MP4** (video copied when H.264, else re-encoded; audio gained, limited and encoded to AAC) and serves it while it grows. | One pipeline, the overlay is unchanged (plays a URL). Needs the whole audio track before the first fragment. | Chosen |
| B | The server only measures; the overlay plays the original and applies the gain with Web Audio. | Saves only 0.3–0.6 s of AAC encoding. The cached file is not normalized for other uses, the browser limiter is less precise, non-H.264 video must still be re-encoded and YouTube's separate tracks must still be muxed. | Rejected |
| C | A, but when the whole audio is not available quickly (upload, long direct file), the gain is estimated on the first seconds of audio. | The first playback is close to normalized, not exact; the limiter catches peaks. | Chosen as part of A |

### Spike results

YouTube, 10 min 34 s (Big Buck Bunny, `aqz-KE-bpKQ`), audio (`140`) and video (`137`, avc1
1080p) downloads **started together at the click**, loudness measured with `ebur128` without
true peak:

| Run | Audio received | Loudness measured | First fragment | Video complete |
|---|---|---|---|---|
| 1 | 4.2 s | 6.2 s | 6.7 s | 9.2 s |
| 4 | 4.1 s | 6.4 s | 7.0 s | 7.0 s |
| 5 | 4.6 s | 6.6 s | 7.1 s | 8.5 s |

- About 3 s of every run is yt-dlp extracting the page before any byte arrives.
- Starting the video only after the measurement gave 22.6 s: the parallel start is required.
- `ebur128=peak=true` takes 5.1 s on 10 min of audio, `ebur128` alone 2.0 s, the same with
  `aresample=16000` 1.8 s, all giving the same integrated loudness (-18.7 LUFS). True peak is not
  needed for the gain: the limiter bounds the peaks.
- Caveat: one popular (probably CDN-cached) video only.

TikTok, end to end after the link is resolved (2 videos, 25 s and 60 s, HEVC 1080×1920; download
piped into `ebur128` while it arrives):

| Step | 25 s clip | 60 s clip |
|---|---|---|
| Download + loudness measured | 0.33–0.44 s | 0.50–0.52 s |
| First fragment, fragments at keyframes | 0.95–1.09 s | 1.13 s |
| First fragment, 0.5 s fragments | 0.70 s | 0.96–1.10 s |
| Whole file | 1.8–2.0 s | 2.6–2.8 s |

- Production resolve (server's own TikTok resolver, `playAddr`/`bitrateInfo`, never the
  watermarked `downloadAddr`): 0.6–1.3 s. Estimated click to first fragment: **1.3–2.4 s**
  (not measured in one piece).
- yt-dlp's TikTok extraction takes 2.5–3.7 s: the server's own resolver must stay.
- These runs **copied the HEVC video**. The server only copies H.264 (`video_stream_is_normalized`
  in `crates/lc-media/src/transcode.rs`), so HEVC is re-encoded today (production `normalize_ms`
  1.5–4.6 s). See section 4.5.
- Encoding the audio to AAC costs 1–1.7 s for 60 s of audio (copying everything: 0.2 s); faster
  encoders do not help (Opus 1.3 s, `aac_coder fast` 1.5 s). Fragmented output hides it: the
  first fragment leaves before the encoding ends.

## 4. Design

### 4.1 Pipeline

For each progressive ingestion:

1. **Resolve** the source as today (`resolve_ingest_source`, cache lookup by `source_hash`,
   reservation in `ProgressiveRegistry`).
2. **Acquire**, starting everything at once:
   - YouTube and other yt-dlp sites with separate tracks: the audio-only format and the video
     format are downloaded in parallel from the click.
   - TikTok and direct links: one download of the single file.
   - Upload: the bytes as they are received by `PUT …/parts`.
3. **Measure** the loudness (`ebur128`, no true peak) on the audio **as it arrives** (the bytes are
   piped into the measuring process while they are written).
4. **Decide the gain** (section 4.3): exact when the whole audio is measured within the budget,
   estimated otherwise.
5. **Write the normalized output** as soon as the gain is known: video copied when it is H.264
   within the configured limits, else re-encoded (section 4.5); audio `volume` + limiter + AAC.
   Video and audio-with-video sources produce a **fragmented MP4**
   (`empty_moov+default_base_moof`, 0.5 s fragments); audio-only sources produce MP3, which
   already plays progressively. Its header waits for the first fragment (`delay_moov`), to tell
   with an edit list when each track starts: the output keeps the dates of its source from zero,
   so a picture or a sound that starts late stays late. Without it, ffmpeg glues the first sample
   of each track to zero: a browser then plays a late sound at once, seconds early, and the
   finalization at the exact level, which takes the sound from the source again, shifts it by
   tens of milliseconds (the delay of the B-frames, or of the start of an AAC sound).
6. **Serve** the growing output through the existing progressive route (ranges, `read_at` waiting
   for bytes), and dispatch the play (job or board item) as soon as the first fragment exists.
7. **Finish** in the background: when the gain was exact, the output is remuxed into the final
   cached file (`+faststart`, copy only); when it was estimated, the audio is re-rendered with the
   exact gain measured on the whole track (video still copied). Both files keep their dates
   (`-copyts`) and the sound of the source is moved back by the start `ffprobe` gives it, as the
   output was: left to ffmpeg, each file would count from the start it reads in it, and ffmpeg 5.1
   (production) starts the output at the priming of its sound, 21 ms before its picture, where
   ffmpeg 6.1 starts it at zero. Then the asset becomes `READY`
   exactly as `finish_progressive` does today: new requests read the final file at once, and the
   spool stays until the bodies already open are done and the existing drain is over.

### 4.2 Integration with the existing progressive registry

The registry, its reservations, `Joined`, waiters, drain and stale-spool cleanup stay. What
changes is the **source** behind `ProgressiveSource`: today a raw HTTP download
(`ProgressiveStream`), tomorrow a normalizing source whose spool is the pipeline's output. The
`ProgressiveOpener` seam lets tests inject it without network. `finish_progressive` no longer
re-runs the full normalization on the spool: it finalizes (section 4.1 step 7).

The current direct-MP4 raw stream is replaced, not kept beside it (user rule: cleanest design, no
backward compatibility).

Uploads enter the same registry: an upload session that is progressive opens its entry when its
first part arrives, with a temporary key, and its cache key (`upload:sha256:<hex>`) is only known
at `complete`.

### 4.3 Gain decision: exact or estimated

- A **measurement budget** starts with the first received byte. If the whole audio track is
  measured before the budget ends, the gain is exact.
- Otherwise the gain is estimated on the audio measured so far, provided at least a minimum
  duration of audio was measured; until then the pipeline keeps waiting.
- **My call, to confirm:** budget 4 s, minimum 20 s of audio (or the whole track if shorter). With
  the measured numbers, YouTube 10 min and TikTok always get the exact gain; only uploads and long
  direct files are estimated.
- **My call:** an estimated gain never boosts more than +6 dB: a quiet introduction must not
  make the rest of the media hit the limiter hard. A cut is never capped.
- The estimate, the exact value measured later and their difference are logged, to tune the
  budget and the cap on real media.

### 4.4 Uploads

- The server starts the pipeline while the parts arrive, reading the growing temporary file.
- **User's decision:** playback starts only when it should no longer freeze. The server estimates
  the upload rate and starts the play once the bytes still to receive should arrive before the
  playback needs them (with a margin); if that point is never reached, the play starts when the
  upload is complete. A freeze on the overlays is a failure, not an accepted behaviour.
- Formats that cannot be read before they are complete (MP4/MOV with `moov` at the end, common
  for phone recordings) fall back to today's path: normalize once the upload is complete.
- A cancelled or failed upload ends the stream like a failed download today (job failed, board
  item removed).
- The SHA-256 check, the guild upload cache and the `cache_miss` path stay unchanged.
- The overlay upload client (`apps/lc-overlay/src/net/upload.rs`) is expected to need no change;
  the builder confirms it (it sends 64 MiB parts in order).

### 4.5 Video codec

- **User's decision (2026-12-02):** the TikTok resolver prefers an H.264 variant within the
  configured maximum height, so the video is copied. On real pages H.264 stops at 576×1024 while
  1080×1920 exists only in HEVC; but `MEDIA_VIDEO_MAX_HEIGHT` (1080) caps the height of vertical
  videos too, so the HEVC variant would only become 608×1080 after re-encoding: the copy is
  faster for about 5 % fewer pixels.
- **User's decision (2026-12-03), replaces the limit above for H.264:** some pages do have H.264
  at 720×1280 (measured: 7.0 s before the first picture with the HEVC 576×1024 re-encoded, 1.4 s
  for a copied link). The limit applies to the short side of an H.264 video, so 720×1280 and
  1080×1920 are copied. A video that is re-encoded is still scaled to the maximum height.
- When the video is not H.264 (HEVC TikTok without an H.264 variant, VP9/AV1 from other sites,
  uploads), it is re-encoded into the fragmented output (NVENC when available, as today). The
  first fragment then waits for the first encoded fragment. **Not measured**: the builder measures
  it on Unraid before relying on it.

- Measured after the builder check (RTX 3070 in the Unraid server, HEVC 1080×1920 TikToks,
  0.5 s fragments): `h264_nvenc` gives the first fragment 0.93–0.97 s after the encode starts
  (copy: about 0.5 s), so about 1.7–2.8 s from the click. `libx264` (`veryfast` or `ultrafast`)
  takes 3.5–4.5 s: NVENC is required for this path.
- **User's decision:** when a re-encoded TikTok misses the 2 s target by a few tenths, the miss is
  accepted. No lower-resolution first playback.

### 4.6 Seeking during the first playback

**User's decision:** seeking must keep working during the first playback, as it does today with
direct MP4 links: the board's seek controls, the overlay's remote seek (`positionMs`), a link's
`?t=…` and a board item's saved offset.

- The growing fragmented MP4 has no known size and no index, and `serve_progressive`
  (`apps/lc-server/src/http/overlay/media.rs`) only honours `Range` when `head.total_bytes` is
  known. Seeking within the bytes already written can work; seeking beyond them cannot.
- So a seek beyond the normalized bytes already written restarts the normalized output at the
  requested position (the gain is already known, the source is either complete on disk or still
  arriving). The overlay must then receive playable bytes from that position.
- The first playback with an offset starts at that offset, never at 0.
- The mechanism (a new output generation addressed by the overlay, a position in the media URL,
  or another way) is **left to the builder**, under these constraints; the overlay may change.

**A far seek must not decode the source from its start** (found by the Unraid canary of
2026-12-03: a seek to 317 s took 33 s, because ffmpeg cannot seek in a pipe and decoded everything
before the position). While the source still arrives, a window that starts at a position takes the
first of these ways that works:

1. **Enter the source** (`crates/lc-media/src/fragment_cut.rs`), once its bytes reach the position:
   - a plain MP4 whose header comes first says where each sample is: ffmpeg jumps by itself
     (`-ss` before the piped input). Only for a single file: near its start ffmpeg may find no
     picture, because it cannot go back in what it already read;
   - a fragmented MP4 is entered at the last keyframe at or before the position: ffmpeg is fed its
     header (without the index), then the bytes from that keyframe. Its dates are kept
     (`-copyts`), counted from the start that `ffprobe` gives. They are read as ffmpeg reads
     them: moved by the edit list of their track (the last one with a whole edit, with as many
     edits as its length holds, in the clock of the file read before the track; only version 1
     of a header box has 64-bit dates). A file is not cut when its fragments give absolute
     offsets or no date, when its header holds samples, or when a picture comes without its
     sound; nor when ffmpeg would refuse its edit list (an edit shorter than zero, a shift beyond
     64 bits), read it with a clock it puts in place of a missing or broken one, or read an edit
     list or a clock of the file where they are not looked for (ffmpeg reads these boxes almost
     anywhere in the header). With a sound in its own file, that file must start at zero (30 ms at most).
2. **Enter the first output**, for a video: it is a fragmented MP4 that the server writes, so it is
   entered in the same way. Its sound is already at the right level and is copied. The window only
   waits for an output that copies the video: one that encodes it is too slow to wait for.
   Every keyframe starts a fragment of the output (`frag_keyframe`). The output keeps the dates of
   its source from zero: they are its positions.
3. **Decode the source from its start**, as before: audio in a format that cannot be entered, a
   video whose first output does not cover the position in time, or a window of the two other ways
   that ended without a fragment.

Known limit: the keyframes are those that the file tells. A file that lies about them starts a
window late, on the first true one.

A source that is whole on disk is opened as a file, as before. A window never enters another window.

### 4.7 Concurrency

**My call:** progressive pipelines get their own limit, separate from the full pipeline's
`MEDIA_MAX_CONCURRENT_INGESTIONS` semaphore (default 2, audit S10), because sharing it would make
a third simultaneous request miss the targets. The limit counts heavy processes (yt-dlp,
measurement, encode), with a lower sub-limit for NVENC sessions (consumer NVIDIA cards cap
concurrent sessions). When no slot is free, the request falls back to the full ingestion, as a
refused progressive start does today. Values are set by the builder after measuring on Unraid.

## 5. Constraints

- Rust/axum server (`apps/lc-server`), media code in `crates/lc-media` (ffmpeg, ffprobe, yt-dlp),
  overlay in `apps/lc-overlay` (Tauri, WebView2 `<video>`).
- Concurrency limit `MAX_PROGRESSIVE_STREAMS` (32) still applies, plus the limit of section 4.7.
- yt-dlp must use its own chunked downloads for YouTube (a single unranged GET is throttled).
- TikTok video URLs need the resolver's cookies/headers (a bare ffmpeg GET got 403 in the spike).
- The untrusted-input rules of the repo apply (SSRF guard, size limits, property tests and fuzzing
  for any new parser of untrusted bytes).
- Verification per `CLAUDE.md`: `cargo xtask verify`, tests first, sabotage, mutation of the diff.
- The main checkout has uncommitted work touching `apps/lc-overlay/src/net/upload.rs`,
  `media_upload.rs`, `media_ingestion.rs` and `lc-media` (`feat/media-montage-timeline`): expect
  conflicts.

## 6. Left to the builder

- The exact process layout (one ffmpeg per stage or fewer), how measurement reads the bytes while
  they are written, and how yt-dlp's outputs are fed.
- Fragment duration fine-tuning, encoder settings, the final remux.
- The seek mechanism (section 4.6) and the upload start rule's margin (section 4.4).
- The upload's temporary registry key, getting the duration from a probe before dispatch, and
  whether the "keep the level" case (which used true peak) survives.
- Re-measuring the latency targets on Unraid with the real implementation (TikTok resolver
  included), including an H.264 TikTok and a non-cached YouTube video.
