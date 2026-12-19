//! Live check of the file editing engine against a real engine. Ignored by default: it creates and removes
//! containers named `rtest-files*`. Run with `MYVM_TEST_PORT=2375 cargo test -p dockerkit --test live_files
//! -- --ignored --nocapture`.

use dockerkit::api::{self, ContainerAction, ContainerSpec};
use dockerkit::files::{self, FileError, Live, Persistence, export_to_srv, list_dir, read_file, write_file};

fn port() -> u16 {
    std::env::var("MYVM_TEST_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(2375)
}

fn cleanup(port: u16) {
    for name in ["rtest-files", "rtest-files-dock"] {
        let _ = api::remove_container(port, name, true);
    }
}

fn start(port: u16, name: &str) {
    let spec = ContainerSpec { name: name.to_owned(), image: "nginx:alpine".to_owned(), ..Default::default() };
    let id = api::create_container(port, &spec).expect("create");
    api::container_action(port, &id, ContainerAction::Start).expect("start");
}

#[test]
#[ignore = "needs a running engine"]
fn read_edit_list_and_export_files_in_a_running_container() {
    let port = port();
    cleanup(port);
    assert!(api::image_exists(port, "nginx:alpine"), "pull nginx:alpine on the engine first");
    start(port, "rtest-files");
    start(port, "rtest-files-dock");
    let engine = Live { port };

    let result = std::panic::catch_unwind(|| {
        // Read, edit, read back.
        let file = read_file(&engine, "rtest-files", "/etc/nginx/conf.d/default.conf", files::MAX_TEXT_BYTES).expect("read");
        assert!(file.text.contains("listen"), "{}", file.text);
        let edited = format!("{}# edited by the test\n", file.text);
        write_file(&engine, "rtest-files", "/etc/nginx/conf.d/default.conf", Some(&file), &edited, false).expect("write");
        let again = read_file(&engine, "rtest-files", "/etc/nginx/conf.d/default.conf", files::MAX_TEXT_BYTES).unwrap();
        assert!(again.text.ends_with("# edited by the test\n"));
        assert_eq!(again.mode, file.mode, "mode kept");

        // A new file in a new folder, and the errors.
        write_file(&engine, "rtest-files", "/srv/new/dir/a.txt", None, "hi\n", true).expect("create with parents");
        assert_eq!(read_file(&engine, "rtest-files", "/srv/new/dir/a.txt", 1024).unwrap().text, "hi\n");
        assert!(matches!(read_file(&engine, "rtest-files", "/nope", 1024), Err(FileError::NotFound)));
        assert!(matches!(read_file(&engine, "rtest-files", "/etc/nginx", 1024), Err(FileError::IsDirectory)));
        assert!(matches!(read_file(&engine, "rtest-files", "/usr/sbin/nginx", 1 << 20), Err(FileError::Binary | FileError::TooLarge { .. })));

        // Listing.
        let entries = list_dir(&engine, "rtest-files", "/etc/nginx").expect("list");
        assert!(entries.iter().any(|e| e.name == "conf.d" && e.is_dir), "{entries:?}");
        assert!(entries.iter().any(|e| e.name == "nginx.conf" && !e.is_dir), "{entries:?}");

        // Persistence from the real inspect output.
        let raw = api::inspect_container_raw(port, "rtest-files").unwrap();
        let mounts = files::mounts_from_inspect(&raw);
        assert_eq!(files::persistence_of("/etc/nginx/nginx.conf", &mounts), Persistence::Layer);

        // Export a config file to a folder that stands in for the dock's /srv/myvm.
        let _ = engine_exec(&engine, "rtest-files-dock", &["mkdir", "-p", "/srv/myvm"]);
        export_to_srv(&engine, "rtest-files", "/etc/nginx/nginx.conf", &engine, "rtest-files-dock", "/srv/myvm/rtest-files/nginx.conf")
            .expect("export");
        let exported = read_file(&engine, "rtest-files-dock", "/srv/myvm/rtest-files/nginx.conf", files::MAX_TEXT_BYTES).unwrap();
        assert!(exported.text.contains("worker_processes"));
    });
    cleanup(port);
    result.unwrap();
}

fn engine_exec(engine: &Live, container: &str, cmd: &[&str]) -> Result<(), String> {
    use dockerkit::files::FileEngine;
    let cmd: Vec<String> = cmd.iter().map(|s| (*s).to_owned()).collect();
    engine.exec(container, &cmd).map(|_| ())
}
