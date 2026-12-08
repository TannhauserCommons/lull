//! The commands the pages call (DESKTOP.md 4). Arguments are checked here, at the boundary; anything
//! unknown is refused with a message the caller logs.

use crate::desktop::classic::{self, Handoff};
use crate::desktop::discord::{Presence, StatusLine, WhenPaused};
use crate::desktop::glass::{self, Grant, Request};
use crate::desktop::graphics::{self, Drawn, Mode};
use crate::desktop::local_hub::{self, PORT};
use crate::desktop::main_window;
use crate::desktop::mini;
use crate::desktop::platform;
use crate::desktop::player;
use crate::desktop::recovery::{self, Resume};
use crate::desktop::settings::{HubChoice, MiniStyle};
use crate::desktop::sounds;
use crate::desktop::state::{Desktop, NowPlaying};
use crate::desktop::theme;
use crate::desktop::updater;
use crate::hub;
use crate::pages::{self, Return};
use crate::reconnect;
use crate::updates::Report;
use lull_server::managed::tailscale::{self, Status};
use serde::{Deserialize, Serialize};
use tauri::async_runtime::spawn_blocking;
use tauri::{AppHandle, Manager, WebviewWindow};
use tauri_plugin_autostart::ManagerExt;

#[derive(Debug, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WindowAction {
    /// Mini player: open the full window.
    Full,
    /// Mini player: close it (the full window comes back).
    MiniClose,
    /// Web UI: Ctrl+Shift+M or the player bar's Device view button.
    Mini,
    /// Welcome page: this computer is the hub.
    ThisComputer,
    /// Connect page: pair with the hub at `url` using a pair code from one of its devices.
    Pair { url: String, code: String },
    /// Welcome page: pair with a hub elsewhere.
    Connect,
    /// Settings > App, the unreachable or hub-error page, or Back on the connect page: the welcome page, to
    /// pick a hub.
    ChangeServer,
    /// Cancel on the welcome or connect page: the hub chosen before, as it was.
    Cancel,
    /// Unreachable or hub-error page: open the chosen hub again.
    Retry,
    /// The "keep playing in the tray?" dialog.
    CloseChoice { keep: bool, remember: bool },
    /// Settings › App, with lull kept running and no tray to quit from.
    Quit,
    /// Web UI without Media Session (some WebKitGTK builds): grab the media keys instead.
    MediaKeys,
    /// The Classic window's page handed the queue back to `main`: close it, wake `main`.
    ClassicDone,
    /// Settings > App, after a change that takes effect at the next start (Graphics): start again.
    Restart,
}

#[tauri::command]
pub async fn window_action(app: AppHandle, request: WindowAction) -> Result<(), String> {
    let appearance = app.state::<Desktop>().settings().appearance;
    let done = match request {
        WindowAction::Full | WindowAction::MiniClose => mini::close(&app),
        WindowAction::Mini => mini::open(&app),
        WindowAction::ThisComputer => {
            choose(&app, HubChoice::Local, None);
            main_window::open_chosen(&app)
        }
        WindowAction::Pair { url, code } => return pair(&app, &url, code).await,
        WindowAction::Connect => main_window::open_page(&app, pages::connect(None, false, back(&app), &appearance)),
        WindowAction::ChangeServer => main_window::open_page(&app, pages::welcome(back(&app), &appearance)),
        WindowAction::Cancel => match back(&app) {
            Return::ChosenHub => main_window::open_chosen(&app),
            Return::Nowhere => return Err("No hub chosen yet to go back to".into()),
        },
        WindowAction::Retry => {
            recovery::forget(&app, main_window::LABEL);
            // the unreachable page: the reconnect running tries at once, and says how it went
            if reconnect::wake(&app, reconnect::Wake::Now) {
                return Ok(());
            }
            main_window::open_chosen(&app)
        }
        WindowAction::CloseChoice { keep, remember } => main_window::close_choice(&app, keep, remember),
        WindowAction::Quit => {
            app.exit(0);
            Ok(())
        }
        WindowAction::MediaKeys => return platform::media_keys(&app),
        WindowAction::ClassicDone => classic::done(&app),
        WindowAction::Restart => app.restart(),
    };
    done.map_err(|e| e.to_string())
}

async fn pair(app: &AppHandle, url: &str, code: String) -> Result<(), String> {
    let origin = hub::origin(url)?;
    let o = origin.clone();
    let token = spawn_blocking(move || hub::pair(&o, &code, &hub::device_name()))
        .await
        .map_err(|e| e.to_string())??;
    let was_hub = app.state::<Desktop>().local_hub().is_some();
    choose(
        app,
        HubChoice::Remote {
            origin: origin.to_string(),
        },
        Some(token.clone()),
    );
    if was_hub {
        // The hub on this computer can't be stopped under its open connections: start afresh.
        app.restart();
    }
    main_window::open_hub(app, &origin, &token).map_err(|e| e.to_string())
}

/// Where the pages choosing a hub go back to: the hub chosen before, until one is picked.
fn back(app: &AppHandle) -> Return {
    if app.state::<Desktop>().settings().hub.is_some() {
        Return::ChosenHub
    } else {
        Return::Nowhere
    }
}

/// Stores the hub choice. A different hub means a different device: its token goes with it.
fn choose(app: &AppHandle, choice: HubChoice, token: Option<String>) {
    let desktop = app.state::<Desktop>();
    if desktop.settings().hub.as_ref() != Some(&choice) || token.is_some() {
        desktop.set_token(token);
    }
    desktop.update(|s| s.hub = Some(choice));
}

/// The web UI opens Classic mode: Webamp in its own window takes over the queue (classic.rs).
/// Async: a window built from a sync command, which runs on the UI thread, deadlocks on Windows.
#[tauri::command]
pub async fn classic_open(app: AppHandle, handoff: Handoff) -> Result<(), String> {
    classic::open(&app, handoff)
}

/// The Classic window's page, once it runs: the queue to play. Null if it was taken already.
#[tauri::command]
pub fn classic_handoff(app: AppHandle) -> Option<Handoff> {
    classic::take_handoff(&app)
}

/// The Classic window's page: Webamp's size at 1x and the sizes it may take, the listener's first.
/// The window zooms, fits and stays on screen (classic::fit); the answer is the size it took.
#[tauri::command]
pub fn classic_fit(window: WebviewWindow, width: f64, height: f64, zooms: Vec<f64>) -> Result<f64, String> {
    classic::fit(&window, width, height, &zooms)
}

/// `main`'s page, once it runs: the queue Classic's native window handed back when it closed this
/// page's predecessor (classic_native). Null if none, once taken, and where Classic has no native
/// window.
#[tauri::command]
pub fn classic_back() -> Option<serde_json::Value> {
    #[cfg(any(windows, target_os = "linux"))]
    return crate::desktop::classic_native::take_back();
    #[cfg(not(any(windows, target_os = "linux")))]
    None
}

#[tauri::command]
pub fn set_now_playing(app: AppHandle, now: NowPlaying) {
    app.state::<Desktop>().set_now_playing(now);
    player::refresh(&app);
}

/// Settings > App inside the app (DESKTOP.md 7).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopSettings {
    /// The hub's address: `http://127.0.0.1:8484` when this computer is the hub.
    server: Option<String>,
    /// `local` (this computer is the hub) or `remote`; null before first run is answered.
    hub: Option<&'static str>,
    /// Without a tray, Close always quits and "Close to tray" / "Start in the tray" don't apply.
    tray: bool,
    close_to_tray: bool,
    launch_at_login: bool,
    start_in_tray: bool,
    /// "Keep lull running when closed"; None unless this computer is the hub.
    keep_running: Option<bool>,
    mini_style: MiniStyle,
    mini_on_top: bool,
    /// None where the setting doesn't exist (only Linux has it).
    own_titlebar: Option<bool>,
    /// "See-through window" (Settings › Appearance), and what `main` shows now.
    glass: bool,
    window: Grant,
    /// None while this build has no Discord application (discord.rs), and so is its look:
    /// the member list's words, the album cover, the buttons, and what a pause does.
    discord_presence: Option<bool>,
    discord_status: Option<StatusLine>,
    discord_cover: Option<bool>,
    discord_buttons: Option<bool>,
    discord_paused: Option<WhenPaused>,
    /// Settings > App > Graphics: the choice, from the next start (graphics.rs). What this run found
    /// drawing the page is `graphics_state`.
    graphics: Mode,
    /// When this computer is the hub: which copy of each helper it runs, whether lull has copies of
    /// its own here, and the listener's choice of them (ADR-0064). None otherwise.
    helpers: Option<Helpers>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Helpers {
    chosen: Vec<lull_core::helpers::Choice>,
    own: bool,
    prefer_own: bool,
}

#[tauri::command]
pub fn desktop_settings(app: AppHandle) -> Result<DesktopSettings, String> {
    let desktop = app.state::<Desktop>();
    let s = desktop.settings();
    let (server, hub) = match &s.hub {
        Some(HubChoice::Local) => (Some(format!("http://127.0.0.1:{PORT}/")), Some("local")),
        Some(HubChoice::Remote { origin }) => (Some(origin.clone()), Some("remote")),
        None => (None, None),
    };
    Ok(DesktopSettings {
        server,
        hub,
        tray: desktop.has_tray(),
        close_to_tray: s.close_to_tray,
        launch_at_login: app.autolaunch().is_enabled().map_err(|e| e.to_string())?,
        start_in_tray: s.start_in_tray,
        keep_running: (s.hub == Some(HubChoice::Local)).then_some(s.keep_running),
        mini_style: s.mini_style,
        mini_on_top: s.mini_on_top,
        own_titlebar: cfg!(target_os = "linux").then_some(s.own_titlebar),
        glass: s.glass,
        window: desktop.glass(),
        discord_presence: Presence::available().then_some(s.discord_presence),
        discord_status: Presence::available().then_some(s.discord.status),
        discord_cover: Presence::available().then_some(s.discord.cover),
        discord_buttons: Presence::available().then_some(s.discord.buttons),
        discord_paused: Presence::available().then_some(s.discord.paused),
        graphics: s.graphics,
        helpers: desktop.local_hub().map(|hub| Helpers {
            chosen: hub.helpers.clone(),
            own: hub.own_helpers,
            prefer_own: s.own_helpers,
        }),
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsPatch {
    close_to_tray: Option<bool>,
    launch_at_login: Option<bool>,
    start_in_tray: Option<bool>,
    keep_running: Option<bool>,
    mini_style: Option<MiniStyle>,
    mini_on_top: Option<bool>,
    own_titlebar: Option<bool>,
    glass: Option<bool>,
    discord_presence: Option<bool>,
    discord_status: Option<StatusLine>,
    discord_cover: Option<bool>,
    discord_buttons: Option<bool>,
    discord_paused: Option<WhenPaused>,
    graphics: Option<Mode>,
    full_look: Option<bool>,
    own_helpers: Option<bool>,
}

impl SettingsPatch {
    fn touches_discord(&self) -> bool {
        self.discord_presence.is_some()
            || self.discord_status.is_some()
            || self.discord_cover.is_some()
            || self.discord_buttons.is_some()
            || self.discord_paused.is_some()
    }
}

#[tauri::command]
pub fn set_desktop_settings(app: AppHandle, patch: SettingsPatch) -> Result<(), String> {
    // Keeping lull running starts it at login too; turning it off stops that.
    if let Some(on) = patch.launch_at_login.or(patch.keep_running) {
        let autolaunch = app.autolaunch();
        if on { autolaunch.enable() } else { autolaunch.disable() }.map_err(|e| e.to_string())?;
    }
    if let Some(on) = patch.mini_on_top {
        mini::set_on_top(&app, on).map_err(|e| e.to_string())?;
    }
    if patch.touches_discord() && !Presence::available() {
        return Err("This build of lull has no Discord application".into());
    }
    app.state::<Desktop>().update(|s| {
        if let Some(on) = patch.close_to_tray {
            s.close_to_tray = on;
            s.close_asked = true; // chosen in Settings: the first close doesn't ask any more
        }
        if let Some(on) = patch.start_in_tray {
            s.start_in_tray = on;
        }
        if let Some(on) = patch.keep_running {
            s.keep_running = on;
        }
        if let Some(style) = patch.mini_style {
            s.mini_style = style;
        }
        if let Some(on) = patch.mini_on_top {
            s.mini_on_top = on;
        }
        if let Some(on) = patch.own_titlebar {
            s.own_titlebar = on;
        }
        if let Some(on) = patch.glass {
            s.glass = on;
        }
        if let Some(on) = patch.discord_presence {
            s.discord_presence = on;
        }
        if let Some(status) = patch.discord_status {
            s.discord.status = status;
        }
        if let Some(on) = patch.discord_cover {
            s.discord.cover = on;
        }
        if let Some(on) = patch.discord_buttons {
            s.discord.buttons = on;
        }
        if let Some(paused) = patch.discord_paused {
            s.discord.paused = paused;
        }
        if let Some(own) = patch.own_helpers {
            s.own_helpers = own;
        }
    });
    if patch.touches_discord() {
        player::refresh(&app);
    }
    if patch.glass.is_some() {
        glass::refresh(&app);
    }
    if patch.graphics.is_some() || patch.full_look.is_some() {
        graphics::choose(&app, patch.graphics, patch.full_look);
    }
    Ok(())
}

/// Settings > App, when this computer is the hub: can Tailscale give it an https address.
#[tauri::command]
pub async fn tailscale_status(app: AppHandle) -> Result<Status, String> {
    local_only(&app)?;
    spawn_blocking(|| tailscale::status(PORT))
        .await
        .map_err(|e| e.to_string())
}

/// The listener pressed "Use Tailscale": serve the hub on the tailnet, and make that address the
/// one the hub puts in pair codes.
#[tauri::command]
pub async fn tailscale_serve(app: AppHandle) -> Result<Status, String> {
    let local = local_only(&app)?;
    let status = spawn_blocking(|| tailscale::serve(PORT))
        .await
        .map_err(|e| e.to_string())??;
    if let Some(url) = &status.url {
        let url = url.clone();
        spawn_blocking(move || local_hub::set_public_url(&local, &url))
            .await
            .map_err(|e| e.to_string())??;
    }
    Ok(status)
}

/// The hub on this computer, as (origin, token); Tailscale serve is only for it.
fn local_only(app: &AppHandle) -> Result<(tauri::Url, String), String> {
    app.state::<Desktop>()
        .local_hub()
        .map(|h| (h.origin.clone(), h.token.clone()))
        .ok_or_else(|| "This computer isn't your hub".to_owned())
}

/// Settings > App: this build's version and where the update check stands (updater.rs). Changes
/// arrive as `app-update` events.
#[tauri::command]
pub fn app_update(app: AppHandle) -> Report {
    updater::report(&app)
}

/// Settings > App's "Check for updates": answers once GitHub has; a download goes on meanwhile.
#[tauri::command]
pub async fn app_update_check(app: AppHandle) -> Report {
    updater::check(&app).await
}

/// Settings > App's "Restart to update". Returns only when the install failed.
#[tauri::command]
pub async fn app_update_install(app: AppHandle) -> Result<(), String> {
    spawn_blocking(move || updater::install(&app))
        .await
        .map_err(|e| e.to_string())?
}

/// `main`'s page once it has reloaded after its process crashed: the song, second and play state to
/// resume (recovery.rs). Null otherwise, and after the first call.
#[tauri::command]
pub fn resume_after_crash(app: AppHandle) -> Option<Resume> {
    recovery::take_resume(&app)
}

/// The web UI in `main`: what its theme asks to show behind the page for the mode it shows (null:
/// solid). The answer is what `main` shows now; later changes arrive as the `glass` event.
#[tauri::command]
pub fn window_glass(app: AppHandle, request: Option<Request>) -> Grant {
    glass::ask(&app, request)
}

/// The web UI in `main`: the listener's theme it shows now, for the bundled pages (null: a built-in
/// design). Sent again when the theme changes on the hub.
#[tauri::command]
pub fn set_theme_package(app: AppHandle, package: Option<theme::Package>) -> Result<(), String> {
    theme::hand_over(&app, package)
}

/// The web UI in `main`: one of lull's windows has the focus, so its sounds may play (ADR-0081).
/// Later changes come as `window-front`.
#[tauri::command]
pub async fn window_front(app: AppHandle) -> Result<bool, String> {
    spawn_blocking(move || sounds::front(&app))
        .await
        .map_err(|e| e.to_string())
}

/// The web UI in `main`: the system asks for quiet (Windows' "No Sounds" scheme, GNOME's event sounds
/// off), so its sounds rest (ADR-0081). Later changes come as `sound-quiet`.
#[tauri::command]
pub fn sound_quiet(app: AppHandle) -> bool {
    sounds::quiet(&app)
}

/// A bundled page: the listener's theme `main` handed over, if it is `id`.
#[tauri::command]
pub fn theme_package(app: AppHandle, id: String) -> Option<theme::Package> {
    theme::package(&app, &id)
}

/// A page (the web UI or a bundled one, in any window): what draws pages and how they should look
/// (graphics.rs). Later changes come as `graphics`.
#[tauri::command]
pub fn graphics_state(app: AppHandle) -> graphics::State {
    graphics::state(&app)
}

/// A page asked for it (`ask`): WebGL's renderer, once it has drawn. The answer is how it should
/// look.
#[tauri::command]
pub fn graphics_report(app: AppHandle, drawn: Drawn) -> graphics::State {
    graphics::report(&app, drawn)
}

/// The listener's first click or key in `main`'s page this run: the graphics work here.
#[tauri::command]
pub fn graphics_used(window: WebviewWindow) {
    if window.label() == main_window::LABEL {
        graphics::proven(window.app_handle());
    }
}
