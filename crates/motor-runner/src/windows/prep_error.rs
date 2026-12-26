use super::*;

#[derive(Debug)]
struct Failure {
    step: String,
    reason: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "windows prep: {}: {}", self.step, self.reason)
    }
}
impl std::error::Error for Failure {}

pub(super) fn step<T>(
    step: &str,
    staging: &Path,
    run: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    run().map_err(|error| {
        if crate::setup_control::is_stopped(&error) {
            return error;
        }
        // The local service log keeps full paths for host diagnosis. The peer
        // still receives the bounded, staging-relative diagnostic below.
        #[cfg(windows)]
        tracing::error!(step, staging = %staging.display(), %error, "Windows preparation failed");
        io::Error::new(
            error.kind(),
            Failure {
                step: step.into(),
                reason: diagnostic_reason(staging, &error),
            },
        )
    })
}

// Subprocess stderr can contain credentials and is not included in preparation diagnostics.
pub(super) fn diagnostic_reason(staging: &Path, error: &io::Error) -> String {
    let reason = error
        .to_string()
        .replace(&format!("{}/", staging.display()), "")
        .replace(&format!("{}\\", staging.display()), "")
        .replace(&staging.to_string_lossy().to_string(), "staging");
    let reason = reason
        .split_whitespace()
        .map(|word| {
            if (word.contains("://") && (word.contains('@') || word.contains('?')))
                || word.starts_with('/')
                || word.contains(":\\")
            {
                "[redacted path or source]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    #[cfg(windows)]
    let reason = reason.replace('\\', "/");
    if reason.len() > 4096 {
        "failure detail exceeds diagnostic limit".into()
    } else {
        reason
    }
}

pub(super) fn is_reported(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<Failure>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prep_failure_keeps_relative_paths_and_redacts_host_paths_and_credentials() {
        let staging = Path::new("/private/staging/job");
        let error = step("stage dependencies", staging, || -> io::Result<()> {
            Err(invalid("special file: /private/staging/job/cargo-home/git/checkouts/dep/rev/file; /private/host https://user:secret@example.invalid/repo"))
        })
        .unwrap_err();
        assert!(is_reported(&error));
        let detail = error.to_string();
        assert!(
            detail.starts_with("windows prep: stage dependencies: special file: cargo-home/git/checkouts/dep/rev/file"),
            "{detail}"
        );
        assert!(!detail.contains("/private"), "{detail}");
        assert!(!detail.contains("secret"), "{detail}");
    }
}
