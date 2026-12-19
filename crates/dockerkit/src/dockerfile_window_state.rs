//! The state of the Dockerfile window (doc section 3.9, phase 2b slice C2): the saved projects in the dock, the text being
//! edited and whether it differs from the saved one, the build box, and which buttons are enabled. Pure: the window in
//! `dockui` runs the reads, saves, deletes and builds on worker threads and feeds the results back through the methods here.
//!
//! When the dock is not running, or its `/srv/myvm` cannot be read, the window works in unsaved mode: there are no projects,
//! Save and New are off, and a build still works (the build sends only the Dockerfile text).

use crate::common::DOCK_CONTAINER;
use crate::dockerfile::{
    self, BuildFailure, BuildForm, BuildPhase, BuildSession, DockerfileProject, LintIssue, ProjectError,
};
use crate::files::FileEngine;

/// The tag a new build proposes.
pub const DEFAULT_TAG: &str = "myvm/app:latest";

/// Why the projects cannot be saved in the dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsavedReason {
    /// The dock container is not running.
    DockStopped,
    /// The dock runs, but its projects folder could not be read (or the container could not be reached). The engine's text.
    Unavailable(ProjectError),
}

/// Where the projects live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Storage {
    /// The projects are in the dock.
    Saved,
    /// There are no saved projects; the text can still be built.
    Unsaved(UnsavedReason),
}

/// Read where the projects are: the dock must be running, and its projects folder must list. On success the project names
/// are returned; otherwise the reason the window works unsaved.
pub fn load_storage(engine: &dyn FileEngine) -> Result<Vec<String>, UnsavedReason> {
    match engine.state(DOCK_CONTAINER) {
        Ok(state) if state == "running" => {}
        Ok(_) => return Err(UnsavedReason::DockStopped),
        Err(message) => return Err(UnsavedReason::Unavailable(ProjectError::Engine(message))),
    }
    dockerfile::list_projects(engine).map_err(UnsavedReason::Unavailable)
}

/// Why a new project name is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameProblem {
    /// Not a valid project name (see [`dockerfile::valid_project_name`]).
    Invalid,
    /// A project with that name exists.
    Taken,
}

/// Which buttons are enabled now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buttons {
    /// Save the text as the selected project (saved mode, a project selected, the text changed).
    pub save: bool,
    /// Start a new project (saved mode).
    pub new_project: bool,
    /// Delete the selected project (saved mode).
    pub delete: bool,
    /// Build the text into the tag.
    pub build: bool,
    /// Cancel the build that runs.
    pub cancel_build: bool,
    /// Run a new container from the built image (the build finished).
    pub run_it: bool,
    /// Build again after a build finished or failed.
    pub build_again: bool,
    /// Edit the text, the tag and the build options (not while building).
    pub editable: bool,
}

/// The Dockerfile window's state.
#[derive(Debug, Clone)]
pub struct DockerfileWindow {
    storage: Storage,
    projects: Vec<String>,
    /// The saved project the text belongs to, if any.
    selected: Option<String>,
    /// The text as it was last loaded or saved. The text is dirty when it differs.
    saved_text: String,
    build: BuildSession,
}

impl DockerfileWindow {
    /// A window in `storage` with the first starter template as its text and [`DEFAULT_TAG`] as its tag. The text
    /// starts out unsaved.
    pub fn new(storage: Storage, projects: Vec<String>) -> Self {
        let text = dockerfile::templates().first().map(|t| t.text.clone()).unwrap_or_default();
        let form = BuildForm { tag: DEFAULT_TAG.to_owned(), text, ..BuildForm::default() };
        let mut window = Self {
            storage: Storage::Saved,
            projects: Vec::new(),
            selected: None,
            saved_text: String::new(),
            build: BuildSession::new(form),
        };
        window.set_storage(storage, projects);
        window
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    pub fn projects(&self) -> &[String] {
        &self.projects
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    pub fn text(&self) -> &str {
        &self.build.form().text
    }

    pub fn tag(&self) -> &str {
        &self.build.form().tag
    }

    pub fn no_cache(&self) -> bool {
        self.build.form().no_cache
    }

    pub fn pull(&self) -> bool {
        self.build.form().pull
    }

    pub fn phase(&self) -> &BuildPhase {
        self.build.phase()
    }

    pub fn log(&self) -> &crate::log_buffer::LogBuffer<String> {
        self.build.log()
    }

    /// Whether a build is running.
    pub fn building(&self) -> bool {
        matches!(self.build.phase(), BuildPhase::Building)
    }

    /// Whether the tag is a valid image name and tag.
    pub fn tag_valid(&self) -> bool {
        dockerfile::valid_build_tag(self.tag())
    }

    /// Whether the text differs from the saved one.
    pub fn dirty(&self) -> bool {
        self.text() != self.saved_text
    }

    /// The problems the linter finds in the text, in file order.
    pub fn lint(&self) -> Vec<LintIssue> {
        dockerfile::lint(self.text())
    }

    /// The base images the text pulls (see [`dockerfile::parse_froms`]).
    pub fn base_images(&self) -> Vec<String> {
        dockerfile::parse_froms(self.text())
    }

    /// Change where the projects live. Unsaved mode clears the project list and the selection and keeps the text as an
    /// unsaved draft. Saved mode takes `projects`.
    pub fn set_storage(&mut self, storage: Storage, projects: Vec<String>) {
        match storage {
            Storage::Saved => {
                self.projects = projects;
                if self.selected.as_ref().is_some_and(|name| !self.projects.contains(name)) {
                    self.selected = None;
                    self.saved_text.clear();
                }
            }
            Storage::Unsaved(_) => {
                self.projects.clear();
                if self.selected.take().is_some() {
                    self.saved_text.clear();
                }
            }
        }
        self.storage = storage;
    }

    /// Replace the text. Not while a build runs; returns whether it changed.
    pub fn set_text(&mut self, text: String) -> bool {
        self.build.edit(|form| form.text = text)
    }

    /// Replace the tag. Not while a build runs; returns whether it changed.
    pub fn set_tag(&mut self, tag: String) -> bool {
        self.build.edit(|form| form.tag = tag)
    }

    pub fn set_no_cache(&mut self, no_cache: bool) -> bool {
        self.build.edit(|form| form.no_cache = no_cache)
    }

    pub fn set_pull(&mut self, pull: bool) -> bool {
        self.build.edit(|form| form.pull = pull)
    }

    /// Put a template into the text: it replaces an empty text, and otherwise goes in at `cursor` (a byte offset into the
    /// text, appended when it is missing or not on a character boundary). Returns whether the text changed.
    pub fn insert_template(&mut self, template: &str, cursor: Option<usize>) -> bool {
        let current = self.text().to_owned();
        let next = if current.trim().is_empty() {
            template.to_owned()
        } else {
            let at = cursor.filter(|&i| i <= current.len() && current.is_char_boundary(i)).unwrap_or(current.len());
            let mut joined = String::with_capacity(current.len() + template.len() + 1);
            joined.push_str(&current[..at]);
            if at > 0 && !current[..at].ends_with('\n') {
                joined.push('\n');
            }
            joined.push_str(template);
            if !template.ends_with('\n') {
                joined.push('\n');
            }
            joined.push_str(&current[at..]);
            joined
        };
        self.set_text(next)
    }

    /// Whether the window may drop the current text (to open or create another project): true unless it is dirty.
    pub fn may_switch(&self) -> bool {
        !self.dirty()
    }

    /// The name a new project would get, given the base name typed in the New dialog.
    pub fn unique_name(&self, base: &str) -> String {
        dockerfile::unique_project_name(&self.projects, base)
    }

    /// Why `name` cannot be a new project: invalid, or taken already.
    pub fn name_problem(&self, name: &str) -> Option<NameProblem> {
        if !dockerfile::valid_project_name(name) {
            Some(NameProblem::Invalid)
        } else if self.projects.iter().any(|existing| existing == name) {
            Some(NameProblem::Taken)
        } else {
            None
        }
    }

    /// Drop the selection and start an unsaved draft with `text` (the New button, after the user agreed to drop the text).
    /// Not while building; returns whether it changed.
    pub fn start_draft(&mut self, text: String) -> bool {
        if self.building() {
            return false;
        }
        self.selected = None;
        self.saved_text.clear();
        self.set_text(text)
    }

    /// Start a new project called `name`, selected, with the text the user has now. The caller saves it with
    /// [`DockerfileWindow::save_request`]. Only in saved mode and not while building.
    pub fn create_project(&mut self, name: &str) -> Result<(), NameProblem> {
        if !matches!(self.storage, Storage::Saved) || self.building() {
            return Err(NameProblem::Invalid);
        }
        if let Some(problem) = self.name_problem(name) {
            return Err(problem);
        }
        self.projects.push(name.to_owned());
        self.selected = Some(name.to_owned());
        self.saved_text.clear();
        Ok(())
    }

    /// The project to write, with its text: saved mode, a selected project, changed text, and no build running.
    pub fn save_request(&self) -> Option<(String, String)> {
        let name = self.selected()?;
        let allowed = matches!(self.storage, Storage::Saved) && !self.building() && self.dirty();
        allowed.then(|| (name.to_owned(), self.text().to_owned()))
    }

    /// The save ended. A success makes `text` the saved text. Only the selected project's save changes anything.
    pub fn save_finished(&mut self, name: &str, text: &str, result: Result<(), ProjectError>) {
        if result.is_ok() && self.selected.as_deref() == Some(name) {
            self.saved_text = text.to_owned();
        }
    }

    /// The project to delete (saved mode, a project selected, no build running). The UI asks first.
    pub fn delete_request(&self) -> Option<String> {
        let allowed = matches!(self.storage, Storage::Saved) && !self.building();
        allowed.then(|| self.selected.clone()).flatten()
    }

    /// The delete ended. A success removes the project from the list, and the text stays as an unsaved draft.
    pub fn delete_finished(&mut self, name: &str, result: Result<(), ProjectError>) {
        if result.is_ok() {
            self.projects.retain(|existing| existing != name);
            if self.selected.as_deref() == Some(name) {
                self.selected = None;
                self.saved_text.clear();
            }
        }
    }

    /// A project was read: it becomes the selected one, with its text as the saved text. Not while building.
    pub fn open_project(&mut self, project: DockerfileProject) -> bool {
        if self.building() {
            return false;
        }
        let DockerfileProject { name, text } = project;
        self.saved_text = text.clone();
        self.build.edit(|form| {
            form.text = text;
            form.project_name = Some(name.clone());
        });
        self.selected = Some(name);
        true
    }

    /// Start a build of the text into the tag. Returns the form to build, with the selected project's name. Refused while
    /// the form does not check, or while a build runs.
    pub fn start_build(&mut self) -> Result<BuildForm, BuildFailure> {
        let name = self.selected.clone();
        self.build.edit(|form| form.project_name = name);
        self.build.start()
    }

    /// A line of build output.
    pub fn build_line(&mut self, line: String) {
        self.build.line(line);
    }

    /// The build ended.
    pub fn build_finished(&mut self, result: Result<String, BuildFailure>) {
        self.build.finished(result);
    }

    /// Which buttons are enabled now.
    pub fn buttons(&self) -> Buttons {
        let saved = matches!(self.storage, Storage::Saved);
        let building = self.building();
        let finished = matches!(self.build.phase(), BuildPhase::Done { .. });
        let ended = finished || matches!(self.build.phase(), BuildPhase::Failed(_));
        Buttons {
            save: saved && !building && self.selected.is_some() && self.dirty(),
            new_project: saved && !building,
            delete: saved && !building && self.selected.is_some(),
            build: self.build.can_run(),
            cancel_build: building,
            run_it: finished,
            build_again: ended && self.build.can_run(),
            editable: !building,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An engine that only answers the container's state: enough for [`load_storage`].
    struct StateOnly(Result<String, String>);

    impl FileEngine for StateOnly {
        fn state(&self, _container: &str) -> Result<String, String> {
            self.0.clone()
        }
        fn stat(&self, _: &str, _: &str) -> Result<Option<crate::api::PathStat>, String> {
            Ok(None)
        }
        fn get_archive(&self, _: &str, _: &str) -> Result<Vec<u8>, String> {
            Err("not used".to_owned())
        }
        fn put_archive(&self, _: &str, _: &str, _: &[u8]) -> Result<(), String> {
            Err("not used".to_owned())
        }
        fn exec(&self, _: &str, _: &[String]) -> Result<crate::api::ExecOutput, String> {
            Err("not used".to_owned())
        }
    }

    #[test]
    fn a_stopped_or_unreachable_dock_means_unsaved_mode_with_the_reason() {
        assert_eq!(load_storage(&StateOnly(Ok("exited".into()))), Err(UnsavedReason::DockStopped));
        assert_eq!(
            load_storage(&StateOnly(Err("no such container".into()))),
            Err(UnsavedReason::Unavailable(ProjectError::Engine("no such container".into())))
        );
    }

    fn saved_with(projects: &[&str]) -> DockerfileWindow {
        DockerfileWindow::new(Storage::Saved, projects.iter().map(|p| (*p).to_owned()).collect())
    }

    fn project(name: &str, text: &str) -> DockerfileProject {
        DockerfileProject { name: name.to_owned(), text: text.to_owned() }
    }

    #[test]
    fn the_window_starts_with_the_first_template_unsaved_and_buildable() {
        let w = saved_with(&[]);
        assert!(w.text().starts_with("FROM alpine"), "{}", w.text());
        assert_eq!(w.tag(), DEFAULT_TAG);
        assert!(w.dirty(), "the starter text is not saved yet");
        assert_eq!(w.selected(), None);
        assert!(w.tag_valid());
        assert!(w.lint().is_empty(), "the starter lints clean");
    }

    #[test]
    fn the_button_matrix_in_saved_mode_follows_the_selection_dirty_state_and_build_phase() {
        let mut w = saved_with(&["app"]);
        // Nothing selected: a new project and a build are possible, nothing that needs a project.
        assert_eq!(
            w.buttons(),
            Buttons {
                save: false,
                new_project: true,
                delete: false,
                build: true,
                cancel_build: false,
                run_it: false,
                build_again: false,
                editable: true,
            }
        );

        w.open_project(project("app", "FROM alpine:3.25\n"));
        assert!(!w.dirty());
        let clean = w.buttons();
        assert!(!clean.save && clean.delete && clean.new_project && clean.build);

        w.set_text("FROM alpine:3.25\nRUN echo hi\n".to_owned());
        assert!(w.buttons().save, "a changed project can be saved");

        let form = w.start_build().expect("a valid form builds");
        assert_eq!(form.project_name.as_deref(), Some("app"), "the build names the project it came from");
        let running = w.buttons();
        assert_eq!(
            running,
            Buttons {
                save: false,
                new_project: false,
                delete: false,
                build: false,
                cancel_build: true,
                run_it: false,
                build_again: false,
                editable: false,
            }
        );
        assert!(!w.set_text("x".to_owned()), "the text is locked while building");
        assert!(w.delete_request().is_none() && w.save_request().is_none());

        w.build_finished(Ok("sha256:abc".to_owned()));
        let done = w.buttons();
        assert!(done.run_it && done.build_again && !done.cancel_build && done.editable);
    }

    #[test]
    fn a_failed_build_offers_a_retry_only_when_the_form_checks() {
        let mut w = saved_with(&[]);
        w.start_build().unwrap();
        w.build_finished(Err(BuildFailure::Engine("no room".into())));
        assert!(w.buttons().build_again && !w.buttons().run_it);
        w.set_tag("Bad Tag!".to_owned());
        assert!(!w.buttons().build && !w.buttons().build_again, "an invalid tag cannot be built");
    }

    #[test]
    fn unsaved_mode_keeps_the_text_and_drops_the_projects_but_still_builds() {
        let mut w = saved_with(&["app", "web"]);
        w.open_project(project("app", "FROM busybox\n"));
        w.set_storage(Storage::Unsaved(UnsavedReason::DockStopped), Vec::new());
        assert!(w.projects().is_empty());
        assert_eq!(w.selected(), None);
        assert_eq!(w.text(), "FROM busybox\n", "the text stays as a draft");
        let buttons = w.buttons();
        assert!(!buttons.save && !buttons.new_project && !buttons.delete);
        assert!(buttons.build, "a build still works in unsaved mode");
        assert!(w.create_project("new").is_err());
        assert!(w.save_request().is_none());
        assert!(w.delete_request().is_none());

        w.set_storage(Storage::Saved, vec!["web".to_owned()]);
        assert_eq!(w.projects(), ["web".to_owned()], "back in saved mode the list is shown");
        assert!(w.buttons().new_project);
    }

    #[test]
    fn the_selection_is_dropped_when_its_project_disappears_from_the_list() {
        let mut w = saved_with(&["app"]);
        w.open_project(project("app", "FROM a\n"));
        w.set_storage(Storage::Saved, vec!["other".to_owned()]);
        assert_eq!(w.selected(), None);
        assert!(w.dirty(), "the text is now an unsaved draft");
    }

    #[test]
    fn dirty_tracking_follows_save_and_open() {
        let mut w = saved_with(&["app"]);
        w.open_project(project("app", "FROM a\n"));
        assert!(!w.dirty());
        assert!(w.may_switch());
        w.set_text("FROM b\n".to_owned());
        assert!(w.dirty() && !w.may_switch());
        let (name, text) = w.save_request().expect("a dirty project can be saved");
        assert_eq!((name.as_str(), text.as_str()), ("app", "FROM b\n"));
        w.save_finished("app", &text, Ok(()));
        assert!(!w.dirty());
    }

    #[test]
    fn a_failed_save_keeps_the_text_dirty() {
        let mut w = saved_with(&["app"]);
        w.open_project(project("app", "FROM a\n"));
        w.set_text("FROM c\n".to_owned());
        w.save_finished("app", "FROM c\n", Err(ProjectError::NotFound));
        assert!(w.dirty());
    }

    #[test]
    fn project_names_are_checked_and_made_unique() {
        let w = saved_with(&["app", "app-2"]);
        assert_eq!(w.name_problem(""), Some(NameProblem::Invalid));
        assert_eq!(w.name_problem("Bad Name"), Some(NameProblem::Invalid));
        assert_eq!(w.name_problem("app"), Some(NameProblem::Taken));
        assert_eq!(w.name_problem("web_2.x"), None);
        assert_eq!(w.unique_name("app"), "app-3", "the numbers already taken are skipped");
        assert_eq!(w.unique_name("My App"), "my-app");
    }

    #[test]
    fn creating_a_project_selects_it_and_a_deleted_one_becomes_a_draft() {
        let mut w = saved_with(&["app"]);
        assert_eq!(w.create_project("app"), Err(NameProblem::Taken));
        w.create_project("web").unwrap();
        assert_eq!(w.selected(), Some("web"));
        assert!(w.projects().contains(&"web".to_owned()));
        assert!(w.save_request().is_some(), "the new project is saved next");

        assert_eq!(w.delete_request(), Some("web".to_owned()));
        w.delete_finished("web", Ok(()));
        assert_eq!(w.selected(), None);
        assert!(!w.projects().contains(&"web".to_owned()));
        assert!(w.dirty(), "the text stays, as a draft");
    }

    #[test]
    fn a_draft_drops_the_selection_and_keeps_the_text_unsaved() {
        let mut w = saved_with(&["app"]);
        w.open_project(project("app", "FROM a\n"));
        assert!(w.start_draft("FROM b\n".to_owned()));
        assert_eq!(w.selected(), None);
        assert!(w.dirty() && w.text() == "FROM b\n");
        w.start_build().unwrap();
        assert!(!w.start_draft("FROM c\n".to_owned()), "not while building");
        assert_eq!(w.text(), "FROM b\n");
    }

    #[test]
    fn a_refused_delete_keeps_the_project() {
        let mut w = saved_with(&["app"]);
        w.open_project(project("app", "FROM a\n"));
        w.delete_finished("app", Err(ProjectError::Engine("busy".into())));
        assert_eq!(w.selected(), Some("app"));
        assert_eq!(w.projects(), ["app".to_owned()]);
    }

    #[test]
    fn templates_replace_an_empty_text_and_go_in_at_the_cursor_otherwise() {
        let mut w = saved_with(&[]);
        w.set_text("   \n".to_owned());
        assert!(w.insert_template("FROM node:22-alpine\n", None));
        assert_eq!(w.text(), "FROM node:22-alpine\n");

        w.set_text("FROM a\nRUN b\n".to_owned());
        assert!(w.insert_template("ENV X=1", Some(7)));
        assert_eq!(w.text(), "FROM a\nENV X=1\nRUN b\n", "inserted at the cursor on a line of its own");

        w.set_text("FROM a\n".to_owned());
        assert!(w.insert_template("EXPOSE 80\n", None));
        assert_eq!(w.text(), "FROM a\nEXPOSE 80\n", "no cursor: appended");

        w.set_text("FROM é\n".to_owned());
        assert!(w.insert_template("X", Some(6)));
        assert!(w.text().ends_with("X\n"), "a cursor inside a character is treated as missing: {}", w.text());
    }
}
