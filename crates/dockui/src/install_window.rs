//! The install window (doc section 3.9, phase 2b slice C2): one window per container that installs packages inside it
//! with the container's own package manager, streams the output, and offers to commit the result. The rules are in
//! [`dockerkit::pkgmgr`]; this module draws them and runs the engine calls on background tasks, as the other windows do.
//!
//! The install stops the output when Cancel is pressed; the command may still finish in the container (the engine does
//! not stop it), and the window says so.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{self, RichText, TextEdit};

use dockerkit::api::{OutputLine, Stream};
use dockerkit::pkgmgr::{self, InstallOutcome, InstallSession, Manager, Phase, PkgError};

use crate::docker_apps_ui::{AppsRequest, Task};
use crate::i18n::{self, Locale};
use crate::theme;

/// The package manager detection, when it ends.
type DetectTask = Task<(), Result<Manager, PkgError>>;
/// The install, streaming output lines while it runs.
type InstallTask = Task<OutputLine, Result<InstallOutcome, PkgError>>;

fn spawn_detect(ctx: &egui::Context, port: u16, id: &str) -> DetectTask {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| Ok(pkgmgr::detect(&pkgmgr::Live { port }, &id)))
}

/// A task that failed inside its worker thread is an engine error for the session.
fn flatten<T>(done: Result<Result<T, PkgError>, String>) -> Result<T, PkgError> {
    done.unwrap_or_else(|message| Err(PkgError::Engine(message)))
}

/// One container's install window and the state behind it.
pub struct InstallWindow {
    id: String,
    name: String,
    port: u16,
    session: InstallSession,
    /// The package manager found in the container, once detection worked.
    manager: Option<Manager>,
    /// The package box: names separated by spaces or commas.
    draft: String,
    detect: Option<DetectTask>,
    install: Option<InstallTask>,
    /// Set by Cancel; the install's output loop reads it between chunks.
    cancel: Arc<AtomicBool>,
    /// Whether the window stays open. The close button clears it, except while an install runs.
    open: bool,
    /// Requests for the other windows, taken by the Docker panel through [`InstallWindow::take_requests`].
    outbox: Vec<AppsRequest>,
}

impl InstallWindow {
    /// A window for container `id` (called `name`), detecting its package manager now.
    pub fn start(ctx: &egui::Context, port: u16, id: String, name: &str) -> Self {
        let mut session = InstallSession::new();
        session.start_detect();
        let detect = spawn_detect(ctx, port, &id);
        Self {
            id,
            name: name.to_owned(),
            port,
            session,
            manager: None,
            draft: String::new(),
            detect: Some(detect),
            install: None,
            cancel: Arc::new(AtomicBool::new(false)),
            open: true,
            outbox: Vec::new(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Show the window again, when it was closed.
    pub fn raise(&mut self) {
        self.open = true;
    }

    /// The requests this window made (to commit the container once the install has worked).
    pub fn take_requests(&mut self) -> Vec<AppsRequest> {
        std::mem::take(&mut self.outbox)
    }

    /// Collect the finished detection and the install's output, once per frame.
    pub fn poll(&mut self) {
        if let Some(mut task) = self.detect.take() {
            match task.drain().1 {
                None => self.detect = Some(task),
                Some(done) => {
                    let result = flatten(done);
                    if let Ok(manager) = &result {
                        self.manager = Some(*manager);
                    }
                    self.session.detected(result);
                }
            }
        }
        if let Some(mut task) = self.install.take() {
            let (lines, done) = task.drain();
            for line in lines {
                self.session.line(line);
            }
            match done {
                None => self.install = Some(task),
                Some(done) => self.session.finished(flatten(done)),
            }
        }
    }

    /// Start an install of the packages in the box. Checked by [`InstallSession::can_start`] first.
    fn start_install(&mut self, ctx: &egui::Context) {
        let packages = pkgmgr::parse_package_list(&self.draft);
        let Ok((manager, _steps)) = self.session.start_install(&packages) else { return };
        self.cancel = Arc::new(AtomicBool::new(false));
        let flag = self.cancel.clone();
        let (id, port) = (self.id.clone(), self.port);
        self.install = Some(Task::spawn(ctx, move |progress| {
            let cancelled = move || flag.load(Ordering::Relaxed);
            Ok(pkgmgr::run_install(
                &pkgmgr::Live { port },
                &id,
                manager,
                &packages,
                &mut |line| progress(line),
                &cancelled,
            ))
        }));
    }

    /// Draw the window. It stays open while an install runs, even if its close button is clicked.
    pub fn show(&mut self, ctx: &egui::Context) {
        let l = i18n::locale_ctx(ctx);
        let title = match l {
            Locale::EnUs => format!("Install packages · {}", self.name),
            Locale::ZhTw => format!("安裝套件 · {}", self.name),
        };
        let screen = ctx.screen_rect();
        let busy = self.install.is_some();
        let mut open = self.open;
        egui::Window::new(title)
            .id(egui::Id::new(("myvm-install", self.id.as_str())))
            .open(&mut open)
            .collapsible(false)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .default_size([640.0_f32.min(screen.width() - 40.0), 540.0_f32.min(screen.height() - 60.0)])
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 60.0)
            .show(ctx, |ui| self.body(ui, ctx, l));
        self.open = (open && self.open) || busy;
    }

    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        if let Phase::Failed(PkgError::NotRunning) = self.session.phase() {
            ui.colored_label(pal.amber, i18n::pkg_error_text(l, &PkgError::NotRunning));
            ui.add_space(6.0);
            if ui.button(l.pick("Close", "關閉")).clicked() {
                self.open = false;
            }
            return;
        }

        // The package manager line, or the detection state.
        ui.horizontal(|ui| match (self.session.phase(), self.manager) {
            (Phase::Idle | Phase::Detecting, _) => {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(l.pick("Finding the package manager…", "正在確認套件管理程式…"));
            }
            (_, Some(manager)) => {
                ui.label(RichText::new(l.pick("Package manager:", "套件管理程式：")).color(pal.secondary));
                ui.label(RichText::new(manager.name()).monospace().strong());
            }
            (_, None) => {}
        });
        if let Phase::Failed(error) = self.session.phase()
            && !matches!(error, PkgError::NotRunning)
        {
            ui.colored_label(pal.red, i18n::pkg_error_text(l, error));
            if ui.button(l.pick("Find it again", "重新確認")).clicked() && self.session.start_detect() {
                self.detect = Some(spawn_detect(ctx, self.port, &self.id));
            }
        }

        ui.add_space(6.0);
        let running = self.session.can_cancel();
        ui.label(RichText::new(l.pick("Packages (separated by spaces or commas)", "套件（以空白或逗號分隔）")).small());
        ui.horizontal(|ui| {
            ui.add_enabled(
                !running,
                TextEdit::singleline(&mut self.draft).hint_text("jq curl nano").desired_width(360.0),
            );
            let can_start = self.session.can_start(&self.draft);
            let install = egui::Button::new(RichText::new(l.pick("Install", "安裝")).strong().color(pal.on_accent)).fill(pal.accent);
            if ui.add_enabled(can_start, install).clicked() {
                self.start_install(ctx);
            }
            if ui.add_enabled(running, egui::Button::new(l.pick("Cancel", "取消"))).clicked() {
                self.cancel.store(true, Ordering::Relaxed);
            }
        });
        if !self.draft.trim().is_empty()
            && let Some(problem) = pkgmgr::draft_problem(&self.draft)
        {
            ui.colored_label(pal.red, i18n::pkg_error_text(l, &problem));
        }
        if running {
            ui.label(RichText::new(i18n::install_cancel_note(l)).small().color(pal.muted));
        }
        ui.label(RichText::new(i18n::install_persist_note(l)).small().color(pal.secondary));

        ui.add_space(6.0);
        self.status(ui, l);
        ui.add_space(4.0);
        self.log(ui, l);

        ui.separator();
        ui.horizontal(|ui| {
            if self.session.can_commit() && ui.button(l.pick("Commit these changes…", "提交這些變更…")).clicked() {
                self.outbox.push(AppsRequest::CommitContainer { id: self.id.clone(), name: self.name.clone() });
            }
            let back = matches!(self.session.phase(), Phase::Done(_) | Phase::Failed(_));
            if back && ui.button(l.pick("Edit the package list", "修改套件清單")).clicked()
                && let Some(manager) = self.manager
            {
                self.session.ready_again(manager);
            }
            if ui.add_enabled(!running, egui::Button::new(l.pick("Close", "關閉"))).clicked() {
                self.open = false;
            }
        });
    }

    /// The line under the box: running, done, or the failure with its step.
    fn status(&self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        match self.session.phase() {
            Phase::Running => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.strong(l.pick("Installing…", "正在安裝…"));
                });
            }
            Phase::Done(outcome) => {
                ui.horizontal(|ui| {
                    icons_check(ui, pal.green);
                    ui.strong(i18n::install_done_text(l, outcome.steps_run));
                });
            }
            Phase::Failed(PkgError::StepFailed { step_index, exit_code }) => {
                ui.colored_label(
                    pal.red,
                    i18n::install_step_failed_text(l, self.manager, *step_index, *exit_code),
                );
            }
            // Already shown above when it came from detection; an install failure is shown here.
            Phase::Failed(error) if !matches!(error, PkgError::NotRunning) && self.manager.is_some() => {
                ui.colored_label(pal.red, i18n::pkg_error_text(l, error));
            }
            _ => {}
        }
    }

    /// The output of the install, monospace, following the end while it runs.
    fn log(&self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        let log = self.session.log();
        if log.dropped() > 0 {
            ui.label(RichText::new(i18n::log_dropped_text(l, log.dropped())).small().color(pal.muted));
        }
        egui::ScrollArea::vertical()
            .max_height(220.0)
            .min_scrolled_height(160.0)
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if log.is_empty() {
                    ui.label(RichText::new(l.pick("The output appears here.", "輸出會顯示在這裡。")).small().color(pal.muted));
                }
                for line in log.iter() {
                    let color = match line.stream {
                        Stream::Stdout => pal.text,
                        Stream::Stderr => pal.secondary,
                    };
                    ui.label(RichText::new(&line.text).monospace().color(color));
                }
            });
    }
}

/// A green tick, drawn with the shared icon.
fn icons_check(ui: &mut egui::Ui, tint: egui::Color32) {
    crate::icons::inline(ui, crate::icons::Icon::Check, 16.0, tint);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;

    fn window() -> InstallWindow {
        InstallWindow {
            id: "a".repeat(64),
            name: "web".to_owned(),
            port: 1,
            session: InstallSession::new(),
            manager: None,
            draft: String::new(),
            detect: None,
            install: None,
            cancel: Arc::new(AtomicBool::new(false)),
            open: true,
            outbox: Vec::new(),
        }
    }

    fn draw(ctx: &egui::Context, window: &mut InstallWindow) {
        let _ = ctx.run(egui::RawInput::default(), |ctx| window.show(ctx));
    }

    /// A window whose detection found `manager`, with the phase set up by the caller.
    fn ready(manager: Manager) -> InstallWindow {
        let mut w = window();
        w.session.start_detect();
        w.session.detected(Ok(manager));
        w.manager = Some(manager);
        w
    }

    #[test]
    fn every_screen_renders_in_both_locales_and_themes_without_panicking() {
        let ctx = egui::Context::default();
        for theme in [Theme::Dark, Theme::Light] {
            theme::apply(&ctx, theme);
            for locale in [Locale::EnUs, Locale::ZhTw] {
                i18n::set_locale(&ctx, locale);
                // Detecting, not running, ready with a bad box, a finished install, and each failure.
                let mut w = window();
                draw(&ctx, &mut w);
                let mut w = window();
                w.session.start_detect();
                w.session.detected(Err(PkgError::NotRunning));
                draw(&ctx, &mut w);
                let mut w = window();
                w.session.start_detect();
                w.session.detected(Err(PkgError::NoManager));
                draw(&ctx, &mut w);
                let mut w = ready(Manager::AptGet);
                w.draft = "jq ;rm".to_owned();
                draw(&ctx, &mut w);
                w.draft = "jq".to_owned();
                draw(&ctx, &mut w);
                let (_, _steps) = w.session.start_install(&["jq".to_owned()]).unwrap();
                w.session.line(OutputLine { stream: Stream::Stdout, text: "Reading package lists".into() });
                w.session.line(OutputLine { stream: Stream::Stderr, text: "W: warning".into() });
                draw(&ctx, &mut w);
                w.session.finished(Ok(InstallOutcome { steps_run: 2, exit_code: 0 }));
                draw(&ctx, &mut w);
                assert!(w.outbox.is_empty(), "drawing asks for nothing by itself");
                let mut w = ready(Manager::Apk);
                w.session.start_install(&["jq".to_owned()]).unwrap();
                w.session.finished(Err(PkgError::StepFailed { step_index: 0, exit_code: 1 }));
                draw(&ctx, &mut w);
                let mut w = ready(Manager::Dnf);
                w.session.start_install(&["jq".to_owned()]).unwrap();
                w.session.finished(Err(PkgError::Cancelled));
                draw(&ctx, &mut w);
            }
        }
    }

    #[test]
    fn the_window_stays_open_while_an_install_runs_and_the_commit_request_is_queued_after_success() {
        let ctx = egui::Context::default();
        let mut w = ready(Manager::Apk);
        w.draft = "jq".to_owned();
        w.session.start_install(&["jq".to_owned()]).unwrap();
        w.install = Some(Task::spawn(&ctx, |_| Ok(Err(PkgError::Cancelled))));
        w.open = false;
        draw(&ctx, &mut w);
        assert!(w.is_open(), "an install in progress keeps the window open");

        w.install = None;
        w.session.finished(Ok(InstallOutcome { steps_run: 1, exit_code: 0 }));
        draw(&ctx, &mut w);
        assert!(w.take_requests().is_empty(), "the commit request waits for the button, not the drawing");
        w.outbox.push(AppsRequest::CommitContainer { id: w.id.clone(), name: w.name.clone() });
        let requests = w.take_requests();
        assert!(matches!(&requests[0], AppsRequest::CommitContainer { name, .. } if name == "web"));
        assert!(w.take_requests().is_empty(), "requests are taken once");
    }

    #[test]
    fn a_container_that_is_not_running_gets_the_hint_and_no_form() {
        let ctx = egui::Context::default();
        let mut w = window();
        w.session.start_detect();
        w.session.detected(Err(PkgError::NotRunning));
        assert!(!w.session.can_start("jq"), "no install can start without a manager");
        draw(&ctx, &mut w);
        assert!(w.session.manager().is_none());
    }

    #[test]
    fn the_package_box_refuses_a_bad_name_before_any_install() {
        let mut w = ready(Manager::Apk);
        w.draft = "jq -rf".to_owned();
        assert!(!w.session.can_start(&w.draft));
        // The same check `start_install` makes before it starts a worker: the refused names leave the box ready.
        let packages = pkgmgr::parse_package_list(&w.draft);
        assert!(w.session.start_install(&packages).is_err());
        assert!(w.session.can_install(), "the box stays ready");
    }
}
