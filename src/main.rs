// The release build has no console window when started at logon.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{net::SocketAddr, path::PathBuf, process::ExitCode, sync::Arc};

use tokio::{net::TcpListener, sync::Notify};
use tracing::{error, info, warn};
use windows_link::{
    audio::{Audio, UnavailableAudio, windows::WindowsAudio},
    config::{self, ButtonSpec},
    cors, cursor,
    desktops::{
        VirtualDesktops,
        api::{self as desktop_api, DesktopState},
        winvd::{WinvdDesktops, watch as desktop_watch},
    },
    discord::{
        Discord, NoDiscord,
        client::{Client, ConnectError, sign_in},
        server_listing,
        service::DiscordIcons,
        token,
    },
    dlsite::{self, Dlsite, DlsiteLibrary, DlsiteShop, session::DlsiteSession, shelf::Shelf},
    fanza::{self, FanzaLibrary, FanzaShop},
    hold::{Colors, HIGHLIGHTS, HOLDS, Holds},
    home_link,
    launch::{watch::WindowsWatch, windows::WindowsLauncher},
    library::{GameLibrary, Pins},
    logging,
    mouse::windows::WindowsPointer,
    port,
    rest::{Rest, api as rest_api, store::RestStore, windows::WindowsScreens},
    secrets,
    server::{self, AppState},
    shop::ShopStore,
    steam::{self, SteamLibrary},
    touch::{
        KeepCursor,
        api::{self as touch_api, TouchState},
        store::Store,
        windows::{WindowsDisplays, start_hook},
    },
    update::{self, Updater, api as update_api, swap},
    window::windows::WindowsInspector,
};

const USAGE: &str = "usage: windows-link [devices | discord-servers | --version]

  (no argument)    run the server (PORT, LOG_LEVEL, WINDOWS_LINK_CONFIG, WINDOWS_LINK_UPDATE_URL)
  devices          list audio output endpoints and their IDs for config.yaml
  discord-servers  list your Discord servers with their IDs
  --version        print the version";

fn main() -> ExitCode {
    // Hook, cursor and monitor coordinates must all be physical pixels.
    // SAFETY: SetProcessDpiAwarenessContext takes a predefined context constant and no pointers.
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let console = attach_console();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => run_server(console),
        [command] if command == "devices" => list_devices(),
        [command] if command == "discord-servers" => list_discord_servers(),
        [command] if command == "--version" => {
            println!("windows-link {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// Reattach to the launching terminal so CLI output is visible in the
/// windows-subsystem release build. Returns whether a console is available.
fn attach_console() -> bool {
    if cfg!(debug_assertions) {
        return true;
    }
    // SAFETY: AttachConsole only takes the predefined parent-process id.
    unsafe {
        windows::Win32::System::Console::AttachConsole(
            windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
        )
        .is_ok()
    }
}

fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from);
    base.join("windows-link")
}

fn log_file() -> PathBuf {
    data_dir().join("windows-link.log")
}

fn run_server(console: bool) -> ExitCode {
    let file = (!console).then(log_file);
    logging::init(file.as_deref());
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            error!(%err, "cannot start runtime");
            return ExitCode::FAILURE;
        }
    };
    let served = runtime.block_on(serve());
    // Blocking work still running (refreshes, update checks) must not keep the process alive.
    runtime.shutdown_background();
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(%err, "server stopped with an error");
            ExitCode::FAILURE
        }
    }
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let config_path = config::default_path();
    let mut config = config::load(&config_path)?;
    info!(path = %config_path.display(), buttons = config.buttons.len(), "config loaded");
    let home_link = config.home_link.take();

    // Bind first: an instance that cannot get the port exits before starting anything.
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], port::from_env()?));
    let listener = bind_with_retry(bind_addr).await?;
    info!(%bind_addr, version = env!("CARGO_PKG_VERSION"), "server listening");

    let changes = Arc::new(Notify::new());
    let audio: Arc<dyn Audio> = match WindowsAudio::start(Some(changes.clone())) {
        Ok(audio) => Arc::new(audio),
        Err(err) => {
            error!(%err, "Windows audio is unavailable; audio buttons will report it");
            Arc::new(UnavailableAudio(err.to_string()))
        }
    };
    let desktops: Arc<dyn VirtualDesktops> = Arc::new(WinvdDesktops);
    let defined = Arc::new(config.desktops.clone());
    let discord = discord(&config, changes.clone());
    let database = data_dir().join("windows-link.db");
    let libraries = libraries(&config, &database)?;
    let pins = Arc::new(Pins::open(&database)?);
    let highlights = Arc::new(Holds::open(&database, HIGHLIGHTS)?);
    let colors = Arc::new(Colors::open(&database)?);
    let highlighting = !cursor::windows::buttons(&config).is_empty();
    let mut state = AppState::new(config, audio.clone())
        .with_desktops(desktops.clone())
        .with_discord(discord)
        .with_pins(pins)
        .with_holds(Arc::new(Holds::open(&database, HOLDS)?))
        .with_highlights(highlights)
        .with_highlight_colors(colors)
        .with_pointer(Arc::new(WindowsPointer::new(Arc::new(WindowsLauncher))))
        .with_window_inspector(Arc::new(WindowsInspector))
        .with_process_watch(Arc::new(WindowsWatch::start(changes.clone())));
    if highlighting {
        state = state.with_arrow(Arc::new(cursor::windows::WindowsArrow::new(data_dir())));
    }
    let state = serve_libraries(state, libraries);
    tokio::spawn(state.clone().run_refresher(changes.clone()));
    // Read once at start: the cursor is put as the buttons say, and the programs running
    // are watched for their exit, before any panel connects.
    changes.notify_one();
    let runtime = tokio::runtime::Handle::current();
    let publisher = state.clone();
    desktop_watch(move |reason| {
        let publisher = publisher.clone();
        runtime.spawn(async move { publisher.publish_desktops(reason).await });
    });

    let store = Arc::new(Store::open(&data_dir().join("windows-link.db"))?);
    let keep = KeepCursor::new(store.keep_cursor_overrides()?);
    // Windows puts its own cursors back when the mouse cursor returns after a touch: the
    // highlight is put in again then, off the hook's thread.
    let again = (state.clone(), tokio::runtime::Handle::current());
    let returned = move || {
        let state = again.0.clone();
        again.1.spawn(async move { state.show_arrow_again().await });
    };
    if let Err(err) = start_hook(keep.clone(), returned) {
        error!(%err, "touch cursor keeper is unavailable");
    }
    let touch = TouchState::new(Arc::new(WindowsDisplays), store, keep);
    let rest = rest(&database, audio, home_link)?;
    tokio::spawn(state.clone().run_resting(rest.subscribe()));

    let updater = Arc::new(Updater::from_env());
    if let Some(exe) = updater.installed_exe() {
        swap::remove_old_later(exe);
    }
    tokio::spawn(update::run_periodically(updater.clone()));
    let app = server::app(state)
        .merge(touch_api::router(touch))
        .merge(rest_api::router(rest))
        .merge(desktop_api::router(DesktopState::new(desktops, defined)))
        .merge(update_api::router(updater))
        .layer(cors::layer());
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            info!("shutdown signal received");
        })
        .await?;
    if highlighting {
        cursor::windows::restore();
    }
    info!("server stopped");
    Ok(())
}

/// Resting, picked up again when the server restarts while resting (an update), and
/// home-link's line to it when configured.
fn rest(
    database: &std::path::Path,
    audio: Arc<dyn Audio>,
    home_link: Option<config::HomeLink>,
) -> rusqlite::Result<Arc<Rest>> {
    let rest = Arc::new(Rest::new(
        Arc::new(WindowsDisplays),
        Arc::new(WindowsScreens::start()),
        audio,
        RestStore::open(database)?,
    ));
    if let Err(err) = rest.resume() {
        error!(?err, "cannot resume resting");
    }
    if let Some(link) = home_link {
        tokio::spawn(home_link::run(link, rest.clone()));
    }
    Ok(rest)
}

/// A previous instance (restarted by Task Scheduler or an update) may still hold the
/// port for a moment, so retry for up to ten seconds before giving up.
async fn bind_with_retry(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let mut attempts = 0;
    loop {
        match TcpListener::bind(addr).await {
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse && attempts < 40 => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            result => return result,
        }
    }
}

/// Connect to Discord only when a button needs it. Without the Discord app in
/// `secrets.yaml` the buttons still work, without their servers' icons.
fn discord(config: &config::Config, changes: Arc<Notify>) -> Arc<dyn Discord> {
    let needed = config
        .buttons
        .iter()
        .any(|b| matches!(b.spec, ButtonSpec::DiscordServer { .. }));
    if !needed {
        return Arc::new(NoDiscord);
    }
    let path = secrets::default_path();
    match secrets::load(&path) {
        Ok(secrets::Secrets {
            discord: Some(app), ..
        }) => DiscordIcons::start(app, token::default_path(), changes),
        Ok(_) => {
            warn!(path = %path.display(), "no discord section: the server icons cannot be read");
            Arc::new(NoDiscord)
        }
        Err(reason) => {
            error!(%reason, "the Discord server icons cannot be read");
            Arc::new(NoDiscord)
        }
    }
}

/// Library buttons by ID with their libraries, the shops' libraries among them, and
/// the shops' sign-ins when a button needs them.
struct Libraries {
    buttons: Vec<(String, Arc<dyn GameLibrary>)>,
    /// DLsite's libraries, the games' and the shelves', when a button needs one.
    dlsite: Option<Arc<Dlsite>>,
    fanza: Vec<Arc<FanzaLibrary>>,
    dlsite_session: Option<Arc<DlsiteSession>>,
    fanza_client: Option<Arc<fanza::Client>>,
    /// Start each shop's round of downloads (a library update, a sign-in).
    dlsite_wake: Arc<Notify>,
    fanza_wake: Arc<Notify>,
}

/// Give `state` the library buttons and the shops' sign-ins, and start the shops' rounds.
fn serve_libraries(mut state: AppState, libraries: Libraries) -> AppState {
    for (button, library) in libraries.buttons {
        state = state.with_library(&button, library);
    }
    if let Some(client) = libraries.fanza_client {
        state = state.with_fanza(client, libraries.fanza_wake.clone());
    }
    if let Some(session) = libraries.dlsite_session {
        state = state.with_dlsite(session, libraries.dlsite_wake.clone());
    }
    if let Some(dlsite) = libraries.dlsite {
        tokio::spawn(shop_rounds(
            vec![dlsite],
            state.clone(),
            libraries.dlsite_wake,
            (Dlsite::refresh, Dlsite::download, Dlsite::end_round),
        ));
    }
    if !libraries.fanza.is_empty() {
        tokio::spawn(shop_rounds(
            libraries.fanza,
            state.clone(),
            libraries.fanza_wake,
            (
                FanzaLibrary::refresh,
                FanzaLibrary::download,
                FanzaLibrary::end_round,
            ),
        ));
    }
    state
}

/// What a shop's rounds do with a library: read its purchases and work out its games,
/// download and update them, and end a round that only read.
type Round<L> = (fn(&L), fn(&L), fn(&L));

/// A shop's rounds. At start the purchases are read and the games worked out, so the
/// list is right, and nothing is downloaded. Each time `wake` is notified (the user
/// asked for a library update or signed in through the panel) they are read again, the
/// pictures are let be read again, and the games bought but not there yet and the
/// updates are downloaded (the next round waits for them). Nothing runs on a timer: the
/// user chose to update by hand (2026-11-10).
async fn shop_rounds<L: Send + Sync + 'static>(
    libraries: Vec<Arc<L>>,
    state: AppState,
    wake: Arc<Notify>,
    (refresh, download, end): Round<L>,
) {
    let mut asked = false;
    loop {
        for library in &libraries {
            let library = Arc::clone(library);
            let _ = tokio::task::spawn_blocking(move || refresh(&library)).await;
        }
        state.forget_pictures();
        // A sign-in that ended shows on the button now.
        state.refresh().await;
        let finish = if asked { download } else { end };
        for library in &libraries {
            let library = Arc::clone(library);
            let _ = tokio::task::spawn_blocking(move || finish(&library)).await;
        }
        wake.notified().await;
        asked = true;
    }
}

/// The library of the videos in each folder the DLsite shelf buttons name
/// (`DEFAULT_VIDEO_ROOT` unless a shelf's button names another), with the shelves whose
/// videos it keeps.
type ShelfVideos = Vec<(Vec<dlsite::works::Works>, Arc<DlsiteLibrary>)>;

fn dlsite_videos(
    config: &config::Config,
    database: &std::path::Path,
    session: &Arc<DlsiteSession>,
    wake: &Arc<Notify>,
) -> Result<ShelfVideos, Box<dyn std::error::Error>> {
    let named: Vec<(dlsite::works::Works, std::path::PathBuf)> = config
        .buttons
        .iter()
        .filter_map(|button| match &button.spec {
            ButtonSpec::DlsiteLibrary { works, root, .. } if works.shelf().is_some() => {
                let root = root
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from(dlsite::DEFAULT_VIDEO_ROOT));
                Some((*works, root))
            }
            _ => None,
        })
        .collect();
    let store = Arc::new(ShopStore::open(database, dlsite::VIDEO_TABLES)?);
    Ok(dlsite::video_roots(&named)
        .into_iter()
        .map(|(root, shelves)| {
            let shop = DlsiteShop::videos(Arc::clone(session), shelves.clone());
            let library =
                DlsiteLibrary::new(root, Arc::clone(&store), shop).with_wake(Arc::clone(wake));
            (shelves, Arc::new(library))
        })
        .collect())
}

/// The DLsite shelves made so far (one for the buttons that hold the same works), and
/// the libraries of their videos, made with the first shelf.
#[derive(Default)]
struct Shelves {
    made: Vec<(dlsite::works::Works, Arc<Shelf>)>,
    videos: Option<ShelfVideos>,
}

impl Shelves {
    /// The shelf of `works`, whose tables go by `prefix`.
    fn of(
        &mut self,
        (works, prefix): (dlsite::works::Works, &'static str),
        config: &config::Config,
        database: &std::path::Path,
        session: &Arc<DlsiteSession>,
        wake: &Arc<Notify>,
    ) -> Result<Arc<Shelf>, Box<dyn std::error::Error>> {
        if let Some((_, shelf)) = self.made.iter().find(|(held, _)| *held == works) {
            return Ok(Arc::clone(shelf));
        }
        if self.videos.is_none() {
            self.videos = Some(dlsite_videos(config, database, session, wake)?);
        }
        let videos = self
            .videos
            .iter()
            .flatten()
            .find(|(shelves, _)| shelves.contains(&works))
            .map(|(_, library)| Arc::clone(library))
            .ok_or("a DLsite shelf has no folder for its videos")?;
        let store = Arc::new(ShopStore::open(database, prefix)?);
        let (session, wake) = (Arc::clone(session), Arc::clone(wake));
        let new = Arc::new(Shelf::new(works, store, session, wake, videos)?);
        self.made.push((works, Arc::clone(&new)));
        Ok(new)
    }
}

/// The library behind each library button. The Steam library is read only when a
/// button needs it, and shared by all such buttons.
fn libraries(
    config: &config::Config,
    database: &std::path::Path,
) -> Result<Libraries, Box<dyn std::error::Error>> {
    let mut steam: Option<Arc<dyn GameLibrary>> = None;
    let mut dlsite_store = None;
    let mut dlsite_session: Option<Arc<DlsiteSession>> = None;
    let mut dlsite = Vec::new();
    let mut dlsite_shelves = Shelves::default();
    let mut fanza_store = None;
    let mut fanza_client: Option<Arc<fanza::Client>> = None;
    let mut fanza = Vec::new();
    let dlsite_wake = Arc::new(Notify::new());
    let fanza_wake = Arc::new(Notify::new());
    let mut out = Vec::new();
    for button in &config.buttons {
        let library: Arc<dyn GameLibrary> = match &button.spec {
            ButtonSpec::SteamLibrary { .. } => steam.get_or_insert_with(steam_library).clone(),
            ButtonSpec::DlsiteLibrary { works, root, .. } => {
                let session = Arc::clone(dlsite_session.get_or_insert_with(|| {
                    Arc::new(DlsiteSession::open(dlsite::session::default_path()))
                }));
                if let Some(prefix) = works.shelf() {
                    let held = (*works, prefix);
                    let shelf: Arc<dyn GameLibrary> =
                        dlsite_shelves.of(held, config, database, &session, &dlsite_wake)?;
                    out.push((button.id.clone(), shelf));
                    continue;
                }
                let store = if let Some(store) = &dlsite_store {
                    Arc::clone(store)
                } else {
                    let store = Arc::new(ShopStore::open(database, "dlsite")?);
                    dlsite_store = Some(Arc::clone(&store));
                    store
                };
                let root = root
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from(dlsite::DEFAULT_ROOT));
                let library = Arc::new(
                    DlsiteLibrary::new(root, store, DlsiteShop::new(session))
                        .with_wake(Arc::clone(&dlsite_wake)),
                );
                dlsite.push(Arc::clone(&library));
                library
            }
            ButtonSpec::FanzaLibrary { root, .. } => {
                let store = if let Some(store) = &fanza_store {
                    Arc::clone(store)
                } else {
                    let store = Arc::new(ShopStore::open(database, "fanza")?);
                    fanza_store = Some(Arc::clone(&store));
                    store
                };
                let client = Arc::clone(fanza_client.get_or_insert_with(|| {
                    Arc::new(fanza::Client::open(fanza::session::default_path()))
                }));
                let root = root
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from(fanza::DEFAULT_ROOT));
                let library = Arc::new(
                    FanzaLibrary::new(root, store, FanzaShop::new(client))
                        .with_wake(Arc::clone(&fanza_wake)),
                );
                fanza.push(Arc::clone(&library));
                library
            }
            _ => continue,
        };
        out.push((button.id.clone(), library));
    }
    // The games are downloaded before the shelves' videos.
    let Shelves { made, videos } = dlsite_shelves;
    dlsite.extend(videos.into_iter().flatten().map(|(_, videos)| videos));
    let dlsite = dlsite_session.clone().map(|session| {
        let shelves = made.into_iter().map(|(_, shelf)| shelf).collect();
        Arc::new(Dlsite::new(session, dlsite, shelves))
    });
    Ok(Libraries {
        buttons: out,
        dlsite,
        fanza,
        dlsite_session,
        fanza_client,
        dlsite_wake,
        fanza_wake,
    })
}

fn steam_library() -> Arc<dyn GameLibrary> {
    let key = match secrets::load(&secrets::default_path()) {
        Ok(secrets) => secrets.steam,
        Err(reason) => {
            error!(%reason, "the Steam library lists installed games only");
            None
        }
    };
    let library = Arc::new(SteamLibrary::new(steam::steam_dir(), key));
    tokio::spawn(steam::run_refresher(library.clone()));
    library
}

fn list_discord_servers() -> ExitCode {
    let path = secrets::default_path();
    let app = match secrets::load(&path) {
        Ok(secrets::Secrets {
            discord: Some(app), ..
        }) => app,
        Ok(_) => {
            eprintln!(
                "{} needs a discord section with client_id and client_secret",
                path.display()
            );
            return ExitCode::FAILURE;
        }
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("cannot start: {err}");
            return ExitCode::FAILURE;
        }
    };
    let listed = runtime.block_on(async {
        let client = Client::connect(&app.client_id)
            .await
            .map_err(|err| match err {
                ConnectError::NotRunning => "Discord is not running; start it first".to_owned(),
                other @ ConnectError::Failed(_) => other.to_string(),
            })?;
        let token_path = token::default_path();
        if token::load(&token_path).is_none() {
            eprintln!("Approve windows-link in the dialog Discord shows...");
        }
        sign_in(&client, &app, &token_path, true)
            .await
            .map_err(|err| err.to_string())?;
        let guilds = client
            .command("GET_GUILDS", serde_json::json!({}))
            .await
            .map_err(|err| err.to_string())?;
        Ok::<_, String>(server_listing(&guilds))
    });
    match listed {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn list_devices() -> ExitCode {
    let audio = match WindowsAudio::start(None) {
        Ok(audio) => audio,
        Err(err) => {
            eprintln!("cannot open Windows audio: {err}");
            return ExitCode::FAILURE;
        }
    };
    let (devices, default) = match (audio.devices(), audio.default_output()) {
        (Ok(devices), Ok(default)) => (devices, default),
        (Err(err), _) | (_, Err(err)) => {
            eprintln!("cannot list devices: {err}");
            return ExitCode::FAILURE;
        }
    };
    for device in devices {
        let mark = if default.as_deref() == Some(device.id.as_str()) {
            '*'
        } else {
            ' '
        };
        let state = if device.connected {
            "connected"
        } else {
            "disconnected"
        };
        println!("{mark} {state:<12} {}\n    {}", device.name, device.id);
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use tokio::sync::Notify;
    use windows_link::{audio::UnavailableAudio, config, server::AppState};

    #[derive(Default)]
    struct Shop {
        read: AtomicUsize,
        downloaded: AtomicUsize,
        ended: AtomicUsize,
    }

    fn count(counter: &AtomicUsize) {
        counter.fetch_add(1, Ordering::SeqCst);
    }

    /// Wait until `count` reaches `wanted`, as the rounds run on their own task.
    async fn reaches(count: &AtomicUsize, wanted: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while count.load(Ordering::SeqCst) < wanted {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the round got there");
    }

    #[tokio::test]
    async fn a_shop_downloads_only_when_asked() {
        let shop = Arc::new(Shop::default());
        let wake = Arc::new(Notify::new());
        let state = AppState::new(
            config::parse("buttons: []\n").unwrap(),
            Arc::new(UnavailableAudio("no audio".into())),
        );
        tokio::spawn(super::shop_rounds(
            vec![shop.clone()],
            state,
            wake.clone(),
            (
                |shop: &Shop| count(&shop.read),
                |shop: &Shop| count(&shop.downloaded),
                |shop: &Shop| count(&shop.ended),
            ),
        ));
        // At start the purchases are read and the round ends: nothing is downloaded.
        reaches(&shop.ended, 1).await;
        assert_eq!(shop.read.load(Ordering::SeqCst), 1, "read at start");
        assert_eq!(
            shop.downloaded.load(Ordering::SeqCst),
            0,
            "downloaded unasked"
        );
        // A library update or a sign-in: read again, then downloaded.
        wake.notify_one();
        reaches(&shop.downloaded, 1).await;
        assert_eq!(shop.read.load(Ordering::SeqCst), 2, "read again");
        assert_eq!(
            shop.ended.load(Ordering::SeqCst),
            1,
            "ended by the download"
        );
    }
}
