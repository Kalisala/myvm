//! Sound for the desktop (doc section 5a): the mute and volume of the desktop's default output, read and changed
//! through `pactl` in the desktop container. Pure, like the rest of dockerkit: nothing here runs a command. The dock
//! runs the argv builders' output through the engine's exec API, and parses what `pactl` printed with the parsers.

use crate::desktop_access::DESKTOP_PULSE_SOCKET;

/// The default output of the sound server, as `pactl` names it.
pub const DEFAULT_SINK: &str = "@DEFAULT_SINK@";
/// The highest volume the slider offers. Above 100 % the sound distorts, so it is not offered.
pub const MAX_VOLUME: u8 = 100;

/// The mute and volume of the default output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinkState {
    pub muted: bool,
    /// The volume in percent, from 0 to [`MAX_VOLUME`].
    pub volume: u8,
}

/// A change the user made: the mute, or a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioChange {
    Mute(bool),
    Volume(u8),
}

impl AudioChange {
    /// The `pactl` command that makes the change.
    pub fn argv(self) -> Vec<String> {
        match self {
            Self::Mute(muted) => set_mute_argv(muted),
            Self::Volume(volume) => set_volume_argv(volume),
        }
    }
}

/// The environment for `pactl` in the desktop container: the sound server's socket, which the desktop's own
/// runtime directory does not hold by default.
pub fn pactl_env() -> Vec<String> {
    vec![format!("PULSE_SERVER=unix:{DESKTOP_PULSE_SOCKET}")]
}

/// The command that asks whether the desktop container has the sound device. Run once when the dock starts.
pub fn sound_device_check_argv() -> Vec<String> {
    words(&["test", "-e", "/dev/snd"])
}

/// The command that reads the default output's mute state.
pub fn read_mute_argv() -> Vec<String> {
    words(&["pactl", "get-sink-mute", DEFAULT_SINK])
}

/// The command that reads the default output's volume.
pub fn read_volume_argv() -> Vec<String> {
    words(&["pactl", "get-sink-volume", DEFAULT_SINK])
}

/// The command that mutes (`true`) or unmutes (`false`) the default output.
pub fn set_mute_argv(muted: bool) -> Vec<String> {
    words(&["pactl", "set-sink-mute", DEFAULT_SINK, if muted { "1" } else { "0" }])
}

/// The command that sets the default output's volume. The percentage is clamped to `0..=MAX_VOLUME`.
pub fn set_volume_argv(volume: u8) -> Vec<String> {
    let percent = format!("{}%", clamp_volume(i64::from(volume)));
    words(&["pactl", "set-sink-volume", DEFAULT_SINK, &percent])
}

/// A volume from any number, clamped to `0..=MAX_VOLUME`.
pub fn clamp_volume(value: i64) -> u8 {
    value.clamp(0, i64::from(MAX_VOLUME)) as u8
}

/// The mute state in `pactl get-sink-mute` output (`Mute: yes` or `Mute: no`). `None` when the line is not there.
pub fn parse_mute(text: &str) -> Option<bool> {
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix("Mute:")?.trim();
        match value {
            "yes" => Some(true),
            "no" => Some(false),
            _ => None,
        }
    })
}

/// The volume in `pactl get-sink-volume` output: the average of the channels' percentages, rounded, and clamped. Each
/// channel line reads like `front-left: 65536 /  75% / -7.50 dB`. `None` when no percentage is there.
pub fn parse_volume(text: &str) -> Option<u8> {
    let percents: Vec<i64> = text
        .split(|c: char| c.is_whitespace() || c == '/' || c == ',')
        .filter_map(|token| token.strip_suffix('%')?.parse::<i64>().ok())
        .collect();
    if percents.is_empty() {
        return None;
    }
    let sum: i64 = percents.iter().sum();
    let count = percents.len() as i64;
    Some(clamp_volume((sum * 2 + count) / (count * 2)))
}

/// The state from the two command outputs. A missing mute line or volume is an error, with the output that lacked it.
pub fn parse_state(mute_output: &str, volume_output: &str) -> Result<SinkState, String> {
    let muted = parse_mute(mute_output).ok_or_else(|| format!("no mute state in: {}", mute_output.trim()))?;
    let volume = parse_volume(volume_output).ok_or_else(|| format!("no volume in: {}", volume_output.trim()))?;
    Ok(SinkState { muted, volume })
}

fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MUTE_NO: &str = "Mute: no\n";
    const MUTE_YES: &str = "Mute: yes\n";
    const VOLUME_STEREO: &str = "Volume: front-left: 49152 /  75% / -7.50 dB,   front-right: 49152 /  75% / -7.50 dB\n        balance 0.00\n";
    const VOLUME_UNEVEN: &str = "Volume: front-left: 65536 / 100% / 0.00 dB,   front-right: 32768 /  50% / -18.06 dB\n        balance -0.33\n";

    #[test]
    fn the_mute_line_is_read_in_either_state() {
        assert_eq!(parse_mute(MUTE_NO), Some(false));
        assert_eq!(parse_mute(MUTE_YES), Some(true));
        assert_eq!(parse_mute("  Mute: yes"), Some(true), "leading spaces do not matter");
        assert_eq!(parse_mute("Mute: maybe\n"), None, "an unknown value is not a state");
        assert_eq!(parse_mute("Volume: 50%\n"), None);
    }

    #[test]
    fn the_volume_is_the_rounded_average_of_the_channels() {
        assert_eq!(parse_volume(VOLUME_STEREO), Some(75));
        assert_eq!(parse_volume(VOLUME_UNEVEN), Some(75), "(100 + 50) / 2");
        assert_eq!(parse_volume("Volume: mono: 0 / 0% / -inf dB\n"), Some(0));
        assert_eq!(parse_volume("nothing here"), None);
        assert_eq!(parse_volume("Volume: a: 1 / 66% / x, b: 1 / 67% / y"), Some(67), "66.5 rounds up");
    }

    #[test]
    fn a_volume_above_the_maximum_is_clamped() {
        assert_eq!(parse_volume("Volume: a: 1 / 150% / x"), Some(MAX_VOLUME));
        assert_eq!(clamp_volume(-5), 0);
        assert_eq!(clamp_volume(42), 42);
        assert_eq!(clamp_volume(999), MAX_VOLUME);
    }

    #[test]
    fn the_state_needs_both_outputs() {
        assert_eq!(parse_state(MUTE_YES, VOLUME_STEREO), Ok(SinkState { muted: true, volume: 75 }));
        assert!(parse_state("", VOLUME_STEREO).unwrap_err().contains("no mute state"));
        assert!(parse_state(MUTE_NO, "").unwrap_err().contains("no volume"));
    }

    #[test]
    fn the_read_commands_ask_the_default_output() {
        assert_eq!(read_mute_argv(), ["pactl", "get-sink-mute", "@DEFAULT_SINK@"]);
        assert_eq!(read_volume_argv(), ["pactl", "get-sink-volume", "@DEFAULT_SINK@"]);
        assert_eq!(sound_device_check_argv(), ["test", "-e", "/dev/snd"]);
    }

    #[test]
    fn the_change_commands_mute_and_set_the_volume_as_one_argument_each() {
        assert_eq!(set_mute_argv(true), ["pactl", "set-sink-mute", "@DEFAULT_SINK@", "1"]);
        assert_eq!(set_mute_argv(false), ["pactl", "set-sink-mute", "@DEFAULT_SINK@", "0"]);
        assert_eq!(set_volume_argv(40), ["pactl", "set-sink-volume", "@DEFAULT_SINK@", "40%"]);
        assert_eq!(set_volume_argv(250), ["pactl", "set-sink-volume", "@DEFAULT_SINK@", "100%"], "clamped in the command");
        assert_eq!(AudioChange::Volume(7).argv(), set_volume_argv(7));
        assert_eq!(AudioChange::Mute(true).argv(), set_mute_argv(true));
    }

    #[test]
    fn pactl_talks_to_the_desktop_sound_server_socket() {
        assert_eq!(pactl_env(), ["PULSE_SERVER=unix:/run/myvm/pulse/native"]);
    }
}
