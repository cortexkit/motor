//! How `ck motor list` and `ck motor cancel --any` write a build's project,
//! folder and times.

use std::path::Path;

/// A name from the computer's disk. It may hold characters that would break a
/// line or steer the terminal.
pub(super) fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The folder, with `~` for the home folder.
pub(super) fn folder(folder: Option<&str>, home: Option<&Path>) -> String {
    let Some(folder) = folder else {
        return "unknown folder".into();
    };
    let below_home = home
        .filter(|home| home.parent().is_some())
        .and_then(|home| Path::new(folder).strip_prefix(home).ok());
    plain(&match below_home {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => {
            let separator = if cfg!(windows) && folder.contains('\\') {
                '\\'
            } else {
                '/'
            };
            format!("~{separator}{}", rest.display())
        }
        None => folder.to_owned(),
    })
}

/// A length of time in its largest one or two units, rounded down.
pub(super) fn span(seconds: u64) -> String {
    let (minutes, hours) = (seconds / 60, seconds / 3600);
    let parts = |big: u64, unit: &str, small: u64, small_unit: &str| match small {
        0 => format!("{big} {unit}"),
        _ => format!("{big} {unit} {small} {small_unit}"),
    };
    if seconds < 60 {
        format!("{seconds} s")
    } else if minutes < 60 {
        format!("{minutes} min")
    } else if hours < 24 {
        parts(hours, "h", minutes % 60, "min")
    } else {
        parts(hours / 24, "d", hours % 24, "h")
    }
}

/// The time since `since_ms`; a clock set back counts as no time.
pub(super) fn since(since_ms: u64, now_ms: u64) -> String {
    span(now_ms.saturating_sub(since_ms) / 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_use_at_most_two_units() {
        for (seconds, expected) in [
            (0, "0 s"),
            (59, "59 s"),
            (60, "1 min"),
            (2_519, "41 min"),
            (3_600, "1 h"),
            (7_500, "2 h 5 min"),
            (86_400, "1 d"),
            (97_200, "1 d 3 h"),
        ] {
            assert_eq!(span(seconds), expected);
        }
        assert_eq!(since(5_000, 1_000), "0 s");
    }

    #[test]
    fn the_home_folder_is_a_tilde_and_control_characters_are_replaced() {
        let home = Some(Path::new("/home/me"));
        for (path, expected) in [
            (Some("/home/me/work/app"), "~/work/app"),
            (Some("/home/me"), "~"),
            (Some("/home/meg/app"), "/home/meg/app"),
            (Some("/srv/a\nb\u{1b}[2J"), "/srv/a?b?[2J"),
            (None, "unknown folder"),
        ] {
            assert_eq!(folder(path, home), expected);
        }
        assert_eq!(folder(Some("/srv/app"), Some(Path::new("/"))), "/srv/app");
        assert_eq!(folder(Some("/srv/app"), None), "/srv/app");
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_folder_keeps_its_backslashes() {
        let home = Some(Path::new(r"C:\Users\me"));
        assert_eq!(folder(Some(r"C:\Users\me\work\app"), home), r"~\work\app");
        assert_eq!(folder(Some(r"D:\work"), home), r"D:\work");
    }
}
