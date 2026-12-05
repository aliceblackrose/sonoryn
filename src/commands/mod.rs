mod diagnostics;
pub(crate) mod interaction;
pub(crate) mod panel;
mod play;
mod playback;
mod playback_controls;
mod playlist;
mod queue;
mod ui;
mod voice_control;

use serde_json::{Value, json};
use talos::GuildId;

use self::{
    interaction::{Context, DiscordHttp, Interaction, Result},
    ui::notice,
};
use crate::state::AppState;

pub(crate) const APPLICATION_COMMAND: u8 = 2;
pub(crate) const AUTOCOMPLETE: u8 = 4;

pub(crate) fn definitions(guild: Option<GuildId>) -> Vec<Value> {
    [
        ("ping", "Check whether Sonoryn is online", false, vec![]),
        ("health", "Check Sonoryn's runtime dependencies", false, vec![]),
        ("voice", "Show the voice channel Sonoryn currently sees you in", true, vec![]),
        ("help", "Explore Sonoryn's music commands", false, vec![]),
        ("play", "Play a song or add it to the queue", true, vec![json!({"type": 3, "name": "query", "description": "Song URL or search query", "required": true, "min_length": 1, "max_length": 200, "autocomplete": true}),]),
        ("player", "Open Sonoryn's interactive music player", true, vec![]),
        ("skip", "Skip the current track", true, vec![]),
        ("pause", "Pause the current track", true, vec![]),
        ("resume", "Resume a paused track", true, vec![]),
        ("stop", "Stop playback and clear the queue", true, vec![]),
        ("remove", "Remove a queued track by its queue position", true, vec![json!({"type": 4, "name": "position", "description": "One-based queue position", "required": true, "min_value": 1}),]),
        ("move", "Move a queued track to another queue position", true, vec![json!({"type": 4, "name": "from", "description": "Current one-based queue position", "required": true, "min_value": 1}),json!({"type": 4, "name": "to", "description": "New one-based queue position", "required": true, "min_value": 1}),]),
        ("queue", "Show the current music queue", true, vec![]),
        ("nowplaying", "Show the track Sonoryn is currently playing", true, vec![]),
        ("seek", "Seek the current track to a playback position", true, vec![json!({"type": 3, "name": "position", "description": "Position as seconds, M:SS, or H:MM:SS", "required": true, "min_length": 1, "max_length": 20}),]),
        ("volume", "Set playback volume from 0 to 100 percent", true, vec![json!({"type": 4, "name": "percent", "description": "Volume percentage", "required": true, "min_value": 0, "max_value": 100}),]),
        ("playlist", "Add a bounded playlist to the music queue", true, vec![json!({"type": 3, "name": "url", "description": "Playlist URL", "required": true, "min_length": 1, "max_length": 500}),json!({"type": 4, "name": "limit", "description": "Maximum tracks to add", "required": false, "min_value": 1, "max_value": 25}),]),
        ("shuffle", "Shuffle the queued tracks", true, vec![]),
        ("loop", "Show or change the playback loop mode", true, vec![json!({"type": 3, "name": "mode", "description": "Loop mode", "required": false, "choices": [{"name": "Off", "value": "off"}, {"name": "Track", "value": "track"}, {"name": "Queue", "value": "queue"}]}),]),
        ("queue-page", "Show a page of the current music queue", true, vec![json!({"type": 4, "name": "page", "description": "One-based queue page", "required": false, "min_value": 1}),]),
        ("previous", "Play the previous track from this guild's history", true, vec![]),
        ("history", "Show recent playback history", true, vec![]),
        ("join", "Join your current voice channel", true, vec![]),
        ("leave", "Disconnect Sonoryn from voice", true, vec![]),
    ]
    .into_iter()
    .map(|(name, description, guild_only, options): (&str, &str, bool, Vec<Value>)| {
        let mut command = json!({"type": 1, "name": name, "description": description, "options": options});
        if guild_only && guild.is_none() {
            command["contexts"] = json!([0]);
        }
        command
    })
    .collect()
}

pub(crate) async fn dispatch(
    http: DiscordHttp,
    state: AppState,
    interaction: Interaction,
    definition: Option<&Value>,
    busy: bool,
) -> Result<()> {
    if interaction.kind == AUTOCOMPLETE {
        let choices = if !busy
            && interaction.guild_id.is_some()
            && interaction.command_name() == "play"
            && let Some(input) = interaction.options().iter().find_map(|option| {
                (option["name"] == "query" && option["focused"] == true)
                    .then(|| option["value"].as_str())
                    .flatten()
            }) {
            tokio::time::timeout(
                std::time::Duration::from_millis(2_500),
                play::play_query_autocomplete(&state, input),
            )
            .await
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        return http
            .callback(&interaction, 8, Some(json!({"choices": choices})))
            .await;
    }

    let ctx = Context::new(state, interaction, http);
    if busy {
        return ctx
            .reply_ephemeral_embed(notice("Sonoryn", "The player is busy. Please try again."))
            .await;
    }
    let Some(definition) = definition else {
        return ctx
            .reply_ephemeral_embed(notice("Sonoryn", "This command is outdated."))
            .await;
    };
    if ctx.interaction().guild_id.is_none() && definition["contexts"] == json!([0]) {
        return ctx
            .reply_ephemeral_embed(notice(
                "Sonoryn",
                "This command can only be used in a server.",
            ))
            .await;
    }
    if !valid_options(ctx.interaction(), definition) {
        return invalid(&ctx).await;
    }

    match ctx.command_name() {
        "ping" => diagnostics::ping(ctx).await,
        "health" => diagnostics::health(ctx).await,
        "voice" => diagnostics::voice(ctx).await,
        "help" => diagnostics::help(ctx).await,
        "play" => {
            let Some(query) = option(&ctx, "query")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return invalid(&ctx).await;
            };
            play::play(ctx, query).await
        }
        "player" => panel::player(ctx).await,
        "skip" => playback::skip(ctx).await,
        "pause" => playback::pause(ctx).await,
        "resume" => playback::resume(ctx).await,
        "stop" => playback::stop(ctx).await,
        "remove" => {
            let Some(position) = option(&ctx, "position").and_then(Value::as_i64) else {
                return invalid(&ctx).await;
            };
            playback::remove(ctx, position).await
        }
        "move" => {
            let Some(from) = option(&ctx, "from").and_then(Value::as_i64) else {
                return invalid(&ctx).await;
            };
            let Some(to) = option(&ctx, "to").and_then(Value::as_i64) else {
                return invalid(&ctx).await;
            };
            playback::move_track(ctx, from, to).await
        }
        "queue" => playback::queue(ctx).await,
        "nowplaying" => playback::nowplaying(ctx).await,
        "seek" => {
            let Some(position) = option(&ctx, "position")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return invalid(&ctx).await;
            };
            playback_controls::seek(ctx, position).await
        }
        "volume" => {
            let Some(percent) = option(&ctx, "percent").and_then(Value::as_i64) else {
                return invalid(&ctx).await;
            };
            playback_controls::volume(ctx, percent).await
        }
        "playlist" => {
            let Some(url) = option(&ctx, "url")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return invalid(&ctx).await;
            };
            let limit = option(&ctx, "limit").and_then(Value::as_i64);
            playlist::playlist(ctx, url, limit).await
        }
        "shuffle" => queue::shuffle(ctx).await,
        "loop" => {
            let mode = option(&ctx, "mode")
                .and_then(Value::as_str)
                .map(str::to_owned);
            queue::loop_mode(ctx, mode).await
        }
        "queue-page" => {
            let page = option(&ctx, "page").and_then(Value::as_i64);
            queue::queue_page(ctx, page).await
        }
        "previous" => queue::previous(ctx).await,
        "history" => queue::history(ctx).await,
        "join" => voice_control::join(ctx).await,
        "leave" => voice_control::leave(ctx).await,
        _ => invalid(&ctx).await,
    }
}

fn option<'a>(ctx: &'a Context, name: &str) -> Option<&'a Value> {
    ctx.interaction()
        .options()
        .iter()
        .find(|option| option["name"] == name)
        .and_then(|option| option.get("value"))
}

async fn invalid(ctx: &Context) -> Result<()> {
    ctx.reply_ephemeral_embed(notice("Sonoryn", "This command received invalid options."))
        .await
}

fn valid_options(interaction: &Interaction, definition: &Value) -> bool {
    let Some(options) = definition["options"].as_array() else {
        return false;
    };
    options.iter().all(|spec| {
        let Some(value) = interaction
            .options()
            .iter()
            .find(|option| option["name"] == spec["name"])
            .and_then(|option| option.get("value"))
        else {
            return spec["required"] == false;
        };

        if let Some(choices) = spec["choices"].as_array()
            && !choices.iter().any(|choice| choice["value"] == *value)
        {
            return false;
        }

        match spec["type"].as_u64() {
            Some(3) => value.as_str().is_some_and(|text| {
                let length = text.encode_utf16().count() as u64;
                spec["min_length"].as_u64().is_none_or(|min| length >= min)
                    && spec["max_length"].as_u64().is_none_or(|max| length <= max)
            }),
            Some(4) => value.as_i64().is_some_and(|number| {
                spec["min_value"].as_i64().is_none_or(|min| number >= min)
                    && spec["max_value"].as_i64().is_none_or(|max| number <= max)
            }),
            _ => false,
        }
    })
}
