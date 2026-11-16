//! Reads KDE Plasma keyboard repeat and scroll preferences into `FeelProfile`.

use std::path::{Path, PathBuf};

use oink_foundation::input::FeelProfile;

fn kcminputrc_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("kcminputrc"));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join("kcminputrc"))
}

pub(crate) fn read_feel_profile() -> FeelProfile {
    let Some(path) = kcminputrc_path() else {
        return FeelProfile::default();
    };
    read_feel_profile_from(&path)
}

pub(crate) fn read_feel_profile_from(path: &Path) -> FeelProfile {
    let Ok(text) = std::fs::read_to_string(path) else {
        return FeelProfile::default();
    };
    parse_kcminputrc(&text)
}

pub(crate) fn parse_kcminputrc(contents: &str) -> FeelProfile {
    let mut profile = FeelProfile::default();
    let mut section = String::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed.to_ascii_lowercase();
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if section == "[keyboard]" {
            if key.eq_ignore_ascii_case("RepeatDelay")
                && let Ok(ms) = val.parse::<u32>()
            {
                profile.key_repeat_delay_ms = ms.clamp(100, 2000);
            } else if key.eq_ignore_ascii_case("RepeatRate")
                && let Ok(hz) = val.parse::<f64>()
                && hz.is_finite()
                && hz > 0.0
            {
                let interval = (1000.0 / hz).round() as u32;
                profile.key_repeat_interval_ms = interval.clamp(5, 1000);
            }
        } else if key.eq_ignore_ascii_case("NaturalScroll")
            && let Some(enabled) = parse_bool(val)
        {
            if section.contains("touchpad") {
                profile.natural_scroll_touchpad = enabled;
            } else if section == "[mouse]" || section.contains("[libinput]") {
                profile.natural_scroll_mouse = enabled;
            }
        }
    }
    profile
}

fn parse_bool(s: &str) -> Option<bool> {
    if s.eq_ignore_ascii_case("true") || s == "1" {
        Some(true)
    } else if s.eq_ignore_ascii_case("false") || s == "0" {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kde_kcminputrc_repeat_and_natural_scroll() {
        let cfg = r#"
[Keyboard]
RepeatDelay=400
RepeatRate=40

[Mouse]
NaturalScroll=true

[Libinput][1234][5678][ELAN Touchpad]
NaturalScroll=true
"#;
        let p = parse_kcminputrc(cfg);
        assert_eq!(p.key_repeat_delay_ms, 400);
        assert_eq!(p.key_repeat_interval_ms, 25);
        assert!(p.natural_scroll_mouse);
        assert!(p.natural_scroll_touchpad);
    }

    #[test]
    fn missing_file_returns_default() {
        let p = parse_kcminputrc("");
        assert_eq!(p, FeelProfile::default());
    }
}
