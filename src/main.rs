mod commands;
mod dave_provider;
mod gateway_control;
mod history;
mod persistence;
mod state;
mod voice_manager;

use std::{env, io};

#[cfg(feature = "ffmpeg")]
use std::process::Output;

use gloam_commands::{DispatchOutcome, Framework, Registration};
use gloamwire::{
    RestClient,
    gateway::{GatewayConfig, GatewayConnection, GatewayEvent, GatewayIntents, TypedDispatchEvent},
    model::{GuildId, UserId},
};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    task::JoinSet,
};
#[cfg(feature = "ffmpeg")]
use tokio::process::Command;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::{commands::command_list, state::AppState, voice_manager::VoiceManager};

type MainResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const GATEWAY_CONTROL_CAPACITY: usize = 64;
#[cfg(feature = "ffmpeg")]
const TOOL_VERSION_LIMIT: usize = 160;

#[tokio::main]
async fn main() -> MainResult<()> {
    init_tracing();
    init_tls_provider()?;

    let token = env::var("DISCORD_TOKEN")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "DISCORD_TOKEN is required"))?;
    let registration = registration_from_env()?;
    verify_runtime_dependencies().await?;

    let rest = RestClient::new(&token)?;
    let gateway_bot = rest.get_gateway_bot().await?;
    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    let config = GatewayConfig::from_gateway_bot(token, intents, &gateway_bot);
    let mut gateway = GatewayConnection::connect(config).await?;

    let (gateway_control, mut gateway_controls) = mpsc::channel(GATEWAY_CONTROL_CAPACITY);
    let state = AppState::new(gateway_control);
    if env::var("SONORYN_RESOLVER_IPV4_ONLY").as_deref() == Ok("1") {
        info!("media resolver configured for IPv4 only");
    }
    let (database, saved) = persistence::Database::open().await?;
    let checkpoints = persistence::restore(&state, saved).await;
    let (mut voice_manager, mut voice_events) = VoiceManager::new(
        state.player_manager.clone(),
        state.history_manager.clone(),
        state.resolver.clone(),
        checkpoints.clone(),
    );
    let framework = Framework::builder(state.clone())
        .commands(command_list())
        .registration(registration)
        .max_concurrent_commands(64)
        // Leave time for the 2.2-second resolver budget and autocomplete reply.
        .autocomplete_timeout(std::time::Duration::from_millis(2_500))
        .build()?;

    let mut command_tasks = JoinSet::new();
    let panel_slots = std::sync::Arc::new(Semaphore::new(32));
    let mut synchronized = registration == Registration::None;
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

    info!("Sonoryn Gateway connected");

    let gateway_result: MainResult<()> = async {
        loop {
            tokio::select! {
                signal = &mut shutdown => {
                    signal?;
                    info!("shutdown signal received");
                    break;
                }
                control = gateway_controls.recv() => {
                    if let Some(control) = control {
                        voice_manager
                            .handle_control(control, &mut gateway, bot_user_id)
                            .await;
                    }
                }
                worker_event = voice_events.recv() => {
                    if let Some(worker_event) = worker_event {
                        voice_manager
                            .handle_worker_event(worker_event, &mut gateway)
                            .await;
                    }
                }
                event = gateway.next_event() => {
                    let event = event?;

                    if let GatewayEvent::Dispatch(dispatch) = &event {
                        let typed = {
                            let mut cache = state.cache.write().await;
                            cache.update_dispatch(dispatch)?
                        };

                        voice_manager.handle_dispatch(dispatch, &mut gateway).await;

                        if let TypedDispatchEvent::InteractionCreate(interaction) = &typed
                            && commands::panel::owns(interaction)
                        {
                            let interaction = interaction.clone();
                            let state = state.clone();
                            let rest = rest.clone();
                            let permit = panel_slots.clone().try_acquire_owned().ok();
                            command_tasks.spawn(async move {
                                let busy = permit.is_none();
                                if let Err(error) = commands::panel::handle(
                                    &rest, &state, &interaction, busy,
                                )
                                .await
                                {
                                    error!(%error, "player interaction failed");
                                }
                                drop(permit);
                            });
                        }

                        if let TypedDispatchEvent::Ready(ready) = &typed {
                            bot_user_id = Some(ready.user.id);
                            if !synchronized {
                                framework
                                    .synchronize_commands(&rest, ready.application.id)
                                    .await?;
                                synchronized = true;
                                info!("Discord application commands synchronized");
                            }
                        }
                        if let TypedDispatchEvent::GuildCreate(guild) = &typed
                            && let Some(bot_id) = bot_user_id
                        {
                            let channel = checkpoints
                                .read()
                                .await
                                .get(&guild.id)
                                .filter(|entry| entry.generation == 0)
                                .map(|entry| entry.checkpoint.channel_id);
                            if let Some(channel_id) = channel
                                && guild.voice_states.iter().any(|voice| {
                                    voice.channel_id == Some(channel_id) && voice.user_id != bot_id
                                })
                            {
                                voice_manager
                                    .restore_voice(guild.id, channel_id, &mut gateway, bot_id)
                                    .await;
                            }
                        }
                    }

                    match framework.dispatch(&rest, &event)? {
                        DispatchOutcome::Spawned(task) => {
                            let command_name = task.command_name();
                            command_tasks.spawn(async move {
                                if let Err(error) = task.join().await {
                                    error!(command = command_name, error = %error, "command task failed");
                                }
                            });
                        }
                        DispatchOutcome::AtCapacity { name } => {
                            warn!(command = name, "command rejected at capacity");
                        }
                        DispatchOutcome::Unregistered { name } => {
                            warn!(command = %name, "unregistered Discord command received");
                        }
                        DispatchOutcome::Ignored => {}
                    }

                    reap_command_tasks(&mut command_tasks);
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
    voice_manager.shutdown(&mut gateway).await;
    while let Some(result) = command_tasks.join_next().await {
        if let Err(error) = result {
            error!(error = %error, "command supervisor task failed during shutdown");
        }
    }

    let saved = database.save(&state, &checkpoints).await;
    let disconnected = gateway.shutdown().await;
    saved?;
    gateway_result?;
    disconnected?;
    Ok(())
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

fn registration_from_env() -> MainResult<Registration> {
    match env::var("SONORYN_DEV_GUILD_ID") {
        Ok(value) => {
            let guild_id = value.parse::<u64>().map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid SONORYN_DEV_GUILD_ID: {error}"),
                )
            })?;
            Ok(Registration::Guild(GuildId::new(guild_id)))
        }
        Err(env::VarError::NotPresent) => Ok(Registration::Global),
        Err(error) => Err(Box::new(error)),
    }
}

async fn verify_runtime_dependencies() -> MainResult<()> {
    use sonoryn::media::AudioBackend;

    match AudioBackend::configured()? {
        AudioBackend::Native => info!("experimental native audio backend selected"),
        AudioBackend::Ffmpeg => {
            #[cfg(feature = "ffmpeg")]
            verify_runtime_dependency("ffmpeg", &["-version"]).await?;
        }
    }
    Ok(())
}

#[cfg(feature = "ffmpeg")]
async fn verify_runtime_dependency(binary: &str, args: &[&str]) -> MainResult<()> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        Command::new(binary).args(args).kill_on_drop(true).output(),
    )
    .await
    .map_err(|_| io::Error::other(format!("startup check for `{binary}` timed out")))?
    .map_err(|error| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("required runtime dependency `{binary}` is not available on PATH: {error}"),
        )
    })?;

    if !output.status.success() {
        return Err(io::Error::other(format!(
            "runtime dependency `{binary}` failed its startup check with status {}",
            output.status
        ))
        .into());
    }

    if let Some(version) = first_output_line(&output) {
        info!(tool = binary, version = %version, "runtime dependency available");
    } else {
        info!(tool = binary, "runtime dependency available");
    }
    Ok(())
}

#[cfg(feature = "ffmpeg")]
fn first_output_line(output: &Output) -> Option<String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(TOOL_VERSION_LIMIT).collect())
}

fn reap_command_tasks(tasks: &mut JoinSet<()>) {
    while let Some(result) = tasks.try_join_next() {
        if let Err(error) = result {
            error!(error = %error, "command supervisor task failed");
        }
    }
}

// Select one process-wide provider explicitly because dependencies can enable
// both Rustls crypto backends through Cargo feature unification.
fn init_tls_provider() -> io::Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| io::Error::other("Rustls crypto provider already initialized"))?;
    info!("Rustls crypto provider initialized (ring)");
    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("sonoryn=info,gloamwire=info,gloam_commands=info"));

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
