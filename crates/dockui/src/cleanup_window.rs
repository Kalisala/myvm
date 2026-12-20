//! The image cleanup window (doc 3a-2): the MyVM images that no container uses and that are not the newest of their build,
//! with a checkbox each. It removes the ticked ones after a confirm step, dock images before desktop images, one at a time.
//! It is opened from "Clean up…" in the Images header of the Docker panel and of the dock. The rules are in
//! [`dockerkit::image_cleanup`]; this module draws them and runs the engine calls on background tasks.
//!
//! The removals never force: the engine refuses an image a container still uses, and that row says so while the others
//! go on.

use eframe::egui::{self, Button, Checkbox, RichText};

use dockerkit::api;
use dockerkit::hub::now_unix;
use dockerkit::image_cleanup::{self, CleanupPlan, CleanupState, Group, Phase, Row, RowStatus};
use dockerkit::ui_state::size_mib;

use crate::docker_apps_ui::Task;
use crate::i18n::{self, CleanupLabel, Locale};
use crate::icons::{self, Icon};
use crate::theme;

/// What a removal reports as it goes: the row that starts, and the row's outcome.
pub enum RemoveEvent {
    Started(String),
    Finished(String, Result<(), String>),
}

type LoadTask = Task<(), CleanupPlan>;
type RemoveTask = Task<RemoveEvent, ()>;

/// Read the images and the containers, and plan what to offer. Runs on a background thread.
fn spawn_load(ctx: &egui::Context, port: u16) -> LoadTask {
    Task::spawn(ctx, move |_| {
        let images = api::list_images(port)?;
        let containers = api::all_containers(port)?;
        Ok(image_cleanup::plan_cleanup(&images, &containers))
    })
}

/// Remove the images in `ids`, in order, one at a time. A failure is reported for its row and the run goes on.
fn spawn_remove(ctx: &egui::Context, port: u16, ids: Vec<String>) -> RemoveTask {
    Task::spawn(ctx, move |progress| {
        for id in ids {
            progress(RemoveEvent::Started(id.clone()));
            let outcome = api::remove_image(port, &id, false);
            progress(RemoveEvent::Finished(id, outcome));
        }
        Ok(())
    })
}

/// The image cleanup window and the state behind it.
pub struct CleanupWindow {
    port: u16,
    state: CleanupState,
    load: Option<LoadTask>,
    remove: Option<RemoveTask>,
    /// Whether the window stays open. Clearing it closes the window, except while a removal runs.
    open: bool,
    /// Set once a removal has removed an image, so the Images list is read again.
    images_changed: bool,
}

impl CleanupWindow {
    /// A window that reads the engine now. Until the read finishes the window shows that it is reading.
    pub fn start(ctx: &egui::Context, port: u16) -> Self {
        Self {
            port,
            state: CleanupState::loading(),
            load: Some(spawn_load(ctx, port)),
            remove: None,
            open: true,
            images_changed: false,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Show the window again, when it was closed.
    pub fn raise(&mut self) {
        self.open = true;
    }

    /// Whether an image was removed since the last call, so the caller can read the Images list again.
    pub fn take_images_changed(&mut self) -> bool {
        std::mem::take(&mut self.images_changed)
    }

    /// Collect the finished reads and the removal events, once per frame.
    pub fn poll(&mut self) {
        if let Some(mut task) = self.load.take() {
            match task.drain().1 {
                None => self.load = Some(task),
                Some(Ok(plan)) => self.state.set_plan(plan),
                Some(Err(reason)) => self.state.set_load_failed(reason),
            }
        }
        if let Some(mut task) = self.remove.take() {
            let (events, done) = task.drain();
            for event in events {
                match event {
                    RemoveEvent::Started(id) => self.state.mark_started(&id),
                    RemoveEvent::Finished(id, outcome) => {
                        if outcome.is_ok() {
                            self.images_changed = true;
                        }
                        self.state.mark_finished(&id, outcome);
                    }
                }
            }
            match done {
                None => self.remove = Some(task),
                Some(result) => self.state.finish(result.err().as_deref()),
            }
        }
    }

    /// Draw the window. It stays open while a removal runs, even when its close button or Esc is used.
    pub fn show(&mut self, ctx: &egui::Context) {
        let l = i18n::locale_ctx(ctx);
        let busy = self.state.is_busy();
        let mut open = self.open;
        if !busy && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            open = false;
        }
        let screen = ctx.screen_rect();
        let mut close = false;
        egui::Window::new(i18n::cleanup_label(l, CleanupLabel::Title))
            .id(egui::Id::new("myvm-image-cleanup"))
            .open(&mut open)
            .collapsible(false)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .default_size([760.0_f32.min(screen.width() - 40.0), 540.0_f32.min(screen.height() - 60.0)])
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 60.0)
            .show(ctx, |ui| {
                close = self.body(ui, ctx, l);
            });
        self.open = (open && !close) || busy;
    }

    /// The window's contents. Returns true when the Close button was pressed.
    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) -> bool {
        let pal = theme::palette(ui);
        let phase = self.state.phase().clone();
        ui.label(RichText::new(i18n::cleanup_label(l, CleanupLabel::Intro)).color(pal.secondary));
        ui.add_space(6.0);
        match phase {
            Phase::Loading => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(i18n::cleanup_label(l, CleanupLabel::Reading));
                });
            }
            Phase::LoadFailed(reason) => {
                ui.colored_label(pal.red, i18n::cleanup_load_failed_text(l, &reason));
            }
            Phase::Ready | Phase::Confirming | Phase::Removing | Phase::Finished => {
                if self.state.rows().is_empty() {
                    ui.label(RichText::new(i18n::cleanup_label(l, CleanupLabel::NothingToClean)).color(pal.secondary));
                } else {
                    self.list(ui, l, phase == Phase::Ready);
                }
                ui.add_space(6.0);
                self.footer(ui, ctx, l, &phase);
            }
        }
        let busy = self.state.is_busy();
        ui.add_space(4.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_enabled(!busy, Button::new(i18n::cleanup_label(l, CleanupLabel::Close))).clicked()
        })
        .inner
    }

    /// The list: MyVM images first, then the untagged layers in their own group, off by default.
    fn list(&mut self, ui: &mut egui::Ui, l: Locale, editable: bool) {
        let pal = theme::palette(ui);
        let view = GridView { l, now: now_unix(), editable };
        let rows: Vec<Row> = self.state.rows().to_vec();
        let mut toggles = Vec::new();

        egui::ScrollArea::vertical().max_height(340.0).auto_shrink([false, false]).show(ui, |ui| {
            let ours: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].item.group == Group::Ours).collect();
            let dangling: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].item.group == Group::Dangling).collect();
            row_grid(ui, "myvm_image_cleanup_ours", &rows, &ours, view, &mut toggles);
            if !dangling.is_empty() {
                ui.add_space(8.0);
                ui.separator();
                ui.strong(i18n::cleanup_label(l, CleanupLabel::DanglingGroup));
                ui.label(RichText::new(i18n::cleanup_label(l, CleanupLabel::DanglingNote)).small().color(pal.secondary));
                row_grid(ui, "myvm_image_cleanup_dangling", &rows, &dangling, view, &mut toggles);
            }
        });
        for index in toggles {
            self.state.toggle(index);
        }
    }

    /// The line under the list, the buttons, and the confirm step or the progress.
    fn footer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, phase: &Phase) {
        let pal = theme::palette(ui);
        match phase {
            Phase::Ready => {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(i18n::cleanup_selected_text(
                            l,
                            self.state.selected_count(),
                            self.state.selected_size(),
                        ))
                        .color(pal.secondary),
                    );
                    let remove = ui.add_enabled(
                        self.state.can_remove(),
                        Button::new(i18n::cleanup_label(l, CleanupLabel::Remove)),
                    );
                    if remove.clicked() {
                        self.state.ask_remove();
                    }
                });
            }
            Phase::Confirming => {
                ui.colored_label(
                    pal.amber,
                    i18n::cleanup_confirm_title(l, self.state.selected_count(), self.state.selected_size()),
                );
                ui.label(RichText::new(i18n::cleanup_label(l, CleanupLabel::ConfirmNote)).color(pal.amber));
                ui.horizontal(|ui| {
                    if icons::icon_button(ui, Icon::Trash, i18n::cleanup_label(l, CleanupLabel::ConfirmRemove), pal.amber)
                        .clicked()
                        && let Some(ids) = self.state.start_removal()
                    {
                        self.remove = Some(spawn_remove(ctx, self.port, ids));
                    }
                    if ui.button(i18n::cleanup_label(l, CleanupLabel::Back)).clicked() {
                        self.state.back();
                    }
                });
            }
            Phase::Removing => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(RichText::new(i18n::cleanup_label(l, CleanupLabel::Running)).color(pal.secondary));
                });
            }
            Phase::Finished => {
                let summary = self.state.summary();
                let tone = if summary.failed > 0 { pal.amber } else { pal.green };
                ui.colored_label(tone, i18n::cleanup_summary_text(l, &summary));
            }
            Phase::Loading | Phase::LoadFailed(_) => {}
        }
    }
}

/// What a grid of rows needs besides the rows: the language, the time (for the ages), and whether the checkboxes work.
#[derive(Clone, Copy)]
struct GridView {
    l: Locale,
    now: u64,
    editable: bool,
}

/// One grid of rows: the checkbox, the image, its size and age, why it is offered, and its status. A click on a checkbox
/// is recorded in `toggles` and applied after the grid, so the rows are not changed while they are drawn.
fn row_grid(ui: &mut egui::Ui, id: &str, rows: &[Row], indices: &[usize], view: GridView, toggles: &mut Vec<usize>) {
    if indices.is_empty() {
        return;
    }
    let GridView { l, now, editable } = view;
    let pal = theme::palette(ui);
    egui::Grid::new(id).num_columns(6).spacing([14.0, 6.0]).striped(true).show(ui, |ui| {
        ui.strong("");
        ui.strong(i18n::cleanup_label(l, CleanupLabel::Image));
        ui.strong(i18n::cleanup_label(l, CleanupLabel::Size));
        ui.strong(i18n::cleanup_label(l, CleanupLabel::Created));
        ui.strong(i18n::cleanup_label(l, CleanupLabel::Why));
        ui.strong(i18n::cleanup_label(l, CleanupLabel::Status));
        ui.end_row();
        for &index in indices {
            let row = &rows[index];
            let mut selected = row.item.selected;
            if ui.add_enabled(editable, Checkbox::without_text(&mut selected)).changed() {
                toggles.push(index);
            }
            ui.label(RichText::new(row.item.label()).monospace());
            ui.label(size_mib(row.item.size));
            let age = now.saturating_sub(u64::try_from(row.item.created).unwrap_or(0));
            ui.label(i18n::relative_age(l, age));
            ui.label(i18n::cleanup_reason_text(l, &row.item.reason));
            let colour = match row.status {
                RowStatus::Removed => pal.green,
                RowStatus::Failed(_) => pal.red,
                RowStatus::Waiting | RowStatus::Removing => pal.secondary,
            };
            ui.label(RichText::new(i18n::cleanup_row_status_text(l, &row.status)).color(colour));
            ui.end_row();
        }
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use dockerkit::api::{ContainerSummary, ImageSummary};
    use dockerkit::image_cleanup::Summary;

    use super::*;
    use crate::theme::Theme;

    fn draw(ctx: &egui::Context, w: &mut CleanupWindow) {
        let _ = ctx.run(egui::RawInput::default(), |ctx| w.show(ctx));
    }

    fn window(state: CleanupState) -> CleanupWindow {
        CleanupWindow { port: 1, state, load: None, remove: None, open: true, images_changed: false }
    }

    fn image(id: &str, tags: &[&str], size: u64, created: i64) -> ImageSummary {
        ImageSummary { id: id.to_owned(), tags: tags.iter().map(|t| (*t).to_owned()).collect(), size, created }
    }

    fn running_on(image: &str) -> ContainerSummary {
        ContainerSummary {
            id: "c1".to_owned(),
            names: vec!["/myvm-dock".to_owned()],
            image: image.to_owned(),
            state: "running".to_owned(),
            status: "Up 2 minutes".to_owned(),
            ports: Vec::new(),
            labels: BTreeMap::new(),
            mounts: Vec::new(),
        }
    }

    /// A plan with a superseded dock, a superseded desktop, the build helper's old tag, an app, and an untagged layer.
    fn sample_plan() -> CleanupPlan {
        let images = [
            image("sha256:dock-old", &["myvm/dock:aaa"], 750 << 20, 100),
            image("sha256:dock-new", &["myvm/dock:bbb"], 750 << 20, 200),
            image("sha256:desk-old", &["myvm/desktop:ccc"], 900 << 20, 50),
            image("sha256:desk-new", &["myvm/desktop:ddd"], 900 << 20, 80),
            image("sha256:build-old", &["myvm/dock-build:old"], 300 << 20, 10),
            image("sha256:build-latest", &["myvm/dock-build:latest"], 300 << 20, 20),
            image("sha256:app-old", &["myvm/app-firefox:1"], 400 << 20, 30),
            image("sha256:app-new", &["myvm/app-firefox:2"], 400 << 20, 40),
            image("sha256:dangle", &[], 20 << 20, 5),
        ];
        let containers = [running_on("myvm/dock:bbb")];
        image_cleanup::plan_cleanup(&images, &containers)
    }

    fn ready() -> CleanupState {
        let mut state = CleanupState::loading();
        state.set_plan(sample_plan());
        state
    }

    #[test]
    fn the_window_reads_the_plan_and_keeps_its_own_open_flag() {
        let mut w = window(CleanupState::loading());
        w.raise();
        assert!(w.is_open());
        assert!(!w.take_images_changed());
        w.images_changed = true;
        assert!(w.take_images_changed());
        assert!(!w.take_images_changed(), "taken once");
    }

    #[test]
    fn every_screen_renders_in_both_locales_and_themes_without_panicking() {
        let ctx = egui::Context::default();
        for theme in [Theme::Dark, Theme::Light] {
            theme::apply(&ctx, theme);
            for locale in [Locale::EnUs, Locale::ZhTw] {
                i18n::set_locale(&ctx, locale);
                let mut w = window(CleanupState::loading());
                draw(&ctx, &mut w);
                let mut w = window({
                    let mut s = CleanupState::loading();
                    s.set_load_failed("Docker said: refused".into());
                    s
                });
                draw(&ctx, &mut w);
                let mut w = window(ready());
                draw(&ctx, &mut w);
                let mut w = window(CleanupState::loading());
                w.state.set_plan(CleanupPlan::default());
                draw(&ctx, &mut w);
                let mut w = window(ready());
                w.state.ask_remove();
                draw(&ctx, &mut w);
                let mut w = window(ready());
                assert!(w.state.ask_remove());
                let _ = w.state.start_removal();
                w.state.mark_started("sha256:dock-old");
                draw(&ctx, &mut w);
                let mut w = window(ready());
                w.state.ask_remove();
                let _ = w.state.start_removal();
                w.state.mark_started("sha256:dock-old");
                w.state.mark_finished("sha256:dock-old", Ok(()));
                w.state.mark_finished("sha256:desk-old", Err("Docker said: conflict: image is being used".into()));
                w.state.finish(None);
                draw(&ctx, &mut w);
                // The two ticked rows that never ran (the build helper and the app) fail when the run ends.
                assert_eq!(w.state.summary(), Summary { removed: 1, failed: 3, freed: 750 << 20 });
            }
        }
    }

    #[test]
    fn the_confirm_text_names_the_count_and_the_size_of_the_ticked_rows() {
        let state = ready();
        assert_eq!(state.selected_count(), 4, "the dangling layer is off");
        assert_eq!(
            i18n::cleanup_confirm_title(Locale::EnUs, state.selected_count(), state.selected_size()),
            format!("Remove 4 images (up to {})?", size_mib(state.selected_size()))
        );
    }

    #[test]
    fn the_sample_plan_offers_the_old_builds_and_not_the_running_dock() {
        let plan = sample_plan();
        let labels: Vec<String> = plan.items.iter().map(|c| c.label()).collect();
        assert!(labels.contains(&"myvm/dock:aaa".to_owned()));
        assert!(labels.contains(&"myvm/desktop:ccc".to_owned()));
        assert!(!labels.contains(&"myvm/dock:bbb".to_owned()), "a container uses it");
        assert!(!labels.iter().any(|l| l == "myvm/dock-build:latest"));
    }
}
