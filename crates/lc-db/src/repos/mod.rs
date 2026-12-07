//! Repositories typés : une structure par table, exposée par [`Db`](crate::Db).
//!
//! Les repositories ne valident pas la machine d'état métier (c'est le rôle de
//! `lc-domain`/des services) sauf quand la garantie doit être atomique en base
//! (`PlaybackJobsRepository::claim_next`, `PairingCodesRepository::consume`).

mod discord_link_codes;
mod guild_ban_devices;
mod guild_bans;
mod guild_invites;
mod guild_members;
mod guild_upload_cache;
mod guilds;
mod ingest_clients;
mod media_assets;
mod media_board;
mod metadata;
mod overlay_clients;
mod pairing_codes;
mod playback_jobs;
mod soundboard;

pub use discord_link_codes::{DiscordLinkCodesRepository, LinkOutcome};
pub use guild_ban_devices::GuildBanDevicesRepository;
pub use guild_bans::{BanWithDevices, GuildBansRepository};
pub use guild_invites::GuildInvitesRepository;
pub use guild_members::{GuildMembersRepository, MemberChange};
pub use guild_upload_cache::GuildUploadCacheRepository;
pub use guilds::GuildsRepository;
pub use ingest_clients::IngestClientsRepository;
pub use media_assets::{crop_columns, MediaAssetsRepository};
pub use media_board::{BoardItemEdit, MediaBoardRepository};
pub use metadata::MetadataRepository;
pub use overlay_clients::OverlayClientsRepository;
pub use pairing_codes::PairingCodesRepository;
pub use playback_jobs::PlaybackJobsRepository;
pub use soundboard::{
    CategoryEdit, EntrySettings, SoundboardArtwork, SoundboardEntryView, SoundboardRefusal,
    SoundboardRepository, SoundboardResult,
};
