//! Members' soundboards (migrations 0031 and 0032, `SoundboardRepository`).
//!
//! Protects: a member's soundboard lists every media of their guild's board
//! that has a sound (an image, a silent video, a live, a media whose sound is
//! unknown and another guild's media are not offered), a sound nobody set has
//! the defaults and comes after the others in the board's order, setting a
//! sound or reordering keeps what the member sees where it was, a soundboard
//! belongs to one member (settings and order never cross members), a shortcut
//! is unique per member across sounds and categories (without ASCII case), the
//! category cap holds exactly at its boundary, and the cascades: a deleted
//! board item or member takes its sounds, a deleted category leaves its sounds
//! unsorted.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use lc_db::{CategoryEdit, Db, EntrySettings, SoundboardRefusal};
use lc_domain::entities::{GuildMember, MediaAsset, MediaBoardItem};
use lc_domain::enums::{GuildRole, MediaKind, MediaStatus};
use lc_domain::ids::{GuildId, GuildMemberId, MediaBoardItemId, SoundboardCategoryId};
use lc_domain::soundboard::SOUNDBOARD_MAX_CATEGORIES;

const GUILD: &str = "123456789012345678";
const OTHER_GUILD: &str = "987654321098765432";

async fn member(db: &Db, guild_id: &GuildId, name: &str) -> GuildMemberId {
    let member = GuildMember {
        id: GuildMemberId::new_v4(),
        guild_id: guild_id.clone(),
        display_name: name.to_owned(),
        avatar: None,
        role: GuildRole::Member,
        created_at: common::now(),
        removed_at: None,
        discord_user_id: None,
        profile_custom: true,
        discord_synced_at: None,
    };
    db.guild_members().create(&member).await.unwrap();
    member.id
}

/// An asset of `kind` with the sound its kind says: an audio and a video have
/// one, a picture and a live (no file) do not, or it is not known.
async fn asset(db: &Db, hash: &str, kind: MediaKind) -> MediaAsset {
    let mut asset = common::sample_asset(hash, common::now());
    asset.kind = kind;
    db.media_assets().insert(&asset).await.unwrap();
    match kind {
        MediaKind::Audio | MediaKind::Video => {
            db.media_assets()
                .set_has_audio(asset.id, true)
                .await
                .unwrap();
        }
        MediaKind::Image => {
            db.media_assets()
                .set_has_audio(asset.id, false)
                .await
                .unwrap();
        }
        MediaKind::Live => {}
    }
    asset
}

/// A board item of `guild_id` whose media is of `kind`, added `age` seconds
/// before the others (the board lists the newest first).
async fn board_item_aged(
    db: &Db,
    guild_id: &GuildId,
    hash: &str,
    kind: MediaKind,
    age: i64,
) -> MediaBoardItem {
    let asset = asset(db, hash, kind).await;
    let mut item = common::sample_board_item(guild_id, asset.id, common::now());
    item.created_at = common::date(common::NOW_MS - age * 1_000);
    db.media_board().create(&item).await.unwrap();
    item
}

/// Same, all added at the same moment (the board then breaks the tie by id).
async fn board_item(db: &Db, guild_id: &GuildId, hash: &str, kind: MediaKind) -> MediaBoardItem {
    board_item_aged(db, guild_id, hash, kind, 0).await
}

/// How many sounds the member set (`soundboard_entries` rows).
async fn rows(db: &Db, member_id: GuildMemberId) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM soundboard_entries WHERE member_id = ?")
        .bind(member_id.to_canonical())
        .fetch_one(db.pool())
        .await
        .unwrap()
}

fn settings(accelerator: Option<&str>) -> EntrySettings<'_> {
    EntrySettings {
        category_id: None,
        volume_percent: 100,
        accelerator,
    }
}

async fn put(
    db: &Db,
    member_id: GuildMemberId,
    item_id: MediaBoardItemId,
    settings: EntrySettings<'_>,
) -> Result<lc_domain::SoundboardEntry, SoundboardRefusal> {
    db.soundboard()
        .put_entry(member_id, item_id, settings, common::now())
        .await
        .unwrap()
}

async fn category(
    db: &Db,
    member_id: GuildMemberId,
    name: &str,
    accelerator: Option<&str>,
) -> Result<lc_domain::SoundboardCategory, SoundboardRefusal> {
    db.soundboard()
        .create_category(member_id, name, accelerator, common::now())
        .await
        .unwrap()
}

async fn listed_items(db: &Db, member_id: GuildMemberId) -> Vec<MediaBoardItemId> {
    db.soundboard()
        .entries(member_id)
        .await
        .unwrap()
        .into_iter()
        .map(|view| view.entry.item_id)
        .collect()
}

async fn listed_categories(db: &Db, member_id: GuildMemberId) -> Vec<SoundboardCategoryId> {
    db.soundboard()
        .categories(member_id)
        .await
        .unwrap()
        .into_iter()
        .map(|category| category.id)
        .collect()
}

#[tokio::test]
async fn a_soundboard_belongs_to_its_member() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;
    let sound = board_item_aged(&db, &guild, "son", MediaKind::Audio, 1).await;
    let clip = board_item_aged(&db, &guild, "clip", MediaKind::Video, 2).await;
    let memes = category(&db, alice, "Memes", None).await.unwrap();

    // Alice sets her sounds; Bob has the same board and sets one of his own.
    put(
        &db,
        alice,
        clip.id,
        EntrySettings {
            category_id: Some(memes.id),
            volume_percent: 150,
            accelerator: Some("Ctrl+1"),
        },
    )
    .await
    .unwrap();
    put(&db, bob, sound.id, settings(Some("Ctrl+1")))
        .await
        .unwrap();

    let alices = db.soundboard().entries(alice).await.unwrap();
    let bobs = db.soundboard().entries(bob).await.unwrap();
    // Alice put the clip in her category; the sound before it stayed as it was.
    assert_eq!(
        alices
            .iter()
            .map(|view| view.entry.item_id)
            .collect::<Vec<_>>(),
        vec![sound.id, clip.id]
    );
    assert_eq!(alices[0].entry.accelerator, None);
    assert_eq!(alices[1].entry.category_id, Some(memes.id));
    assert_eq!(alices[1].entry.volume_percent, 150);
    assert_eq!(alices[1].entry.accelerator.as_deref(), Some("Ctrl+1"));
    // Bob sees none of it, only what he set himself.
    assert_eq!(
        bobs.iter()
            .map(|view| view.entry.item_id)
            .collect::<Vec<_>>(),
        vec![sound.id, clip.id]
    );
    assert_eq!(bobs[0].entry.accelerator.as_deref(), Some("Ctrl+1"));
    assert_eq!(bobs[1].entry.category_id, None);
    assert_eq!(bobs[1].entry.volume_percent, 100);
    assert_eq!(bobs[1].entry.accelerator, None);
    assert!(listed_categories(&db, bob).await.is_empty());
}

#[tokio::test]
async fn every_board_media_with_a_sound_is_in_the_soundboard_from_the_start() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let other_guild = common::guild(OTHER_GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let sound = board_item_aged(&db, &guild, "son", MediaKind::Audio, 3).await;
    let clip = board_item_aged(&db, &guild, "clip", MediaKind::Video, 4).await;
    // Not offered: a picture, a live, a video without a sound, a video whose
    // sound is not known yet and another guild's media.
    board_item_aged(&db, &guild, "image", MediaKind::Image, 1).await;
    board_item_aged(&db, &guild, "live", MediaKind::Live, 2).await;
    let silent = board_item_aged(&db, &guild, "muet", MediaKind::Video, 5).await;
    db.media_assets()
        .set_has_audio(silent.media_asset_id, false)
        .await
        .unwrap();
    let unknown = board_item_aged(&db, &guild, "inconnu", MediaKind::Video, 6).await;
    sqlx::query("UPDATE media_assets SET has_audio = NULL WHERE id = ?")
        .bind(unknown.media_asset_id.to_canonical())
        .execute(db.pool())
        .await
        .unwrap();
    board_item_aged(&db, &other_guild, "ailleurs", MediaKind::Audio, 0).await;

    let views = db.soundboard().entries(alice).await.unwrap();
    // The board's order, newest first; nothing was set by the member.
    assert_eq!(
        views
            .iter()
            .map(|view| view.entry.item_id)
            .collect::<Vec<_>>(),
        vec![sound.id, clip.id]
    );
    for (rank, view) in views.iter().enumerate() {
        assert_eq!(view.entry.member_id, alice);
        assert_eq!(view.entry.position, i64::try_from(rank).unwrap());
        assert_eq!(view.entry.category_id, None);
        assert_eq!(view.entry.volume_percent, 100);
        assert_eq!(view.entry.accelerator, None);
    }
    assert_eq!(rows(&db, alice).await, 0, "listing writes nothing");

    // The sound of a media is settled later: the soundboard follows.
    db.media_assets()
        .set_has_audio(silent.media_asset_id, true)
        .await
        .unwrap();
    db.media_assets()
        .set_has_audio(clip.media_asset_id, false)
        .await
        .unwrap();
    assert_eq!(listed_items(&db, alice).await, vec![sound.id, silent.id]);
    // A member of a guild with no such media has an empty soundboard.
    let carol = member(&db, &common::guild("111111111111111111"), "Carol").await;
    assert!(listed_items(&db, carol).await.is_empty());
}

#[tokio::test]
async fn a_new_board_media_comes_after_the_sounds_the_member_set() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let old = board_item_aged(&db, &guild, "ancien", MediaKind::Audio, 20).await;
    let older = board_item_aged(&db, &guild, "plus ancien", MediaKind::Audio, 30).await;
    put(&db, alice, older.id, settings(Some("Ctrl+O")))
        .await
        .unwrap();
    // Two media added to the board since come after, the newest first. The
    // sound the member set and the one before it keep their place.
    let new = board_item_aged(&db, &guild, "nouveau", MediaKind::Audio, 10).await;
    let newer = board_item_aged(&db, &guild, "plus nouveau", MediaKind::Audio, 5).await;

    assert_eq!(
        listed_items(&db, alice).await,
        vec![old.id, older.id, newer.id, new.id]
    );
}

#[tokio::test]
async fn setting_a_sound_keeps_it_and_the_ones_before_it_where_they_were() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;
    let items = [
        board_item_aged(&db, &guild, "un", MediaKind::Audio, 1)
            .await
            .id,
        board_item_aged(&db, &guild, "deux", MediaKind::Audio, 2)
            .await
            .id,
        board_item_aged(&db, &guild, "trois", MediaKind::Audio, 3)
            .await
            .id,
        board_item_aged(&db, &guild, "quatre", MediaKind::Audio, 4)
            .await
            .id,
    ];
    assert_eq!(listed_items(&db, alice).await, items);

    // The third sound is set: it does not jump above the two before it, and
    // the fourth is still unset.
    put(&db, alice, items[2], settings(Some("Ctrl+3")))
        .await
        .unwrap();
    assert_eq!(listed_items(&db, alice).await, items);
    assert_eq!(rows(&db, alice).await, 3);
    let views = db.soundboard().entries(alice).await.unwrap();
    assert_eq!(views[2].entry.accelerator.as_deref(), Some("Ctrl+3"));
    for view in [&views[0], &views[1], &views[3]] {
        assert_eq!(view.entry.accelerator, None);
        assert_eq!(view.entry.volume_percent, 100);
        assert_eq!(view.entry.category_id, None);
    }

    // The first one, already a row, is only edited; the last one is set.
    put(&db, alice, items[0], settings(None)).await.unwrap();
    assert_eq!(rows(&db, alice).await, 3);
    put(&db, alice, items[3], settings(None)).await.unwrap();
    assert_eq!(rows(&db, alice).await, 4);
    assert_eq!(listed_items(&db, alice).await, items);

    // Bob's soundboard is untouched.
    assert_eq!(rows(&db, bob).await, 0);
    assert_eq!(listed_items(&db, bob).await, items);
}

#[tokio::test]
async fn an_edited_sound_keeps_its_place() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let first = board_item_aged(&db, &guild, "un", MediaKind::Audio, 1).await;
    let second = board_item_aged(&db, &guild, "deux", MediaKind::Audio, 2).await;
    let memes = category(&db, alice, "Memes", None).await.unwrap();

    let created = put(&db, alice, first.id, settings(None)).await.unwrap();
    assert_eq!(created.position, 0);
    assert_eq!(created.volume_percent, 100);
    assert_eq!(created.category_id, None);
    assert_eq!(created.accelerator, None);
    assert_eq!(created.member_id, alice);
    assert_eq!(created.created_at, common::now());
    assert_eq!(
        put(&db, alice, second.id, settings(None))
            .await
            .unwrap()
            .position,
        1
    );

    // Rewriting the first sound changes its settings, not its place.
    let edited = put(
        &db,
        alice,
        first.id,
        EntrySettings {
            category_id: Some(memes.id),
            volume_percent: 200,
            accelerator: Some("Ctrl+1"),
        },
    )
    .await
    .unwrap();
    assert_eq!(edited.position, 0);
    assert_eq!(edited.category_id, Some(memes.id));
    assert_eq!(edited.volume_percent, 200);
    assert_eq!(edited.accelerator.as_deref(), Some("Ctrl+1"));
    let views = db.soundboard().entries(alice).await.unwrap();
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].entry, edited);

    // A sound written back to no category and no shortcut loses both.
    let cleared = put(
        &db,
        alice,
        first.id,
        EntrySettings {
            category_id: None,
            volume_percent: 0,
            accelerator: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(cleared.category_id, None);
    assert_eq!(cleared.accelerator, None);
    assert_eq!(cleared.volume_percent, 0);
}

#[tokio::test]
async fn only_audible_items_of_the_members_guild_can_be_set() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let other_guild = common::guild(OTHER_GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let foreign = board_item(&db, &other_guild, "ailleurs", MediaKind::Audio).await;
    let picture = board_item(&db, &guild, "image", MediaKind::Image).await;
    let live = board_item(&db, &guild, "live", MediaKind::Live).await;
    let silent = board_item(&db, &guild, "muet", MediaKind::Video).await;
    db.media_assets()
        .set_has_audio(silent.media_asset_id, false)
        .await
        .unwrap();
    let unknown = board_item(&db, &guild, "inconnu", MediaKind::Video).await;
    sqlx::query("UPDATE media_assets SET has_audio = NULL WHERE id = ?")
        .bind(unknown.media_asset_id.to_canonical())
        .execute(db.pool())
        .await
        .unwrap();
    let clip = board_item(&db, &guild, "clip", MediaKind::Video).await;

    assert_eq!(
        put(&db, alice, foreign.id, settings(None)).await,
        Err(SoundboardRefusal::ItemNotFound)
    );
    assert_eq!(
        put(&db, alice, MediaBoardItemId::new_v4(), settings(None)).await,
        Err(SoundboardRefusal::ItemNotFound)
    );
    for refused in [picture.id, live.id, silent.id, unknown.id] {
        assert_eq!(
            put(&db, alice, refused, settings(None)).await,
            Err(SoundboardRefusal::NotAudible)
        );
    }
    assert_eq!(rows(&db, alice).await, 0, "a refusal writes nothing");
    put(&db, alice, clip.id, settings(None)).await.unwrap();
    assert_eq!(listed_items(&db, alice).await, vec![clip.id]);
}

#[tokio::test]
async fn a_sound_only_goes_into_one_of_its_members_categories() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;
    let sound = board_item(&db, &guild, "son", MediaKind::Audio).await;
    let bobs = category(&db, bob, "Les miennes", None).await.unwrap();

    for category_id in [bobs.id, SoundboardCategoryId::new_v4()] {
        let refused = put(
            &db,
            alice,
            sound.id,
            EntrySettings {
                category_id: Some(category_id),
                volume_percent: 100,
                accelerator: None,
            },
        )
        .await;
        assert_eq!(refused, Err(SoundboardRefusal::CategoryNotFound));
    }
    assert_eq!(rows(&db, alice).await, 0);
    assert_eq!(
        db.soundboard().entries(alice).await.unwrap()[0]
            .entry
            .category_id,
        None
    );
}

#[tokio::test]
async fn a_shortcut_is_unique_per_member_across_sounds_and_categories() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;
    let first = board_item(&db, &guild, "un", MediaKind::Audio).await;
    let second = board_item(&db, &guild, "deux", MediaKind::Audio).await;

    put(&db, alice, first.id, settings(Some("Ctrl+K")))
        .await
        .unwrap();
    // Same sound, same shortcut: still its own.
    put(&db, alice, first.id, settings(Some("Ctrl+K")))
        .await
        .unwrap();
    // Another sound, same shortcut in another case.
    assert_eq!(
        put(&db, alice, second.id, settings(Some("ctrl+k"))).await,
        Err(SoundboardRefusal::AcceleratorTaken)
    );
    // A category cannot take a sound's shortcut.
    assert_eq!(
        category(&db, alice, "Memes", Some("CTRL+K")).await,
        Err(SoundboardRefusal::AcceleratorTaken)
    );
    let memes = category(&db, alice, "Memes", Some("Ctrl+J")).await.unwrap();
    // A sound cannot take a category's shortcut.
    assert_eq!(
        put(&db, alice, second.id, settings(Some("ctrl+J"))).await,
        Err(SoundboardRefusal::AcceleratorTaken)
    );
    // A category keeps its own shortcut, cannot take a sound's.
    let kept = db
        .soundboard()
        .update_category(
            alice,
            memes.id,
            CategoryEdit {
                name: None,
                random_accelerator: Some(Some("Ctrl+J")),
            },
        )
        .await
        .unwrap();
    assert_eq!(kept.unwrap().random_accelerator.as_deref(), Some("Ctrl+J"));
    let taken = db
        .soundboard()
        .update_category(
            alice,
            memes.id,
            CategoryEdit {
                name: None,
                random_accelerator: Some(Some("Ctrl+k")),
            },
        )
        .await
        .unwrap();
    assert_eq!(taken, Err(SoundboardRefusal::AcceleratorTaken));
    // Two categories cannot share a shortcut either.
    assert_eq!(
        category(&db, alice, "Autres", Some("ctrl+j")).await,
        Err(SoundboardRefusal::AcceleratorTaken)
    );

    // Another member is free to use the same shortcuts.
    put(&db, bob, second.id, settings(Some("Ctrl+K")))
        .await
        .unwrap();
    category(&db, bob, "Memes", Some("Ctrl+J")).await.unwrap();

    // A sound written without its shortcut frees it.
    put(&db, alice, first.id, settings(None)).await.unwrap();
    put(&db, alice, second.id, settings(Some("ctrl+k")))
        .await
        .unwrap();
    // A cleared category shortcut is freed too.
    let cleared = db
        .soundboard()
        .update_category(
            alice,
            memes.id,
            CategoryEdit {
                name: None,
                random_accelerator: Some(None),
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleared.random_accelerator, None);
    put(&db, alice, first.id, settings(Some("Ctrl+J")))
        .await
        .unwrap();
}

#[tokio::test]
async fn the_category_cap_holds_at_its_boundary() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;
    let mut created = Vec::new();
    for index in 0..SOUNDBOARD_MAX_CATEGORIES {
        created.push(
            category(&db, alice, &format!("Catégorie {index}"), None)
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        category(&db, alice, "Une de trop", None).await,
        Err(SoundboardRefusal::CategoriesFull)
    );
    category(&db, bob, "Une de trop", None).await.unwrap();
    assert!(db
        .soundboard()
        .delete_category(alice, created[0].id)
        .await
        .unwrap());
    category(&db, alice, "Une de trop", None).await.unwrap();
    assert_eq!(
        category(&db, alice, "Encore une", None).await,
        Err(SoundboardRefusal::CategoriesFull)
    );
}

#[tokio::test]
async fn categories_are_named_once_per_member_and_go_last() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;

    let memes = category(&db, alice, "Memes", Some("Ctrl+M")).await.unwrap();
    assert_eq!(memes.position, 0);
    assert_eq!(memes.name, "Memes");
    assert_eq!(memes.member_id, alice);
    assert_eq!(memes.random_accelerator.as_deref(), Some("Ctrl+M"));
    assert_eq!(memes.created_at, common::now());
    let music = category(&db, alice, "Musique", None).await.unwrap();
    assert_eq!(music.position, 1);
    assert_eq!(
        category(&db, alice, "Memes", None).await,
        Err(SoundboardRefusal::CategoryNameTaken)
    );
    category(&db, bob, "Memes", None).await.unwrap();

    // Renaming onto another category's name is refused, onto its own is not.
    let refused = db
        .soundboard()
        .update_category(
            alice,
            music.id,
            CategoryEdit {
                name: Some("Memes"),
                random_accelerator: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(refused, Err(SoundboardRefusal::CategoryNameTaken));
    let same = db
        .soundboard()
        .update_category(
            alice,
            memes.id,
            CategoryEdit {
                name: Some("Memes"),
                random_accelerator: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(same, memes, "a no-op edit keeps the shortcut");
    let renamed = db
        .soundboard()
        .update_category(
            alice,
            memes.id,
            CategoryEdit {
                name: Some("Rires"),
                random_accelerator: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renamed.name, "Rires");
    assert_eq!(renamed.random_accelerator.as_deref(), Some("Ctrl+M"));
    assert_eq!(renamed.position, 0);
    assert_eq!(
        db.soundboard().categories(alice).await.unwrap(),
        vec![renamed, music.clone()]
    );

    // Another member's category, or an unknown one, cannot be edited.
    for category_id in [music.id, SoundboardCategoryId::new_v4()] {
        let refused = db
            .soundboard()
            .update_category(
                bob,
                category_id,
                CategoryEdit {
                    name: Some("Volée"),
                    random_accelerator: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(refused, Err(SoundboardRefusal::CategoryNotFound));
        assert!(!db
            .soundboard()
            .delete_category(bob, category_id)
            .await
            .unwrap());
    }
    assert_eq!(listed_categories(&db, alice).await.len(), 2);
}

#[tokio::test]
async fn a_deleted_category_leaves_its_sounds_unsorted() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let sound = board_item(&db, &guild, "son", MediaKind::Audio).await;
    let memes = category(&db, alice, "Memes", None).await.unwrap();
    put(
        &db,
        alice,
        sound.id,
        EntrySettings {
            category_id: Some(memes.id),
            volume_percent: 150,
            accelerator: Some("Ctrl+S"),
        },
    )
    .await
    .unwrap();

    assert!(db
        .soundboard()
        .delete_category(alice, memes.id)
        .await
        .unwrap());
    assert!(!db
        .soundboard()
        .delete_category(alice, memes.id)
        .await
        .unwrap());
    let views = db.soundboard().entries(alice).await.unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].entry.category_id, None);
    assert_eq!(views[0].entry.volume_percent, 150);
    assert_eq!(views[0].entry.accelerator.as_deref(), Some("Ctrl+S"));
}

#[tokio::test]
async fn a_deleted_board_item_leaves_every_soundboard() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;
    let gone = board_item(&db, &guild, "parti", MediaKind::Audio).await;
    let kept = board_item(&db, &guild, "reste", MediaKind::Audio).await;
    for member_id in [alice, bob] {
        put(&db, member_id, gone.id, settings(None)).await.unwrap();
        put(&db, member_id, kept.id, settings(None)).await.unwrap();
    }

    assert!(db.media_board().delete(gone.id).await.unwrap());
    assert_eq!(listed_items(&db, alice).await, vec![kept.id]);
    assert_eq!(listed_items(&db, bob).await, vec![kept.id]);
}

#[tokio::test]
async fn a_deleted_member_takes_their_soundboard() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;
    let sound = board_item(&db, &guild, "son", MediaKind::Audio).await;
    for member_id in [alice, bob] {
        let memes = category(&db, member_id, "Memes", Some("Ctrl+M"))
            .await
            .unwrap();
        put(
            &db,
            member_id,
            sound.id,
            EntrySettings {
                category_id: Some(memes.id),
                volume_percent: 100,
                accelerator: Some("Ctrl+S"),
            },
        )
        .await
        .unwrap();
    }

    sqlx::query("DELETE FROM guild_members WHERE id = ?")
        .bind(alice.to_canonical())
        .execute(db.pool())
        .await
        .unwrap();
    for table in ["soundboard_entries", "soundboard_categories"] {
        let left: i64 =
            sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table} WHERE member_id = ?"))
                .bind(alice.to_canonical())
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(left, 0, "{table} keeps rows of a deleted member");
    }
    assert_eq!(listed_items(&db, bob).await, vec![sound.id]);
    assert_eq!(listed_categories(&db, bob).await.len(), 1);
}

#[tokio::test]
async fn the_order_must_name_exactly_the_boards_sounds_and_the_members_categories() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;
    let a = board_item_aged(&db, &guild, "a", MediaKind::Audio, 1)
        .await
        .id;
    let b = board_item_aged(&db, &guild, "b", MediaKind::Audio, 2)
        .await
        .id;
    let c = board_item_aged(&db, &guild, "c", MediaKind::Video, 3)
        .await
        .id;
    // Not part of any soundboard: a picture.
    let picture = board_item_aged(&db, &guild, "image", MediaKind::Image, 4)
        .await
        .id;
    put(&db, alice, a, settings(None)).await.unwrap();
    let x = category(&db, alice, "X", None).await.unwrap().id;
    let y = category(&db, alice, "Y", None).await.unwrap().id;
    let bobs = category(&db, bob, "Z", None).await.unwrap().id;
    assert_eq!(listed_items(&db, alice).await, vec![a, b, c]);
    let bobs_before = listed_items(&db, bob).await;

    let refused: [(Vec<SoundboardCategoryId>, Vec<MediaBoardItemId>); 8] = [
        // A sound missing.
        (vec![y, x], vec![c, a]),
        // A sound twice (same length as the set).
        (vec![y, x], vec![c, a, a]),
        // A sound the board does not have.
        (vec![y, x], vec![c, a, b, MediaBoardItemId::new_v4()]),
        // A media that has no sound.
        (vec![y, x], vec![c, a, b, picture]),
        // A category missing.
        (vec![y], vec![c, a, b]),
        // A category twice.
        (vec![y, y], vec![c, a, b]),
        // Another member's category.
        (vec![y, x, bobs], vec![c, a, b]),
        // Nothing at all.
        (vec![], vec![]),
    ];
    for (categories, items) in refused {
        assert_eq!(
            db.soundboard()
                .reorder(alice, &categories, &items, common::now())
                .await
                .unwrap(),
            Err(SoundboardRefusal::OrderMismatch),
            "{categories:?} / {items:?}"
        );
        assert_eq!(listed_items(&db, alice).await, vec![a, b, c]);
        assert_eq!(listed_categories(&db, alice).await, vec![x, y]);
        assert_eq!(rows(&db, alice).await, 1, "a refused order writes nothing");
    }

    // Sounds Alice never set are named too: they get their place.
    db.soundboard()
        .reorder(alice, &[y, x], &[c, a, b], common::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(listed_items(&db, alice).await, vec![c, a, b]);
    assert_eq!(listed_categories(&db, alice).await, vec![y, x]);
    assert_eq!(rows(&db, alice).await, 3);
    // What she had set is kept.
    let views = db.soundboard().entries(alice).await.unwrap();
    assert_eq!(views[1].entry.item_id, a);
    assert_eq!(views[1].entry.volume_percent, 100);
    // Bob's order did not move.
    assert_eq!(listed_items(&db, bob).await, bobs_before);
    assert_eq!(rows(&db, bob).await, 0);
    // A media added to the board since goes after the order she gave.
    let d = board_item_aged(&db, &guild, "d", MediaKind::Audio, 0)
        .await
        .id;
    assert_eq!(listed_items(&db, alice).await, vec![c, a, b, d]);

    // A guild with no media with a sound has an empty soundboard, which
    // accepts the empty order.
    let carol = member(&db, &common::guild("111111111111111111"), "Carol").await;
    db.soundboard()
        .reorder(carol, &[], &[], common::now())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn an_order_keeps_what_the_member_set() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let a = board_item_aged(&db, &guild, "a", MediaKind::Audio, 1)
        .await
        .id;
    let b = board_item_aged(&db, &guild, "b", MediaKind::Audio, 2)
        .await
        .id;
    let memes = category(&db, alice, "Memes", None).await.unwrap();
    put(
        &db,
        alice,
        b,
        EntrySettings {
            category_id: Some(memes.id),
            volume_percent: 130,
            accelerator: Some("Ctrl+B"),
        },
    )
    .await
    .unwrap();

    db.soundboard()
        .reorder(alice, &[memes.id], &[b, a], common::now())
        .await
        .unwrap()
        .unwrap();

    let views = db.soundboard().entries(alice).await.unwrap();
    assert_eq!(views[0].entry.item_id, b);
    assert_eq!(views[0].entry.category_id, Some(memes.id));
    assert_eq!(views[0].entry.volume_percent, 130);
    assert_eq!(views[0].entry.accelerator.as_deref(), Some("Ctrl+B"));
    assert_eq!(views[1].entry.item_id, a);
    assert_eq!(views[1].entry.category_id, None);
    assert_eq!(views[1].entry.volume_percent, 100);
}

#[tokio::test]
async fn listed_sounds_carry_their_board_item() {
    let db = common::memory_db().await;
    let guild = common::guild(GUILD);
    let alice = member(&db, &guild, "Alice").await;
    let bob = member(&db, &guild, "Bob").await;

    let mut sound_asset = common::sample_asset("son", common::now());
    sound_asset.kind = MediaKind::Audio;
    sound_asset.duration_sec = Some(12);
    sound_asset.status = MediaStatus::Processing;
    db.media_assets().insert(&sound_asset).await.unwrap();
    let mut picture = common::sample_asset("pochette", common::now());
    picture.kind = MediaKind::Image;
    picture.width = Some(300);
    picture.height = Some(200);
    db.media_assets().insert(&picture).await.unwrap();
    db.media_assets()
        .set_has_audio(sound_asset.id, true)
        .await
        .unwrap();
    let mut sound = common::sample_board_item(&guild, sound_asset.id, common::now());
    sound.title = Some("Bruit".to_owned());
    sound.artwork_asset_id = Some(picture.id);
    db.media_board().create(&sound).await.unwrap();
    let clip = board_item_aged(&db, &guild, "clip", MediaKind::Video, 1).await;
    db.media_board()
        .set_favorite(alice, sound.id, true, common::now())
        .await
        .unwrap();
    db.media_board()
        .set_favorite(bob, clip.id, true, common::now())
        .await
        .unwrap();

    let views = db.soundboard().entries(alice).await.unwrap();
    assert_eq!(views.len(), 2);

    let first = &views[0];
    assert_eq!(first.title.as_deref(), Some("Bruit"));
    assert_eq!(first.asset_id, sound_asset.id);
    assert_eq!(first.kind, MediaKind::Audio);
    assert_eq!(first.duration_sec, Some(12));
    assert_eq!(
        first.status,
        MediaStatus::Processing,
        "a media still normalized"
    );
    assert!(first.favorite);
    let artwork = first.artwork.expect("ready picture");
    assert_eq!(artwork.asset_id, picture.id);
    assert_eq!((artwork.width, artwork.height), (Some(300), Some(200)));

    let second = &views[1];
    assert_eq!(second.kind, MediaKind::Video);
    assert_eq!(second.status, MediaStatus::Ready);
    assert!(!second.favorite, "Bob's favorite is not Alice's");
    assert_eq!(second.artwork, None);

    // A picture that is not ready is not shown.
    sqlx::query("UPDATE media_assets SET status = 'PROCESSING' WHERE id = ?")
        .bind(picture.id.to_canonical())
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(
        db.soundboard().entries(alice).await.unwrap()[0].artwork,
        None
    );
}
