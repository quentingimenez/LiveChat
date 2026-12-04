# Progressive Normalized Play — Plan 2: Uploads Implementation Plan

**Status:** approved on 2026-12-03 and built. Not committed, not deployed.

**Goal:** a file uploaded by a user starts playing on the overlays while its upload is still
running, already at the right volume.

**Spec:** `docs/superpowers/specs/2026-12-01-progressive-normalized-play-design.md` (section 4.4)

**Builds on:** Plan 1 (links), merged in `462a66dc`.

**In scope:** uploads through `/overlay/media-board/uploads` that create a new board item or play
once.

**Out of scope, unchanged:** replacing the media of an item, montage sources, `forceRefresh`,
images and GIFs, `POST /ingest` (Discord, iOS Shortcut).

## How it works

```
upload opened ──► bytes arrive ──► duration read ──► start rule passes ──► play sent ──► complete
                                        │                  │
                                        │ unreadable       │ never passes
                                        ▼                  ▼
                                  today's path       play sent at complete
```

1. Opening an eligible upload also starts a **watcher** task. Every 250 ms it reads how many bytes
   the growing file holds.
2. It probes the file as Plan 1 does for a link. A file that cannot be read from its start (`moov`
   at the end) ends on today's path. A readable file that states no duration waits for `complete`.
3. When the **start rule** passes, it opens the normalizing pipeline of Plan 1 on the growing file.
   The rule is checked again once the first fragment exists.
4. It then creates the board item or the play-once job.
5. `complete` gives the file its real key, ends the growing file and reports the ingestion.
6. If the rule never passed on a readable file, `complete` starts the same pipeline on the complete
   file. That is faster than today, which converts the whole file before playing.

No pipeline slot is used before the rule passes, so a slow upload never blocks the links.

## Decisions on the spec's open points

### 1. The start rule and its margin

`D` is the media's duration, `S` its size, `B` the bytes received and `rate` the upload speed. The
play starts when **both** hold:

```
((S - B) / rate + silence) × 1.25 + 3 s  ≤  D / 2
silence × 1.25 + 3 s                     ≤  (B / S) × D / 2
```

| Part | Why |
|---|---|
| `D / 2` | The start of a video may be up to twice as dense as its average. |
| `× 1.25` | The upload may slow down by a quarter. |
| `3 s` | Delay of the conversion, plus a first buffer. |
| `silence` | Longest time without any byte since the opening (the current one included), never less than 2 s. A proxy that sends bytes in blocks makes long silences; the rule expects them again. |
| `rate` | The lower of the average since the opening and the average of the last 10 s. |

First line: the rest arrives in time. Second line: what is here covers the next silence.

Example: 100 s video, 60 s upload → the rule passes about 24 s after the upload opens.

The property test found that the silence must be stretched by 1.25 too: when the upload slows down,
its blocks come further apart.

### 2. The temporary key

- `upload:pending:<upload id>` until `complete`, then `upload:sha256:<hex>`.
- If a row already holds the real key (same file uploaded before), the streamed row keeps its
  temporary key and expires like any cache row. The board card moves to the known media, or goes
  away when the board already shows it (`created: false`, as today). A play-once just goes on.
- The SHA-256, the guild upload cache and `cache_miss` do not change.

### 3. The duration before dispatch

Already solved by Plan 1: `declares_duration` trusts only a duration written in the header. The
watcher reads it before the rule, because the rule needs `D`.

### 4. A stall after the play started (new)

No byte for **30 s + twice the longest silence seen before the start**: the play is ended as
failed. Job failed, board item removed. Without this, a lost connection would leave the overlays
frozen. The upload itself goes on: a connection may only be slow. If it completes, `complete` takes
the ordinary path, and the ended play is not converted again.

### 5. The overlay upload client (new finding)

The client sends 64 MiB parts. The server only sees bytes *during* a part if the proxies in front
(Nginx Proxy Manager, Cloudflare) pass them on as they arrive. Nginx stores the whole request first
by default. If a proxy does that, any file under 64 MiB reaches the server in one block, at the
end: nothing plays during the upload.

Task 0 measured it: Nginx Proxy Manager stores the whole request. Two answers, independent:

| Change | Who | Effect |
|---|---|---|
| Parts of about 2 s (Task 8) | code | The server sees bytes every 2 s or so, whatever the proxies do. |
| `proxy_request_buffering off;` for `/overlay/media-board/uploads` in Nginx Proxy Manager | the user, optional | The server sees bytes as they leave. Plays start a little earlier. |

The rule stays safe in every case: it only starts later.

## Global constraints

Same as Plan 1: loudness target, gain policy (4 s / 20 s / +6 dB), output format, limits. Also:

- No new setting and no compatibility kept for older overlays.
- Tests never listen on `0.0.0.0`.
- Builds: one `CARGO_TARGET_DIR`, no debug info, no incremental; deleted at the end.
- ffmpeg tests are `#[ignore]` and added to `scripts/release/ignored-nightly-tests.json`
  (category `local`).
- Each task: failing test first, code, sabotage of the product, undo.
- **No commit, push, PR or deploy unless the user asks.**

## Review focus

1. **The pipeline fails but the upload is fine.** The upload must reach today's path untouched: the
   pipeline never deletes or aborts the uploaded file.
2. **`complete` arrives while the pipeline is opening.** One play only, never two.
3. **The upload fails between the opening and the dispatch.** No item, no job, no leaked permit.
4. **Same file uploaded twice at once.** Two cards never show the same media on one board.
5. **The temporary folder lives as long as a reader needs it**, and goes away after.

---

### Task 0: Measure the proxies (needs the user's yes)

Send a slow `PUT` without a token to the parts route: the server answers `401` at once. If the
answer comes before the body ends, the hop streams. Three runs: server on the LAN, through Nginx
Proxy Manager, through Cloudflare. Nothing is created on the server.

- [x] Measured on 2026-12-03, body sent over 7.5 s:

| Hop | First answer byte | Reading |
|---|---|---|
| Server on the LAN | 401 after 16 ms | streams |
| Nginx Proxy Manager | 502 after 7581 ms | stores the whole body |
| Cloudflare, HTTP/1.1 and HTTP/2 | 502 after 7648 and 7640 ms | unknown while Nginx stores |

The 502 comes from the server closing a connection whose body it refused: an ordinary upload does
not meet it.

### Task 1: The start rule (pure)

**Files:** create `crates/lc-media/src/upload_pace.rs` and `tests/upload_pace.rs`; modify `lib.rs`.

**Produces:** `UploadPace::{new(size), observe(received, elapsed), may_start(duration_sec, elapsed),
longest_silence(elapsed), stalled(silence_before_start, elapsed)}`.

- [x] Tests: `starts_when_the_rest_arrives_in_half_the_media`, `waits_when_the_rest_is_too_slow`,
  `waits_until_what_is_here_covers_the_longest_silence`, `a_current_silence_counts`,
  `a_recent_slow_down_blocks_the_start`, `a_burst_does_not_look_like_a_fast_upload`,
  `an_unknown_or_zero_duration_never_starts`, `a_stall_is_longer_than_the_silences_already_seen`.
- [x] Property: for any size, duration, speed, block size and any media at most twice as dense as
  its average at its start, **once the rule passes the playback never needs a byte that is not
  here**.
- [x] Sabotage: drop `silence`, then the factor 2, then the recent rate.

### Task 2: A pipeline that borrows its file

**Files:** `crates/lc-media/src/acquire.rs`, `apps/lc-server/src/media/normalizing.rs`.

**Produces:** `AcquirePlan::Borrowed(BorrowedFile { file, owner })`; `Acquired.owner`. A borrowed file is never aborted or deleted by the pipeline; the owner is kept
until the source and its windows are gone.

- [x] Tests: `a_failed_opening_leaves_the_borrowed_file`, `an_abort_leaves_the_borrowed_file`,
  `the_owner_is_kept_until_the_last_window_is_gone`, `a_failed_borrowed_file_refuses_the_opening`.
- [x] Sabotage: abort the main file anyway; drop the owner at the opening.

### Task 3: The upload writes a growing file

**Files:** `apps/lc-server/src/http/overlay/media_upload.rs` (+ tests).

`UploadSession` holds a `GrowingWriter` and an `Arc<UploadTempDir>`. A lost, cancelled or refused
session drops the writer, which fails the file. The slot gains a cancel signal that also stops a
part being received.

- [x] Tests: existing upload tests unchanged; `received_bytes_are_readable_before_the_part_ends`,
  `a_cancelled_upload_fails_its_file_during_a_part`, `an_incomplete_upload_fails_its_file`,
  `an_idle_upload_fails_its_file`.
- [x] Sabotage: complete the writer on drop; ignore the cancel signal.

### Task 4: Uploads in the progressive registry

**Files:** `apps/lc-server/src/media/progressive.rs`, `service.rs`, `assets.rs` (+ tests).

**Produces:** `ProgressiveOpener::{open_file, declared_duration}`,
`ProgressiveRegistry::start_upload` (same cache check, reservation, limits and `Joined` as a link),
`ProgressiveRegistry::rekey_upload`, `assets::rekey` (refused if the key is taken),
`MediaSource::from_pending_upload`. No title lookup and no platform cover for an upload.

- [x] Tests: `an_upload_streams_under_its_temporary_key`,
  `a_taken_key_leaves_the_temporary_one`,
  `a_rekeyed_upload_is_joined_by_the_same_file`, `an_upload_without_a_free_pipeline_is_refused`.
- [x] Sabotage: rekey over a taken key; skip the entry's key.

### Task 5: The watcher

**Files:** create `apps/lc-server/src/http/overlay/media_upload_stream.rs` (+ tests); modify
`media_ingestion.rs` (split the board announcement from the ingestion report).

**Produces:** `spawn_upload_play(...) -> JoinHandle<UploadPlay>` with
`UploadPlay::{Sent(SentPlay), NotSent { streamable }}`.

- [x] Tests (fake opener, clock moved by the test), in `media_upload_stream_tests.rs`:
  `an_upload_plays_before_its_end`, `a_play_once_upload_plays_before_its_end`,
  `a_slow_upload_does_not_play_before_its_end`, `an_unreadable_file_takes_the_ordinary_path`,
  `a_file_without_duration_streams_once_complete`,
  `only_videos_and_sounds_that_join_the_board_or_play_once_are_watched`,
  `the_rule_is_checked_again_after_the_opening`, `bytes_received_during_the_opening_count`,
  `an_upload_that_stops_before_the_play_frees_its_pipeline`,
  `an_upload_cancelled_before_its_duration_is_known_leaves_nothing`,
  `an_upload_cancelled_before_the_play_leaves_nothing`,
  `an_upload_cancelled_after_the_play_removes_its_card`,
  `a_stalled_upload_ends_its_play_but_not_its_upload`,
  `a_play_bears_the_silences_its_upload_had_before`, `an_upload_never_looks_up_a_title`, `an_upload_in_several_parts_plays_from_the_first`,
  `the_received_file_goes_with_its_stream`.
- [x] Sabotage: dispatch without the second check; never end on a stall; cancel the upload on a
  stall.

### Task 6: `complete`

**Files:** `media_upload.rs`, `media_ingestion.rs` (+ tests).

- Streaming: end the file, settle the key, report success with the item or the job, record the
  guild upload cache. It does not wait for the stream to be `READY`: that takes as long as the rest
  of the conversion, and the board already follows it.
- Not started and readable: start the pipeline on the complete file under the real key.
- Not started and unreadable, no slot, or a stream that broke: today's path.
- A stream that breaks after `complete`: the whole file it borrowed is converted again into the
  same asset, so the card stays (`whole_upload`, then `MediaService::finish_progressive`). Not for a
  play ended on purpose (a stall).
- A dead media with the same key (failed, or ready but expired) gives its key to the stream.

- [x] Tests, in the same file: `complete_reports_the_card_already_playing`,
  `complete_reports_the_play_once_already_playing`, `complete_during_the_opening_plays_once`,
  `a_small_upload_streams_from_its_complete_file`,
  `a_small_upload_joins_the_stream_of_the_same_file`,
  `an_upload_whose_stream_is_refused_takes_the_ordinary_path`,
  `a_broken_stream_does_not_lose_the_upload`, `an_upload_refused_by_the_board_frees_its_stream`,
  `a_known_file_moves_its_card_to_the_known_media`,
  `a_file_already_on_the_board_gives_its_card_back`, `a_known_play_once_goes_on`,
  `a_card_that_cannot_move_keeps_the_media_it_plays`,
  `a_card_moved_to_a_stream_waits_for_its_end`, `the_same_file_sent_twice_at_once_has_one_card`,
  `a_refused_complete_ends_the_stream`, `a_stream_broken_after_complete_converts_the_file_again`,
  `a_dead_media_of_the_same_file_gives_its_key_to_the_stream`. In `lc-media` and the pipeline:
  `a_borrowed_file_is_whole_once_received_without_failure`,
  `only_a_borrowed_acquisition_gives_its_file_back`,
  `a_stream_gives_its_upload_back_once_received_whole`.
- [x] Sabotage: skip the key settling; start a second pipeline while one is opening; keep the key
  of a failed media, of an expired one; take it from a live one; never convert a broken stream
  again; convert an ended play again; count a growing or failed file as whole; give back a file
  that is not borrowed; a pipeline that never gives its file back.

### Task 7: Real ffmpeg tests

- [x] `#[ignore]` `an_upload_plays_before_its_end_at_the_right_level` (fast-start MP4 fed slowly:
  first fragment before the last byte, final file within ±0.5 LU of -18).
- [x] `#[ignore]` `an_upload_with_its_index_at_the_end_takes_the_ordinary_path`.
- [x] `#[ignore]` `an_audio_upload_plays_before_its_end`.
- [x] Register them; sabotage each.

They are in `apps/lc-server/src/http/overlay/media_upload_ffmpeg_tests.rs`. The second one found a
fault of Plan 1, fixed in `crates/lc-media/src/loudness_live.rs`: on an MP4 under 8 MiB whose index
comes last, the meter decoded nothing but reported a complete measurement, so the media played, and
was stored, at its original volume. A measurement of nothing is now a failure, and the file takes
the ordinary path. Tests: `a_measurement_of_nothing_is_a_failure`,
`an_index_at_the_end_cannot_be_measured` (`#[ignore]`).

### Task 8: Parts of about two seconds in the overlay

**Files:** `apps/lc-overlay/src/net/upload.rs` (`PartSizes`). The first part is one chunk of the
board (4 MiB). The next one is what the last one says can be sent in 2 s, at most 4 times the last
one, between 4 and 64 MiB. Fixed sizes (4, 8, 16, 32, 64 MiB) would have made long silences on a
slow link, so a late start.

- [x] Tests: `a_part_is_what_can_be_sent_in_its_time`, `parts_grow_while_they_are_sent_quickly`,
  `parts_stay_small_while_they_are_sent_slowly`. Sabotage: constant size, no growth limit, no floor.

### Task 9: Verification and docs

- [x] Docs: `docs/rust/server-overlay.md` (uploads, progressive streams), module headers.
- [x] Mutation of the changed lines; each survivor killed or justified. 269 mutants: 9 missed.
  Killed by a new test or a const assert: `speed` (`>` → `>=`), `MAX_CHUNK_BYTES` (4 mutants, now
  unviable), `UploadWatch::longest_silence` (`a_play_bears_the_silences_its_upload_had_before`).
  Removed: an `is_upload_url` guard in `publish_progressive`, useless since an `upload:` link has no
  platform. Justified: `source_kind` and `log_processed` only feed logs. Five mutants first caught
  only by the timing test `board_list_page_of_200_stays_under_250ms_p95` were caught again without it.
- [x] After the review: 11 sabotages of its fixes, all caught. Mutation of the lines changed since
  the first round: 30 mutants, 6 caught, 24 unviable, none missed. cargo-mutants does not take
  `MediaServiceResult<bool>` for a `Result`, so it makes no `Ok(true)` or `Ok(false)` of `rekey`:
  the sabotages cover it (key settling skipped; key of a failed, expired or live holder).
- [x] `cargo xtask verify`; ffmpeg tests with `--run-ignored only` (Plan 1 filter plus `upload`);
  `node --test "apps/lc-overlay/dev/tests/*.test.mjs"`.
- [x] Delete the build folders.

## Adversarial review (before the commit)

An independent agent read the diff. Findings and what was done:

1. **A dead media kept the key.** A failed or expired asset with the same SHA-256 made `complete`
   move the card onto it. Fixed: `assets::rekey` first renames such a holder to `stale:<id>`.
2. **A stall cancelled the upload.** A slow but alive connection lost its file. Fixed: a stall ends
   the play only (decision 4).
3. **A stream that broke after `complete` lost the upload.** The file had been taken by the stream,
   and the ordinary path was over. Fixed: the finish task converts the whole file again.
4. **A conversion slot is held while the second check waits.** Kept, on purpose. The rule passed
   once, so the slot is taken after the rule, as the spec says. Meanwhile the pipeline converts what
   arrives, and that same conversion plays once the rule passes again or the file is whole: no work
   is lost. A stall frees it. The number of slots still bounds the conversions, as for a slow link.
5. **Minor: failed `upload:pending:` rows.** They are purged after an hour (`FAILED_TTL`), like
   other failed media.
6. **Tests:** `only_videos_and_sounds_that_join_the_board_or_play_once_are_watched` read the probe
   count after 50 ms, which could fail under load. It now waits for the count. The other remarks
   (the moved clock, checks of absence after 800 ms) were weighed: later positive checks cover them.

## Known limits

- **Phone videos** often have their index at the end: they keep today's path (spec decision). Once
  complete they could be streamed like the others if the meter read them by their path.
- A video that packs more than half of its bytes into its first quarter could still freeze on an
  upload that barely passes the rule.
- Seeking past what is uploaded waits for the bytes, as it does for links.
- A card shown « En cours… » cannot be edited until its conversion ends, as for links.
- Not verified before a canary: real proxies, NVENC, a real overlay.
