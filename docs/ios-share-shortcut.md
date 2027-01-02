# iOS Shortcut: send media from the share menu

The iOS share menu cannot call a website's API directly: it takes a **Share Extension** (a
native app) or a **Shortcut**. LiveChat has no iOS app, but its ingestion API already
accepts lightweight clients. This guide therefore installs a Shortcut that sends a photo, a
video or a link to LiveChat from any iOS app.

Two uses:

- **Play now**: the media goes to the playback queue and is shown on the overlays.
- **Add to the board**: the media joins the server's library, without being played.

The Shortcut has no administration rights: it uses an **ingestion token** limited to sending
media (`Surface::Extension`, `Action::Send`). This token can be revoked at any time.

The board, the administration console and the supplied shortcuts are in French; this guide
quotes their labels as they appear, with a translation the first time.

> **Files ready to import** — Three signed shortcuts are supplied in [`ios/`](../ios/):
> `LiveChat-Photo.shortcut`, `LiveChat-Video.shortcut` and `LiveChat-Lien.shortcut` (link).
> Each one receives a single type of media, so iOS only shows the one that matches what is
> being shared; there is no menu to choose from. On import, iOS asks for **Adresse du
> serveur** (server address), then **Jeton d'ingestion iOS** (iOS ingestion token): paste the
> values the board displays. No action of the shortcut needs to be changed. The procedure
> below is still useful to create a variant (board, caption) or to understand the actions.

## Prerequisites

- The iPhone can reach the LiveChat server, preferably over **HTTPS**. A `localhost` or
  `127.0.0.1` address does not work from the phone: use the server's public URL, or a
  LAN/Tailscale address the iPhone can reach.
- Your account is an active member of the guild and has the right to send media (member or
  admin role).
- Ingestion is enabled on the server (`/ingest` answers something other than
  `503 ingest_api_disabled`).
- A computer with the overlay's board (or the administration console) to create the token
  once. The rest happens on the iPhone.

## 1. Create the ingestion token

1. Open the overlay's board on the PC.
2. Go to **Mon profil** (My profile) → **Appareils** (Devices) section → **Raccourci iOS**
   (iOS Shortcut) card → **Configurer** (Set up).
3. The board creates a dedicated ingestion client and displays, only once:
   - the server's public address;
   - the ingestion token.
4. If you prefer the administration console: **Clients d'ingestion** (Ingestion clients) →
   **Créer un client** (Create a client), then use the server's URL and the displayed token.

The client is called `Raccourci iOS - <nickname> - <suffix>`. Each click on **Configurer**
creates one more token and leaves the others alone: a shortcut that is already installed
keeps working, and a second iPhone is set up the same way. A token appears in **Mon profil**
→ **Mes appareils** (My devices) after its first share; it can be revoked there without the
administration console. A token that has never been used expires after 7 days.

The card also shows the **Photo**, **Vidéo** and **Lien** buttons: each one copies the
address of the matching shortcut, to be opened on the iPhone (section 2).

> **Security** — this token can send media and add items to the board. It cannot administer
> the server. Do not share it, do not commit it, and if you lose it, revoke it from **Mon
> profil** → **Mes appareils**, or from the administration console → **Clients
> d'ingestion**.

## 2. Import a signed shortcut

1. On the iPhone, open the link of the shortcut you want:
   - [LiveChat-Photo.shortcut](https://raw.githubusercontent.com/quentingimenez/LiveChat/main/ios/LiveChat-Photo.shortcut)
   - [LiveChat-Video.shortcut](https://raw.githubusercontent.com/quentingimenez/LiveChat/main/ios/LiveChat-Video.shortcut)
   - [LiveChat-Lien.shortcut](https://raw.githubusercontent.com/quentingimenez/LiveChat/main/ios/LiveChat-Lien.shortcut)
2. Tap the downloaded file: iOS offers **Add Shortcut**. The files are already signed; the
   "untrusted shortcuts" option should not be needed.
3. iOS asks for **Adresse du serveur**, then **Jeton d'ingestion iOS**: paste the two values
   the board displays. The shortcut is ready, with no action to edit.

## 3. Create a custom shortcut (optional)

In the **Shortcuts** app:

1. **+** → name the shortcut `Play on LiveChat`.
2. Open the shortcut's settings (ⓘ icon) → turn on **Show in Share Sheet** → under
   **Receive**, choose **Images** (and **Media** if offered). For files, create a variant of
   the shortcut with **Receive** = **Files**; for URLs, see section 5.
3. Add two **Text** actions with the server address and the token, or reuse the import
   questions of the supplied shortcut. For a variant, **Ask for Input** works too.
4. To send the shared file, convert it if needed (photo to JPEG), then pass it directly as
   the **File** body. The supplied shortcut uses a fixed name (`photo.jpg` / `video.mp4`);
   the **Set Name** action is only useful if you want to keep the original name.
5. Add **Get Contents of URL**:
   - **URL**: `https://livechat.example.com/ingest/file?filename=photo.jpg` (add
     `&text=<Caption>` only if you have a caption)
   - **Method**: `POST`
   - **Headers**: `Authorization` = `Bearer <Token>`; also add `Content-Type` if you know the
     type (`image/jpeg` for a photo, `video/mp4` or `video/quicktime` for a video).
     Otherwise the server detects the format from the file.
   - **Request Body**: `File`
   - **File**: the shared file (or the file converted in step 4).
6. For a caption, add **Ask for Input** (text) before the URL, then insert the answer in
   `text=`. Apply **URL Encode** to the name, the caption and the title before inserting
   them: otherwise spaces, accents and `&` break the query.
7. End with **Show Result** (optional) to see the `ingestionId` returned by the server.

The server answers `202` as soon as the file is received, then converts it in the
background: the media joins the playback queue when it is ready, even if the Shortcut has
already closed. The file name is used as the media's title; the caption is shown with it.

## 4. Add to the board instead of playing

Duplicate the Shortcut (`Add to the board`) and change the URL:

```text
https://livechat.example.com/ingest/file?filename=<Name>&saveToBoard=true&title=<Title>
```

- `saveToBoard=true` adds the media to the library without creating a job.
- `title` is the title shown in the board (240 characters max). Without `title`, the file
  name is used.
- `durationSec` (1 to 600) sets how long an image is shown in the overlay.
- `text` is not kept on a board item: it is only used for playback. For media added to the
  board, use `title`.

## 5. Share a YouTube, TikTok or X link

The binary file only concerns local media. A signed shortcut, `LiveChat-Lien.shortcut`, is
supplied in [`ios/`](../ios/): it already sends `{"url": <shared URL>}` and asks for the
server address and the token on import. For a variant (caption, adding to the board), create
a third Shortcut (`Link on LiveChat`) with **Receive** = **URLs**, then send a JSON request
to `/ingest`:

- **URL**: `https://livechat.example.com/ingest`
- **Method**: `POST`
- **Headers**:
  - `Authorization` = `Bearer <Token>`
  - `Content-Type` = `application/json`
- **Request Body**: `JSON`
  - `url`: the shared URL
  - `text`: the caption (optional)
  - `saveToBoard`: `false` to play, `true` to add to the board
  - `forceRefresh`: `true` to ignore the cache (optional)

The server downloads the media with yt-dlp, as for the browser extension.

**Checking the status is essential.** The "Get Contents of URL" action succeeds even when
the server answers `401`: the Shortcut then shows "Link sent" although nothing arrived. So
add, after the request:

1. **Get Details of URLs** on the output of the request, then **Status Code**;
2. **If** the status code **is not** `202`, **Show Alert** with the body of the response
   (`{"error":"unauthorized"}`…);
3. only otherwise, **Show Notification** "Link sent to LiveChat".

Without this check, an authentication or permission error (`403`) is completely silent on
the phone.

`202` means "accepted": the download and the conversion then happen on the server, without
making the Shortcut wait. A link the server cannot fetch (private or deleted video)
therefore fails after the notification: the failure appears in the administration console
(**Ingestions**) and at `GET /ingest/ingestions/{ingestionId}` with the same token.

## Testing without the Shortcut

Start with the cheapest check: `GET /ingest/whoami` verifies the token alone. It downloads
nothing, writes no job and answers exactly the same statuses as `POST /ingest`
(`401 unauthorized` if the token is unknown, `401 ingest_token_expired` if it has expired,
`503 ingest_api_disabled` if ingestion is off, `200` with the device's label if it is valid).

```bash
read -rsp "Ingestion token: " TOKEN && echo
curl -sS "https://livechat.example.com/ingest/whoami" \
  -H "Authorization: Bearer $TOKEN"
unset TOKEN
```

```powershell
$secure = Read-Host "Ingestion token" -AsSecureString
$token = [Net.NetworkCredential]::new('', $secure).Password
try {
  Invoke-RestMethod -Method Get `
    -Uri "https://livechat.example.com/ingest/whoami" `
    -Headers @{ Authorization = "Bearer $token" }
} finally {
  Remove-Variable token, secure -ErrorAction SilentlyContinue
}
```

Response for a valid token:

```json
{
  "ok": true,
  "clientId": "…",
  "label": "Extension-…",
  "guildId": "…"
}
```

`label` and `guildId` confirm **which** pairing the token uses: two devices of the same
profile have different labels, and an unexpected `guildId` means the shortcut points to
another board.

Once the token is verified, test the server from the PC. Type it **without echo**: never copy
it into a command line (PowerShell and bash keep the history, and the value would be visible
in the process list). In PowerShell 5.1, `Read-Host -AsSecureString` avoids the echo and
`[Net.NetworkCredential]` converts the value for the header; the `finally` clears the variable
even if the request fails:

```powershell
$secure = Read-Host "Ingestion token" -AsSecureString
$token = [Net.NetworkCredential]::new('', $secure).Password
try {
  Invoke-RestMethod -Method Post `
    -Uri "https://livechat.example.com/ingest/file?filename=photo.jpg&text=Hello" `
    -Headers @{ Authorization = "Bearer $token" } `
    -ContentType "image/jpeg" -InFile .\photo.jpg
} finally {
  Remove-Variable token, secure -ErrorAction SilentlyContinue
}
```

With `curl` (bash):

```bash
read -rsp "Ingestion token: " TOKEN && echo
curl -sS -X POST \
  "https://livechat.example.com/ingest/file?filename=photo.jpg&text=Hello" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: image/jpeg" \
  --data-binary @photo.jpg
unset TOKEN
```

`read -s` removes the echo and `unset` removes the variable from the shell, but **the value
stays visible in the process arguments** (`ps`, task manager) for the same user or root: on a
shared machine, use a revocable test token, never the production token. Never put a token in a
versioned script or in a message.

### Token security

The ingestion token is a **write secret** created by the board, tied to the device and
revocable from **Mon profil → Appareils**. If it is never used, it expires after 7 days; after
that it **expires after 180 days without activity**, and ingestion then answers
`401 ingest_token_expired`; sending something resets the counter. See
[`extension/README.md`](../extension/README.md) and [`ios/README.md`](../ios/README.md) for
details on storage and lifetime. Do not share it, do not commit it.

Response to an upload (`202`, to play or for the board):

```json
{
  "accepted": true,
  "ingestionId": "…",
  "guildId": "…"
}
```

The result can then be read with the same token:

```bash
curl -sS "https://livechat.example.com/ingest/ingestions/<ingestionId>"   -H "Authorization: Bearer $TOKEN"
```

```json
{ "ingestionId": "…", "status": "ready", "created": false, "jobId": "…" }
```

`status` is `processing` during the conversion, `ready` at the end (`jobId` for a playback,
`itemId` for an addition to the board) or `failed` with `error.mediaCode`
(`PRIVATE_OR_AUTH_REQUIRED`, `MEDIA_NOT_FOUND`…).

## Limits and troubleshooting

| Symptom | Likely cause | Solution |
| --- | --- | --- |
| `401 unauthorized` | Token missing, wrong or revoked | Set the shortcut up again from **Mon profil → Raccourci iOS** and paste the new token |
| `403 forbidden_role` | The member does not have the right to send media | Ask an admin to check the role |
| `413 payload_too_large` | File above the server's limit | Look at `maxBytes`; compress the video or use the board on the PC |
| `422 media_ingestion_failed` | Link rejected by the server (private address, non-HTTP scheme) | Share the media's public link |
| `202` but nothing is played | The conversion failed after the response (unrecognized format, private or deleted video) | Look at the ingestion in the administration console or at `GET /ingest/ingestions/{id}`; convert to JPEG/MP4 or try again |
| `503 ingest_api_disabled` | Ingestion disabled on the server | Enable ingestion on the server |
| `400 invalid_payload` | Invalid `filename`, empty body, `durationSec` outside 1–600 | Fix the query or the file |
| `504 ingest_timeout` | The file did not finish arriving within the server's budget (300 s by default, very slow network) | Try again with a smaller file or on a stable network |
| The Shortcut shows "Link sent" but nothing arrives | The Shortcut does not inspect the status code: a `401`/`403` goes unnoticed; or the conversion failed after the `202` | Check the token with `GET /ingest/whoami` (see "Testing without the Shortcut"), then add the status check (section 5); look at the ingestion in the administration console |
| The Shortcut stays stuck | A large file is being sent on a slow network | Reduce the video (1080p), try again on a stable network; the server gives up on its side at the end of the `/ingest` budget (`504 ingest_timeout`) |

The effective limit is the lower of:

- the server's `MEDIA_MAX_SIZE_MB` (2048 MB by default);
- the limit of the reverse proxy / Cloudflare (100 MB per request on the free plan).

The server writes the file to a temporary folder and hashes it with SHA-256: the same file
sent twice reuses the media cache.

## Revoking access

Administration console → **Clients d'ingestion** → select the
`Raccourci iOS - <nickname> - <suffix>` client → **Révoquer** (Revoke), or **Mon profil** →
**Mes appareils** → **Révoquer**. The Shortcut then receives `401 unauthorized`. Setting up a
new token from the board does not revoke the old one: revoke it yourself if it must no longer
be used.

## Why not a native app?

A real iOS Share Extension would need a SwiftUI app, Xcode and a paid Apple Developer account
for a lasting installation (TestFlight). The Shortcut needs neither a Mac nor a paid account,
installs directly from the iPhone and fits into the share menu. It is the solution chosen for
this repository.

The endpoint is `POST /ingest/file`, added to the server for lightweight clients. It reuses the
authentication, the permissions and the media pipeline of `POST /ingest`, without a new token
table.
