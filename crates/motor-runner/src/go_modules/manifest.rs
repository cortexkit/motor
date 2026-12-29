//! The directives that can affect selection, parsed without consulting Go or
//! reading anything named by a directive.

mod requirements;
#[cfg(test)]
mod tests;
mod tokens;

use super::{name, Control, InputError};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tokens::{lex, Token};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct ModuleVersion {
    pub(super) path: String,
    pub(super) version: String,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct ReplacementKey {
    pub(super) path: String,
    pub(super) version: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Local {
    InSnapshot(PathBuf),
    Unavailable(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Destination {
    Local(Local),
    Remote(ModuleVersion),
}

#[derive(Debug, Default)]
pub(super) struct Manifest {
    pub(super) module: Option<String>,
    pub(super) go: Option<GoVersion>,
    pub(super) requires: Vec<ModuleVersion>,
    pub(super) excludes: Vec<ModuleVersion>,
    pub(super) replaces: BTreeMap<ReplacementKey, Destination>,
    pub(super) uses: Vec<Local>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct GoVersion {
    major: u32,
    minor: u32,
    patch: u32,
    prerelease: bool,
}

impl GoVersion {
    pub(super) fn supports_pruning(self) -> bool {
        let release = (self.major, self.minor, self.patch);
        release > (1, 17, 0) || release == (1, 17, 0) && !self.prerelease
    }
}

#[derive(Clone, Copy)]
pub(super) enum Kind<'a> {
    Workspace(&'a Path),
    Main(&'a Path),
    RequirementsOnly,
}

impl Kind<'_> {
    fn allows(self, directive: &str, block: bool) -> bool {
        match directive {
            "go" | "toolchain" => !block,
            "godebug" | "replace" => true,
            "use" => matches!(self, Self::Workspace(_)),
            "module" | "require" | "exclude" | "retract" | "tool" | "ignore" => {
                !matches!(self, Self::Workspace(_))
            }
            _ => false,
        }
    }
}

pub(super) fn parse(
    bytes: &[u8],
    kind: Kind<'_>,
    control: &Control<'_>,
) -> Result<Manifest, InputError> {
    control.check()?;
    let text = std::str::from_utf8(bytes).map_err(|_| InputError::Syntax)?;
    let mut parser = Parser::default();
    let mut dependency = requirements::Parser::default();
    let mut block = None;
    for (index, line) in text.lines().enumerate() {
        if index % 256 == 0 {
            control.check()?;
        }
        if matches!(kind, Kind::RequirementsOnly) {
            dependency.line(line, &mut parser.manifest)?;
            continue;
        }
        let tokens = lex(line)?;
        match (block, tokens.as_slice()) {
            (_, []) => {}
            (Some(_), [Token::Close]) => block = None,
            (Some(directive), args) => parser.row(directive, args, kind)?,
            (None, [Token::Bare(directive), Token::Open]) if kind.allows(directive, true) => {
                block = Some(*directive);
            }
            (None, [Token::Bare(directive), args @ ..]) if kind.allows(directive, false) => {
                parser.row(directive, args, kind)?;
            }
            _ => return Err(InputError::Syntax),
        }
    }
    control.check()?;
    if block.is_some()
        || dependency.in_block()
        || !matches!(kind, Kind::Workspace(_)) && parser.manifest.module.is_none()
    {
        return Err(InputError::Syntax);
    }
    Ok(parser.manifest)
}

#[derive(Default)]
struct Parser {
    manifest: Manifest,
    toolchain: bool,
}

impl Parser {
    fn row(
        &mut self,
        directive: &str,
        args: &[Token<'_>],
        kind: Kind<'_>,
    ) -> Result<(), InputError> {
        let manifest = &mut self.manifest;
        match (directive, args) {
            ("module", [path]) if manifest.module.is_none() && name::module_path(path.text()?) => {
                manifest.module = Some(path.text()?.into());
            }
            ("go", [Token::Bare(version)]) if manifest.go.is_none() => {
                manifest.go = Some(go_version(version, false).ok_or(InputError::Syntax)?);
            }
            ("require" | "exclude", [path, version]) => {
                let edge = module_version(path, version)?;
                if directive == "require" {
                    manifest.requires.push(edge);
                } else {
                    manifest.excludes.push(edge);
                }
            }
            ("replace", _) => {
                let dir = match kind {
                    Kind::Main(dir) | Kind::Workspace(dir) => dir,
                    Kind::RequirementsOnly => return Err(InputError::Syntax),
                };
                let (key, destination) = replacement(args, dir)?;
                if manifest
                    .replaces
                    .get(&key)
                    .is_some_and(|old| *old != destination)
                {
                    return Err(InputError::Syntax);
                }
                manifest.replaces.insert(key, destination);
            }
            ("use", [path]) => {
                let Kind::Workspace(dir) = kind else {
                    return Err(InputError::Syntax);
                };
                manifest.uses.push(local(dir, path.text()?));
            }
            ("toolchain", [Token::Bare(value)])
                if !self.toolchain
                    && (*value == "default" || *value == "go1" || value.starts_with("go1.")) =>
            {
                self.toolchain = true;
            }
            ("godebug", [Token::Bare(value)])
                if value
                    .split_once('=')
                    .is_some_and(|(key, _)| !key.is_empty())
                    && !value.contains(['\'', '"', '`']) => {}
            ("tool" | "ignore", [path]) if !path.text()?.is_empty() => {}
            ("retract", [version]) => {
                exact(version)?;
            }
            ("retract", [Token::Left, lo, Token::Comma, hi, Token::Right]) => {
                exact(lo)?;
                exact(hi)?;
            }
            _ => return Err(InputError::Syntax),
        }
        Ok(())
    }
}

fn go_base(value: &str) -> Option<(&str, &str, &str)> {
    let (major, rest) = value.split_once('.')?;
    let minor_end = rest.bytes().take_while(u8::is_ascii_digit).count();
    let (minor, suffix) = rest.split_at(minor_end);
    (name::canonical_number(major) && major != "0" && name::canonical_number(minor))
        .then_some((major, minor, suffix))
}

fn go_component(digits: &str, dependency: bool) -> Option<u32> {
    // Components above u32::MAX still sort past the pruning boundary.
    digits.parse().ok().or(dependency.then_some(u32::MAX))
}

fn go_version(value: &str, dependency: bool) -> Option<GoVersion> {
    let (major, minor, mut suffix) = go_base(value)?;
    let mut patch = 0;
    if let Some(after_dot) = suffix.strip_prefix('.') {
        let patch_end = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        let (field, rest) = after_dot.split_at(patch_end);
        if !name::canonical_number(field) {
            return None;
        }
        patch = go_component(field, dependency)?;
        suffix = rest;
    }
    if !suffix.is_empty() {
        let letters = suffix.bytes().take_while(u8::is_ascii_lowercase).count();
        if letters == 0 || !name::decimal(&suffix[letters..]) {
            return None;
        }
    }
    Some(GoVersion {
        major: go_component(major, dependency)?,
        minor: go_component(minor, dependency)?,
        patch,
        prerelease: !suffix.is_empty(),
    })
}

fn exact<'a>(token: &'a Token<'_>) -> Result<&'a str, InputError> {
    let version = token.text()?;
    name::canonical_version(version)
        .then_some(version)
        .ok_or(InputError::Syntax)
}

fn module_version(path: &Token<'_>, version: &Token<'_>) -> Result<ModuleVersion, InputError> {
    let path = path.text()?;
    if path.is_empty() {
        return Err(InputError::Syntax);
    }
    // The logical path may name a local or replaced module. Only the effective
    // remote path must pass the public-host policy.
    Ok(ModuleVersion {
        path: path.into(),
        version: exact(version)?.into(),
    })
}

fn replacement(
    args: &[Token<'_>],
    dir: &Path,
) -> Result<(ReplacementKey, Destination), InputError> {
    let arrow = args
        .iter()
        .position(|token| matches!(token, Token::Bare("=>")))
        .ok_or(InputError::Syntax)?;
    let (path, version) = match &args[..arrow] {
        [path] => (path.text()?, None),
        [path, version] => (path.text()?, Some(exact(version)?.into())),
        _ => return Err(InputError::Syntax),
    };
    if path.is_empty() {
        return Err(InputError::Syntax);
    }
    let destination = match &args[arrow + 1..] {
        [target] => {
            let target = target.text()?;
            if !directory_spelling(target) {
                return Err(InputError::Syntax);
            }
            Destination::Local(local(dir, target))
        }
        [path, version] if !directory_spelling(path.text()?) => {
            Destination::Remote(module_version(path, version)?)
        }
        _ => return Err(InputError::Syntax),
    };
    Ok((
        ReplacementKey {
            path: path.into(),
            version,
        },
        destination,
    ))
}

fn directory_spelling(path: &str) -> bool {
    matches!(path, "." | "..")
        || path.starts_with(['/', '\\'])
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
        || path.as_bytes().get(1) == Some(&b':')
}

pub(super) fn local(dir: &Path, path: &str) -> Local {
    #[cfg(windows)]
    let portable = path.replace('\\', "/");
    #[cfg(windows)]
    let path = portable.as_str();
    let unavailable = || Local::Unavailable(path.into());
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['\\', ':'])
        || path.chars().any(char::is_control)
    {
        return unavailable();
    }
    let mut result = dir.to_path_buf();
    for part in path.split('/') {
        match part {
            "." | "" => {}
            ".." if !result.pop() => return unavailable(),
            ".." => {}
            name => result.push(name),
        }
    }
    Local::InSnapshot(result)
}
