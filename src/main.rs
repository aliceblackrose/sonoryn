mod commands;
mod gateway_control;
mod history;
mod persistence;
mod state;
mod voice_manager;

use std::{
    env, io,
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use talos::{
    Application, BotToken, GuildId, UserId,
    gateway::{Dispatch, Gateway, GatewayError, Intents, Recovery},
    rest::RestClient,
};
use tokio::{
    sync::{Semaphore, mpsc, oneshot, watch},
    task::JoinSet,
};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::{
    commands::interaction::{DiscordHttp, Interaction},
    gateway_control::VoiceGateway,
    state::{AppState, GuildVoiceSnapshot, VoiceCache},
    voice_manager::VoiceManager,
};

type MainResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const GATEWAY_CONTROL_CAPACITY: usize = 64;
const DISPATCH_CAPACITY: usize = 1_024;

#[tokio::main]
async fn main() -> MainResult<()> {
    init_tracing();
    init_tls_provider()?;

    let token = env::var("DISCORD_TOKEN")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "DISCORD_TOKEN is required"))?;
    let token = BotToken::new(token)?;
    let guild = match env::var("SONORYN_DEV_GUILD_ID") {
        Ok(value) => Some(value.parse::<GuildId>()?),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let http = DiscordHttp::new()?;
    // Existing deployments only need a bot token. Query the bot's application
    // identity before constructing Talos's application-scoped REST client.
    let application_id = http.application_id(&token).await?;
    let rest = RestClient::new(
        &Application::new(application_id),
        BotToken::new(token.expose_secret().to_owned())?,
    )?;

    let (gateway_control, mut gateway_controls) = mpsc::channel(GATEWAY_CONTROL_CAPACITY);
    let state = AppState::new(gateway_control)?;
    let (database, saved) = persistence::Database::open().await?;
    let checkpoints = persistence::restore(&state, saved).await;
    let (mut voice_manager, mut voice_events) = VoiceManager::new(
        state.player_manager.clone(),
        state.history_manager.clone(),
        state.resolver.clone(),
        checkpoints.clone(),
    );
    let (voice_control, control) = watch::channel(None);
    let sequence = Arc::new(AtomicU64::new(0));
    let voice_gateway = VoiceGateway {
        control,
        sequence: sequence.clone(),
    };
    let (dispatches, mut events) = mpsc::channel(DISPATCH_CAPACITY);
    let (stop_gateway, stop) = oneshot::channel();
    let gateway_task = tokio::spawn(run_gateway(rest, voice_control, sequence, dispatches, stop));

    let definitions = Arc::new(commands::definitions(guild));
    let (registration_done, mut registration_result) = oneshot::channel();
    let mut registration = Some((token, registration_done));
    let mut registered = false;
    let mut command_tasks = JoinSet::new();
    let command_slots = Arc::new(Semaphore::new(64));
    let panel_slots = Arc::new(Semaphore::new(32));
    let mut bot_user_id: Option<UserId> = None;

    let (stop_saver, saver) = oneshot::channel();
    let saver_task = tokio::spawn(save_periodically(
        database.clone(),
        state.clone(),
        checkpoints.clone(),
        saver,
    ));
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    let gateway_result: MainResult<()> = async {
        loop {
            tokio::select! {
                signal = &mut shutdown => {
                    signal?;
                    info!("shutdown signal received");
                    break;
                }
                result = &mut registration_result, if !registered => {
                    result??;
                    registered = true;
                    info!("Discord application commands synchronized");
                }
                Some(control) = gateway_controls.recv() => {
                    voice_manager.handle_control(control, &voice_gateway, bot_user_id).await;
                }
                Some(worker_event) = voice_events.recv() => {
                    voice_manager.handle_worker_event(worker_event, &voice_gateway).await;
                }
                completed = command_tasks.join_next(), if !command_tasks.is_empty() => {
                    if let Some(Err(error)) = completed {
                        error!(%error, "Discord interaction task failed");
                    }
                }
                event = events.recv() => {
                    let Some(event) = event else { break };
                    match event.name.as_str() {
                        "READY" => {
                            let user = event.ready_user_id()?.ok_or_else(|| io::Error::other("missing Gateway user"))?;
                            if bot_user_id.replace(user).is_some() {
                                // A fresh Identify invalidates the old guild and voice state.
                                voice_events.close();
                                voice_manager.shutdown(&voice_gateway).await;
                                for entry in checkpoints.write().await.values_mut() {
                                    entry.generation = 0;
                                }
                                (voice_manager, voice_events) = VoiceManager::new(
                                    state.player_manager.clone(),
                                    state.history_manager.clone(),
                                    state.resolver.clone(),
                                    checkpoints.clone(),
                                );
                            } else if let Some((token, done)) = registration.take() {
                                let http = http.clone();
                                let definitions = definitions.clone();
                                command_tasks.spawn(async move {
                                    let result = http.register_commands(&token, application_id, guild, &definitions).await;
                                    let _ = done.send(result);
                                });
                            }
                            *state.cache.write().await = VoiceCache::default();
                            info!("Sonoryn Gateway connected");
                        }
                        "GUILD_CREATE" => {
                            let guild: GuildVoiceSnapshot = serde_json::from_value(event.data)?;
                            state.cache.write().await.load_guild(&guild);
                            if let Some(bot) = bot_user_id {
                                let channel = checkpoints.read().await.get(&guild.id)
                                    .filter(|entry| entry.generation == 0)
                                    .map(|entry| entry.checkpoint.channel_id);
                                if let Some(channel) = channel
                                    && guild.voice_states.iter().any(|voice| {
                                        voice.channel_id == Some(channel) && voice.user_id != bot
                                    })
                                {
                                    voice_manager.restore_voice(guild.id, channel, &voice_gateway, bot).await;
                                }
                            }
                        }
                        "GUILD_DELETE" => {
                            let guild: GuildVoiceSnapshot = serde_json::from_value(event.data)?;
                            state.cache.write().await.remove_guild(guild.id);
                        }
                        "VOICE_STATE_UPDATE" => {
                            if let Some(voice) = event.voice_state()? {
                                state.cache.write().await.update(voice);
                            }
                            voice_manager.handle_dispatch(&event).await;
                        }
                        "VOICE_SERVER_UPDATE" => voice_manager.handle_dispatch(&event).await,
                        "INTERACTION_CREATE" => {
                            let Ok(interaction) = serde_json::from_value::<Interaction>(event.data) else {
                                warn!("invalid Discord interaction");
                                continue;
                            };
                            if interaction.application_id != application_id {
                                warn!("received an interaction for another Discord application");
                                continue;
                            }
                            let panel = commands::panel::owns(&interaction);
                            if panel || matches!(interaction.kind, commands::APPLICATION_COMMAND | commands::AUTOCOMPLETE) {
                                let http = http.clone();
                                let state = state.clone();
                                let definitions = definitions.clone();
                                let slots = if panel { &panel_slots } else { &command_slots };
                                let permit = slots.clone().try_acquire_owned().ok();
                                command_tasks.spawn(async move {
                                    let busy = permit.is_none();
                                    let result = if panel {
                                        commands::panel::handle(&http, &state, &interaction, busy).await
                                    } else {
                                        let definition = definitions.iter().find(|definition| {
                                            definition["name"] == interaction.command_name()
                                        });
                                        commands::dispatch(http, state, interaction, definition, busy).await
                                    };
                                    if let Err(error) = result {
                                        error!(%error, "Discord interaction failed");
                                    }
                                    drop(permit);
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    let _ = stop_saver.send(());
    if let Err(error) = saver_task.await {
        error!(%error, "checkpoint task failed");
    }
    gateway_controls.close();
    while let Ok(control) = gateway_controls.try_recv() {
        VoiceManager::reject_control(control);
    }
    voice_events.close();
    voice_manager.shutdown(&voice_gateway).await;
    while let Some(result) = command_tasks.join_next().await {
        if let Err(error) = result {
            error!(%error, "Discord interaction task stopped during shutdown");
        }
    }

    let saved = database.save(&state, &checkpoints).await;
    let _ = stop_gateway.send(());
    let disconnected = gateway_task.await;
    saved?;
    gateway_result?;
    disconnected??;
    Ok(())
}

async fn run_gateway(
    rest: RestClient,
    voice_control: watch::Sender<Option<talos::gateway::voice::VoiceControl>>,
    sequence: Arc<AtomicU64>,
    dispatches: mpsc::Sender<Dispatch>,
    mut stop: oneshot::Receiver<()>,
) -> MainResult<()> {
    let intents = Intents::GUILDS.union(Intents::GUILD_VOICE_STATES);
    let mut gateway = tokio::task::block_in_place(|| Gateway::discover(&rest, intents))?;
    let mut attempts = 0u32;
    loop {
        let (control, commands) = gateway.voice_control();
        voice_control.send_replace(Some(control));
        let mut delivery_error = None;
        let result = tokio::select! {
            _ = &mut stop => return Ok(()),
            result = gateway.run_with_voice(commands, |event| {
                sequence.store(event.sequence, Ordering::Release);
                if matches!(event.name.as_str(), "READY" | "RESUMED") {
                    attempts = 0;
                }
                if !matches!(event.name.as_str(),
                    "READY" | "GUILD_CREATE" | "GUILD_DELETE" | "VOICE_STATE_UPDATE"
                    | "VOICE_SERVER_UPDATE" | "INTERACTION_CREATE"
                ) {
                    return ControlFlow::Continue(());
                }
                match dispatches.try_send(event) {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(mpsc::error::TrySendError::Closed(_)) => ControlFlow::Break(()),
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        delivery_error = Some(io::Error::other("Discord Gateway dispatch queue is full"));
                        ControlFlow::Break(())
                    }
                }
            }) => result,
        };
        voice_control.send_replace(None);
        if let Some(error) = delivery_error {
            return Err(error.into());
        }
        let Err(error) = result else { return Ok(()) };
        let identify = matches!(
            error,
            GatewayError::Reconnect {
                recovery: Recovery::Identify
            } | GatewayError::Closed {
                recovery: Recovery::Identify,
                ..
            }
        );
        let resume = gateway.can_resume()
            && matches!(
                error,
                GatewayError::Transport
                    | GatewayError::HeartbeatTimeout
                    | GatewayError::TimedOut
                    | GatewayError::ProxyHandshake
                    | GatewayError::ProxyRejected { status: 500..=599 }
                    | GatewayError::Reconnect {
                        recovery: Recovery::Resume
                    }
                    | GatewayError::Closed {
                        recovery: Recovery::Resume,
                        ..
                    }
            );
        if !(identify || resume) || attempts >= 5 {
            return Err(error.into());
        }
        warn!(%error, "reconnecting to the Discord Gateway");
        tokio::select! {
            _ = &mut stop => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(1 << attempts)) => {}
        }
        attempts += 1;
        if identify {
            gateway = tokio::task::block_in_place(|| Gateway::discover(&rest, intents))?;
        }
    }
}

async fn save_periodically(
    database: persistence::Database,
    state: AppState,
    checkpoints: persistence::Checkpoints,
    mut stop: oneshot::Receiver<()>,
) {
    let mut timer = tokio::time::interval(std::time::Duration::from_secs(2));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = timer.tick() => {
                if let Err(error) = database.save(&state, &checkpoints).await {
                    warn!(%error, "failed to save playback checkpoint");
                }
            }
        }
    }
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

// Select one process-wide provider explicitly because dependencies can enable
// both Rustls crypto backends through Cargo feature unification.
fn init_tls_provider() -> io::Result<()> {
    rind_rustls::default_provider()
        .install_default()
        .map_err(|_| io::Error::other("Rustls crypto provider already initialized"))?;
    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("sonoryn=info,talos=info"));

    tracing_subscriber::fmt().with_env_filter(filter).init();
}

#[cfg(test)]
mod tls_provider_tests {
    #[test]
    fn explicit_provider_allows_tls_client_config() {
        super::init_tls_provider().expect("initialize process crypto provider");
        let _config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
    }
}
