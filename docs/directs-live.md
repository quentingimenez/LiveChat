# Live streams: TikTok, YouTube and Twitch

Until now, LiveChat could only play media that end: a video, an image, a sound. A live
stream works differently: it has no known duration, and it stops when the streamer stops,
not when a countdown reaches zero.

This work adds live streams: paste the link of a live, and show it on the overlays for as
long as it runs.

## In short

- **Three platforms**: TikTok, YouTube and Twitch.
- **Two ways to send it**: play it right away, or add it to the board as a **LIVE** item.
- **End**: only on a Stop, or when the stream ends by itself. No countdown.
- **Safety limit**: a maximum duration (12 h suggested), so that a forgotten stream does
  not run forever.

## Play a live stream right away

1. Paste the stream's link in the send box, like any other link.
2. The server checks that the stream is really live.
3. All overlays show the stream at the same moment.
4. It stays on screen for as long as the stream lasts.
5. **Stop** cuts it everywhere immediately.

If the stream is over when it is sent, nothing is played: a message says so clearly.

## Add a live stream to the board

The same link can join the board like any other media, but with a **LIVE** status:

- the thumbnail shows **LIVE**, to tell it apart from the other items;
- **Lancer** (Launch) starts the stream that is live at that moment;
- if the live is off at launch, nothing is played and a message says so: no black screen,
  no endless loading;
- the item stays in the board: it can be launched again later, when the streamer is live
  again.

## What the overlays show

- No countdown and no progress bar: nobody knows when it ends, and that is intended.
- The live stream is on air like a normal playback: it goes through the queue, it can be
  stopped, and viewers have nothing special to do.
- If the stream ends on the platform's side, the overlays clear properly and the item goes
  back to "offline".
- If an overlay reconnects (network loss, restart), it rejoins the current stream without
  starting over.

## The time limit

A live stream is never stopped by a normal duration. To avoid a forgotten stream running
all night, a safety limit applies: past the maximum duration (12 h suggested), the stream
is cut automatically and the overlays clear.

The limit can be set in the administration console, and a manual Stop always takes
priority.

## What does not change

- Regular media (images, videos, sounds, usual YouTube or TikTok links) follow exactly the
  same path as before.
- The queue, the commands and the Stop button behave as they did.
- The board, the extension and the overlay work as they did: a live stream is a new type of
  item, next to the others.

## Limits

- **TikTok** is the most fragile platform: a stream can be protected (private account,
  cookies, region), and sending it then fails with an error message.
- A live stream is **not recorded**: if nobody watches it, there is nothing to watch later.
  It is not a replay.
- The stream must be **public**: those reserved for subscribers or friends are not played.
- No pause and no rewind: the stream is watched as it arrives.

## Decisions

| Topic | Choice |
| --- | --- |
| Platforms | TikTok, YouTube and Twitch from the first version |
| Sending | Immediate playback, or a LIVE item in the board |
| Launching a LIVE item | Shows the stream if it is live, otherwise a "live is off" message |
| End of playback | Manual stop, end of the stream, or the duration limit |
| Safety limit | Adjustable, 12 h suggested by default |
| Archiving | The stream is never recorded |

## Implementation

- **Detection**: the server queries the platform with yt-dlp. A channel link
  (`youtube.com/@x/live`, `twitch.tv/x`, `tiktok.com/@x/live`) is recognized right away; a
  YouTube video link that turns out to be a stream in progress switches to the same path.
- **Broadcast**: the server relays the stream (`GET /overlay/live/{jobId}`, a URL signed
  for each overlay) without re-encoding or recording it. The relay stops when no overlay
  reads it any more.
  - An overlay that joins receives the last three fragments, not just the last one:
    platforms deliver the stream in batches of a few seconds, and with a single fragment in
    advance the picture froze between two batches. The stream is therefore shown about ten
    seconds behind the platform.
  - TikTok refuses its HLS stream outside its own player (403): the relay uses its direct
    FLV stream.
  - Twitch inserts ads in the stream of an anonymous viewer (about thirty seconds at the
    start, more during the streamer's breaks), in a resolution that differs from the
    stream, which broke the copy. The server therefore reads the Twitch playlist itself and
    only passes on the segments of the stream (titled `live`): no ads on screen. The stream
    starts at the first segment after the opening ad: the picture arrives about thirty
    seconds after launch (the relay and its route wait up to 45 s, without the 30 s timeout
    of the other routes). An ad break in the middle of a stream appears as a frozen
    picture.
  - If the stream breaks while the platform says it is live, the relay restarts. After more
    than 5 restarts in a row (each after less than a minute of playback), the stream is
    stopped; a playback of one minute or more resets this count to zero.
- **Safety limit**: `MEDIA_LIVE_MAX_DURATION_SEC` (43200 s by default, from 1 to 86400), can
  be changed without a restart in the administration console ("Durée maximale d'un direct",
  maximum duration of a live stream). A new value applies to the streams launched
  afterwards.
- **Board**: the item carries a **LIVE** badge (red when the stream is running) and its
  state, "En direct" (live) or "Hors ligne" (offline), updated at each launch. No editing,
  no start point and no refresh from the source.
