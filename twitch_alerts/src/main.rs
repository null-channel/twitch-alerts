#![warn(clippy::unwrap_in_result)]
mod ai_manager;
mod auth;
mod frontend;
mod local;
mod messages;
mod opts;
mod utils;

use crate::frontend::{FrontendApi, HostInfo};
use ai_manager::AIManager;
use clap::Parser;
use local::{LocalTwitch, LocalTwitchServer};
use opts::{Cli, Commands, ServerArgs};
use tokio::sync::mpsc;
use twitch_api::HelixClient;
use twitch_common::twitch_listener::websocket::WebsocketClient;

static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("./src/migrations");

fn main() -> anyhow::Result<()> {
    utils::install_utils()?;
    let mut cmd = Cli::parse();
    // Local mode redirects the Twitch client through environment variables, which is only
    // safe here, before the runtime starts its threads.
    let local = match &mut cmd.command {
        Commands::Server(opts) if opts.local => Some(LocalTwitchServer::prepare(opts)?),
        _ => None,
    };
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(32)
        .enable_all()
        .build()?
        .block_on(run(cmd, local))
}

async fn run(cmd: Cli, local: Option<LocalTwitchServer>) -> anyhow::Result<()> {
    tracing::debug!("Starting twitch_alerts {}", env!("CARGO_PKG_VERSION"));

    match cmd.command {
        Commands::Server(opts) => {
            run_server(&opts, local).await?;
        }
        Commands::Authorize(opts) => auth::authorize(&opts).await?,
    }

    Ok(())
}

pub async fn run_server(opts: &ServerArgs, local: Option<LocalTwitchServer>) -> anyhow::Result<()> {
    let Some(local) = local else {
        return serve(opts, None).await;
    };
    // The emulated Twitch runs beside the server, which uses it as it would use twitch.tv.
    let test_events = local.handle();
    tokio::select! {
        result = local.run() => result,
        result = serve(opts, Some(test_events)) => result,
    }
}

/// Run the alerts server. `test_events` is the emulated Twitch of local mode, if any.
async fn serve(opts: &ServerArgs, test_events: Option<LocalTwitch>) -> anyhow::Result<()> {
    let client: HelixClient<'static, _> =
        twitch_api::HelixClient::with_client(auth::http_client()?);
    let mut auth = auth::TokenManager::load(client.get_client().clone(), &opts.twitch).await?;
    let token = auth.token.clone();
    let user_id = if let Some(ref id) = opts.twitch.channel_id {
        id.clone().into()
    } else if let Some(ref login) = opts.twitch.channel_login {
        client
            .get_user_from_login(login, &*token.read().await)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no user found with name {login}"))?
            .id
    } else {
        token.read().await.user_id.clone()
    };
    anyhow::ensure!(
        user_id == token.read().await.user_id,
        "authorize as the broadcaster whose alerts you want to monitor"
    );

    let openai = &opts.llm.openai;
    let openai_key = openai.openai_key.clone().filter(|key| !key.is_empty());
    anyhow::ensure!(
        openai_key.is_some() || openai.openai_url.is_some(),
        "set OPENAI_KEY, or OPENAI_URL to use an OpenAI-compatible server such as a local model"
    );

    // set up sqlite database
    // TODO: Make this required in the args you fool
    let Some(db_path) = opts.db_path.clone() else {
        anyhow::bail!("db path is required");
    };

    let sqlite_pool =
        sql_common::setup::setup_sqlite_migrations(db_path.clone(), &MIGRATIONS).await?;

    let (sender, receiver) = mpsc::unbounded_channel();
    let (frontend_sender, frontend_receiver) = mpsc::unbounded_channel();

    let ai_manager = AIManager::new(
        sqlite_pool,
        openai_key,
        openai.openai_model.clone(),
        openai.openai_url.clone(),
        frontend_sender,
    )?;

    let mut twitch_client = WebsocketClient {
        session_id: None,
        token,
        client,
        user_id,
        connect_url: twitch_api::TWITCH_EVENTSUB_WEBSOCKET_URL.clone(),
        reconnect_url: None,
        sender,
    };

    println!(
        "Starting frontend api on http port: {} and ws port: {}, and host name: {}",
        opts.http.port, opts.ws.ws_port, opts.ws.ws_host,
    );

    let host_info = HostInfo {
        websocket_host: opts.ws.ws_host.clone(),
        ws_port: opts.ws.ws_port,
        http_port: opts.http.port,
        http_host: opts.http.host.clone(),
    };

    if test_events.is_some() {
        println!(
            "Local mode: Twitch is emulated inside this process. Send test events from \
             http://localhost:{port}/admin or with:\n  \
             curl -X POST http://localhost:{port}/test-events/channel.follow",
            port = opts.http.port
        );
    }

    let frontend_api =
        FrontendApi::new(host_info, opts.frontend_assets.clone()).with_test_events(test_events);

    tokio::try_join!(
        auth.run(),
        twitch_client.run(),
        ai_manager.run(receiver),
        frontend_api.run(frontend_receiver),
    )?;
    Ok(())
}
