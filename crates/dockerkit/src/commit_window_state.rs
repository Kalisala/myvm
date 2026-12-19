//! The state of the commit window (doc section 3.9, phase 2b slice C2): the commit form and its checks, the changes the
//! container has, the instructions the advanced box adds to the image, and what follows a commit ("run a new container
//! from it" or "replace this container"). Pure: the window in `dockui` reads the engine, feeds the results in with the
//! methods here, and runs the commit and the replacement on worker threads.
//!
//! Phases: `Editing` -> `Committing` -> `Committed` -> `Replacing` -> `Replaced` or `ReplaceFailed`. A failed commit goes
//! back to `Editing` with its message. A failed replacement can be tried again when the old container was put back.

use crate::api::{Change, CommitSpec, Proto};
use crate::commit_flow::{self, ChangesView, CommitField, CommitForm, CommitProblem, InstructionError};
use crate::editor_state::{SplitError, split_words};
use crate::recreate::{RecreateError, RecreateOutcome, RecreateStep};

/// The instruction words a commit accepts in its change list (the ones `docker commit --change` takes).
pub const CHANGE_WORDS: [&str; 12] = [
    "CMD",
    "ENTRYPOINT",
    "ENV",
    "EXPOSE",
    "HEALTHCHECK",
    "LABEL",
    "ONBUILD",
    "SHELL",
    "STOPSIGNAL",
    "USER",
    "VOLUME",
    "WORKDIR",
];

/// The instructions the advanced box can add with its quick-insert buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Instruction {
    Cmd,
    Env,
    Expose,
    Workdir,
    Label,
}

/// The quick-insert buttons, in the order the box shows them.
pub const INSTRUCTIONS: [Instruction; 5] =
    [Instruction::Cmd, Instruction::Env, Instruction::Expose, Instruction::Workdir, Instruction::Label];

/// Why a quick-insert line cannot be built from what the user typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstructionProblem {
    /// A field the instruction needs is empty.
    Missing,
    /// The port is not a number from 1 to 65535.
    BadPort,
    /// The protocol is not empty, `tcp` or `udp`.
    BadProto,
    /// The command has an unclosed quote or ends with a backslash.
    Quotes(SplitError),
    /// A key, name, path or value that the commit helpers refuse.
    Text(InstructionError),
}

/// Build the Dockerfile line of a quick-insert instruction from the box's two fields. `CMD` takes its words in `a`.
/// `ENV` and `LABEL` take the key in `a` and the value in `b`. `EXPOSE` takes the port in `a` and the protocol in `b`
/// (empty means tcp). `WORKDIR` takes the path in `a`. Blank fields around the text are ignored.
pub fn instruction_line(kind: Instruction, a: &str, b: &str) -> Result<String, InstructionProblem> {
    let a = a.trim();
    match kind {
        Instruction::Cmd => {
            let words = split_words(a).map_err(InstructionProblem::Quotes)?;
            if words.is_empty() {
                return Err(InstructionProblem::Missing);
            }
            Ok(commit_flow::changes_instruction_cmd(&words))
        }
        Instruction::Env => {
            if a.is_empty() {
                return Err(InstructionProblem::Missing);
            }
            commit_flow::env_instruction(a, b).map_err(InstructionProblem::Text)
        }
        Instruction::Label => {
            if a.is_empty() {
                return Err(InstructionProblem::Missing);
            }
            commit_flow::label_instruction(a, b).map_err(InstructionProblem::Text)
        }
        Instruction::Expose => {
            if a.is_empty() {
                return Err(InstructionProblem::Missing);
            }
            let port: u16 = a.parse().ok().filter(|port| *port > 0).ok_or(InstructionProblem::BadPort)?;
            let proto = match b.trim().to_ascii_lowercase().as_str() {
                "" | "tcp" => Proto::Tcp,
                "udp" => Proto::Udp,
                _ => return Err(InstructionProblem::BadProto),
            };
            Ok(commit_flow::expose_instruction(port, proto))
        }
        Instruction::Workdir => {
            if a.is_empty() {
                return Err(InstructionProblem::Missing);
            }
            commit_flow::workdir_instruction(a).map_err(InstructionProblem::Text)
        }
    }
}

/// A line of the advanced box that is not an instruction a commit accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeLineProblem {
    /// The first word of the line (upper-cased) is not one of [`CHANGE_WORDS`]. `line` counts from 1, blank lines included.
    UnknownWord { line: usize, word: String },
}

/// The instruction lines of the advanced box: each non-blank line, trimmed, in order. The first line whose instruction is
/// not one a commit accepts is the problem instead. The lines are passed on as they are; the engine checks the rest.
pub fn change_lines(text: &str) -> Result<Vec<String>, ChangeLineProblem> {
    let mut out = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let word = line.split_whitespace().next().unwrap_or_default().to_ascii_uppercase();
        if !CHANGE_WORDS.contains(&word.as_str()) {
            return Err(ChangeLineProblem::UnknownWord { line: index + 1, word });
        }
        out.push(line.to_owned());
    }
    Ok(out)
}

/// Where the window is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// The form can be changed. `error` is the message of the last failed commit.
    Editing { error: Option<String> },
    /// The commit is running.
    Committing,
    /// The image exists. It can be run, the container can be replaced with it, or the form can be changed again.
    Committed { image: String },
    /// The container is being recreated from `image`. `step` is the last step reported.
    Replacing { image: String, step: Option<RecreateStep> },
    /// The container was recreated from `image`.
    Replaced { image: String, outcome: RecreateOutcome },
    /// The recreate failed. The image is kept in every case.
    ReplaceFailed { image: String, error: RecreateError },
}

/// Which buttons are enabled in the current phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buttons {
    /// Commit (the form checks and nothing is running).
    pub commit: bool,
    /// Run a new container from the image.
    pub run_new: bool,
    /// Replace the container with the image.
    pub replace: bool,
    /// Go back to the form to commit again.
    pub edit_again: bool,
    /// Add a quick-insert instruction to the advanced box.
    pub add_instruction: bool,
    /// Close the window (not while the commit or the replacement runs).
    pub close: bool,
}

/// One container's commit window: the form, the changes, the advanced instructions, and the phase.
#[derive(Debug, Clone)]
pub struct CommitWindow {
    container_id: String,
    name: String,
    changes: Option<ChangesView>,
    changes_error: Option<String>,
    /// The `repo:tag` names of the images on the engine, or `None` while they are not known.
    images: Option<Vec<String>>,
    form: CommitForm,
    /// The advanced box: one Dockerfile instruction per line.
    advanced: String,
    phase: Phase,
}

impl CommitWindow {
    /// A window for container `container_id` (called `name`), with the form proposed at `now_unix`.
    pub fn new(container_id: &str, name: &str, now_unix: u64) -> Self {
        Self {
            container_id: container_id.to_owned(),
            name: name.to_owned(),
            changes: None,
            changes_error: None,
            images: None,
            form: CommitForm::default_for(name, now_unix),
            advanced: String::new(),
            phase: Phase::Editing { error: None },
        }
    }

    pub fn container_id(&self) -> &str {
        &self.container_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn form(&self) -> &CommitForm {
        &self.form
    }

    pub fn advanced(&self) -> &str {
        &self.advanced
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    /// The changes, once they are read (`None` while loading, or after a failure: see [`CommitWindow::changes_error`]).
    pub fn changes(&self) -> Option<&ChangesView> {
        self.changes.as_ref()
    }

    pub fn changes_error(&self) -> Option<&str> {
        self.changes_error.as_deref()
    }

    /// Whether the image list is known, so a clash with an existing tag can be warned about.
    pub fn images_known(&self) -> bool {
        self.images.is_some()
    }

    /// Feed in the result of reading the changes. A failure is kept as the message; a later success clears it.
    pub fn set_changes(&mut self, result: Result<Vec<Change>, String>) {
        match result {
            Ok(list) => {
                self.changes = Some(ChangesView::from(list.as_slice()));
                self.changes_error = None;
            }
            Err(message) => {
                self.changes = None;
                self.changes_error = Some(message);
            }
        }
    }

    /// Feed in the image names (`repo:tag`), or `None` when they could not be read.
    pub fn set_images(&mut self, images: Option<Vec<String>>) {
        self.images = images;
    }

    /// Show or hide the system paths in the changes list (see [`commit_flow::is_noise`]).
    pub fn set_show_noise(&mut self, show: bool) {
        if let Some(view) = &mut self.changes {
            view.set_show_noise(show);
        }
    }

    /// Change the form. Only while editing; returns whether the change was made.
    pub fn edit_form(&mut self, change: impl FnOnce(&mut CommitForm)) -> bool {
        if !matches!(self.phase, Phase::Editing { .. }) {
            return false;
        }
        change(&mut self.form);
        true
    }

    /// Replace the advanced box's text. Only while editing; returns whether the change was made.
    pub fn set_advanced(&mut self, text: &str) -> bool {
        if !matches!(self.phase, Phase::Editing { .. }) {
            return false;
        }
        self.advanced = text.to_owned();
        true
    }

    /// Append the line for a quick-insert instruction to the advanced box. Only while editing (otherwise nothing changes
    /// and the result is `Ok`). A bad field gives its problem and changes nothing.
    pub fn add_instruction(&mut self, kind: Instruction, a: &str, b: &str) -> Result<(), InstructionProblem> {
        if !matches!(self.phase, Phase::Editing { .. }) {
            return Ok(());
        }
        let line = instruction_line(kind, a, b)?;
        if !self.advanced.is_empty() && !self.advanced.ends_with('\n') {
            self.advanced.push('\n');
        }
        self.advanced.push_str(&line);
        self.advanced.push('\n');
        Ok(())
    }

    /// Every problem with the form, the warning about an existing tag included (see [`CommitProblem::TagExists`]).
    pub fn problems(&self) -> Vec<(CommitField, CommitProblem)> {
        commit_flow::validate_commit_form(&self.form, self.images.as_deref().unwrap_or(&[]))
    }

    /// The problems that stop the commit (the warnings are left out).
    pub fn blocking_problems(&self) -> Vec<(CommitField, CommitProblem)> {
        self.problems().into_iter().filter(|(_, p)| !p.is_warning()).collect()
    }

    /// The warning about the form, when there is one (an existing tag). It does not stop the commit.
    pub fn warning(&self) -> Option<CommitProblem> {
        self.problems().into_iter().map(|(_, problem)| problem).find(|problem| problem.is_warning())
    }

    /// The problem with the advanced box, if any.
    pub fn change_problem(&self) -> Option<ChangeLineProblem> {
        change_lines(&self.advanced).err()
    }

    /// Whether Commit can be pressed: editing, no blocking problem, and a valid advanced box.
    pub fn can_commit(&self) -> bool {
        matches!(self.phase, Phase::Editing { .. }) && self.blocking_problems().is_empty() && self.change_problem().is_none()
    }

    /// Start the commit. Returns the request to send and moves to `Committing`; `None` when [`CommitWindow::can_commit`]
    /// is false.
    pub fn start_commit(&mut self) -> Option<CommitSpec> {
        if !self.can_commit() {
            return None;
        }
        let changes = change_lines(&self.advanced).ok()?;
        self.phase = Phase::Committing;
        Some(self.form.spec(changes))
    }

    /// The commit ended. Success goes to `Committed` with the image name. A failure goes back to `Editing` with its
    /// message, and nothing is changed. Only while `Committing`.
    pub fn commit_finished(&mut self, result: Result<String, String>) {
        if !matches!(self.phase, Phase::Committing) {
            return;
        }
        self.phase = match result {
            Ok(_image_id) => Phase::Committed { image: self.form.image_name() },
            Err(message) => Phase::Editing { error: Some(message) },
        };
    }

    /// Back from `Committed` to the form, to commit again (for example with another tag).
    pub fn edit_again(&mut self) -> bool {
        if matches!(self.phase, Phase::Committed { .. }) {
            self.phase = Phase::Editing { error: None };
            true
        } else {
            false
        }
    }

    /// The image the window made, once it is committed (and while or after it is used to replace the container).
    pub fn image(&self) -> Option<&str> {
        match &self.phase {
            Phase::Committed { image }
            | Phase::Replacing { image, .. }
            | Phase::Replaced { image, .. }
            | Phase::ReplaceFailed { image, .. } => Some(image),
            Phase::Editing { .. } | Phase::Committing => None,
        }
    }

    /// Start replacing the container with the committed image. Returns the image to recreate from; `None` unless committed.
    pub fn start_replace(&mut self) -> Option<String> {
        let Phase::Committed { image } = &self.phase else { return None };
        let image = image.clone();
        self.phase = Phase::Replacing { image: image.clone(), step: None };
        Some(image)
    }

    /// The recreate reached `step`. Only while replacing.
    pub fn replace_progress(&mut self, step: RecreateStep) {
        if let Phase::Replacing { image, .. } = &self.phase {
            self.phase = Phase::Replacing { image: image.clone(), step: Some(step) };
        }
    }

    /// The recreate ended. Success goes to `Replaced`, a failure to `ReplaceFailed`. Only while replacing.
    pub fn replace_finished(&mut self, result: Result<RecreateOutcome, RecreateError>) {
        let Phase::Replacing { image, .. } = &self.phase else { return };
        let image = image.clone();
        self.phase = match result {
            Ok(outcome) => Phase::Replaced { image, outcome },
            Err(error) => Phase::ReplaceFailed { image, error },
        };
    }

    /// Try the replacement again after a failure that put the old container back. Returns the image; `None` otherwise.
    pub fn retry_replace(&mut self) -> Option<String> {
        let Phase::ReplaceFailed { image, error } = &self.phase else { return None };
        if !error.rolled_back {
            return None;
        }
        let image = image.clone();
        self.phase = Phase::Replacing { image: image.clone(), step: None };
        Some(image)
    }

    /// Which buttons are enabled now.
    pub fn buttons(&self) -> Buttons {
        let committed = matches!(self.phase, Phase::Committed { .. });
        let busy = matches!(self.phase, Phase::Committing | Phase::Replacing { .. });
        Buttons {
            commit: self.can_commit(),
            run_new: committed,
            replace: committed,
            edit_again: committed,
            add_instruction: matches!(self.phase, Phase::Editing { .. }),
            close: !busy,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ChangeKind;

    const NOW: u64 = 1_800_000_000;

    fn window() -> CommitWindow {
        let mut w = CommitWindow::new("abc", "web", NOW);
        w.set_changes(Ok(vec![Change { path: "/etc/app.conf".into(), kind: ChangeKind::Modified }]));
        w.set_images(Some(Vec::new()));
        w.edit_form(|f| f.repo = "myvm/web".into());
        w
    }

    fn outcome() -> RecreateOutcome {
        RecreateOutcome { new_id: "n".repeat(64), old_removed: true, old_kept_as: None, old_remove_error: None }
    }

    fn failure(rolled_back: bool, step: RecreateStep) -> RecreateError {
        RecreateError { step, message: "conflict".into(), rolled_back, old_kept_as: None }
    }

    /// The buttons of every phase, in the order of [`Phase`]: `(commit, run, replace, edit again, add, close)`.
    fn flags(w: &CommitWindow) -> (bool, bool, bool, bool, bool, bool) {
        let b = w.buttons();
        (b.commit, b.run_new, b.replace, b.edit_again, b.add_instruction, b.close)
    }

    #[test]
    fn the_proposal_is_a_valid_commit_as_it_stands() {
        let w = CommitWindow::new("abc", "My_App", NOW);
        assert_eq!(w.form().repo, "myvm/my-app");
        assert!(w.form().pause);
        assert!(w.blocking_problems().is_empty());
        assert!(w.can_commit(), "the proposal can be committed without edits");
        assert_eq!(w.warning(), None, "no image list is known yet, so no clash is reported");
    }

    #[test]
    fn the_button_matrix_follows_the_phase() {
        let mut w = window();
        assert_eq!(flags(&w), (true, false, false, false, true, true), "editing with a valid form");
        assert!(w.start_commit().is_some());
        assert_eq!(flags(&w), (false, false, false, false, false, false), "committing: nothing but waiting");
        w.commit_finished(Ok("sha256:x".into()));
        assert_eq!(flags(&w), (false, true, true, true, false, true), "committed: run, replace, edit again or close");
        assert!(w.start_replace().is_some());
        assert_eq!(flags(&w), (false, false, false, false, false, false), "replacing: close is off");
        w.replace_finished(Ok(outcome()));
        assert_eq!(flags(&w), (false, false, false, false, false, true), "replaced: only close");
        assert!(matches!(w.phase(), Phase::Replaced { .. }));
    }

    #[test]
    fn a_failed_commit_shows_its_message_and_keeps_the_form_for_a_fix() {
        let mut w = window();
        assert!(w.start_commit().is_some());
        w.commit_finished(Err("Docker said: no space".into()));
        assert_eq!(w.phase(), &Phase::Editing { error: Some("Docker said: no space".into()) });
        assert!(w.can_commit(), "the form is still there, so it can be committed again");
        assert!(w.image().is_none(), "nothing was made");
    }

    #[test]
    fn the_tag_that_already_exists_is_a_warning_that_does_not_stop_the_commit() {
        let mut w = window();
        w.edit_form(|f| f.tag = "t1".into());
        w.set_images(Some(vec!["myvm/web:t1".into(), "other:x".into()]));
        assert_eq!(w.warning(), Some(CommitProblem::TagExists));
        assert!(w.blocking_problems().is_empty());
        assert!(w.can_commit());

        w.set_images(None);
        assert!(!w.images_known());
        assert_eq!(w.warning(), None, "unknown images give no warning");

        w.set_images(Some(Vec::new()));
        w.edit_form(|f| f.repo = "Bad Name".into());
        assert!(!w.can_commit(), "a blocking problem stops the commit");
        assert_eq!(w.blocking_problems(), vec![(CommitField::Repo, CommitProblem::RepoInvalid)]);
    }

    #[test]
    fn the_form_cannot_change_while_committing_or_after_it() {
        let mut w = window();
        assert!(w.start_commit().is_some());
        assert!(!w.edit_form(|f| f.tag = "other".into()));
        assert!(!w.set_advanced("LABEL a=b"));
        assert_ne!(w.form().tag, "other");
        w.commit_finished(Ok("sha256:x".into()));
        assert!(!w.edit_form(|f| f.tag = "other".into()));
        assert!(w.edit_again());
        assert!(w.edit_form(|f| f.tag = "t2".into()), "editing again is allowed");
    }

    #[test]
    fn the_advanced_box_passes_instruction_lines_through_and_refuses_unknown_words() {
        let mut w = window();
        assert!(w.set_advanced("  CMD [\"nginx\"]\n\nenv A=1\n   \nEXPOSE 80/tcp\n"));
        assert_eq!(w.change_problem(), None);
        assert_eq!(
            change_lines(w.advanced()).unwrap(),
            vec!["CMD [\"nginx\"]".to_owned(), "env A=1".to_owned(), "EXPOSE 80/tcp".to_owned()]
        );
        assert!(w.set_advanced("LABEL a=b\nRUN apk add curl\n"));
        assert_eq!(
            w.change_problem(),
            Some(ChangeLineProblem::UnknownWord { line: 2, word: "RUN".into() }),
            "RUN is not a commit instruction"
        );
        assert!(!w.can_commit());
        assert!(w.start_commit().is_none(), "nothing starts with a bad box");
        assert!(matches!(w.phase(), Phase::Editing { .. }));
    }

    #[test]
    fn quick_insert_lines_use_the_commit_helpers_and_refuse_bad_fields() {
        assert_eq!(instruction_line(Instruction::Cmd, r#"sh -c "echo hi""#, "").unwrap(), r#"CMD ["sh","-c","echo hi"]"#);
        assert_eq!(instruction_line(Instruction::Cmd, "   ", ""), Err(InstructionProblem::Missing));
        assert_eq!(
            instruction_line(Instruction::Cmd, r#"sh -c "open"#, ""),
            Err(InstructionProblem::Quotes(SplitError::UnclosedQuote))
        );
        assert_eq!(instruction_line(Instruction::Env, "MODE", "dev").unwrap(), r#"ENV MODE="dev""#);
        assert_eq!(instruction_line(Instruction::Env, "1X", "y"), Err(InstructionProblem::Text(InstructionError::BadName)));
        assert_eq!(instruction_line(Instruction::Env, "", "y"), Err(InstructionProblem::Missing));
        assert_eq!(instruction_line(Instruction::Label, "io.myvm.app", "web").unwrap(), r#"LABEL io.myvm.app="web""#);
        assert_eq!(instruction_line(Instruction::Expose, "8080", "").unwrap(), "EXPOSE 8080/tcp");
        assert_eq!(instruction_line(Instruction::Expose, " 53 ", "UDP").unwrap(), "EXPOSE 53/udp");
        assert_eq!(instruction_line(Instruction::Expose, "0", "tcp"), Err(InstructionProblem::BadPort));
        assert_eq!(instruction_line(Instruction::Expose, "70000", "tcp"), Err(InstructionProblem::BadPort));
        assert_eq!(instruction_line(Instruction::Expose, "80", "sctp"), Err(InstructionProblem::BadProto));
        assert_eq!(instruction_line(Instruction::Workdir, "/srv/app", "").unwrap(), "WORKDIR /srv/app");
        assert_eq!(
            instruction_line(Instruction::Workdir, "srv", ""),
            Err(InstructionProblem::Text(InstructionError::NotAbsolute))
        );
    }

    #[test]
    fn add_instruction_appends_one_line_per_insert_only_while_editing() {
        let mut w = window();
        w.add_instruction(Instruction::Workdir, "/app", "").unwrap();
        w.add_instruction(Instruction::Expose, "80", "tcp").unwrap();
        assert_eq!(w.advanced(), "WORKDIR /app\nEXPOSE 80/tcp\n");
        assert_eq!(w.add_instruction(Instruction::Expose, "x", ""), Err(InstructionProblem::BadPort));
        assert_eq!(w.advanced(), "WORKDIR /app\nEXPOSE 80/tcp\n", "a refused line changes nothing");
        assert!(w.start_commit().is_some());
        w.add_instruction(Instruction::Label, "a", "b").unwrap();
        assert_eq!(w.advanced(), "WORKDIR /app\nEXPOSE 80/tcp\n", "no insert while committing");
    }

    #[test]
    fn the_changes_list_is_read_once_and_its_noise_filter_toggles() {
        let mut w = CommitWindow::new("abc", "web", NOW);
        assert!(w.changes().is_none());
        w.set_changes(Err("gone".into()));
        assert_eq!(w.changes_error(), Some("gone"));
        assert!(w.changes().is_none());
        w.set_changes(Ok(vec![
            Change { path: "/proc/1".into(), kind: ChangeKind::Modified },
            Change { path: "/app".into(), kind: ChangeKind::Added },
        ]));
        assert_eq!(w.changes_error(), None);
        assert_eq!(w.changes().unwrap().visible().len(), 1, "/proc is hidden");
        w.set_show_noise(true);
        assert_eq!(w.changes().unwrap().visible().len(), 2);
    }

    #[test]
    fn the_replace_flow_reports_its_steps_then_finishes_or_fails_with_the_image_kept() {
        let mut w = window();
        w.replace_finished(Ok(outcome()));
        assert_eq!(w.phase(), &Phase::Editing { error: None }, "a result with nothing replacing changes nothing");
        assert!(w.start_replace().is_none(), "replace needs a committed image");

        let image = w.form().image_name();
        w.start_commit().unwrap();
        w.commit_finished(Ok("sha256:x".into()));
        assert_eq!(w.image(), Some(image.as_str()), "the committed tag is the image");
        assert_eq!(w.start_replace().as_deref(), Some(image.as_str()));
        assert_eq!(w.phase(), &Phase::Replacing { image: image.clone(), step: None });
        for step in [RecreateStep::Stopping, RecreateStep::Renaming, RecreateStep::Creating] {
            w.replace_progress(step);
        }
        assert_eq!(w.phase(), &Phase::Replacing { image: image.clone(), step: Some(RecreateStep::Creating) });
        w.replace_finished(Err(failure(false, RecreateStep::Creating)));
        assert!(matches!(w.phase(), Phase::ReplaceFailed { error, .. } if !error.rolled_back));
        assert_eq!(w.image(), Some(image.as_str()), "the image is kept after a failed replace");
        assert!(w.retry_replace().is_none(), "no retry when the old container was not put back");
    }

    #[test]
    fn a_failed_replace_that_rolled_back_can_be_tried_again() {
        let mut w = window();
        let image = w.form().image_name();
        w.start_commit().unwrap();
        w.commit_finished(Ok("sha256:x".into()));
        w.start_replace().unwrap();
        w.replace_finished(Err(failure(true, RecreateStep::Starting)));
        assert_eq!(w.retry_replace(), Some(image.clone()), "a retry after a rollback");
        assert_eq!(w.phase(), &Phase::Replacing { image, step: None });
    }
}
