//! Owns the request sequence; a caller fetches, verifies, and publishes artifacts.

mod policy;
mod sums;
#[cfg(test)]
mod tests;

use super::{
    manifest::{self, Destination, GoVersion, Kind, ModuleVersion},
    name::{self, EscapedPin},
    snapshot::{LocatedManifest, Reader},
    Control, InputError,
};
use policy::Policy;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
};
use sums::Sums;

const MAX_PINS: usize = 512;
const COMPLETION_WINDOW: usize = 4;
pub(super) const MAX_MOD_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RequestKind {
    Mod,
    /// Read and reverify the `.mod` in private graph staging; never refetch it.
    ReplayMod,
    Zip,
}

#[derive(Clone, Debug)]
pub(super) struct Request {
    pub(super) kind: RequestKind,
    pub(super) pin: ModuleVersion,
    pub(super) escaped: EscapedPin,
    pub(super) h1: String,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Advisory {
    LocalUnavailable,
    PrivateProject,
    RejectedName,
    MissingOrConflictingSum,
    UnsupportedGraph,
    PlanningLimit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Explicit,
    Workspace,
    Unpruned,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    Leaf,
    Root,
    Full,
}

impl Reach {
    fn children(self, go: Option<GoVersion>) -> Option<Self> {
        if self == Self::Leaf {
            None
        } else if self == Self::Full || !go.is_some_and(GoVersion::supports_pruning) {
            Some(Self::Full)
        } else {
            Some(Self::Leaf)
        }
    }
}

enum Metadata {
    Pending,
    Outstanding,
    Ready(Reach),
    Failed,
}

struct Node {
    aliases: BTreeSet<String>,
    reach: Reach,
    metadata: Metadata,
    verification_only: bool,
}

struct Work {
    kind: RequestKind,
    pin: ModuleVersion,
}

enum Completion {
    Waiting,
    Finished(Option<Vec<u8>>),
}

struct Flight {
    work: Work,
    completion: Completion,
}

struct Selection {
    version: String,
    effective: Option<ModuleVersion>,
}

pub(super) struct Planner<'a> {
    control: &'a Control<'a>,
    reader: Reader<'a>,
    mode: Mode,
    policy: Policy,
    roots: BTreeMap<String, String>,
    sums: Sums,
    locals: BTreeMap<PathBuf, Reach>,
    nodes: BTreeMap<ModuleVersion, Node>,
    selected: BTreeMap<String, Selection>,
    pending: VecDeque<Work>,
    flight: VecDeque<Flight>,
    advisories: BTreeSet<Advisory>,
    initial: bool,
    capped: bool,
    zips_queued: bool,
}

impl<'a> Planner<'a> {
    pub(super) fn new(
        control: &'a Control<'a>,
        mut reader: Reader<'a>,
        cwd: &Path,
    ) -> Result<Self, InputError> {
        let selection = reader.select(cwd)?;
        let mut planner = Self {
            control,
            reader,
            mode: Mode::Explicit,
            policy: Policy::default(),
            roots: BTreeMap::new(),
            sums: Sums::default(),
            locals: BTreeMap::new(),
            nodes: BTreeMap::new(),
            selected: BTreeMap::new(),
            pending: VecDeque::new(),
            flight: VecDeque::new(),
            advisories: BTreeSet::new(),
            initial: true,
            capped: false,
            zips_queued: false,
        };
        if let Some(selected) = selection {
            planner.mode =
                if selected.workspace.is_some() {
                    Mode::Workspace
                } else if selected.modules.first().is_some_and(|module| {
                    module.manifest.go.is_some_and(GoVersion::supports_pruning)
                }) {
                    Mode::Explicit
                } else {
                    Mode::Unpruned
                };
            if selected.unavailable_local {
                // Without every member's declaration we cannot distinguish a
                // project reference from a public dependency with a checksum.
                planner.advisories.insert(Advisory::LocalUnavailable);
                return Ok(planner);
            }
            planner.policy = Policy::new(&selected, control)?;
            planner.sums = Sums::new(selected.sums, control)?;
            // Index roots before following any replacements. A later member
            // can make a dependency of an earlier one a root of the workspace.
            for module in &selected.modules {
                for pin in &module.manifest.requires {
                    control.check()?;
                    if !planner.policy.excludes.contains(pin) {
                        let high = planner
                            .roots
                            .entry(pin.path.clone())
                            .or_insert_with(|| pin.version.clone());
                        if name::compare_versions(&pin.version, high).is_gt() {
                            high.clone_from(&pin.version);
                        }
                    }
                }
            }
            for module in selected.modules {
                let reach = if module.manifest.go.is_some_and(GoVersion::supports_pruning) {
                    Reach::Root
                } else {
                    Reach::Full
                };
                planner.follow(&module.manifest.requires, reach)?;
            }
        }
        planner.initial = false;
        Ok(planner)
    }

    pub(super) fn graph_mode(&self) -> bool {
        self.mode != Mode::Explicit
    }

    pub(super) fn keep_metadata(&self, pin: &ModuleVersion) -> bool {
        self.graph_mode() || self.nodes[pin].verification_only
    }

    pub(super) fn advisories(&self) -> &BTreeSet<Advisory> {
        &self.advisories
    }

    /// `None` means idle while the caller still has work in flight, not that
    /// planning is finished. ZIPs wait until all metadata completions settle.
    pub(super) fn next_request(&mut self) -> Result<Option<Request>, InputError> {
        self.control.check()?;
        if (self.capped && self.graph_mode()) || self.flight.len() == COMPLETION_WINDOW {
            return Ok(None);
        }
        if self.pending.is_empty() && self.flight.is_empty() && !self.zips_queued {
            self.queue_zips()?;
        }
        let Some(work) = self.pending.pop_front() else {
            return Ok(None);
        };
        let sums = self.sums.get(&work.pin).expect("admitted pin has sums");
        let sum = match work.kind {
            RequestKind::Mod | RequestKind::ReplayMod => &sums.metadata,
            RequestKind::Zip => &sums.zip,
        };
        let request = Request {
            kind: work.kind,
            escaped: name::escape_pin(&work.pin.path, &work.pin.version)
                .expect("admitted pin has a validated proxy name"),
            pin: work.pin.clone(),
            h1: sum.h1().expect("admitted artifact has an exact sum"),
        };
        if work.kind != RequestKind::Zip {
            self.nodes.get_mut(&work.pin).unwrap().metadata = Metadata::Outstanding;
            self.flight.push_back(Flight {
                work,
                completion: Completion::Waiting,
            });
        }
        Ok(Some(request))
    }

    /// Each outstanding metadata request accepts one completion. Bytes must
    /// already match the request's h1; `None` is a failed fetch or verification.
    pub(super) fn complete_mod(
        &mut self,
        request: &Request,
        verified: Option<&[u8]>,
    ) -> Result<(), InputError> {
        self.control.check()?;
        let flight = self
            .flight
            .iter_mut()
            .find(|f| f.work.pin == request.pin && f.work.kind == request.kind)
            .ok_or(InputError::UnexpectedCompletion)?;
        if !matches!(flight.completion, Completion::Waiting) {
            return Err(InputError::UnexpectedCompletion);
        }
        let verified = verified.filter(|bytes| bytes.len() <= MAX_MOD_BYTES);
        flight.completion = Completion::Finished(verified.map(<[u8]>::to_vec));

        // Applying completions in issue order makes admission independent of
        // network response order. Only the small in-flight window is buffered.
        while let Some(Flight {
            completion: Completion::Finished(_),
            ..
        }) = self.flight.front()
        {
            self.control.check()?;
            let Flight {
                work,
                completion: Completion::Finished(bytes),
            } = self.flight.pop_front().unwrap()
            else {
                unreachable!();
            };
            self.apply_mod(work, bytes.as_deref())?;
        }
        Ok(())
    }

    fn apply_mod(&mut self, work: Work, bytes: Option<&[u8]>) -> Result<(), InputError> {
        let reach = self.nodes[&work.pin].reach;
        let Some(bytes) = bytes else {
            self.nodes.get_mut(&work.pin).unwrap().metadata = Metadata::Failed;
            if work.kind == RequestKind::ReplayMod && !self.capped {
                self.advisories.insert(Advisory::UnsupportedGraph);
            }
            return Ok(());
        };
        match manifest::parse(bytes, Kind::RequirementsOnly, self.control) {
            Ok(manifest) => {
                // A fork can retain the original module declaration or use
                // its replacement path, but cannot introduce a third identity.
                if !manifest.module.as_ref().is_some_and(|path| {
                    path == &work.pin.path || self.nodes[&work.pin].aliases.contains(path)
                }) {
                    self.nodes.get_mut(&work.pin).unwrap().metadata = Metadata::Failed;
                    self.advisories.insert(Advisory::UnsupportedGraph);
                    return Ok(());
                }
                // A modern standalone module lists everything needed to build.
                // `go mod verify` also reads the unpruned graph below legacy
                // dependencies. Follow those edges for metadata, never ZIPs.
                let children = reach
                    .children(manifest.go)
                    .filter(|child| self.graph_mode() || *child == Reach::Full);
                let traversed = if children == Some(Reach::Full) {
                    Reach::Full
                } else {
                    reach
                };
                self.nodes.get_mut(&work.pin).unwrap().metadata = Metadata::Ready(traversed);
                if let Some(children) = children {
                    self.follow(&manifest.requires, children)?;
                }
            }
            Err(InputError::Syntax) => {
                self.nodes.get_mut(&work.pin).unwrap().metadata = Metadata::Failed;
                self.advisories.insert(Advisory::UnsupportedGraph);
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn follow(&mut self, requires: &[ModuleVersion], reach: Reach) -> Result<(), InputError> {
        let mut locals = VecDeque::new();
        self.follow_edges(requires, reach, &mut locals)?;
        while let Some((module, reach)) = locals.pop_front() {
            self.follow_edges(&module.manifest.requires, reach, &mut locals)?;
        }
        Ok(())
    }

    fn follow_edges(
        &mut self,
        requires: &[ModuleVersion],
        reach: Reach,
        locals: &mut VecDeque<(Arc<LocatedManifest>, Reach)>,
    ) -> Result<(), InputError> {
        for edge in requires {
            self.control.check()?;
            if self.capped {
                break;
            }
            let result = self.follow_edge(edge, reach, locals);
            match result {
                Err(InputError::Limit) if !self.initial => {
                    self.advisories.insert(Advisory::PlanningLimit);
                    self.capped = true;
                    // A standalone build already knows its archive set. Only
                    // optional verification history was truncated. A workspace
                    // still choosing versions cannot safely make that assumption.
                    if self.graph_mode() {
                        self.pending.clear();
                    } else {
                        self.pending.retain(|work| {
                            !self.nodes[&work.pin].verification_only
                                && work.kind == RequestKind::Mod
                        });
                    }
                }
                Err(InputError::Syntax | InputError::Snapshot) if !self.initial => {
                    self.advisories.insert(Advisory::UnsupportedGraph);
                }
                other => other?,
            }
        }
        Ok(())
    }

    fn follow_edge(
        &mut self,
        logical: &ModuleVersion,
        reach: Reach,
        locals: &mut VecDeque<(Arc<LocatedManifest>, Reach)>,
    ) -> Result<(), InputError> {
        if self.policy.excludes.contains(logical) {
            return Ok(());
        }
        if self.skip(logical) {
            if !self.initial && self.policy.members.contains(&logical.path) {
                self.advisories.insert(Advisory::PrivateProject);
            }
            return Ok(());
        }
        if !name::module_path(&logical.path)
            || !name::path_major_matches(&logical.path, &logical.version)
        {
            self.advisories.insert(Advisory::RejectedName);
            return Ok(());
        }
        let root_order = self
            .roots
            .get(&logical.path)
            .map(|version| name::compare_versions(&logical.version, version));
        let lower = root_order.is_some_and(|order| order.is_lt());
        if lower && self.mode == Mode::Explicit && reach != Reach::Full {
            return Ok(());
        }
        let reach = if reach == Reach::Leaf && root_order.is_some_and(|order| order.is_gt()) {
            Reach::Root
        } else {
            reach
        };
        let effective = match self.policy.replace(logical).cloned() {
            Some(Destination::Local(local)) => {
                self.choose(logical, None);
                if let Some(module) = self.reader.local_replacement(&local)? {
                    self.follow_local(module, reach, locals);
                } else {
                    self.advisories.insert(Advisory::LocalUnavailable);
                }
                return Ok(());
            }
            Some(Destination::Remote(remote)) => remote,
            None => logical.clone(),
        };
        let verification_only = self.mode == Mode::Explicit
            && (!self.initial
                || lower
                || (reach == Reach::Full
                    && !self
                        .sums
                        .get(&effective)
                        .is_some_and(|pair| pair.zip.usable())));
        let usable = if self.skip(&effective) {
            if self.policy.members.contains(&effective.path) {
                self.advisories.insert(Advisory::PrivateProject);
            }
            false
        } else if !name::valid_pin(&effective.path, &effective.version) {
            self.advisories.insert(Advisory::RejectedName);
            false
        } else {
            self.authorized(&effective, reach, verification_only)
        };
        self.choose(logical, usable.then(|| effective.clone()));
        if usable {
            self.admit(effective, reach, logical, verification_only)?;
        }
        Ok(())
    }

    fn skip(&self, pin: &ModuleVersion) -> bool {
        matches!(
            pin.path.as_str(),
            "go" | "toolchain" | "golang.org/toolchain"
        ) || self.policy.members.contains(pin.path.as_str())
    }

    fn follow_local(
        &mut self,
        module: Arc<LocatedManifest>,
        reach: Reach,
        locals: &mut VecDeque<(Arc<LocatedManifest>, Reach)>,
    ) {
        if self.policy.member_files.contains(&module.path) {
            // Members' requirements are already roots, even if a replacement
            // also points at a member's directory.
            return;
        }
        let children = if self.initial && reach == Reach::Root {
            if !module.manifest.go.is_some_and(GoVersion::supports_pruning) {
                Some(Reach::Full)
            } else {
                Some(Reach::Root)
            }
        } else {
            reach.children(module.manifest.go)
        };
        if let Some(children) = children {
            let visited = self
                .locals
                .get(&module.path)
                .is_some_and(|&old| old >= children);
            if !visited {
                self.locals.insert(module.path.clone(), children);
                locals.push_back((module, children));
            }
        }
    }

    fn authorized(
        &mut self,
        effective: &ModuleVersion,
        reach: Reach,
        verification_only: bool,
    ) -> bool {
        let pair = self.sums.get(effective);
        let metadata = pair.is_some_and(|pair| pair.metadata.usable());
        let zip = pair.is_some_and(|pair| pair.zip.usable());
        let needs_zip = !verification_only && !self.graph_mode();
        if !metadata && (reach != Reach::Leaf || pair.is_some()) || needs_zip && !zip {
            self.advisories.insert(Advisory::MissingOrConflictingSum);
        }
        metadata && (!needs_zip || zip)
    }

    fn choose(&mut self, logical: &ModuleVersion, effective: Option<ModuleVersion>) {
        // Paths absent from both active sums and replacement policy can never
        // have a ZIP candidate. Arbitrary names in remote metadata need not be
        // retained, even though encountering them can trigger an advisory.
        if !self.graph_mode()
            || !(self.sums.contains_path(&logical.path)
                || self.policy.has_replacement(&logical.path))
        {
            return;
        }
        if self.selected.get(&logical.path).is_none_or(|old| {
            name::compare_versions(&logical.version, &old.version)
                .then_with(|| old.version.cmp(&logical.version))
                .is_gt()
        }) {
            self.selected.insert(
                logical.path.clone(),
                Selection {
                    version: logical.version.clone(),
                    effective,
                },
            );
        }
    }

    fn admit(
        &mut self,
        pin: ModuleVersion,
        reach: Reach,
        logical: &ModuleVersion,
        verification_only: bool,
    ) -> Result<(), InputError> {
        if let Some(node) = self.nodes.get_mut(&pin) {
            if logical.path != pin.path {
                node.aliases.insert(logical.path.clone());
            }
            node.verification_only &= verification_only;
            if reach > node.reach {
                node.reach = reach;
                if matches!(node.metadata, Metadata::Ready(old) if reach > old) {
                    node.metadata = Metadata::Pending;
                    self.pending.push_back(Work {
                        kind: RequestKind::ReplayMod,
                        pin,
                    });
                }
            }
        } else {
            if self.nodes.len() >= MAX_PINS {
                return Err(InputError::Limit);
            }
            self.nodes.insert(
                pin.clone(),
                Node {
                    aliases: (logical.path != pin.path)
                        .then(|| logical.path.clone())
                        .into_iter()
                        .collect(),
                    reach,
                    metadata: Metadata::Pending,
                    verification_only,
                },
            );
            self.pending.push_back(Work {
                kind: RequestKind::Mod,
                pin,
            });
        }
        Ok(())
    }

    fn queue_zips(&mut self) -> Result<(), InputError> {
        let candidates: BTreeSet<&ModuleVersion> = if self.graph_mode() {
            self.selected
                .values()
                .filter_map(|choice| choice.effective.as_ref())
                .collect()
        } else {
            self.nodes
                .iter()
                .filter_map(|(pin, node)| (!node.verification_only).then_some(pin))
                .collect()
        };
        for pin in candidates {
            self.control.check()?;
            let Some(pair) = self.sums.get(pin) else {
                continue;
            };
            if matches!(pair.zip, sums::Sum::Missing) {
                // A tidy graph can pin only the manifest of a module that
                // supplies no imported packages.
                continue;
            }
            if !pair.zip.usable() {
                self.advisories.insert(Advisory::MissingOrConflictingSum);
            } else if matches!(self.nodes[pin].metadata, Metadata::Ready(_)) {
                self.pending.push_back(Work {
                    kind: RequestKind::Zip,
                    pin: pin.clone(),
                });
            }
        }
        self.zips_queued = true;
        Ok(())
    }
}
