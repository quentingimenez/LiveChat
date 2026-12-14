//! Personal soundboard routes (`soundboard`), through the full router.
//!
//! Protects: a soundboard holds every board media with a sound from the start
//! (a picture, a silent video, a live and another guild's media are not
//! offered), each member reads and writes only their own settings; the guards
//! answer before anything is written (guest, overlay without member, board
//! hidden by the rights, item of another guild, media without sound, malformed
//! payload); shortcut, name, order and category cap conflicts are 409; the
//! listed sounds carry a media URL and a sound URL (`audioUrl`) signed for the
//! calling device, which no other device, asset or expiry reuses; every write
//! that changes something pushes `soundboard.changed` to that member's
//! devices only, and a refused write pushes nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use lc_domain::rights::{Action, RightsRole, Surface};
use lc_domain::soundboard::SOUNDBOARD_MAX_CATEGORIES;
use lc_domain::{
    GuildId, GuildMemberId, GuildRole, MediaAsset, MediaAssetId, MediaBoardItem, MediaBoardItemId,
    MediaKind, MediaStatus, OverlayClient, OverlayClientId, OverlaySessionMode,
};
use lc_protocol::ServerMessage;
use serde_json::{json, Value};
use time::Duration;
use tower::ServiceExt as _;

use crate::http::admin::hub::AdminHub;

use super::auth::hash_token;
use super::guild_tests::{call_app, fixed_now, token, Harness, RecordingAdminHub};

/// Harness whose router pushes through a recording hub.
struct Fixture {
    harness: Harness,
    app: Router,
    hub: Arc<RecordingAdminHub>,
}

/// A paired device: its token, client and member.
struct Device {
    token: String,
    client_id: OverlayClientId,
    member_id: GuildMemberId,
}

impl Fixture {
    async fn new() -> Self {
        let harness = Harness::new().await;
        let hub = Arc::new(RecordingAdminHub::default());
        let app = crate::app::router(
            harness
                .state
                .clone()
                .with_admin_hub(Arc::clone(&hub) as Arc<dyn AdminHub>),
        );
        Self { harness, app, hub }
    }

    async fn call(
        &self,
        method: Method,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        call_app(&self.app, method, uri, Some(token), &[], body).await
    }

    /// Pairs a new member of the harness guild with `role`.
    async fn join(&self, role: GuildRole, name: &str) -> Device {
        let body = self
            .harness
            .join(&self.harness.server_invite(role).await, name)
            .await;
        Device {
            token: token(&body),
            client_id: body["clientId"].as_str().unwrap().parse().unwrap(),
            member_id: body["memberId"].as_str().unwrap().parse().unwrap(),
        }
    }

    /// Another device of an existing member, or a device without member.
    async fn device(&self, secret: &str, member_id: Option<GuildMemberId>) -> OverlayClientId {
        let client = OverlayClient {
            id: OverlayClientId::new_v4(),
            guild_id: self.harness.guild_id.clone(),
            label: "Poste".to_owned(),
            token_hash: hash_token(secret),
            session_mode: OverlaySessionMode::Normal,
            default_author_name: None,
            default_author_image: None,
            created_by_discord_user_id: None,
            device_hash: None,
            last_seen_at: Some(fixed_now()),
            created_at: fixed_now(),
            revoked_at: None,
        };
        self.harness
            .db
            .overlay_clients()
            .create(&client)
            .await
            .unwrap();
        if let Some(member_id) = member_id {
            self.harness
                .db
                .overlay_clients()
                .set_member(client.id, member_id)
                .await
                .unwrap();
        }
        client.id
    }

    /// A ready asset whose file lives in the server's media directory.
    async fn asset(&self, name: &str, kind: MediaKind) -> MediaAsset {
        let path = self.harness.state.config.media_storage_dir.join(name);
        tokio::fs::write(&path, b"0123456789").await.unwrap();
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: format!("hash-{name}"),
            source_url: format!("https://example.test/{name}"),
            source_title: None,
            kind,
            mime: "audio/mpeg".to_owned(),
            duration_sec: Some(30),
            duration_cs: Some(3000),
            width: Some(480),
            height: Some(360),
            is_vertical: false,
            crop: None,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 10,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: fixed_now(),
            expires_at: fixed_now() + Duration::days(36_500),
            created_at: fixed_now(),
        };
        self.harness.db.media_assets().insert(&asset).await.unwrap();
        // What the pipeline records when the file is ready.
        match kind {
            MediaKind::Audio | MediaKind::Video => self
                .harness
                .db
                .media_assets()
                .set_has_audio(asset.id, true)
                .await
                .unwrap(),
            MediaKind::Image => self
                .harness
                .db
                .media_assets()
                .set_has_audio(asset.id, false)
                .await
                .unwrap(),
            MediaKind::Live => false,
        };
        asset
    }

    /// A board item of `guild_id` showing a new asset of `kind`, added `age`
    /// seconds ago (the board lists the newest first).
    async fn item_aged_in(
        &self,
        guild_id: &GuildId,
        name: &str,
        kind: MediaKind,
        age: i64,
    ) -> MediaBoardItem {
        let media = self.asset(name, kind).await;
        let item = MediaBoardItem {
            id: MediaBoardItemId::new_v4(),
            guild_id: guild_id.clone(),
            media_asset_id: media.id,
            title: Some(format!("Titre {name}")),
            message: None,
            created_by_discord_user_id: None,
            created_by_name: Some("Alice".to_owned()),
            created_at: fixed_now() - Duration::seconds(age),
            artwork_asset_id: None,
            artwork_on_overlay: false,
            display_duration_sec: None,
            display_scale_percent: None,
            start_offset_cs: None,
        };
        self.harness.db.media_board().create(&item).await.unwrap();
        item
    }

    async fn item_in(&self, guild_id: &GuildId, name: &str, kind: MediaKind) -> MediaBoardItem {
        self.item_aged_in(guild_id, name, kind, 0).await
    }

    async fn item(&self, name: &str, kind: MediaKind) -> MediaBoardItem {
        let guild_id = self.harness.guild_id.clone();
        self.item_in(&guild_id, name, kind).await
    }

    /// An item of the harness guild, added `age` seconds ago.
    async fn item_aged(&self, name: &str, kind: MediaKind, age: i64) -> MediaBoardItem {
        let guild_id = self.harness.guild_id.clone();
        self.item_aged_in(&guild_id, name, kind, age).await
    }

    /// Number of `soundboard.changed` pushes recorded so far.
    fn pushes(&self) -> usize {
        self.hub.targeted().len()
    }

    async fn soundboard(&self, token: &str) -> Value {
        let (status, body) = self
            .call(Method::GET, "/overlay/soundboard", token, None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

fn entry_uri(item_id: MediaBoardItemId) -> String {
    format!("/overlay/soundboard/entries/{}", item_id.to_canonical())
}

fn category_uri(category_id: &str) -> String {
    format!("/overlay/soundboard/categories/{category_id}")
}

fn item_ids(soundboard: &Value) -> Vec<String> {
    soundboard["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["itemId"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_member_builds_their_soundboard_and_reads_it_back() {
    let fixture = Fixture::new().await;
    let alice = fixture.join(GuildRole::Member, "Alice").await;
    let sound = fixture.item_aged("son.mp3", MediaKind::Audio, 1).await;
    let clip = fixture.item_aged("clip.mp4", MediaKind::Video, 2).await;
    fixture
        .harness
        .db
        .media_board()
        .set_favorite(alice.member_id, clip.id, true, fixed_now())
        .await
        .unwrap();

    // Nothing was added: every board media with a sound is already there, at
    // the defaults, in the board's order.
    let start = fixture.soundboard(&alice.token).await;
    assert_eq!(start["categories"], json!([]));
    assert_eq!(start["guildId"], fixture.harness.guild_id.as_str());
    assert_eq!(
        start["limits"],
        json!({"categories": SOUNDBOARD_MAX_CATEGORIES})
    );
    assert_eq!(
        item_ids(&start),
        vec![sound.id.to_canonical(), clip.id.to_canonical()]
    );
    for (rank, entry) in start["entries"].as_array().unwrap().iter().enumerate() {
        assert_eq!(entry["position"], rank);
        assert_eq!(entry["categoryId"], Value::Null);
        assert_eq!(entry["volume"], 100);
        assert_eq!(entry["accelerator"], Value::Null);
    }

    let (status, body) = fixture
        .call(
            Method::POST,
            "/overlay/soundboard/categories",
            &alice.token,
            Some(json!({"name": "  Memes ", "randomAccelerator": "Ctrl+Shift+R"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let memes = body["category"]["id"].as_str().unwrap().to_owned();
    assert_eq!(body["category"]["name"], "Memes");
    assert_eq!(body["category"]["position"], 0);
    assert_eq!(body["category"]["randomAccelerator"], "Ctrl+Shift+R");

    // A sound written with no settings plays at 100 %, unsorted, no shortcut.
    let (status, body) = fixture
        .call(
            Method::PUT,
            &entry_uri(sound.id),
            &alice.token,
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["entry"],
        json!({
            "itemId": sound.id.to_canonical(),
            "categoryId": null,
            "position": 0,
            "volume": 100,
            "accelerator": null,
        })
    );
    let (status, body) = fixture
        .call(
            Method::PUT,
            &entry_uri(clip.id),
            &alice.token,
            Some(json!({"categoryId": memes, "volume": 175, "accelerator": " Ctrl+1 "})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entry"]["categoryId"], memes.as_str());
    assert_eq!(body["entry"]["position"], 1);
    assert_eq!(body["entry"]["volume"], 175);
    assert_eq!(body["entry"]["accelerator"], "Ctrl+1");

    let board = fixture.soundboard(&alice.token).await;
    assert_eq!(board["categories"].as_array().unwrap().len(), 1);
    assert_eq!(board["categories"][0]["id"], memes.as_str());
    assert_eq!(
        item_ids(&board),
        vec![sound.id.to_canonical(), clip.id.to_canonical()]
    );
    let listed = &board["entries"][1];
    assert_eq!(listed["categoryId"], memes.as_str());
    assert_eq!(listed["volume"], 175);
    assert_eq!(listed["accelerator"], "Ctrl+1");
    let item = &listed["item"];
    assert_eq!(item["title"], "Titre clip.mp4");
    assert_eq!(item["kind"], "video");
    assert_eq!(item["assetId"], clip.media_asset_id.to_canonical());
    assert_eq!(item["durationSec"], 30);
    assert_eq!(item["processing"], false);
    assert_eq!(item["favorite"], true);
    assert_eq!(item["artwork"], Value::Null);
    assert_eq!(board["entries"][0]["item"]["favorite"], false);
    assert_eq!(board["entries"][0]["item"]["kind"], "audio");

    // The media URL is signed for this device and serves the file.
    let media_url = item["mediaUrl"].as_str().unwrap();
    let path_and_query = media_url
        .strip_prefix(fixture.harness.state.config.api_origin().as_str())
        .expect("absolute URL on the API origin");
    assert!(path_and_query.starts_with(&format!(
        "/overlay/media-board/media/{}?clientId={}&exp=",
        clip.media_asset_id.to_canonical(),
        alice.client_id.to_canonical()
    )));
    let exp: u64 = path_and_query
        .split("&exp=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(item["mediaUrlExpiresAt"], json!(exp * 1000));
    let (status, _) = call_app(&fixture.app, Method::GET, path_and_query, None, &[], None).await;
    assert_eq!(status, StatusCode::OK, "the signed URL plays");

    // A sound never leaves the soundboard: there is no route to remove one.
    let (status, _) = fixture
        .call(Method::DELETE, &entry_uri(sound.id), &alice.token, None)
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    // Writing it back with no category puts it in the default section.
    let (status, body) = fixture
        .call(
            Method::PUT,
            &entry_uri(clip.id),
            &alice.token,
            Some(json!({"volume": 175, "accelerator": "Ctrl+1"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entry"]["categoryId"], Value::Null);
    assert_eq!(
        fixture.soundboard(&alice.token).await["entries"][1]["categoryId"],
        Value::Null
    );

    // A deleted board item leaves the soundboard, the other stays.
    let (status, body) = fixture
        .call(
            Method::DELETE,
            &format!("/overlay/media-board/items/{}", clip.id.to_canonical()),
            &fixture.join(GuildRole::Admin, "Admin").await.token,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        item_ids(&fixture.soundboard(&alice.token).await),
        vec![sound.id.to_canonical()]
    );
}

/// Path and query of an absolute URL on the API origin.
fn path_of<'a>(fixture: &Fixture, url: &'a str) -> &'a str {
    let origin = fixture.harness.state.config.api_origin();
    url.strip_prefix(origin.as_str())
        .expect("absolute URL on the API origin")
}

/// Raw answer of an unauthenticated request (signed URLs carry no Bearer).
async fn fetch(fixture: &Fixture, method: Method, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let response = fixture.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, body.to_vec())
}

#[tokio::test]
async fn every_sound_carries_a_signed_audio_url() {
    let fixture = Fixture::new().await;
    let alice = fixture.join(GuildRole::Member, "Alice").await;
    let bob = fixture.join(GuildRole::Member, "Bob").await;
    let sound = fixture.item_aged("son.mp3", MediaKind::Audio, 1).await;
    let clip = fixture.item_aged("clip.mp4", MediaKind::Video, 2).await;

    let board = fixture.soundboard(&alice.token).await;
    let entries = board["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let mut audio_urls = Vec::new();
    for entry in entries {
        let item = &entry["item"];
        let media_url = item["mediaUrl"].as_str().unwrap();
        let audio_url = item["audioUrl"].as_str().expect("audioUrl on every sound");
        // The media URL with `/audio` after the asset: same client, `exp` and
        // `sig`, for a video as for an audio.
        let (media_path, query) = media_url.split_once('?').unwrap();
        assert_eq!(audio_url, format!("{media_path}/audio?{query}"));
        assert!(path_of(&fixture, audio_url).starts_with(&format!(
            "/overlay/media-board/media/{}/audio?clientId={}&exp=",
            item["assetId"].as_str().unwrap(),
            alice.client_id.to_canonical()
        )));
        audio_urls.push(path_of(&fixture, audio_url).to_owned());
    }
    // `mediaUrl` and `mediaUrlExpiresAt` keep their contract.
    assert!(entries[0]["item"]["mediaUrlExpiresAt"].is_u64());
    let (sound_audio, clip_audio) = (&audio_urls[0], &audio_urls[1]);

    // The audio's URL serves its file; the video's answers the ADTS stream
    // (`HEAD` runs no ffmpeg).
    let (status, headers, body) = fetch(&fixture, Method::GET, sound_audio).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"0123456789");
    assert_eq!(headers[header::CONTENT_TYPE], "audio/mpeg");
    let (status, headers, _) = fetch(&fixture, Method::HEAD, clip_audio).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "audio/aac");

    // Refused: Bob's signature under Alice's id, a signature of another asset,
    // an expired one.
    let bob_board = fixture.soundboard(&bob.token).await;
    let bob_sound = path_of(
        &fixture,
        bob_board["entries"][0]["item"]["audioUrl"]
            .as_str()
            .unwrap(),
    )
    .to_owned();
    let (status, _) = call_app(&fixture.app, Method::GET, &bob_sound, None, &[], None).await;
    assert_eq!(status, StatusCode::OK, "Bob's own URL plays for Bob");
    let stolen = bob_sound.replace(
        &bob.client_id.to_canonical(),
        &alice.client_id.to_canonical(),
    );
    let (status, body) = call_app(&fixture.app, Method::GET, &stolen, None, &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "media_url_invalid");

    let sound_key = sound.media_asset_id.to_canonical();
    let clip_key = clip.media_asset_id.to_canonical();
    let other_asset = sound_audio.replace(&sound_key, &clip_key);
    let (status, body) = call_app(&fixture.app, Method::GET, &other_asset, None, &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "media_url_invalid");

    let secret = fixture
        .harness
        .state
        .config
        .media_url_secret
        .expose_secret();
    let expired_at = u64::try_from(fixed_now().unix_timestamp()).unwrap() - 1;
    let client_key = alice.client_id.to_canonical();
    let expired_sig =
        crate::media_url::sign_board(secret.as_bytes(), &sound_key, &client_key, expired_at)
            .unwrap();
    let expired = format!(
        "/overlay/media-board/media/{sound_key}/audio?clientId={client_key}&exp={expired_at}&sig={expired_sig}"
    );
    let (status, body) = call_app(&fixture.app, Method::GET, &expired, None, &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "media_url_expired");

    // Without the signature, nothing.
    let unsigned = sound_audio.split('?').next().unwrap();
    let (status, body) = call_app(&fixture.app, Method::GET, unsigned, None, &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "media_url_invalid");
}

#[tokio::test]
async fn a_media_joins_the_soundboard_once_it_has_a_sound() {
    let fixture = Fixture::new().await;
    let alice = fixture.join(GuildRole::Member, "Alice").await;
    let old = fixture.item_aged("ancien.mp3", MediaKind::Audio, 10).await;
    assert_eq!(
        item_ids(&fixture.soundboard(&alice.token).await),
        vec![old.id.to_canonical()]
    );

    // Added to the board later: there, with no action from the member, first
    // (the newest) since the member set nothing.
    let new = fixture.item_aged("nouveau.mp3", MediaKind::Audio, 5).await;
    // Not offered: a picture, a live, and a video whose sound is not known yet
    // or that has none.
    fixture.item_aged("image.png", MediaKind::Image, 4).await;
    fixture.item_aged("live", MediaKind::Live, 3).await;
    let silent = fixture.item_aged("muet.mp4", MediaKind::Video, 2).await;
    fixture
        .harness
        .db
        .media_assets()
        .set_has_audio(silent.media_asset_id, false)
        .await
        .unwrap();
    let unknown = fixture.item_aged("inconnu.mp4", MediaKind::Video, 1).await;
    sqlx::query("UPDATE media_assets SET has_audio = NULL WHERE id = ?")
        .bind(unknown.media_asset_id.to_canonical())
        .execute(fixture.harness.db.pool())
        .await
        .unwrap();
    assert_eq!(
        item_ids(&fixture.soundboard(&alice.token).await),
        vec![new.id.to_canonical(), old.id.to_canonical()]
    );

    // The probe settles the video: it joins.
    fixture
        .harness
        .db
        .media_assets()
        .set_has_audio(unknown.media_asset_id, true)
        .await
        .unwrap();
    assert_eq!(
        item_ids(&fixture.soundboard(&alice.token).await),
        vec![
            unknown.id.to_canonical(),
            new.id.to_canonical(),
            old.id.to_canonical()
        ]
    );
    assert_eq!(fixture.pushes(), 0, "nothing was written");
}

/// A sound whose media is downloaded again (a forced refresh keeps the asset
/// row and its sound) is being imported while that runs; if the download
/// fails, the media will never be ready: listed as failed, not as an import
/// that never ends.
#[tokio::test]
async fn a_sound_whose_import_failed_is_not_listed_as_processing() {
    let fixture = Fixture::new().await;
    let alice = fixture.join(GuildRole::Member, "Alice").await;
    let sound = fixture.item_aged("son.mp3", MediaKind::Audio, 1).await;
    let item = |board: &Value| board["entries"][0]["item"].clone();
    let ready = item(&fixture.soundboard(&alice.token).await);
    assert_eq!(
        (&ready["processing"], &ready["failed"]),
        (&json!(false), &json!(false))
    );

    let assets = fixture.harness.db.media_assets();
    assets
        .update_status(sound.media_asset_id, MediaStatus::Processing, None)
        .await
        .unwrap();
    let importing = item(&fixture.soundboard(&alice.token).await);
    assert_eq!(
        (&importing["processing"], &importing["failed"]),
        (&json!(true), &json!(false))
    );

    assets
        .update_status(
            sound.media_asset_id,
            MediaStatus::Failed,
            Some("[DOWNLOAD_FAILED] 404"),
        )
        .await
        .unwrap();
    let failed = item(&fixture.soundboard(&alice.token).await);
    assert_eq!(
        (&failed["processing"], &failed["failed"]),
        (&json!(false), &json!(true)),
        "a failed import is not an import in progress"
    );
}

#[tokio::test]
async fn categories_are_renamed_reordered_and_deleted() {
    let fixture = Fixture::new().await;
    let alice = fixture.join(GuildRole::Member, "Alice").await;
    let a = fixture.item("a.mp3", MediaKind::Audio).await;
    let b = fixture.item("b.mp3", MediaKind::Audio).await;
    let mut categories = Vec::new();
    for name in ["Un", "Deux"] {
        let (status, body) = fixture
            .call(
                Method::POST,
                "/overlay/soundboard/categories",
                &alice.token,
                Some(json!({"name": name})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["category"]["randomAccelerator"], Value::Null);
        categories.push(body["category"]["id"].as_str().unwrap().to_owned());
    }
    let (status, body) = fixture
        .call(
            Method::POST,
            "/overlay/soundboard/categories",
            &alice.token,
            Some(json!({"name": "Un"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "category_name_taken");

    for item in [&a, &b] {
        let (status, _) = fixture
            .call(
                Method::PUT,
                &entry_uri(item.id),
                &alice.token,
                Some(json!({"categoryId": categories[0]})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    // PATCH: a missing field keeps its value, `null` clears the shortcut.
    let (status, body) = fixture
        .call(
            Method::PATCH,
            &category_uri(&categories[0]),
            &alice.token,
            Some(json!({"randomAccelerator": "Ctrl+R"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["category"]["name"], "Un");
    assert_eq!(body["category"]["randomAccelerator"], "Ctrl+R");
    let (status, body) = fixture
        .call(
            Method::PATCH,
            &category_uri(&categories[0]),
            &alice.token,
            Some(json!({"name": "Premier"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["category"]["name"], "Premier");
    assert_eq!(body["category"]["randomAccelerator"], "Ctrl+R");
    let (status, body) = fixture
        .call(
            Method::PATCH,
            &category_uri(&categories[0]),
            &alice.token,
            Some(json!({"randomAccelerator": null})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["category"]["randomAccelerator"], Value::Null);
    let (status, body) = fixture
        .call(
            Method::PATCH,
            &category_uri(&categories[0]),
            &alice.token,
            Some(json!({"name": "Deux"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "category_name_taken");

    // The order names exactly the member's categories and sounds.
    let (status, body) = fixture
        .call(
            Method::PUT,
            "/overlay/soundboard/order",
            &alice.token,
            Some(json!({"categories": [categories[1]], "entries": [b.id, a.id]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "order_mismatch");
    let (status, body) = fixture
        .call(
            Method::PUT,
            "/overlay/soundboard/order",
            &alice.token,
            Some(json!({"categories": [categories[1], categories[0]], "entries": [b.id, a.id]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"updated": true}));
    let board = fixture.soundboard(&alice.token).await;
    assert_eq!(
        item_ids(&board),
        vec![b.id.to_canonical(), a.id.to_canonical()]
    );
    assert_eq!(board["categories"][0]["id"], categories[1].as_str());
    assert_eq!(board["categories"][0]["position"], 0);
    assert_eq!(board["categories"][1]["position"], 1);

    // Deleting a category leaves its sounds unsorted.
    let (status, body) = fixture
        .call(
            Method::DELETE,
            &category_uri(&categories[0]),
            &alice.token,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"categoryId": categories[0], "deleted": true}));
    let board = fixture.soundboard(&alice.token).await;
    assert_eq!(board["categories"].as_array().unwrap().len(), 1);
    assert_eq!(board["entries"][0]["categoryId"], Value::Null);
    assert_eq!(board["entries"][1]["categoryId"], Value::Null);
    let (status, body) = fixture
        .call(
            Method::DELETE,
            &category_uri(&categories[0]),
            &alice.token,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "category_not_found");
}

#[tokio::test]
async fn members_never_see_or_touch_each_others_soundboard() {
    let fixture = Fixture::new().await;
    let alice = fixture.join(GuildRole::Member, "Alice").await;
    let bob = fixture.join(GuildRole::Member, "Bob").await;
    let sound = fixture.item("son.mp3", MediaKind::Audio).await;
    let (_, body) = fixture
        .call(
            Method::POST,
            "/overlay/soundboard/categories",
            &alice.token,
            Some(json!({"name": "Memes"})),
        )
        .await;
    let alices = body["category"]["id"].as_str().unwrap().to_owned();
    let (status, _) = fixture
        .call(
            Method::PUT,
            &entry_uri(sound.id),
            &alice.token,
            Some(json!({"categoryId": alices, "accelerator": "Ctrl+K"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Bob has the same media, with none of Alice's settings.
    let bobs_board = fixture.soundboard(&bob.token).await;
    assert_eq!(bobs_board["categories"], json!([]));
    assert_eq!(item_ids(&bobs_board), vec![sound.id.to_canonical()]);
    assert_eq!(bobs_board["entries"][0]["categoryId"], Value::Null);
    assert_eq!(bobs_board["entries"][0]["accelerator"], Value::Null);

    // Bob cannot use, rename or delete Alice's category.
    let (status, body) = fixture
        .call(
            Method::PUT,
            &entry_uri(sound.id),
            &bob.token,
            Some(json!({"categoryId": alices})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "category_not_found");
    let (status, body) = fixture
        .call(
            Method::PATCH,
            &category_uri(&alices),
            &bob.token,
            Some(json!({"name": "Volée"})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "category_not_found");
    let (status, _) = fixture
        .call(Method::DELETE, &category_uri(&alices), &bob.token, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Bob's order cannot name Alice's sounds.
    let (status, body) = fixture
        .call(
            Method::PUT,
            "/overlay/soundboard/order",
            &bob.token,
            Some(json!({"categories": [alices], "entries": [sound.id]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "order_mismatch");
    // Bob may use the shortcut Alice uses.
    let (status, body) = fixture
        .call(
            Method::PUT,
            &entry_uri(sound.id),
            &bob.token,
            Some(json!({"accelerator": "Ctrl+K", "volume": 0})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let alices_board = fixture.soundboard(&alice.token).await;
    assert_eq!(item_ids(&alices_board), vec![sound.id.to_canonical()]);
    assert_eq!(alices_board["entries"][0]["categoryId"], alices.as_str());
    assert_eq!(alices_board["entries"][0]["accelerator"], "Ctrl+K");
    assert_eq!(alices_board["entries"][0]["volume"], 100);
    assert_eq!(alices_board["categories"][0]["name"], "Memes");
}

#[tokio::test]
async fn shortcut_conflicts_and_the_category_cap_are_refused() {
    let fixture = Fixture::new().await;
    let alice = fixture.join(GuildRole::Member, "Alice").await;
    let first = fixture.item_aged("un.mp3", MediaKind::Audio, 1).await;
    let second = fixture.item_aged("deux.mp3", MediaKind::Audio, 2).await;
    let (status, _) = fixture
        .call(
            Method::PUT,
            &entry_uri(first.id),
            &alice.token,
            Some(json!({"accelerator": "Ctrl+K"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = fixture
        .call(
            Method::PUT,
            &entry_uri(second.id),
            &alice.token,
            Some(json!({"accelerator": "ctrl+k"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "accelerator_taken");
    let (status, body) = fixture
        .call(
            Method::POST,
            "/overlay/soundboard/categories",
            &alice.token,
            Some(json!({"name": "Memes", "randomAccelerator": "CTRL+K"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "accelerator_taken");
    let (status, body) = fixture
        .call(
            Method::POST,
            "/overlay/soundboard/categories",
            &alice.token,
            Some(json!({"name": "Memes"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let memes = body["category"]["id"].as_str().unwrap().to_owned();
    let (status, body) = fixture
        .call(
            Method::PATCH,
            &category_uri(&memes),
            &alice.token,
            Some(json!({"randomAccelerator": "Ctrl+K"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "accelerator_taken");
    assert_eq!(
        fixture.soundboard(&alice.token).await["entries"][1]["accelerator"],
        Value::Null,
        "the refused sound kept no shortcut"
    );

    // Cap: the categories are created directly, the route answers 409.
    let soundboard = fixture.harness.db.soundboard();
    for index in 1..SOUNDBOARD_MAX_CATEGORIES {
        soundboard
            .create_category(alice.member_id, &format!("C{index}"), None, fixed_now())
            .await
            .unwrap()
            .unwrap();
    }
    let pushes = fixture.pushes();
    let (status, body) = fixture
        .call(
            Method::POST,
            "/overlay/soundboard/categories",
            &alice.token,
            Some(json!({"name": "Une de trop"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "soundboard_categories_full");
    assert_eq!(fixture.pushes(), pushes, "a refused write pushes nothing");
}

#[tokio::test]
async fn unusable_items_and_payloads_are_refused_before_any_write() {
    let fixture = Fixture::new().await;
    let alice = fixture.join(GuildRole::Member, "Alice").await;
    let sound = fixture.item("son.mp3", MediaKind::Audio).await;
    let picture = fixture.item("image.png", MediaKind::Image).await;
    let live = fixture.item("live", MediaKind::Live).await;
    let silent = fixture.item("muet.mp4", MediaKind::Video).await;
    fixture
        .harness
        .db
        .media_assets()
        .set_has_audio(silent.media_asset_id, false)
        .await
        .unwrap();
    let other_guild = fixture.harness.second_guild("Ailleurs").await;
    let foreign = fixture
        .item_in(&other_guild, "ailleurs.mp3", MediaKind::Audio)
        .await;

    for (uri, status, code) in [
        (
            entry_uri(foreign.id),
            StatusCode::NOT_FOUND,
            "item_not_found",
        ),
        (
            entry_uri(MediaBoardItemId::new_v4()),
            StatusCode::NOT_FOUND,
            "item_not_found",
        ),
        (
            "/overlay/soundboard/entries/pas-un-uuid".to_owned(),
            StatusCode::NOT_FOUND,
            "item_not_found",
        ),
        (
            entry_uri(picture.id),
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_audible",
        ),
        (
            entry_uri(live.id),
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_audible",
        ),
        (
            entry_uri(silent.id),
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_audible",
        ),
    ] {
        let (got, body) = fixture
            .call(Method::PUT, &uri, &alice.token, Some(json!({})))
            .await;
        assert_eq!(got, status, "{uri}: {body}");
        assert_eq!(body["error"], code, "{uri}");
    }

    let invalid_entries = [
        json!({"volume": 201}),
        json!({"volume": -1}),
        json!({"volume": 50.5}),
        json!({"volume": "fort"}),
        json!({"accelerator": "   "}),
        json!({"accelerator": "K".repeat(65)}),
        json!({"categoryId": "pas-un-uuid"}),
    ];
    for payload in invalid_entries {
        let (status, body) = fixture
            .call(
                Method::PUT,
                &entry_uri(sound.id),
                &alice.token,
                Some(payload.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}: {body}");
        assert_eq!(body["error"], "invalid_payload", "{payload}");
    }
    let (status, body) = fixture
        .call(
            Method::PUT,
            &entry_uri(sound.id),
            &alice.token,
            Some(json!({"volume": 200, "accelerator": "K".repeat(64)})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "the bounds themselves fit: {body}");
    let (status, body) = fixture
        .call(
            Method::PUT,
            &entry_uri(sound.id),
            &alice.token,
            Some(json!({"categoryId": lc_domain::SoundboardCategoryId::new_v4()})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "category_not_found");

    for payload in [
        json!({}),
        json!({"name": "  "}),
        json!({"name": "x".repeat(65)}),
        json!({"name": "Memes", "randomAccelerator": ""}),
    ] {
        let (status, body) = fixture
            .call(
                Method::POST,
                "/overlay/soundboard/categories",
                &alice.token,
                Some(payload.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}: {body}");
        assert_eq!(body["error"], "invalid_payload");
    }
    let (status, body) = fixture
        .call(
            Method::POST,
            "/overlay/soundboard/categories",
            &alice.token,
            Some(json!({"name": "x".repeat(64)})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let category = body["category"]["id"].as_str().unwrap().to_owned();
    for payload in [json!({"name": ""}), json!({"randomAccelerator": "\u{7}"})] {
        let (status, body) = fixture
            .call(
                Method::PATCH,
                &category_uri(&category),
                &alice.token,
                Some(payload.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}: {body}");
    }
    let (status, body) = fixture
        .call(
            Method::PATCH,
            &category_uri("pas-un-uuid"),
            &alice.token,
            Some(json!({"name": "Autre"})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "category_not_found");

    for payload in [
        json!({"entries": []}),
        json!({"categories": []}),
        json!({"categories": [category], "entries": ["pas-un-uuid"]}),
        json!({"categories": ["pas-un-uuid"], "entries": [sound.id]}),
    ] {
        let (status, body) = fixture
            .call(
                Method::PUT,
                "/overlay/soundboard/order",
                &alice.token,
                Some(payload.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}: {body}");
    }

    // Nothing above was written except the sound and the category accepted.
    let board = fixture.soundboard(&alice.token).await;
    assert_eq!(item_ids(&board), vec![sound.id.to_canonical()]);
    assert_eq!(board["entries"][0]["volume"], 200);
    assert_eq!(board["categories"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn guests_devices_without_member_and_hidden_boards_are_refused() {
    let fixture = Fixture::new().await;
    let guest = fixture.join(GuildRole::Guest, "Invité").await;
    let member = fixture.join(GuildRole::Member, "Léa").await;
    fixture.device("sans-membre", None).await;
    let sound = fixture.item("son.mp3", MediaKind::Audio).await;
    let writes = |token: &str| {
        let token = token.to_owned();
        let entry = entry_uri(sound.id);
        let category = category_uri(&lc_domain::SoundboardCategoryId::new_v4().to_canonical());
        vec![
            (Method::PUT, entry, token.clone(), Some(json!({}))),
            (
                Method::POST,
                "/overlay/soundboard/categories".to_owned(),
                token.clone(),
                Some(json!({"name": "X"})),
            ),
            (
                Method::PATCH,
                category.clone(),
                token.clone(),
                Some(json!({"name": "X"})),
            ),
            (Method::DELETE, category, token.clone(), None),
            (
                Method::PUT,
                "/overlay/soundboard/order".to_owned(),
                token,
                Some(json!({"categories": [], "entries": []})),
            ),
        ]
    };

    // No token at all.
    let (status, _) = call_app(
        &fixture.app,
        Method::GET,
        "/overlay/soundboard",
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A guest reads nothing and writes nothing, even with a bad payload.
    let (status, body) = fixture
        .call(Method::GET, "/overlay/soundboard", &guest.token, None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "member_required");
    for (method, uri, token, _) in writes(&guest.token) {
        let (status, body) = fixture
            .call(
                method.clone(),
                &uri,
                &token,
                Some(json!({"volume": "faux"})),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(body["error"], "read_only_session", "{method} {uri}");
    }

    // A device without a member has no soundboard.
    let (status, body) = fixture
        .call(Method::GET, "/overlay/soundboard", "sans-membre", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "member_required");
    for (method, uri, token, payload) in writes("sans-membre") {
        let (status, body) = fixture.call(method.clone(), &uri, &token, payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(body["error"], "member_required", "{method} {uri}");
    }

    // A member whose role may not view the board has no soundboard either.
    let mut rights = fixture.harness.state.rights.snapshot();
    rights.set_override(
        Surface::Overlay,
        Action::ViewBoard,
        RightsRole::Member,
        false,
    );
    fixture.harness.state.rights.replace(rights);
    let (status, body) = fixture
        .call(Method::GET, "/overlay/soundboard", &member.token, None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "forbidden");
    for (method, uri, token, payload) in writes(&member.token) {
        let (status, body) = fixture.call(method.clone(), &uri, &token, payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(body["error"], "forbidden", "{method} {uri}");
    }

    assert_eq!(fixture.pushes(), 0, "no refused request pushed anything");
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM soundboard_entries) \
              + (SELECT COUNT(*) FROM soundboard_categories)",
    )
    .fetch_one(fixture.harness.db.pool())
    .await
    .unwrap();
    assert_eq!(rows, 0, "no refused request wrote anything");
}

#[tokio::test]
async fn every_change_is_pushed_to_the_members_devices_only() {
    let fixture = Fixture::new().await;
    let alice = fixture.join(GuildRole::Member, "Alice").await;
    let bob = fixture.join(GuildRole::Member, "Bob").await;
    let desktop = fixture.device("bureau-alice", Some(alice.member_id)).await;
    let revoked = fixture.device("ancien-alice", Some(alice.member_id)).await;
    fixture
        .harness
        .db
        .overlay_clients()
        .revoke(revoked, fixed_now())
        .await
        .unwrap();
    let sound = fixture.item("son.mp3", MediaKind::Audio).await;
    let mut alices_devices = vec![alice.client_id.as_uuid(), desktop.as_uuid()];
    alices_devices.sort();

    let (_, body) = fixture
        .call(
            Method::POST,
            "/overlay/soundboard/categories",
            &alice.token,
            Some(json!({"name": "Memes"})),
        )
        .await;
    let memes = body["category"]["id"].as_str().unwrap().to_owned();
    let writes = [
        (
            Method::PUT,
            entry_uri(sound.id),
            Some(json!({"categoryId": memes})),
        ),
        (
            Method::PATCH,
            category_uri(&memes),
            Some(json!({"name": "Rires"})),
        ),
        (
            Method::PUT,
            "/overlay/soundboard/order".to_owned(),
            Some(json!({"categories": [memes], "entries": [sound.id]})),
        ),
        (Method::DELETE, category_uri(&memes), None),
    ];
    for (method, uri, payload) in writes {
        let (status, body) = fixture
            .call(method.clone(), &uri, &alice.token, payload)
            .await;
        assert!(status.is_success(), "{method} {uri}: {body}");
    }
    // GET and a delete that removes nothing push nothing.
    fixture.soundboard(&alice.token).await;
    let (status, _) = fixture
        .call(Method::DELETE, &category_uri(&memes), &alice.token, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The category creation and the four writes: one push each.
    let pushes = fixture.hub.targeted();
    assert_eq!(pushes.len(), 5, "one push per change: {pushes:?}");
    for (guild_id, mut clients, message) in pushes {
        assert_eq!(guild_id, fixture.harness.guild_id);
        clients.sort();
        assert_eq!(clients, alices_devices, "Alice's active devices only");
        assert!(!clients.contains(&bob.client_id.as_uuid()));
        match message {
            ServerMessage::SoundboardChanged(payload) => {
                assert_eq!(payload.guild_id, fixture.harness.guild_id.as_str());
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert!(
        fixture.hub.broadcasts().is_empty(),
        "nothing goes to the whole guild"
    );
}
