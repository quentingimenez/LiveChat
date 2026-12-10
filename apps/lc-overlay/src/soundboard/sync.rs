//! The active guild's soundboard, as `GET /overlay/soundboard` gives it
//! (docs/rust/server-overlay.md §7.7): parsed here without Tauri, so the
//! tests cover what the overlay keeps of the server's answer, the hotkeys it
//! derives and the order `next` and `previous` follow.
//!
//! The fetch itself and what follows a sync live in [`super`]; a sync runs at
//! startup, on a change of active guild, on `soundboard.changed`, on the
//! guild board's `board.changed` (a removed item leaves the soundboards by
//! cascade, with no `soundboard.changed`) and after each `welcome`.

use serde_json::{Map, Value};

use super::{SoundboardAction, SoundboardBinding};

/// Volume of a sound when the server gives none (%).
const DEFAULT_VOLUME: u32 = 100;
/// Highest volume of a sound (%).
const MAX_VOLUME: u32 = 200;

/// One category of the member's soundboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Category {
    pub id: String,
    pub name: String,
    /// Hotkey that plays a random sound of the category.
    pub random_accelerator: Option<String>,
}

/// One sound of the member's soundboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub item_id: String,
    pub category_id: Option<String>,
    /// Volume of this sound, `0..=200` %.
    pub volume: u32,
    pub accelerator: Option<String>,
    pub title: String,
    /// The file of the board item: the cache key.
    pub asset_id: Option<String>,
    /// Signed for this device, valid for a while; `None` for a live.
    pub media_url: Option<String>,
    /// The server is still converting the file.
    pub processing: bool,
    /// The server's import of the media failed: it will never be ready.
    pub failed: bool,
}

/// The soundboard of one guild, in the member's order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub guild_id: String,
    pub categories: Vec<Category>,
    pub entries: Vec<Entry>,
}

impl Snapshot {
    /// Same sounds, categories, settings and order. The signed URLs are left
    /// out: the server signs them again at every request.
    pub fn same_soundboard(&self, other: &Snapshot) -> bool {
        let unsigned = |entry: &Entry| Entry {
            media_url: None,
            ..entry.clone()
        };
        self.guild_id == other.guild_id
            && self.categories == other.categories
            && self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .zip(&other.entries)
                .all(|(a, b)| unsigned(a) == unsigned(b))
    }

    pub fn entry(&self, item_id: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.item_id == item_id)
    }

    /// The order `next` and `previous` follow: the categories in their
    /// order, each with its sounds in the member's order, then the sounds
    /// without a category.
    pub fn play_order(&self) -> Vec<String> {
        let mut order = Vec::with_capacity(self.entries.len());
        let known = |id: &str| self.categories.iter().any(|category| category.id == id);
        for category in &self.categories {
            order.extend(
                self.entries
                    .iter()
                    .filter(|entry| entry.category_id.as_deref() == Some(category.id.as_str()))
                    .map(|entry| entry.item_id.clone()),
            );
        }
        // A category the answer does not list counts as none.
        order.extend(
            self.entries
                .iter()
                .filter(|entry| !entry.category_id.as_deref().is_some_and(known))
                .map(|entry| entry.item_id.clone()),
        );
        order
    }

    /// The sounds a random draw picks from: those of `category_id`, or all
    /// of them.
    pub fn random_candidates(&self, category_id: Option<&str>) -> Vec<String> {
        self.entries
            .iter()
            .filter(|entry| category_id.is_none() || entry.category_id.as_deref() == category_id)
            .map(|entry| entry.item_id.clone())
            .collect()
    }

    /// Item ids of `self` that `newer` no longer has.
    pub fn removed_items(&self, newer: Option<&Snapshot>) -> Vec<String> {
        self.entries
            .iter()
            .filter(|entry| newer.is_none_or(|newer| newer.entry(&entry.item_id).is_none()))
            .map(|entry| entry.item_id.clone())
            .collect()
    }
}

fn text(object: &Map<String, Value>, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn category(value: &Value) -> Option<Category> {
    let object = value.as_object()?;
    Some(Category {
        id: text(object, "id")?,
        name: text(object, "name").unwrap_or_default(),
        random_accelerator: text(object, "randomAccelerator"),
    })
}

fn entry(value: &Value) -> Option<Entry> {
    let object = value.as_object()?;
    let empty = Map::new();
    let item = object
        .get("item")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let volume = object
        .get("volume")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_VOLUME, |volume| {
            u32::try_from(volume).unwrap_or(MAX_VOLUME).min(MAX_VOLUME)
        });
    Some(Entry {
        item_id: text(object, "itemId")?,
        category_id: text(object, "categoryId"),
        volume,
        accelerator: text(object, "accelerator"),
        title: text(item, "title").unwrap_or_default(),
        asset_id: text(item, "assetId"),
        media_url: text(item, "mediaUrl"),
        processing: item.get("processing").and_then(Value::as_bool) == Some(true),
        failed: item.get("failed").and_then(Value::as_bool) == Some(true),
    })
}

/// The soundboard of a `GET /overlay/soundboard` answer. A malformed
/// category or sound is left out rather than losing the whole soundboard.
pub fn parse_snapshot(body: &Value) -> Result<Snapshot, String> {
    let object = body
        .as_object()
        .ok_or_else(|| "réponse soundboard : objet JSON attendu".to_owned())?;
    let guild_id =
        text(object, "guildId").ok_or_else(|| "réponse soundboard : guildId absent".to_owned())?;
    let list = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    let categories: Vec<Category> = list("categories").iter().filter_map(category).collect();
    let mut entries: Vec<Entry> = Vec::new();
    for parsed in list("entries").iter().filter_map(entry) {
        if entries.iter().all(|seen| seen.item_id != parsed.item_id) {
            entries.push(parsed);
        }
    }
    Ok(Snapshot {
        guild_id,
        categories,
        entries,
    })
}

/// The hotkeys of a soundboard: one per sound with an accelerator, then one
/// per category with a random accelerator, in the member's order.
pub fn bindings_of(snapshot: &Snapshot) -> Vec<SoundboardBinding> {
    let sounds = snapshot.entries.iter().filter_map(|entry| {
        entry
            .accelerator
            .as_ref()
            .map(|accelerator| SoundboardBinding {
                accelerator: accelerator.clone(),
                action: SoundboardAction::Play {
                    item_id: entry.item_id.clone(),
                },
                label: entry.title.clone(),
            })
    });
    let categories = snapshot.categories.iter().filter_map(|category| {
        category
            .random_accelerator
            .as_ref()
            .map(|accelerator| SoundboardBinding {
                accelerator: accelerator.clone(),
                action: SoundboardAction::Random {
                    category_id: Some(category.id.clone()),
                },
                label: category.name.clone(),
            })
    });
    sounds.chain(categories).collect()
}

/// At most one sync at a time: a request while one runs makes it run once
/// more when it ends (the newest state is then read), however many came.
#[derive(Debug, Default)]
pub struct SyncGate {
    running: bool,
    again: bool,
}

impl SyncGate {
    /// `true`: start a sync now.
    pub fn request(&mut self) -> bool {
        if self.running {
            self.again = true;
            false
        } else {
            self.running = true;
            true
        }
    }

    /// The sync ended; `true`: run it again.
    pub fn finish(&mut self) -> bool {
        if self.again {
            self.again = false;
            true
        } else {
            self.running = false;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const GUILD: &str = "123456789012345678";
    const ITEM_A: &str = "0b7e2d40-0000-4000-8000-00000000000a";
    const ITEM_B: &str = "0b7e2d40-0000-4000-8000-00000000000b";
    const ITEM_C: &str = "0b7e2d40-0000-4000-8000-00000000000c";
    const CAT_1: &str = "c47e2d40-0000-4000-8000-000000000001";
    const CAT_2: &str = "c47e2d40-0000-4000-8000-000000000002";

    fn item(title: &str, asset: &str) -> Value {
        json!({
            "title": title,
            "kind": "audio",
            "assetId": asset,
            "durationSec": 3,
            "processing": false,
            "mediaUrl": format!("https://lc.example/overlay/media/{asset}?sig=1"),
            "mediaUrlExpiresAt": "2026-12-07T12:00:00Z",
            "artwork": null,
            "favorite": false
        })
    }

    /// An answer as the server writes it (§7.7).
    fn answer() -> Value {
        json!({
            "guildId": GUILD,
            "categories": [
                { "id": CAT_1, "name": "Memes", "position": 0, "randomAccelerator": "Ctrl+Alt+R" },
                { "id": CAT_2, "name": "Jingles", "position": 1, "randomAccelerator": null }
            ],
            "entries": [
                { "itemId": ITEM_A, "categoryId": null, "position": 0, "volume": 80,
                  "accelerator": "Ctrl+Alt+1", "item": item("Airhorn", "asset-a") },
                { "itemId": ITEM_B, "categoryId": CAT_2, "position": 1, "volume": 100,
                  "accelerator": null, "item": item("Ding", "asset-b") },
                { "itemId": ITEM_C, "categoryId": CAT_1, "position": 2, "volume": 150,
                  "accelerator": "Ctrl+Alt+3", "item": item("Bruh", "asset-c") }
            ],
            "limits": { "entries": 500, "categories": 50 }
        })
    }

    #[test]
    fn the_answer_is_kept_in_the_members_order() {
        let snapshot = parse_snapshot(&answer()).unwrap();
        assert_eq!(snapshot.guild_id, GUILD);
        assert_eq!(snapshot.categories.len(), 2);
        assert_eq!(
            snapshot.categories[0].random_accelerator.as_deref(),
            Some("Ctrl+Alt+R")
        );
        assert_eq!(snapshot.categories[1].random_accelerator, None);
        let ids: Vec<&str> = snapshot
            .entries
            .iter()
            .map(|entry| entry.item_id.as_str())
            .collect();
        assert_eq!(ids, [ITEM_A, ITEM_B, ITEM_C]);
        let a = &snapshot.entries[0];
        assert_eq!(a.volume, 80);
        assert_eq!(a.category_id, None);
        assert_eq!(a.title, "Airhorn");
        assert_eq!(a.asset_id.as_deref(), Some("asset-a"));
        assert!(a
            .media_url
            .as_deref()
            .is_some_and(|url| url.contains("asset-a")));
        assert!(!a.processing);
        assert_eq!(snapshot.entries[2].category_id.as_deref(), Some(CAT_1));
    }

    #[test]
    fn odd_values_are_bounded_and_broken_parts_left_out() {
        let snapshot = parse_snapshot(&json!({
            "guildId": GUILD,
            "categories": [{ "name": "no id" }, "nope", { "id": CAT_1, "name": "Ok" }],
            "entries": [
                { "itemId": ITEM_A, "volume": 999, "accelerator": "  ",
                  "item": { "title": "Live", "mediaUrl": null, "processing": true } },
                { "categoryId": CAT_1, "item": item("no id", "x") },
                { "itemId": ITEM_B },
                { "itemId": ITEM_A, "item": item("again", "y") }
            ]
        }))
        .unwrap();
        assert_eq!(snapshot.categories.len(), 1);
        assert_eq!(snapshot.entries.len(), 2, "{:?}", snapshot.entries);
        let a = &snapshot.entries[0];
        assert_eq!(a.volume, MAX_VOLUME);
        assert_eq!(a.accelerator, None, "a blank hotkey is none");
        assert_eq!(a.media_url, None);
        assert_eq!(a.asset_id, None);
        assert!(a.processing);
        assert_eq!(a.title, "Live", "the first copy of an item is kept");
        let b = &snapshot.entries[1];
        assert_eq!(b.volume, DEFAULT_VOLUME);
        assert_eq!(b.title, "");
        assert!(parse_snapshot(&json!({ "categories": [] })).is_err());
        assert!(parse_snapshot(&json!([])).is_err());
        let empty = parse_snapshot(&json!({ "guildId": GUILD })).unwrap();
        assert!(empty.entries.is_empty() && empty.categories.is_empty());
    }

    #[test]
    fn hotkeys_are_one_per_sound_then_one_per_random_category() {
        let snapshot = parse_snapshot(&answer()).unwrap();
        let bindings = bindings_of(&snapshot);
        assert_eq!(
            bindings,
            vec![
                SoundboardBinding {
                    accelerator: "Ctrl+Alt+1".into(),
                    action: SoundboardAction::Play {
                        item_id: ITEM_A.into()
                    },
                    label: "Airhorn".into(),
                },
                SoundboardBinding {
                    accelerator: "Ctrl+Alt+3".into(),
                    action: SoundboardAction::Play {
                        item_id: ITEM_C.into()
                    },
                    label: "Bruh".into(),
                },
                SoundboardBinding {
                    accelerator: "Ctrl+Alt+R".into(),
                    action: SoundboardAction::Random {
                        category_id: Some(CAT_1.into())
                    },
                    label: "Memes".into(),
                },
            ]
        );
        assert!(bindings_of(&Snapshot::default()).is_empty());
    }

    #[test]
    fn next_and_previous_follow_the_categories_then_the_loose_sounds() {
        let snapshot = parse_snapshot(&answer()).unwrap();
        // Memes (C), Jingles (B), then A without a category.
        assert_eq!(snapshot.play_order(), [ITEM_C, ITEM_B, ITEM_A]);
        let mut orphan = snapshot.clone();
        orphan.categories.remove(0);
        // C's category is gone from the answer: C counts as loose.
        assert_eq!(orphan.play_order(), [ITEM_B, ITEM_A, ITEM_C]);
        assert_eq!(snapshot.random_candidates(Some(CAT_2)), [ITEM_B]);
        assert_eq!(snapshot.random_candidates(None), [ITEM_A, ITEM_B, ITEM_C]);
        assert!(snapshot.random_candidates(Some("unknown")).is_empty());
    }

    #[test]
    fn a_new_signature_alone_is_no_change() {
        let first = parse_snapshot(&answer()).unwrap();
        let mut resigned = answer();
        resigned["entries"][0]["item"]["mediaUrl"] = json!("https://lc.example/other?sig=2");
        let resigned = parse_snapshot(&resigned).unwrap();
        assert!(first.same_soundboard(&resigned));
        assert_ne!(first, resigned);

        for change in [
            json!({ "path": ["entries", 0, "volume"], "value": 81 }),
            json!({ "path": ["entries", 0, "accelerator"], "value": "Ctrl+Alt+9" }),
            json!({ "path": ["entries", 1, "categoryId"], "value": CAT_1 }),
            json!({ "path": ["entries", 1, "item", "title"], "value": "Dong" }),
            json!({ "path": ["entries", 1, "item", "assetId"], "value": "asset-z" }),
            json!({ "path": ["entries", 1, "item", "processing"], "value": true }),
            json!({ "path": ["categories", 0, "name"], "value": "Mèmes" }),
            json!({ "path": ["categories", 1, "randomAccelerator"], "value": "F9" }),
            json!({ "path": ["guildId"], "value": "42" }),
        ] {
            let mut changed = answer();
            let mut target = &mut changed;
            let path = change["path"].as_array().unwrap();
            for step in path {
                target = match step {
                    Value::String(key) => &mut target[key.as_str()],
                    Value::Number(index) => &mut target[index.as_u64().unwrap() as usize],
                    _ => unreachable!(),
                };
            }
            *target = change["value"].clone();
            let changed = parse_snapshot(&changed).unwrap();
            assert!(!first.same_soundboard(&changed), "{change}");
        }

        let mut reordered = answer();
        reordered["entries"].as_array_mut().unwrap().swap(0, 2);
        assert!(!first.same_soundboard(&parse_snapshot(&reordered).unwrap()));
        let mut shorter = answer();
        shorter["entries"].as_array_mut().unwrap().pop();
        let shorter = parse_snapshot(&shorter).unwrap();
        assert!(!first.same_soundboard(&shorter));
        assert_eq!(first.removed_items(Some(&shorter)), [ITEM_C]);
        assert!(shorter.removed_items(Some(&first)).is_empty());
        assert_eq!(first.removed_items(None).len(), 3);
    }

    #[test]
    fn requests_during_a_sync_make_it_run_once_more() {
        let mut gate = SyncGate::default();
        assert!(gate.request(), "idle: start now");
        assert!(!gate.request());
        assert!(!gate.request());
        assert!(gate.finish(), "requests came: once more");
        assert!(!gate.finish(), "nothing new: stop");
        assert!(gate.request(), "idle again");
        assert!(!gate.finish());
    }
}
