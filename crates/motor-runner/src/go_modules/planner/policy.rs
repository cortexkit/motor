use super::super::{
    manifest::{Destination, ModuleVersion},
    snapshot::Selected,
    Control, InputError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

#[derive(Default)]
pub(super) struct Policy {
    pub(super) members: BTreeSet<String>,
    pub(super) member_files: BTreeSet<PathBuf>,
    pub(super) excludes: BTreeSet<ModuleVersion>,
    work: BTreeMap<String, Rules>,
    modules: BTreeMap<String, Rules>,
}

#[derive(Default)]
struct Rules {
    exact: BTreeMap<String, Destination>,
    wildcard: Option<Destination>,
}

#[derive(Default)]
struct MemberRules<'a> {
    exact: BTreeMap<&'a str, Vec<(usize, &'a Destination)>>,
    wildcards: Vec<(usize, &'a Destination)>,
}

impl Policy {
    pub(super) fn new(selected: &Selected, control: &Control<'_>) -> Result<Self, InputError> {
        let mut policy = Self::default();
        if let Some(workspace) = &selected.workspace {
            for (key, destination) in &workspace.manifest.replaces {
                control.check()?;
                let rules = policy.work.entry(key.path.clone()).or_default();
                match &key.version {
                    Some(version) => rules.exact.insert(version.clone(), destination.clone()),
                    None => rules.wildcard.replace(destination.clone()),
                };
            }
        }

        let mut pending = BTreeMap::<&str, MemberRules<'_>>::new();
        for (index, module) in selected.modules.iter().enumerate() {
            control.check()?;
            if let Some(path) = &module.manifest.module {
                policy.members.insert(path.clone());
            }
            policy.member_files.insert(module.path.clone());
            for excluded in &module.manifest.excludes {
                control.check()?;
                policy.excludes.insert(excluded.clone());
            }
            for (key, destination) in &module.manifest.replaces {
                control.check()?;
                if policy
                    .work
                    .get(key.path.as_str())
                    .is_some_and(|rules| rules.get(key.version.as_deref()).is_some())
                {
                    continue;
                }
                let rules = pending.entry(&key.path).or_default();
                match &key.version {
                    Some(version) => rules
                        .exact
                        .entry(version)
                        .or_default()
                        .push((index, destination)),
                    None => rules.wildcards.push((index, destination)),
                }
            }
        }
        for (path, rules) in pending {
            control.check()?;
            let mut merged = Rules {
                wildcard: consensus(rules.wildcards.iter().map(|(_, dest)| *dest))?.cloned(),
                ..Rules::default()
            };
            for (version, exact) in rules.exact {
                control.check()?;
                // A member's exact rule replaces only its own wildcard. An
                // applicable wildcard from a different member can still conflict.
                let exact_members: u32 = exact.iter().map(|(index, _)| 1 << index).sum();
                let other_wildcards = rules
                    .wildcards
                    .iter()
                    .filter(|(index, _)| exact_members & (1 << index) == 0);
                if let Some(dest) = consensus(exact.iter().chain(other_wildcards).map(|(_, d)| *d))?
                {
                    merged.exact.insert(version.into(), dest.clone());
                }
            }
            policy.modules.insert(path.into(), merged);
        }
        Ok(policy)
    }

    pub(super) fn replace(&self, edge: &ModuleVersion) -> Option<&Destination> {
        [&self.work, &self.modules]
            .into_iter()
            .find_map(|rules| rules.get(&edge.path)?.get(Some(edge.version.as_str())))
    }

    pub(super) fn has_replacement(&self, path: &str) -> bool {
        self.work.contains_key(path) || self.modules.contains_key(path)
    }
}

impl Rules {
    fn get(&self, version: Option<&str>) -> Option<&Destination> {
        version
            .and_then(|version| self.exact.get(version))
            .or(self.wildcard.as_ref())
    }
}

fn consensus<'a>(
    mut choices: impl Iterator<Item = &'a Destination>,
) -> Result<Option<&'a Destination>, InputError> {
    let first = choices.next();
    if choices.any(|other| Some(other) != first) {
        return Err(InputError::Syntax);
    }
    Ok(first)
}
