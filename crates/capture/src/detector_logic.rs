//! Platform-independent window geometry, shell/system exclusion, fullscreen/borderless
//! classification, and game-tag formatting logic.
//!
//! Keeping this logic in pure Rust allows thorough unit testing on every OS while the
//! Windows backend (`crate::windows::detector`) only gathers raw Win32 attributes and
//! feeds them into these deterministic classifiers.

use std::path::Path;

/// Win32 `WS_CAPTION` style bit (`0x00C0_0000`).
pub const STYLE_WS_CAPTION: u32 = 0x00C0_0000;
/// Win32 `WS_THICKFRAME` (resizable border) style bit (`0x0004_0000`).
pub const STYLE_WS_THICKFRAME: u32 = 0x0004_0000;
/// Win32 `WS_MAXIMIZE` style bit (`0x0100_0000`).
pub const STYLE_WS_MAXIMIZE: u32 = 0x0100_0000;
/// Win32 `WS_POPUP` style bit (`0x8000_0000`).
pub const STYLE_WS_POPUP: u32 = 0x8000_0000;
/// Win32 `WS_EX_TOOLWINDOW` extended style bit (`0x0000_0080`).
pub const EX_STYLE_WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
/// Win32 `WS_EX_NOACTIVATE` extended style bit (`0x0800_0000`).
pub const EX_STYLE_WS_EX_NOACTIVATE: u32 = 0x0800_0000;
/// Win32 `WS_EX_TRANSPARENT` extended style bit (`0x0000_0020`).
pub const EX_STYLE_WS_EX_TRANSPARENT: u32 = 0x0000_0020;
/// Win32 `WS_EX_LAYERED` extended style bit (`0x0008_0000`).
pub const EX_STYLE_WS_EX_LAYERED: u32 = 0x0008_0000;

/// Default pixel tolerance when comparing window bounds against monitor bounds.
pub const FULLSCREEN_TOLERANCE_PX: i32 = 4;

/// Minimum window dimensions (pixels) eligible for game auto-detection.
pub const MIN_GAME_WINDOW_WIDTH: i32 = 320;
pub const MIN_GAME_WINDOW_HEIGHT: i32 = 200;

/// Desktop and Windows shell window classes that must never be treated as games.
pub const EXCLUDED_WINDOW_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "TaskListThumbnailWnd",
    "MultitaskingViewFrame",
    "ForegroundStaging",
    "Shell_InputSwitchTopLevelWindow",
    "DV2ControlHost",
    "SysShadow",
];

/// Windows system/shell executables that must never be treated as games.
pub const EXCLUDED_SYSTEM_PROCESSES: &[&str] = &[
    "explorer.exe",
    "dwm.exe",
    "SearchHost.exe",
    "StartMenuExperienceHost.exe",
    "LockApp.exe",
    "ShellExperienceHost.exe",
    "SearchApp.exe",
    "SearchUI.exe",
    "TextInputHost.exe",
    "sihost.exe",
    "LogonUI.exe",
    "csrss.exe",
    "Taskmgr.exe",
];

/// Axis-aligned screen-space rectangle in virtual desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl WindowRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn from_size(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            left: x,
            top: y,
            right: x.saturating_add(width),
            bottom: y.saturating_add(height),
        }
    }

    pub const fn width(&self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    pub const fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    pub const fn area(&self) -> i64 {
        if self.is_empty() {
            0
        } else {
            (self.width() as i64).saturating_mul(self.height() as i64)
        }
    }

    /// Area of the overlapping region between two rectangles.
    pub fn intersection_area(&self, other: &Self) -> i64 {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        let w = right.saturating_sub(left);
        let h = bottom.saturating_sub(top);
        if w <= 0 || h <= 0 {
            0
        } else {
            (w as i64).saturating_mul(h as i64)
        }
    }
}

/// Platform-independent snapshot of window visibility and Win32 style flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowStyleFlags {
    pub style: u32,
    pub ex_style: u32,
    pub is_visible: bool,
    pub is_minimized: bool,
    pub is_cloaked: bool,
}

impl Default for WindowStyleFlags {
    fn default() -> Self {
        Self {
            style: 0,
            ex_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
        }
    }
}

impl WindowStyleFlags {
    pub const fn has_caption(&self) -> bool {
        (self.style & STYLE_WS_CAPTION) == STYLE_WS_CAPTION
    }

    pub const fn has_thick_frame(&self) -> bool {
        (self.style & STYLE_WS_THICKFRAME) != 0
    }

    pub const fn is_popup(&self) -> bool {
        (self.style & STYLE_WS_POPUP) != 0
    }

    pub const fn is_maximized(&self) -> bool {
        (self.style & STYLE_WS_MAXIMIZE) != 0
    }

    pub const fn is_tool_window(&self) -> bool {
        (self.ex_style & EX_STYLE_WS_EX_TOOLWINDOW) != 0
    }

    pub const fn is_no_activate(&self) -> bool {
        (self.ex_style & EX_STYLE_WS_EX_NOACTIVATE) != 0
    }

    pub const fn is_transparent(&self) -> bool {
        (self.ex_style & EX_STYLE_WS_EX_TRANSPARENT) != 0
    }

    pub const fn is_layered(&self) -> bool {
        (self.ex_style & EX_STYLE_WS_EX_LAYERED) != 0
    }
}

/// Classification outcome for a candidate window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowClassification {
    /// Exclusive fullscreen window covering the full monitor bounds.
    Fullscreen,
    /// Borderless fullscreen (captionless/popup) window covering the full monitor bounds.
    BorderlessFullscreen,
    /// Explicitly allowlisted process from `CaptureConfig::game_process_allowlist`
    /// (matched even in windowed mode).
    AllowlistedWindow,
    KnownGame,
    /// Ordinary desktop application window (windowed or taskbar-respecting maximized).
    NormalWindow,
    /// Desktop/shell/system/hidden/minimized/too-small window excluded from capture.
    Excluded,
}

impl WindowClassification {
    /// Returns `true` if `CaptureTarget::AutoGame` should lock onto this window.
    pub const fn is_auto_game_candidate(self) -> bool {
        matches!(
            self,
            Self::Fullscreen
                | Self::BorderlessFullscreen
                | Self::KnownGame
                | Self::AllowlistedWindow
        )
    }
}

/// Metadata for a discoverable or actively captured application window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedWindowInfo {
    /// Native window handle (`HWND` on Windows; `0` on non-Windows).
    pub hwnd: isize,
    /// Owning OS process ID.
    pub pid: u32,
    /// Window title bar text.
    pub title: String,
    /// Native window class name (e.g. `"UnrealWindow"`, `"UnityWndClass"`).
    pub class_name: String,
    /// Executable basename (e.g. `"VALORANT-Win64-Shipping.exe"`).
    pub process_name: String,
    /// Clean human-readable game/application tag for clip filenames and metadata.
    pub game_tag: String,
    /// Screen-space bounding rectangle of the window.
    pub rect: WindowRect,
    /// `true` when classified as exclusive or borderless fullscreen.
    pub is_fullscreen: bool,
    /// `true` when classified specifically as borderless fullscreen.
    pub is_borderless: bool,
    /// `true` when matched against `CaptureConfig::game_process_allowlist`.
    pub is_allowlisted: bool,
}

/// Metadata for an attached display monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    /// Zero-based index matching `CaptureTarget::MonitorIndex`.
    pub index: usize,
    /// Native monitor handle (`HMONITOR` on Windows; `0` on non-Windows).
    pub handle: isize,
    /// OS display device name (e.g. `"\\\\.\\DISPLAY1"`).
    pub name: String,
    /// Full display bounds in virtual desktop coordinates.
    pub rect: WindowRect,
    /// Work area excluding taskbar / docked bars.
    pub work_rect: WindowRect,
    /// `true` if this is the primary desktop display.
    pub is_primary: bool,
}

impl MonitorInfo {
    pub const fn width(&self) -> u32 {
        let w = self.rect.width();
        if w > 0 {
            w as u32
        } else {
            0
        }
    }

    pub const fn height(&self) -> u32 {
        let h = self.rect.height();
        if h > 0 {
            h as u32
        } else {
            0
        }
    }
}

/// Extract the executable basename from a full Windows or Unix path.
pub fn extract_process_basename(full_path: &str) -> String {
    let trimmed = full_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Split on both Windows backslashes and POSIX forward slashes so Windows paths
    // parse identically on macOS/Linux unit tests.
    trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

/// Returns `true` if `class_name` belongs to the Windows desktop or taskbar shell.
pub fn is_excluded_window_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    EXCLUDED_WINDOW_CLASSES
        .iter()
        .any(|excluded| excluded.eq_ignore_ascii_case(trimmed))
}

/// Returns `true` if `process_name` is a known Windows shell or system process.
pub fn is_excluded_system_process(process_name: &str) -> bool {
    let base = extract_process_basename(process_name);
    if base.is_empty() {
        return false;
    }
    EXCLUDED_SYSTEM_PROCESSES
        .iter()
        .any(|excluded| excluded.eq_ignore_ascii_case(&base))
}

/// Returns `true` if `process_name` matches any entry in `allowlist` (case-insensitive,
/// with or without a trailing `.exe`).
pub fn is_process_allowlisted(process_name: &str, allowlist: &[String]) -> bool {
    let base = extract_process_basename(process_name);
    if base.is_empty() || allowlist.is_empty() {
        return false;
    }
    let base_stem = strip_exe_suffix(&base);

    allowlist.iter().any(|entry| {
        let entry_base = extract_process_basename(entry);
        if entry_base.is_empty() {
            return false;
        }
        let entry_stem = strip_exe_suffix(&entry_base);
        base.eq_ignore_ascii_case(&entry_base) || base_stem.eq_ignore_ascii_case(entry_stem)
    })
}

/// Returns `true` if `window_rect` covers all four edges of `monitor_rect` within
/// `tolerance_px` pixels.
pub fn covers_monitor(
    window_rect: WindowRect,
    monitor_rect: WindowRect,
    tolerance_px: i32,
) -> bool {
    if window_rect.is_empty() || monitor_rect.is_empty() {
        return false;
    }
    let tol = tolerance_px.max(0);
    let edges_covered = window_rect.left <= monitor_rect.left.saturating_add(tol)
        && window_rect.top <= monitor_rect.top.saturating_add(tol)
        && window_rect.right >= monitor_rect.right.saturating_sub(tol)
        && window_rect.bottom >= monitor_rect.bottom.saturating_sub(tol);

    if !edges_covered {
        return false;
    }

    // Sanity check that overlap is at least 95% of the monitor area.
    let overlap = window_rect.intersection_area(&monitor_rect);
    let monitor_area = monitor_rect.area();
    monitor_area > 0 && overlap.saturating_mul(100) >= monitor_area.saturating_mul(95)
}

/// Classify a candidate top-level window using pure geometry, Win32 style flags,
/// shell/system exclusion rules, and the user's optional game process allowlist.
pub fn classify_window(
    class_name: &str,
    process_name: &str,
    window_rect: WindowRect,
    monitor_rect: WindowRect,
    work_rect: WindowRect,
    flags: WindowStyleFlags,
    allowlist: &[String],
) -> WindowClassification {
    if !flags.is_visible || flags.is_minimized || flags.is_cloaked {
        return WindowClassification::Excluded;
    }

    if window_rect.width() < MIN_GAME_WINDOW_WIDTH || window_rect.height() < MIN_GAME_WINDOW_HEIGHT
    {
        return WindowClassification::Excluded;
    }

    let allowlisted = is_process_allowlisted(process_name, allowlist);

    if !allowlisted
        && (is_excluded_window_class(class_name)
            || is_excluded_system_process(process_name)
            || flags.is_tool_window()
            || flags.is_no_activate()
            || flags.is_transparent()
            || flags.is_layered())
    {
        return WindowClassification::Excluded;
    }

    let full_coverage = covers_monitor(window_rect, monitor_rect, FULLSCREEN_TOLERANCE_PX);
    if full_coverage {
        let has_chrome = flags.has_caption() || flags.has_thick_frame();

        if !has_chrome {
            if flags.is_popup() {
                return WindowClassification::BorderlessFullscreen;
            }
            return WindowClassification::Fullscreen;
        }

        // Some exclusive fullscreen / borderless games retain `WS_CAPTION` in their window
        // style while still extending over the taskbar area. A regular maximized desktop
        // window stops at `work_rect` when a taskbar is docked.
        let taskbar_present = !work_rect.is_empty() && work_rect != monitor_rect;
        let covers_taskbar = taskbar_present
            && (window_rect.bottom > work_rect.bottom.saturating_add(FULLSCREEN_TOLERANCE_PX)
                || window_rect.top < work_rect.top.saturating_sub(FULLSCREEN_TOLERANCE_PX)
                || window_rect.left < work_rect.left.saturating_sub(FULLSCREEN_TOLERANCE_PX)
                || window_rect.right > work_rect.right.saturating_add(FULLSCREEN_TOLERANCE_PX));

        if covers_taskbar && !flags.is_maximized() {
            return WindowClassification::Fullscreen;
        }
    }

    if allowlisted {
        return WindowClassification::AllowlistedWindow;
    }

    WindowClassification::NormalWindow
}

/// Produce a clean, human-readable game/application tag from a window title and/or
/// executable name.
///
/// Examples:
/// - `("VALORANT  ", "VALORANT-Win64-Shipping.exe")` -> `"VALORANT"`
/// - `("ELDEN RING™", "eldenring.exe")` -> `"ELDEN RING"`
/// - `("", "RocketLeague-Win64-Shipping.exe")` -> `"RocketLeague"`
/// - `("", "cs2.exe")` -> `"cs2"`
pub fn format_game_tag(window_title: &str, process_name: &str) -> String {
    let cleaned_title = clean_display_text(window_title);
    if !cleaned_title.is_empty() && !is_unhelpful_window_title(&cleaned_title) {
        return truncate_chars(&cleaned_title, 64);
    }

    let cleaned_proc = clean_process_tag(process_name);
    if !cleaned_proc.is_empty() {
        return truncate_chars(&cleaned_proc, 64);
    }

    "Unknown".to_string()
}

/// Sanitize a display game tag so it is safe to embed inside a cross-platform filename
/// (e.g. `2026-12-15_20-58-00_Counter-Strike_2.mp4`).
pub fn sanitize_tag_for_filename(tag: &str) -> String {
    let mut out = String::with_capacity(tag.len());
    let mut prev_sep = false;

    for ch in tag.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_sep = false;
        } else if matches!(ch, '-' | '_') {
            if !out.is_empty() && !prev_sep {
                out.push(ch);
                prev_sep = true;
            }
        } else if ch.is_whitespace() && !out.is_empty() && !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }

    while out.ends_with(['_', '-']) {
        out.pop();
    }

    if out.is_empty() {
        "Desktop".to_string()
    } else {
        truncate_chars(&out, 48)
    }
}

pub fn is_launcher(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stem = strip_exe_suffix(&lower);
    stem.ends_with("launcher")
        || matches!(
            stem,
            "steam"
                | "steam_osx"
                | "steamwebhelper"
                | "epicgameslauncher"
                | "battle.net"
                | "riot client"
                | "riotclientservices"
                | "riotclientux"
                | "leagueclient"
                | "leagueclientux"
                | "minecraft-launcher"
                | "modrinth app"
                | "itch"
                | "itch.io"
                | "crossover"
                | "whisky"
                | "gog galaxy"
                | "galaxyclient"
                | "robloxstudio"
                | "roblox studio"
                | "robloxstudiobeta"
                | "ea desktop"
                | "eadesktop"
                | "ubisoft connect"
                | "ubisoftconnect"
        )
}

pub fn is_non_game_desktop_app(process_name: &str) -> bool {
    let base = extract_process_basename(process_name);
    let lower = base.trim().to_ascii_lowercase();
    let stem = strip_exe_suffix(&lower);
    matches!(
        stem,
        // Browsers
        "chrome"
            | "msedge"
            | "firefox"
            | "brave"
            | "opera"
            | "vivaldi"
            | "arc"
            | "waterfox"
            | "zen"
            | "chromium"
            // IDEs, editors, terminals
            | "code"
            | "devenv"
            | "idea64"
            | "clion64"
            | "rider64"
            | "pycharm64"
            | "webstorm64"
            | "zed"
            | "windowsterminal"
            | "wt"
            | "powershell"
            | "pwsh"
            | "cmd"
            | "alacritty"
            | "wezterm-gui"
            | "notepad"
            | "notepad++"
            // Chat, media, recording, self
            | "discord"
            | "slack"
            | "teams"
            | "ms-teams"
            | "telegram"
            | "spotify"
            | "vlc"
            | "mpv"
            | "obs64"
            | "obs32"
            | "cliprs"
            | "cliprs-app"
            // Screenshot, snipping, annotation, and screen-capture overlays
            | "sharex"
            | "snippingtool"
            | "screenclippinghost"
            | "screenclip"
            | "lightshot"
            | "greenshot"
            | "flameshot"
            | "gyazo"
            | "picpick"
            | "fscapture"
            | "snagit32"
            | "snagit64"
            | "snagiteditor"
            | "screentogif"
            | "bandicam"
            | "fraps"
            | "action"
            | "action_x64"
            // GPU/OS overlays & utilities
            | "nvcontainer"
            | "nvidia overlay"
            | "nvidia share"
            | "radeonsoftware"
            | "amdrsserv"
            | "gamebar"
            | "gamebarftserver"
            | "steamwebhelper"
            | "powertoys.colorpickerui"
            | "powertoys.powerlauncher"
            | "powertoys.cropandlock"
            | "powertoys.advancedpaste"
            | "powertoys.measuretool"
            | "powertoys.zoomit"
            | "zoomit"
            | "zoomit64"
            | "flow.launcher"
            | "everything"
            | "taskmgr"
            | "systemsettings"
    )
}

pub fn is_known_game_window(
    process_name: &str,
    class_name: &str,
    title: &str,
    full_path: &str,
) -> bool {
    let path = full_path.to_ascii_lowercase().replace('\\', "/");
    let lower_proc = process_name.to_ascii_lowercase();
    let java_game = matches!(lower_proc.as_str(), "javaw.exe" | "java.exe" | "java")
        && title.to_ascii_lowercase().contains("minecraft");
    known_game_process(process_name)
        || java_game
        || matches!(
            class_name,
            "UnityWndClass"
                | "UnrealWindow"
                | "Valve001"
                | "SDL_app"
                | "GLFW30"
                | "CryENGINE"
                | "grcWindow"
                | "RiotWindowClass"
                | "LWJGL"
        )
        || [
            "/steamapps/common/",
            "/epic games/",
            "/gog games/",
            "/xboxgames/",
            "/riot games/",
            "/ea games/",
            "/ubisoft game launcher/games/",
            "/battle.net/",
        ]
        .iter()
        .any(|marker| path.contains(marker))
}

/// Refine a geometry-based Windows classification with launcher/non-game exclusions and
/// known-game promotion. Unrecognized fullscreen/borderless windows remain candidates so
/// indie games, emulators, and custom install paths continue to auto-detect.
pub fn refine_windows_classification(
    base: WindowClassification,
    process_name: &str,
    class_name: &str,
    title: &str,
    full_path: &str,
) -> WindowClassification {
    if matches!(
        base,
        WindowClassification::Excluded | WindowClassification::AllowlistedWindow
    ) {
        return base;
    }
    if is_launcher(process_name) || is_non_game_desktop_app(process_name) {
        return WindowClassification::NormalWindow;
    }
    if matches!(
        base,
        WindowClassification::Fullscreen | WindowClassification::BorderlessFullscreen
    ) {
        return base;
    }
    if base == WindowClassification::NormalWindow
        && is_known_game_window(process_name, class_name, title, full_path)
    {
        return WindowClassification::KnownGame;
    }
    base
}

pub fn known_game_process(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stem = strip_exe_suffix(&lower);
    stem.ends_with("-win64-shipping")
        || matches!(
            stem,
            "robloxplayerbeta"
                | "robloxplayer"
                | "minecraft.windows"
                | "minecraft"
                | "cs2"
                | "csgo"
                | "dota2"
                | "valorant"
                | "fortniteclient-win64-shipping"
                | "rocketleague"
                | "league of legends"
                | "gta5"
                | "gta5_enhanced"
                | "fivem"
                | "r5apex"
                | "r5apex_dx12"
                | "overwatch"
                | "destiny2"
                | "rainbowsix"
                | "tslgame"
                | "cod"
                | "bf2042"
                | "eldenring"
                | "cyberpunk2077"
                | "rdr2"
                | "rustclient"
                | "eu4"
                | "hoi4"
                | "ck3"
                | "wow"
                | "wowclassic"
                | "terraria"
                | "stardew valley"
                | "balatro"
                | "hades"
                | "hades ii"
                | "hades2"
                | "hollow knight silksong"
                | "hollow_knight"
                | "silksong"
                | "stray"
                | "lies of p"
                | "resident evil village"
                | "resident evil 4"
                | "palworld"
                | "valheim"
                | "osu!"
                | "geometrydash"
                | "among us"
                | "lethal company"
                | "repo"
                | "vrchat"
                | "helldivers2"
        )
}

fn strip_exe_suffix(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        // Safe: the trailing 4 bytes are pure ASCII (`.exe`), so `bytes.len() - 4`
        // is guaranteed to be a valid UTF-8 char boundary.
        &name[..bytes.len() - 4]
    } else {
        name
    }
}

fn clean_display_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;

    for ch in raw.chars() {
        // Strip control chars, invisible bidi marks, and trademark/registered symbols.
        if ch.is_control()
            || matches!(
                ch,
                '\u{2122}' // ™
                | '\u{00AE}' // ®
                | '\u{00A9}' // ©
                | '\u{200B}'..='\u{200F}' | '\u{FEFF}'
            )
        {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }

    out.trim().to_string()
}

fn is_unhelpful_window_title(title: &str) -> bool {
    matches!(
        title.to_ascii_lowercase().as_str(),
        "game" | "window" | "main" | "untitled" | "default" | "dx11" | "dx12" | "opengl" | "vulkan"
    )
}

fn clean_process_tag(process_name: &str) -> String {
    let base = extract_process_basename(process_name);
    let stem = Path::new(&base)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_else(|| strip_exe_suffix(&base));

    let mut current = stem.trim().to_string();

    // Iteratively peel well-known engine/architecture build suffixes (case-insensitive).
    const SUFFIXES: &[&str] = &[
        "-win64-shipping",
        "_win64_shipping",
        "-win32-shipping",
        "_win32_shipping",
        "-win64-test",
        "_win64_test",
        "-shipping",
        "_shipping",
        "_win64",
        "-win64",
        "_win32",
        "-win32",
        "_x64",
        "-x64",
        "_x86_64",
        "-x86_64",
        "_dx12",
        "-dx12",
        "_dx11",
        "-dx11",
        "_vulkan",
        "-vulkan",
        "_vk",
        "-vk",
        "_retail",
        "-retail",
        "_be",
        "-be",
        "_eac",
        "-eac",
    ];

    loop {
        let lower = current.to_ascii_lowercase();
        let mut stripped = false;
        for suffix in SUFFIXES {
            if lower.ends_with(suffix) && current.len() > suffix.len() {
                current.truncate(current.len() - suffix.len());
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }

    let replaced = current.replace(['_', '-'], " ");
    clean_display_text(&replaced)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars()
            .take(max_chars)
            .collect::<String>()
            .trim_end()
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MON_1080P: WindowRect = WindowRect::new(0, 0, 1920, 1080);
    const WORK_1080P: WindowRect = WindowRect::new(0, 0, 1920, 1040);

    #[test]
    fn excludes_shell_classes_and_system_processes() {
        for class in [
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "progman",
        ] {
            assert!(is_excluded_window_class(class), "should exclude {class}");
        }
        assert!(!is_excluded_window_class("UnrealWindow"));
        assert!(!is_excluded_window_class("UnityWndClass"));

        for proc_name in [
            "explorer.exe",
            "C:\\Windows\\explorer.exe",
            "DWM.EXE",
            "SearchHost.exe",
            "StartMenuExperienceHost.exe",
            "LockApp.exe",
        ] {
            assert!(
                is_excluded_system_process(proc_name),
                "should exclude {proc_name}"
            );
        }
        assert!(!is_excluded_system_process("VALORANT-Win64-Shipping.exe"));
    }

    #[test]
    fn classifies_borderless_fullscreen_game() {
        let flags = WindowStyleFlags {
            style: STYLE_WS_POPUP,
            ex_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
        };
        let cls = classify_window(
            "UnrealWindow",
            "VALORANT-Win64-Shipping.exe",
            MON_1080P,
            MON_1080P,
            WORK_1080P,
            flags,
            &[],
        );
        assert_eq!(cls, WindowClassification::BorderlessFullscreen);
        assert!(cls.is_auto_game_candidate());
    }

    #[test]
    fn classifies_exclusive_fullscreen_with_minor_tolerance() {
        let flags = WindowStyleFlags {
            style: 0,
            ex_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
        };
        let slightly_inset = WindowRect::new(1, 0, 1919, 1080);
        let cls = classify_window(
            "SDL_app",
            "cs2.exe",
            slightly_inset,
            MON_1080P,
            WORK_1080P,
            flags,
            &[],
        );
        assert_eq!(cls, WindowClassification::Fullscreen);
        assert!(cls.is_auto_game_candidate());
    }

    #[test]
    fn rejects_normal_maximized_desktop_app() {
        let flags = WindowStyleFlags {
            style: STYLE_WS_CAPTION | STYLE_WS_THICKFRAME | STYLE_WS_MAXIMIZE,
            ex_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
        };
        // Maximized browser fits work area (stops above taskbar).
        let cls = classify_window(
            "Chrome_WidgetWin_1",
            "chrome.exe",
            WORK_1080P,
            MON_1080P,
            WORK_1080P,
            flags,
            &[],
        );
        assert_eq!(cls, WindowClassification::NormalWindow);
        assert!(!cls.is_auto_game_candidate());

        // Even with auto-hidden taskbar (work_rect == monitor_rect), a maximized decorated
        // window is still classified as a normal desktop window.
        let cls_autohide = classify_window(
            "Chrome_WidgetWin_1",
            "chrome.exe",
            MON_1080P,
            MON_1080P,
            MON_1080P,
            flags,
            &[],
        );
        assert_eq!(cls_autohide, WindowClassification::NormalWindow);
    }

    #[test]
    fn detects_fullscreen_app_covering_taskbar_even_with_caption_bit() {
        let flags = WindowStyleFlags {
            style: STYLE_WS_CAPTION | STYLE_WS_THICKFRAME,
            ex_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
        };
        let cls = classify_window(
            "GameWindowClass",
            "eldenring.exe",
            MON_1080P,
            MON_1080P,
            WORK_1080P,
            flags,
            &[],
        );
        assert_eq!(cls, WindowClassification::Fullscreen);
    }

    #[test]
    fn excludes_shell_windows_even_at_full_monitor_size() {
        let flags = WindowStyleFlags {
            style: STYLE_WS_POPUP,
            ex_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
        };
        let cls = classify_window(
            "WorkerW",
            "explorer.exe",
            MON_1080P,
            MON_1080P,
            WORK_1080P,
            flags,
            &[],
        );
        assert_eq!(cls, WindowClassification::Excluded);
    }

    #[test]
    fn excludes_hidden_minimized_cloaked_and_tiny_windows() {
        let base = WindowStyleFlags::default();
        assert_eq!(
            classify_window(
                "Game",
                "game.exe",
                MON_1080P,
                MON_1080P,
                WORK_1080P,
                WindowStyleFlags {
                    is_visible: false,
                    ..base
                },
                &[],
            ),
            WindowClassification::Excluded
        );
        assert_eq!(
            classify_window(
                "Game",
                "game.exe",
                MON_1080P,
                MON_1080P,
                WORK_1080P,
                WindowStyleFlags {
                    is_minimized: true,
                    ..base
                },
                &[],
            ),
            WindowClassification::Excluded
        );
        assert_eq!(
            classify_window(
                "Game",
                "game.exe",
                MON_1080P,
                MON_1080P,
                WORK_1080P,
                WindowStyleFlags {
                    is_cloaked: true,
                    ..base
                },
                &[],
            ),
            WindowClassification::Excluded
        );
        assert_eq!(
            classify_window(
                "Game",
                "game.exe",
                WindowRect::new(0, 0, 100, 100),
                MON_1080P,
                WORK_1080P,
                base,
                &[],
            ),
            WindowClassification::Excluded
        );
    }

    #[test]
    fn allowlist_matches_windowed_games_case_insensitively() {
        let allowlist = vec!["MyIndieGame.exe".to_string(), "celeste".to_string()];
        let flags = WindowStyleFlags {
            style: STYLE_WS_CAPTION | STYLE_WS_THICKFRAME,
            ex_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
        };
        let windowed = WindowRect::new(100, 100, 1380, 820);

        let cls = classify_window(
            "SDL_app",
            "C:\\Games\\myindiegame.exe",
            windowed,
            MON_1080P,
            WORK_1080P,
            flags,
            &allowlist,
        );
        assert_eq!(cls, WindowClassification::AllowlistedWindow);
        assert!(cls.is_auto_game_candidate());

        assert!(is_process_allowlisted("Celeste.exe", &allowlist));
        assert!(!is_process_allowlisted("notepad.exe", &allowlist));
    }

    #[test]
    fn handles_secondary_monitor_with_negative_coordinates() {
        let left_monitor = WindowRect::new(-1920, 0, 0, 1080);
        let left_work = WindowRect::new(-1920, 0, 0, 1040);
        let flags = WindowStyleFlags {
            style: STYLE_WS_POPUP,
            ex_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
        };
        let cls = classify_window(
            "UnityWndClass",
            "HollowKnight.exe",
            left_monitor,
            left_monitor,
            left_work,
            flags,
            &[],
        );
        assert_eq!(cls, WindowClassification::BorderlessFullscreen);
    }

    #[test]
    fn formats_game_tags_and_sanitizes_filenames() {
        assert_eq!(
            format_game_tag("VALORANT  ", "VALORANT-Win64-Shipping.exe"),
            "VALORANT"
        );
        assert_eq!(
            format_game_tag("ELDEN RING™", "eldenring.exe"),
            "ELDEN RING"
        );
        assert_eq!(
            format_game_tag("", "C:\\Games\\RocketLeague-Win64-Shipping.exe"),
            "RocketLeague"
        );
        assert_eq!(
            format_game_tag("DX12", "Cyberpunk2077_dx12.exe"),
            "Cyberpunk2077"
        );
        assert_eq!(
            format_game_tag("", "APEX_Legends_x64_eac.exe"),
            "APEX Legends"
        );
        assert_eq!(format_game_tag("", ""), "Unknown");

        assert_eq!(
            sanitize_tag_for_filename("Counter-Strike 2: Source / Beta"),
            "Counter-Strike_2_Source_Beta"
        );
        assert_eq!(sanitize_tag_for_filename("   ???  "), "Desktop");
    }

    #[test]
    fn handles_multibyte_utf8_process_names_without_panicking() {
        let allowlist = vec![
            "ゲーム.exe".to_string(),
            "Café123".to_string(),
            "日本語".to_string(),
        ];

        assert!(is_process_allowlisted("ゲーム.EXE", &allowlist));
        assert!(is_process_allowlisted("ゲーム", &allowlist));
        assert!(is_process_allowlisted("C:\\Games\\Café123.exe", &allowlist));
        assert!(is_process_allowlisted("日本語", &allowlist));
        assert!(!is_process_allowlisted("🚀game", &allowlist));
        assert!(!is_process_allowlisted("Ümlaut", &allowlist));

        assert_eq!(format_game_tag("", "日本語"), "日本語");
        assert_eq!(format_game_tag("", "ゲーム.EXE"), "ゲーム");
        assert_eq!(format_game_tag("", "Café123.exe"), "Café123");
    }

    #[test]
    fn rect_geometry_helpers_handle_degenerate_rects() {
        let empty = WindowRect::new(100, 100, 50, 50);
        assert!(empty.is_empty());
        assert_eq!(empty.area(), 0);
        assert!(!covers_monitor(empty, MON_1080P, 4));
        assert_eq!(MON_1080P.intersection_area(&empty), 0);

        let half = WindowRect::new(0, 0, 960, 1080);
        assert_eq!(MON_1080P.intersection_area(&half), 960 * 1080);
        assert!(!covers_monitor(half, MON_1080P, 4));
    }

    #[test]
    fn game_names_do_not_include_launchers() {
        for game in [
            "RobloxPlayerBeta.exe",
            "CS2.EXE",
            "Stray",
            "VALORANT-Win64-Shipping.exe",
            "Minecraft.Windows.exe",
        ] {
            assert!(known_game_process(game));
            assert!(!is_launcher(game));
        }
        for app in [
            "Steam",
            "EpicGamesLauncher.exe",
            "Prism Launcher",
            "Whisky",
            "LeagueClient.exe",
        ] {
            assert!(is_launcher(app));
            assert!(!known_game_process(app));
        }
        assert!(!known_game_process("chrome.exe"));
    }

    #[test]
    fn refine_windows_classification_keeps_unknown_fullscreen_games_and_blocks_desktop_apps() {
        // Unrecognized fullscreen indie game remains Fullscreen.
        assert_eq!(
            refine_windows_classification(
                WindowClassification::Fullscreen,
                "MyIndieGame.exe",
                "CustomClass",
                "My Indie Game",
                r"D:\Games\MyIndieGame\MyIndieGame.exe",
            ),
            WindowClassification::Fullscreen
        );
        // Unrecognized borderless fullscreen emulator remains BorderlessFullscreen.
        assert_eq!(
            refine_windows_classification(
                WindowClassification::BorderlessFullscreen,
                "pcsx2-qt.exe",
                "Qt662QWindowIcon",
                "PCSX2",
                r"D:\Emulators\PCSX2\pcsx2-qt.exe",
            ),
            WindowClassification::BorderlessFullscreen
        );
        // Fullscreen browsers, IDEs, chat, media players, OBS, Cliprs, and launchers are excluded.
        for app in [
            "chrome.exe",
            "msedge.exe",
            "firefox.exe",
            "Discord.exe",
            "Code.exe",
            "WindowsTerminal.exe",
            "vlc.exe",
            "obs64.exe",
            "cliprs.exe",
            "Steam.exe",
            "EpicGamesLauncher.exe",
        ] {
            assert_eq!(
                refine_windows_classification(
                    WindowClassification::Fullscreen,
                    app,
                    "Chrome_WidgetWin_1",
                    app,
                    "",
                ),
                WindowClassification::NormalWindow,
                "{app} should not auto-detect as a fullscreen game"
            );
        }
        // Windowed known games, engine classes, and store paths promote to KnownGame.
        assert_eq!(
            refine_windows_classification(
                WindowClassification::NormalWindow,
                "cs2.exe",
                "SDL_app",
                "Counter-Strike 2",
                r"C:\Program Files (x86)\Steam\steamapps\common\Counter-Strike Global Offensive\game\bin\win64\cs2.exe",
            ),
            WindowClassification::KnownGame
        );
        assert_eq!(
            refine_windows_classification(
                WindowClassification::NormalWindow,
                "SomeNewUnityGame.exe",
                "UnityWndClass",
                "New Game",
                r"D:\Custom\NewGame.exe",
            ),
            WindowClassification::KnownGame
        );
        assert_eq!(
            refine_windows_classification(
                WindowClassification::NormalWindow,
                "javaw.exe",
                "GLFW30",
                "Minecraft 1.21.4",
                r"C:\Users\user\AppData\Roaming\.minecraft\runtime\bin\javaw.exe",
            ),
            WindowClassification::KnownGame
        );
        // Allowlisted non-game app stays AllowlistedWindow.
        assert_eq!(
            refine_windows_classification(
                WindowClassification::AllowlistedWindow,
                "chrome.exe",
                "Chrome_WidgetWin_1",
                "WebGL Game",
                "",
            ),
            WindowClassification::AllowlistedWindow
        );
        // Excluded windows stay Excluded.
        assert_eq!(
            refine_windows_classification(
                WindowClassification::Excluded,
                "cs2.exe",
                "SDL_app",
                "CS2",
                "",
            ),
            WindowClassification::Excluded
        );
    }

    #[test]
    fn excludes_screenshot_tools_and_layered_transparent_overlays() {
        let mon = WindowRect::from_size(0, 0, 1920, 1080);
        let work = WindowRect::from_size(0, 0, 1920, 1032);
        let popup_flags = WindowStyleFlags {
            style: STYLE_WS_POPUP,
            ex_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
        };

        for exe in [
            "ShareX.exe",
            "SnippingTool.exe",
            "ScreenClippingHost.exe",
            "Lightshot.exe",
            "Greenshot.exe",
            "flameshot.exe",
            "PowerToys.ColorPickerUI.exe",
            "GameBar.exe",
            "steamwebhelper.exe",
        ] {
            let base = classify_window(
                "WindowsForms10.Window.8",
                exe,
                mon,
                mon,
                work,
                popup_flags,
                &[],
            );
            let refined = refine_windows_classification(
                base,
                exe,
                "WindowsForms10.Window.8",
                "Region capture",
                "",
            );
            assert!(
                !refined.is_auto_game_candidate(),
                "{exe} must not trigger game recording (got {refined:?})"
            );
        }

        // Even an unknown process using WS_EX_LAYERED or WS_EX_TRANSPARENT is excluded.
        for ex_style in [EX_STYLE_WS_EX_LAYERED, EX_STYLE_WS_EX_TRANSPARENT] {
            let flags = WindowStyleFlags {
                ex_style,
                ..popup_flags
            };
            assert_eq!(
                classify_window(
                    "CustomOverlay",
                    "unknown_tool.exe",
                    mon,
                    mon,
                    work,
                    flags,
                    &[]
                ),
                WindowClassification::Excluded
            );
        }
    }
}
