use super::super::{
    manifest::ModuleVersion, name::valid_pin, snapshot::SumFile, Control, InputError,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Sums(BTreeMap<String, BTreeMap<String, Pair>>);

#[derive(Default)]
pub(super) struct Pair {
    pub(super) metadata: Sum,
    pub(super) zip: Sum,
}

#[derive(Default)]
pub(super) enum Sum {
    #[default]
    Missing,
    Exact([u8; 32]),
    Unusable,
}

impl Sums {
    pub(super) fn new(files: Vec<SumFile>, control: &Control<'_>) -> Result<Self, InputError> {
        let mut sums = Self::default();
        for file in files {
            for (index, line) in file.bytes.split(|&byte| byte == b'\n').enumerate() {
                if index % 256 == 0 {
                    control.check()?;
                }
                if let Ok(line) = std::str::from_utf8(line) {
                    sums.add_line(line);
                }
            }
        }
        control.check()?;
        Ok(sums)
    }

    fn add_line(&mut self, line: &str) {
        // Go uses strings.Fields; ignoring a Unicode-separated row can miss a conflict.
        let mut fields = line.split_whitespace();
        let (Some(path), Some(version), Some(hash), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return;
        };
        let Some(hash) = hash.strip_prefix("h1:") else {
            return;
        };
        let (version, metadata) = version
            .strip_suffix("/go.mod")
            .map_or((version, false), |version| (version, true));
        if !valid_pin(path, version) {
            return;
        }
        let pair = self
            .0
            .entry(path.into())
            .or_default()
            .entry(version.into())
            .or_default();
        if metadata {
            pair.metadata.add(hash);
        } else {
            pair.zip.add(hash);
        }
    }

    pub(super) fn get(&self, pin: &ModuleVersion) -> Option<&Pair> {
        self.0.get(pin.path.as_str())?.get(pin.version.as_str())
    }

    pub(super) fn contains_path(&self, path: &str) -> bool {
        self.0.contains_key(path)
    }
}

impl Sum {
    fn add(&mut self, encoded: &str) {
        let mut hash = [0; 32];
        if encoded.len() != 44 || STANDARD.decode_slice(encoded, &mut hash) != Ok(hash.len()) {
            *self = Self::Unusable;
            return;
        }
        match self {
            Self::Missing => *self = Self::Exact(hash),
            Self::Exact(old) if *old != hash => *self = Self::Unusable,
            Self::Exact(_) | Self::Unusable => {}
        }
    }

    pub(super) fn usable(&self) -> bool {
        matches!(self, Self::Exact(_))
    }

    pub(super) fn h1(&self) -> Option<String> {
        match self {
            Self::Exact(hash) => Some(format!("h1:{}", STANDARD.encode(hash))),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ModuleVersion, Sum, Sums};

    const H1: &str = "h1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const OTHER_H1: &str = "h1://////////////////////////////////////////8=";

    #[test]
    fn unicode_whitespace_conflicts_poison_both_artifacts() {
        let pin = ModuleVersion {
            path: "github.com/Owner/repo".into(),
            version: "v1.2.3".into(),
        };
        let mut sums = Sums::default();
        sums.add_line(&format!("{} {} {H1}", pin.path, pin.version));
        sums.add_line(&format!("{} {}/go.mod {H1}", pin.path, pin.version));
        let pair = sums.get(&pin).unwrap();
        assert!(pair.zip.usable() && pair.metadata.usable());

        sums.add_line(&format!(
            "{}\u{a0}{}\u{2003}{OTHER_H1}",
            pin.path, pin.version
        ));
        sums.add_line(&format!(
            "{}\u{2003}{}/go.mod\u{a0}{OTHER_H1}",
            pin.path, pin.version
        ));
        let pair = sums.get(&pin).unwrap();
        assert!(matches!(pair.zip, Sum::Unusable));
        assert!(matches!(pair.metadata, Sum::Unusable));
    }

    #[test]
    fn invalid_pins_do_not_register_sums() {
        let mut sums = Sums::default();
        let mismatched = "github.com/Owner/repo/v2";
        let too_long = format!("github.com/{}/repo", "A".repeat(128));
        for path in [mismatched, &too_long] {
            sums.add_line(&format!("{path} v1.2.3 {H1}"));
            sums.add_line(&format!("{path} v1.2.3/go.mod {H1}"));
            assert!(!sums.contains_path(path), "{path}");
        }
    }
}
