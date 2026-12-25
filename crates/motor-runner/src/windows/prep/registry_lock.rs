use super::*;

pub(in crate::windows) fn valid_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

pub(in crate::windows) fn valid_crate_version(version: &str) -> bool {
    !version.is_empty()
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegistryPackage {
    pub name: String,
    pub version: String,
    pub checksum: String,
}

pub(in crate::windows) fn locked_registry_packages(
    lockfile: &str,
) -> io::Result<Vec<RegistryPackage>> {
    const CRATES_IO_SOURCES: [&str; 2] = [
        "registry+https://github.com/rust-lang/crates.io-index",
        "sparse+https://index.crates.io/",
    ];
    let value: toml::Value = toml::from_str(lockfile).map_err(invalid)?;
    let mut packages = BTreeMap::new();
    for package in value
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
    {
        setup_control::check()?;
        let Some(source) = package.get("source").and_then(toml::Value::as_str) else {
            continue;
        };
        if source.starts_with("git+") {
            continue;
        }
        if !CRATES_IO_SOURCES.contains(&source) {
            return Err(invalid(format!(
                "unsupported registry dependency source in Cargo.lock: {source}"
            )));
        }
        let name = package
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| invalid(format!("registry package has no name: {source}")))?;
        let version = package
            .get("version")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| invalid(format!("registry package {name} has no version")))?;
        let checksum = package
            .get("checksum")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| invalid(format!("registry package {name} {version} has no checksum")))?
            .to_ascii_lowercase();
        if !valid_crate_name(name)
            || !valid_crate_version(version)
            || checksum.len() != 64
            || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(invalid(format!(
                "invalid crates.io lock entry: {name} {version}"
            )));
        }
        let key = (name.to_owned(), version.to_owned());
        if packages
            .insert(key.clone(), checksum.clone())
            .is_some_and(|previous| previous != checksum)
        {
            return Err(conflicting_checksums(&key.0, &key.1));
        }
    }
    Ok(packages
        .into_iter()
        .map(|((name, version), checksum)| RegistryPackage {
            name,
            version,
            checksum,
        })
        .collect())
}

pub(in crate::windows) fn conflicting_checksums(name: &str, version: &str) -> io::Error {
    invalid(format!(
        "conflicting lock checksums for crates.io package {name} {version}"
    ))
}

#[cfg(any(windows, test))]
pub(in crate::windows) type PackagesByName = BTreeMap<String, Vec<RegistryPackage>>;

#[cfg(any(windows, test))]
pub(in crate::windows) fn prepare_packages(
    strict: &[cargo_selection::Lock],
    optional: &[cargo_selection::Lock],
    mut populate: impl FnMut(&PackagesByName) -> io::Result<()>,
    mut skip: impl FnMut(&str, io::Error),
) -> io::Result<(PackagesByName, Vec<String>)> {
    let mut accepted = PackagesByName::new();
    for lock in strict {
        setup_control::check()?;
        accepted.extend(package_updates(&accepted, &lock.packages)?);
    }
    setup_control::check()?;
    populate(&accepted)?;

    let mut manifests = Vec::new();
    for lock in optional {
        setup_control::check()?;
        let result = package_updates(&accepted, &lock.packages).and_then(|updates| {
            populate(&updates)?;
            Ok(updates)
        });
        setup_control::check()?;
        match result {
            Ok(updates) => {
                accepted.extend(updates);
                manifests.push(lock.manifest.clone());
            }
            Err(error) if setup_control::is_stopped(&error) => return Err(error),
            Err(error) => skip(&lock.manifest, error),
        }
    }
    Ok((accepted, manifests))
}

#[cfg(any(windows, test))]
fn package_updates(
    accepted: &PackagesByName,
    packages: &[RegistryPackage],
) -> io::Result<PackagesByName> {
    let mut updates = PackagesByName::new();
    for package in packages {
        setup_control::check()?;
        let existing = accepted.get(&package.name);
        if let Some(prior) =
            existing.and_then(|versions| versions.iter().find(|p| p.version == package.version))
        {
            if prior.checksum != package.checksum {
                return Err(conflicting_checksums(&package.name, &package.version));
            }
            continue;
        }
        // All versions of a crate share one index record. Verify previously
        // accepted versions too before an optional workspace replaces it.
        updates
            .entry(package.name.clone())
            .or_insert_with(|| existing.cloned().unwrap_or_default())
            .push(package.clone());
    }
    Ok(updates)
}
