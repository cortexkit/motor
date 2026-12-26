//! Platform-independent discovery of tracked JavaScript install roots.
use std::path::Path;
#[cfg(any(target_os = "linux", windows, test))]
use std::{collections::BTreeMap, path::PathBuf};

#[cfg(any(target_os = "linux", windows, test))]
pub(crate) const JAVASCRIPT_LOCKFILES: [&str; 4] = [
    "bun.lock",
    "bun.lockb",
    "package-lock.json",
    "pnpm-lock.yaml",
];
#[cfg(any(target_os = "linux", windows, test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct JavascriptInstall {
    pub directory: PathBuf,
    pub lockfile: &'static str,
}

/// A tracked lockfile or manifest that names no project Motor can install.
#[cfg(any(target_os = "linux", windows, test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct JavascriptSkip {
    /// The file that made the directory look like a project.
    pub file: PathBuf,
    pub reason: &'static str,
}

#[cfg(any(target_os = "linux", windows, test))]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct JavascriptDiscovery {
    pub installs: Vec<JavascriptInstall>,
    pub skipped: Vec<JavascriptSkip>,
}

#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn discover_javascript_installs(paths: &[PathBuf]) -> JavascriptDiscovery {
    let mut directories: BTreeMap<PathBuf, (bool, [bool; 4])> = BTreeMap::new();
    for path in paths {
        let name = path.file_name().unwrap_or_default();
        if name == "package.json" || JAVASCRIPT_LOCKFILES.iter().any(|lock| name == *lock) {
            let entry = directories
                .entry(path.parent().unwrap_or(Path::new("")).to_path_buf())
                .or_default();
            if name == "package.json" {
                entry.0 = true;
            } else if let Some(i) = JAVASCRIPT_LOCKFILES.iter().position(|lock| name == *lock) {
                entry.1[i] = true;
            }
        }
    }
    let mut found = JavascriptDiscovery::default();
    for (directory, (manifest, locks)) in directories {
        let lockfile = locks
            .iter()
            .position(|present| *present)
            .map(|i| JAVASCRIPT_LOCKFILES[i]);
        match (manifest, lockfile) {
            // Motor installs only what a lockfile fixes, so these are left
            // alone. The job still runs, because its command may need none of it.
            (false, Some(lockfile)) => found.skipped.push(JavascriptSkip {
                file: directory.join(lockfile),
                reason: "there is no package.json next to this lockfile",
            }),
            (true, None) if directory.as_os_str().is_empty() => found.skipped.push(JavascriptSkip {
                file: "package.json".into(),
                reason: "there is no lockfile next to it that Motor can install from (bun.lock, bun.lockb, package-lock.json or pnpm-lock.yaml)",
            }),
            (true, Some(lockfile)) => found.installs.push(JavascriptInstall { directory, lockfile }),
            _ => {}
        }
    }
    found.installs.sort_by(|a, b| {
        (a.directory.components().count(), &a.directory)
            .cmp(&(b.directory.components().count(), &b.directory))
    });
    found
}

/// The one-line warning, ending in a newline, for a project whose install was
/// not attempted. `file` is relative to `repository`.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn install_skipped_warning(repository: &str, file: &Path, reason: &str) -> String {
    format!(
        "warning: JavaScript install skipped for {repository:?} at {file:?}; running without installed dependencies: {reason}\n"
    )
}

/// The member patterns a package manager reads from the `workspaces` field of
/// a project's `package.json`.
#[cfg(unix)]
pub(crate) fn package_workspaces(manifest: &serde_json::Value) -> Vec<String> {
    manifest
        .get("workspaces")
        .and_then(|value| {
            value
                .as_array()
                .or_else(|| value.get("packages")?.as_array())
        })
        .into_iter()
        .flatten()
        .filter_map(|pattern| Some(pattern.as_str()?.to_owned()))
        .collect()
}

/// The member patterns in a `pnpm-workspace.yaml`. Only a file of plain keys at
/// the start of a line is understood, and in it `packages` as a plain list of
/// strings. Anything else counts as naming every directory, so that no member
/// escapes the checks on its manifest.
#[cfg(target_os = "linux")]
pub(crate) fn pnpm_workspaces(text: &str) -> Vec<String> {
    fn scalar(text: &str) -> Option<String> {
        let text = text.trim();
        let quote = text.chars().next()?;
        if matches!(quote, '"' | '\'') {
            let (value, rest) = text[1..].split_once(quote)?;
            let rest = rest.trim();
            return ((rest.is_empty() || rest.starts_with('#')) && !value.contains('\\'))
                .then(|| value.to_owned());
        }
        let value = text.split(" #").next().unwrap_or(text).trim();
        (!value.is_empty() && !value.starts_with(['&', '*', '|', '>', '[', '{', '#', '%', '@']))
            .then(|| value.to_owned())
    }
    /// The key and the rest of a line such as `key: value`.
    fn plain_key(line: &str) -> Option<(&str, &str)> {
        let (key, value) = line.split_once(':')?;
        let key = key.trim_end();
        let key = ['"', '\'']
            .iter()
            .find_map(|quote| key.strip_prefix(*quote)?.strip_suffix(*quote))
            .unwrap_or(key);
        key.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            .then_some((key, value))
    }
    let everything = || vec!["**".to_owned()];
    // A backslash can spell a key, and a lone carriage return ends a line in YAML.
    if text.contains('\\') || text.replace("\r\n", "\n").contains('\r') {
        return everything();
    }
    if text.trim() == "{}" {
        return Vec::new();
    }
    let mut lines = text.lines().filter(|line| {
        !line.trim().is_empty() && !line.trim_start().starts_with('#') && line.trim_end() != "---"
    });
    let mut in_key = false;
    while let Some(line) = lines.next() {
        // What belongs to an earlier key: an indented line or a list item.
        if in_key && (line.starts_with([' ', '\t']) || line == "-" || line.starts_with("- ")) {
            continue;
        }
        let Some((key, value)) = plain_key(line) else {
            return everything();
        };
        in_key = true;
        if key != "packages" {
            continue;
        }
        let value = value.trim();
        if value.is_empty() || value.starts_with('#') {
            let mut patterns = Vec::new();
            for line in lines {
                let item = line.trim_start();
                if let Some(item) = item.strip_prefix('-') {
                    match scalar(item) {
                        Some(pattern) => patterns.push(pattern),
                        None => return everything(),
                    }
                } else if item.len() == line.len() {
                    break;
                } else {
                    return everything();
                }
            }
            return patterns;
        }
        let Some(list) = value
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
        else {
            return everything();
        };
        let list = list.trim().trim_end_matches(',');
        if list.is_empty() {
            return Vec::new();
        }
        return list
            .split(',')
            .map(scalar)
            .collect::<Option<Vec<_>>>()
            .unwrap_or_else(everything);
    }
    Vec::new()
}

/// Whether workspace `patterns` declared in the directory `base` name
/// `directory`; both paths are relative to the same checkout. The last matching
/// pattern decides, so `!` leaves out what an earlier pattern named, except a
/// folder listed by its plain path, which Bun keeps as a member. Syntax
/// beyond `*`, `?` and `**` counts as a match, and never as an exclusion, so
/// that a manifest the package manager may read is never overlooked. For the
/// same reason `ignore_case` compares the names after a wildcard as a disk does
/// that ignores case, but never lets another spelling exclude a member.
#[cfg(unix)]
pub(crate) fn is_workspace_member(
    patterns: &[String],
    base: &Path,
    directory: &Path,
    ignore_case: bool,
) -> bool {
    let (base, directory) = (component_names(base), component_names(directory));
    let mut member = false;
    for pattern in patterns {
        let (negated, pattern) = exclusion(pattern);
        let (parts, literal) = pattern_parts(&base, pattern);
        if pattern_matches(
            &parts,
            literal,
            &directory,
            negated,
            ignore_case && !negated,
        ) {
            if !negated && !pattern.contains(['*', '?', '[', '{', '(', '\\']) {
                return true;
            }
            member = !negated;
        }
    }
    member
}

/// Whether `path` is a member that workspace `patterns` declared in `base` name,
/// or a folder on the way to one. Exclusions are left out of account.
#[cfg(target_os = "linux")]
pub(crate) fn leads_to_workspace_member(patterns: &[String], base: &Path, path: &Path) -> bool {
    let (base, path) = (component_names(base), component_names(path));
    patterns.iter().any(|pattern| {
        let (negated, pattern) = exclusion(pattern);
        let (parts, literal) = pattern_parts(&base, pattern);
        !negated
            && (1..=parts.len())
                .any(|end| pattern_matches(&parts[..end], literal.min(end), &path, false, false))
    })
}

#[cfg(unix)]
fn component_names(path: &Path) -> Vec<String> {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect()
}

/// Whether a workspace pattern excludes what it names, and what it names. An
/// even number of `!` cancels out. pnpm reads `!(` as the start of a name
/// pattern, not as an exclusion.
#[cfg(unix)]
fn exclusion(pattern: &str) -> (bool, &str) {
    let marks = pattern.len() - pattern.trim_start_matches('!').len();
    let pattern = &pattern[marks..];
    (marks % 2 == 1 && !pattern.starts_with('('), pattern)
}

/// The components of `pattern` below `base`, and how many of the first ones are
/// plain names from `base`.
#[cfg(unix)]
fn pattern_parts<'a>(base: &'a [String], pattern: &'a str) -> (Vec<&'a str>, usize) {
    let mut parts: Vec<&str> = base.iter().map(String::as_str).collect();
    let mut literal = parts.len();
    for part in pattern.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
                literal = literal.min(parts.len());
            }
            part => parts.push(part),
        }
    }
    (parts, literal)
}

/// Matches path components against a pattern whose first `literal` components
/// are plain names. Where package managers differ, a `negated` pattern doesn't
/// match and any other does: syntax this doesn't model, and wildcards against
/// names that start with a dot.
#[cfg(unix)]
fn pattern_matches(
    pattern: &[&str],
    literal: usize,
    path: &[String],
    negated: bool,
    ignore_case: bool,
) -> bool {
    // reached[n]: the pattern so far can match the first n path components.
    let mut reached = vec![false; path.len() + 1];
    reached[0] = true;
    for (index, part) in pattern.iter().enumerate() {
        let mut next = vec![false; path.len() + 1];
        if index >= literal && *part == "**" {
            let mut any = false;
            for (n, reached) in reached.iter().enumerate() {
                if n > 0 && negated && path[n - 1].starts_with('.') {
                    any = false;
                }
                any |= *reached;
                next[n] = any;
            }
        } else if index >= literal && part.contains(['[', '{', '(', '\\']) {
            return !negated && reached.contains(&true);
        } else {
            for (n, name) in path.iter().enumerate() {
                next[n + 1] = reached[n]
                    && if index < literal {
                        part == name
                    } else {
                        (if ignore_case {
                            name_matches_ignoring_case(part, name)
                        } else {
                            name_matches(part, name)
                        }) && !(negated && name.starts_with('.') && !part.starts_with('.'))
                    };
            }
        }
        reached = next;
    }
    reached[path.len()]
}

/// Whether `part` can open `name` on a disk that ignores case. Such a disk
/// also equates different encodings of an accented letter, and some letters
/// outside ASCII with ASCII ones, so any of those counts as a match.
#[cfg(unix)]
fn name_matches_ignoring_case(part: &str, name: &str) -> bool {
    !part.is_ascii()
        || !name.is_ascii()
        || name_matches(&part.to_ascii_lowercase(), &name.to_ascii_lowercase())
}

/// `*` and `?` within one path component.
#[cfg(unix)]
fn name_matches(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) =
        (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(c) if *c == '?' || *c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => {
                let Some((at, from)) = star else {
                    return false;
                };
                star = Some((at, from + 1));
                p = at + 1;
                n = from + 1;
            }
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// The one-line warning, ending in a newline, for a job that starts without the
/// dependencies of a failed install. `lockfile` is relative to `repository`.
/// Only the end of `detail` is kept: package managers print the cause last.
#[cfg(unix)]
pub(crate) fn install_failure_warning(repository: &str, lockfile: &Path, detail: &str) -> String {
    let prefix = format!(
        "warning: JavaScript install failed for {repository:?} using {lockfile:?}; running without installed dependencies: "
    );
    let tail = failure_tail(detail, 4096usize.saturating_sub(prefix.len() + 1));
    format!("{prefix}{tail}\n")
}

#[cfg(unix)]
pub(crate) fn failure_tail(detail: &str, max_bytes: usize) -> String {
    // Reserve room for replacing up to nineteen newlines with " | ".
    let mut start = detail.len().saturating_sub(max_bytes.saturating_sub(38));
    while !detail.is_char_boundary(start) {
        start += 1;
    }
    let lines = detail[start..].lines().rev().take(20).collect::<Vec<_>>();
    lines
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn workspace_patterns_name_members_and_leave_out_fixtures() {
        let member = |patterns: &[&str], base: &str, directory: &str| {
            let patterns: Vec<String> = patterns.iter().map(|p| (*p).to_owned()).collect();
            is_workspace_member(&patterns, Path::new(base), Path::new(directory), false)
        };
        assert!(member(&["packages/*"], "", "packages/a"));
        assert!(!member(&["packages/*"], "", "packages/a/tests/fixture"));
        assert!(member(&["./packages/**"], "", "packages/a/deep"));
        assert!(member(&["a?-*x"], "web", "web/ab-yx"));
        assert!(!member(&["a?-*x"], "web", "ab-yx"));
        assert!(member(&["../shared/*"], "web", "shared/lib"));
        assert!(!member(
            &["packages/**", "!**/test/**"],
            "",
            "packages/a/test/x"
        ));
        assert!(member(&["!packages/a", "packages/a"], "", "packages/a"));
        // Two marks cancel out, and a folder listed by its path stays a member.
        assert!(member(&["!!packages/a"], "", "packages/a"));
        assert!(!member(&["packages/*", "!!!packages/a"], "", "packages/a"));
        assert!(member(&["packages/a", "!packages/*"], "", "packages/a"));
        // Syntax this doesn't model never hides a member.
        assert!(member(&["!(docs)"], "", "packages"));
        assert!(member(&["packages/{a,b}"], "", "packages/c"));
        assert!(member(&["packages/*", "!packages/{a,b}"], "", "packages/a"));
        assert!(member(&["*", "!*"], "", ".config"));
        // A directory name in the checkout is not a pattern.
        assert!(!member(&["*"], "we*b", "weeeb/a"));
    }

    #[test]
    fn a_disk_that_ignores_case_finds_members_in_any_spelling() {
        let member = |patterns: &[&str], directory: &str, ignore_case| {
            let patterns: Vec<String> = patterns.iter().map(|p| (*p).to_owned()).collect();
            is_workspace_member(
                &patterns,
                Path::new("web"),
                Path::new(directory),
                ignore_case,
            )
        };
        for (pattern, directory) in [
            ("packages/*/SUB", "web/packages/a/sub"),
            ("PACKAGES/*", "web/packages/a"),
            ("*/caf\u{e9}", "web/a/cafe\u{301}"),
            ("*/kit", "web/a/\u{212a}it"),
        ] {
            assert!(member(&[pattern], directory, true), "{pattern}");
            assert!(!member(&[pattern], directory, false), "{pattern}");
        }
        assert!(!member(&["packages/*/SUB"], "web/packages/a/other", true));
        // The folder above comes from the disk itself, in its exact spelling.
        assert!(!member(&["*"], "WEB/a", true));
        // The package manager compares an exclusion by the exact name.
        assert!(member(&["*/sub", "!*/SUB"], "web/a/sub", true));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn folders_on_the_way_to_a_member_lead_to_it() {
        let leads = |pattern: &str, base: &str, path: &str| {
            leads_to_workspace_member(&[pattern.to_owned()], Path::new(base), Path::new(path))
        };
        for path in ["packages", "packages/a"] {
            assert!(leads("packages/*", "", path), "{path}");
            assert!(!leads("!packages/*", "", path), "{path}");
        }
        assert!(!leads("packages/*", "", "packages/a/docs"));
        assert!(!leads("packages/*", "", "docs"));
        assert!(leads("packages/*/lib", "web", "web/packages/a"));
        assert!(leads("**", "", "docs/deep"));
        assert!(leads("packages/{a,b}", "", "packages/a"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pnpm_member_lists_are_read_and_anything_unusual_names_everything() {
        for (text, expected) in [
            ("packages:\n  # apps\n  - 'apps/*' # all\n  - \"libs/**\"\n  - tools\nonlyBuilt:\n  - x\n", &["apps/*", "libs/**", "tools"][..]),
            ("catalog:\n  react: 1\npackages: ['a', \"b\"]\n", &["a", "b"]),
            ("packages:\n- a\n- '!b'\n", &["a", "!b"]),
            ("catalog:\n  packages: 1\n", &[]),
            ("{}", &[]),
            ("---\ncatalogs:\n  a: 1\nonlyBuilt:\n- x\n", &[]),
            ("---\r\n'packages' :\r\n  - a\r\n", &["a"]),
            ("  packages:\n    - a\n", &["**"]),
            ("\"\\x70ackages\":\n  - a\n", &["**"]),
            ("? packages\n: - a\n", &["**"]),
            ("a: &a\n  packages: [b]\n<<: *a\n", &["**"]),
            ("# only\rpackages:\r- a\r", &["**"]),
            ("\u{feff}packages:\n  - a\n", &["**"]),
            ("packages: &list\n  - a\n", &["**"]),
            ("packages:\n  - *alias\n", &["**"]),
            ("{packages: [a]}", &["**"]),
            ("packages: [a,\n  b]\n", &["**"]),
        ] {
            assert_eq!(pnpm_workspaces(text), expected, "{text}");
        }
    }
}
