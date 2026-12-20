//! Localization (`en-US` and `zh-TW`) and CJK font setup for the MyVM manager GUI.
//!
//! The active [`Locale`] is stored in `manager.toml` and mirrored into `egui::Context` temp data so
//! helper widgets can read it without extra threading. On startup [`install_cjk_fonts`] registers a
//! system Traditional Chinese font (Microsoft JhengHei / Noto Sans TC on Windows) as a fallback in
//! `egui` so `zh-TW` renders crisply without missing glyphs.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily, Id};
use serde::{Deserialize, Serialize};

use dockerkit::api::{ChangeSummary, Proto};
use dockerkit::compose::{self, ComposeAction, ComposeError, ComposePhase, ComposeProblem, PullPolicy, YamlLintKind};
use dockerkit::compose_window_state::{
    DeleteFailure, FileNameProblem, ProblemKind as ComposeProblemKind, ProjectNameProblem, StatusTone, StorageReason,
};
use dockerkit::commit_flow::{CommitField, CommitProblem, InstructionError};
use dockerkit::commit_window_state::{ChangeLineProblem, InstructionProblem};
use dockerkit::desktop_ui_state::{CardStatus, Hint, OpenLabel};
use dockerkit::dockerfile::{BuildFailure, LintKind, ProjectError};
use dockerkit::dockerfile_window_state::{NameProblem, UnsavedReason};
use dockerkit::editor_state::SplitError;
use dockerkit::pkgmgr::{Manager, PkgError};
use dockerkit::edit::{
    CommandChange, CommandField, DiffItem, FormField, PortRow, ProblemKind, RestartChoice, VolumeKind, VolumeRow,
    is_config_bind,
};
use dockerkit::editor_state::LossWarning;
use dockerkit::file_editor_state::{
    ConfigBlock, ConfigPathProblem, OpenError, Place, PlaceKind, SaveStatus, TextStats, human_size,
};
use dockerkit::files::{FileError, PathProblem, Persistence, ProblemKind as FileProblemKind};
use dockerkit::recreate::RecreateStep;
use dockerkit::state::EngineView;
use dockerkit::templates::{AppTemplate, OpenSpec};
use dockerkit::image_cleanup::{Reason, RemoveFailure, RowStatus, Summary};
use dockerkit::desktop_view_state::ViewError;
use dockerkit::drop_copy::{CopyPlan, DropError};
use dockerkit::ui_state::{RunStage, size_mib};

/// Supported UI locales.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Locale {
    #[default]
    #[serde(rename = "en-US")]
    EnUs,
    #[serde(rename = "zh-TW")]
    ZhTw,
}

impl Locale {
    /// Native display name shown in the language switcher.
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::EnUs => "English",
            Self::ZhTw => "繁體中文",
        }
    }

    /// BCP-47 tag.
    pub const fn code(self) -> &'static str {
        match self {
            Self::EnUs => "en-US",
            Self::ZhTw => "zh-TW",
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::EnUs => Self::ZhTw,
            Self::ZhTw => Self::EnUs,
        }
    }

    /// Pick between the `en-US` and `zh-TW` literal.
    #[inline]
    pub const fn pick(self, en: &'static str, zh_tw: &'static str) -> &'static str {
        match self {
            Self::EnUs => en,
            Self::ZhTw => zh_tw,
        }
    }
}

const LOCALE_KEY: &str = "myvm_active_locale";

/// Store the active locale in `ctx` so nested widgets can read it.
pub fn set_locale(ctx: &egui::Context, locale: Locale) {
    ctx.data_mut(|d| d.insert_temp(Id::new(LOCALE_KEY), locale));
}

/// Read the active locale from `ctx` (defaults to `en-US`).
pub fn locale_ctx(ctx: &egui::Context) -> Locale {
    ctx.data(|d| d.get_temp::<Locale>(Id::new(LOCALE_KEY))).unwrap_or_default()
}

/// Read the active locale from `ui`.
pub fn locale(ui: &egui::Ui) -> Locale {
    locale_ctx(ui.ctx())
}

// ----- CJK font loading --------------------------------------------------------------------------

/// Candidate system font files that cover Traditional Chinese (`zh-TW`) cleanly.
///
/// Prefers Microsoft JhengHei (`msjh.ttc`) and Noto Sans TC on Windows, with Linux Noto CJK
/// fallbacks. Each candidate carries the face index to use inside its collection (Windows `.ttc` files: 0).
fn cjk_font_candidates() -> Vec<(PathBuf, u32)> {
    let mut paths = Vec::new();
    #[cfg(windows)]
    {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let fonts = windir.join("Fonts");
        for name in ["msjh.ttc", "NotoSansTC-VF.ttf", "msjhl.ttc", "mingliu.ttc", "msyh.ttc"] {
            paths.push((fonts.join(name), 0));
        }
    }
    #[cfg(not(windows))]
    {
        // Noto Sans CJK collections list JP, KR, SC, TC, HK in that order, so face 3 is Traditional Chinese.
        // Alpine installs it under /usr/share/fonts/noto.
        for (p, index) in [
            ("/usr/share/fonts/noto/NotoSansCJK-Regular.ttc", 3),
            ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 3),
            ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 3),
            ("/usr/share/fonts/truetype/noto/NotoSansTC-Regular.otf", 0),
            ("/System/Library/Fonts/PingFang.ttc", 0),
        ] {
            paths.push((PathBuf::from(p), index));
        }
    }
    paths
}

/// Load the first available system Traditional Chinese font into `ctx` as a fallback for both
/// `Proportional` and `Monospace` families. Returns the loaded font path, if any.
pub fn install_cjk_fonts(ctx: &egui::Context) -> Option<PathBuf> {
    for (path, index) in cjk_font_candidates() {
        let Ok(bytes) = fs::read(&path) else { continue };
        let mut fonts = FontDefinitions::default();
        let mut data = FontData::from_owned(bytes);
        data.index = index;
        let name = "myvm_cjk".to_owned();
        fonts.font_data.insert(name.clone(), Arc::new(data));
        if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
            family.push(name.clone());
        }
        if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
            family.push(name);
        }
        ctx.set_fonts(fonts);
        return Some(path);
    }
    None
}

// ----- Domain-specific localized helpers ---------------------------------------------------------

/// Localized Docker engine sidebar status label.
pub fn engine_status_label(l: Locale, view: EngineView) -> &'static str {
    if l == Locale::EnUs {
        return dockerkit::state::status_label(view);
    }
    match view {
        EngineView::NotSetUp => "尚未設定",
        EngineView::SettingUp => "設定中…",
        EngineView::SetupFailed => "設定失敗",
        EngineView::Stopped => "已停止",
        EngineView::Starting => "啟動中…",
        EngineView::Running => "執行中",
        EngineView::Stopping => "停止中…",
    }
}

/// Localized Docker engine header title.
pub fn engine_header_title(l: Locale, view: EngineView, version: Option<&str>) -> String {
    match (view, version) {
        (EngineView::Running, Some(v)) => match l {
            Locale::EnUs => format!("Docker engine — Running · Docker {v}"),
            Locale::ZhTw => format!("Docker 引擎 — 執行中 · Docker {v}"),
        },
        (EngineView::Running, None) => l.pick("Docker engine — Running", "Docker 引擎 — 執行中").to_owned(),
        (EngineView::Starting, _) => l.pick("Docker engine — Starting…", "Docker 引擎 — 啟動中…").to_owned(),
        (EngineView::Stopping, _) => l.pick("Docker engine — Stopping…", "Docker 引擎 — 停止中…").to_owned(),
        (EngineView::SetupFailed, _) => l.pick("Docker engine — Setup failed", "Docker 引擎 — 設定失敗").to_owned(),
        (EngineView::SettingUp, _) => l.pick("Docker engine — Setting up", "Docker 引擎 — 設定中").to_owned(),
        (EngineView::NotSetUp, _) => l.pick("Docker engine — Not set up", "Docker 引擎 — 尚未設定").to_owned(),
        (EngineView::Stopped, _) => l.pick("Docker engine — Stopped", "Docker 引擎 — 已停止").to_owned(),
    }
}

// ----- Desktop card (Docker panel and tray) -------------------------------------------------------

/// The Desktop card's heading.
pub fn desktop_card_title(l: Locale) -> &'static str {
    l.pick("Desktop", "桌面")
}

/// The Desktop card's status line.
pub fn desktop_status_line(l: Locale, status: &CardStatus) -> String {
    match status {
        CardStatus::Off => l.pick("Off", "已關閉").to_owned(),
        CardStatus::NeedsSetup => l.pick("Set up Docker first", "請先設定 Docker").to_owned(),
        CardStatus::EngineStopped => {
            l.pick("Engine stopped. Opening the desktop starts it.", "引擎已停止。開啟桌面會一併啟動引擎。").to_owned()
        }
        CardStatus::EngineStarting => l.pick("Engine starting…", "引擎啟動中…").to_owned(),
        CardStatus::EngineStopping => l.pick("Engine stopping…", "引擎停止中…").to_owned(),
        CardStatus::Checking => l.pick("Checking the desktop…", "正在檢查桌面…").to_owned(),
        CardStatus::NotBuilt => {
            l.pick("Not built yet. The first open builds it, which takes a few minutes.", "尚未建置。第一次開啟時會建置，約需數分鐘。")
                .to_owned()
        }
        CardStatus::Stopped => l.pick("Stopped. Opening it starts it again.", "已停止。開啟時會重新啟動。").to_owned(),
        CardStatus::Starting => l.pick("Starting…", "啟動中…").to_owned(),
        CardStatus::Ready => l.pick("Ready", "就緒").to_owned(),
        CardStatus::WindowOpen => l.pick("Ready, window open", "就緒，視窗已開啟").to_owned(),
        CardStatus::Failed(reason) => match l {
            Locale::EnUs => format!("Failed: {reason}"),
            Locale::ZhTw => format!("失敗：{reason}"),
        },
    }
}

/// The text of the card's button, and of the tray entry that opens the desktop.
pub fn desktop_open_label(l: Locale, label: OpenLabel) -> &'static str {
    match label {
        OpenLabel::Open => l.pick("Open desktop", "開啟桌面"),
        OpenLabel::Starting => l.pick("Starting…", "啟動中…"),
        OpenLabel::TurnOnFirst => l.pick("Turn on desktop first", "請先開啟桌面"),
    }
}

/// The note shown under the status line when a hint applies.
pub fn desktop_hint(l: Locale, hint: Hint) -> &'static str {
    match hint {
        Hint::RestartEngineOnce => l.pick(
            "This engine started without a desktop window. Stop it, then start it once, and the window will work.",
            "此引擎啟動時沒有桌面視窗。請先停止，再啟動一次，之後視窗即可使用。",
        ),
    }
}

/// The checkbox that turns the desktop on with the engine.
pub fn desktop_turn_on_label(l: Locale) -> &'static str {
    l.pick("Turn the desktop on with the engine", "隨引擎一併開啟桌面")
}

/// The checkbox on the Configure form that shows an image's windows on the desktop.
pub fn desktop_show_windows_label(l: Locale) -> &'static str {
    l.pick("Show windows on the desktop", "在桌面上顯示視窗")
}

/// The checkbox for X11 compatibility, and its tooltip.
pub fn desktop_x11_label(l: Locale) -> &'static str {
    l.pick("X11 compatibility for containers", "容器的 X11 相容性")
}

pub fn desktop_x11_tooltip(l: Locale) -> &'static str {
    l.pick(
        "Old apps that only speak X11 need this. It takes effect the next time the desktop starts: Open desktop, or the next engine start.",
        "只支援 X11 的舊應用程式需要此選項。下次桌面啟動時生效：按「開啟桌面」，或下次啟動引擎。",
    )
}

/// Shown while a desktop checkbox or button is disabled because a task is still running.
pub fn desktop_busy_text(l: Locale) -> &'static str {
    l.pick("Wait for the current task to finish first.", "請等待目前的作業完成。")
}

/// The result lines of the desktop's background tasks and saved settings.
pub fn desktop_opened(l: Locale) -> &'static str {
    l.pick("The desktop window is open.", "桌面視窗已開啟。")
}

pub fn desktop_on_and_ready(l: Locale) -> &'static str {
    l.pick("The desktop is on and ready.", "桌面已開啟並就緒。")
}

pub fn desktop_turned_on_later(l: Locale) -> &'static str {
    l.pick("Turned on. It starts with the engine.", "已開啟。下次啟動引擎時會一併啟動。")
}

pub fn desktop_turned_off(l: Locale) -> &'static str {
    l.pick("Turned off. Its image and saved data are kept.", "已關閉。映像檔與保存的資料都會保留。")
}

pub fn desktop_x11_saved(l: Locale) -> &'static str {
    l.pick(
        "Saved. It applies the next time the desktop starts.",
        "已儲存。下次桌面啟動時生效。",
    )
}

/// The checkbox that shares the clipboard between Windows and the desktop, and its tooltip. The tooltip carries the
/// privacy point: text copied on Windows, passwords included, is readable by the apps in the desktop.
pub fn desktop_clipboard_label(l: Locale) -> &'static str {
    l.pick("Share the clipboard with Windows", "與 Windows 共用剪貼簿")
}

pub fn desktop_clipboard_tooltip(l: Locale) -> &'static str {
    l.pick(
        "Copies text both ways while the desktop window is open. Text copied on Windows, passwords included, appears in the desktop's clipboard, and the apps in the desktop can read it. Turn it off for sensitive work. `myvm docker agent clipboard off` also stops the desktop side.",
        "桌面視窗開啟時，文字會在 Windows 與桌面之間互相複製。在 Windows 複製的文字（包括密碼）會出現在桌面的剪貼簿中，桌面上的應用程式可以讀取。處理敏感資料時請關閉。`myvm docker agent clipboard off` 也會關閉桌面端。",
    )
}

pub fn desktop_clipboard_saved(l: Locale) -> &'static str {
    l.pick(
        "Saved. It applies within a few seconds while the desktop window is open.",
        "已儲存。桌面視窗開啟時，數秒內生效。",
    )
}

/// The Desktop card's keyboard dropdown label, and the name of each layout it offers.
pub fn desktop_keyboard_label(l: Locale) -> &'static str {
    l.pick("Keyboard", "鍵盤")
}

/// The name of a keyboard layout in the dropdown, by its xkb name. `auto` follows the Windows keyboard.
/// Any other name is shown as it is.
pub fn keyboard_layout_label(l: Locale, layout: &str) -> String {
    let (en, zh) = match layout {
        "auto" => ("Auto (follow Windows)", "自動（跟隨 Windows）"),
        "us" => ("US", "美式"),
        "gb" => ("UK", "英式"),
        "de" => ("German", "德文"),
        "fr" => ("French", "法文"),
        "es" => ("Spanish", "西班牙文"),
        "it" => ("Italian", "義大利文"),
        "br" => ("Portuguese (Brazil)", "巴西葡萄牙文"),
        "jp" => ("Japanese", "日文"),
        "kr" => ("Korean", "韓文"),
        "tw" => ("Chinese (Taiwan)", "繁體中文（台灣）"),
        "cn" => ("Chinese (China)", "簡體中文（中國）"),
        "ru" => ("Russian", "俄文"),
        "se" => ("Swedish", "瑞典文"),
        "no" => ("Norwegian", "挪威文"),
        "dk" => ("Danish", "丹麥文"),
        "fi" => ("Finnish", "芬蘭文"),
        "pl" => ("Polish", "波蘭文"),
        "tr" => ("Turkish", "土耳其文"),
        "cz" => ("Czech", "捷克文"),
        "hu" => ("Hungarian", "匈牙利文"),
        other => return other.to_owned(),
    };
    l.pick(en, zh).to_owned()
}

/// The Chinese input checkbox, with the size the add-on adds, and its tooltip.
pub fn desktop_ime_label(l: Locale, add_on_mb: u64) -> String {
    match l {
        Locale::EnUs => format!("Chinese input (adds about {add_on_mb} MB)"),
        Locale::ZhTw => format!("中文輸入（約增加 {add_on_mb} MB）"),
    }
}

pub fn desktop_ime_tooltip(l: Locale) -> &'static str {
    l.pick(
        "Adds the fcitx5 input method with the chewing engine. Ctrl+Space switches it on and off. The desktop restarts to apply it.",
        "加入 fcitx5 輸入法與注音（chewing）引擎。Ctrl+Space 切換開關。桌面會重新啟動以套用。",
    )
}

/// The Terminal dropdown: its label, and each choice's name.
pub fn desktop_terminal_label(l: Locale) -> &'static str {
    l.pick("Terminal", "終端機")
}

pub fn terminal_choice_label(l: Locale, choice: &str) -> &'static str {
    match choice {
        "foot" => l.pick("Terminal on the desktop", "桌面上的終端機"),
        _ => l.pick("Windows console", "Windows 主控台"),
    }
}

/// The engine RAM hint on the Desktop card, when the engine has less RAM than the desktop recommends.
pub fn desktop_ram_hint(l: Locale, ram_mib: u64) -> String {
    match l {
        Locale::EnUs => format!(
            "The engine has {ram_mib} MiB of RAM. The desktop works best with 6 GiB (6144 MiB)."
        ),
        Locale::ZhTw => format!("引擎的記憶體為 {ram_mib} MiB。桌面最好使用 6 GiB（6144 MiB）。"),
    }
}

pub fn desktop_ram_button(l: Locale) -> &'static str {
    l.pick("Set to 6 GiB", "設為 6 GiB")
}

/// The notices of the desktop's keyboard, Chinese input, terminal and RAM settings.
pub fn desktop_layout_saved(l: Locale) -> &'static str {
    l.pick(
        "Saved. The desktop uses it the next time it starts.",
        "已儲存。下次桌面啟動時使用。",
    )
}

/// The desktop's sound checkbox, in the card.
pub fn desktop_audio_label(l: Locale) -> &'static str {
    l.pick("Sound through the Windows speakers", "透過 Windows 喇叭播放聲音")
}

pub fn desktop_audio_tooltip(l: Locale) -> &'static str {
    l.pick(
        "Apps on the desktop play sound. The engine's VM turns on its audio device the next time the engine starts.",
        "桌面上的應用程式會播放聲音。引擎的虛擬機下次啟動時會開啟音效裝置。",
    )
}

pub fn desktop_audio_saved(l: Locale) -> &'static str {
    l.pick("Saved. The desktop uses it the next time it starts.", "已儲存。下次桌面啟動時使用。")
}

/// The notice when sound is turned on for a VM that boots without audio: only the next engine start has the device.
pub fn desktop_audio_restart(l: Locale) -> &'static str {
    l.pick(
        "Saved. Sound starts after the engine restarts (myvm docker stop, then myvm docker start).",
        "已儲存。引擎重新啟動後才會有聲音（請執行 myvm docker stop，再執行 myvm docker start）。",
    )
}

pub fn desktop_ime_saved(l: Locale) -> &'static str {
    l.pick(
        "Saved. The desktop uses it the next time it starts.",
        "已儲存。下次桌面啟動時使用。",
    )
}

pub fn desktop_terminal_saved(l: Locale) -> &'static str {
    l.pick("Saved. The Terminal buttons use it from now on.", "已儲存。終端機按鈕從現在起使用此設定。")
}

pub fn desktop_ram_saved(l: Locale) -> &'static str {
    l.pick(
        "Saved. Restart the engine (Stop, then Start) to use 6 GiB.",
        "已儲存。請重新啟動引擎（停止後再啟動）以使用 6 GiB。",
    )
}

/// Localized setup stepper captions.
pub fn setup_step_label(l: Locale, index: usize) -> &'static str {
    if l == Locale::EnUs {
        return dockerkit::state::STEP_LABELS.get(index).copied().unwrap_or("");
    }
    match index {
        0 => "下載 Linux 映像檔",
        1 => "準備虛擬磁碟",
        2 => "安裝 Docker",
        3 => "就緒",
        _ => "",
    }
}

/// Localized run progress stage label.
pub fn run_stage_label(l: Locale, stage: RunStage) -> &'static str {
    match stage {
        RunStage::Preparing => l.pick("Getting ready", "準備中"),
        RunStage::Downloading => l.pick("Downloading the app", "正在下載映像檔"),
        RunStage::Starting => l.pick("Starting the app", "正在啟動容器"),
        RunStage::Waiting => l.pick("Waiting for the app to answer", "等待服務回應"),
        RunStage::Done => l.pick("Ready", "已就緒"),
        RunStage::Failed => l.pick("Could not start", "無法啟動"),
    }
}

/// Localized download byte progress text.
pub fn size_progress(l: Locale, done: u64, total: u64) -> String {
    match l {
        Locale::EnUs => format!("{} of {} MiB", done >> 20, total >> 20),
        Locale::ZhTw => format!("{} / {} MiB", done >> 20, total >> 20),
    }
}

/// Localized app category label.
pub fn category_label(l: Locale, category: &str) -> &'static str {
    match category {
        "All" => l.pick("All", "全部"),
        "Web" => l.pick("Web", "網站"),
        "Programming" => l.pick("Programming", "程式開發"),
        "Databases" => l.pick("Databases", "資料庫"),
        "Tools" => l.pick("Tools", "工具"),
        "Linux" => l.pick("Linux", "Linux"),
        "Desktop" => l.pick("Desktop apps", "桌面應用程式"),
        _ => l.pick("Other", "其他"),
    }
}

/// Localized curated app title.
pub fn template_title(l: Locale, t: &AppTemplate) -> &'static str {
    if l == Locale::EnUs {
        return t.title;
    }
    match t.id {
        "nginx" => "網頁伺服器 (nginx)",
        "python" => "Python",
        "node" => "Node.js",
        "jupyter" => "Jupyter Notebook",
        "vscode" => "瀏覽器版 VS Code",
        "postgres" => "PostgreSQL",
        "redis" => "Redis",
        "mariadb" => "MariaDB（相容 MySQL）",
        "portainer" => "Portainer（Docker 管理介面）",
        "ubuntu" => "Ubuntu 終端環境",
        "alpine" => "Alpine 終端環境",
        "firefox" => "Firefox 網頁瀏覽器",
        "chromium" => "Chromium 網頁瀏覽器",
        "gimp" => "GIMP 影像編輯器",
        "libreoffice" => "LibreOffice 辦公室套件",
        "vlc" => "VLC 媒體播放器",
        "mousepad" => "Mousepad 文字編輯器",
        "pcmanfm" => "PCManFM 檔案管理員",
        _ => t.title,
    }
}

/// Localized curated app description.
pub fn template_description(l: Locale, t: &AppTemplate) -> &'static str {
    if l == Locale::EnUs {
        return t.description;
    }
    match t.id {
        "nginx" => "高速網頁伺服器，可將網站放入儲存區並在瀏覽器中開啟。",
        "python" => "獨立容器中的 Python 3 直譯器，啟動後開啟互動式提示列。",
        "node" => "伺服器端 JavaScript 環境，啟動後開啟 Node 互動提示列。",
        "jupyter" => "在瀏覽器中執行 Python 資料分析筆記本，檔案保存在工作儲存區。",
        "vscode" => "在瀏覽器分頁中執行 VS Code 編輯器，專案檔案保存於儲存區。",
        "postgres" => "適用於專案的 PostgreSQL 資料庫，資料在重啟間會保存於儲存區。",
        "redis" => "高速記憶體鍵值資料庫，適合用於快取或訊息佇列。",
        "mariadb" => "相容 MySQL 的資料庫伺服器，資料在重啟間會保存於儲存區。",
        "portainer" => "用於管理容器、映像檔與儲存區的網頁控制面板。",
        "ubuntu" => "乾淨的 Ubuntu 24.04 bash 環境，適合安全測試各種指令。",
        "alpine" => "極輕量的 Linux 終端環境，數秒內即可啟動。",
        "firefox" => "在 MyVM 桌面的視窗中開啟的網頁瀏覽器。",
        "chromium" => "在 MyVM 桌面的視窗中開啟的 Chromium 網頁瀏覽器。",
        "gimp" => "在 MyVM 桌面的視窗中編輯相片與圖片的影像編輯器。",
        "libreoffice" => "在 MyVM 桌面的視窗中開啟的文件、試算表與簡報套件。",
        "vlc" => "在 MyVM 桌面的視窗中播放影片與音樂的媒體播放器。",
        "mousepad" => "在 MyVM 桌面的視窗中使用的簡易文字編輯器。",
        "pcmanfm" => "在 MyVM 桌面的視窗中瀏覽檔案的檔案管理員。",
        _ => t.description,
    }
}

/// Localized prompt caption for template environment variables.
pub fn template_env_prompt(l: Locale, var_name: &str, default_prompt: &'static str) -> &'static str {
    if l == Locale::EnUs {
        return default_prompt;
    }
    match var_name {
        "PASSWORD" => "編輯器密碼",
        "POSTGRES_PASSWORD" | "MARIADB_ROOT_PASSWORD" => "密碼",
        _ => default_prompt,
    }
}

/// Localized quick-pick tile title.
pub fn quick_pick_caption(l: Locale, id: &str, fallback: &'static str) -> &'static str {
    if l == Locale::EnUs {
        return fallback;
    }
    match id {
        "nginx" => "網頁伺服器",
        "python" => "Python",
        "jupyter" => "Jupyter 筆記本",
        "ubuntu" => "Ubuntu 終端",
        _ => fallback,
    }
}

/// Localized compact open-mode badge.
pub fn open_badge(l: Locale, t: &AppTemplate) -> Option<&'static str> {
    match t.open {
        OpenSpec::Browser { .. } => Some(l.pick("Browser", "瀏覽器")),
        OpenSpec::Shell { .. } => Some(l.pick("Terminal", "終端機")),
        OpenSpec::Desktop { .. } => Some(l.pick("Desktop", "桌面")),
        OpenSpec::None => t.connection_hint.map(|_| l.pick("Connection", "連線資訊")),
    }
}

/// Localized relative time formatting for sync timestamps.
pub fn relative_age(l: Locale, secs: u64) -> String {
    if secs < 60 {
        return l.pick("just now", "剛剛").to_owned();
    }
    let mins = secs / 60;
    if mins < 60 {
        return match l {
            Locale::EnUs => format!("{mins}m ago"),
            Locale::ZhTw => format!("{mins} 分鐘前"),
        };
    }
    let hours = mins / 60;
    if hours < 24 {
        return match l {
            Locale::EnUs => format!("{hours}h ago"),
            Locale::ZhTw => format!("{hours} 小時前"),
        };
    }
    let days = hours / 24;
    match l {
        Locale::EnUs => format!("{days}d ago"),
        Locale::ZhTw => format!("{days} 天前"),
    }
}

// ----- container editor --------------------------------------------------------------------------

/// The text of a form problem (see [`ProblemKind`]). English is the engine's own text.
pub fn problem_text(l: Locale, kind: &ProblemKind) -> String {
    if l == Locale::EnUs {
        return kind.english();
    }
    match kind {
        ProblemKind::NameEmpty => "請輸入容器名稱".to_owned(),
        ProblemKind::NameInvalid => "請使用 2 個以上的字母、數字、「_」「-」或「.」，並以字母或數字開頭".to_owned(),
        ProblemKind::NameTaken(name) => format!("已有名為 {name} 的容器"),
        ProblemKind::ImageEmpty => "請輸入映像檔".to_owned(),
        ProblemKind::ImageInvalid => "映像檔名稱無效".to_owned(),
        ProblemKind::EnvNameInvalid => "變數名稱不可為空，也不可包含「=」或空白".to_owned(),
        ProblemKind::EnvNameRepeated(name) => format!("變數 {name} 設定了兩次"),
        ProblemKind::PortContainerRange => "容器連接埠必須介於 1 到 65535 之間".to_owned(),
        ProblemKind::PortHostRange => "主機連接埠必須介於 1 到 65535 之間".to_owned(),
        ProblemKind::PortHostUsedByOther(port) => format!("主機連接埠 {port} 已被其他容器使用"),
        ProblemKind::PortHostRepeated(port) => format!("主機連接埠 {port} 已被另一列使用"),
        ProblemKind::VolumeTargetNotAbsolute => "容器內的路徑必須以 / 開頭".to_owned(),
        ProblemKind::VolumeTargetRepeated(target) => format!("{target} 已經掛載"),
        ProblemKind::VolumeNameInvalid => "磁碟區名稱無效".to_owned(),
        ProblemKind::VolumeHostPathNotAbsolute => "主機路徑必須是絕對路徑（以 / 開頭）".to_owned(),
        ProblemKind::CommandUnclosedQuote => "引號沒有關閉".to_owned(),
        ProblemKind::CommandTrailingBackslash => "文字結尾不可以是反斜線".to_owned(),
    }
}

/// The name of the row or field a problem is about, such as `Environment, row 2`.
pub fn field_label(l: Locale, field: &FormField) -> String {
    match (l, field) {
        (_, FormField::Name) => l.pick("Name", "名稱").to_owned(),
        (_, FormField::Image) => l.pick("Image", "映像檔").to_owned(),
        (_, FormField::Entrypoint) => l.pick("Entrypoint", "進入點").to_owned(),
        (_, FormField::Command) => l.pick("Command", "指令").to_owned(),
        (Locale::EnUs, FormField::Env(row)) => format!("Environment, row {}", row + 1),
        (Locale::ZhTw, FormField::Env(row)) => format!("環境變數第 {} 列", row + 1),
        (Locale::EnUs, FormField::Port(row)) => format!("Ports, row {}", row + 1),
        (Locale::ZhTw, FormField::Port(row)) => format!("連接埠第 {} 列", row + 1),
        (Locale::EnUs, FormField::Volume(row)) => format!("Volumes, row {}", row + 1),
        (Locale::ZhTw, FormField::Volume(row)) => format!("磁碟區第 {} 列", row + 1),
    }
}

/// The name of a restart policy choice.
pub fn restart_label(l: Locale, choice: RestartChoice) -> &'static str {
    match choice {
        RestartChoice::No => l.pick("No", "否"),
        RestartChoice::UnlessStopped => l.pick("Unless stopped", "除非手動停止"),
        RestartChoice::Always => l.pick("Always", "總是"),
        RestartChoice::OnFailure => l.pick("On failure", "失敗時"),
    }
}

/// One change of the confirm step. English is the engine's own line (see [`DiffItem::english`]).
pub fn diff_text(l: Locale, item: &DiffItem) -> String {
    if l == Locale::EnUs {
        return item.english();
    }
    match item {
        DiffItem::Name { from, to } => format!("名稱：{from} → {to}"),
        DiffItem::Image { from, to } => format!("映像檔：{from} → {to}"),
        DiffItem::Environment { added, removed, changed } => {
            let parts: Vec<String> = added
                .iter()
                .map(|n| format!("+{n}"))
                .chain(removed.iter().map(|n| format!("-{n}")))
                .chain(changed.iter().map(|n| format!("~{n}")))
                .collect();
            format!("環境變數：{}", parts.join("、"))
        }
        DiffItem::Command { field, change } => {
            let label = match field {
                CommandField::Entrypoint => "進入點",
                CommandField::Command => "指令",
            };
            let what = match change {
                CommandChange::Overridden => "已覆寫",
                CommandChange::BackToImageDefault => "已恢復為映像檔的預設值",
                CommandChange::Changed => "已變更",
            };
            format!("{label}：{what}")
        }
        DiffItem::PortAdded(port) => format!("已新增連接埠 {}", port_text_zh(port)),
        DiffItem::PortRemoved(port) => format!("已移除連接埠 {}", port_text_zh(port)),
        DiffItem::VolumeAdded(volume) => format!("已新增{}", volume_text_zh(volume)),
        DiffItem::VolumeRemoved(volume) => format!("已移除{}", volume_text_zh(volume)),
        DiffItem::Tty { from, to } => format!("終端機 (TTY)：{} → {}", yes_no_zh(*from), yes_no_zh(*to)),
        DiffItem::OpenStdin { from, to } => format!("保持標準輸入開啟：{} → {}", yes_no_zh(*from), yes_no_zh(*to)),
        DiffItem::Restart { from, to } => {
            format!("重新啟動原則：{} → {}", restart_label(l, *from), restart_label(l, *to))
        }
        DiffItem::Privileged { from, to } => format!("特權模式：{} → {}", yes_no_zh(*from), yes_no_zh(*to)),
        DiffItem::Network { from, to } => format!("網路：{from} → {to}"),
        DiffItem::LabelAdded(key) => format!("已新增標籤 {key}"),
        DiffItem::LabelRemoved(key) => format!("已移除標籤 {key}"),
        DiffItem::SharedMemory { from, to } => format!("共享記憶體：{} → {}", shm_text_zh(*from), shm_text_zh(*to)),
    }
}

fn port_text_zh(port: &PortRow) -> String {
    let host = port.host.map_or_else(|| "隨機".to_owned(), |h| h.to_string());
    let proto = if port.proto == Proto::Udp { "/udp" } else { "" };
    let address = if port.host_ip.is_empty() || port.host_ip == "0.0.0.0" {
        String::new()
    } else {
        format!("，綁定 {}", port.host_ip)
    };
    format!("{host} → {}{proto}{address}", port.container)
}

fn volume_text_zh(volume: &VolumeRow) -> String {
    let kind = if is_config_bind(volume) {
        "設定檔"
    } else {
        match volume.kind {
            VolumeKind::Named => "具名磁碟區",
            VolumeKind::Bind => "綁定掛載",
        }
    };
    let read_only = if volume.read_only { "（唯讀）" } else { "" };
    format!("{kind} {} → {}{read_only}", volume.source, volume.target)
}

fn yes_no_zh(flag: bool) -> &'static str {
    if flag { "是" } else { "否" }
}

fn shm_text_zh(bytes: Option<u64>) -> String {
    match bytes {
        None => "預設".to_owned(),
        Some(b) if b % (1 << 30) == 0 => format!("{} GiB", b >> 30),
        Some(b) if b % (1 << 20) == 0 => format!("{} MiB", b >> 20),
        Some(b) => format!("{b} 位元組"),
    }
}

/// The warning before a recreate: what the user would lose.
pub fn loss_warning_text(l: Locale, warning: &LossWarning) -> String {
    match warning {
        LossWarning::ChangedFiles { count } => changed_files_text(l, *count),
        LossWarning::ChangedFilesKept { count } => changed_files_kept_text(l, *count),
        LossWarning::AnonymousVolumes { paths } => anonymous_volumes_text(l, paths),
        LossWarning::ChangedFilesAndAnonymousVolumes { count, paths } => {
            format!("{} {}", changed_files_text(l, *count), anonymous_volumes_text(l, paths))
        }
        LossWarning::KeptFilesAndAnonymousVolumes { count, paths } => {
            format!("{} {}", changed_files_kept_text(l, *count), anonymous_volumes_text(l, paths))
        }
    }
}

fn changed_files_text(l: Locale, count: usize) -> String {
    match l {
        Locale::EnUs if count == 1 => "1 file changed inside this container will be lost.".to_owned(),
        Locale::EnUs => format!("{count} files changed inside this container will be lost."),
        Locale::ZhTw => format!("容器內有 {count} 個檔案被變更，這些變更將會遺失。"),
    }
}

/// The note when "keep my changes" is on: the changed files go into the new image, so nothing is lost.
fn changed_files_kept_text(l: Locale, count: usize) -> String {
    match l {
        Locale::EnUs if count == 1 => "1 file changed inside this container is kept in a new image.".to_owned(),
        Locale::EnUs => format!("{count} files changed inside this container are kept in a new image."),
        Locale::ZhTw => format!("容器內有 {count} 個被變更的檔案，會保留在新的映像檔中。"),
    }
}

fn anonymous_volumes_text(l: Locale, paths: &[String]) -> String {
    let list = paths.join(", ");
    match l {
        Locale::EnUs => format!(
            "The data in these anonymous volumes stays with the old container and is not attached to the new one: {list}."
        ),
        Locale::ZhTw => format!("這些匿名磁碟區的資料會留在舊容器，不會接到新容器：{list}。"),
    }
}

// ----- the dock's own strings: the settings popover, the link notices and the gallery ----------

/// The labels and notices of the dock's own screens. Each has an en-US and a zh-TW text in [`dock_label`]. The
/// Windows manager does not show them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockLabel {
    /// The settings button and its popover's heading.
    Settings,
    /// The scale heading in the popover.
    Scale,
    /// The theme heading in the popover.
    Theme,
    ThemeDark,
    ThemeLight,
    /// The F11 hint in the popover.
    FullscreenHint,
    /// A link cannot be opened: no Firefox app is running in the engine.
    NoBrowser,
    /// The button under the notice that opens the Run dialog on the Firefox app.
    OpenFirefoxApp,
    /// The engine does not answer. Shown by the gallery and by a link that needs it.
    EngineNotAnswering,
    /// The sound button's tooltip and the popover's heading (phase 5a).
    Sound,
    /// The mute switch, when the sound is on, and the same switch when it is muted.
    Mute,
    Unmute,
    /// The volume heading in the sound popover.
    Volume,
    /// The notice before a sound read or change error: the desktop did not answer.
    SoundFailed,
    /// The sound popover while the desktop's state has not been read yet.
    SoundReading,
    /// The top bar's button that opens the Desktop popover (open windows and a picture of the desktop).
    DesktopButton,
    /// The heading of the window list in the Desktop popover.
    DesktopWindows,
    /// The list is empty: the desktop has no windows open.
    DesktopNoWindows,
    /// The first read of the desktop is still running.
    DesktopLoading,
    /// The heading of the desktop picture.
    DesktopPicture,
    /// The picture came back but could not be decoded.
    DesktopPictureBad,
    /// The small note under the popover: how often it refreshes.
    DesktopRefreshHint,
}

impl DockLabel {
    /// Every label, for the completeness test.
    pub const ALL: &'static [DockLabel] = &[
        DockLabel::Settings,
        DockLabel::Scale,
        DockLabel::Theme,
        DockLabel::ThemeDark,
        DockLabel::ThemeLight,
        DockLabel::FullscreenHint,
        DockLabel::NoBrowser,
        DockLabel::OpenFirefoxApp,
        DockLabel::EngineNotAnswering,
        DockLabel::Sound,
        DockLabel::Mute,
        DockLabel::Unmute,
        DockLabel::Volume,
        DockLabel::SoundReading,
        DockLabel::SoundFailed,
        DockLabel::DesktopButton,
        DockLabel::DesktopWindows,
        DockLabel::DesktopNoWindows,
        DockLabel::DesktopLoading,
        DockLabel::DesktopPicture,
        DockLabel::DesktopPictureBad,
        DockLabel::DesktopRefreshHint,
    ];
}

/// The text of a [`DockLabel`] in `l`.
pub fn dock_label(l: Locale, label: DockLabel) -> &'static str {
    match label {
        DockLabel::Settings => l.pick("Settings", "設定"),
        DockLabel::Scale => l.pick("Scale", "縮放"),
        DockLabel::Theme => l.pick("Theme", "佈景主題"),
        DockLabel::ThemeDark => l.pick("Dark", "深色"),
        DockLabel::ThemeLight => l.pick("Light", "淺色"),
        DockLabel::FullscreenHint => {
            l.pick("Press F11 to switch between fullscreen and a window.", "按 F11 可在全螢幕與視窗之間切換。")
        }
        DockLabel::NoBrowser => l.pick(
            "Firefox is not running, so the link cannot be opened. Start Firefox first, then open the link again.",
            "Firefox 未在執行，無法開啟連結。請先啟動 Firefox，再重新開啟連結。",
        ),
        DockLabel::OpenFirefoxApp => l.pick("Open the Firefox app", "開啟 Firefox 應用程式"),
        DockLabel::EngineNotAnswering => {
            l.pick("The engine is not answering. Try again in a moment.", "引擎尚未回應，請稍後再試。")
        }
        DockLabel::Sound => l.pick("Sound", "聲音"),
        DockLabel::Mute => l.pick("Mute", "靜音"),
        DockLabel::Unmute => l.pick("Unmute", "取消靜音"),
        DockLabel::Volume => l.pick("Volume", "音量"),
        DockLabel::SoundReading => l.pick("Reading the desktop's sound…", "正在讀取桌面的聲音…"),
        DockLabel::SoundFailed => l.pick("The desktop sound did not respond:", "桌面聲音沒有回應："),
        DockLabel::DesktopButton => l.pick("Desktop", "桌面"),
        DockLabel::DesktopWindows => l.pick("Open windows", "開啟的視窗"),
        DockLabel::DesktopNoWindows => l.pick("No windows are open.", "沒有開啟的視窗。"),
        DockLabel::DesktopLoading => l.pick("Reading the desktop…", "正在讀取桌面…"),
        DockLabel::DesktopPicture => l.pick("The desktop now", "目前的桌面"),
        DockLabel::DesktopPictureBad => l.pick("The picture of the desktop could not be read.", "無法讀取桌面畫面。"),
        DockLabel::DesktopRefreshHint => {
            l.pick("Refreshes every 3 seconds while this is open.", "開啟時每 3 秒更新一次。")
        }
    }
}

/// A UI scale choice as its label, such as `125%`. Digits are the same in both languages.
pub fn scale_choice_text(percent: u32) -> String {
    format!("{percent}%")
}

/// The notice when the dock's settings could not be written. `path` is the settings file.
pub fn settings_save_failed_text(l: Locale, path: &str, error: &str) -> String {
    match l {
        Locale::EnUs => format!("Could not save the settings to {path}: {error}"),
        Locale::ZhTw => format!("無法將設定儲存至 {path}：{error}"),
    }
}

/// The notice when the dock's settings file exists but could not be read. The dock uses its defaults.
pub fn settings_read_failed_text(l: Locale, path: &str, error: &str) -> String {
    match l {
        Locale::EnUs => format!("Could not read the settings from {path}, so the defaults are used: {error}"),
        Locale::ZhTw => format!("無法讀取 {path} 的設定，將使用預設值：{error}"),
    }
}

/// The notice after a link was handed to Firefox. `url` is the link as it was opened.
pub fn opened_link_text(l: Locale, url: &str) -> String {
    match l {
        Locale::EnUs => format!("Opened {url} in Firefox."),
        Locale::ZhTw => format!("已在 Firefox 開啟 {url}。"),
    }
}

/// The notice when the exec that starts Firefox failed. `error` is the engine's text.
pub fn link_failed_text(l: Locale, error: &str) -> String {
    match l {
        Locale::EnUs => format!("Could not open the link in Firefox: {error}"),
        Locale::ZhTw => format!("無法在 Firefox 開啟連結：{error}"),
    }
}

/// Why a link is refused, in words the user can act on.
pub fn link_problem_text(l: Locale, problem: dockerkit::open_link::LinkProblem) -> &'static str {
    use dockerkit::open_link::LinkProblem;
    match problem {
        LinkProblem::Empty => l.pick("There is no link to open.", "沒有可開啟的連結。"),
        LinkProblem::TooLong => l.pick("The link is too long to open.", "連結太長，無法開啟。"),
        LinkProblem::NotWebLink => {
            l.pick("Only web links (http:// or https://) can be opened.", "只能開啟網頁連結（http:// 或 https://）。")
        }
        LinkProblem::HasSpace => l.pick("The link must not contain spaces.", "連結不可包含空白字元。"),
    }
}

/// The gallery's line when the engine does not answer. Inside the dock the engine is what runs the dock, so
/// "Docker is stopped" would be wrong there; the Windows manager keeps its own wording.
pub fn gallery_stopped_text(l: Locale, inside_engine: bool) -> &'static str {
    if inside_engine {
        dock_label(l, DockLabel::EngineNotAnswering)
    } else {
        l.pick(
            "Docker is stopped. Running an app starts it automatically.",
            "Docker 目前已停止，執行容器時將會自動啟動。",
        )
    }
}

/// The name of a recreate step, as the window lists it.
pub fn recreate_step_label(l: Locale, step: RecreateStep) -> &'static str {
    match step {
        RecreateStep::Committing => l.pick("Committing the container to an image", "正在將容器提交為映像檔"),
        RecreateStep::Stopping => l.pick("Stopping the container", "正在停止容器"),
        RecreateStep::Renaming => l.pick("Setting the old container aside", "正在將舊容器改名備用"),
        RecreateStep::Creating => l.pick("Creating the new container", "正在建立新容器"),
        RecreateStep::Starting => l.pick("Starting the new container", "正在啟動新容器"),
        RecreateStep::WaitingRunning => l.pick("Waiting for the new container to run", "等待新容器執行"),
        RecreateStep::RemovingOld => l.pick("Removing the old container", "正在移除舊容器"),
        RecreateStep::RollingBack => l.pick("Putting the old container back", "正在還原舊容器"),
        RecreateStep::Done => l.pick("Done", "完成"),
    }
}

// ----- file editor -------------------------------------------------------------------------------

/// The text of a file error. The engine's own message passes through unchanged, because it is the engine's.
pub fn file_error_text(l: Locale, error: &FileError) -> String {
    match error {
        FileError::Path(problem) => path_problem_text(l, problem),
        FileError::NotFound => l.pick("The file does not exist.", "檔案不存在。").to_owned(),
        FileError::IsDirectory => l.pick("This is a folder, not a file.", "這是資料夾，不是檔案。").to_owned(),
        FileError::IsSymlink { target } => match l {
            Locale::EnUs => format!("This is a link to {target}."),
            Locale::ZhTw => format!("這是連結，指向 {target}。"),
        },
        FileError::NotDirectory => l.pick("This is a file, not a folder.", "這是檔案，不是資料夾。").to_owned(),
        FileError::AlreadyExists => l.pick("A file with this name already exists.", "已有同名檔案。").to_owned(),
        FileError::ParentMissing => l
            .pick(
                "The folder does not exist. Start the container so it can be made.",
                "資料夾不存在。請啟動容器後再試。",
            )
            .to_owned(),
        FileError::ParentNotDirectory => {
            l.pick("A part of the path is a file, not a folder.", "路徑中有一段是檔案，不是資料夾。").to_owned()
        }
        FileError::TooLarge { size, max } => match l {
            Locale::EnUs => format!(
                "The file is {} and the editor opens files up to {}.",
                human_size(*size),
                human_size(*max)
            ),
            Locale::ZhTw => format!("檔案大小為 {}，編輯器最多開啟 {}。", human_size(*size), human_size(*max)),
        },
        FileError::NotUtf8 => {
            l.pick("The file is not UTF-8 text, so it cannot be edited here.", "檔案不是 UTF-8 文字，無法在此編輯。")
                .to_owned()
        }
        FileError::Binary => l.pick("The file is binary, so it cannot be edited here.", "這是二進位檔，無法在此編輯。").to_owned(),
        FileError::NotRunning => l.pick("Start the container first.", "請先啟動容器。").to_owned(),
        FileError::TooManySymlinks => l.pick("There are too many links to follow.", "連結層數過多，無法追蹤。").to_owned(),
        FileError::NameTooLong => l.pick("The file name is longer than 100 bytes.", "檔名超過 100 位元組。").to_owned(),
        FileError::BadContainerName => l
            .pick(
                "This container's name cannot name a folder under /srv/myvm.",
                "此容器名稱無法作為 /srv/myvm 下的資料夾名稱。",
            )
            .to_owned(),
        FileError::Archive(error) => match l {
            Locale::EnUs => format!("The engine sent an archive that could not be read: {error}"),
            Locale::ZhTw => format!("引擎傳回無法讀取的封存檔：{error}"),
        },
        FileError::Engine(message) => message.clone(),
    }
}

/// Why a path cannot be used.
pub fn path_problem_text(l: Locale, problem: &PathProblem) -> String {
    let text: &'static str = match problem {
        PathProblem::Empty => l.pick("Enter a path.", "請輸入路徑。"),
        PathProblem::NotAbsolute => l.pick("The path must start with /.", "路徑必須以 / 開頭。"),
        PathProblem::ParentRef => l.pick("A file to save cannot have .. in its path.", "要儲存的檔案路徑不可包含 ..。"),
        PathProblem::Nul => l.pick("The path contains a NUL character.", "路徑含有 NUL 字元。"),
        PathProblem::Backslash => l.pick("Container paths use /, not \\.", "容器路徑請使用 /，不要用反斜線。"),
        PathProblem::DriveLetter => l.pick("A Windows drive letter is not a container path.", "Windows 磁碟機代號不是容器路徑。"),
        PathProblem::TrailingSlash => l.pick("That names a folder, not a file.", "這是資料夾，不是檔案。"),
        PathProblem::Root => l.pick("The root folder is not a file.", "根目錄不是檔案。"),
        PathProblem::OutsideSrvMyvm => l.pick("A config file must be under /srv/myvm.", "設定檔必須位於 /srv/myvm 之下。"),
    };
    text.to_owned()
}

/// The text of a refused edit or load (see [`dockerkit::files::ProblemKind`]).
pub fn file_problem_text(l: Locale, kind: FileProblemKind) -> String {
    let text: &'static str = match kind {
        FileProblemKind::Unsaved => l.pick("There are unsaved changes.", "有尚未儲存的變更。"),
        FileProblemKind::Busy => l.pick("Wait for the running operation to finish.", "請等候目前的作業完成。"),
        FileProblemKind::NotEditing => l.pick("No file is open.", "沒有開啟的檔案。"),
        FileProblemKind::NoRequest => l.pick("That result was not expected, so nothing changed.", "收到非預期的結果，未做任何變更。"),
    };
    text.to_owned()
}

/// Why the editor refused to open a path.
pub fn open_error_text(l: Locale, error: &OpenError) -> String {
    match error {
        OpenError::Unsaved => file_problem_text(l, FileProblemKind::Unsaved),
        OpenError::Busy => file_problem_text(l, FileProblemKind::Busy),
        OpenError::NothingOpen => file_problem_text(l, FileProblemKind::NotEditing),
        OpenError::Path(problem) => path_problem_text(l, problem),
    }
}

/// Why "Keep as config file" is not available.
pub fn config_block_text(l: Locale, block: &ConfigBlock) -> &'static str {
    match block {
        ConfigBlock::NotRead => l.pick("The container is still being read.", "正在讀取容器。"),
        ConfigBlock::NoFile => l.pick("Open a text file first.", "請先開啟文字檔。"),
        ConfigBlock::NewDocument => l.pick("Save the new file first.", "請先儲存新檔案。"),
        ConfigBlock::Unsaved => l.pick("Save your changes first. The copy is of the saved file.", "請先儲存變更，複製的是已儲存的檔案。"),
        ConfigBlock::InVolume => {
            l.pick("This file is in a named volume, which a recreate keeps. No copy is needed.", "此檔案位於具名磁碟區，重建容器時會保留，無需複製。")
        }
        ConfigBlock::AlreadyInSrv => l.pick("This file is already a config file in /srv/myvm.", "此檔案已是 /srv/myvm 中的設定檔。"),
        ConfigBlock::DockStopped => {
            l.pick("Start the dock container first, so the file can be copied into /srv/myvm.", "請先啟動 dock 容器，才能將檔案複製到 /srv/myvm。")
        }
        ConfigBlock::DockWithoutSrvMount => {
            l.pick("The dock does not mount /srv/myvm yet. Start the dock again to add the mount.", "dock 尚未掛載 /srv/myvm，請重新啟動 dock 以加入掛載。")
        }
        ConfigBlock::BadContainerName => {
            l.pick("This container's name cannot be a folder name under /srv/myvm.", "此容器名稱無法作為 /srv/myvm 下的資料夾名稱。")
        }
        ConfigBlock::Busy => l.pick("Wait for the running operation to finish.", "請等候目前的作業完成。"),
    }
}

/// Why a name for a config file is refused.
pub fn config_path_problem_text(l: Locale, problem: &ConfigPathProblem) -> String {
    match problem {
        ConfigPathProblem::Path(problem) => path_problem_text(l, problem),
        ConfigPathProblem::Taken => {
            l.pick("Another container already uses this file. Choose another name.", "其他容器已在使用此檔案，請改用其他名稱。").to_owned()
        }
    }
}

/// The badge for where the open file is kept: a volume, a bind, or the container's own layer, which a recreate loses.
pub fn persistence_label(l: Locale, persistence: &Persistence) -> String {
    match (l, persistence) {
        (Locale::EnUs, Persistence::Volume { name, .. }) => format!("Volume {name}"),
        (Locale::ZhTw, Persistence::Volume { name, .. }) => format!("磁碟區 {name}"),
        (Locale::EnUs, Persistence::Bind { source, read_only, .. }) => {
            format!("Bind {source}{}", if *read_only { " (read-only)" } else { "" })
        }
        (Locale::ZhTw, Persistence::Bind { source, read_only, .. }) => {
            format!("綁定 {source}{}", if *read_only { "（唯讀）" } else { "" })
        }
        (Locale::EnUs, Persistence::Layer) => {
            "Container layer: lost when the container is recreated, unless you commit it or keep the file in /srv/myvm"
                .to_owned()
        }
        (Locale::ZhTw, Persistence::Layer) => "容器內部層：重建容器時會遺失，除非提交容器或將檔案保存在 /srv/myvm".to_owned(),
    }
}

/// The line after a save: saved, saved and restarted, or saved with the restart failed.
pub fn save_status_text(l: Locale, status: &SaveStatus) -> String {
    match status {
        SaveStatus::Saved => l.pick("Saved.", "已儲存。").to_owned(),
        SaveStatus::Restarted => l.pick("Saved. The container was restarted.", "已儲存，容器已重新啟動。").to_owned(),
        SaveStatus::RestartFailed(message) => match l {
            Locale::EnUs => format!("Saved, but the restart failed: {message}"),
            Locale::ZhTw => format!("已儲存，但重新啟動失敗：{message}"),
        },
    }
}

/// The status line of the text: the line count, the encoding, the line ending and the size.
pub fn file_stats_text(l: Locale, stats: TextStats) -> String {
    let ending = match stats.line_ending {
        dockerkit::files::LineEnding::Lf => "LF",
        dockerkit::files::LineEnding::Crlf => "CRLF",
    };
    let size = human_size(stats.bytes as u64);
    match l {
        Locale::EnUs => format!("{} lines · UTF-8 · {ending} · {size}", stats.lines),
        Locale::ZhTw => format!("{} 行 · UTF-8 · {ending} · {size}", stats.lines),
    }
}

/// The label of a place in the places list.
pub fn place_label(l: Locale, place: &Place) -> String {
    match &place.kind {
        PlaceKind::Volume { name } => match l {
            Locale::EnUs => format!("Volume {name}"),
            Locale::ZhTw => format!("磁碟區 {name}"),
        },
        PlaceKind::Bind { source } => match l {
            Locale::EnUs => format!("Bind {source}"),
            Locale::ZhTw => format!("綁定 {source}"),
        },
        PlaceKind::WorkingDir => l.pick("Working directory", "工作目錄").to_owned(),
        PlaceKind::Etc => l.pick("System config (/etc)", "系統設定 (/etc)").to_owned(),
        PlaceKind::Root => l.pick("Root (/)", "根目錄 (/)").to_owned(),
    }
}

/// The hint on the review screen when the change adds a config file from `/srv/myvm`.
pub fn config_bind_hint(l: Locale) -> &'static str {
    l.pick(
        "The file now lives in /srv/myvm on the engine; edit it in the file editor, restart the container to apply",
        "此檔案現在位於引擎上的 /srv/myvm；請在檔案編輯器中編輯，並重新啟動容器以套用",
    )
}

/// The first lines of the "Keep as config file" dialog: what the copy does.
pub fn config_copy_intro(l: Locale) -> &'static str {
    l.pick(
        "Copies this file to /srv/myvm on the engine. The container editor then opens with a bind mount that puts the copy at the same path; review and apply it there.",
        "會把此檔案複製到引擎上的 /srv/myvm。接著會開啟容器編輯視窗，加入一個綁定掛載，讓容器內的同一路徑使用這份副本；請在該視窗檢視並套用。",
    )
}

/// The file editor's note when the file is on a read-only mount.
pub fn file_read_only_text(l: Locale) -> &'static str {
    l.pick(
        "This mount is read-only. The file can be read but not changed.",
        "此掛載為唯讀，檔案可以讀取但無法變更。",
    )
}

// ----- images: packages, commit, Dockerfile builds (slice C2) ------------------------------------

/// The text of a package problem. The engine's text passes through unchanged.
pub fn pkg_error_text(l: Locale, error: &PkgError) -> String {
    match error {
        PkgError::NotRunning => l
            .pick("The container is not running. Start it to install packages.", "容器未在執行，請先啟動後再安裝套件。")
            .to_owned(),
        PkgError::NoManager => l
            .pick(
                "No package manager (apk, apt-get, dnf, yum or zypper) was found in this container.",
                "此容器中找不到套件管理程式（apk、apt-get、dnf、yum 或 zypper）。",
            )
            .to_owned(),
        PkgError::BadName(name) => match l {
            Locale::EnUs => format!("\"{name}\" is not a valid package name."),
            Locale::ZhTw => format!("「{name}」不是有效的套件名稱。"),
        },
        PkgError::NoPackages => l.pick("Type the names of the packages to install.", "請輸入要安裝的套件名稱。").to_owned(),
        PkgError::NotReady => l.pick("The package manager is not known yet.", "尚未確認套件管理程式。").to_owned(),
        PkgError::StepFailed { step_index, exit_code } => match l {
            Locale::EnUs => format!("Step {} failed with exit code {exit_code}.", step_index + 1),
            Locale::ZhTw => format!("第 {} 步失敗，結束代碼 {exit_code}。", step_index + 1),
        },
        PkgError::Cancelled => l
            .pick(
                "Cancelled. The output stopped, but the command may still finish in the container.",
                "已取消。輸出已停止，但指令可能仍在容器中完成。",
            )
            .to_owned(),
        PkgError::Engine(text) => text.clone(),
    }
}

/// What step `index` of an install with `manager` does (apt refreshes its index first).
pub fn install_step_name(l: Locale, manager: Option<Manager>, index: usize) -> &'static str {
    match (manager, index) {
        (Some(Manager::AptGet), 0) => l.pick("Refreshing the package index", "正在更新套件索引"),
        _ => l.pick("Installing the packages", "正在安裝套件"),
    }
}

/// A failed install step with its name: "Installing the packages failed with exit code 100."
pub fn install_step_failed_text(l: Locale, manager: Option<Manager>, step_index: usize, exit_code: i64) -> String {
    let name = install_step_name(l, manager, step_index);
    match l {
        Locale::EnUs => format!("{name} failed with exit code {exit_code}."),
        Locale::ZhTw => format!("{name}失敗，結束代碼 {exit_code}。"),
    }
}

/// The note under the package box: what an install changes, and that it is lost on recreate.
pub fn install_persist_note(l: Locale) -> &'static str {
    l.pick(
        "Installed packages live in the container's own layer: recreating the container loses them unless you commit them first.",
        "安裝的套件存放在容器自己的層中：重建容器會遺失它們，除非先提交為映像檔。",
    )
}

/// The note by the Cancel button: cancelling closes the output only.
pub fn install_cancel_note(l: Locale) -> &'static str {
    l.pick(
        "Cancelling stops the output. The command may still finish in the container.",
        "取消只會停止輸出，指令仍可能在容器中完成。",
    )
}

/// The status line after a successful install.
pub fn install_done_text(l: Locale, steps: usize) -> String {
    match l {
        Locale::EnUs => format!("Installed. {steps} step ran."),
        Locale::ZhTw => format!("安裝完成（已執行 {steps} 個步驟）。"),
    }
}

/// The name of a commit field, for its label and its problem.
pub fn commit_field_label(l: Locale, field: CommitField) -> &'static str {
    match field {
        CommitField::Repo => l.pick("Repository", "儲存庫"),
        CommitField::Tag => l.pick("Tag", "標籤"),
        CommitField::Comment => l.pick("Comment", "註解"),
        CommitField::Author => l.pick("Author", "作者"),
    }
}

/// What is wrong with a commit field. [`CommitProblem::TagExists`] is a warning: the commit still goes ahead.
pub fn commit_problem_text(l: Locale, problem: CommitProblem) -> &'static str {
    match problem {
        CommitProblem::RepoRequired => l.pick("Enter a repository, such as myvm/app.", "請輸入儲存庫，例如 myvm/app。"),
        CommitProblem::RepoInvalid => l.pick(
            "Use lowercase letters and digits, joined by single . _ or -, with / between the parts.",
            "請使用小寫字母與數字，各段之間以單一的 . _ 或 - 連接，段與段之間以 / 分隔。",
        ),
        CommitProblem::TagRequired => l.pick("Enter a tag, such as latest.", "請輸入標籤，例如 latest。"),
        CommitProblem::TagInvalid => l.pick(
            "A tag starts with a letter, digit or _, then letters, digits, _ . or -.",
            "標籤開頭須為字母、數字或 _，其後可用字母、數字、_ . 或 -。",
        ),
        CommitProblem::TagExists => l.pick(
            "This tag already exists. The commit moves it to the new image, and the old image loses the tag.",
            "此標籤已存在。提交後標籤會移到新映像檔，舊映像檔將失去此標籤。",
        ),
    }
}

/// The text of a quick-insert instruction problem.
pub fn instruction_problem_text(l: Locale, problem: &InstructionProblem) -> String {
    let text: &'static str = match problem {
        InstructionProblem::Missing => l.pick("Fill in the fields this instruction needs.", "請填寫此指令需要的欄位。"),
        InstructionProblem::BadPort => l.pick("The port must be a number from 1 to 65535.", "連接埠必須是 1 到 65535 之間的數字。"),
        InstructionProblem::BadProto => l.pick("The protocol is tcp or udp.", "通訊協定只能是 tcp 或 udp。"),
        InstructionProblem::Quotes(SplitError::UnclosedQuote) => l.pick("A double quote is not closed.", "雙引號沒有成對。"),
        InstructionProblem::Quotes(SplitError::TrailingBackslash) => {
            l.pick("The text ends with a backslash.", "文字結尾是反斜線。")
        }
        InstructionProblem::Text(InstructionError::BadName) => {
            l.pick("That name has characters that are not allowed.", "名稱含有不允許的字元。")
        }
        InstructionProblem::Text(InstructionError::NotAbsolute) => l.pick("The path must start with /.", "路徑必須以 / 開頭。"),
        InstructionProblem::Text(InstructionError::ControlCharacter) => {
            l.pick("The value cannot hold line breaks or control characters.", "數值不能包含換行或控制字元。")
        }
    };
    text.to_owned()
}

/// A line of the advanced box that is not an instruction a commit accepts.
pub fn change_line_problem_text(l: Locale, problem: &ChangeLineProblem) -> String {
    match problem {
        ChangeLineProblem::UnknownWord { line, word } => match l {
            Locale::EnUs => format!("Line {line}: \"{word}\" is not an instruction a commit accepts."),
            Locale::ZhTw => format!("第 {line} 行：「{word}」不是提交可接受的指令。"),
        },
    }
}

/// The counts above the changes list.
pub fn changes_counts_text(l: Locale, summary: ChangeSummary) -> String {
    match l {
        Locale::EnUs => format!(
            "{} added · {} modified · {} deleted",
            summary.added, summary.modified, summary.deleted
        ),
        Locale::ZhTw => format!("新增 {} · 修改 {} · 刪除 {}", summary.added, summary.modified, summary.deleted),
    }
}

/// "N more hidden", under a list that shows only its first entries.
pub fn changes_hidden_text(l: Locale, hidden: usize) -> String {
    match l {
        Locale::EnUs => format!("{hidden} more hidden"),
        Locale::ZhTw => format!("另有 {hidden} 項未顯示"),
    }
}

/// The note above a log that has dropped its oldest lines.
pub fn log_dropped_text(l: Locale, dropped: usize) -> String {
    match l {
        Locale::EnUs => format!("{dropped} earlier lines were dropped from this log."),
        Locale::ZhTw => format!("已省略較早的 {dropped} 行輸出。"),
    }
}

/// The text of a commit's success line.
pub fn commit_done_text(l: Locale, image: &str) -> String {
    match l {
        Locale::EnUs => format!("Image {image} created."),
        Locale::ZhTw => format!("已建立映像檔 {image}。"),
    }
}

/// The line that says a commit's image was kept, after a recreate failed or never started.
pub fn commit_kept_text(l: Locale, image: &str) -> String {
    match l {
        Locale::EnUs => format!("The changes were saved as image {image}."),
        Locale::ZhTw => format!("變更已保存為映像檔 {image}。"),
    }
}

/// The confirm line of "Replace this container".
/// The plan of "keep my changes" on the container editor's confirm step: the image the container is committed as first.
pub fn keep_changes_plan_text(l: Locale, image: &str) -> String {
    match l {
        Locale::EnUs => format!(
            "Keeping these changes: the container is committed as {image} first, and the new container starts from that image."
        ),
        Locale::ZhTw => format!("保留這些變更：會先將容器提交為 {image}，新容器再由該映像檔啟動。"),
    }
}

pub fn replace_confirm_text(l: Locale, image: &str) -> String {
    match l {
        Locale::EnUs => format!(
            "The container is recreated from {image} with the same settings: environment, ports, volumes, command and restart policy. Its files come from the image, so the changes made inside it are kept."
        ),
        Locale::ZhTw => format!(
            "容器將以 {image} 重新建立，設定不變：環境變數、連接埠、磁碟區、指令與重新啟動原則都會保留。檔案來自該映像檔，因此容器內的變更會保留。"
        ),
    }
}

/// The line after a replacement failed, saying the image is still there.
pub fn replace_image_kept_text(l: Locale, image: &str) -> String {
    match l {
        Locale::EnUs => format!("The image {image} is kept, so you can try again or run a new container from it."),
        Locale::ZhTw => format!("映像檔 {image} 仍然保留，您可以再試一次，或以它執行新容器。"),
    }
}

/// The text of a build's success line.
pub fn build_done_text(l: Locale, tag: &str) -> String {
    match l {
        Locale::EnUs => format!("Built {tag}."),
        Locale::ZhTw => format!("已建置 {tag}。"),
    }
}

/// The text of a build failure. The engine's text passes through unchanged.
pub fn build_failure_text(l: Locale, failure: &BuildFailure) -> String {
    let text: &'static str = match failure {
        BuildFailure::InvalidTag => {
            l.pick("The tag is not a valid image name. Use repo or repo:tag.", "標籤不是有效的映像檔名稱，請使用 repo 或 repo:tag。")
        }
        BuildFailure::EmptyDockerfile => l.pick("The Dockerfile is empty.", "Dockerfile 是空的。"),
        BuildFailure::Cancelled => {
            l.pick("The build was cancelled. The engine stops the build when the connection closes.", "建置已取消。連線關閉時引擎會停止建置。")
        }
        BuildFailure::NoImageId => l.pick("The build ended without naming an image.", "建置結束，但沒有產生映像檔。"),
        BuildFailure::Engine(message) => return message.clone(),
    };
    text.to_owned()
}

/// The text of a project error. The engine's text passes through unchanged.
pub fn project_error_text(l: Locale, error: &ProjectError) -> String {
    match error {
        ProjectError::InvalidName(name) => match l {
            Locale::EnUs => format!("\"{name}\" is not a valid project name."),
            Locale::ZhTw => format!("「{name}」不是有效的專案名稱。"),
        },
        ProjectError::NotFound => l.pick("The project does not exist.", "專案不存在。").to_owned(),
        ProjectError::Storage(error) => file_error_text(l, error),
        ProjectError::Engine(text) => text.clone(),
    }
}

/// Why the projects cannot be saved, for the note in unsaved mode.
pub fn unsaved_reason_text(l: Locale, reason: &UnsavedReason) -> String {
    match reason {
        UnsavedReason::DockStopped => l
            .pick(
                "The Docker dock is stopped, so projects cannot be saved. The text can still be built.",
                "Docker 工具列未在執行，因此無法保存專案。仍可建置目前的內容。",
            )
            .to_owned(),
        UnsavedReason::Unavailable(error) => match l {
            Locale::EnUs => format!("Projects cannot be read, so they cannot be saved: {}", project_error_text(l, error)),
            Locale::ZhTw => format!("無法讀取專案，因此無法保存：{}", project_error_text(l, error)),
        },
    }
}

/// Why a new project name is refused.
pub fn name_problem_text(l: Locale, problem: &NameProblem) -> &'static str {
    match problem {
        NameProblem::Invalid => l.pick(
            "Start with a lowercase letter or digit, then letters, digits, _ . or - (up to 63).",
            "請以小寫字母或數字開頭，其後可用字母、數字、_ . 或 -（最多 63 字元）。",
        ),
        NameProblem::Taken => l.pick("A project with this name already exists.", "已有同名的專案。"),
    }
}

/// One Dockerfile lint problem, for the list under the editor.
pub fn lint_text(l: Locale, kind: &LintKind) -> String {
    match kind {
        LintKind::NoFrom => l.pick("There is no FROM line, so there is no base image.", "沒有 FROM 行，因此沒有基底映像檔。").to_owned(),
        LintKind::FromNotFirst => l
            .pick("An instruction comes before the first FROM.", "有指令出現在第一個 FROM 之前。")
            .to_owned(),
        LintKind::UnknownInstruction(word) => match l {
            Locale::EnUs => format!("\"{word}\" is not a Dockerfile instruction."),
            Locale::ZhTw => format!("「{word}」不是 Dockerfile 指令。"),
        },
        LintKind::EmptyInstruction(word) => match l {
            Locale::EnUs => format!("{word} has no arguments."),
            Locale::ZhTw => format!("{word} 沒有參數。"),
        },
        LintKind::UnterminatedContinuation => {
            l.pick("A line ends with a backslash, but the file ends first.", "有一行以反斜線結尾，但檔案已經結束。").to_owned()
        }
        LintKind::CopyNeedsContext => l
            .pick(
                "COPY or ADD of a local file will fail: the build sends only this Dockerfile.",
                "COPY 或 ADD 本機檔案會失敗：建置只會傳送這個 Dockerfile。",
            )
            .to_owned(),
    }
}

/// The title of a starter template, by its stable id.
pub fn dockerfile_template_title(l: Locale, id: &str) -> &'static str {
    match id {
        "alpine" => l.pick("Alpine with curl and jq", "Alpine 加上 curl 與 jq"),
        "debian-slim" => l.pick("Debian slim with curl", "Debian slim 加上 curl"),
        "node" => l.pick("Node.js on Alpine", "Alpine 上的 Node.js"),
        "python" => l.pick("Python on Alpine", "Alpine 上的 Python"),
        _ => l.pick("Starter template", "起始範本"),
    }
}

// ----- the Compose window (slice D2) --------------------------------------------------------------

/// The short labels and fixed sentences of the Compose window. Each has an en-US and a zh-TW text in
/// [`compose_label`]; the words the engine prints (service names, states, `compose` output) are not here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeLabel {
    Title,
    Projects,
    NoProjects,
    NewProject,
    ProjectNameHint,
    FileNameHint,
    Template,
    Create,
    Cancel,
    DeleteProject,
    DeleteProjectQuestion,
    DeleteStepsHeading,
    DeleteStepStop,
    DeleteStepFiles,
    DeleteNow,
    Back,
    DiscardQuestion,
    DiscardAndOpen,
    KeepEditing,
    Reading,
    Refresh,
    Files,
    MainFile,
    EnvFile,
    Overrides,
    NoOverrides,
    ActiveHint,
    Active,
    MoveUp,
    MoveDown,
    AddOverride,
    AddEnv,
    DeleteFile,
    DeleteFileQuestion,
    DeleteFileNow,
    Editor,
    Merged,
    Save,
    SaveAll,
    SaveHint,
    Unsaved,
    NothingToEdit,
    MergedHint,
    MergedIdle,
    MergedLoading,
    RunSavedAnyway,
    Up,
    Down,
    Restart,
    Stop,
    Pull,
    Logs,
    CancelRun,
    CancelNote,
    Options,
    OptBuild,
    OptPull,
    OptForce,
    OptOrphans,
    OptionsHint,
    DownQuestion,
    DownVolumes,
    VolumesWarning,
    DownConfirm,
    Log,
    LogEmpty,
    Services,
    ColService,
    ColState,
    ColHealth,
    ColPorts,
    ColImage,
    ServicesEmpty,
    ServicesReading,
    OpenInBrowser,
    Dismiss,
    Close,
    Saved,
    ProjectCreated,
    OverrideAdded,
    EnvAdded,
    FileDeleted,
    DockHintIntro,
    PickProject,
    NeedsEngine,
    OpenWindow,
}

impl ComposeLabel {
    /// Every label, for the completeness test.
    pub const ALL: &'static [ComposeLabel] = &[
        ComposeLabel::Title,
        ComposeLabel::Projects,
        ComposeLabel::NoProjects,
        ComposeLabel::NewProject,
        ComposeLabel::ProjectNameHint,
        ComposeLabel::FileNameHint,
        ComposeLabel::Template,
        ComposeLabel::Create,
        ComposeLabel::Cancel,
        ComposeLabel::DeleteProject,
        ComposeLabel::DeleteProjectQuestion,
        ComposeLabel::DeleteStepsHeading,
        ComposeLabel::DeleteStepStop,
        ComposeLabel::DeleteStepFiles,
        ComposeLabel::DeleteNow,
        ComposeLabel::Back,
        ComposeLabel::DiscardQuestion,
        ComposeLabel::DiscardAndOpen,
        ComposeLabel::KeepEditing,
        ComposeLabel::Reading,
        ComposeLabel::Refresh,
        ComposeLabel::Files,
        ComposeLabel::MainFile,
        ComposeLabel::EnvFile,
        ComposeLabel::Overrides,
        ComposeLabel::NoOverrides,
        ComposeLabel::ActiveHint,
        ComposeLabel::Active,
        ComposeLabel::MoveUp,
        ComposeLabel::MoveDown,
        ComposeLabel::AddOverride,
        ComposeLabel::AddEnv,
        ComposeLabel::DeleteFile,
        ComposeLabel::DeleteFileQuestion,
        ComposeLabel::DeleteFileNow,
        ComposeLabel::Editor,
        ComposeLabel::Merged,
        ComposeLabel::Save,
        ComposeLabel::SaveAll,
        ComposeLabel::SaveHint,
        ComposeLabel::Unsaved,
        ComposeLabel::NothingToEdit,
        ComposeLabel::MergedHint,
        ComposeLabel::MergedIdle,
        ComposeLabel::MergedLoading,
        ComposeLabel::RunSavedAnyway,
        ComposeLabel::Up,
        ComposeLabel::Down,
        ComposeLabel::Restart,
        ComposeLabel::Stop,
        ComposeLabel::Pull,
        ComposeLabel::Logs,
        ComposeLabel::CancelRun,
        ComposeLabel::CancelNote,
        ComposeLabel::Options,
        ComposeLabel::OptBuild,
        ComposeLabel::OptPull,
        ComposeLabel::OptForce,
        ComposeLabel::OptOrphans,
        ComposeLabel::OptionsHint,
        ComposeLabel::DownQuestion,
        ComposeLabel::DownVolumes,
        ComposeLabel::VolumesWarning,
        ComposeLabel::DownConfirm,
        ComposeLabel::Log,
        ComposeLabel::LogEmpty,
        ComposeLabel::Services,
        ComposeLabel::ColService,
        ComposeLabel::ColState,
        ComposeLabel::ColHealth,
        ComposeLabel::ColPorts,
        ComposeLabel::ColImage,
        ComposeLabel::ServicesEmpty,
        ComposeLabel::ServicesReading,
        ComposeLabel::OpenInBrowser,
        ComposeLabel::Dismiss,
        ComposeLabel::Close,
        ComposeLabel::Saved,
        ComposeLabel::ProjectCreated,
        ComposeLabel::OverrideAdded,
        ComposeLabel::EnvAdded,
        ComposeLabel::FileDeleted,
        ComposeLabel::DockHintIntro,
        ComposeLabel::PickProject,
        ComposeLabel::NeedsEngine,
        ComposeLabel::OpenWindow,
    ];
}

/// The text of a Compose label.
pub fn compose_label(l: Locale, label: ComposeLabel) -> &'static str {
    use ComposeLabel as C;
    let (en, zh) = match label {
        C::Title => ("Docker Compose", "Docker Compose"),
        C::Projects => ("Projects", "專案"),
        C::NoProjects => ("No projects yet. Use New project to make one.", "尚無專案。請使用「新增專案」建立。"),
        C::NewProject => ("New project…", "新增專案…"),
        C::ProjectNameHint => ("project name", "專案名稱"),
        C::FileNameHint => ("file name, for example web.yaml", "檔案名稱，例如 web.yaml"),
        C::Template => ("Template", "範本"),
        C::Create => ("Create", "建立"),
        C::Cancel => ("Cancel", "取消"),
        C::DeleteProject => ("Delete project…", "刪除專案…"),
        C::DeleteProjectQuestion => ("Delete this project and its files?", "要刪除此專案及其檔案嗎？"),
        C::DeleteStepsHeading => ("The delete runs these steps in order:", "刪除會依序執行以下步驟："),
        C::DeleteStepStop => (
            "Stop and remove the containers (compose down; volumes are kept).",
            "停止並移除容器（compose down；保留磁碟區）。",
        ),
        C::DeleteStepFiles => ("Delete the project folder and its files.", "刪除專案資料夾及其檔案。"),
        C::DeleteNow => ("Delete now", "立即刪除"),
        C::Back => ("Back", "返回"),
        C::DiscardQuestion => ("Discard the unsaved changes?", "捨棄尚未儲存的變更？"),
        C::DiscardAndOpen => ("Discard and open", "捨棄並開啟"),
        C::KeepEditing => ("Keep editing", "繼續編輯"),
        C::Reading => ("Reading…", "讀取中…"),
        C::Refresh => ("Refresh", "重新整理"),
        C::Files => ("Files", "檔案"),
        C::MainFile => ("Main file", "主檔"),
        C::EnvFile => ("Environment file", "環境檔"),
        C::Overrides => ("Override files", "覆寫檔"),
        C::NoOverrides => ("No override files yet.", "尚無覆寫檔。"),
        C::ActiveHint => (
            "Checked overrides apply after the main file, in the order listed. Changes to the list save as you make them.",
            "勾選的覆寫檔會依清單順序套用於主檔之後。清單的變更會隨即儲存。",
        ),
        C::Active => ("Active", "啟用"),
        C::MoveUp => ("Move up", "上移"),
        C::MoveDown => ("Move down", "下移"),
        C::AddOverride => ("Add override file…", "新增覆寫檔…"),
        C::AddEnv => ("Add .env", "新增 .env"),
        C::DeleteFile => ("Delete file…", "刪除檔案…"),
        C::DeleteFileQuestion => ("Delete this file?", "要刪除此檔案嗎？"),
        C::DeleteFileNow => ("Delete", "刪除"),
        C::Editor => ("Editor", "編輯器"),
        C::Merged => ("Merged result", "合併結果"),
        C::Save => ("Save", "儲存"),
        C::SaveAll => ("Save all", "全部儲存"),
        C::SaveHint => ("Ctrl+S saves the file while the editor has focus.", "編輯器有焦點時，Ctrl+S 可儲存檔案。"),
        C::Unsaved => ("unsaved", "未儲存"),
        C::NothingToEdit => ("Choose a project to edit its files.", "請選擇要編輯檔案的專案。"),
        C::MergedHint => (
            "What Compose runs: the main file and the active overrides, with the variables filled in. Read only.",
            "Compose 會執行的內容：主檔與啟用的覆寫檔，並已代入變數。唯讀。",
        ),
        C::MergedIdle => ("Press Refresh to read the merged result.", "按「重新整理」讀取合併結果。"),
        C::MergedLoading => ("Reading the merged result…", "正在讀取合併結果…"),
        C::RunSavedAnyway => ("Run the saved files anyway", "仍以已儲存的檔案執行"),
        C::Up => ("Up", "啟動"),
        C::Down => ("Down", "關閉"),
        C::Restart => ("Restart", "重新啟動"),
        C::Stop => ("Stop", "停止"),
        C::Pull => ("Pull", "拉取"),
        C::Logs => ("Logs", "紀錄"),
        C::CancelRun => ("Cancel run", "取消執行"),
        C::CancelNote => (
            "Cancelling stops the output. The command may keep running in the dock.",
            "取消只會停止輸出，指令可能仍會在工具列中執行。",
        ),
        C::Options => ("Options", "選項"),
        C::OptBuild => ("Build images first", "先建置映像檔"),
        C::OptPull => ("Pull policy", "拉取政策"),
        C::OptForce => ("Recreate all containers", "重新建立所有容器"),
        C::OptOrphans => ("Remove orphan containers", "移除孤立的容器"),
        C::OptionsHint => ("The options apply to the next Up.", "這些選項只套用於下一次「啟動」。"),
        C::DownQuestion => ("Stop and remove this project's containers?", "要停止並移除此專案的容器嗎？"),
        C::DownVolumes => ("Also delete the volumes", "同時刪除磁碟區"),
        C::VolumesWarning => (
            "Deleting the volumes also deletes the data in them. It cannot be undone.",
            "刪除磁碟區會同時刪除其中的資料，無法復原。",
        ),
        C::DownConfirm => ("Down", "關閉"),
        C::Log => ("Log", "紀錄"),
        C::LogEmpty => ("Nothing has run yet.", "尚未執行任何指令。"),
        C::Services => ("Services", "服務"),
        C::ColService => ("Service", "服務"),
        C::ColState => ("State", "狀態"),
        C::ColHealth => ("Health", "健康"),
        C::ColPorts => ("Ports", "連接埠"),
        C::ColImage => ("Image", "映像檔"),
        C::ServicesEmpty => ("No services yet. Up starts them.", "尚無服務。執行「啟動」即可開始。"),
        C::ServicesReading => ("Reading the services…", "正在讀取服務…"),
        C::OpenInBrowser => ("Open in the browser", "在瀏覽器中開啟"),
        C::Dismiss => ("Dismiss", "關閉訊息"),
        C::Close => ("Close", "關閉"),
        C::Saved => ("Saved.", "已儲存。"),
        C::ProjectCreated => ("Project created.", "已建立專案。"),
        C::OverrideAdded => ("Override file added. Check it to apply it.", "已新增覆寫檔。勾選即可套用。"),
        C::EnvAdded => (".env added.", "已新增 .env。"),
        C::FileDeleted => ("File deleted.", "已刪除檔案。"),
        C::PickProject => ("Choose a project on the left.", "請在左側選擇專案。"),
        C::NeedsEngine => ("Start the engine to use Compose.", "請先啟動引擎，才能使用 Compose。"),
        C::OpenWindow => ("Compose…", "開啟 Compose…"),
        C::DockHintIntro => (
            "Compose runs inside the Docker dock, so it needs Docker running.",
            "Compose 在 Docker 工具列中執行，因此需要 Docker 正在執行。",
        ),
    };
    l.pick(en, zh)
}

/// A typed Compose project error. The engine's and the storage's text passes through.
pub fn compose_project_error_text(l: Locale, error: &compose::ProjectError) -> String {
    use compose::ProjectError as E;
    match error {
        E::InvalidProjectName(name) => match l {
            Locale::EnUs => format!("\"{name}\" is not a valid project name."),
            Locale::ZhTw => format!("「{name}」不是有效的專案名稱。"),
        },
        E::InvalidFileName(name) => match l {
            Locale::EnUs => format!("\"{name}\" is not a valid file name. Use letters, digits, ., _ or -, ending in .yml or .yaml."),
            Locale::ZhTw => format!("「{name}」不是有效的檔案名稱。請使用字母、數字、. _ 或 -，並以 .yml 或 .yaml 結尾。"),
        },
        E::DuplicateFile(name) => match l {
            Locale::EnUs => format!("\"{name}\" is listed twice."),
            Locale::ZhTw => format!("「{name}」重複列出。"),
        },
        E::NotFound => l.pick("The project does not exist.", "專案不存在。").to_owned(),
        E::FileNotFound => l.pick("That file is not in the project.", "專案中沒有該檔案。").to_owned(),
        E::AlreadyExists => l.pick("A file or project with that name already exists.", "已有同名的檔案或專案。").to_owned(),
        E::MainFileProtected => l.pick("compose.yaml cannot be deleted.", "compose.yaml 無法刪除。").to_owned(),
        E::MissingMain => l.pick("The template has no compose.yaml.", "範本沒有 compose.yaml。").to_owned(),
        E::Broken => l
            .pick("This project has no compose.yaml, so Compose cannot read it.", "此專案沒有 compose.yaml，Compose 無法讀取。")
            .to_owned(),
        E::Storage(error) => file_error_text(l, error),
        E::Engine(text) => text.clone(),
    }
}

/// A failed or cancelled Compose run. The engine's text and the last error line pass through.
pub fn compose_error_text(l: Locale, error: &ComposeError) -> String {
    match error {
        ComposeError::DockNotRunning => l
            .pick("The Docker dock is not running, so Compose cannot run.", "Docker 工具列未在執行，因此無法執行 Compose。")
            .to_owned(),
        ComposeError::Engine(text) => text.clone(),
        ComposeError::Cancelled => l
            .pick(
                "Cancelled. The output stopped; the command may still finish in the dock.",
                "已取消。輸出已停止；指令可能仍會在工具列中完成。",
            )
            .to_owned(),
        ComposeError::Failed { exit_code, last_error_line } => {
            let base = match l {
                Locale::EnUs => format!("Compose exited with code {exit_code}."),
                Locale::ZhTw => format!("Compose 以代碼 {exit_code} 結束。"),
            };
            match last_error_line {
                Some(line) => match l {
                    Locale::EnUs => format!("{base} Last error: {line}"),
                    Locale::ZhTw => format!("{base} 最後的錯誤：{line}"),
                },
                None => base,
            }
        }
        ComposeError::Invalid(error) => compose_project_error_text(l, error),
    }
}

/// The reason an action or a preview may not run now.
pub fn compose_problem_text(l: Locale, problem: ComposeProblemKind) -> &'static str {
    match problem {
        ComposeProblemKind::NoProject => l.pick("Choose a project first.", "請先選擇專案。"),
        ComposeProblemKind::DockNotRunning => {
            l.pick("Start Docker first. Compose runs in the dock.", "請先啟動 Docker。Compose 在工具列中執行。")
        }
        ComposeProblemKind::StorageUnavailable => {
            l.pick("The dock has no usable /srv/myvm folder for projects.", "工具列中沒有可用於專案的 /srv/myvm 資料夾。")
        }
        ComposeProblemKind::Busy => l.pick("Wait for the running step to finish.", "請等待執行中的步驟完成。"),
        ComposeProblemKind::Broken => l.pick("This project has no compose.yaml.", "此專案沒有 compose.yaml。"),
        ComposeProblemKind::Unsaved => {
            l.pick("Save first: some files or the list of overrides have unsaved changes.", "請先儲存：有檔案或覆寫檔清單尚未儲存。")
        }
        ComposeProblemKind::NotConfirmed => {
            l.pick("Confirm that the volumes should be deleted first.", "請先確認是否要刪除磁碟區。")
        }
    }
}

/// A message about one line of a file, such as a lint problem: "Line 3: …" or "第 3 行：…".
pub fn compose_line_text(l: Locale, line: usize, message: &str) -> String {
    match l {
        Locale::EnUs => format!("Line {line}: {message}"),
        Locale::ZhTw => format!("第 {line} 行：{message}"),
    }
}

/// Why the projects cannot be read or used.
pub fn storage_reason_text(l: Locale, reason: &StorageReason) -> String {
    match reason {
        StorageReason::DockStopped => l
            .pick(
                "The Docker dock is stopped, so projects cannot be read or changed. Start Docker to use Compose.",
                "Docker 工具列未在執行，因此無法讀取或變更專案。請啟動 Docker 以使用 Compose。",
            )
            .to_owned(),
        StorageReason::NoSrvMount => l
            .pick(
                "The dock has no /srv/myvm folder, so projects cannot be kept. Restarting Docker recreates the dock with it.",
                "工具列沒有 /srv/myvm 資料夾，因此無法保存專案。重新啟動 Docker 會以該資料夾重新建立工具列。",
            )
            .to_owned(),
        StorageReason::Unavailable(error) => match l {
            Locale::EnUs => format!("The projects cannot be read: {}", compose_project_error_text(l, error)),
            Locale::ZhTw => format!("無法讀取專案：{}", compose_project_error_text(l, error)),
        },
    }
}

/// The name of a Compose action, as the log's status line and the buttons use it.
pub fn compose_action_name(l: Locale, action: &ComposeAction) -> &'static str {
    let (en, zh) = match action {
        ComposeAction::Up { .. } => ("Up", "啟動"),
        ComposeAction::Down { .. } => ("Down", "關閉"),
        ComposeAction::Stop => ("Stop", "停止"),
        ComposeAction::Start => ("Start", "開始"),
        ComposeAction::Restart => ("Restart", "重新啟動"),
        ComposeAction::Pull => ("Pull", "拉取"),
        ComposeAction::Ps => ("Status", "狀態"),
        ComposeAction::Config { .. } => ("Merged result", "合併結果"),
        ComposeAction::Logs { .. } => ("Logs", "紀錄"),
    };
    l.pick(en, zh)
}

/// The status line of a Compose action: running, done, or failed with its reason.
pub fn compose_phase_text(l: Locale, phase: &ComposePhase) -> String {
    match phase {
        ComposePhase::Idle => String::new(),
        ComposePhase::Running(action) => match l {
            Locale::EnUs => format!("Running {}…", compose_action_name(l, action)),
            Locale::ZhTw => format!("正在執行{}…", compose_action_name(l, action)),
        },
        ComposePhase::Done(_) => l.pick("Done.", "完成。").to_owned(),
        ComposePhase::Failed(error) => match l {
            Locale::EnUs => format!("Failed. {}", compose_error_text(l, error)),
            Locale::ZhTw => format!("失敗。{}", compose_error_text(l, error)),
        },
    }
}

/// One YAML lint finding, for the list under the editor. Only [`YamlLintKind::ObsoleteVersion`] is information.
pub fn yaml_lint_text(l: Locale, kind: &YamlLintKind) -> String {
    match kind {
        YamlLintKind::Empty => l.pick("The file is empty.", "檔案是空的。").to_owned(),
        YamlLintKind::TabIndent => l
            .pick("A line is indented with a tab. YAML needs spaces.", "有一行以定位字元縮排。YAML 必須使用空白。")
            .to_owned(),
        YamlLintKind::NoServices => l.pick("The main file has no services: key.", "主檔沒有 services: 項目。").to_owned(),
        YamlLintKind::DuplicateKey(key) => match l {
            Locale::EnUs => format!("\"{key}\" is written twice at the top level."),
            Locale::ZhTw => format!("「{key}」在最上層重複出現。"),
        },
        YamlLintKind::ObsoleteVersion => l
            .pick("Compose ignores the version: key (information only).", "Compose 會忽略 version: 項目（僅供參考）。")
            .to_owned(),
    }
}

/// The title of a Compose template, by its stable id.
pub fn compose_template_title(l: Locale, id: &str) -> &'static str {
    match id {
        "web-database" => l.pick("Web app with a database (and .env)", "網站加資料庫（含 .env）"),
        "single-service" => l.pick("One web service", "單一網站服務"),
        "empty" => l.pick("Empty project", "空白專案"),
        "override-blank" => l.pick("Blank override file", "空白覆寫檔"),
        "override-port" => l.pick("Publish another host port", "改用另一個主機連接埠"),
        "override-env" => l.pick("Extra environment variables", "額外的環境變數"),
        "override-config" => l.pick("Mount a config file", "掛載設定檔"),
        _ => l.pick("Template", "範本"),
    }
}

/// Why a new project name is refused.
pub fn project_name_problem_text(l: Locale, problem: ProjectNameProblem) -> &'static str {
    match problem {
        ProjectNameProblem::Invalid => l.pick(
            "Start with a lowercase letter or digit, then lowercase letters, digits, _ or - (up to 63).",
            "請以小寫字母或數字開頭，其後可用小寫字母、數字、_ 或 -（最多 63 字元）。",
        ),
        ProjectNameProblem::Taken => l.pick("A project with this name already exists.", "已有同名的專案。"),
    }
}

/// Why a new override file name is refused.
pub fn file_name_problem_text(l: Locale, problem: FileNameProblem) -> &'static str {
    match problem {
        FileNameProblem::Invalid => l.pick(
            "Use a name such as web.yaml, ending in .yml or .yaml (not compose.yaml).",
            "請使用如 web.yaml 的名稱，並以 .yml 或 .yaml 結尾（不可為 compose.yaml）。",
        ),
        FileNameProblem::Taken => l.pick("A file with this name is in the project already.", "專案中已有同名的檔案。"),
    }
}

/// The hover text of a project's status dot.
pub fn status_tone_text(l: Locale, tone: StatusTone) -> &'static str {
    match tone {
        StatusTone::Unknown => l.pick("Not read yet", "尚未讀取"),
        StatusTone::Stopped => l.pick("No service is running", "沒有服務在執行"),
        StatusTone::Partial => l.pick("Some services run", "部分服務在執行"),
        StatusTone::Running => l.pick("All services run", "所有服務都在執行"),
        StatusTone::Problem => l.pick("A service has exited or is unhealthy", "有服務已結束或狀況不佳"),
    }
}

/// Why a delete stopped, in the words of the step that failed.
pub fn delete_failure_text(l: Locale, failure: &DeleteFailure) -> String {
    match failure {
        DeleteFailure::Stop(error) => match l {
            Locale::EnUs => format!("Stopping failed, so the folder was not removed. {}", compose_error_text(l, error)),
            Locale::ZhTw => format!("停止失敗，因此未刪除資料夾。{}", compose_error_text(l, error)),
        },
        DeleteFailure::Files(error) => match l {
            Locale::EnUs => format!(
                "The containers were stopped, but the folder could not be removed: {}",
                compose_project_error_text(l, error)
            ),
            Locale::ZhTw => format!("容器已停止，但無法刪除資料夾：{}", compose_project_error_text(l, error)),
        },
    }
}

/// A problem from `docker compose config`, with its line when it has one.
pub fn preview_problem_text(l: Locale, problem: &ComposeProblem) -> String {
    match problem.line {
        Some(line) => match l {
            Locale::EnUs => format!("Line {line}: {}", problem.text),
            Locale::ZhTw => format!("第 {line} 行：{}", problem.text),
        },
        None => problem.text.clone(),
    }
}

/// The name of a pull policy, for the Up options.
pub fn pull_policy_label(l: Locale, policy: PullPolicy) -> &'static str {
    match policy {
        PullPolicy::Missing => l.pick("When missing", "缺少時"),
        PullPolicy::Always => l.pick("Always", "一律"),
        PullPolicy::Never => l.pick("Never", "不拉取"),
    }
}

/// The short labels and fixed sentences of the image cleanup window. Each has an en-US and a zh-TW text in
/// [`cleanup_label`]. The sentences with numbers or names are the functions below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupLabel {
    Open,
    Title,
    Intro,
    Reading,
    NothingToClean,
    Image,
    Size,
    Created,
    Why,
    Status,
    DanglingGroup,
    DanglingNote,
    Remove,
    Back,
    Close,
    Waiting,
    Removing,
    Removed,
    ConfirmNote,
    ConfirmRemove,
    Running,
    NoTag,
    NotLatest,
}

impl CleanupLabel {
    /// Every label, for the completeness test.
    pub const ALL: &'static [CleanupLabel] = &[
        CleanupLabel::Open,
        CleanupLabel::Title,
        CleanupLabel::Intro,
        CleanupLabel::Reading,
        CleanupLabel::NothingToClean,
        CleanupLabel::Image,
        CleanupLabel::Size,
        CleanupLabel::Created,
        CleanupLabel::Why,
        CleanupLabel::Status,
        CleanupLabel::DanglingGroup,
        CleanupLabel::DanglingNote,
        CleanupLabel::Remove,
        CleanupLabel::Back,
        CleanupLabel::Close,
        CleanupLabel::Waiting,
        CleanupLabel::Removing,
        CleanupLabel::Removed,
        CleanupLabel::ConfirmNote,
        CleanupLabel::ConfirmRemove,
        CleanupLabel::Running,
        CleanupLabel::NoTag,
        CleanupLabel::NotLatest,
    ];
}

/// The text of a cleanup label.
pub fn cleanup_label(l: Locale, label: CleanupLabel) -> &'static str {
    use CleanupLabel as C;
    let (en, zh) = match label {
        C::Open => ("Clean up…", "清理…"),
        C::Title => ("Clean up images", "清理映像檔"),
        C::Intro => (
            "MyVM keeps the newest image of each build. The older ones below are used by no container. Removing them frees disk space; MyVM rebuilds an image when it needs it.",
            "MyVM 會保留每種建置的最新映像檔。下列較舊的映像檔沒有任何容器使用。移除可釋出磁碟空間；需要時 MyVM 會重新建置。",
        ),
        C::Reading => ("Reading the images and containers…", "正在讀取映像檔與容器…"),
        C::NothingToClean => (
            "Nothing to clean up. Each MyVM image is the newest of its build, or a container uses it.",
            "沒有需要清理的項目。每個 MyVM 映像檔都是該建置的最新版本，或正被容器使用。",
        ),
        C::Image => ("Image", "映像檔"),
        C::Size => ("Size", "大小"),
        C::Created => ("Created", "建立"),
        C::Why => ("Why", "原因"),
        C::Status => ("Status", "狀態"),
        C::DanglingGroup => ("Untagged layers (no name)", "未命名的映像層（無標籤）"),
        C::DanglingNote => (
            "Left by builds that have no name. Off by default: tick them only when you know they are not needed.",
            "由沒有名稱的建置留下。預設不選；確定不需要時才勾選。",
        ),
        C::Remove => ("Remove selected…", "移除所選…"),
        C::Back => ("Back", "返回"),
        C::Close => ("Close", "關閉"),
        C::Waiting => ("Waiting", "等待中"),
        C::Removing => ("Removing…", "移除中…"),
        C::Removed => ("Removed", "已移除"),
        C::ConfirmNote => (
            "They are removed from the engine. MyVM can rebuild the dock, the desktop and the apps, and each rebuild takes a few minutes.",
            "它們會從引擎移除。MyVM 可以重新建置 dock、桌面與應用程式，每次重建需要幾分鐘。",
        ),
        C::ConfirmRemove => ("Remove", "移除"),
        C::Running => (
            "Removing the images. Keep this window open until it finishes.",
            "正在移除映像檔，完成前請保持此視窗開啟。",
        ),
        C::NoTag => ("No tag", "沒有標籤"),
        C::NotLatest => ("Not myvm/dock-build:latest", "不是 myvm/dock-build:latest"),
    };
    l.pick(en, zh)
}

/// "1 image", "3 images" in en-US; "3 個映像檔" in zh-TW.
fn count_images(l: Locale, n: usize) -> String {
    match l {
        Locale::EnUs if n == 1 => "1 image".to_owned(),
        Locale::EnUs => format!("{n} images"),
        Locale::ZhTw => format!("{n} 個映像檔"),
    }
}

/// The line under the list: how many are ticked and how much they may free.
pub fn cleanup_selected_text(l: Locale, count: usize, size_bytes: u64) -> String {
    let size = size_mib(size_bytes);
    match l {
        Locale::EnUs => format!("{} selected, up to {size}.", count_images(l, count)),
        Locale::ZhTw => format!("已選 {}，最多 {size}。", count_images(l, count)),
    }
}

/// The confirm step's question.
pub fn cleanup_confirm_title(l: Locale, count: usize, size_bytes: u64) -> String {
    let size = size_mib(size_bytes);
    match l {
        Locale::EnUs => format!("Remove {} (up to {size})?", count_images(l, count)),
        Locale::ZhTw => format!("移除 {}（最多 {size}）？", count_images(l, count)),
    }
}

/// The line when the images could not be read.
pub fn cleanup_load_failed_text(l: Locale, reason: &str) -> String {
    match l {
        Locale::EnUs => format!("Could not read the images: {reason}"),
        Locale::ZhTw => format!("無法讀取映像檔：{reason}"),
    }
}

/// Why an image is offered.
pub fn cleanup_reason_text(l: Locale, reason: &Reason) -> String {
    match reason {
        Reason::Dangling => cleanup_label(l, CleanupLabel::NoTag).to_owned(),
        Reason::Superseded { repo } if repo == dockerkit::image_cleanup::DOCK_BUILD_REPO => {
            cleanup_label(l, CleanupLabel::NotLatest).to_owned()
        }
        Reason::Superseded { repo } => match l {
            Locale::EnUs => format!("An older build of {repo}"),
            Locale::ZhTw => format!("{repo} 的舊版建置"),
        },
    }
}

/// Why a removal failed. The engine's own text passes through unchanged.
pub fn cleanup_failure_text(l: Locale, failure: &RemoveFailure) -> String {
    match failure {
        RemoveFailure::InUse => l
            .pick(
                "A container uses this image, so the engine kept it.",
                "有容器正在使用此映像檔，引擎因此保留它。",
            )
            .to_owned(),
        RemoveFailure::Engine(text) => text.clone(),
    }
}

/// The text of a row's status.
pub fn cleanup_row_status_text(l: Locale, status: &RowStatus) -> String {
    match status {
        RowStatus::Waiting => cleanup_label(l, CleanupLabel::Waiting).to_owned(),
        RowStatus::Removing => cleanup_label(l, CleanupLabel::Removing).to_owned(),
        RowStatus::Removed => cleanup_label(l, CleanupLabel::Removed).to_owned(),
        RowStatus::Failed(failure) => cleanup_failure_text(l, failure),
    }
}

/// The result after a run: what was removed and how much it may have freed, then the failures.
pub fn cleanup_summary_text(l: Locale, summary: &Summary) -> String {
    let freed = size_mib(summary.freed);
    let removed = match l {
        Locale::EnUs => format!("Removed {}, freeing up to {freed}.", count_images(l, summary.removed)),
        Locale::ZhTw => format!("已移除 {}，最多釋出 {freed}。", count_images(l, summary.removed)),
    };
    if summary.failed == 0 {
        return removed;
    }
    let failed = match l {
        Locale::EnUs => format!("{} could not be removed.", count_images(l, summary.failed)),
        Locale::ZhTw => format!("{} 無法移除。", count_images(l, summary.failed)),
    };
    format!("{removed} {failed}")
}

/// The line that says a project was deleted.
pub fn delete_done_text(l: Locale, project: &str) -> String {
    match l {
        Locale::EnUs => format!("Deleted {project}."),
        Locale::ZhTw => format!("已刪除 {project}。"),
    }
}

// ----- the Desktop popover's errors, and the files dropped on the display window (phase 4c) --------

/// The one sentence the Desktop popover shows when a read of the desktop fails.
pub fn desktop_error_text(l: Locale, error: ViewError) -> &'static str {
    match error {
        ViewError::NotRunning => l.pick(
            "The desktop is not running, so its windows cannot be read.",
            "桌面未在執行，無法讀取其視窗。",
        ),
        ViewError::Unauthorized => l.pick(
            "The desktop agent refused the token. The next read asks for it again.",
            "桌面代理拒絕了權杖，下次讀取時會重新取得。",
        ),
        ViewError::Disabled => l.pick("The desktop agent is switched off.", "桌面代理已關閉。"),
        ViewError::Timeout => l.pick("The desktop agent did not answer in time.", "桌面代理未在時限內回應。"),
        ViewError::Other => l.pick(
            "The desktop agent or the engine gave an answer that was not expected.",
            "桌面代理或引擎回傳了無法辨識的內容。",
        ),
    }
}

/// The line the window title shows while files are dragged over it.
pub fn drop_hint_text(l: Locale) -> &'static str {
    l.pick("Drop to copy into the engine's inbox", "拖放即可複製到引擎的收件匣")
}

/// The line the window title shows while a drop is being copied.
pub fn drop_progress_text(l: Locale, count: usize) -> String {
    match l {
        Locale::EnUs if count == 1 => "Copying 1 item to the inbox…".to_owned(),
        Locale::EnUs => format!("Copying {count} items to the inbox…"),
        Locale::ZhTw => format!("正在將 {count} 個項目複製到收件匣…"),
    }
}

/// The line the window title shows when a copy ends: what was copied, and what was renamed or refused.
pub fn drop_result_text(l: Locale, result: &Result<CopyPlan, DropError>) -> String {
    let plan = match result {
        Ok(plan) => plan,
        Err(error) => return drop_error_text(l, error),
    };
    let s = plan.summary();
    let size = size_mib(s.bytes);
    let mut text = match l {
        Locale::EnUs if s.items == 1 => {
            format!("Copied 1 item to the inbox: {} files, {} folders, {size}.", s.files, s.folders)
        }
        Locale::EnUs => {
            format!("Copied {} items to the inbox: {} files, {} folders, {size}.", s.items, s.files, s.folders)
        }
        Locale::ZhTw => format!("已將 {} 個項目複製到收件匣：{} 個檔案、{} 個資料夾，共 {size}。", s.items, s.files, s.folders),
    };
    if s.renamed > 0 {
        text.push_str(&match l {
            Locale::EnUs => format!(" {} renamed.", s.renamed),
            Locale::ZhTw => format!(" 已改名 {} 個。", s.renamed),
        });
    }
    if s.skipped > 0 {
        text.push_str(&match l {
            Locale::EnUs => format!(" {} refused: links, special files or names that cannot be used.", s.skipped),
            Locale::ZhTw => format!(" 已略過 {} 個（連結、特殊檔案或無法使用的名稱）。", s.skipped),
        });
    }
    text
}

/// The sentence for a copy that did not happen.
pub fn drop_error_text(l: Locale, error: &DropError) -> String {
    match error {
        DropError::NotRunning => {
            l.pick("The engine is not running, so nothing was copied.", "引擎未在執行，未複製任何檔案。").to_owned()
        }
        DropError::NoDock => l
            .pick(
                "The Docker desktop is off in this engine, so there is no inbox. Turn it on in the Docker settings.",
                "此引擎未開啟 Docker 桌面，因此沒有收件匣。請在 Docker 設定中開啟。",
            )
            .to_owned(),
        DropError::InboxNotFolder => l
            .pick("/srv/myvm/inbox is a file, not a folder, so nothing was copied.", "/srv/myvm/inbox 是檔案而非資料夾，未複製任何檔案。")
            .to_owned(),
        DropError::NothingToCopy => l
            .pick(
                "Nothing was copied: every dropped item is a link, a special file or has a name that cannot be used.",
                "未複製任何檔案：拖入的項目都是連結、特殊檔案，或名稱無法使用。",
            )
            .to_owned(),
        DropError::TooLarge { limit } => match l {
            Locale::EnUs => format!("The dropped files are more than {} in all. Nothing was copied.", size_mib(*limit)),
            Locale::ZhTw => format!("拖入的檔案合計超過 {}，未複製任何檔案。", size_mib(*limit)),
        },
        DropError::Engine(text) => match l {
            Locale::EnUs => format!("The copy failed: {text}"),
            Locale::ZhTw => format!("複製失敗：{text}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dockerkit::templates::CATALOGUE;

    #[test]
    fn locale_codes_and_toggles_are_symmetric() {
        assert_eq!(Locale::EnUs.code(), "en-US");
        assert_eq!(Locale::ZhTw.code(), "zh-TW");
        assert_eq!(Locale::EnUs.toggle(), Locale::ZhTw);
        assert_eq!(Locale::ZhTw.toggle(), Locale::EnUs);
    }

    #[test]
    fn every_catalogue_entry_has_zh_tw_translations() {
        for t in CATALOGUE {
            assert!(!template_title(Locale::ZhTw, t).is_empty(), "missing title for {}", t.id);
            let desc = template_description(Locale::ZhTw, t);
            assert!(!desc.is_empty(), "missing description for {}", t.id);
            assert_ne!(desc, t.description, "expected zh-TW description for {}", t.id);
        }
    }

    #[test]
    fn every_desktop_card_string_has_a_zh_tw_translation() {
        let statuses = [
            CardStatus::Off,
            CardStatus::NeedsSetup,
            CardStatus::EngineStopped,
            CardStatus::EngineStarting,
            CardStatus::EngineStopping,
            CardStatus::Checking,
            CardStatus::NotBuilt,
            CardStatus::Stopped,
            CardStatus::Starting,
            CardStatus::Ready,
            CardStatus::WindowOpen,
        ];
        for status in statuses {
            let (en, zh) = (desktop_status_line(Locale::EnUs, &status), desktop_status_line(Locale::ZhTw, &status));
            assert!(!en.is_empty() && !zh.is_empty(), "{status:?}");
            assert_ne!(en, zh, "{status:?}");
        }
        let failed = CardStatus::Failed("the engine is not answering".to_owned());
        assert_eq!(desktop_status_line(Locale::EnUs, &failed), "Failed: the engine is not answering");
        assert_eq!(desktop_status_line(Locale::ZhTw, &failed), "失敗：the engine is not answering");

        for label in [OpenLabel::Open, OpenLabel::Starting, OpenLabel::TurnOnFirst] {
            let (en, zh) = (desktop_open_label(Locale::EnUs, label), desktop_open_label(Locale::ZhTw, label));
            assert_ne!(en, zh, "{label:?}");
        }
        let hint = Hint::RestartEngineOnce;
        assert_ne!(desktop_hint(Locale::EnUs, hint), desktop_hint(Locale::ZhTw, hint));
        assert_eq!(desktop_open_label(Locale::EnUs, OpenLabel::Open), "Open desktop");
    }

    #[test]
    fn the_desktop_category_its_apps_and_the_custom_checkbox_are_translated() {
        assert_eq!(category_label(Locale::EnUs, "Desktop"), "Desktop apps");
        assert_eq!(category_label(Locale::ZhTw, "Desktop"), "桌面應用程式");
        assert_eq!(desktop_show_windows_label(Locale::EnUs), "Show windows on the desktop");
        assert_eq!(desktop_show_windows_label(Locale::ZhTw), "在桌面上顯示視窗");
        let desktop: Vec<_> = CATALOGUE.iter().filter(|t| t.category == "Desktop").collect();
        assert_eq!(desktop.len(), 7);
        for t in desktop {
            assert_ne!(template_title(Locale::ZhTw, t), t.title, "zh-TW title for {}", t.id);
            assert_ne!(template_description(Locale::ZhTw, t), t.description, "zh-TW description for {}", t.id);
        }
    }

    #[test]
    fn relative_age_formats_cleanly_in_both_locales() {
        assert_eq!(relative_age(Locale::EnUs, 10), "just now");
        assert_eq!(relative_age(Locale::ZhTw, 10), "剛剛");
        assert_eq!(relative_age(Locale::EnUs, 180), "3m ago");
        assert_eq!(relative_age(Locale::ZhTw, 180), "3 分鐘前");
        assert_eq!(relative_age(Locale::EnUs, 7200), "2h ago");
        assert_eq!(relative_age(Locale::ZhTw, 7200), "2 小時前");
        assert_eq!(relative_age(Locale::EnUs, 86400 * 3), "3d ago");
        assert_eq!(relative_age(Locale::ZhTw, 86400 * 3), "3 天前");
    }

    #[cfg(windows)]
    #[test]
    fn cjk_font_loads_and_renders_zh_tw_glyphs_without_fallback_tofu() {
        let ctx = egui::Context::default();
        let loaded = install_cjk_fonts(&ctx);
        assert!(loaded.is_some(), "expected a system Traditional Chinese font on Windows");
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            ctx.fonts(|fonts| {
                let fid = egui::FontId::proportional(14.0);
                // Measure real Traditional Chinese characters and ensure they have non-zero glyph width
                // and distinct widths/metrics rather than missing replacement boxes.
                let w = fonts.layout_no_wrap("繁體中文容器管理".to_owned(), fid.clone(), egui::Color32::WHITE).size().x;
                assert!(w > 80.0, "expected rendered zh-TW text width > 80px, got {w}");
            });
        });
    }
}

#[cfg(test)]
mod editor_text_tests {
    use super::*;
    use dockerkit::api::Proto;
    use dockerkit::edit::{CommandChange, CommandField, DiffItem, FormField, PortRow, ProblemKind, RestartChoice, VolumeKind, VolumeRow};
    use dockerkit::editor_state::LossWarning;
    use dockerkit::recreate::RecreateStep;

    #[test]
    fn every_problem_kind_has_a_zh_tw_text() {
        let kinds = [
            ProblemKind::NameEmpty,
            ProblemKind::NameInvalid,
            ProblemKind::NameTaken("db".into()),
            ProblemKind::ImageEmpty,
            ProblemKind::ImageInvalid,
            ProblemKind::EnvNameInvalid,
            ProblemKind::EnvNameRepeated("KEY".into()),
            ProblemKind::PortContainerRange,
            ProblemKind::PortHostRange,
            ProblemKind::PortHostUsedByOther(9000),
            ProblemKind::PortHostRepeated(9000),
            ProblemKind::VolumeTargetNotAbsolute,
            ProblemKind::VolumeTargetRepeated("/x".into()),
            ProblemKind::VolumeNameInvalid,
            ProblemKind::VolumeHostPathNotAbsolute,
            ProblemKind::CommandUnclosedQuote,
            ProblemKind::CommandTrailingBackslash,
        ];
        for kind in &kinds {
            let (en, zh) = (problem_text(Locale::EnUs, kind), problem_text(Locale::ZhTw, kind));
            assert_eq!(en, kind.english());
            assert!(!zh.is_empty(), "{kind:?}");
            assert_ne!(en, zh, "{kind:?}");
        }
        assert_eq!(problem_text(Locale::ZhTw, &ProblemKind::PortHostUsedByOther(9000)), "主機連接埠 9000 已被其他容器使用");
    }

    #[test]
    fn every_diff_item_has_a_zh_tw_text() {
        let port = PortRow { host: None, container: 53, proto: Proto::Udp, host_ip: "127.0.0.1".into() };
        let volume = VolumeRow { kind: VolumeKind::Bind, source: "/srv/x".into(), target: "/x".into(), read_only: true };
        let items = [
            DiffItem::Name { from: "a".into(), to: "b".into() },
            DiffItem::Image { from: "nginx".into(), to: "redis".into() },
            DiffItem::Environment { added: vec!["A".into()], removed: vec!["B".into()], changed: vec!["C".into()] },
            DiffItem::Command { field: CommandField::Entrypoint, change: CommandChange::Overridden },
            DiffItem::Command { field: CommandField::Command, change: CommandChange::BackToImageDefault },
            DiffItem::Command { field: CommandField::Command, change: CommandChange::Changed },
            DiffItem::PortAdded(port.clone()),
            DiffItem::PortRemoved(port),
            DiffItem::VolumeAdded(volume.clone()),
            DiffItem::VolumeRemoved(volume),
            DiffItem::Tty { from: false, to: true },
            DiffItem::OpenStdin { from: false, to: true },
            DiffItem::Restart { from: RestartChoice::No, to: RestartChoice::Always },
            DiffItem::Privileged { from: false, to: true },
            DiffItem::Network { from: "bridge".into(), to: "host".into() },
            DiffItem::LabelAdded("io.myvm.desktop".into()),
            DiffItem::LabelRemoved("io.myvm.desktop".into()),
            DiffItem::SharedMemory { from: None, to: Some(1 << 30) },
        ];
        for item in &items {
            let (en, zh) = (diff_text(Locale::EnUs, item), diff_text(Locale::ZhTw, item));
            assert_eq!(en, item.english());
            assert_ne!(en, zh, "{item:?}");
        }
        assert_eq!(diff_text(Locale::ZhTw, &items[0]), "名稱：a → b");
        assert_eq!(diff_text(Locale::ZhTw, &items[8]), "已新增綁定掛載 /srv/x → /x（唯讀）");
    }

    #[test]
    fn every_loss_warning_reads_in_both_locales() {
        let paths = vec!["/var/lib/cache".to_owned()];
        let warnings = [
            LossWarning::ChangedFiles { count: 1 },
            LossWarning::ChangedFiles { count: 3 },
            LossWarning::AnonymousVolumes { paths: paths.clone() },
            LossWarning::ChangedFilesAndAnonymousVolumes { count: 2, paths: paths.clone() },
            LossWarning::ChangedFilesKept { count: 1 },
            LossWarning::ChangedFilesKept { count: 4 },
            LossWarning::KeptFilesAndAnonymousVolumes { count: 2, paths },
        ];
        for warning in &warnings {
            let (en, zh) = (loss_warning_text(Locale::EnUs, warning), loss_warning_text(Locale::ZhTw, warning));
            assert!(en.ends_with('.'), "{en}");
            assert!(zh.ends_with('。'), "{zh}");
            assert_ne!(en, zh, "{warning:?}");
        }
        assert_eq!(
            loss_warning_text(Locale::EnUs, &LossWarning::ChangedFilesKept { count: 1 }),
            "1 file changed inside this container is kept in a new image."
        );
        assert_eq!(
            loss_warning_text(Locale::EnUs, &LossWarning::ChangedFilesKept { count: 3 }),
            "3 files changed inside this container are kept in a new image."
        );
        assert!(
            !loss_warning_text(Locale::EnUs, &LossWarning::ChangedFilesKept { count: 3 }).contains("lost"),
            "a kept file is not described as lost"
        );
        assert_eq!(
            loss_warning_text(Locale::EnUs, &LossWarning::ChangedFiles { count: 1 }),
            "1 file changed inside this container will be lost."
        );
        assert_eq!(
            loss_warning_text(Locale::EnUs, &LossWarning::ChangedFiles { count: 3 }),
            "3 files changed inside this container will be lost."
        );
        assert_eq!(
            loss_warning_text(Locale::ZhTw, &LossWarning::ChangedFiles { count: 3 }),
            "容器內有 3 個檔案被變更，這些變更將會遺失。"
        );
    }

    #[test]
    fn every_recreate_step_has_a_zh_tw_label() {
        let steps = [
            RecreateStep::Stopping,
            RecreateStep::Renaming,
            RecreateStep::Creating,
            RecreateStep::Starting,
            RecreateStep::WaitingRunning,
            RecreateStep::RemovingOld,
            RecreateStep::RollingBack,
            RecreateStep::Done,
        ];
        for step in steps {
            assert_ne!(recreate_step_label(Locale::EnUs, step), recreate_step_label(Locale::ZhTw, step), "{step:?}");
        }
        assert_eq!(recreate_step_label(Locale::EnUs, RecreateStep::WaitingRunning), "Waiting for the new container to run");
    }

    #[test]
    fn every_form_field_kind_has_a_zh_tw_label() {
        let fields = [
            FormField::Name,
            FormField::Image,
            FormField::Entrypoint,
            FormField::Command,
            FormField::Env(0),
            FormField::Port(0),
            FormField::Volume(0),
        ];
        for field in &fields {
            assert_ne!(field_label(Locale::EnUs, field), field_label(Locale::ZhTw, field), "{field:?}");
        }
        assert_eq!(field_label(Locale::EnUs, &FormField::Port(1)), "Ports, row 2");
        assert_eq!(field_label(Locale::ZhTw, &FormField::Env(0)), "環境變數第 1 列");
    }

    #[test]
    fn every_restart_choice_has_a_zh_tw_label() {
        for choice in [RestartChoice::No, RestartChoice::UnlessStopped, RestartChoice::Always, RestartChoice::OnFailure] {
            assert_ne!(restart_label(Locale::EnUs, choice), restart_label(Locale::ZhTw, choice), "{choice:?}");
        }
    }
}

#[cfg(test)]
mod file_editor_text_tests {
    use super::*;
    use dockerkit::file_editor_state::{ConfigBlock, ConfigPathProblem, OpenError, Place, PlaceKind, SaveStatus, TextStats};
    use dockerkit::files::{FileError, LineEnding, PathProblem, Persistence, ProblemKind as FileProblemKind};

    #[test]
    fn every_file_error_has_both_texts_and_the_engine_text_passes_through() {
        let errors = [
            FileError::Path(PathProblem::Empty),
            FileError::NotFound,
            FileError::IsDirectory,
            FileError::IsSymlink { target: "/etc/hosts".into() },
            FileError::NotDirectory,
            FileError::AlreadyExists,
            FileError::ParentMissing,
            FileError::ParentNotDirectory,
            FileError::TooLarge { size: 2_000_000, max: 1 << 20 },
            FileError::NotUtf8,
            FileError::Binary,
            FileError::NotRunning,
            FileError::TooManySymlinks,
            FileError::NameTooLong,
            FileError::BadContainerName,
            FileError::Archive(dockerkit::tar::TarError::Truncated),
            FileError::Engine("HTTP 500: no room".into()),
        ];
        for error in &errors {
            let (en, zh) = (file_error_text(Locale::EnUs, error), file_error_text(Locale::ZhTw, error));
            assert!(!en.is_empty() && !zh.is_empty(), "{error:?}");
            if !matches!(error, FileError::Engine(_)) {
                assert_ne!(en, zh, "{error:?}");
            }
        }
        assert_eq!(file_error_text(Locale::EnUs, &FileError::Engine("HTTP 500: no room".into())), "HTTP 500: no room");
        assert_eq!(file_error_text(Locale::ZhTw, &FileError::Engine("HTTP 500: no room".into())), "HTTP 500: no room");
        assert_eq!(
            file_error_text(Locale::EnUs, &FileError::TooLarge { size: 2_000_000, max: 1 << 20 }),
            "The file is 1.9 MB and the editor opens files up to 1.0 MB."
        );
        assert_eq!(file_error_text(Locale::ZhTw, &FileError::NotFound), "檔案不存在。");
    }

    #[test]
    fn every_path_and_file_problem_has_both_texts() {
        let paths = [
            PathProblem::Empty,
            PathProblem::NotAbsolute,
            PathProblem::ParentRef,
            PathProblem::Nul,
            PathProblem::Backslash,
            PathProblem::DriveLetter,
            PathProblem::TrailingSlash,
            PathProblem::Root,
            PathProblem::OutsideSrvMyvm,
        ];
        for problem in &paths {
            let (en, zh) = (path_problem_text(Locale::EnUs, problem), path_problem_text(Locale::ZhTw, problem));
            assert!(!en.is_empty() && !zh.is_empty(), "{problem:?}");
            assert_ne!(en, zh, "{problem:?}");
        }
        for kind in [FileProblemKind::Unsaved, FileProblemKind::Busy, FileProblemKind::NotEditing, FileProblemKind::NoRequest] {
            assert_ne!(file_problem_text(Locale::EnUs, kind), file_problem_text(Locale::ZhTw, kind), "{kind:?}");
        }
        assert_eq!(file_problem_text(Locale::ZhTw, FileProblemKind::Unsaved), "有尚未儲存的變更。");
        assert_eq!(path_problem_text(Locale::EnUs, &PathProblem::NotAbsolute), "The path must start with /.");
    }

    #[test]
    fn every_open_error_has_both_texts() {
        let errors = [
            OpenError::Unsaved,
            OpenError::Busy,
            OpenError::NothingOpen,
            OpenError::Path(PathProblem::NotAbsolute),
        ];
        for error in &errors {
            assert_ne!(open_error_text(Locale::EnUs, error), open_error_text(Locale::ZhTw, error), "{error:?}");
        }
    }

    #[test]
    fn every_config_block_and_name_problem_has_both_texts() {
        let blocks = [
            ConfigBlock::NotRead,
            ConfigBlock::NoFile,
            ConfigBlock::NewDocument,
            ConfigBlock::Unsaved,
            ConfigBlock::InVolume,
            ConfigBlock::AlreadyInSrv,
            ConfigBlock::DockStopped,
            ConfigBlock::DockWithoutSrvMount,
            ConfigBlock::BadContainerName,
            ConfigBlock::Busy,
        ];
        for block in &blocks {
            assert_ne!(config_block_text(Locale::EnUs, block), config_block_text(Locale::ZhTw, block), "{block:?}");
        }
        let problems = [ConfigPathProblem::Path(PathProblem::OutsideSrvMyvm), ConfigPathProblem::Taken];
        for problem in &problems {
            assert_ne!(config_path_problem_text(Locale::EnUs, problem), config_path_problem_text(Locale::ZhTw, problem));
        }
    }

    #[test]
    fn every_persistence_badge_names_its_place_in_both_languages() {
        let volume = Persistence::Volume { name: "data".into(), mount_dest: "/data".into() };
        let bind = Persistence::Bind { source: "/home/me/a".into(), mount_dest: "/etc".into(), read_only: true };
        let layer = Persistence::Layer;
        assert_eq!(persistence_label(Locale::EnUs, &volume), "Volume data");
        assert_eq!(persistence_label(Locale::EnUs, &bind), "Bind /home/me/a (read-only)");
        assert_eq!(persistence_label(Locale::ZhTw, &bind), "綁定 /home/me/a（唯讀）");
        assert!(persistence_label(Locale::EnUs, &layer).contains("lost when the container is recreated"));
        assert!(persistence_label(Locale::ZhTw, &layer).contains("遺失"));
        for p in [&volume, &bind, &layer] {
            assert_ne!(persistence_label(Locale::EnUs, p), persistence_label(Locale::ZhTw, p), "{p:?}");
        }
    }

    #[test]
    fn save_statuses_stats_places_and_the_hint_are_translated() {
        for status in [SaveStatus::Saved, SaveStatus::Restarted, SaveStatus::RestartFailed("no".into())] {
            assert_ne!(save_status_text(Locale::EnUs, &status), save_status_text(Locale::ZhTw, &status), "{status:?}");
        }
        assert_eq!(save_status_text(Locale::EnUs, &SaveStatus::RestartFailed("paused".into())), "Saved, but the restart failed: paused");

        let stats = TextStats { lines: 12, line_ending: LineEnding::Crlf, bytes: 1229 };
        assert_eq!(file_stats_text(Locale::EnUs, stats), "12 lines · UTF-8 · CRLF · 1.2 KB");
        assert_eq!(file_stats_text(Locale::ZhTw, stats), "12 行 · UTF-8 · CRLF · 1.2 KB");

        let places = [
            Place { path: "/data".into(), kind: PlaceKind::Volume { name: "data".into() }, read_only: false },
            Place { path: "/etc/app".into(), kind: PlaceKind::Bind { source: "/home/me".into() }, read_only: true },
            Place { path: "/app".into(), kind: PlaceKind::WorkingDir, read_only: false },
            Place { path: "/etc".into(), kind: PlaceKind::Etc, read_only: false },
            Place { path: "/".into(), kind: PlaceKind::Root, read_only: false },
        ];
        for place in &places {
            assert_ne!(place_label(Locale::EnUs, place), place_label(Locale::ZhTw, place), "{place:?}");
        }
        assert_eq!(place_label(Locale::EnUs, &places[1]), "Bind /home/me");
        assert_ne!(config_bind_hint(Locale::EnUs), config_bind_hint(Locale::ZhTw));
        assert!(config_bind_hint(Locale::EnUs).contains("/srv/myvm"));
        assert_ne!(config_copy_intro(Locale::EnUs), config_copy_intro(Locale::ZhTw));
        assert!(config_copy_intro(Locale::EnUs).contains("/srv/myvm"));
        assert_ne!(file_read_only_text(Locale::EnUs), file_read_only_text(Locale::ZhTw));
    }

    #[test]
    fn a_config_file_in_a_diff_reads_as_a_config_file_in_both_languages() {
        use dockerkit::edit::{DiffItem, VolumeKind, VolumeRow};
        let item = DiffItem::VolumeAdded(VolumeRow {
            kind: VolumeKind::Bind,
            source: "/srv/myvm/web/nginx.conf".into(),
            target: "/etc/nginx/nginx.conf".into(),
            read_only: false,
        });
        assert_eq!(diff_text(Locale::EnUs, &item), "Config file /srv/myvm/web/nginx.conf -> /etc/nginx/nginx.conf added");
        assert_eq!(diff_text(Locale::ZhTw, &item), "已新增設定檔 /srv/myvm/web/nginx.conf → /etc/nginx/nginx.conf");
    }
}

#[cfg(test)]
mod images_text_tests {
    use super::*;

    fn both(en: &str, zh: &str) {
        assert!(!en.is_empty() && !zh.is_empty());
        assert_ne!(en, zh);
    }

    #[test]
    fn every_package_error_has_both_texts_and_the_engine_text_passes_through() {
        let errors = [
            PkgError::NotRunning,
            PkgError::NoManager,
            PkgError::BadName("-rf".into()),
            PkgError::NoPackages,
            PkgError::NotReady,
            PkgError::StepFailed { step_index: 1, exit_code: 100 },
            PkgError::Cancelled,
        ];
        for error in &errors {
            both(&pkg_error_text(Locale::EnUs, error), &pkg_error_text(Locale::ZhTw, error));
        }
        assert_eq!(pkg_error_text(Locale::EnUs, &PkgError::BadName("-rf".into())), "\"-rf\" is not a valid package name.");
        assert_eq!(pkg_error_text(Locale::EnUs, &PkgError::StepFailed { step_index: 1, exit_code: 100 }), "Step 2 failed with exit code 100.");
        let engine = PkgError::Engine("HTTP 500: no room".into());
        assert_eq!(pkg_error_text(Locale::EnUs, &engine), "HTTP 500: no room");
        assert_eq!(pkg_error_text(Locale::ZhTw, &engine), "HTTP 500: no room");
    }

    #[test]
    fn an_apt_install_names_its_index_refresh_and_the_other_managers_only_install() {
        assert_ne!(install_step_name(Locale::EnUs, Some(Manager::AptGet), 0), install_step_name(Locale::EnUs, Some(Manager::AptGet), 1));
        assert_eq!(install_step_name(Locale::EnUs, Some(Manager::Apk), 0), "Installing the packages");
        assert_eq!(install_step_name(Locale::EnUs, None, 0), "Installing the packages");
        assert_eq!(
            install_step_failed_text(Locale::EnUs, Some(Manager::AptGet), 1, 100),
            "Installing the packages failed with exit code 100."
        );
        assert_eq!(install_step_failed_text(Locale::ZhTw, Some(Manager::AptGet), 0, 1), "正在更新套件索引失敗，結束代碼 1。");
        both(install_persist_note(Locale::EnUs), install_persist_note(Locale::ZhTw));
        both(install_cancel_note(Locale::EnUs), install_cancel_note(Locale::ZhTw));
        assert_eq!(install_done_text(Locale::EnUs, 2), "Installed. 2 step ran.");
        assert!(install_done_text(Locale::ZhTw, 2).contains('2'));
    }

    #[test]
    fn every_commit_field_and_problem_has_both_texts() {
        for field in [CommitField::Repo, CommitField::Tag, CommitField::Comment, CommitField::Author] {
            both(commit_field_label(Locale::EnUs, field), commit_field_label(Locale::ZhTw, field));
        }
        for problem in [
            CommitProblem::RepoRequired,
            CommitProblem::RepoInvalid,
            CommitProblem::TagRequired,
            CommitProblem::TagInvalid,
            CommitProblem::TagExists,
        ] {
            both(commit_problem_text(Locale::EnUs, problem), commit_problem_text(Locale::ZhTw, problem));
        }
    }

    #[test]
    fn every_instruction_and_change_line_problem_has_both_texts() {
        let problems = [
            InstructionProblem::Missing,
            InstructionProblem::BadPort,
            InstructionProblem::BadProto,
            InstructionProblem::Quotes(SplitError::UnclosedQuote),
            InstructionProblem::Quotes(SplitError::TrailingBackslash),
            InstructionProblem::Text(InstructionError::BadName),
            InstructionProblem::Text(InstructionError::NotAbsolute),
            InstructionProblem::Text(InstructionError::ControlCharacter),
        ];
        for problem in &problems {
            both(&instruction_problem_text(Locale::EnUs, problem), &instruction_problem_text(Locale::ZhTw, problem));
        }
        let line = ChangeLineProblem::UnknownWord { line: 2, word: "RUN".into() };
        assert_eq!(change_line_problem_text(Locale::EnUs, &line), "Line 2: \"RUN\" is not an instruction a commit accepts.");
        both(&change_line_problem_text(Locale::EnUs, &line), &change_line_problem_text(Locale::ZhTw, &line));
    }

    #[test]
    fn the_counts_and_hidden_line_carry_their_numbers_in_both_locales() {
        let summary = ChangeSummary { added: 4, modified: 2, deleted: 1 };
        assert_eq!(changes_counts_text(Locale::EnUs, summary), "4 added · 2 modified · 1 deleted");
        assert_eq!(changes_counts_text(Locale::ZhTw, summary), "新增 4 · 修改 2 · 刪除 1");
        assert_eq!(changes_hidden_text(Locale::EnUs, 7), "7 more hidden");
        assert!(changes_hidden_text(Locale::ZhTw, 7).contains('7'));
    }

    #[test]
    fn commit_results_name_the_image_in_both_locales() {
        assert_eq!(commit_done_text(Locale::EnUs, "myvm/web:t1"), "Image myvm/web:t1 created.");
        assert!(commit_done_text(Locale::ZhTw, "myvm/web:t1").contains("myvm/web:t1"));
        assert_eq!(commit_kept_text(Locale::EnUs, "myvm/web:t1"), "The changes were saved as image myvm/web:t1.");
        assert!(commit_kept_text(Locale::ZhTw, "myvm/web:t1").contains("myvm/web:t1"));
        assert!(replace_confirm_text(Locale::EnUs, "myvm/web:t1").contains("myvm/web:t1"));
        assert!(replace_confirm_text(Locale::ZhTw, "myvm/web:t1").contains("myvm/web:t1"));
        assert!(replace_image_kept_text(Locale::EnUs, "myvm/web:t1").contains("kept"));
        assert!(replace_image_kept_text(Locale::ZhTw, "myvm/web:t1").contains("myvm/web:t1"));
        both(recreate_step_label(Locale::EnUs, RecreateStep::Committing), recreate_step_label(Locale::ZhTw, RecreateStep::Committing));
    }

    #[test]
    fn every_build_failure_has_both_texts_and_the_engine_text_passes_through() {
        let failures = [
            BuildFailure::InvalidTag,
            BuildFailure::EmptyDockerfile,
            BuildFailure::Cancelled,
            BuildFailure::NoImageId,
        ];
        for failure in &failures {
            both(&build_failure_text(Locale::EnUs, failure), &build_failure_text(Locale::ZhTw, failure));
        }
        let engine = BuildFailure::Engine("no room".into());
        assert_eq!(build_failure_text(Locale::EnUs, &engine), "no room");
        assert_eq!(build_failure_text(Locale::ZhTw, &engine), "no room");
        assert_eq!(build_done_text(Locale::EnUs, "myvm/app:1"), "Built myvm/app:1.");
        assert!(build_done_text(Locale::ZhTw, "myvm/app:1").contains("myvm/app:1"));
    }

    #[test]
    fn every_project_error_name_and_unsaved_reason_has_both_texts() {
        let errors = [
            ProjectError::InvalidName("Bad".into()),
            ProjectError::NotFound,
            ProjectError::Storage(FileError::NotFound),
        ];
        for error in &errors {
            both(&project_error_text(Locale::EnUs, error), &project_error_text(Locale::ZhTw, error));
        }
        // The engine's own text is shown as it is, in both languages.
        assert_eq!(project_error_text(Locale::EnUs, &ProjectError::Engine("busy".into())), "busy");
        assert_eq!(project_error_text(Locale::ZhTw, &ProjectError::Engine("busy".into())), "busy");
        for reason in [UnsavedReason::DockStopped, UnsavedReason::Unavailable(ProjectError::Engine("no".into()))] {
            both(&unsaved_reason_text(Locale::EnUs, &reason), &unsaved_reason_text(Locale::ZhTw, &reason));
        }
        for problem in [NameProblem::Invalid, NameProblem::Taken] {
            both(name_problem_text(Locale::EnUs, &problem), name_problem_text(Locale::ZhTw, &problem));
        }
    }

    #[test]
    fn every_lint_kind_and_template_title_has_both_texts() {
        let kinds = [
            LintKind::NoFrom,
            LintKind::FromNotFirst,
            LintKind::UnknownInstruction("RUNN".into()),
            LintKind::EmptyInstruction("RUN".into()),
            LintKind::UnterminatedContinuation,
            LintKind::CopyNeedsContext,
        ];
        for kind in &kinds {
            both(&lint_text(Locale::EnUs, kind), &lint_text(Locale::ZhTw, kind));
        }
        for id in ["alpine", "debian-slim", "node", "python", "unknown"] {
            both(dockerfile_template_title(Locale::EnUs, id), dockerfile_template_title(Locale::ZhTw, id));
        }
        for template in dockerkit::dockerfile::templates() {
            assert_ne!(dockerfile_template_title(Locale::EnUs, template.id), "Starter template", "{}", template.id);
        }
    }
}

#[cfg(test)]
mod compose_text_tests {
    use super::*;
    use dockerkit::compose::{ProjectError as ComposeProjectError, Recreate, YamlLintKind};
    use dockerkit::compose_window_state::{DeleteFailure, FileNameProblem, ProjectNameProblem, StatusTone};
    use dockerkit::files::FileError;

    /// Two texts that are both non-empty, and differ between the locales.
    fn assert_translated(en: &str, zh: &str, what: &str) {
        assert!(!en.is_empty() && !zh.is_empty(), "{what}: empty text");
        assert_ne!(en, zh, "{what}: the zh-TW text must differ from the en-US one");
    }

    #[test]
    fn every_compose_label_has_a_zh_tw_text_except_the_product_name() {
        for label in ComposeLabel::ALL {
            let (en, zh) = (compose_label(Locale::EnUs, *label), compose_label(Locale::ZhTw, *label));
            if *label == ComposeLabel::Title {
                assert_eq!(en, "Docker Compose");
                assert_eq!(zh, "Docker Compose", "the product name is not translated");
            } else {
                assert_translated(en, zh, &format!("{label:?}"));
            }
        }
    }

    #[test]
    fn every_compose_project_error_has_both_texts() {
        let errors = [
            ComposeProjectError::InvalidProjectName("Bad".into()),
            ComposeProjectError::InvalidFileName("x.txt".into()),
            ComposeProjectError::DuplicateFile("a.yaml".into()),
            ComposeProjectError::NotFound,
            ComposeProjectError::FileNotFound,
            ComposeProjectError::AlreadyExists,
            ComposeProjectError::MainFileProtected,
            ComposeProjectError::MissingMain,
            ComposeProjectError::Broken,
            ComposeProjectError::Storage(FileError::NotFound),
            ComposeProjectError::Engine("gone".into()),
        ];
        for error in &errors {
            // The engine's own text is shown as it came, in both locales (checked below).
            if matches!(error, ComposeProjectError::Engine(_)) {
                continue;
            }
            let en = compose_project_error_text(Locale::EnUs, error);
            let zh = compose_project_error_text(Locale::ZhTw, error);
            assert!(!en.is_empty() && !zh.is_empty(), "{error:?}");
            assert_ne!(en, zh, "{error:?}");
        }
        let engine = ComposeProjectError::Engine("gone".into());
        assert_eq!(compose_project_error_text(Locale::EnUs, &engine), "gone");
        assert_eq!(compose_project_error_text(Locale::ZhTw, &engine), "gone");
    }

    #[test]
    fn every_compose_error_has_both_texts_and_the_engine_text_passes_through() {
        let errors = [
            ComposeError::DockNotRunning,
            ComposeError::Engine("boom".into()),
            ComposeError::Cancelled,
            ComposeError::Failed { exit_code: 1, last_error_line: Some("no such service".into()) },
            ComposeError::Failed { exit_code: 2, last_error_line: None },
            ComposeError::Invalid(ComposeProjectError::Broken),
        ];
        for error in &errors {
            // The engine's own text is kept as it came (checked below), so only the other errors must differ.
            if matches!(error, ComposeError::Engine(_)) {
                continue;
            }
            assert_translated(&compose_error_text(Locale::EnUs, error), &compose_error_text(Locale::ZhTw, error), "error");
        }
        let failed = compose_error_text(Locale::EnUs, &errors[3]);
        assert!(failed.contains("code 1") && failed.contains("no such service"), "{failed}");
        for locale in [Locale::EnUs, Locale::ZhTw] {
            assert!(compose_error_text(locale, &errors[1]).ends_with("boom"), "the engine's text is kept");
        }
    }

    #[test]
    fn compose_line_text_numbers_the_line_in_both_locales() {
        assert_eq!(compose_line_text(Locale::EnUs, 3, "bad indent"), "Line 3: bad indent");
        assert_eq!(compose_line_text(Locale::ZhTw, 3, "bad indent"), "第 3 行：bad indent");
    }

    #[test]
    fn every_problem_kind_has_both_texts() {
        for kind in [
            ComposeProblemKind::NoProject,
            ComposeProblemKind::DockNotRunning,
            ComposeProblemKind::StorageUnavailable,
            ComposeProblemKind::Busy,
            ComposeProblemKind::Broken,
            ComposeProblemKind::Unsaved,
            ComposeProblemKind::NotConfirmed,
        ] {
            assert_translated(compose_problem_text(Locale::EnUs, kind), compose_problem_text(Locale::ZhTw, kind), "problem");
        }
    }

    #[test]
    fn every_storage_reason_has_both_texts() {
        let reasons = [
            StorageReason::DockStopped,
            StorageReason::NoSrvMount,
            StorageReason::Unavailable(ComposeProjectError::Engine("refused".into())),
        ];
        for reason in &reasons {
            assert_translated(&storage_reason_text(Locale::EnUs, reason), &storage_reason_text(Locale::ZhTw, reason), "storage");
        }
        assert!(storage_reason_text(Locale::EnUs, &reasons[2]).ends_with("refused"));
    }

    #[test]
    fn every_status_tone_and_yaml_lint_has_both_texts() {
        for tone in [StatusTone::Unknown, StatusTone::Stopped, StatusTone::Partial, StatusTone::Running, StatusTone::Problem] {
            assert_translated(status_tone_text(Locale::EnUs, tone), status_tone_text(Locale::ZhTw, tone), "tone");
        }
        let kinds = [
            YamlLintKind::Empty,
            YamlLintKind::TabIndent,
            YamlLintKind::NoServices,
            YamlLintKind::DuplicateKey("services".into()),
            YamlLintKind::ObsoleteVersion,
        ];
        for kind in &kinds {
            assert_translated(&yaml_lint_text(Locale::EnUs, kind), &yaml_lint_text(Locale::ZhTw, kind), "lint");
        }
        assert!(yaml_lint_text(Locale::EnUs, &YamlLintKind::DuplicateKey("services".into())).contains("\"services\""));
    }

    #[test]
    fn every_template_and_name_problem_has_both_texts() {
        for id in ["web-database", "single-service", "empty", "override-blank", "override-port", "override-env", "override-config"] {
            assert_translated(compose_template_title(Locale::EnUs, id), compose_template_title(Locale::ZhTw, id), id);
        }
        assert_translated(compose_template_title(Locale::EnUs, "other"), compose_template_title(Locale::ZhTw, "other"), "fallback");
        for problem in [ProjectNameProblem::Invalid, ProjectNameProblem::Taken] {
            assert_translated(
                project_name_problem_text(Locale::EnUs, problem),
                project_name_problem_text(Locale::ZhTw, problem),
                "project name",
            );
        }
        for problem in [FileNameProblem::Invalid, FileNameProblem::Taken] {
            assert_translated(
                file_name_problem_text(Locale::EnUs, problem),
                file_name_problem_text(Locale::ZhTw, problem),
                "file name",
            );
        }
    }

    #[test]
    fn every_action_phase_and_policy_has_both_texts() {
        let actions = [
            ComposeAction::Up { build: false, pull: PullPolicy::Missing, recreate: Recreate::Auto, remove_orphans: false },
            ComposeAction::Down { volumes: false, remove_orphans: false },
            ComposeAction::Stop,
            ComposeAction::Start,
            ComposeAction::Restart,
            ComposeAction::Pull,
            ComposeAction::Ps,
            ComposeAction::Config { quiet: false },
            ComposeAction::Logs { tail: 200 },
        ];
        for action in &actions {
            assert_translated(compose_action_name(Locale::EnUs, action), compose_action_name(Locale::ZhTw, action), "action");
        }
        let running = [ComposePhase::Running(ComposeAction::Stop), ComposePhase::Done(0), ComposePhase::Failed(ComposeError::Cancelled)];
        for phase in &running {
            assert_translated(&compose_phase_text(Locale::EnUs, phase), &compose_phase_text(Locale::ZhTw, phase), "phase");
        }
        assert_eq!(compose_phase_text(Locale::EnUs, &ComposePhase::Idle), "");
        for policy in [PullPolicy::Missing, PullPolicy::Always, PullPolicy::Never] {
            assert_translated(pull_policy_label(Locale::EnUs, policy), pull_policy_label(Locale::ZhTw, policy), "policy");
        }
    }

    #[test]
    fn every_delete_text_and_the_preview_problem_have_both_texts() {
        let failures = [
            DeleteFailure::Stop(ComposeError::Cancelled),
            DeleteFailure::Files(ComposeProjectError::Engine("busy".into())),
        ];
        for failure in &failures {
            assert_translated(&delete_failure_text(Locale::EnUs, failure), &delete_failure_text(Locale::ZhTw, failure), "delete");
        }
        assert_translated(&delete_done_text(Locale::EnUs, "app"), &delete_done_text(Locale::ZhTw, "app"), "deleted");
        assert!(delete_done_text(Locale::EnUs, "app").contains("app"));
        let with_line = ComposeProblem { line: Some(12), text: "bad indent".into() };
        assert_eq!(preview_problem_text(Locale::EnUs, &with_line), "Line 12: bad indent");
        assert_eq!(preview_problem_text(Locale::ZhTw, &with_line), "第 12 行：bad indent");
        let no_line = ComposeProblem { line: None, text: "gone".into() };
        assert_eq!(preview_problem_text(Locale::EnUs, &no_line), "gone");
    }
}

#[cfg(test)]
mod dock_text_tests {
    use super::*;
    use dockerkit::open_link::LinkProblem;

    #[test]
    fn every_dock_label_has_a_zh_tw_text_that_differs_from_the_english() {
        for label in DockLabel::ALL {
            let (en, zh) = (dock_label(Locale::EnUs, *label), dock_label(Locale::ZhTw, *label));
            assert!(!en.is_empty() && !zh.is_empty(), "{label:?}: empty text");
            assert_ne!(en, zh, "{label:?}: the zh-TW text must differ from the en-US one");
        }
    }

    #[test]
    fn the_link_problems_read_in_both_languages() {
        for problem in [LinkProblem::Empty, LinkProblem::TooLong, LinkProblem::NotWebLink, LinkProblem::HasSpace] {
            let (en, zh) = (link_problem_text(Locale::EnUs, problem), link_problem_text(Locale::ZhTw, problem));
            assert!(!en.is_empty() && !zh.is_empty(), "{problem:?}");
            assert_ne!(en, zh, "{problem:?}");
        }
        assert!(link_problem_text(Locale::EnUs, LinkProblem::NotWebLink).contains("http://"));
    }

    #[test]
    fn the_dock_notices_name_their_subject_in_both_languages() {
        let url = "http://localhost:8082/";
        assert_eq!(opened_link_text(Locale::EnUs, url), "Opened http://localhost:8082/ in Firefox.");
        assert!(opened_link_text(Locale::ZhTw, url).contains(url));
        assert!(link_failed_text(Locale::EnUs, "no such container").contains("no such container"));
        assert!(link_failed_text(Locale::ZhTw, "no such container").contains("no such container"));
        let path = "/data/settings.json";
        assert!(settings_save_failed_text(Locale::EnUs, path, "read-only file system").contains(path));
        assert!(settings_save_failed_text(Locale::ZhTw, path, "read-only file system").contains("read-only file system"));
        assert!(settings_read_failed_text(Locale::EnUs, path, "denied").contains("defaults"));
        assert!(settings_read_failed_text(Locale::ZhTw, path, "denied").contains(path));
    }

    #[test]
    fn the_gallery_says_the_engine_is_not_answering_inside_the_dock_and_keeps_its_own_wording_elsewhere() {
        assert_eq!(
            gallery_stopped_text(Locale::EnUs, true),
            "The engine is not answering. Try again in a moment."
        );
        assert!(!gallery_stopped_text(Locale::EnUs, true).contains("stopped"), "the dock is inside the engine");
        assert_eq!(
            gallery_stopped_text(Locale::EnUs, false),
            "Docker is stopped. Running an app starts it automatically."
        );
        assert_ne!(gallery_stopped_text(Locale::ZhTw, true), gallery_stopped_text(Locale::ZhTw, false));
        assert_eq!(gallery_stopped_text(Locale::EnUs, true), dock_label(Locale::EnUs, DockLabel::EngineNotAnswering));
    }

    #[test]
    fn the_scale_labels_are_the_percentages() {
        assert_eq!(scale_choice_text(100), "100%");
        assert_eq!(scale_choice_text(200), "200%");
    }

    fn assert_translated(en: &str, zh: &str, what: &str) {
        assert!(!en.is_empty() && !zh.is_empty(), "{what}: empty text");
        assert_ne!(en, zh, "{what}: the zh-TW text must differ from the en-US one");
    }

    #[test]
    fn every_cleanup_label_has_a_zh_tw_text() {
        for label in CleanupLabel::ALL {
            assert_translated(
                cleanup_label(Locale::EnUs, *label),
                cleanup_label(Locale::ZhTw, *label),
                &format!("{label:?}"),
            );
        }
    }

    #[test]
    fn every_cleanup_reason_and_failure_has_both_texts() {
        use dockerkit::image_cleanup::DOCK_BUILD_REPO;
        let reasons = [
            Reason::Dangling,
            Reason::Superseded { repo: "myvm/dock".to_owned() },
            Reason::Superseded { repo: DOCK_BUILD_REPO.to_owned() },
        ];
        for reason in &reasons {
            assert_translated(
                &cleanup_reason_text(Locale::EnUs, reason),
                &cleanup_reason_text(Locale::ZhTw, reason),
                &format!("{reason:?}"),
            );
        }
        assert!(cleanup_reason_text(Locale::EnUs, &reasons[1]).contains("myvm/dock"));
        assert!(cleanup_reason_text(Locale::ZhTw, &reasons[1]).contains("myvm/dock"));
        let in_use = RemoveFailure::InUse;
        assert_translated(
            &cleanup_failure_text(Locale::EnUs, &in_use),
            &cleanup_failure_text(Locale::ZhTw, &in_use),
            "InUse",
        );
        let engine = RemoveFailure::Engine("Docker said: no such image".into());
        assert_eq!(cleanup_failure_text(Locale::EnUs, &engine), "Docker said: no such image");
        assert_eq!(cleanup_failure_text(Locale::ZhTw, &engine), "Docker said: no such image");
    }

    #[test]
    fn the_cleanup_sentences_carry_their_numbers_in_both_locales() {
        assert_eq!(cleanup_selected_text(Locale::EnUs, 1, 300 << 20), "1 image selected, up to 300 MB.");
        assert_eq!(cleanup_selected_text(Locale::EnUs, 3, 0), "3 images selected, up to 0 MB.");
        assert_eq!(cleanup_selected_text(Locale::ZhTw, 3, 1 << 20), "已選 3 個映像檔，最多 1 MB。");
        assert_eq!(cleanup_confirm_title(Locale::EnUs, 2, 750 << 20), "Remove 2 images (up to 750 MB)?");
        assert_eq!(cleanup_confirm_title(Locale::ZhTw, 2, 750 << 20), "移除 2 個映像檔（最多 750 MB）？");
        assert!(cleanup_load_failed_text(Locale::ZhTw, "no engine").contains("no engine"));
        assert_eq!(cleanup_load_failed_text(Locale::EnUs, "no engine"), "Could not read the images: no engine");
        let summary = Summary { removed: 2, failed: 1, freed: 1 << 30 };
        assert_eq!(
            cleanup_summary_text(Locale::EnUs, &summary),
            "Removed 2 images, freeing up to 1024 MB. 1 image could not be removed."
        );
        assert_eq!(
            cleanup_summary_text(Locale::ZhTw, &Summary { removed: 1, failed: 0, freed: 2 << 20 }),
            "已移除 1 個映像檔，最多釋出 2 MB。"
        );
        assert_eq!(
            cleanup_summary_text(Locale::EnUs, &Summary { removed: 1, failed: 0, freed: 2 << 20 }),
            "Removed 1 image, freeing up to 2 MB."
        );
    }

    #[test]
    fn every_cleanup_row_status_has_a_text_in_both_locales() {
        let statuses = [
            RowStatus::Waiting,
            RowStatus::Removing,
            RowStatus::Removed,
            RowStatus::Failed(RemoveFailure::InUse),
        ];
        for status in &statuses {
            assert_translated(
                &cleanup_row_status_text(Locale::EnUs, status),
                &cleanup_row_status_text(Locale::ZhTw, status),
                &format!("{status:?}"),
            );
        }
    }
}

#[cfg(test)]
mod desktop_and_drop_tests {
    use super::*;
    use dockerkit::drop_copy::{MAX_DROP_BYTES, Placed, Skipped, SkipReason};

    #[test]
    fn every_desktop_error_reads_in_both_languages_and_differs() {
        for error in [
            ViewError::NotRunning,
            ViewError::Unauthorized,
            ViewError::Disabled,
            ViewError::Timeout,
            ViewError::Other,
        ] {
            let (en, zh) = (desktop_error_text(Locale::EnUs, error), desktop_error_text(Locale::ZhTw, error));
            assert!(!en.is_empty() && !zh.is_empty(), "{error:?}");
            assert_ne!(en, zh, "{error:?}");
            assert!(en.ends_with('.') && zh.ends_with('。'), "one plain sentence: {error:?}");
        }
    }

    #[test]
    fn every_drop_error_reads_in_both_languages_and_differs() {
        let errors = [
            DropError::NotRunning,
            DropError::NoDock,
            DropError::InboxNotFolder,
            DropError::NothingToCopy,
            DropError::TooLarge { limit: MAX_DROP_BYTES },
            DropError::Engine("boom".to_owned()),
        ];
        for error in &errors {
            let (en, zh) = (drop_error_text(Locale::EnUs, error), drop_error_text(Locale::ZhTw, error));
            assert!(!en.is_empty() && !zh.is_empty(), "{error:?}");
            assert_ne!(en, zh, "{error:?}");
        }
        assert!(drop_error_text(Locale::EnUs, &DropError::TooLarge { limit: MAX_DROP_BYTES }).contains("512 MB"));
        assert!(drop_error_text(Locale::ZhTw, &DropError::Engine("boom".into())).contains("boom"));
    }

    #[test]
    fn the_drop_result_names_its_counts_and_its_renames_and_refusals_in_both_languages() {
        let plan = CopyPlan {
            dirs: vec![],
            files: vec![dockerkit::drop_copy::PlannedFile { item: 0, tar_name: "srv/myvm/inbox/a".into(), size: 1 << 20 }],
            placed: vec![Placed { root: 0, name: "a (2).txt".into(), renamed_from: Some("a.txt".into()) }],
            skipped: vec![Skipped { root: "l".into(), rel: String::new(), reason: SkipReason::Link }],
            bytes: 1 << 20,
        };
        let en = drop_result_text(Locale::EnUs, &Ok(plan.clone()));
        assert!(en.contains("Copied 1 item") && en.contains("1 files") && en.contains("1 MB"), "{en}");
        assert!(en.contains("1 renamed") && en.contains("1 refused"), "{en}");
        let zh = drop_result_text(Locale::ZhTw, &Ok(plan));
        assert!(zh.contains("1 個項目") && zh.contains("已改名 1 個") && zh.contains("已略過 1 個"), "{zh}");
        assert_ne!(en, zh);
    }

    #[test]
    fn the_drop_progress_and_hint_read_in_both_languages() {
        assert_ne!(drop_hint_text(Locale::EnUs), drop_hint_text(Locale::ZhTw));
        assert_eq!(drop_progress_text(Locale::EnUs, 1), "Copying 1 item to the inbox…");
        assert!(drop_progress_text(Locale::EnUs, 3).contains('3'));
        assert!(drop_progress_text(Locale::ZhTw, 3).contains('3'));
    }

    #[test]
    fn the_desktop_labels_are_listed_for_the_completeness_test() {
        for label in [
            DockLabel::DesktopButton,
            DockLabel::DesktopWindows,
            DockLabel::DesktopNoWindows,
            DockLabel::DesktopLoading,
            DockLabel::DesktopPicture,
            DockLabel::DesktopPictureBad,
            DockLabel::DesktopRefreshHint,
        ] {
            assert!(DockLabel::ALL.contains(&label), "{label:?} is not in DockLabel::ALL");
        }
    }
}
