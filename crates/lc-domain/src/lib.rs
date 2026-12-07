//! Domaine LiveChat : entités, identifiants, erreurs métier et horloge.
//!
//! Ce crate ne dépend d'aucun runtime réseau ni d'aucun stockage : il ne
//! contient que des types partagés par `lc-db`, `lc-media`, `lc-discord`,
//! `lc-admin` et le serveur (`apps/lc-server`).
//!
//! Conventions :
//! - dates en mémoire : [`time::UtcDateTime`] (conversion ms epoch dans
//!   [`time`], la base stocke des `INTEGER` ms — voir `docs/rust/lc-db.md`) ;
//! - chaînes « de base » : enums stockés en `TEXT` MAJUSCULE (`IMAGE`,
//!   `INVITE_READ_ONLY`…), conversions centralisées dans [`enums`] ;
//! - JSON : `camelCase`, dates en ms epoch (modules serde `ms_required`/`ms_optional` de [`entities`])
//!   pour rester compatible avec les payloads de reprise v2 ;
//! - identifiants : newtypes typés dans [`ids`], jamais de `String` brut dans
//!   les signatures publiques.
#![forbid(unsafe_code)]

pub mod clock;
pub mod entities;
pub mod enums;
pub mod error;
pub mod ids;
pub mod rights;
pub mod soundboard;
pub mod time;

pub use clock::{Clock, FixedClock, SystemClock};
pub use entities::{
    DiscordLinkCode, Guild, GuildAccess, GuildBan, GuildInvite, GuildMember, IngestClient,
    IngestClientKind, MediaAsset, MediaBoardItem, OverlayClient, PairingCodeEntry, PlaybackJob,
    VideoCrop, ANDROID_APP_LABEL_PREFIX, INGEST_CLIENT_FIRST_USE_EXPIRY_MS,
    IOS_SHORTCUT_LABEL_PREFIX,
};
pub use enums::{
    GuildRole, JobSource, JobStatus, LiveStatus, MediaKind, MediaStatus, OverlaySessionMode,
    PairingMode, Permission,
};
pub use error::DomainError;
pub use ids::{
    GuildBanId, GuildId, GuildMemberId, IngestClientId, MediaAssetId, MediaBoardItemId,
    OverlayClientId, PairingCode, PlaybackJobId, SoundboardCategoryId,
};
pub use rights::{Action as RightsAction, RightsRole, RightsTable, Surface};
pub use soundboard::{SoundboardCategory, SoundboardEntry};
pub use time::{datetime_to_ms, ms_to_datetime, now_ms};
