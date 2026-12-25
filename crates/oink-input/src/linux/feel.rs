//! Reads KDE Plasma (kcminputrc) or GNOME (gsettings) keyboard repeat and scroll
//! preferences into `FeelProfile`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use oink_foundation::input::FeelProfile;

const GNOME_CACHE_TTL: Duration = Duration::from_secs(5);

fn kcminputrc_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("kcminputrc"));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join("kcminputrc"))
}

fn is_gnome_desktop() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
        desktop
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("gnome") || name.eq_ignore_ascii_case("ubuntu"))
    })
}

pub(crate) fn read_feel_profile() -> FeelProfile {
    if is_gnome_desktop()
        && let Some(profile) = read_gnome_feel_profile()
    {
        return profile;
    }
    let Some(path) = kcminputrc_path() else {
        return FeelProfile::default();
    };
    read_feel_profile_from(&path)
}

fn read_gnome_feel_profile() -> Option<FeelProfile> {
    static CACHE: OnceLock<Mutex<Option<(Instant, FeelProfile)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((at, profile)) = guard.as_ref()
        && at.elapsed() < GNOME_CACHE_TTL
    {
        return Some(profile.clone());
    }
    let keyboard = gsettings_list("org.gnome.desktop.peripherals.keyboard")?;
    let touchpad = gsettings_list("org.gnome.desktop.peripherals.touchpad");
    let mouse = gsettings_list("org.gnome.desktop.peripherals.mouse");
    let profile = parse_gnome_peripherals(
        &keyboard,
        touchpad.as_deref().unwrap_or(""),
        mouse.as_deref().unwrap_or(""),
    );
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), profile.clone()));
    }
    Some(profile)
}

fn gsettings_list(schema: &str) -> Option<String> {
    let output = Command::new("gsettings")
        .args(["list-recursively", schema])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

pub(crate) fn parse_gnome_peripherals(keyboard: &str, touchpad: &str, mouse: &str) -> FeelProfile {
    let mut profile = FeelProfile::default();
    if let Some(delay) = gsettings_value(keyboard, "delay").and_then(|v| v.parse::<u32>().ok()) {
        profile.key_repeat_delay_ms = delay.clamp(100, 2000);
    }
    if let Some(interval) = gsettings_value(keyboard, "repeat-interval").and_then(|v| v.parse::<u32>().ok()) {
        profile.key_repeat_interval_ms = interval.clamp(5, 1000);
    }
    if let Some(enabled) = gsettings_value(touchpad, "natural-scroll").and_then(parse_bool) {
        profile.natural_scroll_touchpad = enabled;
    }
    if let Some(enabled) = gsettings_value(mouse, "natural-scroll").and_then(parse_bool) {
        profile.natural_scroll_mouse = enabled;
    }
    profile
}

/// Find `key` in `gsettings list-recursively` output and return its raw value,
/// e.g. `org.gnome.desktop.peripherals.keyboard delay uint32 500` -> `"500"`,
/// or `org.gnome.desktop.peripherals.touchpad natural-scroll true` -> `"true"`.
fn gsettings_value<'a>(list: &'a str, key: &str) -> Option<&'a str> {
    list.lines().find_map(|line| {
        let line = line.trim();
        let (_schema, rest) = line.split_once(' ')?;
        let (name, value) = rest.trim_start().split_once(' ')?;
        if name != key {
            return None;
        }
        let value = value.trim();
        Some(value.rsplit(' ').next().unwrap_or(value))
    })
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

    #[test]
    fn parses_gnome_gsettings_peripherals() {
        let keyboard = "\
org.gnome.desktop.peripherals.keyboard delay uint32 350
org.gnome.desktop.peripherals.keyboard repeat true
org.gnome.desktop.peripherals.keyboard repeat-interval uint32 25
";
        let touchpad = "org.gnome.desktop.peripherals.touchpad natural-scroll false\n";
        let mouse = "org.gnome.desktop.peripherals.mouse natural-scroll true\n";
        let p = parse_gnome_peripherals(keyboard, touchpad, mouse);
        assert_eq!(p.key_repeat_delay_ms, 350);
        assert_eq!(p.key_repeat_interval_ms, 25);
        assert!(!p.natural_scroll_touchpad);
        assert!(p.natural_scroll_mouse);

        let defaults = parse_gnome_peripherals("", "", "");
        assert_eq!(defaults, FeelProfile::default());
    }
}
