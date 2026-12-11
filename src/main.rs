//! spotcli: Spotify in your terminal.

use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

use spotcli::{config_dir, App, Client, TokenStore};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(
    name = "spotcli",
    version,
    about = "Spotify in your terminal: a keyboard-driven TUI client"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Color theme: auto (ask the terminal for its background), dark, light,
    /// catppuccin, gruvbox, or terminal (inherit the terminal's own colors).
    /// Overrides the theme saved from inside the TUI (Ctrl+T cycles themes).
    #[arg(long, value_name = "NAME")]
    theme: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in through the browser and store credentials.
    Login {
        /// Spotify app client ID (falls back to SPOTIFY_CLIENT_ID or the
        /// stored one). Register an app at the Spotify developer dashboard
        /// with redirect URI http://127.0.0.1:8989/callback
        #[arg(long)]
        client_id: Option<String>,
    },
    /// Forget stored credentials.
    Logout,
    /// Show the signed-in account.
    Me,
    /// Show the current playback state.
    Status,
    /// Play a search query, or resume playback with no argument.
    Play {
        /// What to search for and play; omit to resume.
        query: Option<String>,
    },
    /// Pause playback.
    Pause,
    /// Skip to the next track.
    Next,
    /// Go back to the previous track.
    Prev,
    /// List Spotify Connect devices.
    Devices,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // The work is network I/O and light JSON; two workers keep the UI
    // responsive, and a small blocking pool (DNS lookups, cover decoding)
    // avoids idle threads that each hold allocator and stack memory.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let result = runtime.block_on(dispatch(cli, &runtime));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(cli: Cli, runtime: &tokio::runtime::Runtime) -> Result<()> {
    match cli.command {
        Some(Command::Login { client_id }) => login(client_id).await,
        Some(Command::Logout) => {
            TokenStore::clear(&config_dir()?);
            spotcli::clear_streaming(&config_dir()?);
            println!("Credentials removed.");
            Ok(())
        }
        Some(command) => one_shot(command).await,
        None => run_tui(runtime, cli.theme).await,
    }
}

/// Resolve the palette. An explicit `--theme` wins, then the theme saved in
/// `settings.json`, then `auto`. Unknown names warn and fall back to `auto`.
/// Detection (an OSC 11 query to the terminal) runs only when `auto` is
/// actually chosen.
fn pick_theme(flag: Option<&str>) -> spotcli::Theme {
    let (requested, source) = match flag {
        Some(name) => (Some(name.to_string()), "--theme"),
        None => (
            config_dir()
                .ok()
                .and_then(|dir| spotcli::settings::load(&dir).theme),
            "saved theme",
        ),
    };
    let Some(requested) = requested else {
        return auto_theme();
    };
    let key = requested.trim().to_ascii_lowercase();
    if key == "auto" {
        return auto_theme();
    }
    match spotcli::by_name(&key) {
        Some(theme) => theme,
        None => {
            eprintln!(
                "warning: unknown theme {requested:?} from {source}; valid themes are auto, {}",
                spotcli::NAMES.join(", ")
            );
            auto_theme()
        }
    }
}

/// Ask the terminal for its background color and pick dark or light from
/// its brightness; if the terminal does not answer, use dark.
fn auto_theme() -> spotcli::Theme {
    match spotcli::theme_detect::detect_background() {
        Some(background) => spotcli::Theme::for_background(background),
        None => spotcli::Theme::dark(),
    }
}

async fn login(client_id: Option<String>) -> Result<()> {
    let dir = config_dir()?;
    let client_id = match client_id
        .or_else(|| std::env::var("SPOTIFY_CLIENT_ID").ok())
        .or_else(|| {
            spotcli::TokenStore::read(&dir)
                .ok()
                .flatten()
                .map(|credentials| credentials.client_id)
        }) {
        Some(id) if !id.trim().is_empty() => id.trim().to_string(),
        _ => anyhow::bail!(
            "a Spotify client ID is required.\n\
             1. Create an app at https://developer.spotify.com/dashboard\n\
             2. Add the redirect URI http://127.0.0.1:8989/callback\n\
             3. Run: spotcli login --client-id <your client id>"
        ),
    };
    let http = spotcli::http_client();
    spotcli::login(&http, &client_id, &dir).await?;
    println!(
        "Signed in. Credentials saved to {}",
        dir.join("credentials.json").display()
    );
    // The built-in player streams with its own grant (Spotify's access
    // points only mint streaming sessions from Spotify's own OAuth
    // clients), so set it up in the same pass.
    println!("Enabling local streaming: a second browser consent follows...");
    match spotcli::login_streaming(&dir).await {
        Ok(()) => println!("Local streaming enabled."),
        Err(e) => println!("Local streaming not enabled ({e}); press t in the TUI to try again."),
    }
    Ok(())
}

async fn one_shot(command: Command) -> Result<()> {
    let client = Client::from_dir(&config_dir()?)?;
    match command {
        Command::Me => {
            let me = client.me().await?;
            println!("{} (@{}) — plan: {}", me.display_name, me.id, me.product);
        }
        Command::Status => match client.playback().await? {
            Some(playback) => match playback.track.as_ref() {
                Some(track) => println!(
                    "{}{} — {} [{}] on {}{}",
                    if playback.is_playing { "▶ " } else { "⏸ " },
                    track.name,
                    track.artists,
                    playback.progress_label(),
                    playback.device_name,
                    playback
                        .volume_percent
                        .map(|v| format!(" ({v}%)"))
                        .unwrap_or_default()
                ),
                None => println!("Nothing playing."),
            },
            None => println!("Nothing playing."),
        },
        Command::Play { query } => match query {
            Some(query) => {
                let tracks = client.search_tracks(&query, 1).await?;
                let Some(track) = tracks.first() else {
                    anyhow::bail!("no track matches {query:?}");
                };
                client.play(None, std::slice::from_ref(&track.uri)).await?;
                println!("Playing {} — {}", track.name, track.artists);
            }
            None => client.play(None, &[]).await?,
        },
        Command::Pause => client.pause(None).await?,
        Command::Next => client.next(None).await?,
        Command::Prev => client.previous(None).await?,
        Command::Devices => {
            for device in client.devices().await? {
                println!(
                    "{}{} ({})",
                    if device.is_active { "* " } else { "  " },
                    device.name,
                    device.kind
                );
            }
        }
        _ => unreachable!("login and logout are handled in dispatch"),
    }
    Ok(())
}

async fn run_tui(runtime: &tokio::runtime::Runtime, theme_flag: Option<String>) -> Result<()> {
    let client = Client::from_dir(&config_dir()?)?;
    // Resolved before ratatui takes over, since auto-detection queries the terminal.
    let theme = pick_theme(theme_flag.as_deref());
    // Terminal image-protocol probe asks over stdio and must happen before
    // ratatui takes over; every terminal answers something, and the
    // halfblocks fallback keeps the panel working everywhere.
    let picker = ratatui_image::picker::Picker::from_query_stdio()
        .unwrap_or_else(|_| ratatui_image::picker::Picker::halfblocks());
    let mut terminal = ratatui::init();
    // Mouse clicks and the wheel drive the lists; release capture on every
    // exit path, panics included, so the shell gets its mouse back.
    use ratatui::crossterm::{event::DisableMouseCapture, event::EnableMouseCapture, execute};
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        previous_hook(info);
    }));
    let result = App::with_theme(theme, picker).run(&mut terminal, client, runtime.handle().clone());
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}
