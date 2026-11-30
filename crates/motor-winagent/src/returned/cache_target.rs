use super::Failure;

type Identity = (u64, u64);

fn target_tail(path: &str) -> Option<&str> {
    let (first, rest) = path.split_once('/')?;
    first.eq_ignore_ascii_case("target").then_some(rest)
}

fn verify_identity(expected: Identity, actual: Identity) -> Result<(), Failure> {
    if expected == actual {
        Ok(())
    } else {
        Err(Failure::Escape)
    }
}

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::{CacheRoot, CacheTarget};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genuine_target_matches_cache_identity() {
        assert_eq!(target_tail("TaRgEt/debug/out"), Some("debug/out"));
        assert_eq!(verify_identity((7, 42), (7, 42)), Ok(()));
    }

    #[test]
    fn either_cache_identity_field_can_refuse_a_target() {
        assert_eq!(verify_identity((7, 42), (8, 42)), Err(Failure::Escape));
        assert_eq!(verify_identity((7, 42), (7, 43)), Err(Failure::Escape));
    }

    #[test]
    fn other_paths_do_not_select_the_cache_root() {
        for path in ["target", "targets/out", "dir/target/out", "out"] {
            assert_eq!(target_tail(path), None, "{path}");
        }
    }
}
