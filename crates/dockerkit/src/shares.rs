//! Windows folders shared with the engine VM (doc section 23, phase 5b-2): the pure half.
//!
//! The VM process serves each share with `p9::serve` on a loopback port, with a token made for that VM start. The
//! engine VM mounts it with a one-shot privileged helper container: `nsenter -t 1 -m` enters the VM's own mount
//! namespace, where `mount -t 9p` puts the share at `/mnt/host/<name>`. The guest reaches the host through the NAT
//! gateway, which maps `10.0.2.2:<port>` to `127.0.0.1:<port>`.
//!
//! This module has no I/O except [`load_dock_shares`]: it validates names and Windows paths, plans which mounts to
//! make and remove, builds the commands, and parses what the commands print. The engine calls are in
//! `apps/myvm/src/docker/shares.rs`. Doc section 23 and `docs/phase5b2-results.md` give the design and the limits.

use std::collections::{BTreeMap, BTreeSet};

/// The longest share name (letters, digits, `-` and `_`).
pub const SHARE_NAME_MAX: usize = 32;
/// The most shares one engine serves. Each one is a listener and a thread in the VM process.
pub const MAX_SHARES: usize = 16;
/// The longest Windows path accepted (the classic `MAX_PATH`, less the terminating NUL).
pub const PATH_MAX: usize = 259;
/// Where the engine mounts each share: `/mnt/host/<name>`, in the engine VM.
pub const GUEST_SHARE_ROOT: &str = "/mnt/host";
/// The engine's `/srv/myvm` folder, which the dock binds at the same path.
pub const SRV_MYVM: &str = "/srv/myvm";
/// The list of mounted shares, one `name rw|ro` per line. The dock reads it through its `/srv/myvm` bind, so it
/// learns the share names without a mount of its own and without a recreate when they change. It holds no token.
pub const SHARE_LIST_FILE: &str = "/srv/myvm/shares.txt";
/// Written first and renamed over [`SHARE_LIST_FILE`], so the dock never reads half a list.
pub const SHARE_LIST_TMP: &str = "/srv/myvm/shares.txt.tmp";
/// The gateway address the guest mounts from. It is `devices::net_nat::GATEWAY_IP`; the app checks the two agree.
pub const GATEWAY_ADDR: &str = "10.0.2.2";
/// The 9P message size the mount asks for (the server's default is 1 MiB, and small reads suit the Docker workloads).
pub const P9_MSIZE: u32 = 65_536;
/// Random bytes behind a token. Printed as lowercase hex, so 32 characters.
pub const TOKEN_BYTES: usize = 16;

/// The image of the helper container that enters the VM's mount namespace. Alpine ships `nsenter` and `sh`.
pub const HELPER_IMAGE: &str = "alpine:3.25";
/// The helper container's name. It is removed after every run, so the name is never in use for long.
pub const HELPER_NAME: &str = "myvm-shares-helper";

/// A share as the user wrote it in `vm.toml` (or on the command line), before it is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareInput {
    pub name: String,
    pub path: String,
    pub read_only: bool,
    /// Lets a drive root such as `C:\` be shared. Off by default: a root gives a container the whole drive.
    pub allow_root: bool,
}

/// A checked share: a valid name and a normalized absolute Windows folder that exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    pub name: String,
    /// Normalized: upper-case drive letter, backslashes, no trailing separator (`C:\` for a root).
    pub path: String,
    pub read_only: bool,
}

/// What one share must look like in the engine: the loopback endpoint the VM process serves it on, and the mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
    pub read_only: bool,
}

/// A share that should be mounted, with the endpoint it must be mounted from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Want {
    pub name: String,
    pub endpoint: Endpoint,
}

/// What a reconcile does, computed from the wanted shares, what this VM process mounted before, and the mount table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    /// Mounts to remove first. Only names the mount table shows, because `umount` fails on anything else.
    pub unmount: Vec<String>,
    /// Shares to mount (after the unmounts), in the order they are wanted.
    pub mount: Vec<Want>,
    /// Shares already mounted from the wanted endpoint. Nothing to do; listed for the share file.
    pub keep: Vec<String>,
}

/// Check a share name: 1 to [`SHARE_NAME_MAX`] characters, ASCII letters, digits, `-` and `_`.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("a share needs a name".to_owned());
    }
    if name.len() > SHARE_NAME_MAX {
        return Err(format!("the name is longer than {SHARE_NAME_MAX} characters"));
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("the name may use only letters, digits, '-' and '_'".to_owned());
    }
    Ok(())
}

/// Device names Windows reserves in every folder, with or without an extension.
const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
    "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Check a Windows folder and return it normalized. It must be an absolute path with a drive letter (`C:\Users\me`).
/// UNC (`\\server\share`), device (`\\.\`, `\\?\`) and relative paths are refused, and so are `.` and `..` in any
/// place. A drive root (`C:\`) is refused unless `allow_root` is set. The folder's existence is checked by the caller.
pub fn validate_path(text: &str, allow_root: bool) -> Result<String, String> {
    if text.is_empty() {
        return Err("the folder path is empty".to_owned());
    }
    if text.len() > PATH_MAX {
        return Err(format!("the path is longer than {PATH_MAX} characters"));
    }
    if text.chars().any(char::is_control) {
        return Err("the path has a control character".to_owned());
    }
    let device = ["\\\\.\\", "\\\\?\\", "//./", "//?/"];
    if device.iter().any(|prefix| text.starts_with(prefix)) {
        return Err("device paths (\\\\.\\ or \\\\?\\) cannot be shared".to_owned());
    }
    if text.starts_with("\\\\") || text.starts_with("//") {
        return Err("network (UNC) paths cannot be shared: map the folder to a drive letter first".to_owned());
    }
    let bytes = text.as_bytes();
    let absolute = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/');
    if !absolute {
        return Err(format!("the folder must be an absolute path with a drive letter, such as C:\\Users\\me\\Pictures, not '{text}'"));
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in text[3..].split(['\\', '/']) {
        if part.is_empty() {
            continue;
        }
        if part == "." || part == ".." {
            return Err("'.' and '..' are not allowed in the folder path".to_owned());
        }
        if part.chars().any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*' | ':')) {
            return Err(format!("'{part}' has a character Windows does not allow in a folder name"));
        }
        if part.ends_with('.') || part.ends_with(' ') {
            return Err(format!("'{part}' ends with a dot or a space, which Windows strips from a folder name"));
        }
        let stem = part.split('.').next().unwrap_or(part).to_ascii_uppercase();
        if RESERVED.contains(&stem.as_str()) {
            return Err(format!("'{part}' is a reserved Windows device name"));
        }
        parts.push(part);
    }
    if parts.is_empty() && !allow_root {
        return Err("a drive root (C:\\) is refused; set allow_root = true to share a whole drive".to_owned());
    }
    let drive = char::from(bytes[0].to_ascii_uppercase());
    Ok(format!("{drive}:\\{}", parts.join("\\")))
}

/// Check one share input: its name, its path and whether the folder exists (`folder_exists` gets the normalized path).
pub fn check_share(input: &ShareInput, folder_exists: impl Fn(&str) -> bool) -> Result<Share, String> {
    validate_name(&input.name)?;
    let path = validate_path(&input.path, input.allow_root)?;
    if !folder_exists(&path) {
        return Err(format!("the folder {path} does not exist"));
    }
    Ok(Share { name: input.name.clone(), path, read_only: input.read_only })
}

/// Check every share and return the good ones plus one message per problem. A bad share is skipped, the others still
/// serve. Names are compared without regard to case, since a Windows user would not tell `Docs` from `docs`. The first
/// use of a name wins; a list longer than [`MAX_SHARES`] keeps only the first ones.
pub fn check_shares(inputs: &[ShareInput], folder_exists: impl Fn(&str) -> bool) -> (Vec<Share>, Vec<String>) {
    let mut problems = Vec::new();
    if inputs.len() > MAX_SHARES {
        problems.push(format!("at most {MAX_SHARES} shares are served; the rest are ignored"));
    }
    let mut shares: Vec<Share> = Vec::new();
    let mut seen = BTreeSet::new();
    for input in inputs.iter().take(MAX_SHARES) {
        match check_share(input, &folder_exists) {
            Ok(share) if seen.insert(share.name.to_ascii_lowercase()) => shares.push(share),
            Ok(share) => problems.push(format!(
                "share '{}': the name is already used (names do not depend on case)",
                share.name
            )),
            Err(e) => problems.push(format!("share '{}': {e}", input.name)),
        }
    }
    (shares, problems)
}

/// The mount point of a share in the engine VM.
pub fn guest_mount_point(name: &str) -> String {
    format!("{GUEST_SHARE_ROOT}/{name}")
}

/// Turn 16 random bytes into the token: lowercase hex, 32 characters.
pub fn token_hex(bytes: &[u8; TOKEN_BYTES]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The `mount` command for one share. Every value in it is checked first: the name by [`validate_name`], the port is a
/// number, and the token is hex, so nothing here needs shell quoting.
pub fn mount_command(name: &str, endpoint: &Endpoint) -> String {
    let mut options = format!(
        "trans=tcp,port={},version=9p2000.L,aname={},msize={P9_MSIZE},access=any,nodev,nosuid",
        endpoint.port, endpoint.token
    );
    if endpoint.read_only {
        options.push_str(",ro");
    }
    format!("mount -t 9p -o {options} {GATEWAY_ADDR} {}", guest_mount_point(name))
}

/// Work out what to mount and unmount. `recorded` is what this VM process has mounted, with its endpoint; `table` is
/// the names the mount table currently shows under [`GUEST_SHARE_ROOT`]. A wanted share that is mounted from its
/// current endpoint is kept. One mounted from an older endpoint (its server was replaced) is unmounted and mounted
/// again, so a stale mount with a dead token is never left in place. A mount the table shows but nothing wants is
/// unmounted.
pub fn plan(wanted: &[Want], recorded: &BTreeMap<String, Endpoint>, table: &BTreeSet<String>) -> Plan {
    let mut out = Plan::default();
    for want in wanted {
        let current = recorded.get(&want.name) == Some(&want.endpoint) && table.contains(&want.name);
        if current {
            out.keep.push(want.name.clone());
            continue;
        }
        if table.contains(&want.name) {
            out.unmount.push(want.name.clone());
        }
        out.mount.push(want.clone());
    }
    for name in table {
        if !wanted.iter().any(|want| &want.name == name) {
            out.unmount.push(name.clone());
        }
    }
    out
}

/// The shell script the helper runs in the VM's namespace. It removes the planned mounts, mounts the missing ones, and
/// writes [`SHARE_LIST_FILE`] with the shares that are mounted now. A failed step prints `FAIL <what>` and the script
/// goes on, so one bad share does not hold back the others. The script always exits 0; the caller reads the `FAIL`
/// lines from the output.
pub fn apply_script(plan: &Plan, wanted: &[Want]) -> String {
    let mut lines = vec![
        // 9p is the filesystem, and TCP is its `9pnet_fd` transport. Both are loaded if the kernel has them as modules.
        "modprobe 9p 2>/dev/null; modprobe 9pnet_fd 2>/dev/null".to_owned(),
        format!("mkdir -p {SRV_MYVM}"),
        format!(": > {SHARE_LIST_TMP}"),
    ];
    for name in &plan.unmount {
        lines.push(format!("umount {} || echo 'FAIL unmount {name}'", guest_mount_point(name)));
    }
    for want in wanted {
        let mode = if want.endpoint.read_only { "ro" } else { "rw" };
        let list_line = format!("echo '{} {mode}' >> {SHARE_LIST_TMP}", want.name);
        if plan.mount.iter().any(|m| m.name == want.name) {
            lines.push(format!(
                "{{ mkdir -p {} && {}; }} && {list_line} || echo 'FAIL mount {}'",
                guest_mount_point(&want.name),
                mount_command(&want.name, &want.endpoint),
                want.name
            ));
        } else if plan.keep.contains(&want.name) {
            lines.push(list_line);
        }
    }
    lines.push(format!("mv {SHARE_LIST_TMP} {SHARE_LIST_FILE}"));
    lines.join("\n")
}

/// The FAIL messages in the output of [`apply_script`], without the `FAIL ` prefix.
pub fn failures(output: &str) -> Vec<String> {
    output.lines().filter_map(|line| line.strip_prefix("FAIL ")).map(str::to_owned).collect()
}

/// The command that runs `argv` in the engine VM's mount namespace, as the helper container starts it. The helper is
/// privileged, shares the host PID namespace (so PID 1 is the VM's init) and uses the host network (so the kernel's 9P
/// connection goes out through the VM's NAT).
pub fn in_vm(argv: &[&str]) -> Vec<String> {
    let mut cmd: Vec<String> = ["nsenter", "-t", "1", "-m", "--"].iter().map(|s| (*s).to_owned()).collect();
    cmd.extend(argv.iter().map(|s| (*s).to_owned()));
    cmd
}

/// The command that prints the VM's mount table.
pub fn list_mounts_command() -> Vec<String> {
    in_vm(&["cat", "/proc/mounts"])
}

/// The command that runs [`apply_script`] in the VM.
pub fn script_command(script: &str) -> Vec<String> {
    in_vm(&["sh", "-c", script])
}

/// The share names mounted as 9P under [`GUEST_SHARE_ROOT`], from the text of `/proc/mounts`.
pub fn mounted_shares(proc_mounts: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for line in proc_mounts.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if let [_, target, fstype, ..] = fields.as_slice()
            && *fstype == "9p"
            && let Some(name) = target.strip_prefix(&format!("{GUEST_SHARE_ROOT}/"))
            && !name.is_empty()
            && !name.contains('/')
        {
            names.insert(name.to_owned());
        }
    }
    names
}

/// A share as the dock sees it: its name and whether it is read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockShare {
    pub name: String,
    pub read_only: bool,
}

impl DockShare {
    /// The path inside the engine VM that a bind mount uses, `/mnt/host/<name>`.
    pub fn guest_path(&self) -> String {
        guest_mount_point(&self.name)
    }
}

/// Parse the share list (`name rw` or `name ro` per line). Blank lines and names that do not check are skipped.
pub fn parse_share_list(text: &str) -> Vec<DockShare> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let name = words.next()?;
            let mode = words.next()?;
            validate_name(name).ok()?;
            let read_only = match mode {
                "ro" => true,
                "rw" => false,
                _ => return None,
            };
            Some(DockShare { name: name.to_owned(), read_only })
        })
        .collect()
}

/// The shares the engine has mounted, as the dock reads them from [`SHARE_LIST_FILE`]. Empty when the file is missing
/// (no shares, or not running in the engine).
pub fn load_dock_shares() -> Vec<DockShare> {
    std::fs::read_to_string(SHARE_LIST_FILE).map(|text| parse_share_list(&text)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(name: &str, path: &str) -> ShareInput {
        ShareInput { name: name.into(), path: path.into(), read_only: false, allow_root: false }
    }

    fn endpoint(port: u16, token: &str, read_only: bool) -> Endpoint {
        Endpoint { port, token: token.into(), read_only }
    }

    #[test]
    fn names_take_letters_digits_dash_and_underscore_up_to_32() {
        assert!(validate_name("photos").is_ok());
        assert!(validate_name("My_Docs-2").is_ok());
        assert!(validate_name(&"a".repeat(SHARE_NAME_MAX)).is_ok());
        assert!(validate_name("").unwrap_err().contains("needs a name"));
        assert!(validate_name(&"a".repeat(SHARE_NAME_MAX + 1)).unwrap_err().contains("32"));
        for bad in ["a b", "a/b", "..", "a.b", "a:b", "héllo", "a\\b", "a$"] {
            assert!(validate_name(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn a_plain_windows_folder_is_normalized() {
        assert_eq!(validate_path("C:\\Users\\me\\Pictures", false).unwrap(), "C:\\Users\\me\\Pictures");
        assert_eq!(validate_path("d:/work/src/", false).unwrap(), "D:\\work\\src", "forward slashes, a lower drive letter");
        assert_eq!(validate_path("C:\\a\\\\b", false).unwrap(), "C:\\a\\b", "doubled separators collapse");
        assert_eq!(validate_path("C:\\中文 資料", false).unwrap(), "C:\\中文 資料", "Unicode names are fine");
    }

    #[test]
    fn relative_unc_and_device_paths_are_refused() {
        for bad in ["Users\\me", "\\Users\\me", "C:", "C:me\\x", "", "\\\\server\\share\\x", "//server/share", "\\\\.\\C:\\x", "\\\\?\\C:\\x", "//./C:/x"] {
            assert!(validate_path(bad, true).is_err(), "{bad:?} must be refused");
        }
        assert!(validate_path("\\\\server\\share", false).unwrap_err().contains("UNC"));
        assert!(validate_path("\\\\?\\C:\\x", false).unwrap_err().contains("device"));
    }

    #[test]
    fn dot_dot_and_dot_components_are_refused_anywhere() {
        for bad in ["C:\\..\\x", "C:\\a\\..\\b", "C:\\a\\.\\b", "C:\\a\\..", "C:/../x"] {
            assert!(validate_path(bad, false).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn a_drive_root_needs_allow_root() {
        assert!(validate_path("C:\\", false).unwrap_err().contains("allow_root"));
        assert!(validate_path("C:", false).is_err(), "a drive without a slash is relative");
        assert_eq!(validate_path("c:\\", true).unwrap(), "C:\\");
        assert!(validate_path("c:", true).is_err(), "allow_root does not make a relative path absolute");
    }

    #[test]
    fn characters_and_reserved_names_windows_refuses_are_refused() {
        for bad in ["C:\\a<b", "C:\\a>b", "C:\\a\"b", "C:\\a|b", "C:\\a?b", "C:\\a*b", "C:\\a:b", "C:\\x\\name.", "C:\\x\\name "] {
            assert!(validate_path(bad, false).is_err(), "{bad:?} must be refused");
        }
        for bad in ["C:\\CON", "C:\\nul.txt", "C:\\lpt3\\x", "C:\\com1.log"] {
            assert!(validate_path(bad, false).unwrap_err().contains("reserved"), "{bad:?}");
        }
        assert!(validate_path("C:\\CONTACTS", false).is_ok(), "a name that only starts with a reserved word is fine");
    }

    #[test]
    fn control_characters_and_long_paths_are_refused() {
        assert!(validate_path("C:\\a\tb", false).unwrap_err().contains("control"));
        let long = format!("C:\\{}", "a".repeat(PATH_MAX));
        assert!(validate_path(&long, false).unwrap_err().contains("longer"));
    }

    #[test]
    fn check_shares_skips_bad_shares_and_reports_each() {
        let inputs = [
            input("good", "C:\\good"),
            input("bad name", "C:\\x"),
            input("nofolder", "C:\\missing"),
            input("root", "C:\\"),
            input("Good", "C:\\other"),
            input("drive", "D:\\data"),
        ];
        let (shares, problems) = check_shares(&inputs, |p| p != "C:\\missing" && p != "C:\\x");
        assert_eq!(shares.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["good", "drive"]);
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("bad name") && p.contains("letters")));
        assert!(problems.iter().any(|p| p.contains("nofolder") && p.contains("does not exist")));
        assert!(problems.iter().any(|p| p.contains("root") && p.contains("allow_root")));
        assert!(problems.iter().any(|p| p.contains("Good") && p.contains("already used")), "{problems:?}");
    }

    #[test]
    fn a_duplicate_name_differing_only_in_case_is_refused_and_the_first_wins() {
        let inputs = [input("Docs", "C:\\a"), input("docs", "C:\\b")];
        let (shares, problems) = check_shares(&inputs, |_| true);
        assert_eq!(shares.len(), 1);
        assert_eq!(shares[0].path, "C:\\a");
        assert_eq!(problems.len(), 1);
    }

    #[test]
    fn more_than_max_shares_keep_the_first_and_say_so() {
        let inputs: Vec<ShareInput> = (0..MAX_SHARES + 2).map(|i| input(&format!("s{i}"), &format!("C:\\d{i}"))).collect();
        let (shares, problems) = check_shares(&inputs, |_| true);
        assert_eq!(shares.len(), MAX_SHARES);
        assert!(problems[0].contains("at most"), "{problems:?}");
    }

    #[test]
    fn the_read_only_flag_is_carried_through() {
        let mut ro = input("ro", "C:\\ro");
        ro.read_only = true;
        let (shares, _) = check_shares(&[ro], |_| true);
        assert!(shares[0].read_only);
    }

    #[test]
    fn token_is_32_lowercase_hex_characters() {
        let bytes = [0xab; TOKEN_BYTES];
        assert_eq!(token_hex(&bytes), "ab".repeat(16));
        let mixed: [u8; TOKEN_BYTES] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 255];
        let text = token_hex(&mixed);
        assert_eq!(text.len(), 32);
        assert_eq!(text, "000102030405060708090a0b0c0d0eff");
    }

    #[test]
    fn mount_command_uses_the_gateway_and_the_documented_options() {
        let rw = mount_command("docs", &endpoint(49001, "t0k", false));
        assert_eq!(
            rw,
            "mount -t 9p -o trans=tcp,port=49001,version=9p2000.L,aname=t0k,msize=65536,access=any,nodev,nosuid 10.0.2.2 /mnt/host/docs"
        );
        let ro = mount_command("docs", &endpoint(49001, "t0k", true));
        assert!(ro.ends_with(",nodev,nosuid,ro 10.0.2.2 /mnt/host/docs"), "{ro}");
    }

    #[test]
    fn the_gateway_address_is_the_nat_gateway() {
        assert_eq!(GATEWAY_ADDR, "10.0.2.2");
    }

    #[test]
    fn plan_mounts_what_is_new_and_keeps_what_is_current() {
        let a = endpoint(1, "aa", false);
        let wanted = [Want { name: "a".into(), endpoint: a.clone() }, Want { name: "b".into(), endpoint: endpoint(2, "bb", true) }];
        let recorded = BTreeMap::from([("a".to_owned(), a.clone())]);
        let table = BTreeSet::from(["a".to_owned()]);
        let p = plan(&wanted, &recorded, &table);
        assert_eq!(p.keep, ["a"]);
        assert_eq!(p.mount, [wanted[1].clone()]);
        assert!(p.unmount.is_empty());
    }

    #[test]
    fn plan_remounts_a_share_whose_endpoint_changed_and_removes_one_no_longer_wanted() {
        let old = endpoint(1, "old", false);
        let wanted = [Want { name: "a".into(), endpoint: endpoint(9, "new", false) }];
        let recorded = BTreeMap::from([("a".to_owned(), old), ("gone".to_owned(), endpoint(3, "g", false))]);
        let table = BTreeSet::from(["a".to_owned(), "gone".to_owned()]);
        let p = plan(&wanted, &recorded, &table);
        assert_eq!(p.unmount, ["a", "gone"]);
        assert_eq!(p.mount, wanted.to_vec());
        assert!(p.keep.is_empty());
    }

    #[test]
    fn plan_does_not_unmount_a_recorded_share_the_table_no_longer_shows() {
        let recorded = BTreeMap::from([("a".to_owned(), endpoint(1, "x", false))]);
        let wanted = [Want { name: "a".into(), endpoint: endpoint(1, "x", false) }];
        let p = plan(&wanted, &recorded, &BTreeSet::new());
        assert!(p.unmount.is_empty(), "umount of a missing mount would fail the whole run");
        assert_eq!(p.mount, wanted.to_vec(), "it is mounted again");
    }

    #[test]
    fn plan_unmounts_a_mount_nothing_recorded_and_remounts_it() {
        let wanted = [Want { name: "a".into(), endpoint: endpoint(1, "x", false) }];
        let p = plan(&wanted, &BTreeMap::new(), &BTreeSet::from(["a".to_owned()]));
        assert_eq!(p.unmount, ["a"], "a mount from before this VM start is not trusted");
        assert_eq!(p.mount, wanted.to_vec());
    }

    #[test]
    fn plan_is_empty_when_everything_is_in_place_and_nothing_is_mounted_or_wanted() {
        assert_eq!(plan(&[], &BTreeMap::new(), &BTreeSet::new()), Plan::default());
    }

    #[test]
    fn apply_script_mounts_removes_and_writes_the_list_last() {
        let wanted = [Want { name: "a".into(), endpoint: endpoint(1, "aa", false) }, Want { name: "b".into(), endpoint: endpoint(2, "bb", true) }];
        let p = Plan { unmount: vec!["old".into()], mount: vec![wanted[1].clone()], keep: vec!["a".into()] };
        let script = apply_script(&p, &wanted);
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(lines[0], "modprobe 9p 2>/dev/null; modprobe 9pnet_fd 2>/dev/null");
        assert_eq!(lines[1], "mkdir -p /srv/myvm");
        assert_eq!(lines[2], ": > /srv/myvm/shares.txt.tmp");
        assert_eq!(lines[3], "umount /mnt/host/old || echo 'FAIL unmount old'");
        assert_eq!(lines[4], "echo 'a rw' >> /srv/myvm/shares.txt.tmp", "a kept share is only listed");
        assert!(lines[5].starts_with("{ mkdir -p /mnt/host/b && mount -t 9p -o trans=tcp,port=2,"), "{}", lines[5]);
        assert!(lines[5].ends_with("10.0.2.2 /mnt/host/b; } && echo 'b ro' >> /srv/myvm/shares.txt.tmp || echo 'FAIL mount b'"), "{}", lines[5]);
        assert_eq!(lines.last().copied(), Some("mv /srv/myvm/shares.txt.tmp /srv/myvm/shares.txt"));
    }

    #[test]
    fn failures_are_the_fail_lines() {
        assert_eq!(failures("ok\nFAIL mount b\n\nFAIL unmount c\n"), ["mount b", "unmount c"]);
        assert!(failures("nothing wrong").is_empty());
    }

    #[test]
    fn engine_commands_enter_the_vm_namespace() {
        assert_eq!(list_mounts_command(), ["nsenter", "-t", "1", "-m", "--", "cat", "/proc/mounts"]);
        assert_eq!(script_command("echo hi"), ["nsenter", "-t", "1", "-m", "--", "sh", "-c", "echo hi"]);
    }

    #[test]
    fn mounted_shares_reads_only_9p_mounts_under_the_share_root() {
        let text = "\
/dev/vda1 / ext4 rw 0 0
none /mnt/host/docs 9p rw,relatime 0 0
none /mnt/host/photos 9p ro 0 0
none /mnt/host 9p rw 0 0
tmpfs /mnt/hostx tmpfs rw 0 0
none /mnt/host/a/b 9p rw 0 0
none /mnt/host/other ext4 rw 0 0
";
        assert_eq!(mounted_shares(text), BTreeSet::from(["docs".to_owned(), "photos".to_owned()]));
    }

    #[test]
    fn the_share_list_round_trips_and_skips_bad_lines() {
        let text = "docs rw\nphotos ro\n\nbad name rw\nx maybe\n  \ncd_1 rw\n";
        let shares = parse_share_list(text);
        assert_eq!(
            shares,
            [
                DockShare { name: "docs".into(), read_only: false },
                DockShare { name: "photos".into(), read_only: true },
                DockShare { name: "cd_1".into(), read_only: false },
            ]
        );
        assert_eq!(shares[1].guest_path(), "/mnt/host/photos");
    }
}
