//! Pure validation and escaping for names that can reach the public proxy.

use std::cmp::Ordering;

const PRIVATE_SUFFIXES: &[&str] = &[
    "local",
    "localhost",
    "internal",
    "intranet",
    "lan",
    "corp",
    "home",
    "home.arpa",
    "private",
    "test",
    "invalid",
    "example",
];

pub(super) fn module_path(path: &str) -> bool {
    !path.starts_with('-')
        && path.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !windows_device(part)
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
                && !part
                    .rsplit_once('~')
                    .is_some_and(|(_, digits)| decimal(digits))
        })
}

pub(super) fn windows_device(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || ["com", "lpt"].iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|tail| matches!(tail.as_bytes(), [b'1'..=b'9']))
        })
}

pub(super) fn public_path(path: &str) -> bool {
    if !module_path(path) {
        return false;
    }
    let host = path.split('/').next().unwrap_or_default();
    if !host.contains('.')
        || host.len() > 253
        || !matches!(url::Host::parse(host), Ok(url::Host::Domain(_)))
        || !host
            .rsplit('.')
            .next()
            .is_some_and(|label| label.bytes().any(|b| b.is_ascii_alphabetic()))
        || !host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return false;
    }
    let host = host.to_ascii_lowercase();
    !PRIVATE_SUFFIXES.iter().any(|suffix| {
        host == *suffix
            || host
                .strip_suffix(suffix)
                .is_some_and(|part| part.ends_with('.'))
    })
}

pub(super) fn canonical_version(version: &str) -> bool {
    let Some(version) = version.strip_prefix('v') else {
        return false;
    };
    let version = version.strip_suffix("+incompatible").unwrap_or(version);
    let (release, pre) = version
        .split_once('-')
        .map_or((version, None), |(release, pre)| (release, Some(pre)));
    let mut fields = release.split('.');
    (0..3).all(|_| fields.next().is_some_and(canonical_number))
        && fields.next().is_none()
        && pre.is_none_or(|pre| {
            pre.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    && (!decimal(part) || canonical_number(part))
            })
        })
}

pub(super) fn decimal(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub(super) fn canonical_number(value: &str) -> bool {
    decimal(value) && (value.len() == 1 || !value.starts_with('0'))
}

/// Compares canonical versions like Go's semver.Compare, ignoring build
/// metadata. Pseudo-versions use the same prerelease ordering as other versions.
pub(super) fn compare_versions(a: &str, b: &str) -> Ordering {
    fn parts(version: &str) -> (&str, Option<&str>) {
        let version = version.strip_prefix('v').unwrap_or(version);
        let version = version.strip_suffix("+incompatible").unwrap_or(version);
        version
            .split_once('-')
            .map_or((version, None), |(release, pre)| (release, Some(pre)))
    }

    fn number(a: &str, b: &str) -> Ordering {
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    }

    let (a, a_pre) = parts(a);
    let (b, b_pre) = parts(b);
    for (a, b) in a.split('.').zip(b.split('.')) {
        let order = number(a, b);
        if order != Ordering::Equal {
            return order;
        }
    }
    match (a_pre, b_pre) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            let mut a = a.split('.');
            let mut b = b.split('.');
            loop {
                let order = match (a.next(), b.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => Ordering::Less,
                    (Some(_), None) => Ordering::Greater,
                    (Some(a), Some(b)) => match (decimal(a), decimal(b)) {
                        (true, true) => number(a, b),
                        (true, false) => Ordering::Less,
                        (false, true) => Ordering::Greater,
                        (false, false) => a.cmp(b),
                    },
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

/// The two components are validated independently. Only the proxy layout can
/// introduce `@v` or file extensions, and the escape is injective even on a
/// case-insensitive filesystem because literal `!` is not a valid input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EscapedPin {
    pub(super) path: String,
    pub(super) version: String,
}

pub(super) fn escape_pin(path: &str, version: &str) -> Option<EscapedPin> {
    (public_path(path) && canonical_version(version)).then(|| EscapedPin {
        path: escape(path),
        version: escape(version),
    })
}

fn escape(value: &str) -> String {
    let mut escaped = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_uppercase() {
            escaped.push('!');
        }
        escaped.push(byte.to_ascii_lowercase().into());
    }
    escaped
}
