//! Dependency manifests contribute only the module, Go version and requirements.

use super::{
    go_base, go_component, go_version, lex, name, tokens::raw_word, GoVersion, InputError,
    Manifest, ModuleVersion, Token,
};

#[derive(Default)]
pub(super) struct Parser {
    block: Option<Directive>,
}

#[derive(Clone, Copy)]
enum Directive {
    Module,
    Go,
    Require,
    Ignored,
}

impl Directive {
    fn new(word: &str) -> Self {
        match word {
            "module" => Self::Module,
            "go" => Self::Go,
            "require" => Self::Require,
            _ => Self::Ignored,
        }
    }

    fn block(header: Option<&str>) -> Self {
        match header.map(Self::new) {
            Some(directive @ (Self::Module | Self::Require)) => directive,
            // Go does not recognize a block form of the go directive.
            _ => Self::Ignored,
        }
    }
}

impl Parser {
    pub(super) fn in_block(&self) -> bool {
        self.block.is_some()
    }

    pub(super) fn line(&mut self, line: &str, manifest: &mut Manifest) -> Result<(), InputError> {
        let (directive, skip_header) = match statement(line, self.in_block())? {
            Statement::Empty => return Ok(()),
            Statement::Close => {
                self.block = None;
                return Ok(());
            }
            Statement::Open(header) => {
                self.block = Some(Directive::block(header));
                return Ok(());
            }
            Statement::Row(first) => match self.block {
                Some(directive) => (directive, 0),
                None => (Directive::new(first), 1),
            },
        };
        if matches!(directive, Directive::Ignored) {
            return Ok(());
        }

        // Only graph directives need decoded strings or the short operand limit.
        let tokens = lex(line)?;
        match (directive, &tokens[skip_header..]) {
            (Directive::Module, [path]) if manifest.module.is_none() => {
                let path = path.text()?;
                if !name::module_path(path) {
                    return Err(InputError::Syntax);
                }
                manifest.module = Some(path.into());
            }
            (Directive::Go, [Token::Bare(version)]) if manifest.go.is_none() => {
                manifest.go = Some(dependency_go_version(version).ok_or(InputError::Syntax)?);
            }
            (Directive::Require, [path, version]) => {
                manifest.requires.push(requirement(path, version)?);
            }
            _ => return Err(InputError::Syntax),
        }
        Ok(())
    }
}

enum Statement<'a> {
    Empty,
    Row(&'a str),
    Open(Option<&'a str>),
    Close,
}

fn statement(mut line: &str, in_block: bool) -> Result<Statement<'_>, InputError> {
    let Some(first) = raw_word(&mut line)? else {
        return Ok(Statement::Empty);
    };
    match first {
        ")" if in_block && raw_word(&mut line)?.is_none() => return Ok(Statement::Close),
        "(" | ")" => return Err(InputError::Syntax),
        _ => {}
    }

    let mut previous = first;
    let mut first_arg = true;
    let mut depth = 0usize;
    let mut header = None;
    let mut empty_block = false;
    while let Some(word) = raw_word(&mut line)? {
        empty_block = false;
        match word {
            "(" => {
                if depth == 0 {
                    header = first_arg.then_some(first);
                }
                depth += 1;
            }
            ")" => {
                depth = depth.checked_sub(1).ok_or(InputError::Syntax)?;
                empty_block = depth == 0 && previous == "(";
            }
            _ => {}
        }
        previous = word;
        first_arg = false;
    }
    match depth {
        0 if empty_block && !in_block => Ok(Statement::Empty),
        0 => Ok(Statement::Row(first)),
        1 if previous == "(" && !in_block => Ok(Statement::Open(header)),
        // Nested or incomplete delimiters cannot move block contents into the graph.
        _ => Err(InputError::Syntax),
    }
}

fn dependency_go_version(value: &str) -> Option<GoVersion> {
    go_version(value, true).or_else(|| {
        // Go's lax fallback accepts a non-digit suffix (and an optional v),
        // but uses only the major and minor components from that spelling.
        let (major, minor, suffix) = go_base(value.strip_prefix('v').unwrap_or(value))?;
        if suffix.is_empty() {
            return None;
        }
        Some(GoVersion {
            major: go_component(major, true)?,
            minor: go_component(minor, true)?,
            patch: 0,
            prerelease: false,
        })
    })
}

fn requirement(path: &Token<'_>, version: &Token<'_>) -> Result<ModuleVersion, InputError> {
    if matches!(path, Token::Bare(text) if text.contains(['\'', '"', '`'])) {
        return Err(InputError::Syntax);
    }
    let path = path.text()?;
    if path.is_empty() {
        return Err(InputError::Syntax);
    }
    let version = canonical_version(version.text()?).ok_or(InputError::Syntax)?;
    if !matches_major(path, &version) {
        return Err(InputError::Syntax);
    }
    Ok(ModuleVersion {
        path: path.into(),
        version,
    })
}

fn canonical_version(value: &str) -> Option<String> {
    if name::canonical_version(value) {
        return Some(value.into());
    }
    if let Some((release, build)) = value.split_once('+') {
        // Go retains only the special +incompatible build suffix.
        return (name::canonical_version(release)
            && release.bytes().all(|byte| byte != b'+')
            && build.split('.').all(|field| {
                !field.is_empty()
                    && field
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }))
        .then(|| release.into());
    }
    let short = value.strip_prefix('v')?;
    if name::canonical_number(short) {
        return Some(format!("{value}.0.0"));
    }
    let (major, minor) = short.split_once('.')?;
    (name::canonical_number(major) && name::canonical_number(minor)).then(|| format!("{value}.0"))
}

fn matches_major(path: &str, version: &str) -> bool {
    let major = version.split('.').next().unwrap_or_default();
    if path.starts_with("gopkg.in/") {
        let stable = path.strip_suffix("-unstable").unwrap_or(path);
        let Some((_, suffix)) = stable.rsplit_once('.') else {
            return false;
        };
        let valid = suffix.strip_prefix('v').is_some_and(name::canonical_number)
            && (suffix != "v0" || stable == path);
        // Older Go versions generated v0 pseudo-versions for gopkg.in .v1.
        return valid && (suffix == major || suffix == "v1" && version.starts_with("v0.0.0-"));
    }
    if let Some((_, suffix)) = path.rsplit_once('/') {
        if let Some(number) = suffix.strip_prefix('v').filter(|number| {
            !number.is_empty()
                && number
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'.')
        }) {
            return name::canonical_number(number)
                && !matches!(number, "0" | "1")
                && suffix == major;
        }
    }
    matches!(major, "v0" | "v1") || version.ends_with("+incompatible")
}
