//! Gateway interactions and their HTTP callbacks.
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use reqwest::{Client, Method, RequestBuilder, Response, redirect::Policy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use talos::{ApplicationId, BotToken, GuildId, InteractionId, UserId};

use crate::state::AppState;

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const API: &str = "https://discord.com/api/v10";
const EPHEMERAL: u32 = 64;

#[derive(Clone)]
pub(crate) struct DiscordHttp(Client);

impl DiscordHttp {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self(
            Client::builder()
                .user_agent(concat!(
                    "DiscordBot (https://github.com/aliceblackrose/sonoryn, ",
                    env!("CARGO_PKG_VERSION"),
                    ")"
                ))
                .redirect(Policy::none())
                .timeout(Duration::from_secs(10))
                .build()?,
        ))
    }

    pub(crate) async fn application_id(&self, token: &BotToken) -> Result<ApplicationId> {
        #[derive(Deserialize)]
        struct Application {
            id: ApplicationId,
        }
        let response = send(
            self.0
                .get(format!("{API}/applications/@me"))
                .header("Authorization", format!("Bot {}", token.expose_secret())),
        )
        .await?;
        Ok(response
            .json::<Application>()
            .await
            .map_err(reqwest::Error::without_url)?
            .id)
    }

    pub(crate) async fn register_commands(
        &self,
        token: &BotToken,
        application: ApplicationId,
        guild: Option<GuildId>,
        definitions: &[Value],
    ) -> Result<()> {
        let scope = guild.map_or_else(String::new, |id| format!("/guilds/{id}"));
        send(
            self.0
                .put(format!("{API}/applications/{application}{scope}/commands"))
                .header("Authorization", format!("Bot {}", token.expose_secret()))
                .json(definitions),
        )
        .await?;
        Ok(())
    }

    pub(super) async fn callback(
        &self,
        interaction: &Interaction,
        kind: u8,
        data: Option<Value>,
    ) -> Result<()> {
        let mut body = json!({"type": kind});
        if let Some(data) = data {
            body["data"] = data;
        }
        let mut url = reqwest::Url::parse(API)?;
        url.path_segments_mut()
            .expect("Discord HTTPS base")
            .extend([
                "interactions",
                &interaction.id.to_string(),
                &interaction.token,
                "callback",
            ]);
        send(self.0.post(url).timeout(Duration::from_secs(3)).json(&body)).await?;
        Ok(())
    }

    pub(super) async fn edit_original(&self, interaction: &Interaction, data: Value) -> Result<()> {
        let mut url = reqwest::Url::parse(API)?;
        url.path_segments_mut()
            .expect("Discord HTTPS base")
            .extend([
                "webhooks",
                &interaction.application_id.to_string(),
                &interaction.token,
                "messages",
                "@original",
            ]);
        send(self.0.request(Method::PATCH, url).json(&data)).await?;
        Ok(())
    }
}

async fn send(request: RequestBuilder) -> Result<Response> {
    // Interaction tokens are embedded in URLs. Keep them out of error reporting.
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!("Discord HTTP {}", response.status())).into());
    }
    Ok(response)
}

#[derive(Deserialize)]
pub(crate) struct Interaction {
    id: InteractionId,
    pub(crate) application_id: ApplicationId,
    token: String,
    pub(super) guild_id: Option<GuildId>,
    #[serde(rename = "type")]
    pub(crate) kind: u8,
    pub(super) data: Option<Value>,
    member: Option<Member>,
    user: Option<User>,
}

#[derive(Deserialize)]
struct Member {
    user: Option<User>,
}

#[derive(Deserialize)]
struct User {
    id: UserId,
}

impl Interaction {
    pub(super) fn user_id(&self) -> Option<UserId> {
        self.member
            .as_ref()
            .and_then(|member| member.user.as_ref())
            .or(self.user.as_ref())
            .map(|user| user.id)
    }

    pub(crate) fn command_name(&self) -> &str {
        self.data
            .as_ref()
            .and_then(|data| data["name"].as_str())
            .unwrap_or_default()
    }

    pub(super) fn options(&self) -> &[Value] {
        self.data
            .as_ref()
            .and_then(|data| data["options"].as_array())
            .map_or(&[], Vec::as_slice)
    }
}

pub(super) struct Context {
    state: AppState,
    interaction: Interaction,
    http: DiscordHttp,
    deferred: AtomicBool,
}

impl Context {
    pub(super) fn new(state: AppState, interaction: Interaction, http: DiscordHttp) -> Self {
        Self {
            state,
            interaction,
            http,
            deferred: AtomicBool::new(false),
        }
    }

    pub(super) fn data(&self) -> &AppState {
        &self.state
    }

    pub(super) fn interaction(&self) -> &Interaction {
        &self.interaction
    }

    pub(super) fn command_name(&self) -> &str {
        self.interaction.command_name()
    }

    pub(super) async fn defer_ephemeral(&self) -> Result<()> {
        self.http
            .callback(&self.interaction, 5, Some(json!({"flags": EPHEMERAL})))
            .await?;
        self.deferred.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub(super) async fn reply_embed(&self, embed: Embed) -> Result<()> {
        self.reply_card(embed, Vec::new(), false).await
    }

    pub(super) async fn reply_ephemeral_embed(&self, embed: Embed) -> Result<()> {
        self.reply_card(embed, Vec::new(), true).await
    }

    pub(super) async fn reply_card(
        &self,
        embed: Embed,
        components: Vec<super::panel::ActionRow>,
        ephemeral: bool,
    ) -> Result<()> {
        let mut data = json!({"embeds": [embed], "components": components});
        if self.deferred.load(Ordering::Relaxed) {
            self.http.edit_original(&self.interaction, data).await
        } else {
            if ephemeral {
                data["flags"] = json!(EPHEMERAL);
            }
            self.http.callback(&self.interaction, 4, Some(data)).await
        }
    }
}

/// Outbound fields used by Sonoryn's embeds.
#[derive(Default, Serialize)]
pub(super) struct Embed {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) color: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) footer: Option<EmbedFooter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) author: Option<EmbedAuthor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) thumbnail: Option<EmbedMedia>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) fields: Vec<EmbedField>,
}

#[derive(Serialize)]
pub(super) struct EmbedAuthor {
    pub(super) name: String,
}

#[derive(Serialize)]
pub(super) struct EmbedFooter {
    pub(super) text: String,
}

#[derive(Serialize)]
pub(super) struct EmbedMedia {
    pub(super) url: String,
}

#[derive(Serialize)]
pub(super) struct EmbedField {
    pub(super) name: String,
    pub(super) value: String,
    pub(super) inline: bool,
}
