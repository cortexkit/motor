use super::*;

#[cfg(all(test, not(windows)))]
mod tests;

pub(super) const DIR: &str = "go-proxy";

pub(super) fn check_cargo_home(path: &Path) -> io::Result<()> {
    if metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(unsafe_staging())
    }
}

pub(super) fn check_transport(
    cargo_home: &Path,
    go_modules::Outcome {
        populated,
        advisory,
    }: go_modules::Outcome,
    warnings: &mut String,
) -> io::Result<()> {
    let mut advisory = advisory;
    if populated {
        let proxy = cargo_home.join(DIR);
        let fits = transport_names_fit(&proxy);
        if matches!(&fits, Ok(false)) || fits.as_ref().is_err_and(setup_control::is_stopped) {
            // Staging is private, but never start recursive deletion through a
            // junction or a symlink. remove_dir_all does not follow child links.
            check_cargo_home(cargo_home)?;
            check_cargo_home(&proxy)?;
            fs::remove_dir_all(&proxy).map_err(|_| unsafe_staging())?;
        }
        if !fits? {
            const CLASS: &str = "unsupported Windows transport path";
            match &mut advisory {
                Some(advisory) => {
                    advisory.push_str(", ");
                    advisory.push_str(CLASS);
                }
                None => advisory = Some(format!("Go proxy preparation incomplete: {CLASS}")),
            }
        }
    }
    setup_control::check()?;
    if let Some(advisory) = advisory {
        warnings.push_str(&advisory);
        warnings.push('\n');
    }
    Ok(())
}

fn transport_names_fit(proxy: &Path) -> io::Result<bool> {
    check_cargo_home(proxy)?;
    let mut dirs = vec![proxy.to_owned()];
    let mut fits = true;
    while let Some(dir) = dirs.pop() {
        setup_control::check()?;
        let mut names = BTreeSet::new();
        for entry in fs::read_dir(dir).map_err(|_| unsafe_staging())? {
            setup_control::check()?;
            let entry = entry.map_err(|_| unsafe_staging())?;
            // Each directory has exactly one archive member. Checking siblings
            // with the guest's uppercase comparison also checks every prefix.
            fits &= entry.file_name().to_str().is_some_and(|name| {
                motor_winagent::validate_component(name).is_ok()
                    && names.insert(name.to_uppercase())
            });
            let meta = metadata(&entry.path())?;
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if !meta.is_file() {
                return Err(unsafe_staging());
            }
        }
    }
    setup_control::check()?;
    Ok(fits)
}

fn metadata(path: &Path) -> io::Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path).map_err(|_| unsafe_staging())?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(unsafe_staging());
        }
    }
    if meta.is_symlink() {
        return Err(unsafe_staging());
    }
    Ok(meta)
}

fn unsafe_staging() -> io::Error {
    io::Error::other("unsafe Go proxy staging")
}
