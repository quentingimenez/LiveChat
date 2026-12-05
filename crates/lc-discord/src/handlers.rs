//! Handlers des 12 commandes, indépendants de serenity.
//!
//! Chaque handler reproduit le comportement du legacy
//! (`server/src/components/**/*Command.ts`) : même texte, mêmes couleurs,
//! mêmes réponses éphémères, mêmes erreurs localisées. Le seul écart
//! volontaire est l'enrichissement des tweets de `/send` (réseau, Phase 6b).

use lc_db::LinkOutcome;
use lc_domain::{
    Guild, GuildId, MediaAsset, MediaKind, PairingCode, PairingCodeEntry, PairingMode,
};
use time::Duration as TimeDuration;

use crate::catalog::{registered_command_names, CommandKey};
use crate::context::{
    load_guild, Author, BotConfig, BotContext, IngestedMedia, MediaAddRequest, MediaRequest,
    PlaybackJobRequest, PAIRING_CODE_MAX_ATTEMPTS,
};
use crate::error::{BotError, MediaError, MediaErrorCode, MediaLimits};
use crate::i18n::{interpolate, strings, Lang};
use crate::inputs::{
    CommandInput, Invocation, LinkInput, MediaSubmission, PairCodeInput, TalkInput,
};
use crate::reply::{
    CommandOutcome, Deferral, Embed, Reply, COLOR_ERROR, COLOR_INFO, COLOR_SUCCESS, COLOR_WARNING,
};
use crate::rich_payload::build_media_text_payload;
use crate::rights::{self, Refusal};
use crate::text::{start_case, to_optional_text, youtube_start_offset_sec};

/// Exécute une invocation et renvoie la réponse complète.
pub async fn dispatch(ctx: &dyn BotContext, invocation: Invocation) -> CommandOutcome {
    let command = invocation.command();
    if let Some(refused) = precheck(ctx, &invocation).await {
        return refused;
    }
    let deferral = plan_deferral(&invocation);
    let reply = match handle(ctx, invocation).await {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!(?error, command = command.id(), "échec d'une commande");
            generic_error_reply(ctx.config().lang)
        }
    };
    CommandOutcome {
        command,
        deferral,
        reply,
    }
}

/// Checks the author's rights ([`crate::rights`]). `Some` is the complete
/// answer of a refused command; the caller delivers it with
/// [`refusal_delivery`] so a refusal stays private (the invocation may already
/// have been acknowledged).
pub async fn precheck(ctx: &dyn BotContext, invocation: &Invocation) -> Option<CommandOutcome> {
    let command = invocation.command();
    // `/lier` is not configurable: its handler checks the Discord administrator.
    rights::command_action(command)?;
    let table = ctx.rights().table();
    let lang = invocation.lang;
    let refused = |reply| CommandOutcome {
        command,
        deferral: Deferral::None,
        reply,
    };
    let guild_id = match invocation.guild_id.as_ref() {
        Some(raw) => match ctx.db().guilds().resolve_discord(raw).await {
            Ok(guild_id) => Some(guild_id),
            Err(error) => {
                tracing::warn!(
                    ?error,
                    command = command.id(),
                    "résolution de la guilde impossible"
                );
                return Some(refused(generic_error_reply(lang)));
            }
        },
        None => None,
    };
    match rights::check(ctx, guild_id.as_ref(), &invocation.author, &table, command).await {
        Ok(Ok(())) => None,
        Ok(Err(refusal)) => Some(refused(refusal_reply(lang, refusal))),
        Err(error) => {
            tracing::warn!(
                ?error,
                command = command.id(),
                "lecture des droits impossible"
            );
            Some(refused(generic_error_reply(lang)))
        }
    }
}

fn refusal_reply(lang: Lang, refusal: Refusal) -> Reply {
    let dict = strings(lang);
    let description = match refusal {
        Refusal::NotLinked => dict.not_linked,
        Refusal::RoleTooLow => dict.guest_not_allowed,
        Refusal::AdminOnly => dict.admin_only,
        Refusal::Banned => dict.banned,
    };
    Reply::ephemeral(
        Embed::new()
            .with_title(dict.not_allowed)
            .with_description(description)
            .with_color(COLOR_ERROR),
    )
}

/// Accusé de réception à envoyer avant le traitement (comme le legacy).
pub fn plan_deferral(invocation: &Invocation) -> Deferral {
    match &invocation.input {
        CommandInput::Send(submission) => {
            if submission_has_content(submission) {
                Deferral::Public
            } else {
                Deferral::None
            }
        }
        CommandInput::HideSend(submission) => {
            if submission_has_content(submission) {
                Deferral::Ephemeral
            } else {
                Deferral::None
            }
        }
        CommandInput::MediaAdd(submission) => {
            if invocation.guild_id.is_some() && submission.has_source() {
                Deferral::Ephemeral
            } else {
                Deferral::None
            }
        }
        CommandInput::Talk(_) => Deferral::Public,
        CommandInput::HideTalk(_) => Deferral::Ephemeral,
        // `/pair-code` acknowledges first: Discord only allows 3 seconds to
        // answer an interaction, and the code creation touches the database.
        CommandInput::PairCode(_) => Deferral::Ephemeral,
        // Both talk to the playback engine or the overlay hub: acknowledged
        // first, like `/pair-code`.
        CommandInput::Stop | CommandInput::Overlays => Deferral::Ephemeral,
        _ => Deferral::None,
    }
}

/// How the refusal of an invocation is delivered to Discord.
///
/// A refusal always ends up private; the acknowledgement already sent decides
/// how (see [`refusal_delivery`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalDelivery {
    /// Nothing was acknowledged: answer with a direct type-4 response.
    Direct,
    /// The deferred response is ephemeral: edit it in place.
    EditDeferred,
    /// The deferred response is public: delete it and replace it with an
    /// ephemeral follow-up.
    ReplaceWithEphemeralFollowup,
}

/// Picks the refusal delivery matching the acknowledgement already sent.
pub const fn refusal_delivery(deferral: Deferral) -> RefusalDelivery {
    match deferral {
        Deferral::None => RefusalDelivery::Direct,
        Deferral::Ephemeral => RefusalDelivery::EditDeferred,
        Deferral::Public => RefusalDelivery::ReplaceWithEphemeralFollowup,
    }
}

/// A command carries a fresh read of its author's Discord name and avatar:
/// the LiveChat member linked to that account takes them, unless they chose
/// their own profile. A failure never blocks the command.
async fn refresh_linked_profile(ctx: &dyn BotContext, guild_id: &GuildId, author: &Author) {
    if author.id.is_empty() {
        return;
    }
    let Some(name) = crate::identity::member_name(&author.name) else {
        return;
    };
    let members = ctx.db().guild_members();
    let member = match members
        .find_active_by_discord_user(guild_id, &author.id)
        .await
    {
        Ok(Some(member)) if member.follows_discord() => member,
        Ok(_) => return,
        Err(error) => {
            tracing::warn!(?error, "lecture du membre lié au compte Discord impossible");
            return;
        }
    };
    if let Err(error) = members
        .sync_discord_profile(member.id, &name, author.image.as_deref(), ctx.clock().now())
        .await
    {
        tracing::warn!(?error, "mise à jour du profil Discord du membre impossible");
    }
}

async fn handle(ctx: &dyn BotContext, invocation: Invocation) -> Result<Reply, BotError> {
    let lang = invocation.lang;
    let raw_guild_id = invocation.guild_id.clone();
    let is_link = invocation.command() == CommandKey::Link;
    let author = invocation.author;
    // Toutes les commandes sauf `/lier` visent la guilde résolue : un serveur
    // Discord lié à une guilde indépendante laisse le snowflake au seul
    // `/lier`, qui doit justement lier ce serveur brut.
    let guild_id = match raw_guild_id.as_ref() {
        Some(raw_guild_id) if !is_link => {
            Some(ctx.db().guilds().resolve_discord(raw_guild_id).await?)
        }
        _ => raw_guild_id.clone(),
    };
    if let Some(guild_id) = guild_id.as_ref() {
        refresh_linked_profile(ctx, guild_id, &author).await;
    }
    match invocation.input {
        CommandInput::Alive => Ok(alive_reply(lang, &author)),
        CommandInput::Send(submission) => {
            handle_media_command(
                ctx,
                lang,
                guild_id.as_ref(),
                &author,
                submission,
                false,
                true,
                "discord_send_command",
                strings(lang).send_answer,
            )
            .await
        }
        CommandInput::HideSend(submission) => {
            handle_media_command(
                ctx,
                lang,
                guild_id.as_ref(),
                &author,
                submission,
                true,
                false,
                "discord_hidesend_command",
                strings(lang).hide_send_answer,
            )
            .await
        }
        CommandInput::MediaAdd(submission) => {
            handle_media_add(ctx, lang, guild_id.as_ref(), &author, submission).await
        }
        CommandInput::Talk(input) => {
            handle_talk(
                ctx,
                lang,
                guild_id.as_ref(),
                &author,
                input,
                false,
                "discord_talk_command",
                strings(lang).talk_answer,
            )
            .await
        }
        CommandInput::HideTalk(input) => {
            handle_talk(
                ctx,
                lang,
                guild_id.as_ref(),
                &author,
                input,
                true,
                "discord_hidetalk_command",
                strings(lang).hide_talk_answer,
            )
            .await
        }
        CommandInput::Link(input) => {
            handle_link(ctx, lang, raw_guild_id.as_ref(), &author, input).await
        }
        CommandInput::Overlays => Ok(handle_overlays(ctx, lang, guild_id.as_ref()).await),
        CommandInput::Help => Ok(handle_help(ctx, lang)),
        CommandInput::Info => Ok(handle_info(ctx, lang)),
        CommandInput::PairCode(input) => {
            handle_pair_code(ctx, lang, guild_id.as_ref(), &author, input).await
        }
        CommandInput::Stop => handle_stop(ctx, lang, guild_id.as_ref()).await,
    }
}

fn submission_has_content(submission: &MediaSubmission) -> bool {
    submission.has_source()
        || submission
            .text
            .as_deref()
            .is_some_and(|text| !text.is_empty())
}

// ---------------------------------------------------------------------------
// /alive, /help, /info
// ---------------------------------------------------------------------------

fn alive_reply(lang: Lang, author: &Author) -> Reply {
    let dict = strings(lang);
    let username = start_case(&author.username);
    let description = interpolate(dict.alive_answer, &[("username", &username)]);
    Reply::public(
        Embed::new()
            .with_description(description)
            .with_color(COLOR_SUCCESS),
    )
}

fn handle_help(ctx: &dyn BotContext, lang: Lang) -> Reply {
    let names = registered_command_names(lang, ctx.config().hide_commands_disabled);
    let description = names
        .iter()
        .map(|name| format!("/{name}"))
        .collect::<Vec<_>>()
        .join(", ");
    Reply::ephemeral(
        Embed::new()
            .with_title("Commands :")
            .with_description(description),
    )
}

fn handle_info(ctx: &dyn BotContext, _lang: Lang) -> Reply {
    let year = ctx.clock().now().year().to_string();
    let title = format!("LiveChat Server - {year}");
    let description = "[GitHub Repository](https://github.com/quentingimenez/LiveChat)";
    Reply::ephemeral(Embed::new().with_title(title).with_description(description))
}

// ---------------------------------------------------------------------------
// Ingestion média (/send, /hidesend, /media-add) et /dire, /cdire
// ---------------------------------------------------------------------------

async fn ingest_asset(
    ctx: &dyn BotContext,
    lang: Lang,
    guild_id: &GuildId,
    submission: &MediaSubmission,
    ephemeral: bool,
) -> Result<IngestedMedia, Reply> {
    let request = MediaRequest::new(
        guild_id.clone(),
        submission.url.clone(),
        submission.media.clone(),
        submission.force_refresh,
    );
    match ctx.media().ingest_from_source(request).await {
        Ok(Some(ingested)) => Ok(ingested),
        Ok(None) => Err(media_error_reply(
            lang,
            &MediaError::new(MediaErrorCode::MediaNotFound),
            ctx.config().media,
            ephemeral,
        )),
        Err(error) => Err(media_error_reply(
            lang,
            &error,
            ctx.config().media,
            ephemeral,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_media_command(
    ctx: &dyn BotContext,
    lang: Lang,
    guild_id: Option<&GuildId>,
    author: &Author,
    submission: MediaSubmission,
    ephemeral: bool,
    include_author: bool,
    source: &'static str,
    success_answer: &'static str,
) -> Result<Reply, BotError> {
    let dict = strings(lang);
    if !submission_has_content(&submission) {
        // Le legacy répond immédiatement (avant tout defer) en éphémère.
        return Ok(error_reply(lang, dict.send_missing_content, true));
    }
    if !duration_in_bounds(submission.duration_sec) {
        return Ok(error_reply(lang, dict.send_invalid_duration, true));
    }
    let Some(guild_id) = guild_id else {
        // Le legacy déréférençait `interaction.guildId!` juste après le defer :
        // l'erreur tombait dans le catch et produisait l'erreur média générique.
        return Ok(media_error_reply(
            lang,
            &MediaError::new(MediaErrorCode::DownloadFailed),
            ctx.config().media,
            ephemeral,
        ));
    };

    let offset = youtube_start_offset_sec(submission.url.as_deref(), submission.media.as_deref());
    let text_payload = build_media_text_payload(submission.text.as_deref(), offset);

    let guild = match load_guild(ctx, guild_id).await {
        Ok(guild) => guild,
        Err(error) => {
            return Ok(failure_reply(
                lang,
                &error,
                MediaErrorCode::DownloadFailed,
                ctx.config().media,
                ephemeral,
            ));
        }
    };

    let (asset, stream) = if submission.has_source() {
        match ingest_asset(ctx, lang, guild_id, &submission, ephemeral).await {
            Ok(ingested) => (Some(ingested.asset), ingested.stream),
            Err(reply) => return Ok(reply),
        }
    } else {
        (None, None)
    };

    let base_duration = effective_duration(
        &ctx.config(),
        guild.as_ref(),
        asset.as_ref(),
        submission.duration_sec,
    );
    let (duration_sec, resume_offset_sec) =
        adjusted_duration(base_duration, offset, asset.as_ref());

    let request = PlaybackJobRequest {
        guild_id: guild_id.clone(),
        media_asset_id: asset.as_ref().map(|asset| asset.id),
        text: text_payload,
        show_text: submission
            .text
            .as_deref()
            .is_some_and(|text| !text.is_empty()),
        author_name: include_author.then(|| author.username.clone()),
        author_image: include_author.then(|| author.image.clone()).flatten(),
        duration_sec,
        duration_cs: effective_duration_cs(guild.as_ref(), asset.as_ref()),
        resume_offset_sec,
        source: source.to_owned(),
    };

    match ctx.playback().enqueue(request).await {
        Ok(()) => {
            // The job exists: the end of a running stream may start.
            if let Some(stream) = stream {
                stream.placed(None).await;
            }
            Ok(success_reply(lang, success_answer, ephemeral))
        }
        Err(error) => {
            // No job: the dropped stream is abandoned.
            drop(stream);
            tracing::warn!(?error, "échec de création du job de lecture");
            Ok(failure_reply(
                lang,
                &error,
                MediaErrorCode::DownloadFailed,
                ctx.config().media,
                ephemeral,
            ))
        }
    }
}

async fn handle_media_add(
    ctx: &dyn BotContext,
    lang: Lang,
    guild_id: Option<&GuildId>,
    author: &Author,
    submission: MediaSubmission,
) -> Result<Reply, BotError> {
    let dict = strings(lang);
    let Some(guild_id) = guild_id else {
        return Ok(not_allowed_reply(lang));
    };
    if !submission.has_source() {
        return Ok(error_reply(lang, dict.media_add_missing_media, true));
    }
    if !duration_in_bounds(submission.duration_sec) {
        return Ok(error_reply(lang, dict.send_invalid_duration, true));
    }
    let IngestedMedia { asset, stream } =
        match ingest_asset(ctx, lang, guild_id, &submission, true).await {
            Ok(ingested) => ingested,
            Err(reply) => return Ok(reply),
        };

    let title = to_optional_text(submission.text.as_deref(), 240);
    let request = MediaAddRequest {
        guild_id: guild_id.clone(),
        media_asset_id: asset.id,
        title,
        created_by_discord_user_id: Some(author.id.clone()),
        created_by_name: Some(author.name.clone()),
        display_duration_sec: submission
            .duration_sec
            .filter(|_| asset.kind == MediaKind::Image),
        start_offset_cs: crate::text::media_start_offset_cs(
            submission.url.as_deref(),
            submission.media.as_deref(),
        ),
    };
    match ctx.media_board().add_to_board(request).await {
        Ok(card) => {
            // The card exists: it waits for the end of a running stream.
            if let Some(stream) = stream {
                stream.placed(Some(card)).await;
            }
            let answer = if card.created {
                dict.media_add_answer_created
            } else {
                dict.media_add_answer_exists
            };
            Ok(success_reply(lang, answer, true))
        }
        Err(error) => {
            // No card: the dropped stream is abandoned.
            drop(stream);
            tracing::warn!(?error, "échec d'ajout au board média");
            Ok(failure_reply(
                lang,
                &error,
                MediaErrorCode::DownloadFailed,
                ctx.config().media,
                true,
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_talk(
    ctx: &dyn BotContext,
    lang: Lang,
    guild_id: Option<&GuildId>,
    author: &Author,
    input: TalkInput,
    ephemeral: bool,
    source: &'static str,
    success_answer: &'static str,
) -> Result<Reply, BotError> {
    let dict = strings(lang);
    let Some(guild_id) = guild_id else {
        return Ok(media_error_reply(
            lang,
            &MediaError::new(MediaErrorCode::TranscodeFailed),
            ctx.config().media,
            ephemeral,
        ));
    };

    let asset = match ctx.media().ingest_speech(lang, &input.voice).await {
        Ok(asset) => asset,
        Err(_) => return Ok(error_reply(lang, dict.talk_voice_error, ephemeral)),
    };

    let guild = match load_guild(ctx, guild_id).await {
        Ok(guild) => guild,
        Err(error) => {
            return Ok(failure_reply(
                lang,
                &error,
                MediaErrorCode::TranscodeFailed,
                ctx.config().media,
                ephemeral,
            ));
        }
    };
    let duration_sec = effective_duration(&ctx.config(), guild.as_ref(), Some(&asset), None);

    let request = PlaybackJobRequest {
        guild_id: guild_id.clone(),
        media_asset_id: Some(asset.id),
        text: input.text.clone(),
        show_text: input.text.as_deref().is_some_and(|text| !text.is_empty()),
        author_name: (!ephemeral).then(|| author.username.clone()),
        author_image: (!ephemeral).then(|| author.image.clone()).flatten(),
        duration_sec,
        duration_cs: effective_duration_cs(guild.as_ref(), Some(&asset)),
        resume_offset_sec: 0,
        source: source.to_owned(),
    };
    match ctx.playback().enqueue(request).await {
        Ok(()) => Ok(success_reply(lang, success_answer, ephemeral)),
        Err(error) => {
            tracing::warn!(?error, "échec de création du job vocal");
            Ok(failure_reply(
                lang,
                &error,
                MediaErrorCode::TranscodeFailed,
                ctx.config().media,
                ephemeral,
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// /overlays
// ---------------------------------------------------------------------------

async fn handle_overlays(ctx: &dyn BotContext, lang: Lang, guild_id: Option<&GuildId>) -> Reply {
    let dict = strings(lang);
    let Some(guild_id) = guild_id else {
        return not_allowed_reply(lang);
    };
    match ctx.list_connected_overlays(guild_id).await {
        Ok(mut overlays) => {
            let count = overlays.len();
            let title = interpolate(dict.overlays_answer_title, &[("count", &count.to_string())]);
            if overlays.is_empty() {
                return Reply::ephemeral(
                    Embed::new()
                        .with_title(title)
                        .with_description(dict.overlays_answer_empty)
                        .with_color(COLOR_WARNING),
                );
            }
            overlays.sort_by_key(|overlay| overlay.label.to_lowercase());
            let description = overlays
                .iter()
                .map(|overlay| format!("• `{}` (`{}`)", overlay.label, overlay.client_id))
                .collect::<Vec<_>>()
                .join("\n");
            Reply::ephemeral(
                Embed::new()
                    .with_title(title)
                    .with_description(description)
                    .with_color(COLOR_SUCCESS),
            )
        }
        Err(error) => {
            tracing::warn!(?error, "échec de lecture des overlays connectés");
            generic_error_reply(lang)
        }
    }
}

// ---------------------------------------------------------------------------
// /client (code d'appairage)
// ---------------------------------------------------------------------------

async fn handle_pair_code(
    ctx: &dyn BotContext,
    lang: Lang,
    guild_id: Option<&GuildId>,
    author: &Author,
    input: PairCodeInput,
) -> Result<Reply, BotError> {
    let dict = strings(lang);
    let Some(guild_id) = guild_id else {
        return Ok(generic_error_reply(lang));
    };

    let code = match generate_unique_code(ctx).await? {
        Some(code) => code,
        None => return Ok(generic_error_reply(lang)),
    };
    let now = ctx.clock().now();
    let ttl_minutes = ctx.config().pairing_code_ttl_minutes.max(1);
    let (mode, expires_at, template) = match input.mode {
        PairingMode::Normal => (
            PairingMode::Normal,
            Some(now + TimeDuration::minutes(ttl_minutes)),
            dict.pair_code_answer_description,
        ),
        PairingMode::InviteReadOnly => (
            PairingMode::InviteReadOnly,
            None,
            dict.pair_code_answer_description_invite,
        ),
    };
    // Discord Administrator in normal mode → the paired overlay becomes a
    // LiveChat admin, unless the Discord-admin switch is off: then the code
    // behaves like any other member's and grants nothing beyond `member`.
    // Frozen at pairing: later permission changes do not re-sync existing
    // members.
    let grants_admin = mode == PairingMode::Normal
        && author.is_admin
        && ctx.rights().table().discord_admin_is_admin();
    let entry = PairingCodeEntry {
        code,
        guild_id: guild_id.clone(),
        mode,
        grants_admin,
        created_by_discord_user_id: author.id.clone(),
        author_name: Some(author.name.clone()),
        author_image: author.image.clone(),
        expires_at,
        used_at: None,
        created_at: now,
    };
    ctx.db().pairing_codes().create(&entry).await?;

    let api_url = ctx.config().api_url;
    let code_text = entry.code.as_str().to_owned();
    let expires_in = ttl_minutes.to_string();
    let mut description = interpolate(
        template,
        &[
            ("apiUrl", &api_url),
            ("code", &code_text),
            ("expiresIn", &expires_in),
        ],
    );
    // A normal-mode code links the overlay to its author's Discord account.
    if mode == PairingMode::Normal {
        description.push_str("\n\n");
        description.push_str(dict.pair_code_personal);
    }
    if grants_admin {
        description.push_str("\n\n");
        description.push_str(dict.pair_code_grants_admin);
    }
    Ok(Reply::ephemeral(
        Embed::new()
            .with_title(dict.pair_code_answer_title)
            .with_description(description)
            .with_color(COLOR_INFO),
    ))
}

async fn generate_unique_code(
    ctx: &dyn BotContext,
) -> Result<Option<lc_domain::PairingCode>, BotError> {
    for _ in 0..PAIRING_CODE_MAX_ATTEMPTS {
        let code = ctx.generate_pairing_code();
        if ctx.db().pairing_codes().get(&code).await?.is_none() {
            return Ok(Some(code));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// /lier (liaison d'un serveur Discord à une guilde indépendante)
// ---------------------------------------------------------------------------

async fn handle_link(
    ctx: &dyn BotContext,
    lang: Lang,
    raw_guild_id: Option<&GuildId>,
    author: &Author,
    input: LinkInput,
) -> Result<Reply, BotError> {
    let dict = strings(lang);
    let Some(discord_guild_id) = raw_guild_id else {
        return Ok(generic_error_reply(lang));
    };
    if !author.is_admin {
        return Ok(not_allowed_reply(lang));
    }
    let Ok(code) = PairingCode::parse(&input.code) else {
        return Ok(error_reply(lang, dict.link_invalid_code, true));
    };
    let outcome = ctx
        .db()
        .discord_link_codes()
        .redeem(&code, discord_guild_id, ctx.clock().now())
        .await?;
    Ok(match outcome {
        LinkOutcome::Linked { guild_name, .. } => {
            let name = guild_name.as_deref().unwrap_or("LiveChat");
            let description = interpolate(dict.link_success_description, &[("guildName", name)]);
            Reply::ephemeral(
                Embed::new()
                    .with_title(dict.link_success_title)
                    .with_description(description)
                    .with_color(COLOR_SUCCESS),
            )
        }
        LinkOutcome::InvalidCode => error_reply(lang, dict.link_invalid_code, true),
        LinkOutcome::AlreadyLinkedElsewhere => error_reply(lang, dict.link_already_linked, true),
    })
}

// ---------------------------------------------------------------------------
// /stop
// ---------------------------------------------------------------------------

async fn handle_stop(
    ctx: &dyn BotContext,
    lang: Lang,
    guild_id: Option<&GuildId>,
) -> Result<Reply, BotError> {
    let dict = strings(lang);
    let Some(guild_id) = guild_id else {
        return Ok(generic_error_reply(lang));
    };
    let released = ctx.playback().stop_guild(guild_id).await?;
    tracing::info!(
        guild_id = guild_id.as_str(),
        released,
        "arrêt manuel demandé par commande"
    );
    Ok(success_reply(lang, dict.stop_answer, true))
}

// ---------------------------------------------------------------------------
// Calculs de durée (fidèles à `createPlaybackJob` + `getDurationFromGuildId`)
// ---------------------------------------------------------------------------

/// Job duration: video/audio play their own length (`explicit` is ignored);
/// an image or a text uses `explicit`, else the guild default, else the bot
/// default. The guild cap applies last.
/// Durée exacte du média en centièmes, bornée par `maxMediaTime`.
///
/// `None` quand le média n'a pas de durée exacte (image, ligne legacy) : le job
/// retombe alors sur `duration_sec * 100`. La durée exacte est la référence :
/// l'offset de reprise n'est jamais soustrait ici, le dispatch s'en charge.
fn effective_duration_cs(guild: Option<&Guild>, media: Option<&MediaAsset>) -> Option<i64> {
    let asset = media.filter(|asset| asset.kind != MediaKind::Image)?;
    let exact = asset
        .duration_cs
        .filter(|centiseconds| *centiseconds > 0)
        .or_else(|| {
            asset
                .duration_sec
                .filter(|seconds| *seconds > 0)
                .map(|seconds| seconds.saturating_mul(100))
        })?;
    // Un job ne descend jamais sous une seconde (contrat des durées exactes).
    let exact = exact.max(100);
    Some(
        match guild
            .and_then(|guild| guild.max_media_time)
            .filter(|max| *max > 0)
        {
            Some(max) => exact.min(max.saturating_mul(100)).max(100),
            None => exact,
        },
    )
}

fn effective_duration(
    config: &BotConfig,
    guild: Option<&Guild>,
    media: Option<&MediaAsset>,
    explicit: Option<i64>,
) -> i64 {
    let base = match media {
        Some(asset) if asset.kind != MediaKind::Image => {
            asset.duration_sec.unwrap_or(config.default_duration_sec)
        }
        _ => explicit
            .or_else(|| guild.and_then(|guild| guild.default_media_time))
            .unwrap_or(config.default_duration_sec),
    }
    .max(1);
    match guild.and_then(|guild| guild.max_media_time) {
        Some(max) if base > max => max.max(1),
        _ => base,
    }
}

/// `true` when no duration is given or it is a valid display time.
fn duration_in_bounds(duration_sec: Option<i64>) -> bool {
    duration_sec.is_none_or(lc_domain::entities::is_valid_display_duration)
}

fn adjusted_duration(base: i64, offset: Option<i64>, media: Option<&MediaAsset>) -> (i64, i64) {
    match (offset, media) {
        (Some(offset), Some(asset)) if offset > 0 && asset.kind != MediaKind::Image => {
            ((base - offset).max(1), offset)
        }
        _ => (base, 0),
    }
}

// ---------------------------------------------------------------------------
// Fabriques de réponses
// ---------------------------------------------------------------------------

fn success_reply(lang: Lang, description: &str, ephemeral: bool) -> Reply {
    let embed = Embed::new()
        .with_title(strings(lang).success)
        .with_description(description)
        .with_color(COLOR_SUCCESS);
    if ephemeral {
        Reply::ephemeral(embed)
    } else {
        Reply::public(embed)
    }
}

fn error_reply(lang: Lang, description: &str, ephemeral: bool) -> Reply {
    let embed = Embed::new()
        .with_title(strings(lang).error)
        .with_description(description)
        .with_color(COLOR_ERROR);
    if ephemeral {
        Reply::ephemeral(embed)
    } else {
        Reply::public(embed)
    }
}

fn media_error_reply(
    lang: Lang,
    error: &MediaError,
    limits: MediaLimits,
    ephemeral: bool,
) -> Reply {
    error_reply(lang, &error.message(lang, limits), ephemeral)
}

fn failure_reply(
    lang: Lang,
    error: &BotError,
    fallback: MediaErrorCode,
    limits: MediaLimits,
    ephemeral: bool,
) -> Reply {
    let message = match error {
        BotError::Media(media) => media.message(lang, limits),
        _ => fallback.message(lang, limits),
    };
    error_reply(lang, &message, ephemeral)
}

fn not_allowed_reply(lang: Lang) -> Reply {
    Reply::ephemeral(
        Embed::new()
            .with_title(strings(lang).not_allowed)
            .with_color(COLOR_ERROR),
    )
}

fn generic_error_reply(lang: Lang) -> Reply {
    Reply::ephemeral(
        Embed::new()
            .with_title(strings(lang).error)
            .with_description(strings(lang).command_error)
            .with_color(COLOR_ERROR),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use lc_domain::entities::DiscordLinkCode;
    use lc_domain::ids::{GuildId, PairingCode};
    use lc_domain::PairingMode;
    use time::Duration as TimeDuration;

    use super::{dispatch, plan_deferral, refusal_delivery, Deferral, Invocation, RefusalDelivery};
    use crate::context::{Author, BotContext};
    use crate::i18n::{strings, Lang};
    use crate::inputs::{CommandInput, LinkInput, MediaSubmission, PairCodeInput, TalkInput};
    use crate::reply::COLOR_SUCCESS;
    use crate::testing::{admin_author, member_author, sample_now, FakeBotContext};

    fn invocation(input: CommandInput) -> Invocation {
        Invocation::new(None, Lang::Fr, Author::new("john"), input)
    }

    async fn standalone_guild(ctx: &FakeBotContext, raw: &str, name: &str) -> GuildId {
        let guild_id = GuildId::parse(raw).unwrap();
        ctx.db()
            .guilds()
            .create_standalone(&guild_id, name, sample_now())
            .await
            .unwrap();
        guild_id
    }

    async fn seed_link_code(ctx: &FakeBotContext, guild_id: &GuildId, raw: &str) {
        let now = sample_now();
        ctx.db()
            .discord_link_codes()
            .replace_for_guild(&DiscordLinkCode {
                code: PairingCode::parse(raw).unwrap(),
                guild_id: guild_id.clone(),
                created_by_member_id: None,
                expires_at: now + TimeDuration::minutes(10),
                used_at: None,
                created_at: now,
            })
            .await
            .unwrap();
    }

    #[test]
    fn deferral_send_selon_contenu() {
        let empty = invocation(CommandInput::Send(MediaSubmission::default()));
        assert_eq!(plan_deferral(&empty), Deferral::None);

        let text_only = invocation(CommandInput::Send(MediaSubmission {
            text: Some("salut".to_owned()),
            ..MediaSubmission::default()
        }));
        assert_eq!(plan_deferral(&text_only), Deferral::Public);
    }

    #[test]
    fn deferral_hide_et_talk() {
        let hide = invocation(CommandInput::HideSend(MediaSubmission {
            url: Some("https://example.com/x".to_owned()),
            ..MediaSubmission::default()
        }));
        assert_eq!(plan_deferral(&hide), Deferral::Ephemeral);

        let talk = invocation(CommandInput::Talk(TalkInput {
            text: None,
            voice: "bonjour".to_owned(),
        }));
        assert_eq!(plan_deferral(&talk), Deferral::Public);
    }

    #[test]
    fn deferral_media_add() {
        let no_source = invocation(CommandInput::MediaAdd(MediaSubmission::default()));
        assert_eq!(plan_deferral(&no_source), Deferral::None);

        let with_source = invocation(CommandInput::MediaAdd(MediaSubmission {
            media: Some("https://cdn.discordapp.com/x.png".to_owned()),
            ..MediaSubmission::default()
        }));
        // Sans guilde le legacy répond immédiatement not_allowed.
        assert_eq!(plan_deferral(&with_source), Deferral::None);
    }

    #[test]
    fn deferral_pair_code_est_ephemere() {
        // `/pair-code` écrit en base : l'interaction doit être acquittée tout
        // de suite (limite Discord de 3 s), puis éditée avec le code créé.
        let pair = invocation(CommandInput::PairCode(PairCodeInput {
            mode: PairingMode::Normal,
        }));
        assert_eq!(plan_deferral(&pair), Deferral::Ephemeral);
    }

    #[test]
    fn refus_livre_selon_l_accuse_deja_envoye() {
        // Sans accusé, le refus est une réponse initiale éphémère directe.
        assert_eq!(refusal_delivery(Deferral::None), RefusalDelivery::Direct);
        // Accusé éphémère : l'édition de la réponse différée reste privée.
        assert_eq!(
            refusal_delivery(Deferral::Ephemeral),
            RefusalDelivery::EditDeferred
        );
        // Accusé public : la réponse différée doit être supprimée puis
        // remplacée par un suivi éphémère.
        assert_eq!(
            refusal_delivery(Deferral::Public),
            RefusalDelivery::ReplaceWithEphemeralFollowup
        );
    }

    #[test]
    fn deferral_simples() {
        assert_eq!(
            plan_deferral(&invocation(CommandInput::Help)),
            Deferral::None
        );
        assert_eq!(
            plan_deferral(&invocation(CommandInput::Stop)),
            Deferral::Ephemeral
        );
        assert_eq!(
            plan_deferral(&invocation(CommandInput::Link(LinkInput {
                code: "K7QXM2PD".to_owned(),
            }))),
            Deferral::None
        );
    }

    #[tokio::test]
    async fn link_lie_le_serveur_et_repond_en_ephemere() {
        let ctx = FakeBotContext::new().await.unwrap();
        let guild_id = standalone_guild(&ctx, "111", "Les Sardines").await;
        let discord = GuildId::parse("123456789012345678").unwrap();
        seed_link_code(&ctx, &guild_id, "K7QXM2PD").await;

        let outcome = dispatch(
            &ctx,
            Invocation::new(
                Some(discord.clone()),
                Lang::Fr,
                admin_author(),
                CommandInput::Link(LinkInput {
                    code: "k7qxm2pd".to_owned(),
                }),
            ),
        )
        .await;

        assert!(outcome.reply.ephemeral);
        assert_eq!(outcome.reply.embed.color, Some(COLOR_SUCCESS));
        assert_eq!(outcome.reply.embed.title.as_deref(), Some("Serveur lié"));
        assert!(outcome
            .reply
            .embed
            .description
            .as_deref()
            .is_some_and(|text| text.contains("Les Sardines")));
        assert_eq!(
            ctx.db().guilds().resolve_discord(&discord).await.unwrap(),
            guild_id
        );
    }

    #[tokio::test]
    async fn link_refuse_les_non_admins() {
        let ctx = FakeBotContext::new().await.unwrap();
        let guild_id = standalone_guild(&ctx, "111", "Les Sardines").await;
        let discord = GuildId::parse("123456789012345678").unwrap();
        seed_link_code(&ctx, &guild_id, "K7QXM2PD").await;

        let outcome = dispatch(
            &ctx,
            Invocation::new(
                Some(discord.clone()),
                Lang::Fr,
                member_author(),
                CommandInput::Link(LinkInput {
                    code: "K7QXM2PD".to_owned(),
                }),
            ),
        )
        .await;

        assert!(outcome.reply.ephemeral);
        assert_eq!(outcome.reply.embed.color, Some(crate::reply::COLOR_ERROR));
        assert_eq!(
            outcome.reply.embed.title.as_deref(),
            Some(strings(Lang::Fr).not_allowed)
        );
        assert_eq!(
            ctx.db().guilds().resolve_discord(&discord).await.unwrap(),
            discord
        );
    }

    #[tokio::test]
    async fn link_refuse_un_code_invalide() {
        let ctx = FakeBotContext::new().await.unwrap();
        let discord = GuildId::parse("123456789012345678").unwrap();

        for code in ["K7QXM2PD", "pas un code !"] {
            let outcome = dispatch(
                &ctx,
                Invocation::new(
                    Some(discord.clone()),
                    Lang::Fr,
                    admin_author(),
                    CommandInput::Link(LinkInput {
                        code: code.to_owned(),
                    }),
                ),
            )
            .await;

            assert!(outcome.reply.ephemeral);
            assert_eq!(outcome.reply.embed.color, Some(crate::reply::COLOR_ERROR));
            assert_eq!(
                outcome.reply.embed.description.as_deref(),
                Some(strings(Lang::Fr).link_invalid_code)
            );
        }
    }

    #[tokio::test]
    async fn commande_sur_serveur_lie_vise_la_guilde_independante() {
        let mut ctx = FakeBotContext::new().await.unwrap();
        let guild_id = standalone_guild(&ctx, "111", "Les Sardines").await;
        let discord = GuildId::parse("123456789012345678").unwrap();
        ctx.db()
            .guilds()
            .link_discord(&guild_id, Some(&discord))
            .await
            .unwrap();

        ctx.link_author(&guild_id, &admin_author(), lc_domain::GuildRole::Member)
            .await
            .unwrap();

        let outcome = dispatch(
            &ctx,
            Invocation::new(
                Some(discord.clone()),
                Lang::Fr,
                admin_author(),
                CommandInput::Send(MediaSubmission {
                    text: Some("salut".to_owned()),
                    ..MediaSubmission::default()
                }),
            ),
        )
        .await;

        assert_eq!(outcome.reply.embed.color, Some(COLOR_SUCCESS));
        let requests = ctx.playback_mut().requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].guild_id, guild_id);
        assert!(ctx.db().guilds().get(&discord).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn precheck_refuse_chaque_commande_configurable_avant_le_handler() {
        use lc_domain::rights::{RightsTable, Surface};

        // Closed table: every configurable discord cell is denied, so any path
        // that skips the precheck would go on to the handler and answer
        // something other than the ephemeral refusal asserted below.
        let mut ctx = FakeBotContext::new().await.unwrap();
        let mut table = RightsTable::new();
        for action in Surface::Discord.actions() {
            for role in Surface::Discord.columns() {
                table.set_override(Surface::Discord, *action, *role, false);
            }
        }
        ctx.set_rights(table);

        let guild_id = standalone_guild(&ctx, "123456789012345678", "Precheck").await;
        let input_for = |key: crate::catalog::CommandKey| match key {
            crate::catalog::CommandKey::Send | crate::catalog::CommandKey::HideSend => {
                CommandInput::Send(MediaSubmission::default())
            }
            crate::catalog::CommandKey::Talk | crate::catalog::CommandKey::HideTalk => {
                CommandInput::Talk(TalkInput {
                    text: None,
                    voice: "bonjour".to_owned(),
                })
            }
            crate::catalog::CommandKey::MediaAdd => {
                CommandInput::MediaAdd(MediaSubmission::default())
            }
            crate::catalog::CommandKey::Link => CommandInput::Link(LinkInput {
                code: "K7QXM2PD".to_owned(),
            }),
            crate::catalog::CommandKey::Overlays => CommandInput::Overlays,
            crate::catalog::CommandKey::Help => CommandInput::Help,
            crate::catalog::CommandKey::Info => CommandInput::Info,
            crate::catalog::CommandKey::Alive => CommandInput::Alive,
            crate::catalog::CommandKey::PairCode => CommandInput::PairCode(PairCodeInput {
                mode: PairingMode::Normal,
            }),
            crate::catalog::CommandKey::Stop => CommandInput::Stop,
        };

        for command in crate::catalog::COMMANDS {
            let invocation = Invocation::new(
                Some(guild_id.clone()),
                Lang::Fr,
                member_author(),
                input_for(command.key),
            );
            let refused = super::precheck(&ctx, &invocation).await;
            if matches!(command.key, crate::catalog::CommandKey::Link) {
                // `/lier` owns its own Discord-administrator check.
                assert!(refused.is_none(), "{} est hors matrice", command.key.id());
                continue;
            }
            if matches!(
                command.key,
                crate::catalog::CommandKey::Alive
                    | crate::catalog::CommandKey::Help
                    | crate::catalog::CommandKey::Info
            ) {
                // `info` is a fixed cell: closing every configurable cell leaves
                // it open, which proves the fixed column decides, not a bypass.
                assert!(
                    refused.is_none(),
                    "{} reste ouvert par sa cellule figée",
                    command.key.id()
                );
                continue;
            }
            let Some(outcome) = refused else {
                panic!("{} doit passer par le précontrôle", command.key.id());
            };
            assert!(outcome.reply.ephemeral, "{}", command.key.id());
            assert_eq!(outcome.deferral, Deferral::None, "{}", command.key.id());
        }
    }
}
