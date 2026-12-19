//! The desktop's keyboard layout (doc section 3.9, phase 3b).
//!
//! The desktop's compositor takes its layout from the `XKB_DEFAULT_LAYOUT` and `XKB_DEFAULT_VARIANT` variables
//! of the desktop container. The setting is an xkb layout name such as `us` or `de`, or `auto`, which follows the
//! Windows keyboard. `auto` is resolved from the keyboard layout's language identifier (LANGID) through
//! [`layout_for_langid`], a table that is tested without Windows. Only [`host_langid`] calls Win32.

/// The layouts the desktop card and `myvm docker desktop layout` offer, as xkb names, in display order. `auto`
/// comes first. The names are shown through `dockui::i18n::keyboard_layout_label`.
pub const LAYOUTS: [&str; 21] = [
    "auto", "us", "gb", "de", "fr", "es", "it", "br", "jp", "kr", "tw", "cn", "ru", "se", "no", "dk", "fi", "pl", "tr",
    "cz", "hu",
];

/// The xkb layout for a Windows language identifier (LANGID). The primary language is the low 10 bits of
/// the LANGID and the sublanguage its high 6 bits. Languages without a row here, and Dutch (which stays on the
/// US layout), give `us`. Arabic gives the xkb layout `ara`.
pub fn layout_for_langid(langid: u16) -> &'static str {
    let primary = langid & 0x3ff;
    let sub = langid >> 10;
    match primary {
        // English: the UK sublanguage is the UK layout, every other English is the US one.
        0x09 if sub == 0x02 => "gb",
        0x09 => "us",
        // Portuguese: Brazil only. Portugal, which has no row, gives the US layout.
        0x16 if sub == 0x01 => "br",
        0x16 => "us",
        // Chinese: Traditional (Taiwan) and Simplified (China). Hong Kong and the others give the US layout.
        0x04 if sub == 0x01 => "tw",
        0x04 if sub == 0x02 => "cn",
        0x04 => "us",
        0x07 => "de",
        0x0c => "fr",
        0x0a => "es",
        0x10 => "it",
        0x11 => "jp",
        0x12 => "kr",
        0x19 => "ru",
        0x1d => "se",
        // Norwegian (Bokmål and Nynorsk) gives the `no` layout.
        0x14 => "no",
        0x06 => "dk",
        0x0b => "fi",
        0x15 => "pl",
        0x1f => "tr",
        0x05 => "cz",
        0x0e => "hu",
        0x0d => "il",
        0x01 => "ara",
        _ => "us",
    }
}

/// Whether `name` has the shape of an xkb layout name: two to six lowercase ASCII letters. It does not check
/// that the name exists; the desktop's keyboard setup reports an unknown layout by falling back to US.
pub fn valid_layout_name(name: &str) -> bool {
    (2..=6).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase())
}

/// The layout to use for the setting `setting`: `auto` (or an empty setting) asks `host_langid` for the
/// Windows keyboard and resolves it. Any other value is the layout itself. `host_langid` is called only when
/// it is needed.
pub fn resolve_layout(setting: &str, host_langid: impl FnOnce() -> u16) -> String {
    let setting = setting.trim();
    if setting.is_empty() || setting == machine::vm_config::XKB_LAYOUT_AUTO {
        layout_for_langid(host_langid()).to_owned()
    } else {
        setting.to_owned()
    }
}

/// The LANGID of the keyboard layout of the calling thread, from `GetKeyboardLayout(0)`. It is the low word of
/// the layout handle. Off Windows it is en-US, which is what the tests use.
#[cfg(windows)]
pub fn host_langid() -> u16 {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;
    // SAFETY: GetKeyboardLayout takes a thread id, and 0 means the calling thread. It has no other preconditions.
    let layout = unsafe { GetKeyboardLayout(0) };
    (layout.0 as usize & 0xffff) as u16
}

/// Off Windows there is no keyboard layout to read; en-US stands in.
#[cfg(not(windows))]
pub fn host_langid() -> u16 {
    0x0409
}

#[cfg(test)]
mod tests {
    use super::*;

    const EN_US: u16 = 0x0409;
    const EN_GB: u16 = 0x0809;
    const DE: u16 = 0x0407;
    const FR: u16 = 0x040c;
    const ES: u16 = 0x0c0a;
    const IT: u16 = 0x0410;
    const PT_BR: u16 = 0x0416;
    const PT_PT: u16 = 0x0816;
    const JA: u16 = 0x0411;
    const KO: u16 = 0x0412;
    const ZH_TW: u16 = 0x0404;
    const ZH_CN: u16 = 0x0804;
    const ZH_HK: u16 = 0x0c04;
    const RU: u16 = 0x0419;
    const SV: u16 = 0x041d;
    const NB: u16 = 0x0414;
    const DA: u16 = 0x0406;
    const FI: u16 = 0x040b;
    const PL: u16 = 0x0415;
    const TR: u16 = 0x041f;
    const CS: u16 = 0x0405;
    const HU: u16 = 0x040e;
    const NL: u16 = 0x0413;
    const HE: u16 = 0x040d;
    const AR: u16 = 0x0401;

    #[test]
    fn the_table_maps_each_language_to_its_layout() {
        let table = [
            (EN_US, "us"),
            (EN_GB, "gb"),
            (DE, "de"),
            (FR, "fr"),
            (ES, "es"),
            (IT, "it"),
            (PT_BR, "br"),
            (JA, "jp"),
            (KO, "kr"),
            (ZH_TW, "tw"),
            (ZH_CN, "cn"),
            (RU, "ru"),
            (SV, "se"),
            (NB, "no"),
            (DA, "dk"),
            (FI, "fi"),
            (PL, "pl"),
            (TR, "tr"),
            (CS, "cz"),
            (HU, "hu"),
            (HE, "il"),
            (AR, "ara"),
        ];
        for (langid, layout) in table {
            assert_eq!(layout_for_langid(langid), layout, "LANGID {langid:#06x}");
        }
    }

    #[test]
    fn dutch_and_the_languages_without_a_row_give_us() {
        assert_eq!(layout_for_langid(NL), "us", "Dutch stays on the US layout");
        assert_eq!(layout_for_langid(PT_PT), "us", "Portugal has no row");
        assert_eq!(layout_for_langid(ZH_HK), "us", "Hong Kong has no row");
        assert_eq!(layout_for_langid(0x0000), "us", "an unknown LANGID");
        assert_eq!(layout_for_langid(0x03ff), "us", "an unknown primary language");
    }

    #[test]
    fn auto_follows_the_host_and_an_explicit_layout_does_not_ask() {
        let mut asked = 0;
        let mut host = || {
            asked += 1;
            ZH_TW
        };
        assert_eq!(resolve_layout("auto", &mut host), "tw");
        assert_eq!(resolve_layout("", &mut host), "tw", "an empty setting is auto");
        assert_eq!(resolve_layout("  auto ", &mut host), "tw", "spaces around auto are ignored");
        assert_eq!(asked, 3);

        let never = || panic!("an explicit layout must not read the host keyboard");
        assert_eq!(resolve_layout("de", never), "de");
        assert_eq!(resolve_layout("ara", never), "ara");
    }

    #[test]
    fn layout_names_are_lowercase_letters_of_two_to_six() {
        assert!(valid_layout_name("us"));
        assert!(valid_layout_name("ara"));
        assert!(!valid_layout_name("u"));
        assert!(!valid_layout_name("abcdefg"));
        assert!(!valid_layout_name("US"), "xkb names are lowercase");
        assert!(!valid_layout_name("de intl"));
        assert!(!valid_layout_name("de;rm"));
    }

    #[test]
    fn the_dropdown_offers_auto_and_every_layout_the_table_can_give() {
        assert_eq!(LAYOUTS[0], "auto");
        let outputs = [
            EN_US, EN_GB, DE, FR, ES, IT, PT_BR, JA, KO, ZH_TW, ZH_CN, RU, SV, NB, DA, FI, PL, TR, CS, HU,
        ];
        for langid in outputs {
            let layout = layout_for_langid(langid);
            assert!(LAYOUTS.contains(&layout), "{layout} is not in the dropdown");
        }
        assert!(LAYOUTS.iter().all(|layout| *layout == "auto" || valid_layout_name(layout)));
    }
}
