//! Root panel view: service switches, live log and the in-app QR login.
//!
//! UI pieces come from `crate::ui`; this module holds the state, the
//! in-process service handle and the login flow wiring.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    Animation, AnimationExt, AppContext, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, Styled, Window, div, ease_out_quint, px,
};

use mc_clipboard::pasteboard::{Pasteboard, SystemPasteboard};
use mc_core::clipboard::{
    AccountPrerequisites, AutoConnectConditions, ClipboardRetryEvent, ClipboardRetryState,
    ConnectionAttempt, ConnectionDemand, ServiceLinkState, should_auto_connect,
};
use mc_core::mirror::{AppDisplayScale, AppViewport, initial_app_viewport};

use crate::input::{TextInput, TextInputEvent};
use crate::login::{self, LoginEvent, QrMatrix};
use crate::service::{Service, ServiceEvent};
use crate::settings::{MAX_MIRROR_VOLUME, Settings, mirror_volume_percent};
use crate::ui::{self, argb, opaque};

/// GitHub repository shown in the About card.
const REPO_URL: &str = "https://github.com/CakeAL/mi-connect-lite";

/// How often the view folds worker and tray events.
const POLL_INTERVAL: Duration = Duration::from_millis(60);

/// Top edge of the status bar, i.e. the bottom edge of the page.
const STATUS_TOP: f32 = ui::PANEL_H - ui::STATUS_BAR_H;
/// The log tooltip's inset from the panel's left and right edges.
const LOG_MARGIN: f32 = 12.0;
/// Gap between the log tooltip and the status bar.
const LOG_GAP: f32 = 8.0;
/// Maximum height of the log tooltip.
const LOG_MAX_H: f32 = 220.0;
/// How many recent log entries the tooltip shows.
const LOG_ROWS: usize = 8;
/// The Win11 flyout motion: fade in while rising 12px from the tray.
const OPEN_ANIMATION: Duration = Duration::from_millis(200);
const OPEN_SLIDE: f32 = 12.0;
/// Dismissal is quicker and travels less.
const CLOSE_ANIMATION: Duration = Duration::from_millis(130);
const CLOSE_SLIDE: f32 = 8.0;
/// Which tab of the main window is showing.
///
/// Mirrors the macOS app's four sections so the two shells present the same
/// information architecture; only the visual language differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    /// Discovery, sending and the transfer history.
    Share,
    /// Cross-device clipboard.
    Clipboard,
    /// Xiaomi account management.
    Account,
    /// Advertised name, inbox directory and behaviour switches.
    Settings,
}

impl Tab {
    /// The tab at a strip index (out of range wraps to Share).
    const fn from_index(index: u8) -> Self {
        match index {
            1 => Self::Clipboard,
            2 => Self::Account,
            3 => Self::Settings,
            _ => Self::Share,
        }
    }

    /// Index into the tab strip.
    const fn index(self) -> u8 {
        match self {
            Self::Share => 0,
            Self::Clipboard => 1,
            Self::Account => 2,
            Self::Settings => 3,
        }
    }
}

/// Direction of a completed transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    /// The phone sent this to us.
    Inbound,
    /// We sent this to the phone.
    Outbound,
}

/// One row of the transfer history.
#[derive(Debug, Clone)]
struct Transfer {
    direction: Direction,
    name: String,
    size: String,
    /// Peer the files went to, for outbound rows.
    peer: Option<String>,
    /// Full path on disk for inbound files, used to select the exact file in Explorer.
    path: Option<std::path::PathBuf>,
}

/// Direction of one row in the clipboard sync log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardDirection {
    /// A phone sent this text to us.
    Incoming,
    /// We pushed this text to a connected phone.
    Outgoing,
}

/// One row of the clipboard sync log: what moved and its text preview.
#[derive(Debug, Clone)]
struct ClipboardLog {
    direction: ClipboardDirection,
    summary: String,
    detail: String,
}

/// How many clipboard sync rows are kept, newest first (same as macOS).
const CLIPBOARD_LOG_LIMIT: usize = 50;

/// A nearby phone the user can send to.
type Peer = crate::service::Discovered;

/// Receiver state as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    /// Not running.
    Stopped,
    /// Running and listening on the given port.
    Running(u16),
}

/// Login screen state.
#[derive(Debug, Clone)]
enum LoginView {
    /// No login in flight.
    Idle,
    /// QR code is on screen waiting for the phone.
    Waiting {
        /// Rasterised code.
        matrix: QrMatrix,
        /// Prompt from Passport.
        tips: String,
    },
    /// Signed in.
    Done,
    /// Could not sign in.
    Failed,
}

/// A Win11 InfoBar message, replaced by the next one and dismissed by the
/// user (or on its own for routine success, which only needs a moment).
#[derive(Debug, Clone)]
struct Banner {
    severity: ui::Severity,
    title: Option<String>,
    message: String,
    /// Optional inline action button `(label, target_uri_or_url)`.
    action: Option<(String, String)>,
    /// When set, the bar clears itself once this instant has passed.
    expires: Option<Instant>,
}

impl Banner {
    /// A success bar that clears itself after a short while.
    fn transient(title: &str, message: impl Into<String>) -> Self {
        Self {
            severity: ui::Severity::Success,
            title: Some(title.to_owned()),
            message: message.into(),
            action: None,
            expires: Some(Instant::now() + Duration::from_secs(8)),
        }
    }

    /// An error bar that stays until dismissed.
    fn error(message: impl Into<String>) -> Self {
        Self {
            severity: ui::Severity::Error,
            title: None,
            message: message.into(),
            action: None,
            expires: None,
        }
    }

    /// A warning bar with an external URI action (e.g. Microsoft Store HEVC extension).
    fn warning_with_action(
        title: &str,
        message: impl Into<String>,
        action_label: &str,
        action_target: &str,
    ) -> Self {
        Self {
            severity: ui::Severity::Warning,
            title: Some(title.to_owned()),
            message: message.into(),
            action: Some((action_label.to_owned(), action_target.to_owned())),
            expires: None,
        }
    }

    /// Whether the bar has outlived its own deadline.
    fn expired(&self) -> bool {
        self.expires
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

/// A scrollbar thumb being dragged.
#[derive(Debug, Clone, Copy)]
struct ScrollDrag {
    /// Page whose scrollbar is dragged.
    key: &'static str,
    /// Pointer y when the drag started.
    pointer_y: f32,
    /// Scroll offset y (negative) when the drag started.
    offset_y: f32,
}

/// Per-page scrollbar interaction state (Win11 auto-hide).
#[derive(Default)]
struct ScrollbarRuntime {
    /// The pointer is over the 12px scrollbar column.
    hovered: bool,
    /// Bumped on hover changes; the expand / collapse timers check it.
    hover_gen: u64,
    /// Bumped on scroll activity and hover changes; the fade-out timer checks it.
    activity_gen: u64,
}

/// What a switch looked like on its previous frame, so a state change can
/// animate from there and a first frame paints statically (no slide-in).
#[derive(Debug, Clone, Copy)]
struct SwitchPaint {
    /// The state painted last frame.
    last: ui::SwitchVisual,
    /// The state the current transition starts from.
    from: ui::SwitchVisual,
    /// Bumped on every state change; identifies the animation.
    epoch: u32,
}

/// The panel's visibility as the render saw it; see [`RootView::animate_reveal`].
#[derive(Debug, Clone, Copy)]
struct RevealState {
    revealed: bool,
    closing: bool,
    reveal_epoch: usize,
    close_epoch: usize,
}

/// Lock-screen notification subscription state, mirrored from the receiver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct NotificationSync {
    state: String,
    subscribed_count: usize,
    message: String,
}

impl NotificationSync {
    /// One-line status for the settings page.
    fn summary(&self) -> String {
        match self.state.as_str() {
            "active" => format!("已订阅手机上 {} 个应用的通知", self.subscribed_count),
            "awaiting_phone_permission" => {
                let _ = &self.message;
                "请在手机上点击「允许」以开启通知同步".to_owned()
            }
            "switch_off" => "手机端的跨设备通知开关未开启".to_owned(),
            "waiting_mesh" => "正在等待同账号手机上线…".to_owned(),
            "subscribing" => "正在向手机申请通知同步…".to_owned(),
            "error" => format!("同步失败：{}", self.message),
            _ => "开启后，同账号手机锁屏时收到的通知会显示为 Windows 通知".to_owned(),
        }
    }
}

/// A direct standalone-app launch waiting for its private primary mirror
/// session to stream and for the phone keyguard to clear.
struct PendingAppWindow {
    peer: Peer,
    package: String,
    app_label: String,
    primary: crate::mirror::MirrorSession,
    opener: crate::mirror::SubscreenOpener,
    host: Arc<Mutex<crate::mirror::AppHostStatus>>,
    viewport: AppViewport,
    scale: AppDisplayScale,
    volume: f32,
    fit: gpui::Size<u32>,
    hevc_available: bool,
    started_at: Instant,
}

impl PendingAppWindow {
    /// Human-readable target for banners and logs.
    fn label(&self) -> String {
        if self.app_label.is_empty() {
            "应用接力".to_owned()
        } else {
            self.app_label.clone()
        }
    }
}

/// Formats a byte count for display (e.g. `1.4 MB`).
fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.1} KB", value / KIB)
    } else if value < KIB * KIB * KIB {
        format!("{:.1} MB", value / (KIB * KIB))
    } else {
        format!("{:.2} GB", value / (KIB * KIB * KIB))
    }
}

/// One line in the activity log.
#[derive(Debug, Clone)]
struct LogEntry {
    level: ui::LogLevel,
    message: String,
}

impl LogEntry {
    fn info(message: impl Into<String>) -> Self {
        Self {
            level: ui::LogLevel::Info,
            message: message.into(),
        }
    }
    fn success(message: impl Into<String>) -> Self {
        Self {
            level: ui::LogLevel::Success,
            message: message.into(),
        }
    }
    fn warn(message: impl Into<String>) -> Self {
        Self {
            level: ui::LogLevel::Warn,
            message: message.into(),
        }
    }
    fn error(message: impl Into<String>) -> Self {
        Self {
            level: ui::LogLevel::Error,
            message: message.into(),
        }
    }
}

/// Interval between automatic GitHub release checks (7 days, matching macOS).
const AUTO_UPDATE_INTERVAL_SECS: u64 = 7 * 24 * 60 * 60;

/// Result of the background folder picker, consumed by the poll loop.
static PICK_RESULT: Mutex<Option<Option<String>>> = Mutex::new(None);
/// Whether a fresh picker result is waiting for the main loop.
static PICK_DONE: AtomicBool = AtomicBool::new(false);
/// Result of the background file/folder picker (empty when cancelled).
static FILES_RESULT: Mutex<Option<Vec<std::path::PathBuf>>> = Mutex::new(None);
/// Whether a fresh file-picker result is waiting for the main loop.
static FILES_DONE: AtomicBool = AtomicBool::new(false);
/// Result of the background update check, consumed by the poll loop.
static UPDATE_RESULT: Mutex<Option<Result<crate::update::ReleaseInfo, String>>> = Mutex::new(None);
/// Whether a fresh update-check result is waiting for the main loop.
static UPDATE_DONE: AtomicBool = AtomicBool::new(false);

/// State of the GitHub release update check shown in the About card.
#[derive(Debug, Clone)]
enum UpdateState {
    /// No check has been requested in this session.
    Idle,
    /// A background HTTP request is in flight.
    Checking,
    /// The latest release is not newer than this build.
    UpToDate(String),
    /// A newer release tag and its release page are available.
    Available { version: String, url: String },
    /// The check failed (network, HTTP or malformed response).
    Failed(String),
}

/// Whether the view may really start the receiver. Headless layout tests
/// clear it so that exercising the start/stop button never binds a socket.
static SERVICE_ENABLED: AtomicBool = AtomicBool::new(true);
/// Set while a native file/folder picker owned by the panel is open.
///
/// Opening a dialog deactivates the panel window; the focus-loss auto-hide
/// must not dismiss the panel underneath its own modal dialog.
static NATIVE_DIALOG_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Mirror/camera activity seen by the latest poll, including pending launches.
/// The delayed idle trim backs out when this becomes non-zero again.
static MEDIA_ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Drops the idle working set while the tray app is not showing any window.
///
/// The decoder frees the driver-owned buffers through `IDXGIDevice3::Trim`;
/// this additionally lets Windows page out the UI/runtime pages that were
/// touched while streaming or while the panel was open. The short delay leaves
/// room for the asynchronous decoder teardown, and the trim is skipped if a
/// media session, panel or drop shelf became active meanwhile.
pub(crate) fn schedule_idle_working_set_trim() {
    let _ = std::thread::Builder::new()
        .name("mcl-idle-trim".to_owned())
        .spawn(|| {
            std::thread::sleep(Duration::from_millis(600));
            if MEDIA_ACTIVE.load(Ordering::Acquire) != 0
                || crate::tray::is_panel_window_visible()
                || crate::tray::is_shelf_window_visible()
            {
                return;
            }
            unsafe {
                let _ = windows::Win32::System::Threading::SetProcessWorkingSetSize(
                    windows::Win32::System::Threading::GetCurrentProcess(),
                    usize::MAX,
                    usize::MAX,
                );
            }
        });
}

/// Keeps the receiver from binding a port: the screenshot mode runs next to
/// the resident instance and must not touch the network or the user's files.
pub fn disable_service_for_screenshots() {
    SERVICE_ENABLED.store(false, Ordering::SeqCst);
}

/// Panel view model.
pub struct RootView {
    appearance: gpui::WindowAppearance,
    settings: Settings,
    service: Service,
    status: Status,
    log: Vec<LogEntry>,
    login: LoginView,
    login_events: Arc<Mutex<Vec<(usize, LoginEvent)>>>,
    login_generation: usize,
    login_in_flight: bool,
    /// Masked account display name once signed in; `None` when signed out.
    account_name: Option<String>,
    /// Which tab is showing.
    tab: Tab,
    /// Transfers completed since the panel opened, newest first.
    transfers: Vec<Transfer>,
    /// Clipboard updates sent or received in this session, newest first.
    clipboard_logs: Vec<ClipboardLog>,
    /// Peers seen since the receiver started.
    peers: Vec<Peer>,
    /// DID the receiver is advertising, when running.
    did: String,
    /// Account hash the receiver advertises with, when signed in.
    account_hash: String,
    /// Files picked for the next send, empty until the user chooses some.
    picked: Vec<std::path::PathBuf>,
    /// Human-readable label of the outgoing files, for the history row.
    pending_send_name: String,
    /// While an mDNS discovery round is running.
    discovering: bool,
    /// Next periodic peer refresh while clipboard/notification sync is enabled.
    next_mesh_discovery_at: Option<Instant>,
    /// Hover flags for Fluent fade transitions, keyed by element name.
    hovered: std::cell::RefCell<std::collections::HashMap<String, ui::HoverFlag>>,

    /// The tab that was selected before the current one; the navigation
    /// indicator slides from here to `tab`.
    tab_previous: Tab,
    /// Bumped on every tab switch so the page transition replays.
    tab_epoch: usize,
    /// Whether the log drawer at the bottom is expanded.
    log_open: bool,
    /// Set while the pointer is over the close button (drives the white glyph).
    close_hovered: bool,
    /// Bumped every time the panel is revealed, so the open animation replays.
    reveal_epoch: usize,
    /// Whether the panel has been revealed since it was last hidden. While
    /// false the root renders fully transparent, so the frame Windows shows
    /// on the next `SW_SHOW` is blank and the open animation starts from
    /// nothing instead of flashing stale content.
    revealed: bool,
    /// Whether the panel window was active since it was last shown. Focus-loss
    /// auto-hide ignores deactivation until the panel has actually been active
    /// once, so showing it without foreground rights does not dismiss it.
    panel_was_active: bool,
    /// Deadline for the delayed focus-loss close. The delay leaves time for a
    /// file drag to start from Explorer: a drag keeps the open panel instead.
    auto_close_at: Option<Instant>,
    /// A file drag started while the panel was open; re-focus it when the drag ends.
    kept_panel_for_drag: bool,
    /// When to bring the kept-open panel back to the foreground after a drag.
    reactivate_panel_at: Option<Instant>,
    /// While the close animation is playing; the window is hidden when it ends.
    closing: bool,
    /// Bumped every time a close starts, so the close animation restarts.
    close_epoch: usize,
    /// The InfoBar under the tabs, when there is something to say.
    banner: Option<Banner>,
    /// Notification subscription state reported by the receiver.
    notification_sync: NotificationSync,
    /// One scroll handle per page, kept so the overlay scrollbar can read the
    /// offset and total range back and drive them on drag or track press.
    scroll_handles: std::cell::RefCell<std::collections::HashMap<&'static str, gpui::ScrollHandle>>,
    /// Bumped whenever the log tooltip opens, so its flyout motion replays.
    log_epoch: u32,
    /// Set by the screenshot mode: a staged demo scene is on screen and the
    /// panel reports itself online regardless of the (disabled) receiver.
    demo: bool,
    /// Open mirror windows by peer DID, so a second 投屏 raises the window.
    mirror_windows: Vec<(String, gpui::WindowHandle<crate::mirror::view::MirrorView>)>,
    /// Compact recent-apps picker windows opened by device-card「独立应用」.
    app_picker_windows: Vec<(
        String,
        gpui::WindowHandle<crate::mirror::picker::AppPickerView>,
    )>,
    /// Direct app-window launches waiting for the phone to stream and unlock.
    pending_app_windows: Vec<PendingAppWindow>,
    /// App/mirror/camera windows whose async `open_window` call has not
    /// resolved yet. While any is nonzero the Mesh must stay paused so the
    /// poll between `pause_mesh_for_media` and window registration cannot
    /// auto-reconnect and race the media primary's computer-type registration.
    app_windows_opening: usize,
    /// Local mirror-volume preference shared with all open mirror windows.
    mirror_default_volume: Arc<AtomicU32>,
    /// Mouse-wheel travel in phone pixels per host line, shared live.
    mirror_wheel_pixels_per_line: Arc<AtomicU32>,
    /// Open phone camera windows by peer DID.
    camera_windows: Vec<(String, gpui::WindowHandle<crate::camera::view::CameraView>)>,
    /// Whether any mirror or camera window was open on the previous poll tick.
    had_media_window: bool,
    /// Shared clipboard retry / backoff state machine (`mc-core::clipboard`).
    clipboard_retry: ClipboardRetryState,
    /// Monotonic clock epoch used by [`clipboard_retry`].
    clock_origin: Instant,
    /// Whether a clipboard mesh connect attempt is currently in flight.
    clipboard_connecting: bool,
    /// When the in-flight mesh handshake began; cleared on every terminal event.
    clipboard_connect_started: Option<Instant>,
    /// Whether the user manually disconnected the clipboard mesh.
    clipboard_user_disconnected: bool,
    /// Whether the `00150323` mesh is currently synced with a same-account phone.
    mesh_synced: bool,
    /// DID of the peer owning the current mesh; unrelated peer disconnects must
    /// not clear this state or trigger a reconnect loop.
    mesh_peer_did: Option<String>,
    /// Last checked Windows toast notification permission state.
    notif_permission: crate::tray::NotificationPermission,
    /// Editable device name input in Settings.
    device_name_input: Entity<TextInput>,
    /// Numeric local mirror volume input in Settings (percent, 0–100).
    mirror_volume_input: Entity<TextInput>,
    /// Mouse-wheel pixels-per-line input in Settings.
    mirror_wheel_input: Entity<TextInput>,
    /// Manual `IP:port` input shared by the Share & Clipboard pages.
    manual_addr_input: Entity<TextInput>,
    /// Whether a manual address probe should also connect the clipboard mesh on success.
    manual_probe_connect_mesh: bool,
    /// An in-flight scrollbar thumb drag: which page, where the pointer went
    /// down and the offset at that moment.
    scroll_drag: Option<ScrollDrag>,
    /// Per-page scrollbar hover / auto-hide state.
    scrollbars: std::cell::RefCell<std::collections::HashMap<&'static str, ScrollbarRuntime>>,
    /// Last seen scroll offset per page, to notice wheel / drag / page scrolling.
    scroll_last_offset: std::cell::RefCell<std::collections::HashMap<&'static str, f32>>,
    /// Last painted switch state per switch id, for the knob animation.
    switch_paints: std::cell::RefCell<std::collections::HashMap<&'static str, SwitchPaint>>,
    /// Hidden compact send shelf created at startup; shown by a global file drag.
    shelf_window: Option<gpui::WindowHandle<crate::drop_shelf::DropShelfView>>,
    /// Whether the shelf window is currently on screen.
    shelf_visible: bool,
    /// When to auto-hide the shelf (after drag release or a started send).
    shelf_hide_at: Option<Instant>,
    /// Update-check result shown in Settings → About.
    update_state: UpdateState,
}

impl RootView {
    /// Builds the panel, starts the receiver if configured, and polls events.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance = cx.window_appearance();
        let settings = Settings::load();
        // The Run key is the truth for "start with Windows"; the JSON copy
        // only remembers what the toggle last showed.
        let launch_at_login = crate::autostart::is_enabled();
        let autostart = settings.autostart_service;
        let mut view = Self::build(
            appearance,
            Settings {
                launch_at_login,
                ..settings
            },
            window,
            cx,
        );
        if autostart {
            view.start_service();
        }
        crate::tray::set_drop_shelf_enabled(view.settings.drop_shelf_enabled);
        if SERVICE_ENABLED.load(Ordering::SeqCst) {
            view.notif_permission = crate::tray::check_notification_permission();
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let due = view
                .settings
                .last_update_check_unix
                .is_none_or(|last| now_secs.saturating_sub(last) >= AUTO_UPDATE_INTERVAL_SECS);
            if due {
                view.settings.last_update_check_unix = Some(now_secs);
                view.settings.save();
                view.check_for_update(cx);
            }
        }
        cx.observe_window_activation(window, |this, window, _cx| {
            if window.is_window_active() {
                this.panel_was_active = true;
                this.auto_close_at = None;
                return;
            }
            if !this.panel_was_active {
                return;
            }
            this.panel_was_active = false;
            // Clicking another window (or the desktop) dismisses the panel,
            // matching a Win11 flyout. Give a to-be-started file drag a short
            // grace period first: dragging a file from Explorer deactivates
            // the panel on mouse-down, and that drag should still be able to
            // drop into the open panel. Never hide under our own file dialog.
            if this.revealed && !this.closing && !NATIVE_DIALOG_ACTIVE.load(Ordering::SeqCst) {
                this.auto_close_at = Some(Instant::now() + Duration::from_millis(320));
            }
        })
        .detach();
        view
    }

    /// Builds the panel from explicit settings without starting the receiver.
    ///
    /// The production constructor layers the saved settings and the autostart
    /// preference on top of this; headless layout tests call it directly with
    /// deterministic state.
    fn build(
        appearance: gpui::WindowAppearance,
        settings: Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let device_name_input = cx.new(|cx| {
            TextInput::new(
                "settings-device-name-input",
                settings.device_name.clone(),
                "输入本机广播名称",
                cx,
            )
        });
        cx.subscribe(&device_name_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(name) = event {
                this.apply_device_name(name.clone(), cx);
            }
        })
        .detach();
        let manual_addr_input = cx.new(|cx| {
            TextInput::new(
                "manual-peer-addr-input",
                "",
                "IP:端口，例如 192.168.1.2:35863",
                cx,
            )
        });
        cx.subscribe(&manual_addr_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(addr) = event {
                let connect_mesh = this.tab == Tab::Clipboard;
                this.probe_manual_addr(addr.clone(), connect_mesh, cx);
            }
        })
        .detach();

        let wheel_pixels = settings.effective_mirror_wheel_pixels_per_line();
        let mirror_wheel_input = cx.new(|cx| {
            TextInput::new(
                "settings-mirror-wheel-input",
                wheel_pixels.to_string(),
                "输入 1–1024",
                cx,
            )
        });
        cx.subscribe(
            &mirror_wheel_input,
            |this, _, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submitted(raw) = event {
                    this.apply_mirror_wheel_input(raw.clone(), cx);
                }
            },
        )
        .detach();
        let wheel_atomic = Arc::new(AtomicU32::new(wheel_pixels));
        let volume = settings.effective_mirror_volume();
        let mirror_volume_input = cx.new(|cx| {
            TextInput::new(
                "settings-mirror-volume-input",
                mirror_volume_percent(volume).to_string(),
                "输入 0–100",
                cx,
            )
        });
        cx.subscribe(
            &mirror_volume_input,
            |this, _, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submitted(raw) = event {
                    this.apply_mirror_volume_input(raw.clone(), cx);
                }
            },
        )
        .detach();

        let mirror_default_volume = Arc::new(AtomicU32::new(volume.to_bits()));
        let view = Self {
            appearance,
            close_hovered: false,
            reveal_epoch: 0,
            settings,
            service: Service::new(),
            status: Status::Stopped,
            log: vec![LogEntry::info("面板已就绪，点击开关启动互传")],
            login: LoginView::Idle,
            login_events: Arc::new(Mutex::new(Vec::new())),
            login_generation: 0,
            login_in_flight: false,
            account_name: login::masked_account_name(),
            tab: Tab::Share,
            transfers: Vec::new(),
            clipboard_logs: Vec::new(),
            peers: Vec::new(),
            did: String::new(),
            account_hash: String::new(),
            picked: Vec::new(),
            pending_send_name: String::new(),
            discovering: false,
            next_mesh_discovery_at: None,
            hovered: std::cell::RefCell::new(std::collections::HashMap::new()),
            tab_previous: Tab::Share,
            tab_epoch: 0,
            log_open: false,
            banner: None,
            notification_sync: NotificationSync::default(),
            revealed: false,
            panel_was_active: false,
            auto_close_at: None,
            kept_panel_for_drag: false,
            reactivate_panel_at: None,
            closing: false,
            close_epoch: 0,
            log_epoch: 0,
            demo: false,
            mirror_windows: Vec::new(),
            app_picker_windows: Vec::new(),
            pending_app_windows: Vec::new(),
            app_windows_opening: 0,
            mirror_default_volume,
            mirror_wheel_pixels_per_line: wheel_atomic,
            camera_windows: Vec::new(),
            had_media_window: false,
            clipboard_retry: ClipboardRetryState::default(),
            clock_origin: Instant::now(),
            clipboard_connecting: false,
            clipboard_connect_started: None,
            clipboard_user_disconnected: false,
            mesh_synced: false,
            mesh_peer_did: None,
            notif_permission: crate::tray::NotificationPermission::Unknown,
            device_name_input,
            mirror_volume_input,
            mirror_wheel_input,
            manual_addr_input,
            manual_probe_connect_mesh: false,
            scroll_handles: std::cell::RefCell::new(std::collections::HashMap::new()),
            scroll_drag: None,
            scrollbars: std::cell::RefCell::new(std::collections::HashMap::new()),
            scroll_last_offset: std::cell::RefCell::new(std::collections::HashMap::new()),
            switch_paints: std::cell::RefCell::new(std::collections::HashMap::new()),
            shelf_window: None,
            shelf_visible: false,
            shelf_hide_at: None,
            update_state: UpdateState::Idle,
        };

        cx.observe_window_appearance(window, |this, _window, cx| {
            this.appearance = cx.window_appearance();
            cx.notify();
        })
        .detach();

        // Automatic re-enrollment changed the DID several times on startup and
        // left HyperOS subscriptions/share targets pointing at stale identities.
        // Keep the stable enrolled identity by default; migration is explicit
        // opt-in only for deliberate experiments.
        if !cfg!(test) && std::env::var_os("MCL_AUTO_MIGRATE_IDENTITY").is_some() {
            login::migrate_platform_identity_if_needed(
                Arc::clone(&view.login_events),
                view.login_generation,
                Arc::new(|| {}),
            );
        }
        view.spawn_poller(cx);
        view
    }

    /// The tab that is showing (tests read it after a simulated click).
    #[cfg(all(test, feature = "headless-tests"))]
    fn current_tab(&self) -> Tab {
        self.tab
    }

    /// Registers the hidden shelf window created alongside the panel.
    pub(crate) fn attach_shelf(
        &mut self,
        shelf: gpui::WindowHandle<crate::drop_shelf::DropShelfView>,
    ) {
        self.shelf_window = Some(shelf);
    }

    /// Snapshot of the nearby devices for the shelf's render.
    pub(crate) fn shelf_peers(&self) -> Vec<crate::service::Discovered> {
        self.peers.clone()
    }

    /// Whether discovery is currently running (shown on the shelf).
    pub(crate) fn shelf_discovering(&self) -> bool {
        self.discovering
    }

    /// Whether the receiver service is running (shown on the shelf).
    pub(crate) fn shelf_is_running(&self) -> bool {
        self.service.is_running()
    }

    /// Starts a send initiated by dropping files on the compact send shelf.
    ///
    /// Uses the same in-process service and peer list as the main panel. If
    /// several devices are nearby the first one (same-account devices sort
    /// first) is used automatically.
    pub(crate) fn shelf_send_files(
        &mut self,
        files: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        if files.is_empty() {
            return Err("只能发送常规文件".to_owned());
        }
        if self.service.is_busy() {
            return Err("已有任务正在进行，请稍候再试".to_owned());
        }
        let Some(peer) = self.peers.first().cloned() else {
            if self.service.is_running() && !self.discovering && self.service.discover() {
                self.discovering = true;
            }
            return Err("未发现附近的小米设备，请先打开手机上的「小米互传」".to_owned());
        };
        let count = files.len();
        let label = if count == 1 {
            files[0].file_name().map_or_else(
                || "文件".to_owned(),
                |name| name.to_string_lossy().into_owned(),
            )
        } else {
            format!("{count} 个文件")
        };
        self.pending_send_name.clone_from(&label);
        if !self.service.send(&peer, files) {
            return Err("发送失败：接收服务未启动或正忙".to_owned());
        }
        self.log.push(LogEntry::info(format!(
            "正在发送 {label} 到 {}…",
            peer.name
        )));
        self.shelf_hide_at = Some(Instant::now() + Duration::from_millis(2400));
        cx.notify();
        Ok(format!("正在发送 {label} 到 {}…", peer.name))
    }

    /// Background poll loop that folds worker events into the view.
    ///
    /// 60ms rather than 150ms: the tray's show/hide requests are picked up
    /// here, and the open/close animations should start on the click, not a
    /// sixth of a second later. The tick only swaps two atomics and drains a
    /// usually-empty event queue. The timer is the executor's, not smol's, so
    /// a test clock can advance it.
    fn spawn_poller(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let _ = this.update(cx, |view, cx| {
                    let mut changed = view.poll();
                    changed |= view.advance_app_launches(cx);
                    changed |= view.reconcile_media_windows(cx);
                    changed |= view.tick_scrollbars(cx);
                    for activation in crate::tray::take_toast_activations() {
                        view.open_app_from_notification(activation, cx);
                        changed = true;
                    }
                    if let Some(tab) = crate::screenshot::take_tab_request() {
                        view.stage_screenshot(tab, cx);
                        changed = true;
                    }
                    if crate::screenshot::finished() {
                        crate::tray::hide_panel();
                        cx.quit();
                        return;
                    }
                    if crate::tray::take_show_request() {
                        // Position and size the window *before* it becomes
                        // visible: showing it first paints one frame at the
                        // creation position and then jumps (a visible flicker).
                        crate::tray::position_panel_near(crate::tray::take_click_point());
                        crate::tray::show_panel_via_existing();
                        view.reveal();
                        changed = true;
                    }
                    if crate::tray::take_hide_request() {
                        view.request_close(cx);
                    }
                    if crate::tray::take_wake_request() {
                        view.handle_system_wake();
                        changed = true;
                    }
                    let shelf_visible = crate::tray::is_shelf_window_visible();
                    if view.shelf_visible != shelf_visible {
                        view.shelf_visible = shelf_visible;
                        if !shelf_visible {
                            view.shelf_hide_at = None;
                        }
                    }
                    if crate::tray::take_shelf_show_request() {
                        if view.revealed && !view.closing && crate::tray::is_panel_window_visible()
                        {
                            // The main panel is open: keep it as the drop target
                            // and cancel any pending focus-loss close instead of
                            // covering it with the compact shelf.
                            view.auto_close_at = None;
                            view.kept_panel_for_drag = true;
                            changed = true;
                        } else {
                            crate::tray::show_shelf_window();
                            view.shelf_visible = true;
                            view.shelf_hide_at = None;
                            view.kept_panel_for_drag = false;
                            if let Some(shelf) = view.shelf_window {
                                let _ = shelf.update(cx, |shelf, _window, _cx| shelf.reset());
                            }
                            if view.peers.is_empty() && !view.discovering && view.service.discover()
                            {
                                view.discovering = true;
                            }
                            changed = true;
                        }
                    }
                    if crate::tray::take_shelf_release_request() {
                        if view.kept_panel_for_drag {
                            // Let the OLE drop finish before restoring focus.
                            view.reactivate_panel_at =
                                Some(Instant::now() + Duration::from_millis(220));
                        } else if view.shelf_visible {
                            let _ = view
                                .shelf_hide_at
                                .get_or_insert_with(|| Instant::now() + Duration::from_millis(360));
                        }
                    }
                    if view
                        .reactivate_panel_at
                        .is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        view.reactivate_panel_at = None;
                        view.kept_panel_for_drag = false;
                        if view.revealed && !view.closing {
                            crate::tray::activate_panel_window();
                        }
                    }
                    if view
                        .auto_close_at
                        .is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        view.auto_close_at = None;
                        if view.revealed
                            && !view.closing
                            && !view.panel_was_active
                            && !NATIVE_DIALOG_ACTIVE.load(Ordering::SeqCst)
                        {
                            view.request_close(cx);
                        }
                    }
                    if view
                        .shelf_hide_at
                        .is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        view.shelf_hide_at = None;
                        crate::tray::hide_shelf_window();
                        view.shelf_visible = false;
                        changed = true;
                    }
                    if view.shelf_visible
                        && let Some(shelf) = view.shelf_window
                    {
                        let _ = shelf.update(cx, |_shelf, _window, cx| cx.notify());
                    }
                    if changed {
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Marks the panel as shown: the next frame starts the open animation.
    fn reveal(&mut self) {
        self.revealed = true;
        self.closing = false;
        self.reveal_epoch = self.reveal_epoch.wrapping_add(1);
        self.auto_close_at = None;
        self.kept_panel_for_drag = false;
        self.reactivate_panel_at = None;
    }

    /// Dismisses the panel with the close animation, then hides the window.
    ///
    /// A close already in flight is left alone, and a reveal that lands while
    /// the animation plays wins: the pending hide then does nothing.
    pub fn request_close(&mut self, cx: &mut Context<Self>) {
        self.auto_close_at = None;
        self.reactivate_panel_at = None;
        self.kept_panel_for_drag = false;
        if self.closing {
            return;
        }
        if !self.revealed {
            // The view already believes it is hidden; make sure Win32 agrees
            // so the panel can never be left visible with no way to dismiss.
            crate::tray::hide_panel();
            schedule_idle_working_set_trim();
            return;
        }
        if !crate::tray::animations_enabled() {
            crate::tray::hide_panel();
            self.revealed = false;
            schedule_idle_working_set_trim();
            cx.notify();
            return;
        }
        self.closing = true;
        self.close_epoch = self.close_epoch.wrapping_add(1);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CLOSE_ANIMATION).await;
            let _ = this.update(cx, |view, cx| {
                if view.closing {
                    crate::tray::hide_panel();
                    view.closing = false;
                    view.revealed = false;
                    schedule_idle_working_set_trim();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Appends a log line both to the in-memory flyout and to the rotating log file.
    fn push_log(&mut self, entry: LogEntry) {
        let tag = match entry.level {
            ui::LogLevel::Info => "INFO",
            ui::LogLevel::Success => "OK",
            ui::LogLevel::Warn => "WARN",
            ui::LogLevel::Error => "ERROR",
        };
        crate::logger::write_line(tag, &entry.message);
        self.log.push(entry);
    }

    /// Monotonic seconds elapsed since this view was created (clock for `mc-core::clipboard`).
    fn now_secs(&self) -> f64 {
        self.clock_origin.elapsed().as_secs_f64()
    }

    /// Sorts `self.peers` keeping the pinned device first, then same-account peers.
    fn sort_peers_with_pin(&mut self) {
        let pinned = self.settings.pinned_did.as_deref();
        self.peers.sort_by(|a, b| {
            let a_pin = pinned.is_some_and(|p| p.eq_ignore_ascii_case(&a.did));
            let b_pin = pinned.is_some_and(|p| p.eq_ignore_ascii_case(&b.did));
            b_pin
                .cmp(&a_pin)
                .then_with(|| b.same_account.cmp(&a.same_account))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.did.cmp(&b.did))
        });
    }

    /// Toggles the pinned preferred device and persists to `settings.json`.
    fn toggle_pin_peer(&mut self, did: String, cx: &mut Context<Self>) {
        if self
            .settings
            .pinned_did
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(&did))
        {
            self.settings.pinned_did = None;
            self.push_log(LogEntry::info(format!("已取消首选设备 {did}")));
        } else {
            self.settings.pinned_did = Some(did.clone());
            self.push_log(LogEntry::info(format!("已固定首选设备 {did}")));
        }
        self.settings.save();
        self.sort_peers_with_pin();
        cx.notify();
    }

    /// Updates the advertised device name from the Settings input and restarts the service.
    fn apply_device_name(&mut self, raw: String, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.banner = Some(Banner::error("本机广播名称不能为空"));
            cx.notify();
            return;
        }
        if trimmed == self.settings.device_name {
            return;
        }
        self.settings.device_name = trimmed.to_owned();
        self.settings.save();
        self.push_log(LogEntry::success(format!(
            "本机广播名称已更新为「{trimmed}」"
        )));
        self.banner = Some(Banner::transient(
            "已保存名称",
            format!("本机广播名称已改为「{trimmed}」，正在重启服务…"),
        ));
        self.restart_service();
        cx.notify();
    }

    /// Probes a manually entered `IP:port` peer address and adds it to the device list.
    fn probe_manual_addr(&mut self, raw: String, connect_mesh: bool, cx: &mut Context<Self>) {
        let trimmed = raw.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.manual_probe_connect_mesh = connect_mesh;
        if !self.service.is_running() {
            self.banner = Some(Banner::error("请先启动接收服务后再手动连接地址"));
            cx.notify();
            return;
        }
        if self.service.probe_manual(trimmed.clone()) {
            self.push_log(LogEntry::info(format!("正在探测地址 {trimmed}…")));
        }
        cx.notify();
    }

    /// Evaluates `mc_core::clipboard::should_auto_connect` and initiates mesh connection when due.
    fn maybe_auto_connect_clipboard(&mut self) {
        let demand = match (self.settings.clipboard, self.settings.notification_sync) {
            (false, false) => ConnectionDemand::None,
            (true, false) => ConnectionDemand::ClipboardOnly,
            (false, true) => ConnectionDemand::NotificationOnly,
            (true, true) => ConnectionDemand::Both,
        };
        let cert_enrolled = self.account_name.is_some()
            && !self.account_hash.is_empty()
            && self.account_hash != "0000";
        let conditions = AutoConnectConditions {
            connection_demand: demand,
            service_running: self.service.is_running(),
            mirror_open: self.media_session_active(),
            attempt: ConnectionAttempt {
                connecting: self.clipboard_connecting,
                user_disconnected: self.clipboard_user_disconnected,
            },
            account: AccountPrerequisites {
                use_account: self.settings.use_account,
                cert_enrolled,
            },
            service_link: ServiceLinkState {
                clipboard_active: self.mesh_synced,
                mesh_synced: self.mesh_synced,
            },
        };
        if !should_auto_connect(&self.clipboard_retry, &conditions, self.now_secs()) {
            return;
        }
        let mesh_peer = self
            .peers
            .iter()
            .find(|peer| peer.same_account)
            .and_then(|peer| {
                format!("{}:{}", peer.ip, peer.port)
                    .parse::<std::net::SocketAddr>()
                    .ok()
            });
        if let Some(addr) = mesh_peer
            && self.service.connect_mesh(addr)
        {
            self.clipboard_connecting = true;
            self.clipboard_connect_started = Some(Instant::now());
            self.push_log(LogEntry::info(format!(
                "正在建立同账号剪贴板连接（{addr}）…"
            )));
        }
    }

    /// Manually connects the `00150323` clipboard mesh to the preferred same-account peer
    /// (or the address typed in the manual address box).
    fn manual_connect_clipboard(&mut self, cx: &mut Context<Self>) {
        if !self.service.is_running() {
            self.banner = Some(Banner::error("请先启动接收服务"));
            cx.notify();
            return;
        }
        self.clipboard_user_disconnected = false;
        self.clipboard_retry
            .apply(ClipboardRetryEvent::ManualConnect, self.now_secs());
        let manual = self.manual_addr_input.read(cx).text().trim().to_owned();
        if !manual.is_empty() {
            if let Ok(addr) = manual.parse::<std::net::SocketAddr>() {
                if self.service.connect_mesh(addr) {
                    self.clipboard_connecting = true;
                    self.clipboard_connect_started = Some(Instant::now());
                    self.push_log(LogEntry::info(format!("正在手动连接剪贴板 {addr}…")));
                }
                cx.notify();
                return;
            }
            self.probe_manual_addr(manual, true, cx);
            return;
        }
        let mesh_peer = self
            .peers
            .iter()
            .find(|peer| peer.same_account)
            .and_then(|peer| {
                format!("{}:{}", peer.ip, peer.port)
                    .parse::<std::net::SocketAddr>()
                    .ok()
            });
        if let Some(addr) = mesh_peer {
            if self.service.connect_mesh(addr) {
                self.clipboard_connecting = true;
                self.clipboard_connect_started = Some(Instant::now());
                self.push_log(LogEntry::info(format!("正在连接同账号剪贴板 {addr}…")));
            }
        } else {
            self.banner = Some(Banner::error(
                "未发现同账号手机，请先刷新设备或填写手机 IP:端口",
            ));
        }
        cx.notify();
    }

    /// Manually disconnects the clipboard mesh and inhibits auto-reconnect until re-enabled.
    fn manual_disconnect_clipboard(&mut self, cx: &mut Context<Self>) {
        mc_core::peers::release_connected_endpoints(&mut self.peers, None);
        self.clipboard_user_disconnected = true;
        self.clipboard_connecting = false;
        self.clipboard_connect_started = None;
        self.mesh_synced = false;
        self.mesh_peer_did = None;
        let _ = self.service.disconnect_mesh();
        self.push_log(LogEntry::info("已手动断开跨设备剪贴板连接"));
        cx.notify();
    }

    /// Pauses the same-account Mesh while a mirror or phone-camera session is
    /// open, matching the macOS client. The phone's DevRepo can only hold one
    /// immutable device type per DID at a time: keeping the notification Mesh
    /// (`TYPE_PAD`) alive alongside the cast primary (`TYPE_COMPUTER`) makes
    /// HyperOS reject synergy or tear down the mirror when the type changes.
    /// Closing the last media window reconnects the Mesh and resubscribes
    /// notifications automatically.
    ///
    /// Always queue `DisconnectMesh`: an inbound phone link can exist even
    /// when the optimistic `mesh_synced` flag is false. Wait briefly after a
    /// successful command so the receiver's persisted offline transition
    /// reaches the phone before the camera/mirror primary starts handshaking.
    fn pause_mesh_for_media(&mut self) {
        let was_active = self.mesh_synced || self.clipboard_connecting;
        let disconnect_sent = self.service.disconnect_mesh();
        mc_core::peers::release_connected_endpoints(&mut self.peers, None);
        self.mesh_synced = false;
        self.mesh_peer_did = None;
        self.clipboard_connecting = false;
        self.clipboard_connect_started = None;
        if was_active {
            self.push_log(LogEntry::info(
                "投屏/相机期间已暂停同账号同步连接，结束后自动恢复",
            ));
        }
        if disconnect_sent {
            std::thread::sleep(Duration::from_millis(80));
        }
    }

    /// Whether a mirror, camera, app window or pending launch owns the media slot.
    fn media_session_active(&self) -> bool {
        !self.mirror_windows.is_empty()
            || !self.camera_windows.is_empty()
            || !self.pending_app_windows.is_empty()
            || self.app_windows_opening > 0
    }

    /// Periodic mDNS/unicast discovery is only safe while no same-account Mesh
    /// is synced, no outbound Mesh handshake is in flight, and no media primary
    /// owns the phone's DID route.
    fn mesh_discovery_due(&self, now: Instant) -> bool {
        !self.mesh_synced
            && !self.clipboard_connecting
            && !self.media_session_active()
            && !self.discovering
            && self
                .next_mesh_discovery_at
                .is_some_and(|deadline| now >= deadline)
    }

    /// After Windows wakes from sleep/hibernation, the phone may have switched
    /// networks or UDP ports while the old UDP session looks half-open. Tear
    /// down stale Mesh state, reset the reconnect window, and trigger discovery.
    fn handle_system_wake(&mut self) {
        if !self.service.is_running()
            || self.media_session_active()
            || self.clipboard_user_disconnected
            || !(self.settings.clipboard || self.settings.notification_sync)
        {
            return;
        }
        let _ = self.service.disconnect_mesh();
        mc_core::peers::release_connected_endpoints(&mut self.peers, None);
        self.mesh_synced = false;
        self.mesh_peer_did = None;
        self.clipboard_connecting = false;
        self.clipboard_connect_started = None;
        self.clipboard_retry
            .apply(ClipboardRetryEvent::PeerDisconnected, self.now_secs());
        if !self.discovering && self.service.discover() {
            self.discovering = true;
            self.next_mesh_discovery_at = Some(Instant::now() + Duration::from_secs(8));
        }
        self.push_log(LogEntry::info(
            "系统已从休眠唤醒，正在重新发现设备并恢复同步连接…",
        ));
    }

    /// Prunes closed mirror/camera windows and schedules clipboard resumption once all close.
    fn reconcile_media_windows(&mut self, cx: &mut Context<Self>) -> bool {
        self.mirror_windows
            .retain(|(_, handle)| handle.update(cx, |_, _, _| {}).is_ok());
        self.camera_windows
            .retain(|(_, handle)| handle.update(cx, |_, _, _| {}).is_ok());
        let any_open = !self.mirror_windows.is_empty() || !self.camera_windows.is_empty();
        // A direct app-window launch already owns a mirror session while it
        // waits for the phone to unlock; keep the clipboard mesh paused too.
        let any_media =
            any_open || !self.pending_app_windows.is_empty() || self.app_windows_opening > 0;
        MEDIA_ACTIVE.store(usize::from(any_media), Ordering::Release);
        if self.had_media_window && !any_media {
            self.had_media_window = false;
            self.clipboard_retry
                .apply(ClipboardRetryEvent::ResumeAfterMirror, self.now_secs());
            self.push_log(LogEntry::info(
                "投屏/相机窗口已关闭，即将恢复同账号同步连接与通知订阅",
            ));
            schedule_idle_working_set_trim();
            return true;
        }
        self.had_media_window = any_media;
        if !any_media {
            self.maybe_auto_connect_clipboard();
        }
        false
    }

    fn build_mirror_options(&self, peer: &Peer) -> Option<mc_daemon::native_mirror::MirrorOptions> {
        let ip = peer.ip.parse::<std::net::IpAddr>().ok()?;
        let (identity, identity_bundle) = self.service.mirror_identity();
        let trust_pub = self
            .settings
            .windows_hello_unlock
            .then(|| crate::trust::load_public_key_pkcs1(&crate::trust::default_key_path()))
            .flatten();
        let hello_avail =
            self.settings.windows_hello_unlock && crate::trust::is_windows_hello_available();
        let reporting_service = self.service.event_reporter();
        Some(mc_daemon::native_mirror::MirrorOptions {
            identity,
            name: self.settings.device_name.clone(),
            peer: std::net::SocketAddr::new(ip, peer.port),
            identity_bundle,
            width: 1080,
            height: 2400,
            duration: None,
            trust_rsa_pub_pkcs1: trust_pub,
            touch_id_available: hello_avail,
            inbox_dir: Some(self.settings.inbox_dir()),
            on_file_received: Some(Arc::new(move |path, name, bytes| {
                reporting_service.report_received_file(path, name, bytes);
            })),
        })
    }

    fn current_app_display_scale(&self) -> AppDisplayScale {
        AppDisplayScale::parse(&self.settings.app_display_scale).unwrap_or_default()
    }

    /// Applies and persists mouse-wheel pixels per line to all open windows.
    fn set_mirror_wheel_lines(&mut self, pixels: u32, cx: &mut Context<Self>) {
        let pixels = pixels.clamp(
            mc_mirror::input::MIN_WHEEL_SWIPE_PIXELS_PER_LINE,
            mc_mirror::input::MAX_WHEEL_SWIPE_PIXELS_PER_LINE,
        );
        self.settings.mirror_wheel_pixels_per_line = pixels;
        self.mirror_wheel_pixels_per_line
            .store(pixels, Ordering::Relaxed);
        self.settings.save();
        self.mirror_wheel_input.update(cx, |input, cx| {
            input.set_text(pixels.to_string(), cx);
        });
    }

    /// Parses the wheel sensitivity input; invalid values revert.
    fn apply_mirror_wheel_input(&mut self, raw: String, cx: &mut Context<Self>) {
        match raw.trim().parse::<u32>() {
            Ok(requested) => {
                let pixels = requested.clamp(
                    mc_mirror::input::MIN_WHEEL_SWIPE_PIXELS_PER_LINE,
                    mc_mirror::input::MAX_WHEEL_SWIPE_PIXELS_PER_LINE,
                );
                self.set_mirror_wheel_lines(pixels, cx);
            }
            Err(_) => {
                let current = self.settings.mirror_wheel_pixels_per_line.to_string();
                self.mirror_wheel_input.update(cx, |input, cx| {
                    input.set_text(current, cx);
                });
                self.push_log(LogEntry::warn(
                    "滚轮速度需要输入 1–1024 的整数（手机像素/行）",
                ));
            }
        }
        cx.notify();
    }

    /// Applies and persists a 0–100 local mirror-volume percentage, updating
    /// open mirror windows and subscreens live through their shared atomic.
    fn set_mirror_volume_percent(&mut self, percent: u32, cx: &mut Context<Self>) {
        let max_percent = mirror_volume_percent(MAX_MIRROR_VOLUME);
        let percent = percent.min(max_percent);
        let volume = f32::from(u16::try_from(percent).unwrap_or(u16::MAX)) / 100.0;
        self.settings.mirror_default_volume = volume;
        self.mirror_default_volume
            .store(volume.to_bits(), Ordering::Relaxed);
        self.settings.save();
        self.mirror_volume_input.update(cx, |input, cx| {
            input.set_text(percent.to_string(), cx);
        });
    }

    /// Parses and applies the Settings volume input (`0`–`100`, optional `%`);
    /// invalid text reverts and is reported in the log.
    fn apply_mirror_volume_input(&mut self, raw: String, cx: &mut Context<Self>) {
        let cleaned = raw.trim().trim_end_matches('%').trim();
        let max_percent = mirror_volume_percent(MAX_MIRROR_VOLUME);
        match cleaned.parse::<u32>() {
            Ok(requested) => {
                if requested > max_percent {
                    self.push_log(LogEntry::warn(format!(
                        "音量超出范围，已限制为 {max_percent}%"
                    )));
                }
                self.set_mirror_volume_percent(requested, cx);
            }
            Err(_) => {
                let current = mirror_volume_percent(self.settings.effective_mirror_volume());
                self.mirror_volume_input.update(cx, |input, cx| {
                    input.set_text(current.to_string(), cx);
                });
                self.push_log(LogEntry::warn(format!(
                    "音量需要输入 0–{max_percent} 的整数百分比"
                )));
            }
        }
        cx.notify();
    }

    /// Checks whether the Windows OEM HEVC Video Extension is installed; if absent,
    /// surfaces a warning banner with a one-click Microsoft Store link and returns `false`.
    fn check_hevc_and_warn(&mut self, cx: &mut Context<Self>) -> bool {
        let available = crate::mirror::decoder::is_hevc_decoder_available();
        if !available {
            self.banner = Some(Banner::warning_with_action(
                "未安装 HEVC 视频扩展",
                "未检测到 Windows HEVC 解码器（OEM 扩展），若手机发送 HEVC 画面将无法解码。",
                "前往 Microsoft Store 安装",
                crate::mirror::decoder::HEVC_EXTENSION_STORE_URL,
            ));
            self.push_log(LogEntry::warn(
                "未检测到 Windows HEVC 视频扩展，请前往 Microsoft Store 安装 OEM HEVC 扩展",
            ));
            cx.notify();
        }
        available
    }

    /// Closes any open recent-apps picker window.
    fn close_app_pickers(&mut self, cx: &mut Context<Self>) {
        let handles = std::mem::take(&mut self.app_picker_windows);
        for (_, handle) in handles {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    /// Closes pickers just after the current effect cycle. A picker's own
    /// click/key listener is still updating its entity while it calls back into
    /// `start_app_window`, so closing the handle synchronously would re-enter
    /// that entity update.
    fn schedule_close_app_pickers(&mut self, cx: &mut Context<Self>) {
        if self.app_picker_windows.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1))
                .await;
            let _ = this.update(cx, |this, cx| this.close_app_pickers(cx));
        })
        .detach();
    }

    /// Shows the compact recent-apps picker for「独立应用」without opening or
    /// raising the phone-screen mirror window (macOS `RecentAppsView` parity).
    /// Choosing an app later calls [`Self::start_app_window`], which uses a
    /// private hidden primary session or the already-open mirror as host.
    fn start_independent_app_picker(&mut self, peer: Peer, cx: &mut Context<Self>) {
        if let Some((_, handle)) = self
            .app_picker_windows
            .iter()
            .find(|(did, _)| did == &peer.did)
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            return;
        }
        self.close_app_pickers(cx);
        let Some(options) = self.build_mirror_options(&peer) else {
            self.push_log(LogEntry::warn(format!(
                "无法打开独立应用选择器：{} 地址无效",
                peer.ip
            )));
            return;
        };
        let root = cx.weak_entity();
        let callback_peer = peer.clone();
        let on_open: crate::mirror::picker::OpenAppCallback =
            Rc::new(move |package, label, app: &mut gpui::App| {
                if let Some(root) = root.upgrade() {
                    let peer = callback_peer.clone();
                    root.update(app, |this, cx| {
                        this.start_app_window(peer.clone(), package.clone(), label.clone(), cx);
                    });
                }
            });
        let title = format!("独立应用 · {}", peer.name);
        let bounds = cx.primary_display().map_or_else(
            || {
                gpui::Bounds::new(
                    gpui::point(px(240.), px(180.)),
                    gpui::size(px(380.), px(430.)),
                )
            },
            |display| {
                let display = display.visible_bounds();
                gpui::Bounds::new(
                    gpui::point(
                        display.origin.x + (display.size.width - px(380.)) / 2.,
                        display.origin.y + (display.size.height - px(430.)) / 2.,
                    ),
                    gpui::size(px(380.), px(430.)),
                )
            },
        );
        let peer_name = peer.name.clone();
        let did = peer.did.clone();
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui::size(px(340.), px(390.))),
                is_resizable: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|cx| {
                    crate::mirror::picker::AppPickerView::new(options, peer_name, on_open, cx)
                })
            },
        );
        cx.spawn(async move |this, cx| match opened.await {
            Ok(handle) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_picker_windows
                        .retain(|(_, handle)| handle.update(cx, |_, _, _| {}).is_ok());
                    this.app_picker_windows.push((did.clone(), handle));
                    cx.notify();
                });
            }
            Err(error) => {
                let _ = this.update(cx, |this, cx| {
                    this.push_log(LogEntry::error(format!("无法打开独立应用选择器：{error}")));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens the mirror window for a phone, or raises it when already open.
    ///
    /// With `open_app_picker`, the window also opens the recent-apps drawer so
    /// the device-card「独立应用」entry goes straight to choosing a phone app.
    /// The window owns the session: closing it tears the control channel down.
    fn start_mirror(&mut self, peer: Peer, open_app_picker: bool, cx: &mut Context<Self>) {
        if let Some((_, handle)) = self.mirror_windows.iter().find(|(did, _)| *did == peer.did)
            && handle
                .update(cx, |view, window, cx| {
                    window.activate_window();
                    if open_app_picker {
                        view.open_app_picker(cx);
                    }
                })
                .is_ok()
        {
            return;
        }
        let Some(options) = self.build_mirror_options(&peer) else {
            self.push_log(LogEntry::warn(format!("无法投屏到 {}：地址无效", peer.ip)));
            return;
        };
        let hevc_available = self.check_hevc_and_warn(cx);
        self.pause_mesh_for_media();
        let query_opts = options.clone();
        let session = crate::mirror::MirrorSession::start(
            options,
            gpui::size(420, 880),
            self.settings.mirror_default_volume,
        );
        let title = format!("投屏 · {}", peer.name);
        let config = crate::mirror::view::MirrorWindowConfig {
            title: title.clone(),
            peer_name: peer.name.clone(),
            initial_volume: self.settings.mirror_default_volume,
            wheel_pixels_per_line: Arc::clone(&self.mirror_wheel_pixels_per_line),
            default_volume: Arc::clone(&self.mirror_default_volume),
            inbox_dir: self.settings.inbox_dir(),
            is_app_window: false,
            display_scale: self.current_app_display_scale(),
            windows_hello_enabled: self.settings.windows_hello_unlock,
            hevc_available,
            query_options: Some(query_opts),
            on_scale_changed: Some(Arc::new(|scale: AppDisplayScale| {
                let mut s = Settings::load();
                s.app_display_scale = scale.as_str().to_owned();
                s.save();
            })),
            on_show_main: None,
        };
        let bounds = cx.primary_display().map_or_else(
            || {
                gpui::Bounds::new(
                    gpui::point(px(200.), px(200.)),
                    gpui::size(px(420.), px(950.)),
                )
            },
            |display| {
                let display = display.bounds();
                gpui::Bounds::new(
                    gpui::point(
                        display.origin.x + (display.size.width - px(420.)) / 2.,
                        display.origin.y + (display.size.height - px(950.)) / 2.,
                    ),
                    gpui::size(px(420.), px(950.)),
                )
            },
        );
        self.app_windows_opening += 1;
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui::size(px(320.), px(540.))),
                is_resizable: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_window, cx| {
                cx.new(|cx| crate::mirror::view::MirrorView::with_session(session, config, cx))
            },
        );
        cx.spawn(async move |this, cx| match opened.await {
            Ok(handle) => {
                let message = format!("正在连接 {} 投屏…", peer.name);
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.mirror_windows.push((peer.did.clone(), handle));
                    this.had_media_window = true;
                    this.push_log(LogEntry::info(message));
                    if open_app_picker {
                        let _ = handle.update(cx, |view, _window, cx| view.open_app_picker(cx));
                    }
                    cx.notify();
                });
            }
            Err(error) => {
                let message = format!("无法打开投屏窗口：{error}");
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.push_log(LogEntry::error(message));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens an app-relay (empty `package`) or standalone app window directly for `peer`.
    ///
    /// The request is queued until the private primary mirror is streaming and
    /// the phone keyguard has cleared. Opening a subscreen earlier makes the
    /// phone show its lock screen (or the previous task for relay) instead of
    /// the requested app.
    fn start_app_window(
        &mut self,
        peer: Peer,
        package: String,
        app_label: String,
        cx: &mut Context<Self>,
    ) {
        // Choosing in (or otherwise launching after) the compact picker closes it.
        self.schedule_close_app_pickers(cx);
        // If the phone is already mirrored, route the app/relay request
        // through that primary session. Besides avoiding a second phone
        // mirror connection, its view already owns the keyguard/Windows Hello
        // flow and will open the subscreen once the phone is unlocked.
        let package_for_view = package.clone();
        let label_for_view = app_label.clone();
        if let Some((_, handle)) = self.mirror_windows.iter().find(|(key, _)| key == &peer.did)
            && handle
                .update(cx, |view, window, cx| {
                    window.activate_window();
                    view.request_subscreen(package_for_view, label_for_view, cx);
                })
                .is_ok()
        {
            return;
        }
        let Some(options) = self.build_mirror_options(&peer) else {
            self.push_log(LogEntry::warn(format!(
                "无法打开应用窗口：{} 地址无效",
                peer.ip
            )));
            return;
        };
        let hevc_available = self.check_hevc_and_warn(cx);
        self.pause_mesh_for_media();
        let scale = self.current_app_display_scale();
        let viewport = initial_app_viewport(scale);
        let primary = crate::mirror::MirrorSession::start(options, gpui::size(420, 880), 0.0);
        let Some(opener) = primary.link().open_subscreen.clone() else {
            return;
        };
        let volume = self.settings.mirror_default_volume;
        let host = primary.start_app_host(self.settings.windows_hello_unlock);
        let pending = PendingAppWindow {
            peer,
            package,
            app_label,
            primary,
            opener,
            host,
            viewport,
            scale,
            volume,
            fit: gpui::size(960, 640),
            hevc_available,
            started_at: Instant::now(),
        };
        self.push_log(LogEntry::info(format!(
            "正在打开 {} 独立应用窗口，等待手机投屏就绪…",
            pending.label()
        )));
        self.pending_app_windows.push(pending);
        cx.notify();
    }

    /// Advances queued direct app-window launches once their private primary
    /// session is streaming and the phone is unlocked.
    fn advance_app_launches(&mut self, cx: &mut Context<Self>) -> bool {
        if self.pending_app_windows.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut changed = false;
        let mut index = 0;
        while index < self.pending_app_windows.len() {
            let status = self.pending_app_windows[index]
                .host
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            if let Some(reason) = status.stopped.clone() {
                let pending = self.pending_app_windows.remove(index);
                self.banner = Some(Banner::error(format!(
                    "无法打开 {}：{reason}",
                    pending.label()
                )));
                self.push_log(LogEntry::error(format!("独立应用窗口失败：{reason}")));
                changed = true;
                continue;
            }
            if status.ready() {
                let pending = self.pending_app_windows.remove(index);
                match (pending.opener)(
                    pending.package.clone(),
                    pending.viewport,
                    pending.volume,
                    pending.fit,
                ) {
                    Ok(subscreen) => self.open_app_subscreen_window(pending, subscreen, cx),
                    Err(error) => {
                        self.banner = Some(Banner::error(format!("无法启动独立应用窗口：{error}")));
                        self.push_log(LogEntry::error(format!("独立应用窗口失败：{error}")));
                    }
                }
                changed = true;
                continue;
            }
            if now.duration_since(self.pending_app_windows[index].started_at)
                >= Duration::from_secs(25)
            {
                let pending = self.pending_app_windows.remove(index);
                let reason = if status.authenticating {
                    "等待 Windows Hello 解锁确认超时，请重试"
                } else if status.locked {
                    "手机仍处于锁屏状态，请先解锁手机；首次使用需先在手机上完成跨端解锁绑定"
                } else {
                    "等待手机投屏就绪超时，请确认手机已允许投屏并保持解锁"
                };
                self.banner = Some(Banner::error(format!(
                    "无法打开 {}：{reason}",
                    pending.label()
                )));
                self.push_log(LogEntry::error(format!("独立应用窗口失败：{reason}")));
                changed = true;
                continue;
            }
            index += 1;
        }
        changed
    }

    /// Creates the visible app window after its subscreen request succeeded.
    fn open_app_subscreen_window(
        &mut self,
        pending: PendingAppWindow,
        subscreen: crate::mirror::SubscreenSession,
        cx: &mut Context<Self>,
    ) {
        let PendingAppWindow {
            peer,
            app_label,
            primary,
            scale,
            volume,
            hevc_available,
            ..
        } = pending;
        let title = if app_label.is_empty() {
            format!("应用接力 · {}", peer.name)
        } else {
            format!("{app_label} · {}", peer.name)
        };
        let config = crate::mirror::view::MirrorWindowConfig {
            title: title.clone(),
            peer_name: peer.name.clone(),
            initial_volume: volume,
            wheel_pixels_per_line: Arc::clone(&self.mirror_wheel_pixels_per_line),
            default_volume: Arc::clone(&self.mirror_default_volume),
            inbox_dir: self.settings.inbox_dir(),
            is_app_window: true,
            display_scale: scale,
            windows_hello_enabled: self.settings.windows_hello_unlock,
            hevc_available,
            query_options: None,
            on_scale_changed: Some(Arc::new(|next_scale: AppDisplayScale| {
                let mut s = Settings::load();
                s.app_display_scale = next_scale.as_str().to_owned();
                s.save();
            })),
            on_show_main: None,
        };
        let bounds = gpui::Bounds::new(
            gpui::point(px(160.), px(120.)),
            gpui::size(
                px(crate::mirror::view::APP_WINDOW_WIDTH),
                px(crate::mirror::view::APP_WINDOW_HEIGHT),
            ),
        );
        let did = peer.did.clone();
        self.app_windows_opening += 1;
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui::size(px(360.), px(360.))),
                is_resizable: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_window, cx| {
                cx.new(|cx| {
                    crate::mirror::view::MirrorView::with_subscreen(
                        subscreen,
                        Some(primary),
                        config,
                        cx,
                    )
                })
            },
        );
        cx.spawn(async move |this, cx| match opened.await {
            Ok(handle) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.mirror_windows.push((format!("app:{did}"), handle));
                    this.had_media_window = true;
                    this.push_log(LogEntry::info(format!(
                        "已打开独立应用窗口（{}）",
                        peer.name
                    )));
                    cx.notify();
                });
            }
            Err(error) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.push_log(LogEntry::error(format!("无法创建独立应用窗口：{error}")));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Handles clicking a synced Windows Toast phone notification by launching
    /// the corresponding phone application in a standalone window.
    fn open_app_from_notification(
        &mut self,
        activation: crate::tray::ToastActivation,
        cx: &mut Context<Self>,
    ) {
        if activation.package_name.is_empty() {
            return;
        }
        let target_peer = self
            .peers
            .iter()
            .find(|p| {
                !activation.peer_did.is_empty() && p.did.eq_ignore_ascii_case(&activation.peer_did)
            })
            .cloned()
            .or_else(|| {
                let addr = activation.peer_addr.parse::<std::net::SocketAddr>().ok()?;
                Some(Peer {
                    did: activation.peer_did.clone(),
                    name: "小米手机".to_owned(),
                    ip: addr.ip().to_string(),
                    port: addr.port(),
                    same_account: true,
                    source: mc_core::peers::PeerSource::Connected,
                })
            })
            .or_else(|| self.peers.iter().find(|p| p.same_account).cloned());
        if let Some(peer) = target_peer {
            self.start_app_window(peer, activation.package_name, activation.app_name, cx);
        } else {
            self.push_log(LogEntry::warn("点击通知打开应用失败：未找到目标同账号手机"));
        }
    }

    /// Opens the live native phone camera preview window for a same-account peer.
    fn start_camera(&mut self, peer: Peer, cx: &mut Context<Self>) {
        if let Some((_, handle)) = self.camera_windows.iter().find(|(did, _)| *did == peer.did)
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            return;
        }
        let Ok(ip) = peer.ip.parse::<std::net::IpAddr>() else {
            self.push_log(LogEntry::warn(format!(
                "无法打开手机相机：{} 地址无效",
                peer.ip
            )));
            return;
        };
        let (identity, Some(bundle)) = self.service.mirror_identity() else {
            self.banner = Some(Banner::error("手机相机需要登录同一小米账号并签发设备证书"));
            cx.notify();
            return;
        };
        let hevc_available = self.check_hevc_and_warn(cx);
        self.pause_mesh_for_media();
        let title = format!("手机相机 · {}", peer.name);
        let session = crate::camera::CameraSession::start(
            identity,
            self.settings.device_name.clone(),
            std::net::SocketAddr::new(ip, peer.port),
            bundle,
            gpui::size(960, 540),
        );
        let bounds = gpui::Bounds::new(
            gpui::point(px(180.), px(140.)),
            gpui::size(px(960.), px(600.)),
        );
        let view_title = title.clone();
        self.app_windows_opening += 1;
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui::size(px(480.), px(360.))),
                is_resizable: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|cx| {
                    crate::camera::view::CameraView::with_session(
                        view_title,
                        session,
                        hevc_available,
                        cx,
                    )
                })
            },
        );
        cx.spawn(async move |this, cx| match opened.await {
            Ok(handle) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.camera_windows.push((peer.did.clone(), handle));
                    this.had_media_window = true;
                    this.push_log(LogEntry::info(format!("正在连接 {} 手机相机…", peer.name)));
                    cx.notify();
                });
            }
            Err(error) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.push_log(LogEntry::error(format!("无法打开手机相机窗口：{error}")));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Starts the receiver with the current settings, logging the outcome.
    fn start_service(&mut self) {
        if !SERVICE_ENABLED.load(Ordering::SeqCst) {
            self.push_log(LogEntry::warn("接收服务已在测试中停用，未启动"));
            return;
        }
        match self.service.start(
            &self.settings.device_name,
            self.settings.inbox_dir(),
            self.settings.clipboard,
            self.settings.listen_port,
            self.settings.notification_sync,
            self.settings.use_account,
        ) {
            Ok(true) => {
                self.push_log(LogEntry::info("正在启动互传接收服务…"));
                mc_core::peers::release_connected_endpoints(&mut self.peers, None);
                self.clipboard_retry
                    .apply(ClipboardRetryEvent::ServiceStarted, self.now_secs());
                self.clipboard_connecting = false;
                self.clipboard_connect_started = None;
                self.mesh_synced = false;
                self.mesh_peer_did = None;
                if self.settings.windows_hello_unlock {
                    let pub_hex =
                        crate::trust::load_public_key_hex(&crate::trust::default_key_path());
                    let avail = crate::trust::is_windows_hello_available();
                    let _ = self.service.update_trust_capability(pub_hex, avail);
                }
                if self.settings.notification_sync {
                    self.notification_sync.state = "waiting_mesh".to_owned();
                }
            }
            Ok(false) => {
                // A live worker already owns the receiver; never claim to have
                // started a second one.
            }
            Err(error) => self.push_log(LogEntry::error(format!("启动失败：{error}"))),
        }
    }

    /// Clears receiver-derived UI state after its worker has exited.
    fn reset_service_runtime(&mut self) {
        self.status = Status::Stopped;
        self.peers.clear();
        self.discovering = false;
        self.next_mesh_discovery_at = None;
        self.clipboard_connecting = false;
        self.clipboard_connect_started = None;
        self.mesh_synced = false;
        self.mesh_peer_did = None;
        self.did.clear();
        self.account_hash.clear();
        self.notification_sync = NotificationSync::default();
    }

    /// Folds pending worker events into the view; returns whether it changed.
    fn poll(&mut self) -> bool {
        let mut changed = false;
        if self.banner.as_ref().is_some_and(Banner::expired) {
            self.banner = None;
            changed = true;
        }
        if PICK_DONE.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let picked = PICK_RESULT.lock().ok().and_then(|mut guard| guard.take());
            match picked {
                Some(Some(dir)) => {
                    self.settings.inbox_dir = Some(dir.clone());
                    self.settings.save();
                    self.log
                        .push(LogEntry::success(format!("接收目录已改为 {dir}")));
                    // Deliberately NOT restarting the receiver: the phone
                    // keeps dialling the port it discovered, so a restart drops
                    // its next share. The inbox path is only read when a file
                    // lands, so persisting it is enough.
                    changed = true;
                }
                Some(None) => {
                    self.log.push(LogEntry::warn("已取消选择接收目录"));
                    changed = true;
                }
                None => {}
            }
        }
        if FILES_DONE.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let picked = FILES_RESULT.lock().ok().and_then(|mut guard| guard.take());
            if let Some(picked) = picked
                && !picked.is_empty()
            {
                self.picked = picked;
                self.log.push(LogEntry::info(format!(
                    "已选择 {} 个文件，点击附近设备发送",
                    self.picked.len()
                )));
                changed = true;
            }
        }
        if UPDATE_DONE.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let result = UPDATE_RESULT.lock().ok().and_then(|mut guard| guard.take());
            if let Some(result) = result {
                self.update_state = match result {
                    Ok(release) => {
                        if crate::update::is_newer(&release.tag, env!("CARGO_PKG_VERSION")) {
                            UpdateState::Available {
                                version: release.tag,
                                url: release.html_url,
                            }
                        } else {
                            UpdateState::UpToDate(release.tag)
                        }
                    }
                    Err(error) => UpdateState::Failed(error),
                };
                changed = true;
            }
        }
        for event in self.service.drain() {
            changed = true;
            match event {
                ServiceEvent::Started {
                    port,
                    did,
                    account_hash,
                } => {
                    self.status = Status::Running(port);
                    self.did = did;
                    self.account_hash = account_hash;
                    // The identity is registered by now, so the device list
                    // can fill itself in without waiting for a click.
                    if self.service.discover() {
                        self.discovering = true;
                    }
                    self.next_mesh_discovery_at = Some(Instant::now() + Duration::from_secs(8));
                    self.log
                        .push(LogEntry::success(format!("服务已启动，UDP 端口 {port}")));
                }
                ServiceEvent::Stopped => {
                    self.reset_service_runtime();
                    self.push_log(LogEntry::warn("服务已停止"));
                }
                ServiceEvent::WorkerError(error) => self.push_log(LogEntry::error(error)),
                ServiceEvent::FileReceived { path, name, bytes } => {
                    let size = format_bytes(bytes);
                    self.transfers.insert(
                        0,
                        Transfer {
                            direction: Direction::Inbound,
                            name: name.clone(),
                            size: size.clone(),
                            peer: None,
                            path: Some(path),
                        },
                    );
                    self.transfers.truncate(50);
                    self.push_log(LogEntry::success(format!("已接收 {name}（{size}）")));
                    self.banner = Some(Banner::transient(
                        "已接收文件",
                        format!("{name} · {size}，已保存到接收目录"),
                    ));
                    // Windows notification so a transfer is visible even when
                    // the panel is hidden in the tray.
                    crate::tray::notify("已接收文件", &format!("{name} · {}", format_bytes(bytes)));
                }
                ServiceEvent::PeerConnected {
                    did, same_account, ..
                } => {
                    // The peer accepted a connection at the currently
                    // displayed endpoint for this DID. Remember it as
                    // connected so a later discovery refresh cannot replace
                    // that endpoint solely by DID while the link is alive.
                    if let Some(peer) = self
                        .peers
                        .iter_mut()
                        .find(|peer| peer.did.eq_ignore_ascii_case(&did))
                    {
                        peer.source = mc_core::peers::PeerSource::Connected;
                    }
                    self.push_log(LogEntry::info(format!(
                        "设备已连接：{did}{}",
                        if same_account { "（同账号）" } else { "" }
                    )));
                }
                ServiceEvent::PeerDisconnected { did } => {
                    mc_core::peers::release_connected_endpoints(&mut self.peers, Some(&did));
                    // Discovery can report unrelated devices (including this
                    // host's own stale ids). Only the peer that owns the live
                    // mesh may tear down clipboard/notification connection state.
                    let was_mesh_peer = self
                        .mesh_peer_did
                        .as_deref()
                        .is_some_and(|peer| peer.eq_ignore_ascii_case(&did));
                    if was_mesh_peer {
                        self.mesh_peer_did = None;
                        self.mesh_synced = false;
                        self.clipboard_connecting = false;
                        self.clipboard_connect_started = None;
                        self.clipboard_retry
                            .apply(ClipboardRetryEvent::PeerDisconnected, self.now_secs());
                    }
                    self.push_log(LogEntry::info(format!("设备已断开：{did}")));
                }
                ServiceEvent::MeshSynced { did } => {
                    self.mesh_synced = true;
                    self.mesh_peer_did = Some(did.clone());
                    self.clipboard_connecting = false;
                    self.clipboard_connect_started = None;
                    self.clipboard_retry
                        .apply(ClipboardRetryEvent::ConnectSucceeded, self.now_secs());
                    if self.settings.notification_sync
                        && self.notification_sync.state == "waiting_mesh"
                    {
                        let next = NotificationSync {
                            state: "subscribing".to_owned(),
                            subscribed_count: 0,
                            message: String::new(),
                        };
                        if next != self.notification_sync {
                            self.notification_sync = next;
                            self.push_log(LogEntry::info("通知同步：正在向手机申请通知同步…"));
                        }
                    }
                    self.push_log(LogEntry::success(format!("同账号 Mesh 已同步：{did}")));
                }
                ServiceEvent::ClipboardFailed { error } => {
                    mc_core::peers::release_connected_endpoints(&mut self.peers, None);
                    self.clipboard_connecting = false;
                    self.clipboard_connect_started = None;
                    self.mesh_synced = false;
                    self.mesh_peer_did = None;
                    self.clipboard_retry
                        .apply(ClipboardRetryEvent::ConnectFailed, self.now_secs());
                    self.push_log(LogEntry::warn(format!("剪贴板连接失败：{error}")));
                }
                ServiceEvent::PeersDiscovered { peers } => {
                    // Keep manual and live connection endpoints protected.
                    // A disconnect or failed attempt releases connection-only
                    // protection so discovery can replace a stale IP or port.
                    let peers = mc_core::peers::overlay_verified_peers(peers, &self.peers);
                    for peer in peers.iter().filter(|peer| peer.same_account) {
                        if let Some(old) = self.peers.iter().find(|old| {
                            old.did.eq_ignore_ascii_case(&peer.did)
                                && (old.ip != peer.ip || old.port != peer.port)
                        }) {
                            self.push_log(LogEntry::info(format!(
                                "设备连接地址已更新：{}:{} → {}:{}",
                                old.ip, old.port, peer.ip, peer.port
                            )));
                        }
                    }
                    let count = peers.len();
                    self.peers = peers;
                    self.sort_peers_with_pin();
                    self.discovering = false;
                    self.push_log(LogEntry::info(format!("发现 {count} 台附近设备")));
                    self.maybe_auto_connect_clipboard();
                    self.next_mesh_discovery_at = Some(Instant::now() + Duration::from_secs(8));
                }
                ServiceEvent::ManualPeerProbed { peer, error } => {
                    if let Some(peer) = peer {
                        let addr = format!("{}:{}", peer.ip, peer.port);
                        let label = peer.name.clone();
                        if let Some(existing) = self
                            .peers
                            .iter_mut()
                            .find(|p| p.did.eq_ignore_ascii_case(&peer.did))
                        {
                            *existing = peer.clone();
                        } else {
                            self.peers.push(peer.clone());
                        }
                        self.sort_peers_with_pin();
                        self.banner = Some(Banner::transient(
                            "已连接设备",
                            format!("{label}（{addr}）"),
                        ));
                        self.push_log(LogEntry::success(format!(
                            "手动探测成功：{label}（{addr}）"
                        )));
                        if self.manual_probe_connect_mesh
                            && let Ok(sock) = addr.parse::<std::net::SocketAddr>()
                        {
                            self.clipboard_user_disconnected = false;
                            if self.service.connect_mesh(sock) {
                                self.clipboard_connecting = true;
                                self.clipboard_connect_started = Some(Instant::now());
                            }
                        }
                    } else if let Some(err) = error {
                        self.banner = Some(Banner::error(err.clone()));
                        self.push_log(LogEntry::error(err));
                    }
                    self.manual_probe_connect_mesh = false;
                }
                ServiceEvent::SendFinished { files, bytes, peer } => {
                    let size = format_bytes(bytes);
                    let label = if files == 1 {
                        self.pending_send_name.clone()
                    } else {
                        format!("{files} 个文件")
                    };
                    self.transfers.insert(
                        0,
                        Transfer {
                            direction: Direction::Outbound,
                            name: label.clone(),
                            size: size.clone(),
                            peer: Some(peer.clone()),
                            path: None,
                        },
                    );
                    self.transfers.truncate(50);
                    self.pending_send_name.clear();
                    self.banner = Some(Banner::transient(
                        "已发送",
                        format!("{label} → {peer} · {size}"),
                    ));
                    self.push_log(LogEntry::success(format!(
                        "已发送 {label} 到 {peer}（{size}）"
                    )));
                }
                ServiceEvent::SendFailed(error) => {
                    self.pending_send_name.clear();
                    self.banner = Some(Banner::error(error.clone()));
                    self.push_log(LogEntry::error(error));
                }
                ServiceEvent::PhoneNotification {
                    peer_did,
                    peer_addr,
                    package_name,
                    app_name,
                    device_name,
                    title,
                    content,
                    verify_code,
                } => {
                    let copied = verify_code.as_deref().and_then(|code| {
                        // When clipboard sync is enabled, `receive_probe` has
                        // already written `code` via `apply_local_text_without_echo`
                        // (with the local-only marker and echo suppression).
                        // Writing a second time on the UI thread would contend
                        // with the worker for Win32 `OpenClipboard`.
                        if self.settings.clipboard {
                            Some(code)
                        } else {
                            SystemPasteboard::new()
                                .write_text_local_only(code)
                                .ok()
                                .map(|()| code)
                        }
                    });
                    let toast_title = if device_name.is_empty() {
                        app_name.clone()
                    } else {
                        format!("{app_name} · {device_name}")
                    };
                    let mut toast_body = if title.is_empty() {
                        content.clone()
                    } else {
                        format!("{title}\n{content}")
                    };
                    if let Some(code) = copied {
                        self.push_clipboard_log(
                            ClipboardDirection::Incoming,
                            "短信验证码已自动复制",
                            code,
                        );
                        toast_body.push_str(&format!("\n验证码 {code} 已复制到剪贴板"));
                        self.banner = Some(Banner::transient(
                            &app_name,
                            format!("验证码 {code} 已复制到剪贴板"),
                        ));
                    }
                    let activation =
                        (!package_name.is_empty()).then(|| crate::tray::ToastActivation {
                            peer_did,
                            peer_addr,
                            package_name,
                            app_name: app_name.clone(),
                        });
                    crate::tray::notify_phone_app(&toast_title, &toast_body, activation);
                    self.push_log(LogEntry::info(format!(
                        "手机通知：{app_name} {title}{}",
                        if copied.is_some() {
                            "（验证码已复制）"
                        } else {
                            ""
                        }
                    )));
                }
                ServiceEvent::TrustAuthRequest {
                    request_id,
                    operation,
                    peer_did,
                    payload_hex,
                } => {
                    self.push_log(LogEntry::info(format!(
                        "收到设备 {peer_did} 的跨端解锁请求（{operation}）"
                    )));
                    let require_hello = self.settings.windows_hello_unlock;
                    let outcome = crate::trust::handle_request(
                        &crate::trust::default_key_path(),
                        &operation,
                        &payload_hex,
                        require_hello,
                    );
                    let _ = self.service.submit_trust_response(
                        request_id,
                        outcome.ok,
                        outcome.data_hex,
                        outcome.error_code,
                    );
                }
                ServiceEvent::NotificationSync {
                    state,
                    subscribed_count,
                    message,
                } => {
                    if state == "awaiting_phone_permission" {
                        self.banner = Some(Banner {
                            severity: ui::Severity::Warning,
                            title: Some("等待手机授权".to_owned()),
                            message: message.clone(),
                            action: None,
                            expires: None,
                        });
                    }
                    let next = NotificationSync {
                        state,
                        subscribed_count,
                        message,
                    };
                    if next != self.notification_sync {
                        let summary = next.summary();
                        let error = next.state == "error";
                        self.notification_sync = next;
                        self.push_log(if error {
                            LogEntry::error(format!("通知同步：{summary}"))
                        } else {
                            LogEntry::info(format!("通知同步：{summary}"))
                        });
                    }
                }
                ServiceEvent::ClipboardReceived {
                    source_did,
                    preview,
                    char_count,
                } => {
                    self.push_clipboard_log(
                        ClipboardDirection::Incoming,
                        format!("来自 {source_did}（{char_count} 字）"),
                        preview,
                    );
                    self.log
                        .push(LogEntry::info(format!("收到剪贴板（{char_count} 字符）")));
                }
                ServiceEvent::ClipboardSent {
                    sequence,
                    channel,
                    preview,
                } => {
                    let detail = if preview.is_empty() {
                        "已推送本地剪贴板更新".to_owned()
                    } else {
                        preview
                    };
                    self.push_clipboard_log(
                        ClipboardDirection::Outgoing,
                        format!("同步至手机（{channel} #{sequence}）"),
                        detail,
                    );
                    self.log
                        .push(LogEntry::info(format!("剪贴板已同步（{channel}）")));
                }
                ServiceEvent::Log(line) => self.log.push(LogEntry::info(line)),
            }
        }
        let events = self
            .login_events
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default();
        for (generation, event) in events {
            if generation != self.login_generation {
                continue; // stale poll thread (cancelled / retried)
            }
            changed = true;
            match event {
                LoginEvent::Qr { matrix, tips } => {
                    self.login = LoginView::Waiting { matrix, tips };
                }
                LoginEvent::Enrolling => {
                    self.log
                        .push(LogEntry::info("正在签发小米证书（Cert2/Cert3）…"));
                }
                LoginEvent::Done { user, did } => {
                    self.login_in_flight = false;
                    self.login = LoginView::Done;
                    self.account_name = Some(user.clone());

                    self.log
                        .push(LogEntry::success(format!("登录成功：{user}，设备号 {did}")));
                    self.banner = Some(Banner::transient(
                        "登录成功",
                        format!("{user}，设备号 {did}，正在重启服务…"),
                    ));
                    self.restart_service();
                }
                LoginEvent::IdentityMigrated { user, did } => {
                    self.login_in_flight = false;
                    self.account_name = Some(user.clone());
                    self.log.push(LogEntry::success(format!(
                        "已将旧版 MacBook 设备证书迁移为 Windows 电脑身份：{user}，设备号 {did}"
                    )));
                    self.banner = Some(Banner::transient(
                        "设备身份已更新",
                        format!("{user}，设备号 {did}，正在重启服务…"),
                    ));
                    self.restart_service();
                }
                LoginEvent::MigrationFailed(error) => {
                    self.log.push(LogEntry::warn(format!(
                        "自动更新旧版设备身份失败：{error}；可在登录页重新登录"
                    )));
                }
                LoginEvent::Failed(error) => {
                    self.login = LoginView::Failed;
                    self.login_in_flight = false;
                    self.banner = Some(Banner::error(format!("登录失败：{error}")));
                    self.log.push(LogEntry::error(format!("登录失败：{error}")));
                }
            }
        }
        if self.clipboard_connecting
            && self
                .clipboard_connect_started
                .is_some_and(|started| started.elapsed() >= Duration::from_secs(8))
        {
            // The daemon does not emit ClipboardFailed when the phone simply
            // never answers Hello. Without a host-side deadline, one lost
            // resume left connecting=true and the notification UI on “等待同
            // 账号手机上线” forever. Cancel the stale attempt and schedule the
            // normal automatic retry.
            let _ = self.service.disconnect_mesh();
            mc_core::peers::release_connected_endpoints(&mut self.peers, None);
            self.clipboard_connecting = false;
            self.clipboard_connect_started = None;
            self.mesh_synced = false;
            self.mesh_peer_did = None;
            self.clipboard_retry
                .apply(ClipboardRetryEvent::ConnectFailed, self.now_secs());
            self.push_log(LogEntry::warn(
                "连接同账号手机超时，稍后自动重试（通知同步会在重连后恢复）",
            ));
            changed = true;
        }
        if !self.demo && self.status != Status::Stopped && !self.service.is_running() {
            // The worker can also disappear without its final event (for
            // example if it panics before reporting). Never leave the header
            // claiming a receiver is running when the thread is already gone.
            self.reset_service_runtime();
            self.push_log(LogEntry::warn("接收服务线程已退出"));
            changed = true;
        }
        if self.service.is_running()
            && (self.settings.clipboard || self.settings.notification_sync)
            && self.mesh_discovery_due(Instant::now())
        {
            // mDNS can go quiet while the phone sleeps. Refresh periodically
            // so a wake-up finds the same-account mesh and starts clipboard sync
            // without requiring a manual "refresh" click.
            if self.service.discover() {
                self.discovering = true;
                self.next_mesh_discovery_at = Some(Instant::now() + Duration::from_secs(8));
            }
        }
        if self.log.len() > 200 {
            let drop = self.log.len() - 200;
            self.log.drain(0..drop);
        }
        changed
    }

    /// Prepends one clipboard sync row, keeping the newest 50 like macOS.
    fn push_clipboard_log(
        &mut self,
        direction: ClipboardDirection,
        summary: impl Into<String>,
        detail: impl Into<String>,
    ) {
        self.clipboard_logs.insert(
            0,
            ClipboardLog {
                direction,
                summary: summary.into(),
                detail: detail.into(),
            },
        );
        self.clipboard_logs.truncate(CLIPBOARD_LOG_LIMIT);
    }

    /// Starts the QR login worker (ignored while one is already running).
    fn begin_login(&mut self) {
        if self.login_in_flight {
            return;
        }
        if let Ok(mut queue) = self.login_events.lock() {
            queue.clear();
        }
        self.login_generation += 1;
        self.login_in_flight = true;
        self.login = LoginView::Idle;
        login::start(
            Arc::clone(&self.login_events),
            self.login_generation,
            Arc::new(|| {}),
        );
    }

    /// Toggles the receiver.
    fn toggle_service(&mut self) {
        if self.status != Status::Stopped {
            self.service.stop();
            self.status = Status::Stopped;
            self.log.push(LogEntry::info("正在停止服务…"));
        } else {
            // The button is showing "启动", so it must always create a fresh
            // worker. `restart_service` also tears down a leftover worker in
            // case the UI and service state ever disagreed.
            self.restart_service();
        }
    }

    /// Flips the clipboard switch and restarts the receiver.
    fn toggle_clipboard(&mut self) {
        self.settings.clipboard = !self.settings.clipboard;
        if self.settings.clipboard {
            // Re-enabling the switch should resume automatic connection even
            // if the user previously clicked manual disconnect.
            self.clipboard_user_disconnected = false;
        }
        self.settings.save();
        self.log.push(LogEntry::info(format!(
            "跨设备剪贴板已{}",
            if self.settings.clipboard {
                "开启"
            } else {
                "关闭"
            }
        )));
        self.restart_service();
    }

    /// Toggles lock-screen notification sync on the running receiver.
    ///
    /// A runtime command rather than a restart: the phone keeps its mesh
    /// link, so turning the feature on or off does not drop a share.
    fn toggle_notification_sync(&mut self) {
        self.settings.notification_sync = !self.settings.notification_sync;
        self.settings.save();
        let enabled = self.settings.notification_sync;
        if self.service.is_running() && !self.service.set_notification_sync(enabled) {
            self.log
                .push(LogEntry::warn("通知同步设置未能即时生效，请重启服务"));
        } else if !self.service.is_running() {
            self.log
                .push(LogEntry::info("通知同步设置将在服务启动后生效"));
        }
        self.notification_sync = NotificationSync {
            state: if !enabled {
                "disabled"
            } else if self.mesh_synced {
                "subscribing"
            } else {
                "waiting_mesh"
            }
            .to_owned(),
            ..NotificationSync::default()
        };
        self.log.push(LogEntry::info(format!(
            "手机锁屏通知同步已{}",
            if enabled { "开启" } else { "关闭" }
        )));
        if enabled && SERVICE_ENABLED.load(Ordering::SeqCst) {
            self.notif_permission = crate::tray::check_notification_permission();
        }
        if enabled && self.service.is_running() && !self.discovering && self.service.discover() {
            // Discovery may already have completed while sync was off; run
            // another round so the handler opens the same-account mesh.
            self.discovering = true;
        }
    }

    /// Restarts the receiver so fresh settings take effect.
    fn restart_service(&mut self) {
        if self.service.is_running() {
            self.service.stop();
        }
        self.start_service();
    }

    /// Signs out: drops the Passport credentials and the device certificate
    /// bundle, then restarts the receiver in anonymous (no-account) mode.
    fn sign_out(&mut self) {
        let _ = std::fs::remove_file(mc_identity::account::StoredAccount::default_path());
        let _ = std::fs::remove_file(mc_identity::cloud_cert::IdentityCertBundle::default_path());
        self.account_name = None;

        self.restart_service();
        self.log
            .push(LogEntry::info("已退出小米账号，回到无账号广播"));
    }

    /// Opens the inbox folder in Explorer.
    fn open_inbox(&mut self) {
        let dir = self.settings.inbox_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::process::Command::new("explorer").arg(&dir).spawn();
    }

    /// Starts a GitHub release lookup without blocking the UI thread.
    fn check_for_update(&mut self, cx: &mut Context<Self>) {
        if matches!(self.update_state, UpdateState::Checking)
            || !SERVICE_ENABLED.load(Ordering::SeqCst)
        {
            return;
        }
        self.update_state = UpdateState::Checking;
        UPDATE_DONE.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = UPDATE_RESULT.lock() {
            *slot = None;
        }
        std::thread::spawn(|| {
            let result = crate::update::fetch_latest();
            if let Ok(mut slot) = UPDATE_RESULT.lock() {
                *slot = Some(result);
            }
            UPDATE_DONE.store(true, Ordering::SeqCst);
        });
        cx.notify();
    }

    /// Opens a path or URL with its default handler, without a console window.
    fn open_external(target: &str) {
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", target])
            .spawn();
    }

    /// Opens the notification subscription list in the default JSON editor.
    ///
    /// Creates the file with the common-apps template first when it does not
    /// exist yet (the same `ensure_config_file` the receiver uses), so the list
    /// can be edited *before* turning sync on; 「重新加载名单」 then applies it.
    fn open_notification_config(&mut self) {
        let path = mc_daemon::receive_probe::notification_config_path();
        let _ = mc_core::notification::ensure_config_file(&path);
        if !path.exists() {
            self.log.push(LogEntry::warn(
                "无法创建订阅名单文件，请检查 %APPDATA%\\mcl 目录权限",
            ));
            return;
        }
        Self::open_external(&path.to_string_lossy());
    }

    /// Asks the receiver to re-read the subscription list.
    fn reload_notification_config(&mut self) {
        if self.service.reload_notification_config() {
            self.log.push(LogEntry::info("已重新加载通知订阅名单"));
        } else {
            self.log
                .push(LogEntry::warn("服务未运行，重新加载名单未生效"));
        }
    }

    /// Applies the "start with Windows" preference to the HKCU Run key.
    fn set_launch_at_login(&mut self, enabled: bool) {
        self.settings.launch_at_login = enabled;
        self.settings.save();
        match crate::autostart::set_launch_at_login(enabled) {
            Ok(()) => self.log.push(LogEntry::info(if enabled {
                "已设置登录时自动启动"
            } else {
                "已取消登录时自动启动"
            })),
            Err(error) => {
                self.log
                    .push(LogEntry::error(format!("设置自动启动失败：{error}")));
            }
        }
    }

    /// Whether the panel presents itself as online: the receiver is running,
    /// or the screenshot mode staged its demo scene.
    fn online(&self) -> bool {
        self.demo || self.service.is_running()
    }

    /// Stages the README scene on `tab` for the off-screen screenshot mode.
    ///
    /// The first call replaces the live state with a representative one — a
    /// running receiver, a same-account phone, a few transfers, sync active —
    /// so the pictures show the panel as it looks in use, without needing a
    /// real device. Later calls only switch tabs (with the usual fade).
    pub fn stage_screenshot(&mut self, tab: u8, cx: &mut Context<Self>) {
        if !self.demo {
            self.demo = true;
            self.status = Status::Running(60562);
            self.did = "1A2B3C4D".to_owned();
            self.account_hash = "8888".to_owned();
            self.account_name = Some("138****8888".to_owned());
            self.peers = vec![Peer {
                did: "28DD5FF0".to_owned(),
                name: "Xiaomi 16".to_owned(),
                ip: "192.168.1.2".to_owned(),
                port: 288,
                same_account: true,
                source: mc_core::peers::PeerSource::Discovery,
            }];
            self.transfers = vec![
                Transfer {
                    direction: Direction::Inbound,
                    name: "IMG_20241215_083012.jpg".to_owned(),
                    size: "3.4 MB".to_owned(),
                    peer: None,
                    path: None,
                },
                Transfer {
                    direction: Direction::Outbound,
                    name: "年度总结.pdf".to_owned(),
                    size: "1.2 MB".to_owned(),
                    peer: Some("Xiaomi 16".to_owned()),
                    path: None,
                },
                Transfer {
                    direction: Direction::Inbound,
                    name: "会议纪要.docx".to_owned(),
                    size: "86 KB".to_owned(),
                    peer: None,
                    path: None,
                },
            ];
            self.clipboard_logs = vec![
                ClipboardLog {
                    direction: ClipboardDirection::Incoming,
                    summary: "来自 28DD5FF0（18 字）".to_owned(),
                    detail: "明天 10 点开会，会议室 A302".to_owned(),
                },
                ClipboardLog {
                    direction: ClipboardDirection::Outgoing,
                    summary: "同步至手机（mesh #7）".to_owned(),
                    detail: "https://github.com/CakeAL/mi-connect-lite".to_owned(),
                },
                ClipboardLog {
                    direction: ClipboardDirection::Incoming,
                    summary: "来自 28DD5FF0（5 字）".to_owned(),
                    detail: "周末愉快！".to_owned(),
                },
            ];
            self.settings.inbox_dir = Some(r"C:\Users\you\Downloads".to_owned());
            self.settings.notification_sync = true;
            self.notification_sync = NotificationSync {
                state: "active".to_owned(),
                subscribed_count: 12,
                message: String::new(),
            };
            self.reveal();
        }
        let next = Tab::from_index(tab);
        self.tab_previous = self.tab;
        self.tab = next;
        self.tab_epoch = self.tab_epoch.wrapping_add(1);
        cx.notify();
    }

    /// The shared titlebar strip (from `ui`), fed with live status.
    fn render_titlebar(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let status = match self.status {
            Status::Running(port) => format!("运行中 · UDP {port}"),
            Status::Stopped => "未运行".to_owned(),
        };
        let running = self.online();

        let on_close_hover = cx.listener(|this, hovered: &bool, _window, cx| {
            if this.close_hovered != *hovered {
                this.close_hovered = *hovered;
                cx.notify();
            }
        });
        let on_close = cx.listener(|this, _, _window, cx| this.request_close(cx));
        ui::titlebar(
            &status,
            running,
            p,
            self.close_hovered,
            on_close_hover,
            on_close,
        )
    }

    /// Renders the QR waiting screen.
    fn render_login(
        &self,
        p: &ui::Palette,
        matrix: &QrMatrix,
        tips: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let cell = px(4.);
        let rows: Vec<_> = (0..matrix.width)
            .map(|y| {
                let row: Vec<_> = (0..matrix.width)
                    .map(|x| {
                        // Pure black on pure white regardless of the theme:
                        // a QR code is read by the phone's camera, not the user.
                        div()
                            .w(cell)
                            .h(cell)
                            .flex_shrink_0()
                            .bg(opaque(if matrix.row(y)[x] {
                                0x00_00_00
                            } else {
                                0xFF_FF_FF
                            }))
                    })
                    .collect();
                div().flex().flex_row().children(row)
            })
            .collect();
        let cancel = cx.listener(|this, _, _window, cx| {
            this.login_generation += 1; // stale poll results are dropped
            this.login_in_flight = false;
            this.login = LoginView::Idle;
            cx.notify();
        });
        let steps = [
            "打开手机「设置 → 小米账号」",
            "点右上角「扫一扫」",
            "扫描本窗口的二维码",
            "手机点「确认登录」",
        ];
        let reveal = self.reveal_state();
        let root = div()
            .debug_selector(|| "login-root".into())
            .size_full()
            .bg(argb(p.bg))
            .text_color(argb(p.text))
            .flex()
            .flex_col()
            .child(self.render_titlebar(p, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .pt(px(16.))
                    .px(px(ui::PAGE_PAD))
                    .child(
                        div()
                            .text_size(px(ui::SUBTITLE.size))
                            .line_height(px(ui::SUBTITLE.line))
                            .font_weight(ui::SUBTITLE.weight)
                            .child("扫码登录小米账号"),
                    )
                    .child(
                        // The code sits on a true white card in both themes.
                        div()
                            .debug_selector(|| "qr-card".into())
                            .p(px(8.))
                            .rounded(px(8.))
                            .bg(opaque(0xFF_FF_FF))
                            .border_1()
                            .border_color(argb(p.card_stroke))
                            .flex()
                            .flex_col()
                            .children(rows)
                            .with_animation(
                                ("qr-card", self.login_generation),
                                Animation::new(Duration::from_millis(220))
                                    .with_easing(ease_out_quint()),
                                |el, delta| el.opacity(delta),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(ui::CAPTION.size))
                            .line_height(px(ui::CAPTION.line))
                            .text_color(argb(p.text_secondary))
                            .text_center()
                            .max_w(px(320.))
                            .child(tips.to_owned()),
                    )
                    .child(ui::step_list(&steps, p)),
            )
            .child(
                div()
                    .px(px(ui::PAGE_PAD))
                    .pb(px(ui::PAGE_PAD))
                    .pt(px(8.))
                    .flex()
                    .flex_row()
                    .justify_center()
                    .child(ui::button(
                        "cancel-login",
                        "取消登录",
                        ui::ButtonVariant::Standard,
                        p,
                        cancel,
                    )),
            );
        // The login page replaces the panel, so it fades with the window too.
        Self::animate_reveal(root, reveal)
    }

    /// The header card shared by every tab: brand, status, DID and start/stop.
    fn render_header(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let running = self.status != Status::Stopped;
        let detail = match self.status {
            Status::Running(port) => {
                let account = if self.account_hash.is_empty() || self.account_hash == "0000" {
                    "未登录".to_owned()
                } else {
                    format!("账号 {}", self.account_hash.to_uppercase())
                };
                let did = if self.did.is_empty() {
                    "—".to_owned()
                } else {
                    self.did.clone()
                };
                format!("DID {did} · 端口 {port} · {account}")
            }
            Status::Stopped => "接收服务未运行".to_owned(),
        };
        let on_action = cx.listener(|this, _, _window, cx| {
            this.toggle_service();
            cx.notify();
        });
        ui::status_header(
            &self.settings.device_name,
            self.online(),
            &detail,
            running,
            p,
            on_action,
        )
    }

    /// Tab: 互传 — nearby devices, sending, transfer history.
    fn render_share(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let open_inbox = cx.listener(|this, _, _window, cx| {
            this.open_inbox();
            let _ = cx;
        });
        let refresh = cx.listener(|this, _, _window, cx| {
            // One discovery round per click; `discovering` clears when the
            // result arrives so the list can show a busy state.
            if this.discovering || !this.service.discover() {
                return;
            }
            this.discovering = true;
            cx.notify();
        });
        let pick_files = cx.listener(|this, _, _window, cx| {
            this.pick_files();
            let _ = cx;
        });
        let clear_picked = cx.listener(|this, _, _window, cx| {
            this.picked.clear();
            cx.notify();
        });

        let has_files = !self.picked.is_empty();
        let busy = self.service.is_busy();

        let peer_list: gpui::AnyElement = if self.peers.is_empty() {
            if self.discovering {
                ui::empty_state(
                    "empty-peers",
                    ui::Icon::Phone,
                    "正在查找附近的小米设备…",
                    "请确认手机与本机连接同一个 Wi‑Fi",
                    p,
                )
            } else {
                ui::empty_state(
                    "empty-peers",
                    ui::Icon::Phone,
                    "未发现附近的小米设备",
                    "请确保手机与本机在同一 Wi‑Fi 下且已亮屏，在手机上打开「小米互传」后点击「刷新」",
                    p,
                )
            }
        } else {
            let cards: Vec<_> = self
                .peers
                .iter()
                .map(|peer| {
                    let target = peer.clone();
                    let send = cx.listener(move |this, _, _window, cx| {
                        this.send_to(target.clone(), cx);
                    });
                    let mirror_peer = peer.clone();
                    let on_mirror = cx.listener(move |this, _, _window, cx| {
                        this.start_mirror(mirror_peer.clone(), false, cx);
                    });
                    let apps_peer = peer.clone();
                    let on_independent_apps = peer.same_account.then(|| {
                        Box::new(cx.listener(move |this, _, _window, cx| {
                            this.start_independent_app_picker(apps_peer.clone(), cx);
                        })) as ui::ClickHandler
                    });
                    let relay_peer = peer.clone();
                    let on_app_relay = peer.same_account.then(|| {
                        Box::new(cx.listener(move |this, _, _window, cx| {
                            this.start_app_window(
                                relay_peer.clone(),
                                String::new(),
                                String::new(),
                                cx,
                            );
                        })) as ui::ClickHandler
                    });
                    let cam_peer = peer.clone();
                    let on_camera = peer.same_account.then(|| {
                        Box::new(cx.listener(move |this, _, _window, cx| {
                            this.start_camera(cam_peer.clone(), cx);
                        })) as ui::ClickHandler
                    });
                    let pin_did = peer.did.clone();
                    let on_pin = cx.listener(move |this, _, _window, cx| {
                        this.toggle_pin_peer(pin_did.clone(), cx);
                    });
                    let pinned = self
                        .settings
                        .pinned_did
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case(&peer.did));
                    ui::peer_card(
                        ui::PeerCardInfo {
                            did: &peer.did,
                            name: &peer.name,
                            addr: &format!("{}:{}", peer.ip, peer.port),
                            same_account: peer.same_account,
                            pinned,
                            enabled: has_files && !busy,
                            on_pin: Some(Box::new(on_pin) as ui::ClickHandler),
                            on_mirror: Some(Box::new(on_mirror) as ui::ClickHandler),
                            on_independent_apps,
                            on_app_relay,
                            on_camera,
                        },
                        p,
                        (
                            &self.hover_flag_by(&peer.did),
                            self.on_hover_by(&peer.did, cx),
                        ),
                        send,
                    )
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .children(cards)
                .into_any_element()
        };

        let transfer_list: gpui::AnyElement = if self.transfers.is_empty() {
            ui::empty_state(
                "empty-transfers",
                ui::Icon::History,
                "还没有传输记录",
                "手机发来的文件和本机发出的文件都会显示在这里",
                p,
            )
        } else {
            let rows: Vec<_> = self
                .transfers
                .iter()
                .enumerate()
                .map(|(index, t)| {
                    let inbound = t.direction == Direction::Inbound;
                    let detail = match &t.peer {
                        Some(peer) => format!("已发送至 {peer} · {}", t.size),
                        None => format!("已接收 · {}", t.size),
                    };
                    // Only a received file lives in the inbox, so only that
                    // row gets the "show in Explorer" button — selecting the
                    // exact file when its path is known.
                    let reveal = inbound.then(|| {
                        let target_path = t.path.clone();
                        Box::new(cx.listener(move |this, _, _window, _cx| {
                            let fallback = this.settings.inbox_dir();
                            if let Some(path) = &target_path {
                                crate::tray::reveal_in_explorer(path, &fallback);
                            } else {
                                this.open_inbox();
                            }
                        })) as ui::ClickHandler
                    });
                    // Keyed by position, not name: the same file can arrive twice.
                    ui::transfer_row(inbound, &t.name, &detail, &index.to_string(), reveal, p)
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(rows)
                .into_any_element()
        };

        let picked: Vec<String> = self
            .picked
            .iter()
            .map(|path| {
                path.file_name().map_or_else(
                    || path.to_string_lossy().to_string(),
                    |n| n.to_string_lossy().to_string(),
                )
            })
            .collect();

        let pick_folders = cx.listener(|this, _, _window, _cx| {
            this.pick_folders();
        });
        let probe_manual = cx.listener(|this, _, _window, cx| {
            let addr = this.manual_addr_input.read(cx).text().to_owned();
            this.probe_manual_addr(addr, false, cx);
        });
        let mut send_actions: Vec<gpui::AnyElement> = vec![ui::hyperlink_button(
            SharedString::from("pick-folders"),
            Some(ui::Icon::FolderOpen),
            "选择文件夹…",
            !busy,
            p,
            pick_folders,
        )];
        if has_files {
            send_actions.push(ui::hyperlink_button(
                SharedString::from("clear-picked"),
                Some(ui::Icon::Dismiss),
                "清除",
                true,
                p,
                clear_picked,
            ));
        }

        let manual_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .child(self.manual_addr_input.clone()),
            )
            .child(ui::button(
                "share-manual-probe",
                "直连",
                ui::ButtonVariant::Standard,
                p,
                probe_manual,
            ))
            .into_any_element();

        // Drag-over state for the box: gpui reports every pointer move of a
        // drag to this listener, inside the box or out, so containment is
        // decided here rather than by hover (which gpui suppresses during
        // drags). Rendered only while the drag is actually in flight, so a
        // drag that leaves the window never leaves the box lit up.
        let drag_move = cx.listener(
            |this, event: &gpui::DragMoveEvent<gpui::ExternalPaths>, _window, cx| {
                let over = event.bounds.contains(&event.event.position);
                let flag = this.hover_flag_by("send-box-drag");
                if flag.get() != over {
                    flag.set(over);
                    cx.notify();
                }
            },
        );
        let send_drag_over = ui::hover_flag();
        send_drag_over.set(self.hover_flag_by("send-box-drag").get() && cx.has_active_drag());
        // Hover feedback: the dashed frame fades to accent while the pointer is
        // over the box. gpui suppresses hover during a drag, which is why the
        // drag state is tracked separately above.
        let send_hover = self.hover_flag_by("send-box-hover");
        let send_hover_listener = cx.listener(|this, hovered: &bool, _window, cx| {
            let flag = this.hover_flag_by("send-box-hover");
            if flag.get() != *hovered {
                flag.set(*hovered);
                cx.notify();
            }
        });

        self.scroll_page(
            "share-scroll",
            vec![
                ui::section_header(
                    "附近小米设备",
                    [ui::hyperlink_button(
                        SharedString::from("refresh-peers"),
                        Some(ui::Icon::ArrowClockwise),
                        if self.discovering {
                            "查找中…"
                        } else {
                            "刷新"
                        },
                        !self.discovering,
                        p,
                        refresh,
                    )],
                ),
                peer_list,
                manual_row,
                div().h(px(8.)).into_any_element(),
                ui::section_header("发送文件", send_actions),
                ui::send_box(
                    &picked,
                    busy,
                    &send_hover,
                    &send_drag_over,
                    p,
                    ui::SendBoxHandlers {
                        pick: Box::new(pick_files),
                        hover: Box::new(send_hover_listener),
                        drag_move: Box::new(drag_move),
                        // The platform registers an OLE IDropTarget on the
                        // window and hands the CF_HDROP file list here.
                        drop: Box::new(cx.listener(
                            |this, paths: &gpui::ExternalPaths, _window, cx| {
                                this.hover_flag_by("send-box-drag").set(false);
                                this.handle_drop(paths.paths(), cx);
                            },
                        )),
                    },
                ),
                div().h(px(8.)).into_any_element(),
                ui::section_header(
                    "传输记录",
                    [ui::hyperlink_button(
                        SharedString::from("open-inbox"),
                        Some(ui::Icon::FolderOpen),
                        "打开接收目录",
                        true,
                        p,
                        open_inbox,
                    )],
                ),
                transfer_list,
            ],
            None,
            p,
            cx,
        )
    }

    /// Opens the native multi-file picker; the result lands in `picked` via
    /// the poll loop.
    fn pick_files(&mut self) {
        if self.service.is_busy() || !SERVICE_ENABLED.load(Ordering::SeqCst) {
            return;
        }
        NATIVE_DIALOG_ACTIVE.store(true, Ordering::SeqCst);
        std::thread::spawn(|| {
            let picked = crate::tray::pick_files("选择要发送的文件").unwrap_or_default();
            if let Ok(mut slot) = FILES_RESULT.lock() {
                *slot = Some(picked);
            }
            NATIVE_DIALOG_ACTIVE.store(false, Ordering::SeqCst);
            FILES_DONE.store(true, Ordering::SeqCst);
        });
    }

    /// Opens the native multi-folder picker and recursively expands chosen folders.
    fn pick_folders(&mut self) {
        if self.service.is_busy() || !SERVICE_ENABLED.load(Ordering::SeqCst) {
            return;
        }
        NATIVE_DIALOG_ACTIVE.store(true, Ordering::SeqCst);
        std::thread::spawn(|| {
            let folders = crate::tray::pick_folders("选择要发送的文件夹").unwrap_or_default();
            let expanded = mc_daemon::native_send::expand_send_paths(&folders);
            if let Ok(mut slot) = FILES_RESULT.lock() {
                *slot = Some(expanded);
            }
            NATIVE_DIALOG_ACTIVE.store(false, Ordering::SeqCst);
            FILES_DONE.store(true, Ordering::SeqCst);
        });
    }

    /// Returns the hover flag for `key`, creating it on first use.
    ///
    /// `RefCell` so render methods, which only get `&self`, can register new
    /// flags lazily instead of pre-declaring every key.
    fn hover_flag_by(&self, key: &str) -> ui::HoverFlag {
        self.hovered
            .borrow_mut()
            .entry(key.to_owned())
            .or_insert_with(ui::hover_flag)
            .clone()
    }

    /// A listener that mirrors the pointer state into `key`'s hover flag.
    fn on_hover_by(
        &self,
        key: &str,
        cx: &mut Context<Self>,
    ) -> impl Fn(&bool, &mut Window, &mut gpui::App) + 'static {
        let flag = self.hover_flag_by(key);
        cx.listener(move |_, state: &bool, _window, cx| {
            if flag.get() != *state {
                flag.set(*state);
                cx.notify();
            }
        })
    }

    /// Starts an outbound transfer right away.
    ///
    /// Used by drag-and-drop: Explorer hands us paths and a target in one
    /// gesture, so there is no intermediate "picked" state to show.
    fn send_files_now(
        &mut self,
        peer: Peer,
        files: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.pending_send_name = files
            .first()
            .and_then(|path| path.file_name())
            .map_or_else(|| "文件".to_owned(), |n| n.to_string_lossy().to_string());
        if !self.service.send(&peer, files) {
            self.log
                .push(LogEntry::warn("已有任务正在进行，请稍候再试"));
        } else {
            self.log
                .push(LogEntry::info(format!("正在发送到 {}…", peer.name)));
        }
        cx.notify();
    }

    /// Files or folders dropped on the send box: recursively expand folders,
    /// stage them, and send straight away when exactly one device is known.
    fn handle_drop(&mut self, paths: &[std::path::PathBuf], cx: &mut Context<Self>) {
        let files = mc_daemon::native_send::expand_send_paths(paths);
        if files.is_empty() {
            self.push_log(LogEntry::warn("拖入路径中未找到可发送的常规文件"));
            cx.notify();
            return;
        }
        let count = files.len();
        if self.peers.len() == 1 {
            let peer = self.peers[0].clone();
            self.send_files_now(peer, files, cx);
        } else {
            self.picked = files;
            self.push_log(LogEntry::info(format!(
                "已拖入 {count} 个文件，点击附近设备发送"
            )));
            cx.notify();
        }
    }

    /// Sends the picked files to `peer`.
    ///
    /// The picked list is handed to the worker and cleared here so the send
    /// box empties immediately; a failure is reported through the log.
    fn send_to(&mut self, peer: Peer, cx: &mut Context<Self>) {
        if self.picked.is_empty() {
            self.log.push(LogEntry::warn("请先选择要发送的文件"));
            cx.notify();
            return;
        }
        let files = std::mem::take(&mut self.picked);
        self.pending_send_name = files
            .first()
            .and_then(|path| path.file_name())
            .map_or_else(|| "文件".to_owned(), |n| n.to_string_lossy().to_string());
        if !self.service.send(&peer, files) {
            self.log
                .push(LogEntry::warn("已有任务正在进行，请稍候再试"));
        } else {
            self.log
                .push(LogEntry::info(format!("正在发送到 {}…", peer.name)));
        }
        cx.notify();
    }

    /// Tab: 剪贴板 — the cross-device clipboard switch, manual connection controls, and sync log.
    fn render_clipboard(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let on_toggle = cx.listener(|this, _, _window, cx| {
            this.toggle_clipboard();
            cx.notify();
        });
        let on_connect = cx.listener(|this, _, _window, cx| {
            this.manual_connect_clipboard(cx);
        });
        let on_disconnect = cx.listener(|this, _, _window, cx| {
            this.manual_disconnect_clipboard(cx);
        });
        let conn_status = if !self.mirror_windows.is_empty() || !self.camera_windows.is_empty() {
            "投屏/相机期间已暂停，关闭窗口后自动恢复"
        } else if self.mesh_synced {
            "已连接同账号手机（00150323 Mesh）"
        } else if self.clipboard_connecting {
            "正在连接同账号手机…"
        } else if self.clipboard_user_disconnected {
            "已手动断开（点击「连接」恢复）"
        } else {
            "等待同账号手机自动连接（退避重试中）"
        };
        let conn_controls = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(ui::CAPTION.size))
                            .line_height(px(ui::CAPTION.line))
                            .text_color(argb(if self.mesh_synced {
                                p.success
                            } else {
                                p.text_secondary
                            }))
                            .child(conn_status),
                    )
                    .child(if self.mesh_synced || self.clipboard_connecting {
                        ui::button(
                            "clip-disconnect",
                            "断开",
                            ui::ButtonVariant::Standard,
                            p,
                            on_disconnect,
                        )
                    } else {
                        ui::button(
                            "clip-connect",
                            "连接",
                            ui::ButtonVariant::Accent,
                            p,
                            on_connect,
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(self.manual_addr_input.clone()),
                    )
                    .child(ui::button(
                        "clip-manual-connect",
                        "直连",
                        ui::ButtonVariant::Standard,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.manual_connect_clipboard(cx);
                        }),
                    )),
            )
            .into_any_element();
        let note = div()
            .text_size(px(ui::BODY.size))
            .line_height(px(ui::BODY.line))
            .text_color(argb(p.text_secondary))
            .child("密码管理器与标记为敏感的内容不会被同步；手机锁屏通知里的短信验证码只复制到本机，不会回传手机。")
            .into_any_element();
        let divider = || {
            div()
                .h(px(1.))
                .w_full()
                .bg(argb(p.divider))
                .into_any_element()
        };
        let logs: gpui::AnyElement = if self.clipboard_logs.is_empty() {
            ui::empty_state(
                "empty-clipboard-logs",
                ui::Icon::History,
                "暂未收到或发出剪贴板更新",
                "手机与本机同步的文本会显示在这里，最近保留 50 条",
                p,
            )
        } else {
            let rows: Vec<_> = self
                .clipboard_logs
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    ui::clipboard_log_row(
                        entry.direction == ClipboardDirection::Incoming,
                        &entry.summary,
                        &entry.detail,
                        &index.to_string(),
                        p,
                    )
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(rows)
                .into_any_element()
        };
        self.scroll_page(
            "clipboard-scroll",
            vec![
                ui::section_header("跨设备剪贴板", []),
                ui::card(
                    "card-clipboard",
                    p,
                    [
                        self.switch_row(
                            "clip-row",
                            (
                                "与同账号设备双向同步剪贴板",
                                "复制的内容会同步到已登录同一小米账号的手机，手机复制的内容也会回到本机",
                            ),
                            self.settings.clipboard,
                            p,
                            on_toggle,
                            cx,
                        ),
                        divider(),
                        conn_controls,
                        divider(),
                        note,
                    ],
                ),
                div().h(px(8.)).into_any_element(),
                ui::section_header("剪贴板同步日志", []),
                logs,
            ],
            None,
            p,
            cx,
        )
    }

    /// Tab: 账号 — signed in: identity + sign out; signed out: start login.
    fn render_account(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let sign_out = cx.listener(|this, _, _window, cx| {
            this.sign_out();
            cx.notify();
        });
        let login = cx.listener(|this, _, _window, cx| {
            this.begin_login();
            cx.notify();
        });
        let footer = div()
            .flex()
            .flex_row()
            .justify_end()
            .child(match &self.account_name {
                Some(_) => ui::button(
                    "sign-out",
                    "退出登录",
                    ui::ButtonVariant::Critical,
                    p,
                    sign_out,
                ),
                None => ui::button("login", "扫码登录", ui::ButtonVariant::Accent, p, login),
            });
        let body: gpui::AnyElement = match &self.account_name {
            Some(name) => {
                let initial = name
                    .chars()
                    .find(|c| c.is_alphanumeric())
                    .map_or_else(|| "?".to_owned(), |c| c.to_string());
                ui::card(
                    "card-account",
                    p,
                    [div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(14.))
                        .child(
                            // A PersonPicture-style avatar with the initial.
                            div()
                                .w(px(56.))
                                .h(px(56.))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(argb(p.accent))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(24.))
                                .line_height(px(28.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(argb(p.on_accent))
                                .child(initial),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(ui::SUBTITLE.size))
                                        .line_height(px(ui::SUBTITLE.line))
                                        .font_weight(ui::SUBTITLE.weight)
                                        .text_ellipsis()
                                        .child(name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(ui::CAPTION.size))
                                        .line_height(px(ui::CAPTION.line))
                                        .text_color(argb(p.text_secondary))
                                        .child("已登录 · 凭据与设备证书保存在本机"),
                                ),
                        )
                        .into_any_element()],
                )
            }
            None => ui::card(
                "card-account",
                p,
                [
                    div()
                        .text_size(px(ui::BODY.size))
                        .line_height(px(ui::BODY.line))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("未登录小米账号")
                        .into_any_element(),
                    div()
                        .text_size(px(ui::CAPTION.size))
                        .line_height(px(ui::CAPTION.line))
                        .text_color(argb(p.text_secondary))
                        .child("登录后可与同账号手机免确认互传，并同步跨设备剪贴板与锁屏通知。")
                        .into_any_element(),
                ],
            ),
        };
        // The sign-out / login button stays pinned under the scrolling part.
        self.scroll_page(
            "account-scroll",
            vec![ui::section_header("小米账号", []), body],
            Some(footer.into_any_element()),
            p,
            cx,
        )
    }

    /// Tab: 设置 — advertised name, inbox directory, behaviour switches and
    /// the about card, grouped into Win11 cards.
    fn render_settings(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let pick_inbox = cx.listener(|_this, _, _window, _cx| {
            if !SERVICE_ENABLED.load(Ordering::SeqCst) {
                return; // headless tests must not open a native dialog
            }
            NATIVE_DIALOG_ACTIVE.store(true, Ordering::SeqCst);
            std::thread::spawn(|| {
                let picked = crate::tray::pick_folder("选择文件接收目录")
                    .map(|dir| dir.to_string_lossy().into_owned());
                if let Ok(mut slot) = PICK_RESULT.lock() {
                    *slot = Some(picked);
                }
                NATIVE_DIALOG_ACTIVE.store(false, Ordering::SeqCst);
                PICK_DONE.store(true, Ordering::SeqCst);
            });
        });
        let open_inbox = cx.listener(|this, _, _window, cx| {
            this.open_inbox();
            cx.notify();
        });
        let toggle_launch = cx.listener(|this, _, _window, cx| {
            this.set_launch_at_login(!this.settings.launch_at_login);
            cx.notify();
        });
        let toggle_notif = cx.listener(|this, _, _window, cx| {
            this.toggle_notification_sync();
            cx.notify();
        });
        let open_config = cx.listener(|this, _, _window, cx| {
            this.open_notification_config();
            cx.notify();
        });
        let reload_config = cx.listener(|this, _, _window, cx| {
            this.reload_notification_config();
            cx.notify();
        });
        let open_repo = cx.listener(|_this, _, _window, _cx| {
            Self::open_external(REPO_URL);
        });
        let check_update = cx.listener(|this, _, _window, cx| {
            this.check_for_update(cx);
            cx.notify();
        });
        let release_url = match &self.update_state {
            UpdateState::Available { url, .. } => Some(url.clone()),
            _ => None,
        };
        let open_release = cx.listener(move |_this, _, _window, _cx| {
            if let Some(url) = &release_url {
                Self::open_external(url);
            }
        });

        let caption = |text: &str, colour| {
            div()
                .text_size(px(ui::CAPTION.size))
                .line_height(px(ui::CAPTION.line))
                .text_color(argb(colour))
                .child(text.to_owned())
                .into_any_element()
        };
        let heading = |text: &str| {
            div()
                .text_size(px(ui::BODY.size))
                .line_height(px(ui::BODY.line))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(text.to_owned())
                .into_any_element()
        };
        let divider = || {
            div()
                .h(px(1.))
                .w_full()
                .bg(argb(p.divider))
                .into_any_element()
        };
        let notif_on = self.settings.notification_sync;

        self.scroll_page(
            "settings-scroll",
            vec![
                ui::section_header("常规", []),
                ui::card(
                    "card-name",
                    p,
                    [
                        heading("本机广播名称"),
                        caption(
                            "用于局域网广播与投屏虚拟屏标题（修改后立即重启服务生效）。",
                            p.text_secondary,
                        ),
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(div().flex_1().min_w(px(0.)).child(self.device_name_input.clone()))
                            .child(ui::button(
                                "save-device-name",
                                "保存",
                                ui::ButtonVariant::Standard,
                                p,
                                cx.listener(|this, _, _window, cx| {
                                    let val = this.device_name_input.read(cx).text().to_owned();
                                    this.apply_device_name(val, cx);
                                }),
                            ))
                            .into_any_element(),
                    ],
                ),
                ui::card(
                    "card-inbox",
                    p,
                    [
                        heading("接收目录"),
                        caption("手机发来的文件会自动保存到这里。", p.text_secondary),
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(div().flex_1().min_w(px(0.)).child(ui::text_field(
                                &self.settings.inbox_dir().to_string_lossy(),
                                p,
                            )))
                            // Fit, not Grow: a secondary action should not take half
                            // the row away from the path it acts on.
                            .child(ui::button(
                                "inbox-pick",
                                "更改…",
                                ui::ButtonVariant::Standard,
                                p,
                                pick_inbox,
                            ))
                            .into_any_element(),
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .child(ui::hyperlink_button(
                                SharedString::from("settings-open-inbox"),
                                Some(ui::Icon::FolderOpen),
                                "打开接收目录",
                                true,
                                p,
                                open_inbox,
                            ))
                            .into_any_element(),
                    ],
                ),
                div().h(px(4.)).into_any_element(),
                ui::section_header("服务与通知", []),
                ui::card(
                    "card-service",
                    p,
                    [
                        self.switch_row(
                            "launch-at-login",
                            (
                                "登录时自动启动",
                                "登录 Windows 时在后台启动 MiConnectLite（写入当前用户的启动项）",
                            ),
                            self.settings.launch_at_login,
                            p,
                            toggle_launch,
                            cx,
                        ),
                        divider(),
                        self.switch_row(
                            "autostart",
                            (
                                "启动时自动开启接收服务",
                                "MiConnectLite 启动后立即广播并接收，不必再点「启动」",
                            ),
                            self.settings.autostart_service,
                            p,
                            cx.listener(|this, _, _window, cx| {
                                this.settings.autostart_service = !this.settings.autostart_service;
                                this.settings.save();
                                cx.notify();
                            }),
                            cx,
                        ),
                        divider(),
                        self.switch_row(
                            "notif-sync",
                            (
                                "同步手机锁屏通知",
                                "同账号手机锁屏时收到的通知，以 Windows 通知显示（手机需确认授权）",
                            ),
                            notif_on,
                            p,
                            toggle_notif,
                            cx,
                        ),
                        caption(
                            &self.notification_sync.summary(),
                            if notif_on {
                                p.text_secondary
                            } else {
                                p.text_tertiary
                            },
                        ),
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(4.))
                            .child(ui::hyperlink_button(
                                SharedString::from("notif-open-config"),
                                Some(ui::Icon::FolderOpen),
                                "打开订阅名单 (JSON)",
                                true,
                                p,
                                open_config,
                            ))
                            .child(ui::hyperlink_button(
                                SharedString::from("notif-reload"),
                                Some(ui::Icon::ArrowClockwise),
                                "重新加载名单",
                                true,
                                p,
                                reload_config,
                            ))
                            .into_any_element(),
                    ]
                    .into_iter()
                    .chain(self.notif_permission.warning().map(|warn| {
                        div()
                            .p(px(8.))
                            .rounded(px(4.))
                            .bg(argb(p.caution_bg))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(caption(warn, p.caution))
                            .child(ui::hyperlink_button(
                                SharedString::from("open-win-notif-settings"),
                                None,
                                "打开 Windows 通知设置",
                                true,
                                p,
                                cx.listener(|_, _, _, _| {
                                    Self::open_external("ms-settings:notifications");
                                }),
                            ))
                            .into_any_element()
                    }))
                    .chain([
                        divider(),
                        self.switch_row(
                            "drop-shelf",
                            (
                                "全局拖拽快传小窗",
                                "从资源管理器拖起文件或文件夹时在托盘上方弹出快传接收框",
                            ),
                            self.settings.drop_shelf_enabled,
                            p,
                            cx.listener(|this, _, _window, cx| {
                                this.settings.drop_shelf_enabled =
                                    !this.settings.drop_shelf_enabled;
                                this.settings.save();
                                crate::tray::set_drop_shelf_enabled(
                                    this.settings.drop_shelf_enabled,
                                );
                                cx.notify();
                            }),
                            cx,
                        ),
                        divider(),
                        self.switch_row(
                            "use-account",
                            (
                                "使用小米账号证书",
                                "关闭后降级为无账号广播（手机端需手动确认接收文件）",
                            ),
                            self.settings.use_account,
                            p,
                            cx.listener(|this, _, _window, cx| {
                                this.settings.use_account = !this.settings.use_account;
                                this.settings.save();
                                this.restart_service();
                                cx.notify();
                            }),
                            cx,
                        ),
                    ])
                    .collect::<Vec<_>>(),
                ),
                div().h(px(4.)).into_any_element(),
                ui::section_header("投屏与安全", []),
                ui::card(
                    "card-mirror-prefs",
                    p,
                    [
                        self.switch_row(
                            "windows-hello-unlock",
                            (
                                "跨端 Windows Hello 解锁",
                                "手机锁屏开启投屏时，使用本机 Windows Hello 与独立 RSA-2048 密钥远程解锁",
                            ),
                            self.settings.windows_hello_unlock,
                            p,
                            cx.listener(|this, _, _window, cx| {
                                this.settings.windows_hello_unlock =
                                    !this.settings.windows_hello_unlock;
                                this.settings.save();
                                let pub_hex = this.settings.windows_hello_unlock.then(|| {
                                    crate::trust::load_public_key_hex(
                                        &crate::trust::default_key_path(),
                                    )
                                }).flatten();
                                let avail = this.settings.windows_hello_unlock
                                    && crate::trust::is_windows_hello_available();
                                let _ = this.service.update_trust_capability(pub_hex, avail);
                                cx.notify();
                            }),
                            cx,
                        ),
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(caption(
                                if crate::trust::load_public_key_hex(
                                    &crate::trust::default_key_path(),
                                )
                                .is_some()
                                {
                                    "本机已生成跨端解锁密钥"
                                } else {
                                    "尚未绑定，首次锁屏投屏时将自动生成"
                                },
                                p.text_secondary,
                            ))
                            .child(ui::hyperlink_button(
                                SharedString::from("reset-trust-key"),
                                None,
                                "重置绑定",
                                true,
                                p,
                                cx.listener(|this, _, _window, cx| {
                                    crate::trust::reset_key(&crate::trust::default_key_path());
                                    let _ = this.service.update_trust_capability(None, false);
                                    this.push_log(LogEntry::info("已重置跨端解锁密钥绑定"));
                                    cx.notify();
                                }),
                            ))
                            .into_any_element(),
                        divider(),
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(heading("妙享桌面滚轮速度"))
                            .child(caption(
                                "每个鼠标滚轮刻度在手机画面中移动的像素数（1–1024，默认 96；触控板不受影响）",
                                p.text_secondary,
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .child(self.mirror_wheel_input.clone()),
                                    )
                                    .child(ui::button(
                                        "save-mirror-wheel",
                                        "保存",
                                        ui::ButtonVariant::Standard,
                                        p,
                                        cx.listener(|this, _, _window, cx| {
                                            let raw =
                                                this.mirror_wheel_input.read(cx).text().to_owned();
                                            this.apply_mirror_wheel_input(raw, cx);
                                        }),
                                    )),
                            )
                            .into_any_element(),
                        divider(),
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(heading("妙享桌面默认音量"))
                            .child(caption(
                                &format!(
                                    "本机播放音量百分比，仅控制本机音量，不改变手机媒体音量（0–100，默认 {}）",
                                    mirror_volume_percent(crate::settings::DEFAULT_MIRROR_VOLUME)
                                ),
                                p.text_secondary,
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .child(self.mirror_volume_input.clone()),
                                    )
                                    .child(ui::button(
                                        "save-mirror-volume",
                                        "保存",
                                        ui::ButtonVariant::Standard,
                                        p,
                                        cx.listener(|this, _, _window, cx| {
                                            let raw =
                                                this.mirror_volume_input.read(cx).text().to_owned();
                                            this.apply_mirror_volume_input(raw, cx);
                                        }),
                                    )),
                            )
                            .into_any_element(),
                        divider(),
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(heading("独立应用显示密度"))
                                    .child(caption(
                                        "打开手机独立应用窗口时的默认虚拟分辨率档位",
                                        p.text_secondary,
                                    )),
                            )
                            .child(ui::button(
                                "mirror-default-scale",
                                match self.current_app_display_scale() {
                                    AppDisplayScale::Native => "省电 2×",
                                    AppDisplayScale::Tablet => "均衡 3×",
                                    AppDisplayScale::Compact => "高清 3.6×",
                                    AppDisplayScale::HighRes => "超紧凑 4×",
                                },
                                ui::ButtonVariant::Standard,
                                p,
                                cx.listener(|this, _, _window, cx| {
                                    let next = match this.current_app_display_scale() {
                                        AppDisplayScale::Native => AppDisplayScale::Tablet,
                                        AppDisplayScale::Tablet => AppDisplayScale::Compact,
                                        AppDisplayScale::Compact => AppDisplayScale::HighRes,
                                        AppDisplayScale::HighRes => AppDisplayScale::Native,
                                    };
                                    this.settings.app_display_scale = next.as_str().to_owned();
                                    this.settings.save();
                                    cx.notify();
                                }),
                            ))
                            .into_any_element(),
                        divider(),
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(caption(
                                &crate::logger::log_path().to_string_lossy(),
                                p.text_secondary,
                            ))
                            .child(ui::hyperlink_button(
                                SharedString::from("settings-open-log"),
                                Some(ui::Icon::DocumentText),
                                "打开日志文件",
                                true,
                                p,
                                cx.listener(|_, _, _, _| {
                                    let path = crate::logger::ensure_exists();
                                    let parent = path
                                        .parent()
                                        .map_or_else(std::env::temp_dir, std::path::Path::to_path_buf);
                                    crate::tray::reveal_in_explorer(&path, &parent);
                                }),
                            ))
                            .into_any_element(),
                    ],
                ),
                div().h(px(4.)).into_any_element(),
                ui::section_header("关于", []),
                {
                    let (update_text, update_colour) = match &self.update_state {
                        UpdateState::Idle => {
                            ("自动检查 GitHub 最新 Release".to_owned(), p.text_secondary)
                        }
                        UpdateState::Checking => ("正在检查更新…".to_owned(), p.text_secondary),
                        UpdateState::UpToDate(tag) => {
                            (format!("已是最新版本（{tag}）"), p.text_secondary)
                        }
                        UpdateState::Available { version, .. } => {
                            (format!("发现新版本 {version}"), p.accent_text)
                        }
                        UpdateState::Failed(error) => {
                            (format!("检查更新失败：{error}"), p.critical)
                        }
                    };
                    let mut about: Vec<gpui::AnyElement> = vec![
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(12.))
                            .child(ui::brand_logo("about-logo", 40.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(heading("MiConnectLite"))
                                    .child(caption(
                                        &format!(
                                            "版本 {} · 非官方的跨平台互操作客户端",
                                            env!("CARGO_PKG_VERSION")
                                        ),
                                        p.text_secondary,
                                    )),
                            )
                            .child(ui::hyperlink_button(
                                SharedString::from("about-repo"),
                                None,
                                "GitHub",
                                true,
                                p,
                                open_repo,
                            ))
                            .into_any_element(),
                    ];
                    about.push(
                        div()
                            .h(px(1.))
                            .w_full()
                            .bg(argb(p.divider))
                            .into_any_element(),
                    );
                    let mut actions =
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(ui::button(
                                "check-updates",
                                if matches!(self.update_state, UpdateState::Checking) {
                                    "检查中…"
                                } else {
                                    "检查更新"
                                },
                                ui::ButtonVariant::Standard,
                                p,
                                check_update,
                            ));
                    if matches!(self.update_state, UpdateState::Available { .. }) {
                        actions = actions.child(ui::hyperlink_button(
                            SharedString::from("open-update"),
                            Some(ui::Icon::ArrowDownload),
                            "打开下载页",
                            true,
                            p,
                            open_release,
                        ));
                    }
                    about.push(actions.into_any_element());
                    about.push(caption(&update_text, update_colour));
                    ui::card("card-about", p, about)
                },
            ],
            None,
            p,
            cx,
        )
    }

    /// The persistent scroll handle for a page.
    fn scroll_handle(&self, key: &'static str) -> gpui::ScrollHandle {
        self.scroll_handles
            .borrow_mut()
            .entry(key)
            .or_default()
            .clone()
    }

    /// Builds a scrolling page with its Win11 overlay scrollbar.
    ///
    /// The scrollbar's interactions live here because they need the view's
    /// state and a repaint: paging, thumb dragging (offset follows the
    /// pointer), and the hover flag that widens the thumb.
    fn scroll_page(
        &self,
        key: &'static str,
        children: Vec<gpui::AnyElement>,
        footer: Option<gpui::AnyElement>,
        p: &ui::Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let handle = self.scroll_handle(key);
        let show = self.hover_flag_by(&format!("scrollbar-show-{key}"));
        let expanded = self.hover_flag_by(&format!("scrollbar-expand-{key}"));

        // Win11 auto-hide: hovering the column shows the bar immediately,
        // expands the thumb after 400ms, and schedules the collapse/fade.
        let hover = cx.listener(move |this, hovered: &bool, _window, cx| {
            this.scrollbar_hover(key, *hovered, cx);
        });
        let track_press = {
            let handle = handle.clone();
            cx.listener(move |this, event: &gpui::MouseDownEvent, _window, cx| {
                // Page up when the click is above the thumb, down below it.
                let Some(metrics) = ui::scrollbar_metrics(&handle) else {
                    return;
                };
                let local_y = f32::from(event.position.y) - f32::from(handle.bounds().origin.y);
                let offset = f32::from(handle.offset().y);
                let step = (metrics.viewport_h * 0.9).min(metrics.max);
                let target = if local_y < metrics.thumb_top {
                    offset + step
                } else if local_y > metrics.thumb_top + metrics.thumb_h {
                    offset - step
                } else {
                    return;
                };
                let target = target.clamp(-metrics.max, 0.0);
                if (target - offset).abs() > 0.5 {
                    handle.set_offset(gpui::point(px(0.), px(target)));
                    this.scroll_drag = None;
                    cx.notify();
                }
            })
        };
        let thumb_press = {
            let handle = handle.clone();
            cx.listener(move |this, event: &gpui::MouseDownEvent, _window, cx| {
                // Do not also page: the press belongs to the thumb.
                cx.stop_propagation();
                this.scroll_drag = Some(ScrollDrag {
                    key,
                    pointer_y: f32::from(event.position.y),
                    offset_y: f32::from(handle.offset().y),
                });
            })
        };
        let drag_move = {
            let handle = handle.clone();
            cx.listener(move |this, event: &gpui::MouseMoveEvent, _window, cx| {
                let Some(drag) = this.scroll_drag.filter(|drag| drag.key == key) else {
                    return;
                };
                let Some(metrics) = ui::scrollbar_metrics(&handle) else {
                    return;
                };
                // The thumb follows the pointer one-to-one: a pointer delta of
                // dy moves the thumb by dy, which is a scroll delta of
                // dy * max / travel.
                let travel = (metrics.viewport_h - metrics.thumb_h).max(1.0);
                let dy = f32::from(event.position.y) - drag.pointer_y;
                let target = (drag.offset_y - dy * metrics.max / travel).clamp(-metrics.max, 0.0);
                handle.set_offset(gpui::point(px(0.), px(target)));
                cx.notify();
            })
        };
        let drag_end = cx.listener(|this, _event: &gpui::MouseUpEvent, _window, _cx| {
            this.scroll_drag = None;
        });
        let drag_end_out = cx.listener(|this, _event: &gpui::MouseUpEvent, _window, _cx| {
            this.scroll_drag = None;
        });

        ui::scroll_page(ui::ScrollPage {
            key,
            handle,
            show,
            expanded,
            handlers: ui::ScrollbarHandlers {
                hover: Box::new(hover),
                track_press: Box::new(track_press),
                thumb_press: Box::new(thumb_press),
                drag_move: Box::new(drag_move),
                drag_end: Box::new(drag_end),
                drag_end_out: Box::new(drag_end_out),
            },
            children,
            footer,
            p,
        })
    }

    /// The pointer entered or left a page's scrollbar column.
    ///
    /// Win11 keeps the bar visible while the column is hovered, widens the
    /// thumb after 400ms of hover, shrinks it 500ms after the pointer leaves,
    /// and fades the bar out 2s after the last activity. The delays are
    /// executor timers (not wall-clock deadlines) so the test clock can drive
    /// them; every timer checks the generation it was scheduled under, so a
    /// newer hover or scroll supersedes an older timer.
    fn scrollbar_hover(&mut self, key: &'static str, hovered: bool, cx: &mut Context<Self>) {
        let (hover_gen, activity_gen) = {
            let mut bars = self.scrollbars.borrow_mut();
            let state = bars.entry(key).or_default();
            state.hovered = hovered;
            state.hover_gen += 1;
            state.activity_gen += 1;
            (state.hover_gen, state.activity_gen)
        };
        let show = self.hover_flag_by(&format!("scrollbar-show-{key}"));
        if hovered {
            // Entering the column shows the bar at once (opacity change is a
            // quick 83ms fade) and arms the 400ms widen.
            show.set(true);
            cx.notify();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(ui::SCROLLBAR_EXPAND_DELAY_MS))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    let still = view
                        .scrollbars
                        .borrow()
                        .get(key)
                        .is_some_and(|state| state.hovered && state.hover_gen == hover_gen);
                    if still {
                        let expand = view.hover_flag_by(&format!("scrollbar-expand-{key}"));
                        if !expand.get() {
                            expand.set(true);
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
        } else {
            // Leaving: shrink after 500ms, fade out after 2s unless the page
            // scrolls again first (tick_scrollbars restarts both).
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(ui::SCROLLBAR_COLLAPSE_DELAY_MS))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    let still = view
                        .scrollbars
                        .borrow()
                        .get(key)
                        .is_some_and(|state| !state.hovered && state.hover_gen == hover_gen);
                    if still {
                        let expand = view.hover_flag_by(&format!("scrollbar-expand-{key}"));
                        if expand.get() {
                            expand.set(false);
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(ui::SCROLLBAR_HIDE_DELAY_MS))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    let idle =
                        view.scrollbars.borrow().get(key).is_some_and(|state| {
                            !state.hovered && state.activity_gen == activity_gen
                        });
                    if idle {
                        let show = view.hover_flag_by(&format!("scrollbar-show-{key}"));
                        if show.get() {
                            show.set(false);
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
        }
    }

    /// Notices wheel / drag / page scrolling on every page and keeps the
    /// Win11 scrollbar auto-hide honest: scrolling shows the bar and restarts
    /// its 2s fade-out timer. Returns whether a flag changed.
    fn tick_scrollbars(&mut self, cx: &mut Context<Self>) -> bool {
        let keys: Vec<&'static str> = self.scroll_handles.borrow().keys().copied().collect();
        let mut changed = false;
        for key in keys {
            let offset = f32::from(self.scroll_handle(key).offset().y);
            let moved = {
                let mut last = self.scroll_last_offset.borrow_mut();
                // The first look at a page only records its offset; treating
                // it as movement lit the scrollbar for 2s on every fresh page.
                let moved = last.get(key).is_some_and(|prev| *prev != offset);
                last.insert(key, offset);
                moved
            };
            if !moved {
                continue;
            }
            let (activity_gen, hovered) = {
                let mut bars = self.scrollbars.borrow_mut();
                let state = bars.entry(key).or_default();
                state.activity_gen += 1;
                (state.activity_gen, state.hovered)
            };
            let show = self.hover_flag_by(&format!("scrollbar-show-{key}"));
            if !show.get() {
                show.set(true);
                changed = true;
            }
            if !hovered {
                // Restart the 2s fade-out; a hover or another scroll bumps
                // activity_gen and supersedes this timer.
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(ui::SCROLLBAR_HIDE_DELAY_MS))
                        .await;
                    let _ = this.update(cx, |view, cx| {
                        let idle = view.scrollbars.borrow().get(key).is_some_and(|state| {
                            !state.hovered && state.activity_gen == activity_gen
                        });
                        if idle {
                            let show = view.hover_flag_by(&format!("scrollbar-show-{key}"));
                            if show.get() {
                                show.set(false);
                                cx.notify();
                            }
                        }
                    });
                })
                .detach();
            }
        }
        changed
    }

    /// A Win11 toggle row whose knob, fill and transitions follow the
    /// `ToggleSwitch` storyboards; the previous frame's state is remembered so
    /// a first frame paints statically and every change animates from it.
    fn switch_row(
        &self,
        id: &'static str,
        (title, subtitle): (&str, &str),
        on: bool,
        p: &ui::Palette,
        on_toggle: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let hover = self.hover_flag_by(&format!("switch-hover-{id}"));
        let pressed = self.hover_flag_by(&format!("switch-pressed-{id}"));
        let visual = ui::SwitchVisual {
            on,
            hovered: hover.get(),
            pressed: pressed.get(),
        };
        let transition = {
            let mut paints = self.switch_paints.borrow_mut();
            if let Some(paint) = paints.get_mut(id) {
                if paint.last != visual {
                    paint.from = paint.last;
                    paint.last = visual;
                    paint.epoch += 1;
                }
                Some(ui::SwitchTransition {
                    epoch: paint.epoch,
                    from: paint.from,
                })
            } else {
                paints.insert(
                    id,
                    SwitchPaint {
                        last: visual,
                        from: visual,
                        epoch: 0,
                    },
                );
                None
            }
        };
        let hover_listener = {
            let hover = hover.clone();
            cx.listener(move |_, hovered: &bool, _window, cx| {
                if hover.get() != *hovered {
                    hover.set(*hovered);
                    cx.notify();
                }
            })
        };
        let press = {
            let pressed = pressed.clone();
            cx.listener(move |_, _event: &gpui::MouseDownEvent, _window, cx| {
                if !pressed.get() {
                    pressed.set(true);
                    cx.notify();
                }
            })
        };
        let release = {
            let pressed = pressed.clone();
            cx.listener(move |_, _event: &gpui::MouseUpEvent, _window, cx| {
                if pressed.get() {
                    pressed.set(false);
                    cx.notify();
                }
            })
        };
        let release_out = {
            let pressed = pressed.clone();
            cx.listener(move |_, _event: &gpui::MouseUpEvent, _window, cx| {
                if pressed.get() {
                    pressed.set(false);
                    cx.notify();
                }
            })
        };
        ui::switch_row(
            id,
            title,
            subtitle,
            visual,
            transition,
            p,
            ui::SwitchHandlers {
                click: Box::new(on_toggle),
                hover: Box::new(hover_listener),
                press: Box::new(press),
                release: Box::new(release),
                release_out: Box::new(release_out),
            },
        )
    }

    /// The log as a Win11 flyout: a centred floating card above the status
    /// bar, a little narrower than the panel, with a two-layer shadow. It
    /// floats over the page instead of shrinking it; clicking outside
    /// dismisses it (light dismiss, except over the status bar, whose 日志
    /// item is the toggle) while clicks inside the card do nothing.
    fn render_log_tooltip(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let rows: Vec<_> = self
            .log
            .iter()
            .rev()
            .take(LOG_ROWS)
            .map(|entry| ui::log_row(entry.level, &entry.message, p))
            .collect();
        // Win11 flyout elevation: a soft ambient shadow under a tight key
        // shadow; deepens in dark theme where the surface needs the lift.
        let dark = matches!(
            self.appearance,
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        );
        let (ambient, key) = if dark { (0.48, 0.30) } else { (0.14, 0.10) };
        let shadow = |alpha: f32, blur: f32, y: f32| gpui::BoxShadow {
            color: gpui::hsla(0., 0., 0., alpha),
            offset: gpui::point(px(0.), px(y)),
            blur_radius: px(blur),
            spread_radius: px(0.),
            inset: false,
        };
        div()
            .id("log-tooltip")
            .debug_selector(|| "log-tooltip".into())
            .absolute()
            .left(px(LOG_MARGIN))
            .bottom(px(ui::STATUS_BAR_H + LOG_GAP))
            .w(px(ui::PANEL_W - 2.0 * LOG_MARGIN))
            .max_h(px(LOG_MAX_H))
            .rounded(px(8.))
            .bg(argb(p.bg_tertiary))
            .border_1()
            .border_color(argb(p.card_stroke))
            .shadow(vec![shadow(ambient, 16., 8.), shadow(key, 2., 0.)])
            .overflow_hidden()
            .px(px(12.))
            .py(px(8.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .on_mouse_down_out(
                cx.listener(|this, event: &gpui::MouseDownEvent, _window, cx| {
                    // The status bar is the toggle: closing here first would make
                    // the click on 日志 re-open the card.
                    if this.log_open && f32::from(event.position.y) < STATUS_TOP {
                        this.log_open = false;
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pb(px(4.))
                    .border_b_1()
                    .border_color(argb(p.divider))
                    .child(
                        div()
                            .text_size(px(ui::CAPTION.size))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(argb(p.text_secondary))
                            .child("运行日志"),
                    )
                    .child(ui::hyperlink_button(
                        SharedString::from("log-flyout-open-file"),
                        Some(ui::Icon::FolderOpen),
                        "定位日志文件",
                        true,
                        p,
                        cx.listener(|_, _, _, _| {
                            let path = crate::logger::ensure_exists();
                            let parent = path
                                .parent()
                                .map_or_else(std::env::temp_dir, std::path::Path::to_path_buf);
                            crate::tray::reveal_in_explorer(&path, &parent);
                        }),
                    )),
            )
            .children(rows)
            .with_animation(
                ("log-tooltip", self.log_epoch),
                Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()),
                |el, delta| {
                    el.opacity(delta)
                        .bottom(px(ui::STATUS_BAR_H + LOG_GAP + 6. * (1. - delta)))
                },
            )
            .into_any_element()
    }
}

impl Render for RootView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(self.appearance);

        // Keep the panel at its design size: Aero Snap (dragging the titlebar
        // to a screen edge) can leave the window stretched, and Win32-side
        // SetWindowPos does not always make gpui re-lay out the content.
        let design = gpui::size(px(ui::PANEL_W), px(ui::PANEL_H));
        if _window.bounds().size != design {
            _window.resize(design);
        }

        if let LoginView::Waiting { matrix, tips } = &self.login {
            let matrix = matrix.clone();
            let tips = tips.clone();
            return self.render_login(p, &matrix, &tips, cx);
        }

        let on_select = cx.listener(|this, index: &u8, _window, cx| {
            let next = match index {
                1 => Tab::Clipboard,
                2 => Tab::Account,
                3 => Tab::Settings,
                _ => Tab::Share,
            };
            if next != this.tab {
                // Remember where the indicator slides from, and bump the
                // epoch so the page fade restarts for the new tab.
                this.tab_previous = this.tab;
                this.tab = next;
                this.tab_epoch = this.tab_epoch.wrapping_add(1);
            }
            cx.notify();
        });
        let dismiss_banner = cx.listener(|this, _, _window, cx| {
            this.banner = None;
            cx.notify();
        });
        let toggle_log = cx.listener(|this, _, _window, cx| {
            this.log_open = !this.log_open;
            this.log_epoch = this.log_epoch.wrapping_add(1);
            cx.notify();
        });
        let quit = cx.listener(|this, _, _window, cx| {
            // The status bar's power button must also ask GPUI's message loop
            // to exit. Raising the close-intercept flag alone generates no
            // close message, so it left the resident app running in the tray.
            this.log.push(LogEntry::info("正在退出…"));
            crate::request_quit(cx);
        });

        // A short fade on tab change: Fluent pages cross-fade rather than
        // snapping. The epoch in the animation id restarts it per switch.
        let page = div()
            .debug_selector({
                let tab = self.tab;
                // Keyed by tab so a test can tell "this page was drawn" from a
                // selector left over from an earlier frame.
                move || format!("page-{tab:?}")
            })
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .child(match self.tab {
                Tab::Share => self.render_share(p, cx),
                Tab::Clipboard => self.render_clipboard(p, cx),
                Tab::Account => self.render_account(p, cx),
                Tab::Settings => self.render_settings(p, cx),
            });
        // The page cross-fades on a tab switch. The very first frame of the
        // process is the window's own flyout motion, though; a page fade on
        // top of it made the content appear to fly in separately from the
        // frame, so epoch 0 paints the page statically.
        let content: gpui::AnyElement = if self.tab_epoch == 0 {
            page.into_any_element()
        } else {
            page.with_animation(
                ("page", self.tab_epoch),
                Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint()),
                |el, delta| el.opacity(delta),
            )
            .into_any_element()
        };

        let banner = self.banner.as_ref().map(|banner| {
            let action = banner.action.as_ref().map(|(label, target)| {
                let target = target.clone();
                let handler = Box::new(cx.listener(move |_, _, _, _| {
                    if target == crate::mirror::decoder::HEVC_EXTENSION_STORE_URL {
                        crate::mirror::decoder::open_hevc_extension_store();
                    } else {
                        Self::open_external(&target);
                    }
                })) as ui::ClickHandler;
                (label.as_str(), handler)
            });
            div()
                .px(px(ui::PAGE_PAD))
                .pt(px(4.))
                .pb(px(4.))
                .child(ui::info_bar(
                    banner.severity,
                    banner.title.as_deref(),
                    &banner.message,
                    action,
                    p,
                    dismiss_banner,
                ))
        });

        // The log tooltip floats over the panel as a Win11 flyout: an absolute
        // card above the status bar, so the page keeps its height instead of
        // being pushed up by a drawer.
        let log_overlay: Vec<gpui::AnyElement> = if self.log_open {
            vec![self.render_log_tooltip(p, cx)]
        } else {
            Vec::new()
        };

        let reveal = self.reveal_state();
        let root = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(argb(p.bg))
            .text_color(argb(p.text))
            .child(self.render_titlebar(p, cx))
            .child(div().h(px(1.)).w_full().flex_shrink_0().bg(argb(p.divider)))
            .child(
                div()
                    .px(px(ui::PAGE_PAD))
                    .pt(px(10.))
                    .child(self.render_header(p, cx)),
            )
            // The tab strip's 48px pane already carries the breathing room an
            // extra margin would double.
            .child(div().px(px(ui::PAGE_PAD)).child(ui::segmented(
                self.tab.index(),
                self.tab_previous.index(),
                p,
                move |index, window, cx| on_select(&index, window, cx),
            )))
            .children(banner)
            .child(content)
            .child(ui::status_bar(
                env!("CARGO_PKG_VERSION"),
                self.log_open,
                p,
                toggle_log,
                quit,
            ))
            .children(log_overlay);
        Self::animate_reveal(root, reveal)
    }
}

impl RootView {
    /// The panel's open/close state as the render saw it.
    fn reveal_state(&self) -> RevealState {
        RevealState {
            revealed: self.revealed,
            closing: self.closing,
            reveal_epoch: self.reveal_epoch,
            close_epoch: self.close_epoch,
        }
    }

    /// Wraps the panel's root in the Win11 flyout motion.
    ///
    /// Hidden: fully transparent, so the frame Windows presents on the next
    /// `SW_SHOW` is blank rather than stale content. Opening: fades in while
    /// rising `OPEN_SLIDE`px from the tray over `OPEN_ANIMATION`. Closing:
    /// fades out while sinking over `CLOSE_ANIMATION`, after which
    /// `request_close` hides the window. Steady state is the finished open
    /// animation — progress 1 means no offset and full opacity.
    ///
    /// The fade is real: the DirectX swap chain is composed with premultiplied
    /// alpha, so an unpainted or transparent root shows the desktop through.
    fn animate_reveal(root: gpui::Div, reveal: RevealState) -> gpui::AnyElement {
        let root = root.relative();
        if !reveal.revealed {
            return root.opacity(0.0).into_any_element();
        }
        if reveal.closing {
            return root
                .with_animation(
                    ("panel-close", reveal.close_epoch),
                    Animation::new(CLOSE_ANIMATION).with_easing(gpui::ease_in_out),
                    move |el, delta| el.opacity(1.0 - delta).top(px(delta * CLOSE_SLIDE)),
                )
                .into_any_element();
        }
        root.with_animation(
            ("panel-open", reveal.reveal_epoch),
            Animation::new(OPEN_ANIMATION).with_easing(ease_out_quint()),
            move |el, delta| el.opacity(delta).top(px((1.0 - delta) * OPEN_SLIDE)),
        )
        .into_any_element()
    }
}

/// Serialises every headless test in the binary: gpui's test platform, the
/// tray request flags and the environment are process-wide, so two panels at
/// once once had one test's show request consumed by another's poller.
#[cfg(all(test, feature = "headless-tests"))]
pub(crate) fn headless_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Headless layout tests: the real `RootView`, drawn through gpui's test
/// platform with no window ever shown.
///
/// These exist because "it compiles" has twice shipped an invisible panel
/// (transparent text, a blank logo). The test text system approximates glyph
/// widths, so the assertions are about the fixed geometry WinUI prescribes —
/// bar heights, paddings, where each control lands — and about hit-testing: a
/// simulated click on a tab header must select that tab.
#[cfg(all(test, feature = "headless-tests"))]
mod headless {
    use super::*;
    use gpui::{Bounds, Entity, Modifiers, Pixels, VisualTestContext, size};

    /// The drawn panel with a handle on its view.
    struct Panel {
        view: Entity<RootView>,
        cx: &'static mut VisualTestContext,
        /// Held for the panel's life: the tray request flags, the service
        /// seam and the environment are process-wide, so panels must not
        /// overlap (one test's show request was once consumed by another
        /// test's poller, which then played the open animation mid-assertion).
        _serial: std::sync::MutexGuard<'static, ()>,
    }

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        super::headless_serial()
    }

    impl Panel {
        /// Opens the panel at its design size in the given theme, receiver off.
        fn new(appearance: gpui::WindowAppearance) -> Self {
            let _serial = serial();
            SERVICE_ENABLED.store(false, Ordering::SeqCst);
            // Toggles persist their state; keep that away from the user's real
            // settings.json for the whole test process.
            static ISOLATE_APPDATA: std::sync::Once = std::sync::Once::new();
            ISOLATE_APPDATA.call_once(|| {
                let dir = std::env::temp_dir()
                    .join("mcl-headless-tests")
                    .join("Roaming");
                let log_dir = std::env::temp_dir().join("mcl-headless-tests").join("Logs");
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::create_dir_all(&log_dir);
                // Every read of the environment in this process happens after
                // this point, on threads spawned later, so no reader races.
                unsafe {
                    std::env::set_var("APPDATA", dir);
                    std::env::set_var("MCL_LOG_DIR", log_dir);
                }
            });
            let mut cx = gpui::TestAppContext::single();
            let (view, _) = cx.add_window_view(|window, cx| {
                RootView::build(appearance, Settings::default(), window, cx)
            });
            let handle = cx.update(|app| {
                app.windows()
                    .into_iter()
                    .next()
                    .expect("the panel window is open")
            });
            let mut panel = Self {
                view,
                cx: VisualTestContext::from_window(handle, &cx).into_mut(),
                _serial,
            };
            // The test window opens at the test display's size; shrink it to the
            // panel's design size so the frame is laid out like the real one.
            panel
                .cx
                .simulate_resize(size(px(ui::PANEL_W), px(ui::PANEL_H)));
            panel.draw();
            panel
        }

        fn draw(&mut self) {
            // Two frame hand-offs. The first populates the ScrollHandle state
            // during layout; the scrollbar reads it back while rendering the
            // next frame. gpui's test platform does not run its animation-frame
            // callbacks on its own, so deliver them explicitly before drawing.
            for _ in 0..2 {
                self.cx.update(|window, cx| {
                    window.simulate_next_frame(cx);
                    window.refresh();
                    let _clear = window.draw(cx);
                });
                self.cx.run_until_parked();
            }
        }

        /// Mutates the view, then redraws.
        fn with(&mut self, f: impl FnOnce(&mut RootView, &mut Context<RootView>)) {
            let view = self.view.clone();
            self.cx.update(|_, app| {
                view.update(app, |view, cx| {
                    f(view, cx);
                    cx.notify();
                })
            });
            self.draw();
        }

        fn read<R>(&mut self, f: impl FnOnce(&RootView) -> R) -> R {
            let view = self.view.clone();
            self.cx.read(|app| f(view.read(app)))
        }

        /// Bounds of the element carrying the debug selector, or `None`.
        fn find(&mut self, selector: &'static str) -> Option<Bounds<Pixels>> {
            self.cx.debug_bounds(selector)
        }

        fn bounds(&mut self, selector: &'static str) -> Bounds<Pixels> {
            self.find(selector)
                .unwrap_or_else(|| panic!("no element with selector {selector}"))
        }

        /// Clicks the centre of the element with the given selector.
        fn click(&mut self, selector: &'static str) {
            let centre = self.bounds(selector).center();
            self.cx.simulate_mouse_move(centre, None, Modifiers::none());
            self.cx.simulate_click(centre, Modifiers::none());
            self.draw();
        }

        /// Scrolls the element under `selector` by `lines` (negative = down).
        fn scroll(&mut self, selector: &'static str, lines: f32) {
            let centre = self.bounds(selector).center();
            self.cx.simulate_event(gpui::ScrollEvent {
                position: centre,
                delta: gpui::ScrollDelta::Lines(gpui::point(0.0, lines)),
                modifiers: Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            });
            self.draw();
        }

        /// Switches to a tab by clicking its header, as a user would.
        fn open_tab(&mut self, tab: Tab) {
            self.click(match tab {
                Tab::Share => "seg-0",
                Tab::Clipboard => "seg-1",
                Tab::Account => "seg-2",
                Tab::Settings => "seg-3",
            });
            assert_eq!(self.read(RootView::current_tab), tab);
            // Positive check only: the selector map is never pruned between
            // frames, so an absent element can only be inferred from geometry.
            assert!(
                self.find(page_selector(tab)).is_some(),
                "the {tab:?} page was not drawn"
            );
        }
    }

    /// Selector of the content area while `tab` is showing.
    fn page_selector(tab: Tab) -> &'static str {
        Box::leak(format!("page-{tab:?}").into_boxed_str())
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.6
    }

    fn height(b: Bounds<Pixels>) -> f32 {
        f32::from(b.size.height)
    }

    fn width(b: Bounds<Pixels>) -> f32 {
        f32::from(b.size.width)
    }

    fn top(b: Bounds<Pixels>) -> f32 {
        f32::from(b.origin.y)
    }

    fn left(b: Bounds<Pixels>) -> f32 {
        f32::from(b.origin.x)
    }

    fn bottom(b: Bounds<Pixels>) -> f32 {
        top(b) + height(b)
    }

    fn right(b: Bounds<Pixels>) -> f32 {
        left(b) + width(b)
    }

    /// Titlebar (32) + divider (1) + header padding (10) + header row (40).
    const HEADER_BOTTOM: f32 = ui::TITLEBAR_H + 1.0 + 10.0 + 40.0;
    /// Plus the 48px tab strip.
    const TABS_BOTTOM: f32 = HEADER_BOTTOM + ui::NAV_PANE_H;
    /// The 36px status bar sits at the bottom of the panel.
    const CONTENT_W: f32 = ui::PANEL_W - 2.0 * ui::PAGE_PAD;

    /// Everything that must hold on every page in every state.
    fn assert_fixed_frame(panel: &mut Panel) {
        let logo = panel.bounds("brand-logo");
        assert!(
            close(width(logo), 40.0) && close(height(logo), 40.0),
            "{logo:?}"
        );
        assert!(close(left(logo), ui::PAGE_PAD), "logo {logo:?}");

        let action = panel.bounds("header-action");
        assert!(close(height(action), 32.0), "{action:?}");
        assert!(width(action) >= 48.0 - 0.6, "{action:?}");
        assert!(
            close(right(action), ui::PANEL_W - ui::PAGE_PAD),
            "{action:?}"
        );
        // The button is vertically centred on the 40px header row.
        assert!(
            close(top(logo) + 20.0, top(action) + 16.0),
            "{logo:?} vs {action:?}"
        );

        for index in 0_u8..4 {
            let tab = panel.bounds(match index {
                0 => "seg-0",
                1 => "seg-1",
                2 => "seg-2",
                _ => "seg-3",
            });
            assert!(
                close(width(tab), ui::nav_item_width()) && close(height(tab), 40.0),
                "{tab:?}"
            );
            assert!(
                close(
                    left(tab),
                    ui::PAGE_PAD + ui::nav_item_width() * f32::from(index)
                ) && close(top(tab), HEADER_BOTTOM),
                "{tab:?}"
            );
        }

        let bar = panel.bounds("status-bar");
        assert!(
            close(height(bar), 36.0)
                && close(width(bar), ui::PANEL_W)
                && close(left(bar), 0.0)
                && close(bottom(bar), ui::PANEL_H),
            "{bar:?}"
        );
    }

    fn assert_page_between(panel: &mut Panel, tab: Tab, expected_top: f32, expected_bottom: f32) {
        let page = panel.bounds(page_selector(tab));
        assert!(
            close(top(page), expected_top) && close(bottom(page), expected_bottom),
            "page {page:?}, expected {expected_top}..{expected_bottom}"
        );
    }

    fn tab_selector(index: u8) -> &'static str {
        match index {
            0 => "seg-0",
            1 => "seg-1",
            2 => "seg-2",
            _ => "seg-3",
        }
    }

    /// Right after a click the indicator is still sliding (a real-time
    /// 220ms animation), so only its size and baseline can be checked.
    fn assert_indicator_on_strip(panel: &mut Panel, index: u8) {
        let tab = panel.bounds(tab_selector(index));
        let indicator = panel.bounds("seg-indicator");
        assert!(
            close(width(indicator), 16.0) && close(height(indicator), 3.0),
            "{indicator:?}"
        );
        assert!(
            close(bottom(indicator), bottom(tab)),
            "{indicator:?} in {tab:?}"
        );
    }

    /// The selection indicator sits inside the selected tab, centred, 16x3.
    fn assert_indicator_under(panel: &mut Panel, index: u8) {
        let tab = panel.bounds(tab_selector(index));
        let indicator = panel.bounds("seg-indicator");
        assert!(
            close(width(indicator), 16.0) && close(height(indicator), 3.0),
            "{indicator:?}"
        );
        assert!(
            close(left(indicator) - left(tab), (width(tab) - 16.0) / 2.0)
                && close(bottom(indicator), bottom(tab)),
            "{indicator:?} in {tab:?}"
        );
    }

    #[test]
    fn share_page_has_the_fluent_frame() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert_fixed_frame(&mut panel);
        assert_indicator_under(&mut panel, 0);
        assert_page_between(&mut panel, Tab::Share, TABS_BOTTOM, STATUS_TOP);

        let empty = panel.bounds("empty-peers");
        assert!(close(left(empty), ui::PAGE_PAD) && close(width(empty), CONTENT_W));
        assert!(height(empty) >= 100.0, "{empty:?}");
        let send = panel.bounds("send-box");
        assert!(
            close(width(send), CONTENT_W) && height(send) >= 84.0,
            "{send:?}"
        );
        assert!(top(send) > bottom(empty), "{send:?} below {empty:?}");
        let history = panel.bounds("empty-transfers");
        assert!(top(history) > bottom(send), "{history:?} below {send:?}");
    }

    #[test]
    fn clicking_a_tab_header_selects_that_tab() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Settings);
        assert!(panel.find("card-service").is_some());
        assert_indicator_on_strip(&mut panel, 3);
        panel.open_tab(Tab::Clipboard);
        let card = panel.bounds("card-clipboard");
        assert!(
            close(left(card), ui::PAGE_PAD) && close(width(card), CONTENT_W),
            "clipboard card {card:?}"
        );
        panel.open_tab(Tab::Account);
        let card = panel.bounds("card-account");
        assert!(
            close(left(card), ui::PAGE_PAD) && close(width(card), CONTENT_W),
            "account card {card:?}"
        );
        // The login button is pinned under the scrolling part, above the
        // status bar, not floating after the card.
        let login = panel.bounds("login");
        assert!(
            close(bottom(login), STATUS_TOP - ui::PAGE_PAD) && close(height(login), 32.0),
            "{login:?}"
        );
        panel.open_tab(Tab::Share);
        assert!(panel.find("send-box").is_some());
        assert_indicator_on_strip(&mut panel, 0);
    }

    fn assert_same_box(a: Bounds<Pixels>, b: Bounds<Pixels>, what: &str) {
        // Within the 1px border: the fade layer fills the padding box.
        assert!(
            (left(a) - left(b)).abs() <= 1.1
                && (top(a) - top(b)).abs() <= 1.1
                && (right(a) - right(b)).abs() <= 1.1
                && (bottom(a) - bottom(b)).abs() <= 1.1,
            "{what}: {a:?} vs {b:?}"
        );
    }

    /// The hover tint must sit exactly on its card. Taffy places an absolute
    /// child at the content-box origin, so while the card carried its own
    /// padding the tint came out shifted by the padding and hanging over the
    /// edge — the "crooked shadow" in the user's screenshot.
    #[test]
    fn hover_tints_align_with_their_surfaces() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        let send = panel.bounds("send-box");
        // The send box shell has no border or padding, so its outline and
        // both fade layers coincide with it exactly (they sat 1px inside while
        // the shell carried the border, which read as a crooked double frame).
        for layer in [
            "send-box-outline",
            "fade-send-box-hover",
            "fade-send-box-drag",
        ] {
            let box_ = panel.bounds(layer);
            assert!(
                close(left(box_), left(send))
                    && close(right(box_), right(send))
                    && close(top(box_), top(send))
                    && close(bottom(box_), bottom(send)),
                "{layer} {box_:?} must coincide with the send box {send:?}"
            );
        }
        panel.with(|view, _| {
            view.peers = vec![peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true)];
            view.picked = vec![std::path::PathBuf::from("C:/tmp/a.jpg")];
        });
        let card = panel.bounds("peer-28DD5FF0");
        assert_same_box(panel.bounds("fade-peer-28DD5FF0"), card, "device card");
    }

    /// The log opens as a Win11 flyout, not a drawer: a centred card above the
    /// status bar, a little narrower than the panel, floating over the page
    /// (which keeps its full height), dismissed by a click outside it — except
    /// on the status bar, whose 日志 item is the toggle.
    #[test]
    fn log_tooltip_floats_centered_above_the_status_bar() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        // Closed at rest: the page reaches the status bar, no card.
        assert_page_between(&mut panel, Tab::Share, TABS_BOTTOM, STATUS_TOP);
        assert!(panel.find("log-tooltip").is_none());

        panel.click("status-log");
        assert!(
            panel.read(|view| view.log_open),
            "clicking 日志 opens the card"
        );
        settle(&mut panel);
        let tip = panel.bounds("log-tooltip");
        assert!(
            close(width(tip), ui::PANEL_W - 2.0 * LOG_MARGIN)
                && close(left(tip), LOG_MARGIN)
                && close(right(tip), ui::PANEL_W - LOG_MARGIN),
            "the card is centred and a little narrower than the panel: {tip:?}"
        );
        assert!(
            close(bottom(tip), STATUS_TOP - LOG_GAP)
                && height(tip) > 20.0
                && height(tip) <= LOG_MAX_H,
            "the card floats LOG_GAP above the status bar: {tip:?}"
        );
        // It floats over the page: nothing gets pushed up.
        assert_page_between(&mut panel, Tab::Share, TABS_BOTTOM, STATUS_TOP);
        assert_fixed_frame(&mut panel);
        // Clicking inside the card leaves it open.
        panel.click("log-tooltip");
        assert!(panel.read(|view| view.log_open));
        // Clicking the page outside it dismisses the card (light dismiss) and
        // the page keeps its geometry.
        let page = panel.bounds(page_selector(Tab::Share));
        panel
            .cx
            .simulate_mouse_move(page.center(), None, Modifiers::none());
        panel.cx.simulate_click(page.center(), Modifiers::none());
        panel.draw();
        assert!(
            !panel.read(|view| view.log_open),
            "a click outside the card dismisses it"
        );
        assert_page_between(&mut panel, Tab::Share, TABS_BOTTOM, STATUS_TOP);

        // The status bar item toggles: open, then closed (the click on it is
        // not treated as an outside click that would reopen the card).
        panel.click("status-log");
        assert!(panel.read(|view| view.log_open));
        let item = panel.bounds("status-log");
        assert!(close(height(item), 28.0), "{item:?}");
        panel.click("status-log");
        assert!(!panel.read(|view| view.log_open));
        assert_page_between(&mut panel, Tab::Share, TABS_BOTTOM, STATUS_TOP);
    }

    #[test]
    fn banner_pushes_the_page_down_by_its_own_height() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert_page_between(&mut panel, Tab::Share, TABS_BOTTOM, STATUS_TOP);
        panel.with(|view, _| {
            view.banner = Some(Banner::transient(
                "已接收文件",
                "hqline.mp4 · 254.2 MB，已保存到接收目录",
            ));
        });
        let bar = panel.bounds("info-bar");
        assert!(
            height(bar) >= 48.0 && close(left(bar), ui::PAGE_PAD),
            "{bar:?}"
        );
        let close_button = panel.bounds("info-bar-close");
        assert!(close(height(close_button), 38.0), "{close_button:?}");
        // 4px below the bar (its container's bottom padding) before the page.
        assert_page_between(&mut panel, Tab::Share, bottom(bar) + 4.0, STATUS_TOP);
        panel.click("info-bar-close");
        assert!(panel.read(|view| view.banner.is_none()));
        assert_page_between(&mut panel, Tab::Share, TABS_BOTTOM, STATUS_TOP);
    }

    /// The send box is the one place files come from: there is no second
    /// 选择文件 button in the header, a plain pointer pass lights nothing up,
    /// an Explorer drag lights the box while it is over it and only then, the
    /// drop reaches the handler, and a click opens the picker.
    #[test]
    fn send_box_is_the_single_pick_and_drop_target() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert!(
            panel.find("pick-files").is_none(),
            "the header must not carry a second pick button"
        );
        let send = panel.bounds("send-box");
        // Hovering the box drives the fade to the accent dashed frame.
        panel
            .cx
            .simulate_mouse_move(send.center(), None, Modifiers::none());
        panel.draw();
        assert!(
            panel.read(|view| view.hover_flag_by("send-box-hover").get()),
            "hovering the box lights the accent dashed frame"
        );
        assert!(
            !panel.read(|view| view.hover_flag_by("send-box-drag").get()),
            "a plain pointer pass is not a drag-over"
        );
        assert!(!panel.cx.read(|app| app.has_active_drag()));
        let away = panel.bounds("status-bar").center();
        panel.cx.simulate_mouse_move(away, None, Modifiers::none());
        panel.draw();
        assert!(
            !panel.read(|view| view.hover_flag_by("send-box-hover").get()),
            "leaving the box fades the accent back out"
        );
        panel
            .cx
            .simulate_mouse_move(send.center(), None, Modifiers::none());
        panel.draw();
        assert!(panel.read(|view| view.hover_flag_by("send-box-hover").get()));

        // What the platform sends for an Explorer drag: enter, then positions.
        panel.cx.simulate_event(gpui::FileDropEvent::Entered {
            position: send.center(),
            paths: gpui::ExternalPaths::default(),
        });
        panel.cx.simulate_event(gpui::FileDropEvent::Pending {
            position: send.center(),
        });
        panel.draw();
        assert!(
            panel.read(|view| view.hover_flag_by("send-box-drag").get()),
            "the drag is over the box"
        );
        // Moving the drag off the box clears it again.
        let elsewhere = panel.bounds("seg-1").center();
        panel.cx.simulate_event(gpui::FileDropEvent::Pending {
            position: elsewhere,
        });
        panel.draw();
        assert!(!panel.read(|view| view.hover_flag_by("send-box-drag").get()));
        panel.cx.simulate_event(gpui::FileDropEvent::Pending {
            position: send.center(),
        });
        panel.draw();
        assert!(panel.read(|view| view.hover_flag_by("send-box-drag").get()));

        panel.cx.simulate_event(gpui::FileDropEvent::Submit {
            position: send.center(),
        });
        panel.draw();
        assert!(
            !panel.cx.read(|app| app.has_active_drag()),
            "the drop ends the drag"
        );
        assert!(!panel.read(|view| view.hover_flag_by("send-box-drag").get()));
        // The drop reached the handler (the test double carries no paths, so
        // it is reported as "nothing droppable").
        let last = panel.read(|view| view.log.last().map(|entry| entry.message.clone()));
        assert!(
            last.as_deref()
                .is_some_and(|m| m.contains("未找到可发送的常规文件")),
            "{last:?}"
        );

        // Clicking the box is the picker (disabled under the test seam, so it
        // must simply be a no-op that leaves the frame intact).
        panel.click("send-box");
        assert_fixed_frame(&mut panel);
    }
    /// histories.
    #[test]
    fn long_lists_scroll_instead_of_squashing() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| {
            view.picked = (0..6)
                .map(|n| std::path::PathBuf::from(format!("C:/tmp/photo-{n}.jpg")))
                .collect();
            view.transfers = (0..8)
                .map(|n| Transfer {
                    direction: Direction::Inbound,
                    name: format!("clip-{n}.mp4"),
                    size: "1.0 MB".to_owned(),
                    peer: None,
                    path: None,
                })
                .collect();
        });
        let page = panel.bounds(page_selector(Tab::Share));
        let send = panel.bounds("send-box");
        assert!(
            height(send) > 84.0,
            "staged list keeps its height: {send:?}"
        );
        // The last row's reveal button is laid out at full size below the fold.
        let last = panel.bounds("transfer-open-7");
        assert!(close(height(last), 28.0), "{last:?}");
        assert!(top(last) > bottom(page), "{last:?} starts below {page:?}");
        panel.scroll(page_selector(Tab::Share), -40.0);
        let page = panel.bounds(page_selector(Tab::Share));
        let last = panel.bounds("transfer-open-7");
        assert!(
            bottom(last) <= bottom(page),
            "{last:?} scrolled into {page:?}"
        );
        assert!(close(height(last), 28.0), "{last:?}");
    }

    /// The open/close motion is time-based and painted, so the harness can
    /// only pin its state machine: a tray show request reveals the panel on
    /// the next poll tick, a close request plays the close animation and
    /// hides when it ends, and a reveal that lands mid-close wins.
    #[test]
    fn tray_show_and_hide_requests_drive_the_reveal_state() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert!(panel.read(|view| !view.revealed && !view.closing));
        // The login page and the panel both render blank while hidden.
        assert_fixed_frame(&mut panel);

        // Let the poller reach its first sleep before moving the test clock.
        panel.cx.run_until_parked();
        crate::tray::show_panel();
        panel.cx.executor().advance_clock(POLL_INTERVAL);
        panel.cx.run_until_parked();
        panel.draw();
        assert!(
            panel.read(|view| view.revealed && !view.closing && view.reveal_epoch == 1),
            "a tray show request reveals the panel on the next poll tick"
        );

        if !crate::tray::animations_enabled() {
            return; // the user turned Windows animations off: no close state
        }
        panel.with(|view, cx| view.request_close(cx));
        assert!(panel.read(|view| view.closing && view.revealed));

        // A tray click during the fade re-opens instead of hiding.
        crate::tray::show_panel();
        panel.cx.executor().advance_clock(POLL_INTERVAL);
        panel.cx.run_until_parked();
        panel.draw();
        assert!(panel.read(|view| view.revealed && !view.closing && view.reveal_epoch == 2));
        panel
            .cx
            .executor()
            .advance_clock(CLOSE_ANIMATION + Duration::from_millis(50));
        panel.cx.run_until_parked();
        panel.draw();
        assert!(
            panel.read(|view| view.revealed && !view.closing),
            "the pending hide from the cancelled close must not fire"
        );

        panel.with(|view, cx| view.request_close(cx));
        assert!(panel.read(|view| view.closing));
        panel
            .cx
            .executor()
            .advance_clock(CLOSE_ANIMATION + Duration::from_millis(50));
        panel.cx.run_until_parked();
        panel.draw();
        assert!(panel.read(|view| !view.revealed && !view.closing));
        assert_fixed_frame(&mut panel);
    }

    /// Lets an animation (switch knob, log flyout) finish: draw so the
    /// animation starts, advance the executor clock past its duration (gpui
    /// drives animations from the executor clock, which the test scheduler
    /// controls) and draw again.
    fn settle(panel: &mut Panel) {
        panel.draw();
        panel
            .cx
            .executor()
            .advance_clock(Duration::from_millis(220));
        panel.cx.run_until_parked();
        panel.draw();
    }

    /// Advances the test clock in one step and lets the poller and any
    /// executor timers (scrollbar expand / collapse / hide) run.
    fn advance(panel: &mut Panel, ms: u64) {
        panel.cx.run_until_parked();
        panel.cx.executor().advance_clock(Duration::from_millis(ms));
        panel.cx.run_until_parked();
        panel.draw();
    }

    /// The caption ✕ must dismiss the panel. Its client-click path goes
    /// straight to `request_close` (the OS `WM_CLOSE` path is deferred in
    /// main.rs, because inside that callback the window is still on the update
    /// stack and re-entering it through `WindowHandle::update` fails — which is
    /// how the close button ended up dead), plays the close animation and
    /// ends hidden.
    #[test]
    fn caption_close_click_dismisses_the_panel() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        // Open the way the tray does: a show request picked up by the poller.
        panel.cx.run_until_parked();
        crate::tray::show_panel();
        panel.cx.executor().advance_clock(POLL_INTERVAL);
        panel.cx.run_until_parked();
        panel.draw();
        assert!(panel.read(|view| view.revealed && !view.closing));
        settle(&mut panel);

        panel.click("caption-close");
        assert!(
            panel.read(|view| view.closing || !view.revealed),
            "the click starts the close (animation, or an immediate hide)"
        );
        advance(&mut panel, CLOSE_ANIMATION.as_millis() as u64 + 50);
        assert!(
            panel.read(|view| !view.revealed && !view.closing),
            "the panel ends hidden"
        );
        assert_fixed_frame(&mut panel);
    }

    /// The status bar's power button must really ask GPUI to exit. Setting
    /// `tray::QUIT_REQUESTED` alone only opens the close interceptor; nothing
    /// generated the close message, so the app stayed resident in the tray.
    #[test]
    fn power_button_dispatches_app_quit() {
        struct ResetQuitFlags;
        impl Drop for ResetQuitFlags {
            fn drop(&mut self) {
                crate::QUITTING.store(false, Ordering::SeqCst);
                crate::tray::QUIT_REQUESTED.store(false, Ordering::SeqCst);
            }
        }

        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        crate::QUITTING.store(false, Ordering::SeqCst);
        crate::tray::QUIT_REQUESTED.store(false, Ordering::SeqCst);
        let _reset = ResetQuitFlags;

        panel.click("status-quit");

        assert!(
            crate::tray::quit_requested(),
            "the power button must arm the close interceptor"
        );
        assert!(
            crate::QUITTING.load(Ordering::SeqCst),
            "the power button must dispatch app quit, not flip the close guard alone"
        );
        assert!(
            panel.read(|view| view.log.iter().any(|entry| entry.message == "正在退出…")),
            "the power button click must reach the quit handler"
        );
    }

    /// Win11 overlay scrollbar geometry: a 12px column at the right edge of
    /// the viewport; an 8px thumb inset `ScrollBarThumbOffset` (2px) from the
    /// edge, 30px minimum, parked at the top at offset zero and flush with
    /// the viewport bottom at the end; only on pages whose content overflows.
    #[test]
    fn scrollbar_matches_the_win11_geometry() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        // The share page at rest is taller than the panel, so it scrolls.
        let share = panel.bounds("scrollbar-share-scroll");
        assert!(
            close(right(share), ui::PANEL_W) && close(width(share), ui::SCROLLBAR_W),
            "{share:?}"
        );
        // The clipboard page fits: no scrollbar.
        panel.open_tab(Tab::Clipboard);
        assert!(panel.find("scrollbar-clipboard-scroll").is_none());
        panel.open_tab(Tab::Settings);
        let bar = panel.bounds("scrollbar-settings-scroll");
        let page = panel.bounds(page_selector(Tab::Settings));
        assert!(
            close(width(bar), ui::SCROLLBAR_W)
                && close(right(bar), ui::PANEL_W)
                && close(top(bar), top(page))
                && close(bottom(bar), bottom(page)),
            "scrollbar {bar:?} on page {page:?}"
        );
        let thumb = panel.bounds("scroll-thumb-settings-scroll");
        // Rest: 8px wide and 2px in from the edge — not flush with it.
        assert!(
            close(width(thumb), ui::SCROLLBAR_THUMB_W)
                && close(right(thumb), ui::PANEL_W - ui::SCROLLBAR_THUMB_INSET)
                && height(thumb) >= ui::SCROLLBAR_THUMB_MIN
                && close(top(thumb), top(page)),
            "thumb {thumb:?}"
        );
        // Scrolled to the end, the thumb sits flush with the viewport bottom.
        panel.with(|view, _| {
            let handle = view.scroll_handle("settings-scroll");
            handle.set_offset(gpui::point(px(0.), -handle.max_offset().y));
        });
        let page = panel.bounds(page_selector(Tab::Settings));
        let thumb = panel.bounds("scroll-thumb-settings-scroll");
        assert!(close(bottom(thumb), bottom(page)), "{thumb:?} in {page:?}");
    }

    /// Win11 scrollbar auto-hide: hidden at rest, shown at once by hovering the
    /// column (the thumb widens only after `ScrollBarExpandBeginTime` = 400ms,
    /// shrinks back 500ms after the pointer leaves) and by scrolling, and
    /// faded out 2s after the last activity (`ScrollBarContractDelay`).
    #[test]
    fn scrollbar_auto_hides_after_idle() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Settings);
        let page = panel.bounds(page_selector(Tab::Settings));
        let bar = panel.bounds("scrollbar-settings-scroll");
        let show = |panel: &mut Panel| {
            panel.read(|view| view.hover_flag_by("scrollbar-show-settings-scroll").get())
        };
        let expand = |panel: &mut Panel| {
            panel.read(|view| view.hover_flag_by("scrollbar-expand-settings-scroll").get())
        };
        assert!(!show(&mut panel) && !expand(&mut panel), "hidden at rest");

        // Hovering the column shows the bar at once; the thumb waits 400ms.
        panel
            .cx
            .simulate_mouse_move(bar.center(), None, Modifiers::none());
        panel.draw();
        assert!(show(&mut panel), "hover shows the bar");
        advance(&mut panel, 350);
        assert!(!expand(&mut panel), "the thumb waits for the expand delay");
        advance(&mut panel, 100);
        assert!(expand(&mut panel), "400ms of hover widens the thumb");

        // Leaving: still shown, thumb shrinks after 500ms, the bar fades out
        // after 2s.
        panel
            .cx
            .simulate_mouse_move(page.center(), None, Modifiers::none());
        panel.draw();
        advance(&mut panel, 550);
        assert!(
            !expand(&mut panel),
            "the thumb shrinks after the contract delay"
        );
        assert!(show(&mut panel), "the bar stays for the contract delay");
        advance(&mut panel, 1300);
        assert!(show(&mut panel), "still shown before the 2s idle timeout");
        advance(&mut panel, 200);
        assert!(!show(&mut panel), "2s after leaving the bar fades out");

        // Scrolling shows it again; the idle timer restarts on every scroll.
        panel.scroll(page_selector(Tab::Settings), -3.0);
        advance(&mut panel, 80);
        assert!(show(&mut panel), "scrolling shows the bar");
        advance(&mut panel, 1100);
        assert!(show(&mut panel), "still shown 1.1s after the scroll");
        advance(&mut panel, 1100);
        assert!(!show(&mut panel), "2s after the last scroll the bar hides");
    }

    /// The wheel, a thumb drag (one-to-one with the pointer) and a track press
    /// all move the scroll offset; the thumb follows the offset and stays the
    /// same length; releasing the thumb ends the drag.
    #[test]
    fn scrollbar_thumb_follows_scroll_paging_and_dragging() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Settings);
        let thumb0 = panel.bounds("scroll-thumb-settings-scroll");
        let bar = panel.bounds("scrollbar-settings-scroll");

        // The wheel scrolls, and the thumb follows while staying the same size.
        panel.scroll(page_selector(Tab::Settings), -3.0);
        let thumb1 = panel.bounds("scroll-thumb-settings-scroll");
        assert!(top(thumb1) > top(thumb0), "{thumb0:?} -> {thumb1:?}");
        assert!(close(height(thumb1), height(thumb0)));
        let offset1 = panel.read(|view| view.scroll_handle("settings-scroll").offset().y);
        assert!(offset1 < px(0.));

        // Dragging the thumb down scrolls, one-to-one with the pointer;
        // releasing ends the drag.
        let start = thumb1.center();
        panel.cx.simulate_mouse_move(start, None, Modifiers::none());
        panel
            .cx
            .simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
        let dragged = gpui::Point {
            x: start.x,
            y: start.y + px(40.),
        };
        panel
            .cx
            .simulate_mouse_move(dragged, Some(gpui::MouseButton::Left), Modifiers::none());
        panel.draw();
        let offset2 = panel.read(|view| view.scroll_handle("settings-scroll").offset().y);
        assert!(
            offset2 < offset1,
            "dragging down scrolls: {offset1:?} -> {offset2:?}"
        );
        assert!(panel.read(|view| view.scroll_drag.is_some()));
        let thumb2 = panel.bounds("scroll-thumb-settings-scroll");
        assert!(
            close(top(thumb2) - top(thumb1), 40.0),
            "the thumb follows the pointer: {thumb1:?} -> {thumb2:?}"
        );
        panel
            .cx
            .simulate_mouse_up(dragged, gpui::MouseButton::Left, Modifiers::none());
        panel.draw();
        assert!(panel.read(|view| view.scroll_drag.is_none()));
        // Moving after release no longer scrolls.
        panel.cx.simulate_mouse_move(
            gpui::Point {
                x: start.x,
                y: start.y + px(90.),
            },
            None,
            Modifiers::none(),
        );
        panel.draw();
        assert_eq!(
            panel.read(|view| view.scroll_handle("settings-scroll").offset().y),
            offset2
        );

        // Pressing the track below the thumb pages down.
        let below = gpui::Point {
            x: bar.center().x,
            y: px(bottom(thumb2) + 12.0),
        };
        panel.cx.simulate_mouse_move(below, None, Modifiers::none());
        panel.cx.simulate_click(below, Modifiers::none());
        panel.draw();
        let offset3 = panel.read(|view| view.scroll_handle("settings-scroll").offset().y);
        assert!(
            offset3 < offset2,
            "paging down scrolls: {offset2:?} -> {offset3:?}"
        );
        let thumb3 = panel.bounds("scroll-thumb-settings-scroll");
        assert!(top(thumb3) > top(thumb2));
    }

    /// WinUI `ToggleSwitch` geometry: 40x20 track, a 12px knob 3px in from its
    /// active edge at rest (the on knob is 3px from the right edge, not 2px),
    /// 14px on hover and 17x14 while pressed; and the first frame already sits
    /// at the target position — no slide-in from the off end.
    #[test]
    fn switch_knob_matches_the_win11_geometry() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| view.settings.clipboard = true);
        panel.open_tab(Tab::Clipboard);
        let track = panel.bounds("clip-row-track");
        assert!(
            close(width(track), 40.0) && close(height(track), 20.0),
            "{track:?}"
        );
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 12.0)
                && close(height(knob), 12.0)
                && close(top(knob), top(track) + 4.0)
                && close(right(knob), right(track) - 3.0),
            "on knob {knob:?} in track {track:?}"
        );

        // Hover: 14x14, still 3px in from the right edge.
        panel
            .cx
            .simulate_mouse_move(track.center(), None, Modifiers::none());
        settle(&mut panel);
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 14.0)
                && close(height(knob), 14.0)
                && close(top(knob), top(track) + 3.0)
                && close(right(knob), right(track) - 3.0),
            "hover knob {knob:?} in track {track:?}"
        );

        // Pressed: 17x14, anchored 3px from the right edge.
        panel
            .cx
            .simulate_mouse_down(track.center(), gpui::MouseButton::Left, Modifiers::none());
        settle(&mut panel);
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 17.0)
                && close(height(knob), 14.0)
                && close(right(knob), right(track) - 3.0),
            "pressed knob {knob:?} in track {track:?}"
        );

        // Release over the switch toggles it off; while still hovered the off
        // knob sits 3px from the left edge and is 14px wide.
        panel
            .cx
            .simulate_mouse_up(track.center(), gpui::MouseButton::Left, Modifiers::none());
        settle(&mut panel);
        assert!(!panel.read(|view| view.settings.clipboard));
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 14.0)
                && close(height(knob), 14.0)
                && close(left(knob), left(track) + 3.0),
            "off hovered knob {knob:?} in track {track:?}"
        );

        // Away from the row: back to 12x12, 3px from the left edge.
        let page = panel.bounds(page_selector(Tab::Clipboard));
        panel
            .cx
            .simulate_mouse_move(page.center(), None, Modifiers::none());
        settle(&mut panel);
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 12.0)
                && close(height(knob), 12.0)
                && close(left(knob), left(track) + 3.0)
                && close(top(knob), top(track) + 4.0),
            "off knob {knob:?} in track {track:?}"
        );
    }

    #[test]
    fn clipboard_page_lists_each_sync_with_its_content() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Clipboard);
        assert!(panel.find("empty-clipboard-logs").is_some());
        assert!(panel.find("clip-log-0").is_none());

        panel.with(|view, _| {
            view.service
                .push_event_for_test(ServiceEvent::ClipboardReceived {
                    source_did: "28DD5FF0".to_owned(),
                    preview: "手机复制的文本".to_owned(),
                    char_count: 7,
                });
            assert!(view.poll());
        });
        let logs = panel.read(|view| view.clipboard_logs.clone());
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].direction, ClipboardDirection::Incoming);
        assert_eq!(logs[0].summary, "来自 28DD5FF0（7 字）");
        assert_eq!(logs[0].detail, "手机复制的文本");
        let first = panel.bounds("clip-log-0");
        assert!(
            close(width(first), CONTENT_W) && close(left(first), ui::PAGE_PAD),
            "clipboard row {first:?}"
        );

        panel.with(|view, _| {
            view.service
                .push_event_for_test(ServiceEvent::ClipboardSent {
                    sequence: 7,
                    channel: "mesh".to_owned(),
                    preview: "本机复制的文本".to_owned(),
                });
            view.poll();
        });
        let logs = panel.read(|view| view.clipboard_logs.clone());
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].direction, ClipboardDirection::Outgoing);
        assert_eq!(logs[0].summary, "同步至手机（mesh #7）");
        assert_eq!(logs[0].detail, "本机复制的文本");
        assert_eq!(logs[1].detail, "手机复制的文本");
        let newest = panel.bounds("clip-log-0");
        let older = panel.bounds("clip-log-1");
        assert!(
            bottom(newest) <= top(older) + 0.6,
            "newest row comes first: {newest:?} {older:?}"
        );

        // A send without a decodable preview still gets a row with a fallback.
        panel.with(|view, _| {
            view.service
                .push_event_for_test(ServiceEvent::ClipboardSent {
                    sequence: 8,
                    channel: "channel".to_owned(),
                    preview: String::new(),
                });
            view.poll();
        });
        let logs = panel.read(|view| view.clipboard_logs.clone());
        assert_eq!(logs[0].summary, "同步至手机（channel #8）");
        assert_eq!(logs[0].detail, "已推送本地剪贴板更新");
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn clipboard_log_keeps_fifty_rows_and_clamps_long_text() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Clipboard);
        panel.with(|view, _| {
            for n in 1..=55_u64 {
                view.service
                    .push_event_for_test(ServiceEvent::ClipboardReceived {
                        source_did: "28DD5FF0".to_owned(),
                        preview: format!("第 {n} 条同步内容"),
                        char_count: n as usize,
                    });
            }
            view.poll();
        });
        let logs = panel.read(|view| view.clipboard_logs.clone());
        assert_eq!(logs.len(), CLIPBOARD_LOG_LIMIT);
        assert_eq!(logs[0].summary, "来自 28DD5FF0（55 字）");
        assert_eq!(logs[0].detail, "第 55 条同步内容");
        assert_eq!(
            logs[CLIPBOARD_LOG_LIMIT - 1].summary,
            "来自 28DD5FF0（6 字）"
        );
        // Fifty rows overflow the fixed panel, so the page scrolls.
        assert!(panel.find("scrollbar-clipboard-scroll").is_some());

        // A long preview is clamped to three caption lines: 16px row padding,
        // a 20px summary, a 2px gap and 3 x 16px lines = 86px.
        panel.with(|view, _| {
            view.clipboard_logs.clear();
            view.push_clipboard_log(
                ClipboardDirection::Incoming,
                "来自 28DD5FF0（800 字）",
                "长文本".repeat(160),
            );
        });
        let row = panel.bounds("clip-log-0");
        assert!(
            height(row) > 54.0 && height(row) <= 86.6,
            "long clipboard row should clamp to three lines: {row:?}"
        );
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn start_stop_button_is_live_without_a_receiver() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| view.status = Status::Running(60562));
        assert_fixed_frame(&mut panel);
        // The header follows its displayed state: while it says "停止" the
        // first click stops. It then says "启动", so the next click must reach
        // the start path (the test seam keeps it from binding a socket).
        panel.click("header-action");
        assert_eq!(panel.read(|view| view.status.clone()), Status::Stopped);
        panel.click("header-action");
        assert!(panel.read(|view| {
            view.log
                .iter()
                .any(|entry| entry.message.contains("测试中停用"))
        }));
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn poll_reconciles_a_running_header_after_its_worker_exits() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.status = Status::Running(60562);
            view.did = "28DD5FF0".to_owned();
            view.account_hash = "1651".to_owned();
            view.peers = vec![peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true)];
            view.notification_sync = NotificationSync {
                state: "active".to_owned(),
                subscribed_count: 2,
                message: String::new(),
            };
            // No worker thread was started in this test: it has exited.
            assert!(view.poll());
        });
        let reconciled = panel.read(|view| {
            (
                view.status.clone(),
                view.peers.is_empty(),
                view.did.is_empty(),
                view.account_hash.is_empty(),
                view.notification_sync.state.clone(),
                view.online(),
            )
        });
        assert_eq!(reconciled.0, Status::Stopped);
        assert!(reconciled.1 && reconciled.2 && reconciled.3);
        assert!(reconciled.4.is_empty());
        assert!(!reconciled.5, "a dead worker must no longer show as online");
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn unrelated_peer_disconnects_leave_phone_mesh_and_notification_state_intact() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.settings.notification_sync = true;
            view.peers = vec![peer_with_source(
                "9160C327",
                "Xiaomi",
                "192.0.2.10",
                true,
                mc_core::peers::PeerSource::Connected,
            )];
            view.notification_sync = NotificationSync {
                state: "waiting_mesh".to_owned(),
                ..NotificationSync::default()
            };

            view.service.push_event_for_test(ServiceEvent::MeshSynced {
                did: "9160C327".to_owned(),
            });
            assert!(view.poll());
            assert!(view.mesh_synced);
            assert_eq!(view.mesh_peer_did.as_deref(), Some("9160C327"));
            assert_eq!(view.notification_sync.state, "subscribing");
            assert_eq!(view.notification_sync.summary(), "正在向手机申请通知同步…");

            view.service
                .push_event_for_test(ServiceEvent::NotificationSync {
                    state: "active".to_owned(),
                    subscribed_count: 39,
                    message: String::new(),
                });
            assert!(view.poll());
            assert_eq!(view.notification_sync.state, "active");
            assert_eq!(view.notification_sync.subscribed_count, 39);

            // A stale/self peer disconnecting must not mark the real phone's
            // mesh as gone or make notifications look offline.
            view.service
                .push_event_for_test(ServiceEvent::PeerDisconnected {
                    did: "EEB3364B".to_owned(),
                });
            assert!(view.poll());
            assert!(view.mesh_synced);
            assert_eq!(view.mesh_peer_did.as_deref(), Some("9160C327"));
            assert_eq!(view.notification_sync.state, "active");
            assert_eq!(view.peers[0].source, mc_core::peers::PeerSource::Connected);
            assert!(
                view.log
                    .iter()
                    .any(|entry| entry.message == "设备已断开：EEB3364B")
            );

            view.service
                .push_event_for_test(ServiceEvent::PeerDisconnected {
                    did: "9160c327".to_owned(),
                });
            assert!(view.poll());
            assert!(!view.mesh_synced);
            assert!(view.mesh_peer_did.is_none());
            assert_eq!(view.peers[0].source, mc_core::peers::PeerSource::Discovery);
        });
    }

    #[test]
    fn phone_disconnect_then_discovery_adopts_the_new_ip() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.peers = vec![peer_with_source(
                "11223344",
                "Xiaomi",
                "192.0.2.10",
                true,
                mc_core::peers::PeerSource::Connected,
            )];
            view.mesh_synced = true;
            view.mesh_peer_did = Some("11223344".to_owned());
            view.service
                .push_event_for_test(ServiceEvent::PeerDisconnected {
                    did: "11223344".to_owned(),
                });
            view.service
                .push_event_for_test(ServiceEvent::PeersDiscovered {
                    peers: vec![peer("11223344", "Xiaomi", "192.0.2.20", true)],
                });
            assert!(view.poll());
            assert!(!view.mesh_synced);
            assert_eq!(view.peers[0].ip, "192.0.2.20");
            assert_eq!(view.peers[0].source, mc_core::peers::PeerSource::Discovery);
            assert!(view.log.iter().any(|entry| {
                entry.message == "设备连接地址已更新：192.0.2.10:288 → 192.0.2.20:288"
            }));
        });
    }

    #[test]
    fn failed_connection_releases_the_old_endpoint_before_the_next_scan() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.peers = vec![peer_with_source(
                "11223344",
                "Xiaomi",
                "192.0.2.10",
                true,
                mc_core::peers::PeerSource::Connected,
            )];
            view.clipboard_connecting = true;
            view.service
                .push_event_for_test(ServiceEvent::ClipboardFailed {
                    error: "test timeout".to_owned(),
                });
            view.service
                .push_event_for_test(ServiceEvent::PeersDiscovered {
                    peers: vec![peer("11223344", "Xiaomi", "192.0.2.20", true)],
                });
            assert!(view.poll());
            assert!(!view.clipboard_connecting);
            assert_eq!(view.peers[0].ip, "192.0.2.20");
        });
    }

    #[test]
    fn connection_deadline_releases_the_old_endpoint() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.peers = vec![peer_with_source(
                "11223344",
                "Xiaomi",
                "192.0.2.10",
                true,
                mc_core::peers::PeerSource::Connected,
            )];
            view.clipboard_connecting = true;
            view.clipboard_connect_started = Some(Instant::now() - Duration::from_secs(9));
            assert!(view.poll());
            assert!(!view.clipboard_connecting);
            assert_eq!(view.peers[0].source, mc_core::peers::PeerSource::Discovery);
            view.service
                .push_event_for_test(ServiceEvent::PeersDiscovered {
                    peers: vec![peer("11223344", "Xiaomi", "192.0.2.20", true)],
                });
            assert!(view.poll());
            assert_eq!(view.peers[0].ip, "192.0.2.20");
        });
    }

    #[test]
    fn periodic_mesh_discovery_skips_synced_and_media_states() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            let now = Instant::now();
            view.next_mesh_discovery_at = Some(now);
            assert!(view.mesh_discovery_due(now));

            view.mesh_synced = true;
            assert!(
                !view.mesh_discovery_due(now),
                "sync must stop discovery from probing the live mesh"
            );
            view.mesh_synced = false;

            view.clipboard_connecting = true;
            assert!(
                !view.mesh_discovery_due(now),
                "an in-flight mesh handshake must stop discovery probes"
            );
            view.clipboard_connecting = false;

            view.app_windows_opening = 1;
            assert!(
                !view.mesh_discovery_due(now),
                "a pending media window must stop discovery"
            );
            view.app_windows_opening = 0;

            view.discovering = true;
            assert!(!view.mesh_discovery_due(now));
        });
    }

    #[test]
    fn re_enabling_clipboard_switch_clears_manual_disconnect() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.settings.clipboard = false;
            view.clipboard_user_disconnected = true;
            view.toggle_clipboard();
            assert!(view.settings.clipboard);
            assert!(
                !view.clipboard_user_disconnected,
                "turning clipboard back on must allow automatic reconnect"
            );
        });
    }

    #[test]
    fn media_open_pauses_mesh_and_last_media_close_schedules_resume() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.mesh_synced = true;
            view.clipboard_connecting = true;
            view.mesh_peer_did = Some("9160C327".to_owned());
            view.had_media_window = true;
            view.pause_mesh_for_media();
            assert!(!view.mesh_synced);
            assert!(!view.clipboard_connecting);
            assert!(view.mesh_peer_did.is_none());
            assert!(
                view.log
                    .iter()
                    .any(|entry| { entry.message.contains("暂停同账号同步连接") })
            );
        });
        panel.with(|view, cx| {
            // The mirror/camera window is still being created asynchronously:
            // polling during this gap must not auto-reconnect and race the
            // media primary's type-14 registration.
            view.app_windows_opening = 1;
            assert!(!view.reconcile_media_windows(cx));
            assert!(view.had_media_window);
        });
        panel.with(|view, cx| {
            // No mirror/camera/pending app windows remain: closing the last
            // media window must schedule the same automatic Mesh resume that
            // macOS performs after its mirror helper exits.
            view.app_windows_opening = 0;
            assert!(view.reconcile_media_windows(cx));
            assert!(!view.had_media_window);
            assert!(
                view.log
                    .iter()
                    .any(|entry| entry.message.contains("恢复同账号同步连接与通知订阅"))
            );
        });
    }

    fn peer(did: &str, name: &str, ip: &str, same_account: bool) -> Peer {
        peer_with_source(
            did,
            name,
            ip,
            same_account,
            mc_core::peers::PeerSource::Discovery,
        )
    }

    fn peer_with_source(
        did: &str,
        name: &str,
        ip: &str,
        same_account: bool,
        source: mc_core::peers::PeerSource,
    ) -> Peer {
        Peer {
            did: did.to_owned(),
            name: name.to_owned(),
            ip: ip.to_owned(),
            port: 288,
            same_account,
            source,
        }
    }

    #[test]
    fn peers_and_duplicate_transfer_names_render() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| {
            view.peers = vec![
                peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true),
                peer("11AA22BB", "Xiaomi 15", "192.168.1.3", false),
            ];
            view.picked = (0..6)
                .map(|n| std::path::PathBuf::from(format!("C:/tmp/photo-{n}.jpg")))
                .collect();
            // The same name twice is the macOS screenshot's exact history.
            view.transfers = vec![
                Transfer {
                    direction: Direction::Inbound,
                    name: "hqline.mp4".to_owned(),
                    size: "254.2 MB".to_owned(),
                    peer: None,
                    path: None,
                },
                Transfer {
                    direction: Direction::Inbound,
                    name: "hqline.mp4".to_owned(),
                    size: "1.1 MB".to_owned(),
                    peer: None,
                    path: None,
                },
                Transfer {
                    direction: Direction::Outbound,
                    name: "a.jpg".to_owned(),
                    size: "3.4 MB".to_owned(),
                    peer: Some("Xiaomi 16".to_owned()),
                    path: None,
                },
            ];
            view.status = Status::Running(60562);
            view.did = "4CFD1EE7".to_owned();
            view.account_hash = "1651".to_owned();
        });
        let first = panel.bounds("peer-28DD5FF0");
        let second = panel.bounds("peer-11AA22BB");
        // Every card offers 投屏 inside its right half (never clicked here:
        // that would open a real session to the phone's address).
        for did in ["28DD5FF0", "11AA22BB"] {
            let link = panel.bounds(Box::leak(format!("mirror-{did}").into_boxed_str()));
            let card = panel.bounds(Box::leak(format!("peer-{did}").into_boxed_str()));
            assert!(
                top(link) >= top(card)
                    && bottom(link) <= bottom(card)
                    && close(height(link), 28.0)
                    && left(link) > left(card) + CONTENT_W / 2.0
                    && right(link) <= right(card) - 12.0,
                "{link:?} in {card:?}"
            );
        }
        // Same-account devices expose「独立应用」directly in the action row,
        // before 接力, exactly where the other secondary actions live.
        let independent = panel.bounds("independent-28DD5FF0");
        let relay = panel.bounds("relay-28DD5FF0");
        let first_card = panel.bounds("peer-28DD5FF0");
        assert!(
            left(independent) < left(relay)
                && top(independent) >= top(first_card)
                && bottom(independent) <= bottom(first_card)
                && close(height(independent), 28.0),
            "independent app link {independent:?} should sit before relay {relay:?} in {first_card:?}"
        );
        for card in [first, second] {
            assert!(
                close(width(card), CONTENT_W) && height(card) >= 56.0,
                "{card:?}"
            );
        }
        assert!(
            top(second) > bottom(first),
            "cards stack: {first:?} {second:?}"
        );
        assert_fixed_frame(&mut panel);
        // Staged files turn the send box into a list taller than at rest.
        let send = panel.bounds("send-box");
        assert!(height(send) > 84.0, "{send:?}");
    }

    #[test]
    fn independent_app_card_opens_only_the_compact_picker_window() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.peers = vec![peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true)];
            view.status = Status::Running(60562);
        });
        assert!(panel.find("mirror-28DD5FF0").is_some());
        panel.click("independent-28DD5FF0");
        panel.cx.run_until_parked();
        let (mirror_windows, pending, pickers) = panel.read(|view| {
            (
                view.mirror_windows.len(),
                view.pending_app_windows.len(),
                view.app_picker_windows.len(),
            )
        });
        assert_eq!(mirror_windows, 0, "the mirror window must not be opened");
        assert_eq!(
            pending, 0,
            "no app launch happens before the user picks one"
        );
        assert_eq!(pickers, 1, "the compact recent-apps picker is showing");
        panel.with(|view, cx| view.close_app_pickers(cx));
        panel.cx.run_until_parked();
    }

    #[test]
    fn settings_cards_hold_switches_at_their_right_edge() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        // Short texts on purpose: a card that only *shrinks to* its content
        // looks full width when the default strings happen to be long enough.
        panel.with(|view, _| {
            view.settings.device_name = "X".to_owned();
            view.settings.inbox_dir = Some("C:\\a".to_owned());
        });
        panel.open_tab(Tab::Settings);
        for key in ["card-name", "card-inbox", "card-service", "card-about"] {
            let card = panel.bounds(key);
            assert!(
                close(left(card), ui::PAGE_PAD) && close(width(card), CONTENT_W),
                "{key} {card:?}"
            );
        }
        for track in [
            "launch-at-login-track",
            "autostart-track",
            "notif-sync-track",
        ] {
            let card = panel.bounds("card-service");
            let track = panel.bounds(track);
            assert!(
                close(width(track), 40.0) && close(height(track), 20.0),
                "{track:?}"
            );
            assert!(
                // 16px padding inside the card's 1px border.
                close(right(track), right(card) - 17.0),
                "{track:?} in {card:?}"
            );
        }
        // The service card sits below the fold: scroll the page to reach its
        // notification switch, as a user would.
        let page = panel.bounds(page_selector(Tab::Settings));
        assert!(close(bottom(page), STATUS_TOP), "{page:?}");
        assert!(top(panel.bounds("notif-sync-track")) > bottom(page));
        panel.scroll(page_selector(Tab::Settings), -5.0);
        let track = panel.bounds("notif-sync-track");
        assert!(
            top(track) >= top(page) && bottom(track) <= bottom(page),
            "switch {track:?} must be inside the page {page:?} after scrolling"
        );
        panel.click("notif-sync-track");
        let (enabled, log_tail) = panel.read(|view| {
            (
                view.settings.notification_sync,
                view.log
                    .iter()
                    .rev()
                    .take(2)
                    .map(|e| e.message.clone())
                    .collect::<Vec<_>>(),
            )
        });
        assert!(
            enabled,
            "clicking the switch must turn sync on; log: {log_tail:?}"
        );
        panel.click("notif-sync-track");
        assert!(panel.read(|view| !view.settings.notification_sync));
        panel.click("autostart-track");
        assert!(panel.read(|view| !view.settings.autostart_service));
        assert!(
            panel.read(|view| view.notification_sync.state == "disabled"),
            "the sync state follows the switch"
        );
    }

    #[test]
    fn mirror_volume_accepts_custom_percent_in_settings() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.open_tab(Tab::Settings);
        panel.scroll(page_selector(Tab::Settings), -100.0);

        // Defaults: 100% local volume and 96 phone pixels per wheel line.
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            1.0_f32.to_bits()
        );
        assert_eq!(
            panel.read(|view| view.settings.mirror_wheel_pixels_per_line),
            96
        );
        assert_eq!(
            panel.read(|view| view.mirror_wheel_pixels_per_line.load(Ordering::Relaxed)),
            96
        );
        assert!(panel.find("settings-mirror-wheel-input").is_some());
        assert!(panel.find("save-mirror-wheel").is_some());

        // The volume input and Save button are inside the scrolled viewport.
        let page = panel.bounds(page_selector(Tab::Settings));
        for id in [
            "settings-mirror-wheel-input",
            "save-mirror-wheel",
            "settings-mirror-volume-input",
            "save-mirror-volume",
        ] {
            let bounds = panel.bounds(id);
            assert!(
                top(bounds) >= top(page) && bottom(bounds) <= bottom(page),
                "setting {id} is outside the page: {bounds:?} vs {page:?}"
            );
        }

        // Volumes are typed as a percentage and stored as 0.0..=1.0.
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("55", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            0.55_f32.to_bits()
        );
        assert_eq!(
            panel.read(|view| view.mirror_default_volume.load(Ordering::Relaxed)),
            0.55_f32.to_bits()
        );
        let saved = Settings::load();
        assert_eq!(saved.mirror_default_volume.to_bits(), 0.55_f32.to_bits());
        assert_eq!(saved.settings_revision, crate::settings::SETTINGS_REVISION);

        // Out-of-range numbers clamp to the documented bounds and are shown
        // back in canonical form.
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("250%", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            1.0_f32.to_bits()
        );
        // Non-numeric text is rejected, reverts the field and leaves the
        // active setting untouched.
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("loud", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            1.0_f32.to_bits()
        );
        let volume_text = panel.cx.read(|app| {
            panel
                .view
                .read(app)
                .mirror_volume_input
                .read(app)
                .text()
                .to_owned()
        });
        assert_eq!(volume_text, "100");

        // Restore defaults so the isolated file does not leak into other tests.
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("100", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_eq!(
            Settings::load().mirror_default_volume.to_bits(),
            1.0_f32.to_bits()
        );

        // Real pointer + keyboard input, not just programmatic set_text: the
        // numeric field must focus on click and accept typed digits.
        let volume_input = panel.read(|view| view.mirror_volume_input.clone());
        let point = panel.bounds("settings-mirror-volume-input").center();
        panel.cx.simulate_mouse_move(point, None, Modifiers::none());
        panel.cx.simulate_click(point, Modifiers::none());
        panel.draw();
        panel
            .cx
            .simulate_keystrokes("backspace backspace backspace 5 5");
        assert_eq!(
            panel
                .cx
                .read(|app| volume_input.read(app).text().to_owned()),
            "55",
            "clicking the volume input and typing must edit its text"
        );
        panel.click("save-mirror-volume");
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            0.55_f32.to_bits()
        );
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("100", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn login_page_centres_the_qr_code() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        let matrix =
            QrMatrix::encode("https://account.xiaomi.com/longPolling/login?qr=abc").expect("qr");
        let modules = matrix.width as f32;
        panel.with(|view, _| {
            view.login = LoginView::Waiting {
                matrix,
                tips: "打开手机小米账号扫一扫".to_owned(),
            };
        });
        assert!(
            panel.find("login-root").is_some(),
            "the login page is showing"
        );
        let qr = panel.bounds("qr-card");
        assert!(
            // 8px padding and a 1px border on each side of the 4px modules.
            close(width(qr), modules * 4.0 + 18.0) && close(height(qr), modules * 4.0 + 18.0),
            "{qr:?}"
        );
        assert!(close(left(qr), (ui::PANEL_W - width(qr)) / 2.0), "{qr:?}");
        let cancel = panel.bounds("cancel-login");
        assert!(
            bottom(cancel) <= ui::PANEL_H + 0.6 && close(height(cancel), 32.0),
            "{cancel:?}"
        );
        panel.click("cancel-login");
        assert!(panel.read(|view| matches!(view.login, LoginView::Idle)));
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn update_card_shows_status_and_download_link() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.update_state = UpdateState::Available {
                version: "v9.9.9".to_owned(),
                url: "https://github.com/CakeAL/mi-connect-lite/releases/tag/v9.9.9".to_owned(),
            };
        });
        panel.open_tab(Tab::Settings);
        panel.scroll(page_selector(Tab::Settings), -100.0);
        let page = panel.bounds(page_selector(Tab::Settings));
        let card = panel.bounds("card-about");
        let check = panel.bounds("check-updates");
        let link = panel.bounds("open-update");
        assert!(top(check) >= top(card) && bottom(check) <= bottom(card));
        assert!(top(link) >= top(card) && bottom(link) <= bottom(card));
        assert!(
            top(check) >= top(page) && bottom(link) <= bottom(page),
            "update controls should scroll into the page: check={check:?} link={link:?} page={page:?}"
        );

        panel.with(|view, _| view.update_state = UpdateState::UpToDate("v0.2.0".to_owned()));
        assert!(panel.find("check-updates").is_some());
        assert!(
            panel.find("open-update").is_none(),
            "the download link is only shown when an update is available"
        );
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn every_page_renders_in_both_themes() {
        for appearance in [gpui::WindowAppearance::Light, gpui::WindowAppearance::Dark] {
            let mut panel = Panel::new(appearance);
            for tab in [Tab::Share, Tab::Clipboard, Tab::Account, Tab::Settings] {
                panel.open_tab(tab);
                assert_fixed_frame(&mut panel);
            }
            panel.with(|view, _| {
                view.banner = Some(Banner::error("发送到 Xiaomi 16 失败：连接超时"));
                view.notification_sync = NotificationSync {
                    state: "active".to_owned(),
                    subscribed_count: 12,
                    message: String::new(),
                };
            });
            assert!(panel.find("info-bar").is_some());
            panel.open_tab(Tab::Share);
            panel.with(|view, _| view.discovering = true);
            assert_fixed_frame(&mut panel);
        }
    }
}
