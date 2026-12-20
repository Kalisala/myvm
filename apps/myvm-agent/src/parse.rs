//! Parsers for the agent: the output of `lswt` and `wlr-randr`, and the JSON bodies and argument lists the
//! endpoints take. All pure, all tested on sample text.

use serde_json::Value;

/// Most elements an `argv` may have.
pub const ARGV_MAX_ELEMENTS: usize = 32;
/// Most bytes one `argv` element may have.
pub const ARGV_MAX_ELEMENT_BYTES: usize = 4 * 1024;
/// The output mode bounds of `POST /mode`, in pixels.
pub const MODE_MIN: u32 = 320;
pub const MODE_MAX: u32 = 8192;
/// The largest clipboard text, in bytes (`GET` and `POST /clipboard`).
pub const CLIPBOARD_MAX_BYTES: usize = 256 * 1024;

/// One toplevel window from `lswt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub app_id: String,
    pub title: String,
}

/// Parse `lswt -c ta` output: one window per line, the title then the app-id, separated by a comma (lswt's fixed delimiter). The app-id is the
/// last field, so a title that contains a comma still parses. A line without a comma is not a window and is skipped.
pub fn parse_lswt(text: &str) -> Vec<Window> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let (title, app_id) = line.rsplit_once(',')?;
            Some(Window { app_id: app_id.trim().to_owned(), title: title.trim_end().to_owned() })
        })
        .collect()
}

/// One mode of an output, as `wlr-randr` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub current: bool,
}

/// One output (a monitor or the virtual output) and its modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub name: String,
    pub modes: Vec<Mode>,
}

/// Parse `wlr-randr` output. An output's header line starts in column 0 and its name is the first word. A mode line
/// is indented and starts with `WIDTHxHEIGHT`, and it is the current one when the line says `current`. Other lines
/// (make, position, enabled) are ignored.
pub fn parse_outputs(text: &str) -> Vec<Output> {
    let mut outputs: Vec<Output> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            let name = line.split_whitespace().next().unwrap_or_default().to_owned();
            outputs.push(Output { name, modes: Vec::new() });
            continue;
        }
        let Some(output) = outputs.last_mut() else { continue };
        let trimmed = line.trim_start();
        let Some(first) = trimmed.split_whitespace().next() else { continue };
        let Some((w, h)) = first.split_once('x') else { continue };
        let (Ok(width), Ok(height)) = (w.parse::<u32>(), h.parse::<u32>()) else { continue };
        output.modes.push(Mode { width, height, current: trimmed.contains("current") });
    }
    outputs.retain(|o| !o.name.is_empty());
    outputs
}

/// The name of the first output, which the mode endpoint changes.
pub fn first_output_name(outputs: &[Output]) -> Option<&str> {
    outputs.first().map(|o| o.name.as_str())
}

/// The size of the first output's current mode.
pub fn current_size(outputs: &[Output]) -> Option<(u32, u32)> {
    outputs
        .iter()
        .flat_map(|o| o.modes.iter())
        .find(|m| m.current)
        .map(|m| (m.width, m.height))
}

/// The `grim -s` factor that makes a capture of an output `current_width` pixels wide `target_width` pixels wide.
pub fn scale_for(target_width: u32, current_width: u32) -> f64 {
    f64::from(target_width) / f64::from(current_width)
}

/// Check a requested output mode. Both sides must be in [`MODE_MIN`]..=[`MODE_MAX`].
pub fn validate_mode(width: u64, height: u64) -> Result<(u32, u32), String> {
    let in_range = |v: u64| (u64::from(MODE_MIN)..=u64::from(MODE_MAX)).contains(&v);
    if !in_range(width) || !in_range(height) {
        return Err(format!("width and height must each be {MODE_MIN} to {MODE_MAX} pixels"));
    }
    Ok((width as u32, height as u32))
}

/// Read `{"width": W, "height": H}` from a `POST /mode` body and validate it.
pub fn parse_mode_body(body: &[u8]) -> Result<(u32, u32), String> {
    let value = parse_object(body)?;
    let width = integer_field(&value, "width")?;
    let height = integer_field(&value, "height")?;
    validate_mode(width, height)
}

/// Read `{"argv": [...]}` from a `POST /launch` body. Every element must be a string. The argument list is checked
/// by [`validate_argv`].
pub fn parse_launch_body(body: &[u8]) -> Result<Vec<String>, String> {
    let value = parse_object(body)?;
    let items = value
        .get("argv")
        .and_then(Value::as_array)
        .ok_or_else(|| "the body needs an \"argv\" array".to_owned())?;
    items
        .iter()
        .map(|item| item.as_str().map(str::to_owned).ok_or_else(|| "every argv element must be a string".to_owned()))
        .collect()
}

/// Check an argument list for `POST /launch`: not empty, at most [`ARGV_MAX_ELEMENTS`] elements of at most
/// [`ARGV_MAX_ELEMENT_BYTES`] bytes, no NUL bytes, and a first element that is a bare program name or an absolute
/// path. Whether the program exists is checked separately, on the desktop.
pub fn validate_argv(argv: &[String]) -> Result<(), String> {
    let Some(program) = argv.first() else {
        return Err("argv is empty".to_owned());
    };
    if argv.len() > ARGV_MAX_ELEMENTS {
        return Err(format!("argv has more than {ARGV_MAX_ELEMENTS} elements"));
    }
    if argv.iter().any(|arg| arg.len() > ARGV_MAX_ELEMENT_BYTES) {
        return Err(format!("an argv element is over {ARGV_MAX_ELEMENT_BYTES} bytes"));
    }
    if argv.iter().any(|arg| arg.contains('\0')) {
        return Err("argv contains a NUL byte".to_owned());
    }
    if program.starts_with('/') {
        return Ok(());
    }
    let bare = !program.is_empty()
        && program != "."
        && program != ".."
        && program.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if bare {
        Ok(())
    } else {
        Err("argv[0] must be a bare program name or an absolute path".to_owned())
    }
}

/// Read `{"text": "..."}` from a `POST /clipboard` body, checking the size limit.
pub fn parse_clipboard_body(body: &[u8]) -> Result<String, String> {
    let value = parse_object(body)?;
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "the body needs a \"text\" string".to_owned())?;
    if text.len() > CLIPBOARD_MAX_BYTES {
        return Err(format!("the text is over {CLIPBOARD_MAX_BYTES} bytes"));
    }
    Ok(text.to_owned())
}

fn parse_object(body: &[u8]) -> Result<Value, String> {
    let value: Value = serde_json::from_slice(body).map_err(|e| format!("the body is not JSON: {e}"))?;
    if value.is_object() { Ok(value) } else { Err("the body must be a JSON object".to_owned()) }
}

fn integer_field(value: &Value, name: &str) -> Result<u64, String> {
    value
        .get(name)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("\"{name}\" must be a whole number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LSWT: &str = "foot,foot\n\
        Mozilla Firefox,firefox\n\
        \n\
        vim,Title with a,tab\n\
        not a window line\n";

    #[test]
    fn lswt_lines_give_the_title_and_the_app_id() {
        let windows = parse_lswt(LSWT);
        assert_eq!(
            windows,
            vec![
                Window { app_id: "foot".into(), title: "foot".into() },
                Window { app_id: "firefox".into(), title: "Mozilla Firefox".into() },
                Window { app_id: "tab".into(), title: "vim,Title with a".into() },
            ]
        );
        assert!(parse_lswt("").is_empty());
    }

    const WLR_RANDR: &str = "Virtual-1 \"Unknown Unknown (Virtual-1)\"
  Make: Unknown
  Model: Unknown
  Physical size: 0x0 mm
  Enabled: yes
  Modes:
    1280x800 px, 60.000 Hz (preferred)
    1600x1000 px, 60.000 Hz (current)
    1024x768 px, 60.000 Hz
  Position: 0,0
eDP-2 \"panel\"
  Modes:
    1920x1080 px, 60.000 Hz
";

    #[test]
    fn wlr_randr_outputs_and_their_modes_parse() {
        let outputs = parse_outputs(WLR_RANDR);
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].name, "Virtual-1");
        assert_eq!(outputs[0].modes.len(), 3);
        assert_eq!(outputs[0].modes[1], Mode { width: 1600, height: 1000, current: true });
        assert!(!outputs[0].modes[0].current, "preferred is not current");
        assert_eq!(outputs[1].name, "eDP-2");
        assert_eq!(first_output_name(&outputs), Some("Virtual-1"));
    }

    #[test]
    fn the_current_size_is_the_current_mode_of_the_first_output_that_has_one() {
        assert_eq!(current_size(&parse_outputs(WLR_RANDR)), Some((1600, 1000)));
        assert_eq!(current_size(&parse_outputs("Virtual-1 \"x\"\n  Modes:\n    800x600 px, 60.000 Hz\n")), None);
        assert_eq!(current_size(&[]), None);
        assert_eq!(first_output_name(&[]), None);
    }

    #[test]
    fn a_screenshot_scale_is_the_target_over_the_current_width() {
        assert!((scale_for(800, 1600) - 0.5).abs() < 1e-9);
        assert!((scale_for(3200, 1600) - 2.0).abs() < 1e-9);
    }

    #[test]
    fn modes_are_validated_at_both_ends_of_the_range() {
        assert_eq!(validate_mode(320, 320), Ok((320, 320)));
        assert_eq!(validate_mode(8192, 8192), Ok((8192, 8192)));
        assert!(validate_mode(319, 800).is_err());
        assert!(validate_mode(800, 8193).is_err());
        assert!(validate_mode(u64::MAX, 800).is_err(), "no truncation to a valid value");
    }

    #[test]
    fn mode_bodies_need_two_whole_numbers_in_range() {
        assert_eq!(parse_mode_body(br#"{"width":1280,"height":800}"#), Ok((1280, 800)));
        assert!(parse_mode_body(br#"{"width":1280}"#).unwrap_err().contains("height"));
        assert!(parse_mode_body(br#"{"width":"1280","height":800}"#).is_err());
        assert!(parse_mode_body(br#"{"width":-1,"height":800}"#).is_err());
        assert!(parse_mode_body(br#"{"width":100,"height":800}"#).is_err());
        assert!(parse_mode_body(b"[]").unwrap_err().contains("object"));
        assert!(parse_mode_body(b"{nope").unwrap_err().contains("not JSON"));
    }

    #[test]
    fn launch_bodies_must_hold_an_argv_of_strings() {
        assert_eq!(parse_launch_body(br#"{"argv":["foot","-e","sh"]}"#).unwrap(), ["foot", "-e", "sh"]);
        assert!(parse_launch_body(br#"{"argv":"foot"}"#).is_err());
        assert!(parse_launch_body(br#"{"argv":["foot",3]}"#).unwrap_err().contains("string"));
        assert!(parse_launch_body(br#"{}"#).is_err());
    }

    #[test]
    fn argv_validation_covers_size_shape_and_the_program_name() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        assert!(validate_argv(&s(&["foot"])).is_ok());
        assert!(validate_argv(&s(&["/usr/bin/foot", "--version"])).is_ok());
        assert!(validate_argv(&[]).unwrap_err().contains("empty"));
        assert!(validate_argv(&s(&["sh", "-c", "rm -rf /"])).is_ok(), "arguments are not interpreted");
        assert!(validate_argv(&s(&["./foot"])).is_err(), "a relative path is refused");
        assert!(validate_argv(&s(&["a/b"])).is_err());
        assert!(validate_argv(&s(&[".."])).is_err());
        assert!(validate_argv(&s(&["foo bar"])).is_err());
        assert!(validate_argv(&s(&[""])).is_err());
        assert!(validate_argv(&s(&["foot", "a\0b"])).unwrap_err().contains("NUL"));
        let many: Vec<String> = (0..=ARGV_MAX_ELEMENTS).map(|i| i.to_string()).collect();
        let mut thirty_two = many.clone();
        thirty_two.truncate(ARGV_MAX_ELEMENTS);
        assert!(validate_argv(&thirty_two).is_ok(), "32 elements are fine");
        assert!(validate_argv(&many).unwrap_err().contains("32"));
        let big = vec!["foot".to_owned(), "x".repeat(ARGV_MAX_ELEMENT_BYTES + 1)];
        assert!(validate_argv(&big).unwrap_err().contains("over"));
        let exact = vec!["foot".to_owned(), "x".repeat(ARGV_MAX_ELEMENT_BYTES)];
        assert!(validate_argv(&exact).is_ok(), "exactly 4 KiB is fine");
    }

    #[test]
    fn clipboard_bodies_need_text_under_the_limit() {
        assert_eq!(parse_clipboard_body(br#"{"text":"h\u00e9llo\n"}"#).unwrap(), "h\u{e9}llo\n");
        assert!(parse_clipboard_body(br#"{"text":5}"#).is_err());
        assert!(parse_clipboard_body(br#"{"other":"x"}"#).is_err());
        let over = format!(r#"{{"text":"{}"}}"#, "a".repeat(CLIPBOARD_MAX_BYTES + 1));
        assert!(parse_clipboard_body(over.as_bytes()).unwrap_err().contains("over"));
        let exact = format!(r#"{{"text":"{}"}}"#, "a".repeat(CLIPBOARD_MAX_BYTES));
        assert!(parse_clipboard_body(exact.as_bytes()).is_ok());
    }
}
