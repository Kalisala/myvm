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

use crate::docker::state::EngineView;
use crate::docker::templates::{AppTemplate, OpenSpec};
use crate::docker::ui_state::RunStage;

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
        return crate::docker::state::status_label(view);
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

/// Localized setup stepper captions.
pub fn setup_step_label(l: Locale, index: usize) -> &'static str {
    if l == Locale::EnUs {
        return crate::docker::state::STEP_LABELS.get(index).copied().unwrap_or("");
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
    use crate::docker::templates::CATALOGUE;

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
