//! The GPUI front end (spec 3, 4.1, 5.3, 5.4, 5.5).
//!
//! Threading: UI state lives on GPUI's foreground executor. Database,
//! scanning, artwork and process polling run on a small tokio runtime and
//! report back through one channel ([`UiEvent`]), the same bridge pattern as
//! Zed's `gpui_tokio`.
//!
//! Layers, bottom to top: the home screen (carousel) or the blurred
//! backdrop it crossfades into, the launch overlay or the Quick Menu, Settings
//! or first-time setup, a modal (on-screen keyboard, file browser,
//! per-game options, or a menu: emulators, Steam accounts, Steam folder,
//! Steam apps that are not games, or the changelog), then a toast and the exit progress.
//! Input goes to the topmost layer.

mod anim;
mod browser;
mod emulators;
mod gamepad;
mod home;
mod icons;
mod images;
mod menu;
mod options;
mod osk;
pub mod prefs;
mod quick;
mod scroll;
mod settings;
mod setup;
pub mod spring;
mod theme;
mod whats_new;
mod who;

use std::cell::RefCell;
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::channel::mpsc::{unbounded, UnboundedSender};
use futures::StreamExt;
use gpui::{
    div, prelude::*, px, size, App, Application, Bounds, Context, ExternalPaths, FocusHandle, Hsla,
    KeyDownEvent, KeyUpEvent, MouseMoveEvent, ScrollWheelEvent, TitlebarOptions, Window,
    WindowBounds, WindowOptions,
};
use moonglass_art::ingest::{blurred_hero_path, motion_hero_path};
use moonglass_core::library::{carousel, search, visible_filters, Filter};
use moonglass_core::lifecycle::{AbandonReason, Effect, Lifecycle, State, Timing};
use moonglass_core::{Game, GameId, Source};
use moonglass_db::Db;
use moonglass_platform::hotkey::RestoreHotkey;
use moonglass_platform::window::Splash;
use moonglass_platform::{
    AppPaths, FocusResult, InstanceGuard, PadPower, ProcessWatcher, TrackedChild,
};

use crate::audio::{Audio, NowPlaying, Sfx};
use crate::changelog;
use crate::friends::{self, Friend};
use crate::launch::{self, Running, SteamJoin};
use crate::now_unix;
use crate::steam_accounts::SteamAccounts;
use crate::update;
use anim::Anims;
use browser::{Browser, BrowserResult, Entry, Purpose};
use emulators::EmulatorInfo;
use gamepad::{ControllerStatus, MusicControl, NavAction, PadEvent};
use menu::Menu;
use moonglass_scan::steam_accounts::SteamAccount;
use options::{Opt, OptionsMenu};
use osk::{Osk, OskResult, TextTarget};
use prefs::{DisplayMode, Prefs};
use quick::{QuickItem, QuickMenu};
use settings::{Item, SettingsCmd, SettingsInfo, SettingsState};
use spring::Spring;
use theme::{hex_color, on};
use whats_new::WhatsNew;

/// Mouse-wheel distance that moves the selection by one card.
const WHEEL_STEP_PX: f32 = 60.0;
/// Touchpad distance that scrolls a list by one row.
const WHEEL_ROW_PX: f32 = 40.0;
const CROSSFADE_SECS: f32 = 0.35;
const PULSE_PERIOD_SECS: f32 = 3.2;
/// The glow pulse is a slow opacity change; redrawing it at ~30 Hz is
/// indistinguishable from the display rate and costs a fraction of the
/// CPU/GPU. Motion (scrolling, crossfades) still runs at the refresh rate.
const PULSE_FRAME: Duration = Duration::from_millis(33);
/// Longest step the pulse takes between two frames, so it carries on from
/// where it was after a pause instead of jumping.
const PULSE_MAX_STEP_SECS: f32 = 0.1;
const CARET_BLINK_MS: u128 = 530;
const INTRO_SECS: f32 = 1.6;
const TOAST_SECS: u64 = 4;
/// Holding Esc or B on the home screen this long exits Moonglass.
const QUIT_HOLD: Duration = Duration::from_millis(1400);
/// The exit progress appears after this, so a plain press shows nothing.
const QUIT_HINT_DELAY: Duration = Duration::from_millis(250);
/// The bar is full this long before the exit, to show it was done.
const QUIT_DONE_BEAT: Duration = Duration::from_millis(200);
/// After Stop, how long the game gets to close before Force stop is offered.
const STOP_GRACE: Duration = Duration::from_secs(8);
/// Signing in to Steam this long: it is probably asking for something.
const SIGN_IN_SLOW: Duration = Duration::from_secs(25);

/// The background music folder (empty for none).
const SETTING_MUSIC_FOLDER: &str = "music_folder";

/// Everything the UI needs from the rest of the app.
pub struct Backend {
    pub db: Db,
    pub rt: tokio::runtime::Handle,
    pub paths: AppPaths,
    /// `None` only for a development second instance.
    pub instance: Option<InstanceGuard>,
}

/// What the first frame shows, read while the UI toolkit starts.
pub struct Loaded {
    prefs: Prefs,
    sgdb_key_set: bool,
    emulators: Vec<EmulatorInfo>,
    games: Vec<Game>,
    setup_done: bool,
    /// The Steam folder chosen in Settings, if any.
    steam_root_manual: Option<String>,
    /// Steam apps marked as not games.
    steam_ignored: Vec<u32>,
    /// Programs never taken for a game, besides the built-in list.
    ignored_programs: Vec<String>,
    /// The background music folder, if one was chosen.
    music_folder: Option<String>,
    /// Stores whose client is on this computer.
    store_clients: Vec<Source>,
    /// The version that last ran with this library, once one recorded it.
    last_version: Option<String>,
    /// Said on the first frame when the library had to be recovered.
    pub recovery: Option<String>,
}

/// What to tell the player after [`Db::open_checked`], if anything.
pub fn recovery_note(opened: &moonglass_db::Opened) -> Option<String> {
    match opened {
        moonglass_db::Opened::Healthy => None,
        moonglass_db::Opened::Restored { .. } => Some(
            "Your library file was damaged or missing, so its last good copy was restored. Changes since the last start are lost."
                .into(),
        ),
        moonglass_db::Opened::Fresh { .. } => Some(
            "Your library file was damaged and had no good copy, so Moonglass started a new one. Your games are found again; favorites and settings are reset."
                .into(),
        ),
    }
}

impl Loaded {
    /// Anything that cannot be read is left at its default; the scan that
    /// follows the first frame reports real trouble.
    pub async fn read(db: &Db) -> Self {
        let key = db.setting::<String>(crate::artwork::SETTING_SGDB_KEY).await;
        Self {
            prefs: db
                .setting::<prefs::Prefs>(prefs::PREFS_KEY)
                .await
                .ok()
                .flatten()
                .unwrap_or_default()
                .upgraded(),
            sgdb_key_set: key.ok().flatten().is_some_and(|k| !k.trim().is_empty()),
            emulators: emulators::load(db).await.unwrap_or_default(),
            games: db.games().await.unwrap_or_default(),
            steam_root_manual: db
                .setting::<String>(crate::library::SETTING_STEAM_ROOT)
                .await
                .ok()
                .flatten()
                .filter(|p| !p.trim().is_empty()),
            steam_ignored: db
                .setting::<Vec<u32>>(crate::library::SETTING_STEAM_DENY)
                .await
                .ok()
                .flatten()
                .unwrap_or_default(),
            ignored_programs: launch::ignored_programs(db).await,
            music_folder: db
                .setting::<String>(SETTING_MUSIC_FOLDER)
                .await
                .ok()
                .flatten()
                .filter(|p| !p.trim().is_empty()),
            setup_done: db
                .setting::<bool>(setup::SETTING_SETUP_DONE)
                .await
                .ok()
                .flatten()
                .unwrap_or(false),
            store_clients: tokio::task::spawn_blocking(store_clients)
                .await
                .unwrap_or_default(),
            last_version: db
                .setting::<String>(changelog::SETTING_LAST_VERSION)
                .await
                .ok()
                .flatten(),
            recovery: None,
        }
    }
}

/// The stores whose client is on this computer. Blocking: it goes through
/// the registry (every installed program, for Battle.net), which takes
/// several frames' time.
fn store_clients() -> Vec<Source> {
    prefs::STORES
        .into_iter()
        .filter(|s| match s {
            Source::Steam => moonglass_platform::steam_root().is_some(),
            Source::Epic => moonglass_platform::epic_source().is_some(),
            Source::Gog => moonglass_platform::gog_source().is_some(),
            Source::BattleNet => moonglass_platform::battlenet_source().is_some(),
            // Every Windows has the Store: it counts once a game is found.
            Source::MsStore | Source::Exe | Source::Rom => false,
        })
        .collect()
}

enum UiEvent {
    Library(Vec<Game>),
    /// Which stores' clients are on this computer ([`store_clients`]).
    StoreClients(Vec<Source>),
    /// The startup scan finished (first-run setup shows what it found).
    Scanned,
    Emulators(Vec<EmulatorInfo>),
    Friends(friends::Snapshot, friends::Status),
    /// The Steam accounts, or the account Steam is signed in with, changed.
    SteamAccounts(SteamAccounts),
    /// A switch of Steam account finished.
    SteamSwitched(Result<(), String>, SteamAccounts),
    Pad(PadEvent),
    Power(Option<PadPower>),
    Restore,
    /// `session` says which launch an event belongs to, so a late event
    /// from a cancelled launch never reaches the next one.
    LaunchFailed {
        session: u64,
        message: String,
    },
    Observed {
        session: u64,
        alive: bool,
    },
    /// The game's volume, read for the Quick Menu.
    GameVolume {
        session: u64,
        volume: Option<moonglass_platform::GameVolume>,
    },
    /// A clip or screenshot request finished. `in_front`: the game was
    /// brought back first, so Moonglass is out of sight.
    Captured {
        kind: moonglass_platform::CaptureKind,
        in_front: bool,
        result: Result<(), String>,
    },
    Tick,
    Toast(String),
    /// An update check or install moved on. `announce`: say so in a toast
    /// (the player is not necessarily looking at Settings).
    Update {
        state: UpdateState,
        announce: bool,
    },
    /// Artwork files were written again at the same paths: GPUI's cached
    /// images of them are out of date.
    ArtworkRewritten,
    Dir {
        generation: u64,
        dir: Option<PathBuf>,
        result: Result<Vec<Entry>, String>,
    },
}

/// Where an update stands (Settings → System → Updates).
#[derive(Debug, Clone, PartialEq)]
enum UpdateState {
    /// Not checked since Moonglass started.
    Idle,
    Checking,
    UpToDate,
    NoReleases,
    Available(update::Release),
    /// The fraction downloaded.
    Downloading(update::Release, f32),
    /// The new version is in place; it runs from the next start.
    Installed(String),
    Failed(String),
}

impl UpdateState {
    /// The Updates row's text.
    fn text(&self) -> String {
        match self {
            UpdateState::Idle => format!("Check now (running {})", update::CURRENT),
            UpdateState::Checking => "Checking…".into(),
            UpdateState::UpToDate => "Up to date · check again".into(),
            UpdateState::NoReleases => "No releases published yet · check again".into(),
            UpdateState::Available(r) => format!("Version {} available · install", r.version),
            UpdateState::Downloading(r, f) => {
                format!("Downloading {}… {:.0}%", r.version, f * 100.0)
            }
            UpdateState::Installed(v) => format!("Version {v} installed · restart now"),
            UpdateState::Failed(e) => format!("{e} · try again"),
        }
    }
}

#[derive(Clone, PartialEq)]
struct Ambient {
    background: Option<PathBuf>,
    fanart: Option<PathBuf>,
    /// The art smeared sideways, for the motion blur background.
    motion: Option<PathBuf>,
    dominant: Hsla,
    accent: Hsla,
}

/// The last input device used; hints follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Gamepad,
    Keyboard,
    Mouse,
}

/// What a button in the action bar does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hint {
    Play,
    Back,
    Search,
    Options,
    Filter,
    Settings,
    Exit,
    /// Play or pause the music.
    Music,
    /// The next song (the hint shows both triggers).
    MusicNext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopState {
    Idle,
    /// A close request was sent at this time.
    Requested(Instant),
    /// The game ignored the request; Force stop is offered.
    CanForce,
    Forcing,
}

enum Overlay {
    None,
    /// Steam is changing account; `sign_in_to_play` starts afterwards.
    SigningIn {
        name: String,
        /// Steam did not keep the account's password.
        password: bool,
        since: Instant,
    },
    Launching {
        still_waiting: bool,
    },
    /// The Quick Menu, shown when the player comes back mid-game.
    Playing {
        stop: StopState,
        menu: QuickMenu,
    },
    Message(String),
}

enum Modal {
    None,
    Keyboard(Osk),
    Browser(Browser),
    Options(Box<OptionsMenu>),
    Menu(Menu),
    WhatsNew(WhatsNew),
    /// "Who's playing?", before a Steam game starts.
    Who(Box<who::WhoPlays>),
}

enum Screen {
    Home,
    Settings(SettingsState),
    Setup(setup::SetupState),
}

/// Stop requests passed to the polling task.
const STOP_NONE: u8 = 0;
const STOP_POLITE: u8 = 1;
const STOP_FORCE: u8 = 2;

struct Session {
    id: u64,
    game: Game,
    stop_polling: Arc<AtomicBool>,
    stop_request: Arc<AtomicU8>,
    origin: Instant,
    running_since: Option<Instant>,
    /// The game's processes, as last seen by the poll (for its volume).
    pids: Arc<Mutex<Vec<u32>>>,
    /// Moonglass is still waiting to hand the foreground to the game's
    /// window ([`LauncherView::hand_over_to_game`]).
    hand_over: bool,
}

pub struct LauncherView {
    backend: Arc<Backend>,
    tx: UnboundedSender<UiEvent>,
    focus: FocusHandle,
    prefs: Prefs,
    /// What the window and display were last set to ([`Self::sync_display`]).
    display: DisplayState,

    /// As stored.
    games: Vec<Game>,
    /// Emulator profiles with their ROM folders, for Settings.
    emulators: Vec<EmulatorInfo>,
    /// An emulator whose menu opens once the database has it.
    pending_emulator_menu: Option<String>,
    /// Steam friends in a game right now (empty without an API key).
    friends: friends::Snapshot,
    friends_status: friends::Status,
    /// Wakes the friends poll when the key changes.
    friends_wake: Arc<tokio::sync::Notify>,
    /// Tells the file watcher that the folders to watch changed.
    watch_wake: Arc<tokio::sync::Notify>,
    steam: SteamAccounts,
    /// The installed Steam games `steam` was read for (a hash of their
    /// AppIDs): what an account can play is read again when it changes.
    steam_apps_seen: u64,
    /// The account Steam is being switched to (its display name).
    steam_switching: Option<String>,
    /// Set to stop waiting for that switch.
    steam_switch_cancel: Arc<AtomicBool>,
    /// The game to start once Steam is signed in with the chosen account.
    sign_in_to_play: Option<Game>,
    /// A game whose borrowed copy is in use and whose Play was pressed
    /// once: the second press starts it anyway.
    play_anyway: Option<GameId>,
    /// What the carousel shows: `games`, with hidden games un-hidden when
    /// "Show hidden games" is on, less the Steam games the signed-in
    /// account cannot play when that setting is on.
    shown: Vec<Game>,
    hidden_ids: HashSet<GameId>,
    filters: Vec<Filter>,
    filter: Filter,
    order: Vec<usize>,
    selected: usize,
    query: Option<String>,
    search_focused: bool,
    saved_position: Option<(Filter, usize)>,

    spring: Spring,
    last_frame: Option<Instant>,
    /// When Esc or B started being held on the home screen.
    quit_hold: Option<Instant>,
    /// Glow pulse time in seconds. It only moves while the window is
    /// focused: an unfocused Moonglass keeps a still glow and draws nothing.
    pulse_secs: f32,
    pulse_tick: Option<Instant>,
    intro_start: Option<Instant>,
    ambient_from: Option<Ambient>,
    ambient_to: Option<Ambient>,
    crossfade: f32,
    /// Which way the focus last moved (+1 right, -1 left): the motion blur
    /// background slides with it.
    motion_dir: f32,
    caret_epoch: Instant,
    repaint_pending: bool,
    /// Every animated value except the carousel position (see [`anim`]).
    /// In a cell because drawing code only has `&self`.
    anims: RefCell<Anims>,
    /// Images drawn and when, so idle ones can be released.
    drawn_images: RefCell<images::DrawnImages>,
    /// Which artwork files exist and their sizes, asked once.
    file_facts: RefCell<images::FileFacts>,

    screen: Screen,
    /// Settings while it fades out after closing.
    settings_leaving: Option<SettingsState>,
    modal: Modal,
    /// The modal that was just closed, while it fades out.
    modal_leaving: Option<Modal>,
    overlay: Overlay,
    toast: Option<(String, Instant)>,
    update: UpdateState,
    /// Changes to show once the home screen is up, after an update.
    news: Vec<changelog::Entry>,
    browser_generation: u64,

    lifecycle: Lifecycle,
    session: Option<Session>,
    last_session_id: u64,
    controller: ControllerStatus,
    xinput_power: Option<PadPower>,
    restore_armed: Arc<AtomicBool>,
    hotkey: RestoreHotkey,
    /// The restore hotkey's buttons and hold time, read by its threads.
    restore_config: Arc<moonglass_platform::RestoreConfig>,
    steam_root_manual: Option<String>,
    /// Stores whose client is on this computer, looked for again in the
    /// background with each library load.
    store_clients: Vec<Source>,
    /// Stores found on this computer (their client, or installed games).
    stores_found: Vec<Source>,
    steam_ignored: Vec<u32>,
    /// Programs never taken for a game, besides the built-in list.
    ignored_programs: Vec<String>,
    sgdb_key_set: bool,
    start_at_login: bool,

    /// Interface sounds and music.
    audio: Audio,
    /// The sound the current action asked for, played when the frame is
    /// drawn (of several, the one with the highest [`Sfx::priority`]).
    sfx_pending: Option<Sfx>,
    music_folder: Option<String>,
    /// Whether music was last told it may play.
    music_active: bool,
    /// The song the home screen shows, as the audio thread last said.
    now_playing: Option<NowPlaying>,

    /// The black window shown since the program started, until the first
    /// frame is on screen.
    splash: Option<Splash>,
    drawn: bool,
    loaded: bool,
    /// The startup scan has finished.
    scanned: bool,
    /// First-run setup while it fades out.
    setup_leaving: Option<setup::SetupState>,
    /// Until the user moves, rescans keep focus on the first card (the most
    /// recently played game) instead of following the previous one.
    user_moved: bool,
    input: InputMode,
    wheel_accum: f32,
}

fn raw_window(window: &Window) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    // GPUI has an inherent `window_handle` too; ask the trait explicitly.
    match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

impl LauncherView {
    fn new(
        backend: Arc<Backend>,
        loaded: Loaded,
        splash: Option<Splash>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (tx, mut rx) = unbounded::<UiEvent>();

        // Event pump: everything from other threads arrives here.
        cx.spawn_in(window, async move |this, cx| {
            while let Some(ev) = rx.next().await {
                if this
                    .update_in(cx, |view, window, cx| view.handle(ev, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        // Focus gained or lost: redraw, which restarts or pauses the glow
        // pulse (spec 7: no work while nothing on screen changes).
        cx.observe_window_activation(window, |_, _, cx| cx.notify())
            .detach();

        let restore_armed = Arc::new(AtomicBool::new(false));
        let restore_config = moonglass_platform::RestoreConfig::new(
            loaded.prefs.restore_combo(),
            loaded.prefs.restore_hold_time(),
        );
        let pad_tx = tx.clone();
        let (pad_sender, mut pad_rx) = unbounded::<PadEvent>();
        gamepad::spawn(
            pad_sender,
            restore_armed.clone(),
            moonglass_platform::GAMEPAD_RESTORE_VIA_GILRS,
            restore_config.clone(),
        );
        backend.rt.spawn(async move {
            while let Some(e) = pad_rx.next().await {
                let ev = match e {
                    PadEvent::Restore => UiEvent::Restore,
                    other => UiEvent::Pad(other),
                };
                if pad_tx.unbounded_send(ev).is_err() {
                    break;
                }
            }
        });

        let hk_tx = tx.clone();
        let hotkey = RestoreHotkey::start(restore_config.clone(), move || {
            let _ = hk_tx.unbounded_send(UiEvent::Restore);
        });

        // Clock, toasts, stop timeouts and second-instance activation.
        let tick_tx = tx.clone();
        backend.rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if tick_tx.unbounded_send(UiEvent::Tick).is_err() {
                    break;
                }
            }
        });

        // Steam friends, paused while a game is tracked.
        let friends_wake = Arc::new(tokio::sync::Notify::new());
        let friends_tx = tx.clone();
        friends::spawn_poll(
            &backend.rt,
            backend.db.clone(),
            restore_armed.clone(),
            friends_wake.clone(),
            move |snapshot, status| {
                friends_tx
                    .unbounded_send(UiEvent::Friends(snapshot, status))
                    .is_ok()
            },
        );

        // Steam accounts: which one is signed in (it may change in Steam
        // itself) and what it can play. Reading the registry is cheap; the
        // files are read again only when something changed.
        let steam_tx = tx.clone();
        let steam_db = backend.db.clone();
        let steam_paused = restore_armed.clone();
        backend.rt.spawn(async move {
            let mut last = None;
            loop {
                // Nothing to show while a game is tracked.
                if steam_paused.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    continue;
                }
                if let Ok(Some(root)) = crate::library::steam_root(&steam_db).await {
                    let probe = root.clone();
                    let now = tokio::task::spawn_blocking(move || {
                        let users = probe.join("config").join("loginusers.vdf");
                        let changed = std::fs::metadata(users).and_then(|m| m.modified()).ok();
                        (moonglass_platform::steam_active_account(), changed)
                    })
                    .await
                    .ok();
                    if now.is_some() && now != last {
                        last = now;
                        let loaded =
                            tokio::task::spawn_blocking(move || SteamAccounts::load(&root)).await;
                        if let Ok(accounts) = loaded {
                            if steam_tx
                                .unbounded_send(UiEvent::SteamAccounts(accounts))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
        });

        // Controller battery where gilrs cannot read it (XInput on Windows).
        let power_tx = tx.clone();
        backend.rt.spawn(async move {
            loop {
                let p = tokio::task::spawn_blocking(moonglass_platform::xinput_power)
                    .await
                    .ok()
                    .flatten();
                if power_tx.unbounded_send(UiEvent::Power(p)).is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });

        let mut view = Self {
            backend,
            tx,
            focus: cx.focus_handle(),
            display: DisplayState {
                forced_window: std::env::var_os("MOONGLASS_WINDOWED").is_some(),
                full: opens_fullscreen(&loaded.prefs),
                resolution: None,
                refit: 0,
                before_f11: None,
                worker: DisplayWorker::default(),
            },
            prefs: loaded.prefs,
            games: Vec::new(),
            emulators: loaded.emulators,
            pending_emulator_menu: None,
            friends: friends::Snapshot::default(),
            friends_status: friends::Status::default(),
            friends_wake,
            watch_wake: Arc::new(tokio::sync::Notify::new()),
            steam: SteamAccounts::default(),
            steam_apps_seen: 0,
            steam_switching: None,
            steam_switch_cancel: Arc::new(AtomicBool::new(false)),
            sign_in_to_play: None,
            play_anyway: None,
            shown: Vec::new(),
            hidden_ids: HashSet::new(),
            filters: vec![Filter::All],
            filter: Filter::All,
            order: Vec::new(),
            selected: 0,
            query: None,
            search_focused: false,
            saved_position: None,
            spring: Spring::new(0.0, 18.0),
            last_frame: None,
            pulse_secs: 0.0,
            pulse_tick: None,
            intro_start: None,
            ambient_from: None,
            ambient_to: None,
            crossfade: 1.0,
            motion_dir: 1.0,
            caret_epoch: Instant::now(),
            repaint_pending: false,
            anims: RefCell::new(Anims::new()),
            drawn_images: RefCell::default(),
            file_facts: RefCell::default(),
            screen: Screen::Home,
            settings_leaving: None,
            modal: Modal::None,
            modal_leaving: None,
            overlay: match loaded.recovery.clone() {
                Some(note) => Overlay::Message(note),
                None => Overlay::None,
            },
            toast: None,
            update: UpdateState::Idle,
            news: Vec::new(),
            quit_hold: None,
            browser_generation: 0,
            lifecycle: Lifecycle::new(Timing {
                give_up_after: loaded.prefs.give_up_after(),
                ..Timing::default()
            }),
            session: None,
            last_session_id: 0,
            controller: ControllerStatus::default(),
            xinput_power: None,
            restore_armed,
            hotkey,
            restore_config,
            steam_root_manual: loaded.steam_root_manual,
            store_clients: loaded.store_clients,
            stores_found: Vec::new(),
            steam_ignored: loaded.steam_ignored,
            ignored_programs: loaded.ignored_programs,
            sgdb_key_set: loaded.sgdb_key_set,
            start_at_login: moonglass_platform::start_at_login().unwrap_or(false),
            audio: {
                let a = Audio::start();
                a.set_sfx_volume(loaded.prefs.sfx_volume);
                a.set_music_volume(loaded.prefs.music_volume);
                a.set_music_folder(loaded.music_folder.as_ref().map(PathBuf::from));
                a
            },
            sfx_pending: None,
            music_folder: loaded.music_folder,
            music_active: false,
            now_playing: None,
            splash,
            drawn: false,
            loaded: false,
            scanned: false,
            setup_leaving: None,
            user_moved: false,
            input: InputMode::Keyboard,
            wheel_accum: 0.0,
        };
        // First start: nothing in the library yet and setup never done.
        let first_run = !loaded.setup_done && loaded.games.iter().all(|g| !g.is_installed);
        view.version_started(loaded.last_version.as_deref(), first_run);
        view.handle(UiEvent::Library(loaded.games), window, cx);
        if first_run {
            view.open_setup();
        }
        view.startup();
        if view.prefs.check_updates {
            view.check_for_update(false, Duration::from_secs(10));
        }
        window.focus(&view.focus);
        view
    }

    // ------------------------------------------------------------ backend

    /// The library as stored is already on screen ([`Loaded`]); this brings
    /// it up to date behind the startup animation (scan, then artwork) and
    /// keeps it so by watching its folders.
    fn startup(&self) {
        let db = self.backend.db.clone();
        let tx = self.tx.clone();
        let cache = self.backend.paths.cache_dir.clone();
        let watch_wake = self.watch_wake.clone();
        self.backend.rt.spawn(async move {
            let send = |db: Db, tx: UnboundedSender<UiEvent>| async move {
                if let Ok(g) = db.games().await {
                    let _ = tx.unbounded_send(UiEvent::Library(g));
                }
            };
            if let Err(e) = crate::library::scan_all(&db, now_unix()).await {
                tracing::error!("scan failed: {e:#}");
            }
            send(db.clone(), tx.clone()).await;
            let _ = tx.unbounded_send(UiEvent::Scanned);

            // Before the artwork, which may take long to download: a file
            // that changes meanwhile is noticed. Scans and artwork take
            // turns (`LIBRARY_WORK`).
            {
                let (db, tx, cache) = (db.clone(), tx.clone(), cache.clone());
                tokio::spawn(crate::watch::run(db.clone(), watch_wake, move || {
                    let (db, tx, cache) = (db.clone(), tx.clone(), cache.clone());
                    async move {
                        let _ = crate::library::scan_all(&db, now_unix()).await;
                        let _ = crate::artwork::refresh(&db, &cache, false).await;
                        send(db, tx).await;
                    }
                }));
            }
            if let Err(e) = crate::artwork::refresh(&db, &cache, false).await {
                tracing::error!("artwork failed: {e:#}");
            }
            send(db.clone(), tx.clone()).await;
        });
    }

    /// Runs a database task, then shows its message (if any) and reloads
    /// the library.
    fn db_task<F, Fut>(&self, f: F)
    where
        F: FnOnce(Db, PathBuf) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Option<String>>> + Send + 'static,
    {
        let db = self.backend.db.clone();
        let cache = self.backend.paths.cache_dir.clone();
        let tx = self.tx.clone();
        self.backend.rt.spawn(async move {
            match f(db.clone(), cache).await {
                Ok(Some(msg)) => {
                    let _ = tx.unbounded_send(UiEvent::Toast(msg));
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::error!("{e:#}");
                    let _ = tx.unbounded_send(UiEvent::Toast(format!("Something went wrong: {e}")));
                }
            }
            if let Ok(g) = db.games().await {
                let _ = tx.unbounded_send(UiEvent::Library(g));
            }
            if let Ok(e) = emulators::load(&db).await {
                let _ = tx.unbounded_send(UiEvent::Emulators(e));
            }
        });
    }

    fn save_prefs(&self) {
        let db = self.backend.db.clone();
        let p = self.prefs;
        self.backend.rt.spawn(async move {
            if let Err(e) = db.set_setting(prefs::PREFS_KEY, &p).await {
                tracing::error!(error = %e, "saving preferences");
            }
        });
    }

    fn toast(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        self.toast = Some((msg.into(), Instant::now()));
        cx.notify();
    }

    // -------------------------------------------------------------- sound

    /// Asks for an interface sound. One action can ask for several (a
    /// confirm that opens a menu): only the most important is played.
    fn sfx(&mut self, s: Sfx) {
        if self
            .sfx_pending
            .is_none_or(|p| s.priority() >= p.priority())
        {
            self.sfx_pending = Some(s);
        }
    }

    fn flush_sfx(&mut self) {
        if let Some(s) = self.sfx_pending.take() {
            self.audio.play(s);
        }
    }

    /// Music plays only while Moonglass is in front and no game is running.
    fn sync_music(&mut self, window: &Window) {
        let active = self.session.is_none() && window.is_window_active();
        if active != self.music_active {
            self.music_active = active;
            self.audio.set_music_active(active);
        }
    }

    /// Reads the current song from the audio thread. True if it changed.
    fn refresh_now_playing(&mut self) -> bool {
        let now = self.audio.now_playing();
        if now != self.now_playing {
            self.now_playing = now;
            true
        } else {
            false
        }
    }

    /// Whether the home screen shows the music bar (and its buttons work).
    pub(super) fn music_shown(&self) -> bool {
        self.now_playing.is_some() && self.music_folder.is_some() && self.prefs.music_volume > 0
    }

    /// The music bar's buttons, clicked or pressed on a controller (View,
    /// LT, RT). Not during a game: those buttons belong to it.
    fn music_button(&mut self, b: MusicControl, cx: &mut Context<Self>) {
        if !self.music_shown() || self.session.is_some() {
            return;
        }
        match b {
            MusicControl::Previous => self.audio.previous_track(),
            MusicControl::Next => self.audio.next_track(),
            MusicControl::PlayPause => {
                self.audio.toggle_pause();
                // Shown at once; the audio thread follows.
                if let Some(n) = &mut self.now_playing {
                    n.paused = !n.paused;
                }
            }
        }
        self.sfx(Sfx::Toggle);
        // The new song's name, once the audio thread has moved to it.
        self.repaint_after(Duration::from_millis(120), cx);
        cx.notify();
    }

    fn open_music_menu(&mut self) {
        let mut rows = vec![menu::MenuRow::new(
            if self.music_folder.is_some() {
                "Choose another music folder…"
            } else {
                "Choose a music folder…"
            },
            menu::MenuAction::ChooseMusicFolder,
        )];
        if self.music_folder.is_some() {
            rows.push(menu::MenuRow::new(
                "Next track",
                menu::MenuAction::NextTrack,
            ));
            rows.push(menu::MenuRow::new(
                "Turn background music off",
                menu::MenuAction::MusicOff,
            ));
        }
        self.set_modal(Modal::Menu(Menu {
            title: "Background music".into(),
            note: Some(
                "Choose a folder of your own music. Its songs play shuffled while you browse, and pause while you play."
                    .into(),
            ),
            rows,
            selected: 0,
            scroll: Default::default(),
            armed: false,
            emulator: None,
            steam_accounts: false,
        }));
    }

    /// `None` turns the music off.
    pub(super) fn set_music_folder(&mut self, dir: Option<PathBuf>) {
        self.set_modal(Modal::None);
        self.music_folder = dir.as_ref().map(|p| p.to_string_lossy().into_owned());
        self.audio.set_music_folder(dir.clone());
        let value = self.music_folder.clone().unwrap_or_default();
        let volume_off = self.prefs.music_volume == 0;
        let db = self.backend.db.clone();
        let tx = self.tx.clone();
        self.backend.rt.spawn(async move {
            if let Err(e) = db.set_setting(SETTING_MUSIC_FOLDER, &value).await {
                tracing::error!(error = %e, "saving the music folder");
            }
            let msg = match dir {
                None => "Background music off".to_string(),
                Some(dir) => {
                    let n =
                        tokio::task::spawn_blocking(move || crate::audio::music_files(&dir).len())
                            .await
                            .unwrap_or(0);
                    match (n, volume_off) {
                        (0, _) => "No music files in that folder (MP3, FLAC, OGG or WAV)".into(),
                        (n, true) => format!("{n} songs found · turn up Music volume to hear them"),
                        (1, false) => "Playing 1 song".into(),
                        (n, false) => format!("Playing {n} songs, shuffled"),
                    }
                }
            };
            let _ = tx.unbounded_send(UiEvent::Toast(msg));
        });
    }

    /// The music row in Settings.
    fn music_summary(&self) -> String {
        match &self.music_folder {
            None => "None · choose a folder…".into(),
            Some(p) => {
                let name = std::path::Path::new(p)
                    .file_name()
                    .map_or_else(|| p.clone(), |n| n.to_string_lossy().into_owned());
                format!("{name} · change…")
            }
        }
    }

    // -------------------------------------------------------------- state

    fn current(&self) -> Option<&Game> {
        self.order.get(self.selected).map(|&i| &self.shown[i])
    }

    /// The stored record of a game (accurate `is_hidden`).
    fn stored(&self, id: &GameId) -> Option<&Game> {
        self.games.iter().find(|g| &g.id == id)
    }

    fn recompute(&mut self, keep_id: Option<String>) {
        let now = now_unix();
        let recent = self.prefs.recent_window();
        self.hidden_ids = self
            .games
            .iter()
            .filter(|g| g.is_hidden)
            .map(|g| g.id.clone())
            .collect();
        self.shown = if self.prefs.show_hidden {
            self.games
                .iter()
                .cloned()
                .map(|mut g| {
                    g.is_hidden = false;
                    g
                })
                .collect()
        } else {
            self.games.clone()
        };
        // Steam games the signed-in account cannot play.
        if self.prefs.steam_playable_only {
            // Asked who is playing, any account here will do.
            let anyone = self.prefs.ask_steam_account;
            self.shown.retain(|g| {
                if anyone {
                    self.steam.anyone_can_play(g)
                } else {
                    self.steam.can_play(g)
                }
            });
        }
        // Stores turned off in Settings or setup.
        self.shown.retain(|g| self.prefs.store_enabled(g.source));
        self.filters = visible_filters(&self.shown, now, recent);
        if !self.filters.contains(&self.filter) {
            self.filter = Filter::All;
        }
        self.order = match &self.query {
            Some(q) => search(&self.shown, q),
            None => carousel(&self.shown, self.filter, now, recent),
        };
        let pos = keep_id
            .and_then(|id| {
                self.order
                    .iter()
                    .position(|&i| self.shown[i].id.as_str() == id)
            })
            .unwrap_or(0);
        self.select(pos, true);
    }

    fn select(&mut self, index: usize, snap: bool) {
        let index = index.min(self.order.len().saturating_sub(1));
        if index != self.selected {
            self.motion_dir = if index > self.selected { 1.0 } else { -1.0 };
        }
        self.selected = index;
        if snap || !self.prefs.animate() {
            self.spring.snap(self.selected as f32);
        } else {
            self.spring.target = self.selected as f32;
        }
        let level = self.prefs.blur_level();
        let next = self.current().map(|g| Ambient {
            background: g
                .hero_path
                .as_ref()
                .map(|h| blurred_hero_path(&PathBuf::from(h), level)),
            fanart: g.hero_path.as_ref().map(PathBuf::from),
            motion: g
                .hero_path
                .as_ref()
                .map(|h| motion_hero_path(&PathBuf::from(h))),
            dominant: hex_color(g.dominant_color.as_deref(), 0x2A3550),
            accent: hex_color(g.accent_color.as_deref(), 0x5A78C8),
        });
        if next != self.ambient_to {
            self.ambient_from = self.ambient_to.take();
            self.ambient_to = next;
            self.crossfade = if self.prefs.animate() { 0.0 } else { 1.0 };
        }
    }

    fn change_filter(&mut self, delta: isize) {
        if self.query.is_some() || self.filters.is_empty() {
            return;
        }
        let i = self
            .filters
            .iter()
            .position(|f| *f == self.filter)
            .unwrap_or(0) as isize;
        let n = self.filters.len() as isize;
        self.filter = self.filters[((i + delta).rem_euclid(n)) as usize];
        self.recompute(None);
    }

    fn apply_prefs(&mut self) {
        self.audio.set_sfx_volume(self.prefs.sfx_volume);
        self.audio.set_music_volume(self.prefs.music_volume);
        self.restore_config
            .set(self.prefs.restore_combo(), self.prefs.restore_hold_time());
        self.lifecycle.set_give_up_after(self.prefs.give_up_after());
        let keep = self.current().map(|g| g.id.to_string());
        self.recompute(keep);
        // Background blur level may have changed.
        self.ambient_to = None;
        self.select(self.selected, true);
        self.crossfade = 1.0;
    }

    // ------------------------------------------------------------- search

    /// Starts search (remembering the pill and position to come back to).
    fn begin_search(&mut self) {
        if self.query.is_none() {
            self.saved_position = Some((self.filter, self.selected));
            self.query = Some(String::new());
            self.recompute(None);
        }
        self.search_focused = true;
        self.caret_epoch = Instant::now();
    }

    fn set_query(&mut self, q: String) {
        self.query = Some(q);
        self.caret_epoch = Instant::now();
        self.recompute(None);
    }

    /// "Done": focus moves from the field to the results. An empty search
    /// simply ends.
    fn finish_search(&mut self) {
        self.search_focused = false;
        if self.query.as_deref().is_some_and(str::is_empty) {
            self.clear_search();
        }
    }

    fn clear_search(&mut self) {
        self.search_focused = false;
        if self.query.take().is_some() {
            let (filter, pos) = self.saved_position.take().unwrap_or((Filter::All, 0));
            self.filter = filter;
            self.recompute(None);
            self.select(pos, true);
        }
    }

    fn open_search_keyboard(&mut self) {
        self.begin_search();
        let text = self.query.clone().unwrap_or_default();
        self.set_modal(Modal::Keyboard(Osk::new(TextTarget::Search, text)));
    }

    // ------------------------------------------------------------- events

    fn handle(&mut self, ev: UiEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            UiEvent::Library(games) => {
                let keep = self
                    .user_moved
                    .then(|| self.current().map(|g| g.id.to_string()))
                    .flatten();
                let first = !self.loaded;
                self.games = games;
                self.refresh_stores_found();
                if self.loaded {
                    // The first library came with them ([`Loaded`]).
                    self.look_for_store_clients();
                }
                self.steam_apps_changed();
                // New or changed artwork comes with a library reload.
                self.forget_file_facts();
                self.loaded = true;
                self.recompute(keep);
                if let Modal::Options(m) = &mut self.modal {
                    if let Some(g) = self.games.iter().find(|g| g.id == m.game.id) {
                        let sel = m.selected;
                        **m = OptionsMenu::new(g.clone(), std::mem::take(&mut m.joinable));
                        m.selected = sel.min(m.items.len() - 1);
                    }
                }
                if first {
                    if self.prefs.startup_animation && self.prefs.animate() {
                        self.intro_start = Some(Instant::now());
                    }
                    self.pulse_secs = 0.0;
                    self.pulse_tick = None;
                    // Development: start on a given screen.
                    match std::env::var("MOONGLASS_DEV_SCREEN").as_deref() {
                        Ok("settings") => self.open_settings(),
                        Ok("search") => self.open_search_keyboard(),
                        Ok("quick") => self.dev_quick_menu(),
                        _ => {}
                    }
                }
                cx.notify();
            }
            UiEvent::StoreClients(clients) => {
                if clients != self.store_clients {
                    self.store_clients = clients;
                    self.refresh_stores_found();
                    cx.notify();
                }
            }
            UiEvent::Emulators(list) => {
                self.emulators_changed(list);
                cx.notify();
            }
            UiEvent::Scanned => {
                self.scanned = true;
                cx.notify();
            }
            UiEvent::SteamAccounts(accounts) => self.steam_accounts_changed(accounts, cx),
            UiEvent::SteamSwitched(result, accounts) => {
                let name = self.steam_switching.take().unwrap_or_default();
                let cancelled = self.steam_switch_cancel.load(Ordering::Relaxed);
                self.steam_accounts_changed(accounts, cx);
                // Friends are per account.
                self.friends_wake.notify_one();
                match (result, self.sign_in_to_play.take()) {
                    (Ok(()), Some(game)) => self.launch_game(game, None, window, cx),
                    (Err(e), Some(game)) => {
                        self.overlay = Overlay::Message(format!(
                            "{} wasn't started. Could not switch Steam to {name}: {e}",
                            game.title
                        ));
                    }
                    (Ok(()), None) => self.toast(format!("Signed in to Steam as {name}"), cx),
                    (Err(_), None) if cancelled => {}
                    (Err(e), None) => self.toast(format!("Could not switch to {name}: {e}"), cx),
                }
                cx.notify();
            }
            UiEvent::Friends(snapshot, status) => {
                if self.friends != snapshot || self.friends_status != status {
                    self.friends = snapshot;
                    self.friends_status = status;
                    cx.notify();
                }
            }
            UiEvent::Pad(PadEvent::Status(s)) => {
                self.controller = s;
                cx.notify();
            }
            UiEvent::Power(p) => {
                if p != self.xinput_power {
                    self.xinput_power = p;
                    cx.notify();
                }
            }
            UiEvent::Pad(PadEvent::BackReleased) => self.end_quit_hold(cx),
            UiEvent::Pad(PadEvent::Music(m)) => {
                if window.is_window_active() {
                    self.set_input(InputMode::Gamepad, cx);
                    self.music_button(m, cx);
                }
            }
            UiEvent::Pad(PadEvent::Nav(a)) => {
                // Spec 5.4: dispatch only while focused.
                if window.is_window_active() {
                    self.set_input(InputMode::Gamepad, cx);
                    if a == NavAction::Back {
                        self.start_quit_hold(cx);
                    }
                    self.input_action(a, window, cx);
                }
            }
            UiEvent::Pad(PadEvent::Restore) | UiEvent::Restore => self.restore(window, cx),
            UiEvent::LaunchFailed { session, message } => {
                if self.session.as_ref().is_none_or(|s| s.id != session) {
                    return;
                }
                self.lifecycle.cancel();
                self.end_session();
                self.overlay = Overlay::Message(message);
                cx.notify();
            }
            UiEvent::Observed { session, alive } => {
                let Some(origin) = self
                    .session
                    .as_ref()
                    .filter(|s| s.id == session)
                    .map(|s| s.origin)
                else {
                    return;
                };
                let effects = self.lifecycle.observe(origin.elapsed(), alive);
                for e in effects {
                    self.apply(e, window, cx);
                }
            }
            UiEvent::Toast(msg) => self.toast(msg, cx),
            UiEvent::Update { state, announce } => {
                let msg = match &state {
                    UpdateState::Available(r) => Some(format!(
                        "Moonglass {} is available · install it from Settings → System",
                        r.version
                    )),
                    UpdateState::Installed(v) => Some(format!(
                        "Moonglass {v} is installed · restart from Settings → System"
                    )),
                    UpdateState::UpToDate => Some("Moonglass is up to date".into()),
                    UpdateState::NoReleases => Some("No releases published yet".into()),
                    UpdateState::Failed(e) => Some(e.clone()),
                    _ => None,
                };
                // A check at startup speaks up only when there is news.
                let news = matches!(state, UpdateState::Available(_) | UpdateState::Installed(_));
                self.update = state;
                if let Some(msg) = msg.filter(|_| announce || news) {
                    self.toast(msg, cx);
                }
                cx.notify();
            }
            UiEvent::Dir {
                generation,
                dir,
                result,
            } => {
                if let Modal::Browser(b) = &mut self.modal {
                    if generation == self.browser_generation {
                        b.loading = false;
                        b.dir = dir;
                        b.selected = 0;
                        b.top = 0;
                        match result {
                            Ok(e) => {
                                b.entries = e;
                                b.error = None;
                            }
                            Err(e) => {
                                b.entries.clear();
                                b.error = Some(e);
                            }
                        }
                        cx.notify();
                    }
                }
            }
            UiEvent::Tick => self.tick(window, cx),
            UiEvent::GameVolume { session, volume } => self.quick_volume_read(session, volume, cx),
            UiEvent::Captured {
                kind,
                in_front,
                result,
            } => self.quick_captured(kind, in_front, result, window, cx),
            UiEvent::ArtworkRewritten => {
                self.forget_file_facts();
                self.release_images(Duration::ZERO, window, cx);
                cx.notify();
            }
        }
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .backend
            .instance
            .as_ref()
            .is_some_and(InstanceGuard::take_activation_request)
        {
            window.activate_window();
        }
        if let Some((_, at)) = &self.toast {
            // Past its time the toast fades out (see `render`), then goes.
            let age = at.elapsed();
            if age > Duration::from_secs(TOAST_SECS + 1) {
                self.toast = None;
            }
            if age > Duration::from_secs(TOAST_SECS) {
                cx.notify();
            }
        }
        self.show_news(cx);
        self.quick_tick(window);
        self.sync_music(window);
        if self.refresh_now_playing() {
            cx.notify();
        }
        // Its note changes when Steam takes long.
        if matches!(self.overlay, Overlay::SigningIn { .. }) {
            cx.notify();
        }
        if let Overlay::Playing { stop, .. } = &mut self.overlay {
            if let StopState::Requested(at) = *stop {
                if at.elapsed() >= STOP_GRACE {
                    *stop = StopState::CanForce;
                    cx.notify();
                }
            }
        }
        // Clock and "playing for" text: once a minute, only when visible.
        if chrono::Local::now().timestamp() % 60 == 0
            && (self.lifecycle.state() == State::Idle || window.is_window_active())
        {
            cx.notify();
        }
    }

    // -------------------------------------------------------------- input

    fn set_input(&mut self, mode: InputMode, cx: &mut Context<Self>) {
        if self.input != mode {
            self.input = mode;
            cx.notify();
        }
    }

    /// One navigation action, routed to the topmost layer.
    fn input_action(&mut self, a: NavAction, window: &mut Window, cx: &mut Context<Self>) {
        // Lists and menus: moving ticks, choosing confirms. Opening,
        // closing and what an action does may ask for a stronger sound.
        // (Settings and the carousel say what moved themselves.)
        let in_list = !matches!(self.modal, Modal::None)
            || matches!(self.screen, Screen::Setup(_))
            || matches!(self.overlay, Overlay::Playing { .. });
        if in_list {
            match a {
                NavAction::Up | NavAction::Down | NavAction::Left | NavAction::Right => {
                    self.sfx(Sfx::Move)
                }
                NavAction::Confirm if !matches!(self.modal, Modal::Keyboard(_)) => {
                    self.sfx(Sfx::Confirm)
                }
                NavAction::Back => self.sfx(Sfx::Back),
                _ => {}
            }
        }
        match &mut self.modal {
            Modal::Keyboard(_) => self.osk_nav(a, cx),
            Modal::Browser(b) => {
                let r = b.nav(a);
                self.browser_result(r, cx);
            }
            Modal::Options(m) => {
                if a == NavAction::Back || a == NavAction::Options {
                    self.close_modal(cx);
                } else if let Some(o) = m.nav(a) {
                    self.run_option(o, window, cx);
                }
            }
            Modal::Menu(m) => {
                if a == NavAction::Back {
                    self.close_modal(cx);
                } else if let Some(action) = m.nav(a) {
                    self.run_menu_action(action, cx);
                }
            }
            Modal::WhatsNew(n) => {
                if n.nav(a, f32::from(window.viewport_size().height) / 1080.0) {
                    self.close_modal(cx);
                }
            }
            Modal::Who(p) => {
                if a == NavAction::Back {
                    self.close_modal(cx);
                } else if p.nav(a) {
                    self.who_chosen(window, cx);
                }
            }
            Modal::None => {
                if !matches!(self.overlay, Overlay::None) {
                    self.overlay_nav(a, window, cx);
                } else if matches!(self.screen, Screen::Settings(_)) {
                    self.settings_nav(a, cx);
                } else if matches!(self.screen, Screen::Setup(_)) {
                    self.setup_nav(a, cx);
                } else {
                    self.home_nav(a, window, cx);
                }
            }
        }
        cx.notify();
    }

    fn home_nav(&mut self, a: NavAction, window: &mut Window, cx: &mut Context<Self>) {
        if !self.lifecycle.accepts_navigation() {
            return;
        }
        self.user_moved = true;
        let before = (self.selected, self.filter);
        self.home_nav_inner(a, window, cx);
        if self.filter != before.1 {
            self.sfx(Sfx::Filter);
        } else if self.selected != before.0 {
            self.sfx(Sfx::Move);
        }
    }

    fn home_nav_inner(&mut self, a: NavAction, window: &mut Window, cx: &mut Context<Self>) {
        match a {
            NavAction::Left => self.select(self.selected.saturating_sub(1), false),
            NavAction::Right => self.select(self.selected + 1, false),
            NavAction::Up => {}
            NavAction::Down => {
                if self.search_focused {
                    self.finish_search();
                }
            }
            NavAction::FilterPrev => self.change_filter(-1),
            NavAction::FilterNext => self.change_filter(1),
            NavAction::Confirm => {
                if self.search_focused {
                    self.finish_search();
                } else if self.library_empty() {
                    // The "Add your games" card.
                    self.open_setup();
                } else {
                    self.play(window, cx);
                }
            }
            NavAction::Back => {
                if self.query.is_some() {
                    self.sfx(Sfx::Back);
                }
                self.clear_search();
            }
            NavAction::Search => {
                if self.input == InputMode::Gamepad {
                    self.open_search_keyboard();
                } else {
                    self.begin_search();
                }
            }
            NavAction::Options => self.open_options(),
            NavAction::OpenSettings => self.open_settings(),
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Keyboard, cx);
        let k = &ev.keystroke;
        let ctrl = k.modifiers.control || k.modifiers.platform;
        let key = k.key.as_str();

        if ctrl && key == "," {
            return self.input_action(NavAction::OpenSettings, window, cx);
        }
        if ctrl && key == "o" {
            return self.input_action(NavAction::Options, window, cx);
        }
        // Exit. Not while a game is tracked: its playtime would be lost.
        if ctrl && key == "q" && self.session.is_none() {
            return cx.quit();
        }
        // On the home screen, pasting searches for the text.
        if ctrl && key == "v" && (self.text_target_active() || self.is_home_idle()) {
            return self.paste(cx);
        }
        if key == "escape" {
            if ev.is_held {
                // Key repeat while holding to exit is not more presses.
                if self.quit_hold.is_some() {
                    return;
                }
            } else {
                self.start_quit_hold(cx);
            }
        }
        let typing = self.text_target_active();
        // With a physical keyboard, Enter finishes the on-screen keyboard
        // rather than pressing its highlighted key.
        if key == "enter" {
            if let Modal::Keyboard(_) = self.modal {
                return self.osk_nav(NavAction::OpenSettings, cx);
            }
        }
        let action = match key {
            "left" => Some(NavAction::Left),
            "right" => Some(NavAction::Right),
            "up" => Some(NavAction::Up),
            "down" => Some(NavAction::Down),
            "enter" => Some(NavAction::Confirm),
            "escape" => Some(NavAction::Back),
            "pageup" => Some(NavAction::FilterPrev),
            "pagedown" => Some(NavAction::FilterNext),
            "tab" if k.modifiers.shift => Some(NavAction::FilterPrev),
            "tab" => Some(NavAction::FilterNext),
            "f11" => {
                // Between a window and the mode chosen in Settings.
                let mode = match self.display.before_f11.take() {
                    Some(m) if self.prefs.display_mode == DisplayMode::Windowed => m,
                    _ if self.prefs.display_mode == DisplayMode::Windowed => {
                        DisplayMode::Borderless
                    }
                    _ => {
                        self.display.before_f11 = Some(self.prefs.display_mode);
                        DisplayMode::Windowed
                    }
                };
                self.prefs.display_mode = mode;
                self.save_prefs();
                cx.notify();
                None
            }
            "backspace" if typing => {
                self.text_backspace(cx);
                None
            }
            "backspace" if matches!(self.modal, Modal::Browser(_)) => Some(NavAction::Back),
            "delete" if matches!(self.overlay, Overlay::Playing { .. }) => {
                self.press_stop(cx);
                None
            }
            "space" if typing => {
                self.text_input(" ", cx);
                None
            }
            "space" => Some(NavAction::Confirm),
            "home" | "end" if self.is_home_idle() => {
                self.user_moved = true;
                let last = self.order.len().saturating_sub(1);
                self.select(if key == "home" { 0 } else { last }, false);
                cx.notify();
                None
            }
            _ => {
                if !ctrl && !k.modifiers.alt {
                    if let Some(ch) = k
                        .key_char
                        .as_deref()
                        .filter(|c| !c.is_empty() && c.chars().all(|c| !c.is_control()))
                    {
                        let ch = ch.to_string();
                        self.text_input(&ch, cx);
                    }
                }
                None
            }
        };
        if let Some(a) = action {
            self.input_action(a, window, cx);
        }
    }

    /// Esc or B went down: on the home screen with nothing to back out of
    /// (no search), holding it exits. Not while a game is tracked, as with
    /// Ctrl+Q.
    fn start_quit_hold(&mut self, cx: &mut Context<Self>) {
        if self.quit_hold.is_none()
            && self.is_home_idle()
            && self.query.is_none()
            && self.session.is_none()
        {
            self.quit_hold = Some(Instant::now());
            cx.notify();
        }
    }

    fn end_quit_hold(&mut self, cx: &mut Context<Self>) {
        if self.quit_hold.take().is_some() {
            cx.notify();
        }
    }

    /// Each frame while held: exits once held long enough, or gives up if
    /// the home screen lost focus or something opened.
    fn check_quit_hold(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(t) = self.quit_hold else { return };
        if !self.is_home_idle() || !window.is_window_active() {
            self.quit_hold = None;
        } else if t.elapsed() >= QUIT_HOLD {
            cx.quit();
        }
    }

    /// 0..=1 once the exit progress is shown, `None` before. Eased: it
    /// starts gently and speeds up, then is full for a short beat before
    /// the exit.
    fn quit_progress(&self) -> Option<f32> {
        let held = self.quit_hold?.elapsed();
        let fill = QUIT_HOLD - QUIT_DONE_BEAT - QUIT_HINT_DELAY;
        (held >= QUIT_HINT_DELAY).then(|| {
            let t = ((held - QUIT_HINT_DELAY).as_secs_f32() / fill.as_secs_f32()).min(1.0);
            t * t * (3.0 - 2.0 * t)
        })
    }

    /// Steam games were installed or removed: what each account can play is
    /// read again (the account watcher only notices sign-ins).
    fn steam_apps_changed(&mut self) {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for g in self
            .games
            .iter()
            .filter(|g| g.source == Source::Steam && g.is_installed)
        {
            g.id.hash(&mut h);
        }
        let seen = h.finish();
        if seen == std::mem::replace(&mut self.steam_apps_seen, seen) || !self.loaded {
            return;
        }
        let db = self.backend.db.clone();
        let tx = self.tx.clone();
        self.backend.rt.spawn(async move {
            if let Ok(Some(root)) = crate::library::steam_root(&db).await {
                if let Ok(accounts) =
                    tokio::task::spawn_blocking(move || SteamAccounts::load(&root)).await
                {
                    let _ = tx.unbounded_send(UiEvent::SteamAccounts(accounts));
                }
            }
        });
    }

    fn steam_accounts_changed(&mut self, accounts: SteamAccounts, cx: &mut Context<Self>) {
        if accounts == self.steam {
            return;
        }
        self.steam = accounts;
        let keep = self.current().map(|g| g.id.to_string());
        self.recompute(keep);
        // An open account list shows the new state.
        if matches!(&self.modal, Modal::Menu(m) if m.steam_accounts) {
            self.modal = Modal::Menu(self.steam_account_menu());
        }
        self.refresh_who(cx);
        cx.notify();
    }

    /// The account list: choosing one signs Steam in with it.
    fn steam_account_menu(&self) -> Menu {
        let active = self.steam.active.as_deref();
        let rows: Vec<menu::MenuRow> = self
            .steam
            .accounts
            .iter()
            .map(|a| {
                let mut label = a.persona_name.clone();
                if Some(a.steam_id.as_str()) == active {
                    label.push_str("  ·  signed in");
                } else if !a.remembers_password {
                    label.push_str("  ·  Steam will ask for the password");
                }
                menu::MenuRow::new(
                    label,
                    menu::MenuAction::SwitchSteamAccount(a.steam_id.clone()),
                )
            })
            .collect();
        let selected = self
            .steam
            .accounts
            .iter()
            .position(|a| Some(a.steam_id.as_str()) == active)
            .unwrap_or(0);
        Menu {
            title: "Steam account".into(),
            note: Some(
                "Steam restarts to sign in with the account you choose. \
                 Accounts appear once they have signed in to Steam on this computer."
                    .into(),
            ),
            rows,
            selected,
            scroll: Default::default(),
            armed: false,
            emulator: None,
            steam_accounts: true,
        }
    }

    pub(super) fn open_steam_accounts(&mut self, cx: &mut Context<Self>) {
        if self.steam.accounts.is_empty() {
            return self.toast("No Steam accounts found on this computer", cx);
        }
        self.set_modal(Modal::Menu(self.steam_account_menu()));
    }

    /// Signs Steam in with another account, in the background.
    pub(super) fn switch_steam_account(&mut self, steam_id: &str, cx: &mut Context<Self>) {
        let Some(account) = self
            .steam
            .accounts
            .iter()
            .find(|a| a.steam_id == steam_id)
            .cloned()
        else {
            return;
        };
        self.set_modal(Modal::None);
        if self.steam.active.as_deref() == Some(steam_id) || self.steam_switching.is_some() {
            return;
        }
        if self.session.is_some() {
            return self.toast("Close the game first: switching restarts Steam", cx);
        }
        self.toast(
            format!(
                "Switching Steam to {}… Steam restarts",
                account.persona_name
            ),
            cx,
        );
        self.begin_steam_switch(account, crate::steam_accounts::SIGN_IN_TIMEOUT);
    }

    /// Runs the switch; [`UiEvent::SteamSwitched`] says how it went.
    fn begin_steam_switch(&mut self, account: SteamAccount, timeout: Duration) {
        self.steam_switching = Some(account.persona_name.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        self.steam_switch_cancel = cancel.clone();
        let db = self.backend.db.clone();
        let tx = self.tx.clone();
        self.backend.rt.spawn(async move {
            let root = crate::library::steam_root(&db).await.ok().flatten();
            let (result, accounts) = match root {
                Some(root) => tokio::task::spawn_blocking(move || {
                    crate::steam_accounts::switch(&root, &account, timeout, &cancel)
                })
                .await
                .unwrap_or_else(|e| (Err(e.to_string()), SteamAccounts::default())),
                None => (Err("Steam was not found".into()), SteamAccounts::default()),
            };
            let _ = tx.unbounded_send(UiEvent::SteamSwitched(result, accounts));
        });
    }

    /// Looks for the stores' clients again, off the UI thread.
    fn look_for_store_clients(&self) {
        let tx = self.tx.clone();
        self.backend.rt.spawn_blocking(move || {
            let _ = tx.unbounded_send(UiEvent::StoreClients(store_clients()));
        });
    }

    /// Which stores are on this computer: their client was found, or some
    /// of their games are installed. Setup offers these to turn off.
    fn refresh_stores_found(&mut self) {
        let client = |s: Source| {
            self.store_clients.contains(&s)
                || (s == Source::Steam && self.steam_root_manual.is_some())
        };
        let found: Vec<Source> = prefs::STORES
            .into_iter()
            .filter(|&s| client(s) || self.games.iter().any(|g| g.is_installed && g.source == s))
            .collect();
        // Setup's first step lists them above Continue: keep Continue
        // selected when the list changes under it.
        if let Screen::Setup(st) = &mut self.screen {
            if st.step == setup::Step::Welcome && st.selected == self.stores_found.len() {
                st.selected = found.len();
            }
        }
        self.stores_found = found;
    }

    /// Installed games from a store, whether or not it is shown.
    pub(super) fn store_game_count(&self, s: Source) -> usize {
        self.games
            .iter()
            .filter(|g| g.is_installed && g.source == s)
            .count()
    }

    /// Turns a store's games on or off, from Settings or setup.
    pub(super) fn toggle_store(&mut self, s: Source, cx: &mut Context<Self>) {
        let on = !self.prefs.store_enabled(s);
        self.prefs.set_store_enabled(s, on);
        self.apply_prefs();
        self.save_prefs();
        cx.notify();
    }

    /// Nothing to show at all: the carousel is the "Add your games" card.
    pub(super) fn library_empty(&self) -> bool {
        self.loaded && self.shown.iter().all(|g| !g.is_visible()) && !self.prefs.show_hidden
    }

    fn is_home_idle(&self) -> bool {
        matches!(self.modal, Modal::None)
            && matches!(self.overlay, Overlay::None)
            && matches!(self.screen, Screen::Home)
            && self.lifecycle.accepts_navigation()
    }

    /// Whether typed characters go into a text field right now.
    fn text_target_active(&self) -> bool {
        matches!(self.modal, Modal::Keyboard(_)) || (self.is_home_idle() && self.search_focused)
    }

    fn text_input(&mut self, s: &str, cx: &mut Context<Self>) {
        match &mut self.modal {
            Modal::Keyboard(k) => {
                let r = k.type_text(s);
                self.osk_result(r, cx);
            }
            Modal::Browser(b) => {
                if let Some(c) = s.chars().next() {
                    b.jump_to(c);
                }
            }
            Modal::Options(_) | Modal::Menu(_) | Modal::WhatsNew(_) | Modal::Who(_) => {}
            Modal::None => {
                // Typing on a physical keyboard searches (spec 3, Search).
                if self.is_home_idle() {
                    self.begin_search();
                    let q = format!("{}{s}", self.query.clone().unwrap_or_default());
                    self.set_query(q);
                }
            }
        }
        cx.notify();
    }

    fn text_backspace(&mut self, cx: &mut Context<Self>) {
        match &mut self.modal {
            Modal::Keyboard(k) => {
                let r = k.backspace();
                self.osk_result(r, cx);
            }
            _ => {
                if let Some(mut q) = self.query.clone() {
                    q.pop();
                    self.set_query(q);
                }
            }
        }
        cx.notify();
    }

    // -------------------------------------------------------------- mouse

    fn on_mouse_move(&mut self, _: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
    }

    /// The wheel (vertical or horizontal) steps through cards.
    fn on_wheel(&mut self, ev: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        if !self.is_home_idle() {
            return;
        }
        // A mouse wheel reports lines (Windows sends 3 per notch by
        // default): one notch moves one card. Touchpads report pixels.
        let (dx, dy) = match ev.delta {
            gpui::ScrollDelta::Lines(l) => {
                let per_line = WHEEL_STEP_PX / 3.0;
                (l.x * per_line, l.y * per_line)
            }
            gpui::ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
        };
        // Wheel down / right moves to the next card.
        let v = if dx.abs() > dy.abs() { -dx } else { -dy };
        self.wheel_accum += v;
        let mut moved = false;
        while self.wheel_accum >= WHEEL_STEP_PX {
            self.wheel_accum -= WHEEL_STEP_PX;
            self.select(self.selected + 1, false);
            moved = true;
        }
        while self.wheel_accum <= -WHEEL_STEP_PX {
            self.wheel_accum += WHEEL_STEP_PX;
            self.select(self.selected.saturating_sub(1), false);
            moved = true;
        }
        if moved {
            self.sfx(Sfx::Move);
            self.user_moved = true;
            cx.notify();
        }
    }

    /// How many rows the wheel scrolls a list: one per line it reports
    /// (Windows sends 3 per notch by default). What a touchpad moves short
    /// of a row counts toward the next.
    fn wheel_rows(&mut self, ev: &ScrollWheelEvent, cx: &mut Context<Self>) -> isize {
        self.set_input(InputMode::Mouse, cx);
        self.wheel_accum -= match ev.delta {
            gpui::ScrollDelta::Lines(l) => l.y * WHEEL_ROW_PX,
            gpui::ScrollDelta::Pixels(p) => f32::from(p.y),
        };
        let rows = (self.wheel_accum / WHEEL_ROW_PX).trunc();
        self.wheel_accum -= rows * WHEEL_ROW_PX;
        rows as isize
    }

    fn click_card(&mut self, slot: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        if !self.is_home_idle() {
            return;
        }
        self.user_moved = true;
        self.search_focused = false;
        if self.selected == slot {
            self.play(window, cx);
        } else {
            self.select(slot, false);
            self.sfx(Sfx::Move);
        }
        cx.notify();
    }

    fn right_click_card(&mut self, slot: usize, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        if !self.is_home_idle() {
            return;
        }
        self.user_moved = true;
        self.select(slot, false);
        self.open_options();
        cx.notify();
    }

    fn click_filter(&mut self, f: Filter, cx: &mut Context<Self>) {
        if !self.is_home_idle() {
            return;
        }
        self.clear_search();
        if self.filter != f {
            self.sfx(Sfx::Filter);
        }
        self.filter = f;
        self.user_moved = true;
        self.recompute(None);
        cx.notify();
    }

    fn click_search_box(&mut self, cx: &mut Context<Self>) {
        if !self.is_home_idle() {
            return;
        }
        self.begin_search();
        cx.notify();
    }

    fn hint_action(&mut self, h: Hint, window: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        let a = match h {
            Hint::Play => NavAction::Confirm,
            Hint::Back => NavAction::Back,
            Hint::Search => NavAction::Search,
            Hint::Options => NavAction::Options,
            Hint::Filter => NavAction::FilterNext,
            Hint::Settings => NavAction::OpenSettings,
            // A click has nothing to hold: it exits at once.
            Hint::Exit => {
                if self.session.is_none() {
                    cx.quit();
                }
                return;
            }
            Hint::Music => return self.music_button(MusicControl::PlayPause, cx),
            Hint::MusicNext => return self.music_button(MusicControl::Next, cx),
        };
        self.input_action(a, window, cx);
    }

    // ------------------------------------------------------------- modals

    /// Shows `modal` (or none). A modal that closes is kept while it fades
    /// out; one that replaces another kind animates in afresh.
    fn set_modal(&mut self, modal: Modal) {
        let old = std::mem::replace(&mut self.modal, modal);
        match (&old, &self.modal) {
            (Modal::None, Modal::None) => {}
            (_, Modal::None) => {
                self.sfx(Sfx::Close);
                self.modal_leaving = Some(old);
            }
            (old, new) => {
                let fresh = std::mem::discriminant(old) != std::mem::discriminant(new);
                self.modal_leaving = None;
                if fresh {
                    self.anims.borrow_mut().set("modal", 0.0);
                }
                self.sfx(Sfx::Open);
            }
        }
    }

    /// An animated value gliding toward `target` (see [`anim`]).
    fn glide(&self, key: impl std::hash::Hash, target: f32) -> f32 {
        self.anims.borrow_mut().to(key, target)
    }

    /// 0 to 1 from the first frame `key` is drawn.
    fn appear(&self, key: impl std::hash::Hash) -> f32 {
        self.anims.borrow_mut().glide_from(key, 0.0, 1.0)
    }

    fn close_modal(&mut self, cx: &mut Context<Self>) {
        if let Modal::Keyboard(k) = &self.modal {
            if k.target == TextTarget::Search {
                self.finish_search();
            }
        }
        self.set_modal(Modal::None);
        cx.notify();
    }

    fn browser_mut(&mut self) -> Option<&mut Browser> {
        match &mut self.modal {
            Modal::Browser(b) => Some(b),
            _ => None,
        }
    }

    fn osk_nav(&mut self, a: NavAction, cx: &mut Context<Self>) {
        if let Modal::Keyboard(k) = &mut self.modal {
            let r = k.nav(a);
            self.osk_result(r, cx);
        }
    }

    fn osk_click(&mut self, row: usize, col: usize, _: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        if let Modal::Keyboard(k) = &mut self.modal {
            let r = k.click(row, col);
            self.osk_result(r, cx);
        }
    }

    fn osk_result(&mut self, r: OskResult, cx: &mut Context<Self>) {
        let Modal::Keyboard(k) = &self.modal else {
            return;
        };
        let target = k.target.clone();
        let text = k.text.clone();
        if matches!(r, OskResult::Edited) {
            self.sfx(Sfx::Key);
        }
        if matches!(r, OskResult::Paste) {
            return self.paste(cx);
        }
        match (r, &target) {
            (OskResult::Edited, TextTarget::Search) => self.set_query(text),
            (OskResult::Edited, _) => self.caret_epoch = Instant::now(),
            (OskResult::Done, TextTarget::Search) => {
                self.set_modal(Modal::None);
                self.finish_search();
            }
            (OskResult::Cancel, TextTarget::Search) => {
                self.set_modal(Modal::None);
                self.clear_search();
            }
            (OskResult::Cancel, TextTarget::IgnoredProgram) => self.open_ignored_programs_menu(),
            (OskResult::Cancel, _) => {
                self.set_modal(Modal::None);
                // Back to the emulator's menu the field was opened from.
                if let Some(id) = target.emulator() {
                    self.open_emulator_menu(id);
                }
            }
            (OskResult::Done, _) => {
                self.set_modal(Modal::None);
                self.apply_text(target, text);
            }
            (OskResult::Nothing | OskResult::Paste, _) => {}
        }
        cx.notify();
    }

    /// Pastes the clipboard's text into the field being typed in (Ctrl+V,
    /// or the keyboard's Paste key).
    fn paste(&mut self, cx: &mut Context<Self>) {
        let clip = cx.read_from_clipboard().and_then(|c| c.text());
        let secret = matches!(&self.modal, Modal::Keyboard(k) if k.target.is_secret());
        let Some(text) = clip
            .map(|t| osk::clean_paste(&t, secret))
            .filter(|t| !t.is_empty())
        else {
            self.sfx(Sfx::Error);
            return self.toast("Nothing to paste: the clipboard has no text", cx);
        };
        self.text_input(&text, cx);
    }

    /// Opens the keyboard for an API key. A key already copied (from the
    /// SteamGridDB or Steam website) is pasted in, ready to save.
    fn open_key_entry(&mut self, target: TextTarget, cx: &mut Context<Self>) {
        let copied = cx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .map(|t| osk::clean_paste(&t, true))
            .filter(|t| osk::looks_like_key(t));
        let pasted = copied.is_some();
        self.set_modal(Modal::Keyboard(Osk::new(
            target,
            copied.unwrap_or_default(),
        )));
        if pasted {
            let done = if self.input == InputMode::Gamepad {
                "≡ to save"
            } else {
                "Enter to save"
            };
            self.toast(format!("Key pasted from the clipboard · {done}"), cx);
        }
    }

    /// Text entered for a field other than search.
    fn apply_text(&mut self, target: TextTarget, text: String) {
        let text = text.trim().to_string();
        match target {
            TextTarget::Search => {}
            TextTarget::IgnoredProgram => self.add_ignored_program(&text),
            TextTarget::EmulatorArguments(ref id) => self.save_emulator_arguments(id, text),
            TextTarget::EmulatorFileTypes(ref id) => self.save_emulator_file_types(id, text),
            TextTarget::RomPlatform {
                ref emulator,
                ref path,
            } => self.add_rom_folder(emulator, path, text),
            TextTarget::SteamApiKey => {
                let wake = self.friends_wake.clone();
                self.db_task(move |db, _| async move {
                    db.set_setting(friends::SETTING_STEAM_API_KEY, &text)
                        .await?;
                    // Asks Steam now rather than at the next minute.
                    wake.notify_one();
                    Ok(Some(if text.is_empty() {
                        "Steam key removed".to_string()
                    } else {
                        "Steam key saved".to_string()
                    }))
                });
            }
            TextTarget::SgdbKey => {
                self.sgdb_key_set = !text.is_empty();
                let tx = self.tx.clone();
                self.db_task(move |db, cache| async move {
                    db.set_setting(crate::artwork::SETTING_SGDB_KEY, &text)
                        .await?;
                    if text.is_empty() {
                        return Ok(Some("SteamGridDB key removed".to_string()));
                    }
                    let s = crate::artwork::refresh(&db, &cache, true).await?;
                    let _ = tx.unbounded_send(UiEvent::ArtworkRewritten);
                    Ok(Some(format!(
                        "SteamGridDB key saved · {} covers from SteamGridDB",
                        s.from_sgdb
                    )))
                });
            }
            TextTarget::LaunchArgs(ref id) | TextTarget::WatchProcess(ref id) => {
                let Some(g) = self.stored(id).cloned() else {
                    return;
                };
                let is_args = matches!(target, TextTarget::LaunchArgs(_));
                if is_args {
                    if let Err(e) = moonglass_core::template::split_args(&text) {
                        self.toast =
                            Some((format!("Launch arguments not saved: {e}"), Instant::now()));
                        return;
                    }
                }
                let value = (!text.is_empty()).then_some(text);
                let (args, watch) = if is_args {
                    (value, g.watch_process.clone())
                } else {
                    (g.launch_args.clone(), value)
                };
                self.db_task(move |db, _| async move {
                    db.set_launch_options(
                        &g.id,
                        args.as_deref(),
                        g.working_dir.as_deref(),
                        watch.as_deref(),
                        g.track_by_folder,
                    )
                    .await?;
                    Ok(Some(format!("Saved for {}", g.title)))
                });
            }
        }
    }

    fn open_browser(&mut self, purpose: Purpose) {
        self.set_modal(Modal::Browser(Browser::new(purpose)));
        self.load_dir(None);
    }

    fn load_dir(&mut self, dir: Option<PathBuf>) {
        let Modal::Browser(b) = &mut self.modal else {
            return;
        };
        b.loading = true;
        self.browser_generation += 1;
        let generation = self.browser_generation;
        let purpose = b.purpose.clone();
        let tx = self.tx.clone();
        self.backend.rt.spawn(async move {
            let d = dir.clone();
            let result =
                tokio::task::spawn_blocking(move || browser::read_entries(&purpose, d.as_deref()))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
            let _ = tx.unbounded_send(UiEvent::Dir {
                generation,
                dir,
                result,
            });
        });
    }

    fn browser_click(&mut self, i: usize, _: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        if let Some(b) = self.browser_mut() {
            let r = b.click(i);
            self.browser_result(r, cx);
        }
        cx.notify();
    }

    fn browser_result(&mut self, r: BrowserResult, cx: &mut Context<Self>) {
        match r {
            BrowserResult::Nothing => {}
            BrowserResult::Close => self.close_modal(cx),
            BrowserResult::Open(dir) => self.load_dir(dir),
            BrowserResult::Picked(path) => {
                let Modal::Browser(b) = &self.modal else {
                    return;
                };
                let purpose = b.purpose.clone();
                self.set_modal(Modal::None);
                self.picked(purpose, path);
            }
        }
        cx.notify();
    }

    fn picked(&mut self, purpose: Purpose, path: PathBuf) {
        match purpose {
            Purpose::AddExecutable => self.add_executable(path),
            Purpose::Artwork(id) => {
                let Some(g) = self.stored(&id).cloned() else {
                    return;
                };
                self.db_task(move |db, cache| async move {
                    crate::artwork::set_override(&db, &cache, &g, &path).await?;
                    Ok(Some(format!("New artwork for {}", g.title)))
                });
            }
            Purpose::EmulatorProgram { preset, emulator } => {
                self.picked_emulator_program(preset, emulator, path)
            }
            Purpose::RomFolder(emulator) => self.picked_rom_folder(emulator, path),
            Purpose::MusicFolder => self.set_music_folder(Some(path)),
            Purpose::SteamFolder => {
                if path.join("steamapps").is_dir() {
                    self.set_steam_folder(Some(path));
                } else {
                    self.toast = Some((
                        "That is not a Steam folder: it has no steamapps folder".into(),
                        Instant::now(),
                    ));
                }
            }
            Purpose::WorkingDir(id) => {
                let Some(g) = self.stored(&id).cloned() else {
                    return;
                };
                self.db_task(move |db, _| async move {
                    let dir = path.to_string_lossy().into_owned();
                    db.set_launch_options(
                        &g.id,
                        g.launch_args.as_deref(),
                        Some(&dir),
                        g.watch_process.as_deref(),
                        g.track_by_folder,
                    )
                    .await?;
                    Ok(Some(format!("Working directory set for {}", g.title)))
                });
            }
        }
    }

    /// Adds a standalone executable as a game.
    fn add_executable(&self, path: PathBuf) {
        self.db_task(move |db, cache| async move {
            let title = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let normalized = moonglass_platform::normalize_path(&path);
            db.add_executable(&normalized, &path.to_string_lossy(), &title, now_unix())
                .await?;
            let _ = crate::artwork::refresh(&db, &cache, false).await;
            Ok(Some(format!("Added {title}")))
        });
    }

    /// Files dropped on the window (spec 2, Standalone Executables):
    /// programs are added as games.
    fn dropped(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        if self.session.is_some() || !matches!(self.modal, Modal::None) {
            return;
        }
        let (programs, others): (Vec<_>, Vec<_>) = paths
            .iter()
            .cloned()
            .partition(|p| moonglass_platform::is_launchable(p));
        for p in programs {
            self.add_executable(p);
        }
        if let Some(other) = others.first() {
            let name = other
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let what = if cfg!(windows) {
                "a program (.exe)"
            } else {
                "an executable file"
            };
            self.toast(
                format!("{name} is not {what}; only programs can be added"),
                cx,
            );
        }
    }

    fn open_options(&mut self) {
        let Some(id) = self.current().map(|g| g.id.clone()) else {
            return;
        };
        if let Some(g) = self.stored(&id).cloned() {
            let joinable: Vec<Friend> = self
                .friends
                .playing(&g)
                .iter()
                .filter(|f| f.lobby.is_some())
                .cloned()
                .collect();
            self.set_modal(Modal::Options(Box::new(OptionsMenu::new(g, joinable))));
        }
    }

    fn options_click(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        let Modal::Options(m) = &mut self.modal else {
            return;
        };
        m.selected = i;
        if let Some(o) = m.items.get(i).copied() {
            self.run_option(o, window, cx);
        }
        cx.notify();
    }

    fn run_option(&mut self, o: Opt, window: &mut Window, cx: &mut Context<Self>) {
        let Modal::Options(m) = &mut self.modal else {
            return;
        };
        let g = m.game.clone();
        match o {
            Opt::Play => {
                self.set_modal(Modal::None);
                self.play(window, cx);
            }
            Opt::Join(i) => {
                let join = m.joinable.get(i).and_then(|f| {
                    Some(SteamJoin {
                        lobby: f.lobby.clone()?,
                        friend: f.steam_id.clone(),
                    })
                });
                self.set_modal(Modal::None);
                if join.is_some() {
                    self.start_game(join, window, cx);
                }
            }
            Opt::Favorite => {
                let fav = !g.is_favorite;
                self.db_task(move |db, _| async move {
                    db.set_favorite(&g.id, fav).await?;
                    Ok(None)
                });
            }
            Opt::Hide => {
                let hide = !g.is_hidden;
                self.set_modal(Modal::None);
                self.db_task(move |db, _| async move {
                    db.set_hidden(&g.id, hide).await?;
                    Ok(Some(if hide {
                        format!("{} hidden · Settings → Library shows hidden games", g.title)
                    } else {
                        format!("{} is back in the library", g.title)
                    }))
                });
            }
            Opt::ChangeArt => self.open_browser(Purpose::Artwork(g.id)),
            Opt::ResetArt => {
                self.set_modal(Modal::None);
                let tx = self.tx.clone();
                self.db_task(move |db, cache| async move {
                    db.unlock_artwork(&g.id).await?;
                    crate::artwork::refresh(&db, &cache, false).await?;
                    let _ = tx.unbounded_send(UiEvent::ArtworkRewritten);
                    Ok(Some(format!("Automatic artwork for {}", g.title)))
                });
            }
            Opt::LaunchArgs => {
                let text = g.launch_args.clone().unwrap_or_default();
                self.set_modal(Modal::Keyboard(Osk::new(
                    TextTarget::LaunchArgs(g.id),
                    text,
                )));
            }
            Opt::WatchProcess => {
                let text = g.watch_process.clone().unwrap_or_default();
                self.set_modal(Modal::Keyboard(Osk::new(
                    TextTarget::WatchProcess(g.id),
                    text,
                )));
            }
            Opt::WorkingDir => self.open_browser(Purpose::WorkingDir(g.id)),
            Opt::TrackByFolder => {
                self.db_task(move |db, _| async move {
                    db.set_launch_options(
                        &g.id,
                        g.launch_args.as_deref(),
                        g.working_dir.as_deref(),
                        g.watch_process.as_deref(),
                        !g.track_by_folder,
                    )
                    .await?;
                    Ok(None)
                });
            }
            Opt::NotAGame => {
                if !m.confirm_remove {
                    m.confirm_remove = true;
                } else if let Some(app) = g.source_id.as_deref().and_then(|a| a.parse().ok()) {
                    self.set_modal(Modal::None);
                    self.set_steam_ignored(app, true, cx);
                }
            }
            Opt::Remove => {
                if !m.confirm_remove {
                    m.confirm_remove = true;
                } else {
                    self.set_modal(Modal::None);
                    self.db_task(move |db, _| async move {
                        db.remove_game(&g.id).await?;
                        Ok(Some(format!("Removed {}", g.title)))
                    });
                }
            }
        }
        cx.notify();
    }

    // ------------------------------------------------- Steam folder, apps

    fn open_steam_folder_menu(&mut self) {
        let mut rows = vec![menu::MenuRow::new(
            "Choose the Steam folder…",
            menu::MenuAction::ChooseSteamFolder,
        )];
        if self.steam_root_manual.is_some() {
            rows.push(menu::MenuRow::new(
                "Find it automatically",
                menu::MenuAction::AutoSteamFolder,
            ));
        }
        self.set_modal(Modal::Menu(Menu {
            title: "Steam folder".into(),
            note: Some(
                "Moonglass finds Steam by itself. Choose its folder only if your games are missing."
                    .into(),
            ),
            rows,
            selected: 0,
            scroll: Default::default(),
            armed: false,
            emulator: None,
            steam_accounts: false,
        }));
    }

    /// `None` goes back to finding Steam automatically. Rescans.
    pub(super) fn set_steam_folder(&mut self, path: Option<PathBuf>) {
        self.set_modal(Modal::None);
        self.steam_root_manual = path.as_ref().map(|p| p.to_string_lossy().into_owned());
        // Empty means "find it automatically".
        let value = self.steam_root_manual.clone().unwrap_or_default();
        self.toast = Some(("Rescanning…".into(), Instant::now()));
        let watch = self.watch_wake.clone();
        self.db_task(move |db, cache| async move {
            db.set_setting(crate::library::SETTING_STEAM_ROOT, &value)
                .await?;
            watch.notify_one();
            let s = crate::library::scan_all(&db, now_unix()).await?;
            crate::artwork::refresh(&db, &cache, false).await?;
            Ok(Some(s.lines.join(" · ")))
        });
    }

    fn open_steam_ignored_menu(&mut self, cx: &mut Context<Self>) {
        if self.steam_ignored.is_empty() {
            return self.toast(
                "None yet: choose \"Not a game\" in a Steam app's Options",
                cx,
            );
        }
        let title_of = |app: u32| {
            let id = moonglass_core::GameId::steam(&app.to_string());
            self.games
                .iter()
                .find(|g| g.id == id)
                .map_or_else(|| format!("App {app}"), |g| g.title.clone())
        };
        let rows = self
            .steam_ignored
            .iter()
            .map(|&app| {
                menu::MenuRow::new(
                    format!("{}  ·  count as a game again", title_of(app)),
                    menu::MenuAction::UnignoreSteamApp(app),
                )
            })
            .collect();
        self.set_modal(Modal::Menu(Menu {
            title: "Steam apps that are not games".into(),
            note: Some("Left out of the library. Choose one to list it again.".into()),
            rows,
            selected: 0,
            scroll: Default::default(),
            armed: false,
            emulator: None,
            steam_accounts: false,
        }));
    }

    /// Marks a Steam app as not a game (`ignore`), or as a game again, and
    /// rescans.
    fn set_steam_ignored(&mut self, app: u32, ignore: bool, cx: &mut Context<Self>) {
        self.steam_ignored.retain(|&a| a != app);
        if ignore {
            self.steam_ignored.push(app);
        }
        if matches!(self.modal, Modal::Menu(_)) {
            self.set_modal(Modal::None);
        }
        let list = self.steam_ignored.clone();
        self.toast(
            if ignore {
                "Left out of the library"
            } else {
                "Listed again"
            },
            cx,
        );
        self.db_task(move |db, _| async move {
            db.set_setting(crate::library::SETTING_STEAM_DENY, &list)
                .await?;
            crate::library::scan_all(&db, now_unix()).await?;
            Ok(None)
        });
    }

    // ------------------------------------- programs that are not the game

    fn open_ignored_programs_menu(&mut self) {
        let mut rows = vec![menu::MenuRow::new(
            "Add a program…",
            menu::MenuAction::AddIgnoredProgram,
        )];
        rows.extend(self.ignored_programs.iter().map(|p| {
            menu::MenuRow::danger(
                format!("Remove {p}"),
                menu::MenuAction::RemoveIgnoredProgram(p.clone()),
            )
        }));
        self.set_modal(Modal::Menu(Menu {
            title: "Programs that are not the game".into(),
            note: Some(
                "For a helper that keeps running after a game closes, so Moonglass thinks you're still playing. Crash reporters and installers are left out already."
                    .into(),
            ),
            rows,
            selected: 0,
            scroll: Default::default(),
            armed: false,
            emulator: None,
            steam_accounts: false,
        }));
    }

    fn add_ignored_program(&mut self, text: &str) {
        if let Some(name) = launch::program_name(text) {
            let known = ProcessWatcher::ignored_by_default(&name)
                || self
                    .ignored_programs
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&name));
            if known {
                self.toast = Some((format!("{name} is already left out"), Instant::now()));
            } else {
                self.ignored_programs.push(name);
                return self.save_ignored_programs();
            }
        }
        self.open_ignored_programs_menu();
    }

    /// Stores the list and shows it again. Applies from the next launch.
    pub(super) fn save_ignored_programs(&mut self) {
        let list = self.ignored_programs.clone();
        self.db_task(move |db, _| async move {
            db.set_setting(launch::SETTING_IGNORED_PROGRAMS, &list)
                .await?;
            Ok(None)
        });
        self.open_ignored_programs_menu();
    }

    // ----------------------------------------------------------- settings

    fn open_settings(&mut self) {
        self.search_focused = false;
        self.start_at_login = moonglass_platform::start_at_login().unwrap_or(false);
        self.sfx(Sfx::Open);
        self.screen = Screen::Settings(SettingsState::new(self.emulators.len(), &self.prefs));
    }

    fn close_settings(&mut self, cx: &mut Context<Self>) {
        if let Screen::Settings(st) = std::mem::replace(&mut self.screen, Screen::Home) {
            self.sfx(Sfx::Close);
            self.settings_leaving = Some(st);
        }
        cx.notify();
    }

    fn settings_info(&self) -> SettingsInfo {
        let installed = self.games.iter().filter(|g| g.is_installed);
        SettingsInfo {
            games: installed.clone().count(),
            hidden: installed.filter(|g| g.is_hidden).count(),
            sgdb_key_set: self.sgdb_key_set,
            steam_key_set: self.friends_status != friends::Status::Off,
            steam_folder: match (&self.steam_root_manual, moonglass_platform::steam_root()) {
                (Some(p), _) => format!("{p} · change…"),
                (None, Some(p)) => format!("Found: {} · change…", p.display()),
                (None, None) => "Not found · choose…".into(),
            },
            steam_ignored: match self.steam_ignored.len() {
                0 => "None · use a game's Options to add one".into(),
                1 => "1 app · show…".into(),
                n => format!("{n} apps · show…"),
            },
            ignored_programs: match self.ignored_programs.len() {
                0 => "Add…".into(),
                1 => "1 added · change…".into(),
                n => format!("{n} added · change…"),
            },
            steam_account: match (&self.steam_switching, self.steam.active_account()) {
                (Some(to), _) => format!("Switching to {to}…"),
                (None, Some(a)) if self.steam.can_switch() => {
                    format!("{} · change…", a.persona_name)
                }
                (None, Some(a)) => a.persona_name.clone(),
                (None, None) if self.steam.accounts.is_empty() => "Not found".into(),
                (None, None) => "Not signed in · choose…".into(),
            },
            friends: self.friends_status.text(),
            start_at_login: self.start_at_login,
            emulators: self
                .emulators
                .iter()
                .map(|e| (e.emulator.name.clone(), e.summary()))
                .collect(),
            family: self.controller.family,
            keyboard_hotkey: self.hotkey.availability().keyboard,
            stores: prefs::STORES
                .into_iter()
                .map(|s| (s, self.store_game_count(s), self.stores_found.contains(&s)))
                .collect(),
            logs: self.backend.paths.log_dir.display().to_string(),
            music: self.music_summary(),
            update: self.update.text(),
        }
    }

    fn settings_nav(&mut self, a: NavAction, cx: &mut Context<Self>) {
        let Screen::Settings(st) = &mut self.screen else {
            return;
        };
        let before = (st.section, st.item, st.in_sections);
        let cmd = st.nav(a, &mut self.prefs);
        let in_sections = st.in_sections;
        let moved = before != (st.section, st.item, in_sections);
        if moved && matches!(cmd, SettingsCmd::None) {
            self.sfx(if before.2 && !in_sections {
                Sfx::Confirm
            } else if !before.2 && in_sections {
                Sfx::Back
            } else {
                Sfx::Move
            });
        }
        self.settings_cmd(cmd, cx);
    }

    fn settings_click_item(&mut self, i: usize, _: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        let Screen::Settings(st) = &mut self.screen else {
            return;
        };
        let cmd = st.click_item(i, &mut self.prefs);
        self.settings_cmd(cmd, cx);
        cx.notify();
    }

    fn settings_click_section(&mut self, s: usize, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        if let Screen::Settings(st) = &mut self.screen {
            if st.section != s {
                self.sfx_pending = Some(Sfx::Move);
            }
            st.click_section(s);
        }
        cx.notify();
    }

    fn settings_cmd(&mut self, cmd: SettingsCmd, cx: &mut Context<Self>) {
        match cmd {
            SettingsCmd::None => {}
            SettingsCmd::PrefsChanged | SettingsCmd::ToggleStartAtLogin => self.sfx(Sfx::Toggle),
            SettingsCmd::Run(_) => self.sfx(Sfx::Confirm),
            SettingsCmd::Close => {}
        }
        match cmd {
            SettingsCmd::None => {}
            SettingsCmd::Close => self.close_settings(cx),
            SettingsCmd::PrefsChanged => {
                self.apply_prefs();
                self.save_prefs();
            }
            SettingsCmd::ToggleStartAtLogin => {
                let want = !self.start_at_login;
                match moonglass_platform::set_start_at_login(want) {
                    Ok(()) => self.start_at_login = want,
                    Err(e) => self.toast(format!("Couldn't change start at login: {e}"), cx),
                }
            }
            SettingsCmd::Run(item) => match item {
                Item::AddGame => self.open_browser(Purpose::AddExecutable),
                Item::SteamAccount => self.open_steam_accounts(cx),
                Item::SteamFolder => self.open_steam_folder_menu(),
                Item::SteamIgnored => self.open_steam_ignored_menu(cx),
                Item::IgnoredPrograms => self.open_ignored_programs_menu(),
                Item::RunSetup => {
                    if let Screen::Settings(st) = std::mem::replace(&mut self.screen, Screen::Home)
                    {
                        self.settings_leaving = Some(st);
                    }
                    self.open_setup();
                }
                Item::SteamKey => self.open_key_entry(TextTarget::SteamApiKey, cx),
                Item::SgdbKey => self.open_key_entry(TextTarget::SgdbKey, cx),
                Item::Music => self.open_music_menu(),
                Item::Rescan => {
                    self.toast("Rescanning…", cx);
                    self.db_task(|db, cache| async move {
                        let s = crate::library::scan_all(&db, now_unix()).await?;
                        crate::artwork::refresh(&db, &cache, false).await?;
                        Ok(Some(s.lines.join(" · ")))
                    });
                }
                Item::Exit => cx.quit(),
                Item::Updates => self.update_action(cx),
                Item::WhatsNew => self.open_whats_new("What's new", changelog::all(), cx),
                Item::AddEmulator => self.open_preset_menu(),
                Item::Emulator(i) => {
                    if let Some(id) = self.emulators.get(i).map(|e| e.emulator.id.clone()) {
                        self.open_emulator_menu(&id);
                    }
                }
                Item::RefreshArt => {
                    self.toast("Refreshing artwork…", cx);
                    let tx = self.tx.clone();
                    self.db_task(|db, cache| async move {
                        let s = crate::artwork::refresh(&db, &cache, true).await?;
                        let _ = tx.unbounded_send(UiEvent::ArtworkRewritten);
                        Ok(Some(s.to_string()))
                    });
                }
                _ => {}
            },
        }
        cx.notify();
    }

    // ------------------------------------------------------------ updates

    /// What the Updates row does next: check, install, or restart.
    fn update_action(&mut self, cx: &mut Context<Self>) {
        match self.update.clone() {
            UpdateState::Checking | UpdateState::Downloading(..) => {}
            UpdateState::Available(release) => self.install_update(release, cx),
            UpdateState::Installed(_) => self.restart_after_update(cx),
            UpdateState::Idle
            | UpdateState::UpToDate
            | UpdateState::NoReleases
            | UpdateState::Failed(_) => {
                self.update = UpdateState::Checking;
                self.check_for_update(true, Duration::ZERO);
            }
        }
        cx.notify();
    }

    /// Asks GitHub for the latest release after `delay`. `announce`: the
    /// player asked, so every outcome is told in a toast.
    fn check_for_update(&self, announce: bool, delay: Duration) {
        let tx = self.tx.clone();
        self.backend.rt.spawn(async move {
            tokio::time::sleep(delay).await;
            let state = match update::check().await {
                Ok(update::Check::UpToDate) => UpdateState::UpToDate,
                Ok(update::Check::NoReleases) => UpdateState::NoReleases,
                Ok(update::Check::Available(r)) => UpdateState::Available(r),
                Err(e) => {
                    tracing::warn!("update check failed: {e:#}");
                    UpdateState::Failed(format!("Couldn't check for updates: {e}"))
                }
            };
            let _ = tx.unbounded_send(UiEvent::Update { state, announce });
        });
    }

    fn install_update(&mut self, release: update::Release, cx: &mut Context<Self>) {
        self.update = UpdateState::Downloading(release.clone(), 0.0);
        self.toast(format!("Downloading Moonglass {}…", release.version), cx);
        let tx = self.tx.clone();
        self.backend.rt.spawn(async move {
            let progress = {
                let tx = tx.clone();
                let release = release.clone();
                move |f: f32| {
                    let _ = tx.unbounded_send(UiEvent::Update {
                        state: UpdateState::Downloading(release.clone(), f),
                        announce: false,
                    });
                }
            };
            let state = match update::install(&release, progress).await {
                Ok(()) => UpdateState::Installed(release.version.clone()),
                Err(e) => {
                    tracing::error!("update failed: {e:#}");
                    UpdateState::Failed(format!("Couldn't install the update: {e}"))
                }
            };
            let _ = tx.unbounded_send(UiEvent::Update {
                state,
                announce: true,
            });
        });
    }

    /// Starts the new version and exits.
    fn restart_after_update(&mut self, cx: &mut Context<Self>) {
        if self.session.is_some() {
            return self.toast("Close the game first, then restart", cx);
        }
        match update::restart() {
            Ok(()) => cx.quit(),
            Err(e) => self.toast(format!("Couldn't restart: {e}. Start Moonglass again"), cx),
        }
    }

    /// Notes that this version runs with this library. When that is news (an
    /// update, not a first start), its changes are shown once the home
    /// screen is up ([`Self::show_news`]).
    fn version_started(&mut self, last: Option<&str>, first_run: bool) {
        if !first_run {
            self.news = changelog::news(changelog::all(), last, update::CURRENT);
        }
        if self.news.is_empty() && last != Some(update::CURRENT) {
            self.save_version();
        }
    }

    fn save_version(&self) {
        let db = self.backend.db.clone();
        self.backend.rt.spawn(async move {
            if let Err(e) = db
                .set_setting(changelog::SETTING_LAST_VERSION, &update::CURRENT)
                .await
            {
                tracing::error!(error = %e, "saving the version");
            }
        });
    }

    /// Shows the changes of an update as soon as nothing else is on screen.
    /// Only then do they count as shown: quitting before that shows them at
    /// the next start.
    fn show_news(&mut self, cx: &mut Context<Self>) {
        if self.news.is_empty() || !self.drawn || self.intro_start.is_some() || !self.is_home_idle()
        {
            return;
        }
        let entries = std::mem::take(&mut self.news);
        self.open_whats_new(
            format!("Updated to Moonglass {}", update::CURRENT),
            entries,
            cx,
        );
        self.save_version();
    }

    fn open_whats_new(
        &mut self,
        title: impl Into<String>,
        entries: Vec<changelog::Entry>,
        cx: &mut Context<Self>,
    ) {
        self.set_modal(Modal::WhatsNew(WhatsNew::new(title, entries)));
        // Whether there is more to scroll to is known once it was drawn.
        self.repaint_after(Duration::from_millis(50), cx);
        cx.notify();
    }

    // ------------------------------------------------------------- launch

    fn play(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_game(None, window, cx);
    }

    /// Starts the focused game, or joins a friend in it. With several Steam
    /// accounts, a Steam game first asks who is playing; joining does not:
    /// the friends are those of the signed-in account.
    fn start_game(&mut self, join: Option<SteamJoin>, window: &mut Window, cx: &mut Context<Self>) {
        // One game at a time: a second launch would orphan the first.
        if self.session.is_some() || !self.lifecycle.accepts_navigation() {
            return;
        }
        let Some(game) = self.current().cloned() else {
            return;
        };
        // A borrowed game whose owner is playing it: say so once, and let a
        // second press go ahead (the family may have another copy).
        if let Some(owner) = self.friends.in_use_by(&game) {
            if self.play_anyway.as_ref() != Some(&game.id) {
                let msg = format!(
                    "{} is playing {} on their copy · press again to start anyway",
                    owner.name, game.title
                );
                self.play_anyway = Some(game.id.clone());
                self.toast(msg, cx);
                return;
            }
        }
        self.play_anyway = None;
        if game.source == Source::Steam {
            if let Some(name) = &self.steam_switching {
                let msg = format!("Steam is still switching to {name}. Try again in a moment");
                return self.toast(msg, cx);
            }
            if join.is_none() && self.prefs.ask_steam_account && self.steam.can_switch() {
                return self.ask_who(game);
            }
        }
        self.launch_game(game, join, window, cx);
    }

    fn launch_game(
        &mut self,
        game: Game,
        join: Option<SteamJoin>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.is_some() || !self.lifecycle.accepts_navigation() {
            return;
        }
        self.search_focused = false;
        self.sfx(Sfx::Launch);
        let origin = Instant::now();
        let effects = self.lifecycle.launch(Duration::ZERO);
        let running = Arc::new(Mutex::new(None::<Running>));
        let stop_polling = Arc::new(AtomicBool::new(false));
        let stop_request = Arc::new(AtomicU8::new(STOP_NONE));
        let pids = Arc::new(Mutex::new(Vec::new()));
        self.last_session_id += 1;
        let session = self.last_session_id;
        self.session = Some(Session {
            id: session,
            game: game.clone(),
            stop_polling: stop_polling.clone(),
            stop_request: stop_request.clone(),
            origin,
            running_since: None,
            pids: pids.clone(),
            hand_over: false,
        });
        self.restore_armed.store(true, Ordering::Relaxed);
        self.hotkey.set_armed(true);
        for e in effects {
            self.apply(e, window, cx);
        }

        let db = self.backend.db.clone();
        let tx = self.tx.clone();
        let ignored = self.ignored_programs.clone();
        self.backend.rt.spawn(async move {
            match launch::start(&db, &game, join.as_ref()).await {
                Ok(r) => *running.lock().unwrap() = Some(r),
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::LaunchFailed {
                        session,
                        message: format!("Couldn't start {}: {e:#}", game.title),
                    });
                    return;
                }
            }
            poll_game(
                session,
                &game,
                &running,
                &stop_polling,
                &stop_request,
                &pids,
                &ignored,
                &tx,
            )
            .await;
        });
    }

    fn apply(&mut self, e: Effect, window: &mut Window, cx: &mut Context<Self>) {
        match e {
            Effect::ShowLaunching => {
                self.overlay = Overlay::Launching {
                    still_waiting: false,
                };
            }
            Effect::ShowStillWaiting => {
                self.overlay = Overlay::Launching {
                    still_waiting: true,
                };
            }
            Effect::EnterRunning => {
                if let Some(s) = &mut self.session {
                    s.running_since = Some(Instant::now());
                }
                // Visible whenever the user comes back to Moonglass.
                self.overlay = Overlay::Playing {
                    stop: StopState::Idle,
                    menu: QuickMenu::default(),
                };
                // Moonglass is not minimized: that would show the desktop
                // and every other open window while the game is still
                // opening its own. The game comes in front of it instead.
                self.hand_over_to_game(window, cx);
                // Nothing is drawn while the game runs: keep only the
                // images of the last moments (the backdrop).
                self.release_images(Duration::from_secs(1), window, cx);
            }
            Effect::LaunchAbandoned { reason } => {
                let title = self.session_title();
                self.end_session();
                self.overlay = match reason {
                    AbandonReason::Cancelled => Overlay::None,
                    AbandonReason::TimedOut => Overlay::Message(format!("{title} didn't start.")),
                };
            }
            Effect::GameEnded { session } => {
                let game = self.session.as_ref().map(|s| s.game.clone());
                self.end_session();
                self.overlay = Overlay::None;
                // Before taking focus back: only a launcher window that is
                // in front is sent to the tray.
                if let Some(game) = &game {
                    self.dismiss_launcher(game);
                }
                self.regain_focus(window, cx);
                if let Some(game) = game {
                    let mins = session.as_secs() / 60;
                    if mins > 0 {
                        self.toast = Some((
                            format!("Played {} for {mins} min", game.title),
                            Instant::now(),
                        ));
                    }
                    self.finish_game(game, session);
                }
            }
        }
        cx.notify();
    }

    /// A game started by Moonglass usually comes in front by itself. One
    /// started through its store (Steam, Epic, GOG, Battle.net, Microsoft
    /// Store) may not be
    /// allowed to: Windows keeps the foreground with Moonglass and only
    /// flashes the game's taskbar button. While Moonglass is still in
    /// front, this looks for the game's window a few times a second and
    /// hands the foreground to it. It stops once anything else is in front,
    /// after a minute, or when the restore hotkey brings Moonglass back.
    fn hand_over_to_game(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = &mut self.session else { return };
        s.hand_over = true;
        let id = s.id;
        cx.spawn_in(window, async move |this, cx| {
            let until = Instant::now() + Duration::from_secs(60);
            while Instant::now() < until {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let more = this.update_in(cx, |view, window, _| {
                    let Some(s) = view.session.as_mut().filter(|s| s.id == id && s.hand_over)
                    else {
                        return false;
                    };
                    if !window.is_window_active() {
                        s.hand_over = false;
                        return false;
                    }
                    let pids = s.pids.lock().unwrap().clone();
                    if moonglass_platform::window::show_game(&pids) {
                        s.hand_over = false;
                        return false;
                    }
                    true
                });
                if !matches!(more, Ok(true)) {
                    return;
                }
            }
            let _ = this.update(cx, |view, _| {
                if let Some(s) = view.session.as_mut().filter(|s| s.id == id) {
                    s.hand_over = false;
                }
            });
        })
        .detach();
    }

    fn session_title(&self) -> String {
        self.session
            .as_ref()
            .map(|s| s.game.title.clone())
            .unwrap_or_default()
    }

    fn regain_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        match moonglass_platform::window::regain_focus(raw_window(window)) {
            FocusResult::Focused => {}
            FocusResult::UseToolkit => {
                // An activation request, which the desktop may decline
                // (Wayland): look again once it has had time to act.
                window.activate_window();
                cx.spawn_in(window, async move |_, cx| {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    let _ = cx.update(|window, _| {
                        if !window.is_window_active() {
                            Self::focus_failed(window);
                        }
                    });
                })
                .detach();
            }
            FocusResult::NotFocused => Self::focus_failed(window),
        }
        window.focus(&self.focus);
    }

    /// Spec 5.3: focus could not be taken back. Say how to return.
    fn focus_failed(window: &Window) {
        tracing::warn!("could not regain focus; showing a notification");
        moonglass_platform::window::notify(
            raw_window(window),
            "Moonglass is ready",
            "It could not come to the front by itself. Switch to it from the taskbar or with Alt + Tab.",
        );
    }

    /// Spec 5.3: after a Steam, Epic, GOG or Battle.net game, a client window left in front
    /// goes to the tray (unless turned off in Settings).
    fn dismiss_launcher(&self, game: &Game) {
        if !self.prefs.dismiss_launcher_window {
            return;
        }
        let launcher = match game.source {
            Source::Steam => moonglass_platform::Launcher::Steam,
            Source::Epic => moonglass_platform::Launcher::Epic,
            Source::Gog => moonglass_platform::Launcher::Gog,
            Source::BattleNet => moonglass_platform::Launcher::BattleNet,
            Source::MsStore | Source::Exe | Source::Rom => return,
        };
        let closed = moonglass_platform::window::dismiss_launcher_window(launcher);
        tracing::debug!(?launcher, closed, "launcher window dismissal");
    }

    fn finish_game(&self, game: Game, session: Duration) {
        self.db_task(move |db, cache| async move {
            db.record_session(&game.id, now_unix(), session.as_secs() as i64)
                .await?;
            let _ = crate::library::scan_all(&db, now_unix()).await;
            let _ = crate::artwork::refresh(&db, &cache, false).await;
            Ok(None)
        });
    }

    fn end_session(&mut self) {
        if let Some(s) = self.session.take() {
            s.stop_polling.store(true, Ordering::Relaxed);
        }
        self.restore_armed.store(false, Ordering::Relaxed);
        self.hotkey.set_armed(false);
    }

    /// Development: the Quick Menu over the first game, with no game
    /// running (Stop does nothing). `MOONGLASS_DEV_PIDS` (comma-separated)
    /// stands in for the game's processes, for the volume row.
    fn dev_quick_menu(&mut self) {
        let Some(game) = self.games.first().cloned() else {
            return;
        };
        self.session = Some(Session {
            id: u64::MAX,
            game,
            stop_polling: Arc::new(AtomicBool::new(true)),
            stop_request: Arc::new(AtomicU8::new(STOP_NONE)),
            origin: Instant::now(),
            running_since: Some(Instant::now()),
            pids: Arc::new(Mutex::new(
                std::env::var("MOONGLASS_DEV_PIDS")
                    .unwrap_or_default()
                    .split(',')
                    .filter_map(|p| p.trim().parse().ok())
                    .collect(),
            )),
            hand_over: false,
        });
        self.overlay = Overlay::Playing {
            stop: StopState::Idle,
            menu: QuickMenu::default(),
        };
        self.quick_opened();
    }

    /// Restore hotkey: bring Moonglass forward over the game, on the
    /// Quick Menu.
    fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = &mut self.session {
            // The player wants Moonglass: stop handing over to the game.
            s.hand_over = false;
        }
        if self.session.is_some() && self.lifecycle.restore_hotkey_armed() {
            self.quick_opened();
            self.regain_focus(window, cx);
            cx.notify();
        }
    }

    fn overlay_nav(&mut self, a: NavAction, window: &mut Window, cx: &mut Context<Self>) {
        match (&self.overlay, a) {
            // Steam finishes changing account by itself; only the game is
            // called off.
            (Overlay::SigningIn { .. }, NavAction::Back) => {
                self.steam_switch_cancel.store(true, Ordering::Relaxed);
                self.sign_in_to_play = None;
                self.overlay = Overlay::None;
            }
            (Overlay::Launching { .. }, NavAction::Back) => {
                for e in self.lifecycle.cancel() {
                    self.apply(e, window, cx);
                }
            }
            (Overlay::Playing { .. }, _) => self.quick_nav(a, window, cx),
            (Overlay::Message(_), _) => self.overlay = Overlay::None,
            _ => {}
        }
        cx.notify();
    }

    /// Stop: first a polite close request (the game can save), then, if it
    /// is still running after a few seconds, a forced stop.
    fn press_stop(&mut self, cx: &mut Context<Self>) {
        let Overlay::Playing { stop, .. } = &mut self.overlay else {
            return;
        };
        let Some(s) = &self.session else { return };
        match *stop {
            StopState::Idle => {
                s.stop_request.store(STOP_POLITE, Ordering::Relaxed);
                *stop = StopState::Requested(Instant::now());
            }
            StopState::CanForce => {
                s.stop_request.store(STOP_FORCE, Ordering::Relaxed);
                *stop = StopState::Forcing;
            }
            StopState::Requested(_) | StopState::Forcing => {}
        }
        cx.notify();
    }

    fn overlay_click(&mut self, b: OverlayButton, window: &mut Window, cx: &mut Context<Self>) {
        self.set_input(InputMode::Mouse, cx);
        match b {
            OverlayButton::Cancel => self.overlay_nav(NavAction::Back, window, cx),
            OverlayButton::Quick(item) => self.quick_activate(item, window, cx),
            OverlayButton::Volume(delta) => self.quick_volume(delta, cx),
            OverlayButton::Dismiss => {
                self.overlay = Overlay::None;
                cx.notify();
            }
        }
    }

    // ------------------------------------------------------------ drawing

    fn intro_t(&self) -> Option<f32> {
        let t = self.intro_start?.elapsed().as_secs_f32();
        (t < INTRO_SECS).then_some(t)
    }

    fn caret_on(&self) -> bool {
        (self.caret_epoch.elapsed().as_millis() / CARET_BLINK_MS).is_multiple_of(2)
    }

    /// Requests a repaint after `delay` (one outstanding at a time).
    fn repaint_after(&mut self, delay: Duration, cx: &mut Context<Self>) {
        if self.repaint_pending {
            return;
        }
        self.repaint_pending = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |view, cx| {
                view.repaint_pending = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Start of a frame: moves every animation forward by the time since the
    /// last one.
    fn advance_animation(&mut self) {
        let now = Instant::now();
        let dt = self
            .last_frame
            .map(|t| now.duration_since(t).as_secs_f32())
            .unwrap_or(0.0);
        self.last_frame = Some(now);
        self.spring.step(dt);
        let anims = self.anims.get_mut();
        anims.enabled = self.prefs.animate();
        anims.step(dt);
        if self.crossfade < 1.0 {
            self.crossfade = (self.crossfade + dt / CROSSFADE_SECS).min(1.0);
        }
        if self.intro_start.is_some() && self.intro_t().is_none() {
            self.intro_start = None;
        }
    }

    /// Moves the glow pulse forward while the window is focused, and holds
    /// it where it is otherwise.
    fn advance_pulse(&mut self, active: bool) {
        if !active {
            self.pulse_tick = None;
            return;
        }
        let now = Instant::now();
        if let Some(t) = self.pulse_tick {
            self.pulse_secs += now.duration_since(t).as_secs_f32().min(PULSE_MAX_STEP_SECS);
        }
        self.pulse_tick = Some(now);
    }

    /// End of a frame: asks for the next one while anything is still moving.
    fn schedule_next_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let home_idle =
            self.lifecycle.state() == State::Idle && matches!(self.overlay, Overlay::None);
        // Spec 5.3: the carousel does not animate while launching, and no
        // frames are drawn while a game runs. Overlays and panels settle in
        // a fraction of a second and then stop asking for frames.
        let carousel_moving = home_idle
            && (!self.spring.is_settled() || self.crossfade < 1.0 || self.intro_start.is_some());
        let moving =
            carousel_moving || self.anims.get_mut().is_moving() || self.quit_hold.is_some();
        // The pulse pauses while another window has the focus (which
        // includes Moonglass being minimized); refocusing resumes it.
        let pulsing = home_idle
            && window.is_window_active()
            && matches!(self.screen, Screen::Home)
            && self.prefs.animate()
            && self.prefs.glow_brightness() > 0.0
            && !self.order.is_empty();
        let caret = self.text_target_active() && window.is_window_active();
        if moving {
            window.request_animation_frame();
            return;
        }
        self.last_frame = None;
        if caret {
            let ms = CARET_BLINK_MS - self.caret_epoch.elapsed().as_millis() % CARET_BLINK_MS;
            self.repaint_after(Duration::from_millis(ms as u64 + 5), cx);
        } else if pulsing {
            self.repaint_after(PULSE_FRAME, cx);
        }
    }

    fn pulse(&self) -> f32 {
        if !self.prefs.animate() {
            return 0.5;
        }
        let t = self.pulse_secs;
        0.5 + 0.5 * (t * std::f32::consts::TAU / PULSE_PERIOD_SECS).sin()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayButton {
    Cancel,
    /// A Quick Menu row.
    Quick(QuickItem),
    /// The Quick Menu's volume arrows (-1 or +1).
    Volume(i8),
    Dismiss,
}

/// Polls the game once per second (spec 5.3) and carries out Stop requests.
#[allow(clippy::too_many_arguments)]
async fn poll_game(
    session: u64,
    game: &Game,
    running: &Mutex<Option<Running>>,
    stop_polling: &AtomicBool,
    stop_request: &AtomicU8,
    pids: &Mutex<Vec<u32>>,
    ignored: &[String],
    tx: &UnboundedSender<UiEvent>,
) {
    let mut watcher = ProcessWatcher::new(ignored);
    let mut done_request = STOP_NONE;
    let steam_app = (game.source == Source::Steam)
        .then(|| game.source_id.clone())
        .flatten();
    let mut last_signal: Option<(Option<bool>, bool)> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if stop_polling.load(Ordering::Relaxed) {
            break;
        }
        let req = stop_request.load(Ordering::Relaxed);
        let alive = {
            let mut guard = running.lock().unwrap();
            let Some(r) = guard.as_mut() else { break };
            // A game tracked as Moonglass's own child needs no process
            // list (spec 7: CPU while a game runs).
            if r.matcher.is_some() {
                watcher.refresh();
            }
            if req > done_request {
                done_request = req;
                if req == STOP_POLITE {
                    if let Some(c) = &r.child {
                        moonglass_platform::request_close_pids(&[c.pid()]);
                    }
                    if let Some(m) = &r.matcher {
                        watcher.request_close(m);
                    }
                    tracing::info!(game = %game.title, "asked the game to close");
                } else if req == STOP_FORCE {
                    if let Some(c) = r.child.as_mut() {
                        let _ = c.terminate();
                    }
                    if let Some(m) = &r.matcher {
                        watcher.force_stop(m);
                    }
                    tracing::info!(game = %game.title, "force-stopped the game");
                }
            }
            let child = r.child.as_mut().is_some_and(|c| c.is_playing(&watcher));
            let mut seen = r
                .matcher
                .as_ref()
                .map_or_else(Vec::new, |m| watcher.matching_pids(m));
            let matched = !seen.is_empty();
            if child {
                seen.extend(r.child.as_ref().map(TrackedChild::pid));
            }
            *pids.lock().unwrap() = seen;
            // Spec 5.3: record Steam's own running flag next to process
            // detection until it is shown to be dependable.
            if let Some(app) = &steam_app {
                let signal = (moonglass_platform::steam_app_running(app), matched);
                if last_signal != Some(signal) {
                    tracing::info!(app, registry = ?signal.0, processes = signal.1, "steam running signal");
                    last_signal = Some(signal);
                }
            }
            child || matched
        };
        if tx
            .unbounded_send(UiEvent::Observed { session, alive })
            .is_err()
        {
            break;
        }
    }
}

impl Render for LauncherView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.drawn {
            self.drawn = true;
            crate::startup_mark("first frame");
            // The splash goes once this frame is on screen.
            if let Some(splash) = self.splash.take() {
                window.on_next_frame(move |_, _| splash.close());
            }
        }
        self.sync_display(window, cx);
        self.advance_animation();
        self.advance_pulse(window.is_window_active());
        self.check_quit_hold(window, cx);
        self.flush_sfx();
        self.sync_music(window);
        self.refresh_now_playing();
        let vp = window.viewport_size();
        let (w, h) = (f32::from(vp.width), f32::from(vp.height));
        let u = h / 1080.0; // 10-foot unit: 1 at 1080p

        let mut root = div()
            .id("root")
            .track_focus(&self.focus)
            .on_key_down(
                cx.listener(|this, ev: &KeyDownEvent, window, cx| this.on_key(ev, window, cx)),
            )
            .on_key_up(cx.listener(|this, ev: &KeyUpEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    this.end_quit_hold(cx);
                }
            }))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_drop(
                cx.listener(|this, paths: &ExternalPaths, _, cx| this.dropped(paths.paths(), cx)),
            )
            .on_scroll_wheel(cx.listener(Self::on_wheel))
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(gpui::rgb(theme::OBSIDIAN))
            .font_family(theme::sans())
            .text_color(theme::white(theme::TEXT))
            .text_size(px(22.0 * u));

        // Settings, setup and the launch / Now Playing screens sit on an
        // even blurred backdrop, which the carousel crossfades into.
        let settings_open = matches!(self.screen, Screen::Settings(_));
        let setup_open = matches!(self.screen, Screen::Setup(_));
        let backdrop_wanted = settings_open
            || setup_open
            || matches!(
                self.overlay,
                Overlay::SigningIn { .. } | Overlay::Launching { .. } | Overlay::Playing { .. }
            );
        let backdrop = self.glide("backdrop", on(backdrop_wanted));
        if backdrop < 0.997 {
            root = self.render_home(root, w, h, u, cx);
        }
        if backdrop > 0.003 {
            let layer = div()
                .id("backdrop")
                .absolute()
                .size_full()
                .bg(gpui::rgb(theme::OBSIDIAN))
                .opacity(backdrop);
            root = root.child(self.render_backdrop(layer));
        }
        if let Some(o) = self.render_overlay(w, h, u, cx) {
            root = root.child(o);
        }

        let settings = self.glide("settings", on(settings_open));
        if !settings_open && settings < 0.005 {
            self.settings_leaving = None;
        }
        let st = match &self.screen {
            Screen::Settings(st) => Some(st),
            _ => self.settings_leaving.as_ref(),
        };
        if let Some(st) = st.filter(|_| settings > 0.005) {
            let info = self.settings_info();
            root = root.child(self.render_settings(st, &info, settings, w, h, u, cx));
        }

        // First-run setup, kept while it fades out.
        let setup_shown = self.glide("setup", on(setup_open));
        if !setup_open && setup_shown < 0.005 {
            self.setup_leaving = None;
        }
        let st = match &self.screen {
            Screen::Setup(st) => Some(st),
            _ => self.setup_leaving.as_ref(),
        };
        if let Some(st) = st.filter(|_| setup_shown > 0.005) {
            root = root.child(self.render_setup(st, setup_shown, u, cx));
        }

        let modal_open = !matches!(self.modal, Modal::None);
        let modal = self.glide("modal", on(modal_open));
        if !modal_open && modal < 0.005 {
            self.modal_leaving = None;
        }
        let shown = if modal_open {
            Some(&self.modal)
        } else {
            self.modal_leaving.as_ref()
        };
        let caret = self.caret_on();
        match shown.filter(|_| modal > 0.005) {
            Some(Modal::Keyboard(k)) => root = root.child(self.render_osk(k, u, caret, modal, cx)),
            Some(Modal::Browser(b)) => {
                root = root.child(self.render_browser(b, w, h, u, modal, cx))
            }
            Some(Modal::Options(m)) => {
                let (x, y) = self.options_anchor(w, h, u);
                root = root.child(self.render_options(m, x, y, u, modal, cx));
            }
            Some(Modal::Menu(m)) => root = root.child(self.render_menu(m, w, u, modal, cx)),
            Some(Modal::WhatsNew(n)) => {
                root = root.child(self.render_whats_new(n, (w, h), u, modal, cx))
            }
            Some(Modal::Who(p)) => root = root.child(self.render_who(p, w, u, modal, cx)),
            Some(Modal::None) | None => {}
        }

        let toast_due = self
            .toast
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() <= Duration::from_secs(TOAST_SECS));
        let toast = self.glide("toast", on(toast_due));
        if let Some((msg, _)) = self.toast.as_ref().filter(|_| toast > 0.005) {
            root = root.child(
                div()
                    .absolute()
                    .bottom(px((110.0 - 30.0 * (1.0 - toast)) * u))
                    .left_0()
                    .right_0()
                    .opacity(toast)
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .max_w(px(w * 0.7))
                            .px(px(24.0 * u))
                            .py(px(12.0 * u))
                            .rounded_full()
                            .bg(theme::black(0.88))
                            .border_1()
                            .border_color(theme::white(0.45))
                            .text_size(px(18.0 * u))
                            .child(msg.clone()),
                    ),
            );
        }
        let held = self.quit_progress();
        let exiting = self.glide("quit-hold", on(held.is_some()));
        // While held the fill follows the hold exactly; let go and it
        // drains back instead of vanishing.
        let progress = {
            let v = self.glide("quit-fill", held.unwrap_or(0.0));
            if let Some(p) = held {
                self.anims.borrow_mut().set("quit-fill", p);
                p
            } else {
                v
            }
        };
        // Lights up once full, just before the exit.
        let done = self.glide("quit-done", on(held.is_some_and(|p| p >= 1.0)));
        if exiting > 0.005 || progress > 0.005 {
            // The screen darkens as the hold goes on.
            root = root.child(
                div()
                    .absolute()
                    .size_full()
                    .bg(theme::black(0.6 * progress)),
            );
            root = root.child(
                div()
                    .absolute()
                    .bottom(px((110.0 - 30.0 * (1.0 - exiting)) * u))
                    .left_0()
                    .right_0()
                    .opacity(exiting)
                    .flex()
                    .justify_center()
                    .child(
                        // Grows a little as it fills.
                        div()
                            .w(px((340.0 + 24.0 * progress) * u))
                            .px(px(24.0 * u))
                            .py(px((14.0 + 2.0 * progress) * u))
                            .bg(theme::black(0.88))
                            .border_1()
                            .border_color(theme::white(theme::LINE + 0.5 * done))
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(10.0 * u))
                            .text_size(px(18.0 * u))
                            .text_color(theme::white(0.8 + 0.2 * progress))
                            .child(if done > 0.5 {
                                "Exiting Moonglass"
                            } else {
                                "Keep holding to exit Moonglass"
                            })
                            .child(
                                div()
                                    .w_full()
                                    .h(px((4.0 + 2.0 * progress) * u))
                                    .border_1()
                                    .border_color(theme::white(0.4))
                                    .child(
                                        div()
                                            .h_full()
                                            .w(gpui::relative(progress))
                                            .bg(theme::white(0.75 + 0.25 * progress)),
                                    ),
                            ),
                    ),
            );
        }
        self.release_idle_images(window, cx);
        self.schedule_next_frame(window, cx);
        root
    }
}

/// The window and display as last set, so a frame changes them only when
/// the preferences or the situation changed.
struct DisplayState {
    /// `MOONGLASS_WINDOWED`: always a window.
    forced_window: bool,
    /// The window was asked to be fullscreen (borderless or not).
    full: bool,
    /// The resolution Moonglass set; `None` is the desktop's.
    resolution: Option<(u32, u32)>,
    /// Frames left in which to fit the window to the display again, after
    /// the toolkit made it fullscreen at the size it had cached.
    refit: u8,
    /// The mode F11 returns to.
    before_f11: Option<DisplayMode>,
    worker: DisplayWorker,
}

fn opens_fullscreen(prefs: &Prefs) -> bool {
    prefs.display_mode != DisplayMode::Windowed
}

impl LauncherView {
    /// Settings → System → Display (spec 5.5). The window follows the
    /// chosen mode; in fullscreen, the chosen resolution is used only while
    /// Moonglass is in front and no game runs, so games and the desktop
    /// always get the desktop's own resolution.
    fn sync_display(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let d = &mut self.display;
        let full = !d.forced_window && opens_fullscreen(&self.prefs);
        let toggle = full != d.full;
        if toggle {
            d.full = full;
            d.refit = 2;
        }
        let resolution = (full
            && self.prefs.display_mode == DisplayMode::Fullscreen
            && self.session.is_none()
            && window.is_window_active())
        .then_some(self.prefs.resolution)
        .flatten();
        let change = (resolution != d.resolution).then_some(resolution);
        if change.is_some() {
            // Not retried every frame when the display refuses.
            d.resolution = resolution;
            d.refit = 2;
        }
        let refit = d.refit > 0 && full && window.is_fullscreen();
        d.refit = d.refit.saturating_sub(1);
        if d.refit > 0 {
            cx.notify();
        }
        if toggle {
            // The toolkit applies it in a task of its own.
            window.defer(cx, move |window, _| {
                if window.is_fullscreen() != full {
                    window.toggle_fullscreen();
                }
            });
        }
        if change.is_some() || refit {
            d.worker.send(DisplayJob {
                resolution: change,
                fit: refit.then(|| raw_window(window)),
            });
        }
    }
}

/// A change to the display, done by [`DisplayWorker`].
struct DisplayJob {
    /// `Some(None)` returns to the desktop's resolution.
    resolution: Option<Option<(u32, u32)>>,
    /// Fit this window to the display afterwards.
    fit: Option<isize>,
}

/// Changes the display's resolution and fits the window on a thread of
/// its own. On the UI thread, Windows would call back into the window
/// while the toolkit is busy with it (the resolution change is announced
/// to every window, and a resize is delivered at once); from here, those
/// messages reach the window in its normal turn. One thread keeps the
/// changes in order.
#[derive(Default)]
struct DisplayWorker(Option<std::sync::mpsc::Sender<DisplayJob>>);

impl DisplayWorker {
    fn send(&mut self, job: DisplayJob) {
        let tx = self.0.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel::<DisplayJob>();
            std::thread::Builder::new()
                .name("display".into())
                .spawn(move || {
                    for job in rx {
                        if let Some(resolution) = job.resolution {
                            if let Err(e) = moonglass_platform::window::set_resolution(resolution) {
                                tracing::warn!(error = %e, ?resolution, "display resolution");
                            }
                        }
                        if let Some(raw) = job.fit {
                            moonglass_platform::window::fit_to_display(raw);
                        }
                    }
                })
                .expect("display thread");
            tx
        });
        let _ = tx.send(job);
    }
}

/// Opens the fullscreen window and runs until it closes. `start` supplies
/// what was prepared while the toolkit started, which is where most of the
/// startup time goes.
pub fn run(
    start: impl FnOnce() -> anyhow::Result<(Backend, Loaded)>,
    splash: Option<Splash>,
) -> anyhow::Result<()> {
    let app = Application::new().with_assets(icons::Assets);
    let (backend, loaded) = start()?;
    let backend = Arc::new(backend);
    let closing = backend.clone();
    app.run(move |cx: &mut App| {
        if let Err(e) = cx.text_system().add_fonts(theme::bundled_fonts()) {
            tracing::warn!("could not load the bundled fonts: {e:#}");
        }
        theme::pick_fonts(&cx.text_system().all_font_names());
        let bounds = Bounds::centered(None, size(px(1600.), px(900.)), cx);
        let windowed =
            std::env::var_os("MOONGLASS_WINDOWED").is_some() || !opens_fullscreen(&loaded.prefs);
        let options = WindowOptions {
            window_bounds: Some(if windowed {
                WindowBounds::Windowed(bounds)
            } else {
                WindowBounds::Fullscreen(bounds)
            }),
            // Shown only as a window (Settings → System → Display); the
            // toolkit takes it off in fullscreen.
            titlebar: Some(TitlebarOptions {
                title: Some("Moonglass".into()),
                appears_transparent: false,
                traffic_light_position: None,
            }),
            app_id: Some("moonglass".into()),
            ..Default::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            cx.new(|cx| LauncherView::new(backend, loaded, splash, window, cx))
        });
        if let Err(e) = opened {
            tracing::error!("could not open the window: {e:#}");
            cx.quit();
            return;
        }
        cx.on_window_closed(|cx| cx.quit()).detach();
        // Close the library before the process ends, so SQLite folds its
        // log into the file (spec 6). GPUI waits only briefly for quit
        // handlers, so this blocks here instead, for at most 3 seconds.
        cx.on_app_quit(move |_| {
            let db = closing.db.clone();
            let done = closing.rt.block_on(async move {
                tokio::time::timeout(Duration::from_secs(3), db.close()).await
            });
            if done.is_err() {
                tracing::warn!("the library did not close in time");
            }
            async {}
        })
        .detach();
        cx.activate(true);
    });
    Ok(())
}
