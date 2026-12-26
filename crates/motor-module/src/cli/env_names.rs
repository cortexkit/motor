//! Why a variable named with `--env` doesn't reach the job.

/// The words that keep every name with one of them on this computer, as in
/// `motor_protocol::allowed_env`.
const SECRET_WORDS: [&str; 5] = ["TOKEN", "SECRET", "PASSWORD", "KEY", "CREDENTIAL"];

pub(super) fn refusal(name: &str) -> String {
    let upper = name.to_ascii_uppercase();
    if !SECRET_WORDS.iter().any(|word| upper.contains(word)) {
        return format!(
            "{name} is not forwarded to remote jobs; set it inside the command instead"
        );
    }
    // Neither the command nor the uploaded checkout is a secret store.
    format!(
        "{name} looks like a secret, and secrets aren't forwarded through --env. \
         Don't put it in the command or in a file sent with the job. \
         Run steps that need it on your own computer."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_is_told_to_write_a_secret_into_the_command() {
        for name in [
            "NPM_TOKEN",
            "npm_token",
            "CARGO_REGISTRIES_X_TOKEN",
            "API_KEY",
        ] {
            assert!(!crate::allowed_env(name));
            let refusal = refusal(name);
            assert!(refusal.contains("secrets aren't forwarded"), "{refusal}");
            assert!(!refusal.contains("set it inside the command"), "{refusal}");
            assert!(
                refusal.contains("or in a file sent with the job"),
                "{refusal}"
            );
            assert!(!refusal.contains(".worktreeinclude"), "{refusal}");
        }
        assert!(refusal("MY_FLAG").ends_with("set it inside the command instead"));
        for word in SECRET_WORDS {
            assert!(!crate::allowed_env(&format!("CARGO_{word}")), "{word}");
        }
    }
}
