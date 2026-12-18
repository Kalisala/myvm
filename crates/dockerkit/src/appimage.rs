//! Images for GUI apps. Each one is built on the engine from a generated Dockerfile that starts from the
//! running desktop image, so the app shares that image's Mesa, Wayland and font layers, and adds its
//! packages with `apk`. The build context is an in-memory tar, and the tag is a hash of the Dockerfile,
//! so a change to the packages or to the base image builds a new image (doc section 3.5).

use std::time::{Duration, Instant};

use super::api;
use super::run::RunProgress;
use super::tar::TarBuilder;

/// The user a GUI app runs as. The desktop runs as root; the app must not.
const APP_USER: &str = "app";
const APP_UID: u32 = 1000;
/// Build output is shown at most this often. The newest line is always shown when the build ends.
pub const LINE_INTERVAL: Duration = Duration::from_millis(300);

/// The Dockerfile of a GUI app: `FROM` the desktop image, the packages installed with `apk` (sorted and
/// without repeats), and a non-root user. `ENTRYPOINT []` stops the desktop image's own entrypoint from
/// running in the app, so the app's command is the only one. The user is created only once; when it
/// already exists, the `adduser` failure is ignored, while a failed `apk` still fails the build.
pub fn gui_dockerfile(base_image: &str, packages: &[&str]) -> String {
    let mut names: Vec<&str> = packages.to_vec();
    names.sort_unstable();
    names.dedup();
    let adduser = format!("(adduser -D -u {APP_UID} {APP_USER} 2>/dev/null || true)");
    let run = if names.is_empty() {
        format!("RUN {adduser}")
    } else {
        format!("RUN apk add --no-cache {} && {adduser}", names.join(" "))
    };
    format!(
        "FROM {base_image}\n\
         ENTRYPOINT []\n\
         {run}\n\
         USER {APP_USER}\n\
         WORKDIR /home/{APP_USER}\n\
         ENV HOME=/home/{APP_USER}\n"
    )
}

/// FNV-1a over `bytes`, starting from `basis`. Fixed constants, so the result is the same on every run and
/// every machine (the standard library's hashers are seeded per process and cannot be used here).
fn fnv1a64(basis: u64, bytes: &[u8]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(basis, |hash, &b| (hash ^ u64::from(b)).wrapping_mul(PRIME))
}

/// `myvm/app-<id>:<12 hex digits>`. The digits are the top 24 bits of two FNV-1a 64-bit hashes of the
/// Dockerfile, one from the standard offset basis and one from a different basis, so the tag changes
/// whenever the Dockerfile does (and so whenever the packages or the base change).
pub fn gui_image_tag(id: &str, dockerfile: &str) -> String {
    const BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const OTHER_BASIS: u64 = 0x8422_2325_cbf2_9ce4;
    let first = fnv1a64(BASIS, dockerfile.as_bytes());
    let second = fnv1a64(OTHER_BASIS, dockerfile.as_bytes());
    format!("myvm/app-{id}:{:06x}{:06x}", first >> 40, second >> 40)
}

/// The build context: a tar archive holding the Dockerfile and nothing else.
pub fn context_tar(dockerfile: &str) -> Vec<u8> {
    let mut tar = TarBuilder::new();
    tar.add_file("Dockerfile", 0o644, dockerfile.as_bytes()).expect("'Dockerfile' is a valid tar name");
    tar.finish()
}

/// Passes build lines on at most once per [`LINE_INTERVAL`]. A line that arrives too soon is held, and a
/// newer one replaces it; [`LineThrottle::finish`] returns the held line, so the last line always shows.
#[derive(Debug, Default)]
pub struct LineThrottle {
    last_sent: Option<Instant>,
    held: Option<String>,
}

impl LineThrottle {
    /// The line to show now, if the interval has passed since the last one shown.
    pub fn push(&mut self, now: Instant, line: String) -> Option<String> {
        let due = self.last_sent.is_none_or(|sent| now.saturating_duration_since(sent) >= LINE_INTERVAL);
        if due {
            self.last_sent = Some(now);
            self.held = None;
            Some(line)
        } else {
            self.held = Some(line);
            None
        }
    }

    /// The newest line that was held back, if any. Call once, when the build ends.
    pub fn finish(&mut self) -> Option<String> {
        self.held.take()
    }
}

/// Build `tag` on the engine at `api_port` from `dockerfile`. Build output goes to `on_progress` as
/// [`RunProgress::Info`] lines, at most one per [`LINE_INTERVAL`] plus the last. A failed build returns
/// the engine's message.
pub fn build_gui_image(
    api_port: u16,
    tag: &str,
    dockerfile: &str,
    on_progress: &mut dyn FnMut(RunProgress),
) -> Result<(), String> {
    on_progress(RunProgress::Info(format!("Building {tag} (the first time takes a few minutes)")));
    let context = context_tar(dockerfile);
    let mut throttle = LineThrottle::default();
    let result = api::build_image(api_port, tag, &context, &mut |line| {
        if let Some(line) = throttle.push(Instant::now(), line) {
            on_progress(RunProgress::Info(line));
        }
    });
    if let Some(line) = throttle.finish() {
        on_progress(RunProgress::Info(line));
    }
    result.map_err(|e| format!("build the app image: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::{chunked_reply, http, scripted_engine};
    use crate::tar::read_back;

    const DESKTOP: &str = "myvm/desktop:abc123def456";

    #[test]
    fn gui_dockerfile_matches_the_golden_text() {
        let text = gui_dockerfile(DESKTOP, &["firefox", "font-dejavu", "firefox"]);
        assert_eq!(
            text,
            "FROM myvm/desktop:abc123def456\n\
             ENTRYPOINT []\n\
             RUN apk add --no-cache firefox font-dejavu && (adduser -D -u 1000 app 2>/dev/null || true)\n\
             USER app\n\
             WORKDIR /home/app\n\
             ENV HOME=/home/app\n"
        );
    }

    #[test]
    fn gui_dockerfile_sorts_packages_and_handles_none() {
        let sorted = gui_dockerfile(DESKTOP, &["vlc", "gimp"]);
        assert!(sorted.contains("RUN apk add --no-cache gimp vlc && "), "{sorted}");
        let bare = gui_dockerfile(DESKTOP, &[]);
        assert!(bare.contains("RUN (adduser -D -u 1000 app 2>/dev/null || true)\n"), "{bare}");
        assert!(!bare.contains("apk add"));
    }

    #[test]
    fn gui_image_tag_is_stable_and_follows_packages_and_base() {
        let file = gui_dockerfile(DESKTOP, &["firefox"]);
        let tag = gui_image_tag("firefox", &file);
        assert_eq!(tag, gui_image_tag("firefox", &file), "the same input gives the same tag");
        let (repo, hash) = tag.split_once(':').unwrap();
        assert_eq!(repo, "myvm/app-firefox");
        assert_eq!(hash.len(), 12);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

        assert_ne!(tag, gui_image_tag("firefox", &gui_dockerfile(DESKTOP, &["firefox", "gimp"])), "packages");
        assert_ne!(tag, gui_image_tag("firefox", &gui_dockerfile("myvm/desktop:000000000000", &["firefox"])), "base");
        assert_ne!(tag, gui_image_tag("gimp", &file), "the id is part of the repository");
    }

    #[test]
    fn gui_image_tag_matches_the_pinned_value() {
        // Pinned so that a change to the hash (and so a rebuild of every app image) is noticed.
        let file = gui_dockerfile(DESKTOP, &["firefox"]);
        assert_eq!(gui_image_tag("firefox", &file), "myvm/app-firefox:ed726281a848");
    }

    #[test]
    fn context_tar_holds_only_the_dockerfile() {
        let archive = context_tar("FROM scratch\n");
        assert_eq!(read_back(&archive), vec![("Dockerfile".to_owned(), 0o644, b"FROM scratch\n".to_vec())]);
    }

    #[test]
    fn the_throttle_passes_one_line_per_interval_and_the_last_line_at_the_end() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut throttle = LineThrottle::default();
        assert_eq!(throttle.push(t0, "a".into()), Some("a".to_owned()));
        assert_eq!(throttle.push(t0 + ms(100), "b".into()), None);
        assert_eq!(throttle.push(t0 + ms(200), "c".into()), None);
        assert_eq!(throttle.finish(), Some("c".to_owned()), "the newest held line is the last one");
        assert_eq!(throttle.finish(), None, "nothing is left after the last line");
        assert_eq!(throttle.push(t0 + ms(400), "d".into()), Some("d".to_owned()));
        assert_eq!(throttle.finish(), None, "a line that was shown is not shown twice");
    }

    #[test]
    fn a_build_streams_its_lines_and_a_failed_build_returns_the_engine_message() {
        let ok = chunked_reply("200 OK", &[b"{\"stream\":\"Step 1/2 : FROM myvm/desktop\\n\"}\n{\"stream\":\"Successfully built\\n\"}\n"]);
        let (port, seen) = scripted_engine(vec![("/build", ok)]);
        let mut lines = Vec::new();
        build_gui_image(port, "myvm/app-x:abc", "FROM scratch\n", &mut |p| lines.push(p)).unwrap();
        assert!(matches!(&lines[0], RunProgress::Info(text) if text.starts_with("Building myvm/app-x:abc")));
        assert!(lines.iter().any(|p| *p == RunProgress::Info("Step 1/2 : FROM myvm/desktop".into())));
        assert_eq!(lines.last(), Some(&RunProgress::Info("Successfully built".into())), "the last line is always shown");
        let (head, body) = seen.lock().unwrap()[0].clone();
        assert!(head.starts_with("POST /build?t=myvm%2Fapp-x%3Aabc"), "{head}");
        assert_eq!(read_back(&body)[0].0, "Dockerfile");

        let failing = chunked_reply("200 OK", &[b"{\"stream\":\"Step 2/2\\n\"}\n{\"errorDetail\":{\"message\":\"E: no such package: nope\"}}\n"]);
        let (port, _) = scripted_engine(vec![("/build", failing)]);
        let err = build_gui_image(port, "myvm/app-x:abc", "FROM scratch\n", &mut |_| {}).unwrap_err();
        assert!(err.contains("E: no such package: nope"), "{err}");

        let refused = http("500 Internal Server Error", "{\"message\":\"no space left\"}");
        let (port, _) = scripted_engine(vec![("/build", vec![refused])]);
        let err = build_gui_image(port, "myvm/app-x:abc", "FROM scratch\n", &mut |_| {}).unwrap_err();
        assert!(err.contains("no space left"), "{err}");
    }
}
