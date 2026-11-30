use super::*;
use crate::{
    Frame,
    returned::{Outcome, Request, collect_with_cache_target},
};
use cortexkit_test_support::ScratchDir;
use std::{fs, process::Command};
use windows_sys::Win32::Security::{ImpersonateSelf, RevertToSelf, SecurityImpersonation};

struct Fixture {
    scratch: ScratchDir,
    checkout: PathBuf,
    cache: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = ScratchDir::new("windows-cache-returns");
        let checkout = scratch.path().join("checkout");
        let cache = scratch.path().join("cache");
        let outside = scratch.path().join("outside");
        for dir in [&checkout, &cache, &outside] {
            fs::create_dir(dir).unwrap();
        }
        Self {
            scratch,
            checkout,
            cache,
            outside,
        }
    }

    fn install_target(&self) -> CacheTarget {
        let cache = CacheRoot::capture(&self.cache).unwrap();
        let link = self.checkout.join("target");
        junction(&link, &self.cache);
        cache.bind(&link).unwrap()
    }

    fn collect(&self, cache_target: &CacheTarget, paths: &[&str]) -> (Vec<u8>, Vec<Outcome>) {
        struct IdentityGuard;
        impl Drop for IdentityGuard {
            fn drop(&mut self) {
                unsafe { RevertToSelf() };
            }
        }
        assert_ne!(unsafe { ImpersonateSelf(SecurityImpersonation) }, 0);
        let _identity = IdentityGuard;

        let mut payload = Vec::new();
        let mut outcomes = Vec::new();
        collect_with_cache_target(
            self.scratch.path(),
            "checkout",
            Some(cache_target),
            &Request {
                paths: paths.iter().map(|path| (*path).into()).collect(),
                max_bytes: 4096,
            },
            |frame| {
                match frame {
                    Frame::ReturnChunk { bytes } => payload.extend(bytes),
                    Frame::ReturnFileEnd { outcome } => outcomes.push(outcome),
                    Frame::ReturnEnd {} => (),
                    other => panic!("unexpected frame: {other:?}"),
                }
                Ok(())
            },
        )
        .unwrap();
        (payload, outcomes)
    }
}

fn junction(link: &Path, destination: &Path) {
    let output = Command::new("cmd.exe")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(destination)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn escaped() -> Outcome {
    Outcome::Failed {
        cause: Failure::Escape,
        size: Some(0),
    }
}

#[test]
fn genuine_target_junction_returns_file() {
    let fixture = Fixture::new();
    let target = fixture.install_target();
    fs::create_dir(fixture.cache.join("debug")).unwrap();
    fs::write(fixture.cache.join("debug/out"), b"cache payload").unwrap();

    let (payload, results) = fixture.collect(&target, &["TaRgEt/debug/out"]);
    assert_eq!(results.len(), 1);
    assert!(
        matches!(results[0], Outcome::Returned { size: 13, .. }),
        "{results:?}"
    );
    assert_eq!(payload, b"cache payload");
}

#[test]
fn repointed_target_junction_is_refused() {
    let fixture = Fixture::new();
    let target = fixture.install_target();
    let link = fixture.checkout.join("target");
    fs::rename(&link, fixture.checkout.join("original-target")).unwrap();
    junction(&link, &fixture.outside);
    fs::write(fixture.outside.join("out"), b"outside payload").unwrap();

    assert_eq!(
        fixture.collect(&target, &["target/out"]),
        (vec![], vec![escaped()])
    );

    // Even a junction with the expected junction identity must resolve to the cache.
    let wrong_destination = CacheRoot::capture(&fixture.cache)
        .unwrap()
        .bind(&link)
        .unwrap();
    assert_eq!(
        fixture.collect(&wrong_destination, &["target/out"]),
        (vec![], vec![escaped()])
    );
}

#[test]
fn second_junction_below_target_is_refused() {
    let fixture = Fixture::new();
    let target = fixture.install_target();
    junction(&fixture.cache.join("nested"), &fixture.outside);
    fs::write(fixture.outside.join("out"), b"outside payload").unwrap();

    assert_eq!(
        fixture.collect(&target, &["target/nested/out"]),
        (vec![], vec![escaped()])
    );
}

#[test]
fn non_target_paths_keep_normal_collection_rules() {
    let fixture = Fixture::new();
    let target = fixture.install_target();
    fs::write(fixture.checkout.join("ordinary"), b"checkout payload").unwrap();
    junction(&fixture.checkout.join("targets"), &fixture.cache);
    fs::write(fixture.cache.join("out"), b"cache payload").unwrap();

    let (payload, results) = fixture.collect(&target, &["ordinary", "targets/out"]);
    assert_eq!(results.len(), 2);
    assert!(
        matches!(results[0], Outcome::Returned { size: 16, .. }),
        "{results:?}"
    );
    assert_eq!(results[1], escaped());
    assert_eq!(payload, b"checkout payload");
}
