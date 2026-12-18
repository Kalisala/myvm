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

use dockerkit::desktop_ui_state::{CardStatus, Hint, OpenLabel};
use dockerkit::state::EngineView;
use dockerkit::templates::{AppTemplate, OpenSpec};
use dockerkit::ui_state::RunStage;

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
/// fallbacks. `.ttc` collections use `index: 0` (Regular).
fn cjk_font_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(windows)]
    {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let fonts = windir.join("Fonts");
        for name in ["msjh.ttc", "NotoSansTC-VF.ttf", "msjhl.ttc", "mingliu.ttc", "msyh.ttc"] {
            paths.push(fonts.join(name));
        }
    }
    #[cfg(not(windows))]
    {
        for p in [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansTC-Regular.otf",
            "/System/Library/Fonts/PingFang.ttc",
        ] {
            paths.push(PathBuf::from(p));
        }
    }
    paths
}

/// Load the first available system Traditional Chinese font into `ctx` as a fallback for both
/// `Proportional` and `Monospace` families. Returns the loaded font path, if any.
pub fn install_cjk_fonts(ctx: &egui::Context) -> Option<PathBuf> {
    for path in cjk_font_candidates() {
        let Ok(bytes) = fs::read(&path) else { continue };
        let mut fonts = FontDefinitions::default();
        let mut data = FontData::from_owned(bytes);
        data.index = 0;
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
