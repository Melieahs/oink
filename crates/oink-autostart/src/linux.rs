//! Linux XDG autostart management via `~/.config/autostart/oink.desktop`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{AUTOSTART_ARG, LaunchAtLoginProblem, LaunchAtLoginState, LaunchAtLoginStatus};

const DESKTOP_FILENAME: &str = "oink.desktop";

fn autostart_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("autostart"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".config").join("autostart"))
}

fn desktop_file_path() -> Option<PathBuf> {
    autostart_dir().map(|dir| dir.join(DESKTOP_FILENAME))
}

fn is_hidden(contents: &str) -> bool {
    contents.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.eq_ignore_ascii_case("Hidden=true")
    })
}

fn render_desktop_entry(exe: &Path) -> String {
    let escaped = exe
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Oink\n\
         Comment=Share keyboard, mouse, and audio across devices\n\
         Exec=\"{escaped}\" {AUTOSTART_ARG}\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

fn status_at(path: Option<&Path>) -> LaunchAtLoginStatus {
    let Some(path) = path else {
        return LaunchAtLoginStatus::unavailable(LaunchAtLoginProblem::SystemUnavailable);
    };
    match std::fs::read_to_string(path) {
        Ok(contents) => {
            if is_hidden(&contents) {
                LaunchAtLoginStatus::new(LaunchAtLoginState::Disabled, None)
            } else {
                LaunchAtLoginStatus::new(LaunchAtLoginState::Enabled, None)
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            LaunchAtLoginStatus::new(LaunchAtLoginState::Disabled, None)
        }
        Err(_) => LaunchAtLoginStatus::unavailable(LaunchAtLoginProblem::SystemUnavailable),
    }
}

fn set_enabled_at(path: Option<&Path>, enabled: bool, exe: &Path) -> Result<LaunchAtLoginStatus, String> {
    let path = path.ok_or_else(|| "autostart_dir_unavailable".to_owned())?;
    if enabled {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("autostart_mkdir_failed: {e}"))?;
        }
        std::fs::write(path, render_desktop_entry(exe))
            .map_err(|e| format!("autostart_write_failed: {e}"))?;
    } else {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("autostart_remove_failed: {err}")),
        }
    }
    Ok(status_at(Some(path)))
}

pub(crate) fn status() -> LaunchAtLoginStatus {
    status_at(desktop_file_path().as_deref())
}

pub(crate) fn set_enabled(enabled: bool) -> Result<LaunchAtLoginStatus, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe_failed: {e}"))?;
    set_enabled_at(desktop_file_path().as_deref(), enabled, &exe)
}

pub(crate) fn open_system_settings() -> Result<(), String> {
    let spawn_detached = |mut cmd: Command| -> std::io::Result<()> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
    };
    let mut kcm = Command::new("systemsettings");
    kcm.arg("kcm_autostart");
    if spawn_detached(kcm).is_ok() {
        return Ok(());
    }
    if let Some(dir) = autostart_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let mut xdg = Command::new("xdg-open");
        xdg.arg(dir);
        if spawn_detached(xdg).is_ok() {
            return Ok(());
        }
    }
    Err("unsupported_platform".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_lifecycle_in_temp_dir() {
        let base = std::env::temp_dir().join(format!(
            "oink-autostart-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = base.join("autostart").join(DESKTOP_FILENAME);
        let exe = Path::new("/usr/bin/oink");

        assert_eq!(status_at(Some(&path)).state, LaunchAtLoginState::Disabled);

        let enabled = set_enabled_at(Some(&path), true, exe).unwrap();
        assert_eq!(enabled.state, LaunchAtLoginState::Enabled);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Exec=\"/usr/bin/oink\" --autostart"));
        assert_eq!(status_at(Some(&path)).state, LaunchAtLoginState::Enabled);

        std::fs::write(&path, format!("{text}Hidden=true\n")).unwrap();
        assert_eq!(status_at(Some(&path)).state, LaunchAtLoginState::Disabled);

        let disabled = set_enabled_at(Some(&path), false, exe).unwrap();
        assert_eq!(disabled.state, LaunchAtLoginState::Disabled);
        assert!(!path.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
