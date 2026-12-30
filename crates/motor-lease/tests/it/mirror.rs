use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use motor_lease::sha256_hex;
use serde::Deserialize;

#[derive(Deserialize)]
struct Manifest {
    files: Vec<Entry>,
}
#[derive(Deserialize)]
struct Entry {
    path: PathBuf,
    sha256: String,
}
fn inventory(root: &Path, dir: &Path, files: &mut BTreeSet<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        assert!(!entry.file_type().unwrap().is_symlink(), "mirror symlink");
        if entry.file_type().unwrap().is_dir() {
            inventory(root, &entry.path(), files);
        } else if entry.path() != root.join("digest-manifest.json") {
            files.insert(entry.path().strip_prefix(root).unwrap().to_owned());
        }
    }
}

#[test]
fn digest_manifest_covers_every_mirrored_contract_and_vector_file() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("contracts");
    let manifest: Manifest =
        serde_json::from_slice(&std::fs::read(root.join("digest-manifest.json")).unwrap()).unwrap();
    assert!(!manifest.files.is_empty());
    let mut expected = BTreeSet::new();
    for entry in manifest.files {
        assert!(entry
            .path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_))));
        assert!(
            expected.insert(entry.path.clone()),
            "duplicate manifest entry"
        );
        assert_eq!(
            sha256_hex(&std::fs::read(root.join(&entry.path)).unwrap()),
            entry.sha256,
            "digest mismatch: {}",
            entry.path.display()
        );
    }
    let mut actual = BTreeSet::new();
    inventory(&root, &root, &mut actual);
    assert_eq!(
        actual, expected,
        "mirror files must not escape digest coverage"
    );
}

#[test]
fn cloud_final_files_match_their_manifest_digests() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("contracts");
    let manifest: Manifest =
        serde_json::from_slice(&std::fs::read(root.join("digest-manifest.json")).unwrap()).unwrap();
    for path in [
        "cloud/runners-contract.md",
        "cloud/heartbeat-metrics.json",
        "cloud/heartbeat-deadlines.json",
        "cloud/wait-s-lease.json",
        "cloud/budget-reserved.json",
        "cloud/client-member.json",
        "cloud/account-limit.json",
        "cloud/no-credit.json",
        "cloud/queue-place.json",
        "cloud/cpu-probe.json",
        "cloud/project-first.json",
        "cloud/overflow-blocked.json",
        "cloud/overflow-open.json",
        "cloud/workspace-busy.json",
        "cloud/host-reservation.json",
        "cloud/account-deletion/runners.json",
        "cloud/account-deletion/SHA256SUMS",
        "cloud/bad-request.json",
        "cloud/no-spill-lease.json",
        "cloud/no-host-fits-lease.json",
        "cloud/stated-memory-lease.json",
        "cloud/explicit-only-leases.json",
        "cloud/boat-lease.json",
        "cloud/boat-only-lease.json",
        "cloud/job-tokens.json",
        "cloud/job-tokens-workspace.json",
        "cloud/job-tokens-cache-write.json",
        "cloud/mem-burst.json",
        "cloud/host-signature.json",
        "cloud/host-metrics.json",
        "cloud/host-draining.json",
        "cloud/tenant-disk.json",
        "cloud/lease.json",
        "cloud/usage-settlement.json",
        "cloud/settled-reattach.json",
        "cloud/account-closure.json",
        "cloud/long-lease.json",
        "cloud/replace-lease.json",
        "cloud/host-revoke-fence-off.json",
        "cloud/host-revoke-fence-on.json",
        "cloud/queue-key-lease.json",
        "cloud/default-memory-lease.json",
        "cloud/listed-host-leases.json",
    ] {
        let entry = manifest
            .files
            .iter()
            .find(|entry| entry.path == Path::new(path))
            .unwrap_or_else(|| panic!("missing CLOUD file in manifest: {path}"));
        assert_eq!(
            sha256_hex(&std::fs::read(root.join(path)).unwrap()),
            entry.sha256,
            "digest mismatch: {path}"
        );
    }
}

#[test]
fn cloud_policy_pins_and_historical_vectors_are_byte_identical() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("contracts/cloud");
    // These digests are independent of the editable manifest, so updating a
    // canonical contract or vector requires an explicit change to both pins.
    for (path, digest) in [
        (
            "runners-contract.md",
            "31117172c32ef199e13eca983d20f71d0c144a40af3b6931fa372ab79a6dc93e",
        ),
        (
            "heartbeat-metrics.json",
            "5b2e10b1a6be82340b6e6aa5b4872fbcf4b23d924d9be149bb045abbd988268f",
        ),
        (
            "heartbeat-deadlines.json",
            "53b4a36d0175451de79b18e9135838bad8d08e8ea366ddecb1fe94428828e38a",
        ),
        (
            "wait-s-lease.json",
            "bf24b6ddb00c827d48d40b46adaf8ccd7ba9023318c24811a94fc57e9e8ab854",
        ),
        (
            "budget-reserved.json",
            "2bc1dda61de4a8e8f3d23fe77f1aecffa4a4e351d6844c7833f9911f3884aa70",
        ),
        (
            "client-member.json",
            "5086f01c9e0bc5aa708ef08be49004cbf235ec7c7c4d5f2d0ba568733bb86481",
        ),
        (
            "account-limit.json",
            "be2ce779a61a685159a8fe19047f33e31192cb58879555a15abde6cfdb4e2dae",
        ),
        (
            "no-credit.json",
            "0b22c6dbe6584f43dc3f21f5e23a9a824f1f84afd1e6486ea169212d7ebe3089",
        ),
        (
            "queue-place.json",
            "48ad0d4a417f3b89625c1acdd8fef8a82326ec25d1e6357e59b8b7ff57d12935",
        ),
        (
            "cpu-probe.json",
            "0237ec1960b135575be37cd27cc7c9ebf86b4056f0f40e637b9ff92487a59f31",
        ),
        (
            "project-first.json",
            "ce5ff12555acbb3287dfa6f2646beae50c463c38ef6ef2835a70fd4822fbd243",
        ),
        (
            "overflow-open.json",
            "6d9bd6d8968eaad4136d8282178eaab3bac6f90001c7cbc2744dd48553734b91",
        ),
        (
            "overflow-blocked.json",
            "525d0909dd187c407c51a3909e0e0f15a09d36257e95a9d055dfa60a5c9e5c20",
        ),
        (
            "host-reservation.json",
            "49177e68eb16704c403846032fa818a4be442233d174e6917e32eed6b022816c",
        ),
        (
            "workspace-busy.json",
            "131e90e641164107484189df9c00512edd1ea52e52bbbbaa65eb24d47c891838",
        ),
        (
            "account-deletion/runners.json",
            "854cc9ea84d9fb5c2f4f65ee900353ff08d839e527d4ffd5e0452e7bc3b6f656",
        ),
        (
            "account-deletion/SHA256SUMS",
            "b2cbf211b18af2abeb5ebffac80eb26cbab43c29c3ed617bb07c3a31849d6ed2",
        ),
        (
            "queue-key-lease.json",
            "3beb185c61fad5c1ce6665998592a60538239b80442459bdb1ad7a7a9e053345",
        ),
        (
            "default-memory-lease.json",
            "a4ce04855710f86ba6e57299080a1dcf1b52560c67f87eec4518ba317ed6260d",
        ),
        (
            "boat-only-lease.json",
            "5f03d55d58b0369eefbd66c8dc7d1246e5d825b5136c14ec831aadd57cd9bb46",
        ),
        (
            "job-tokens-cache-write.json",
            "e0a1624ade5fde16c871bccf23947bbb7ebcfbe34399ec3895f2e7634862076e",
        ),
        (
            "mem-burst.json",
            "ef702927a7d7515086dee4bdfe7eb1f1fe91c97cb329cd244814724269b0933b",
        ),
        (
            "host-revoke-fence-off.json",
            "86bb9fd961fc86a75784bbe03fef6bbcfd4eb0bd3c9b07fb6bd845f92aeb6df9",
        ),
        (
            "host-revoke-fence-on.json",
            "989b55f465db090e1da1e5e517a0d13622f4c3f13336dcbfcb3a66872195827b",
        ),
        (
            "host-draining.json",
            "849a17ec763c5b686cd3c99d48d55a577d677cb6c0a3a024184d5024b4902c25",
        ),
        (
            "tenant-disk.json",
            "5843daf2cb7a70cd4be2d34c70c09347f8b08eb922df6a2f2ee390599cfc4c07",
        ),
        (
            "host-metrics.json",
            "10466aa8fddc6e21aa6157f88a30c4c23bc01ddc2fcc64e2312f96127d49f26a",
        ),
        (
            "bad-request.json",
            "262f34f1523384bafc9f4b725ddbff9053273ed93dce2f2825bee2fb4a146e39",
        ),
        (
            "no-host-fits-lease.json",
            "99bb8a43fd54ae8a709670b13df9f2e1b5a1fde0be2d9ae5b526b7d13ff46a26",
        ),
        (
            "stated-memory-lease.json",
            "147ceaa37d373ed5848edff87e715e1ae410ffb9957e1dac5277ebda96ec6052",
        ),
        (
            "no-spill-lease.json",
            "532c22a130eb480a3d139a9151181cbdb8f848ef57489972672fa64dd7a732ff",
        ),
        (
            "explicit-only-leases.json",
            "42cbd8136daef1be9428296de14cfcbd0d077f029a7a41ffd3e6668c46a83629",
        ),
        (
            "boat-lease.json",
            "a8bdda4fa90dff6607e534efabfa1a17c71b52377af91b714a7a50b9fd4f83bb",
        ),
        (
            "host-signature.json",
            "9c8876854bb955aa4468ffe9cf61f68d31327bc4e13367813f8c2e89c5e1b398",
        ),
        (
            "job-tokens.json",
            "417efcb8af6bbb6df19e94eb2672878dc1af319741a40c7a93dfeec5f39ea93e",
        ),
        (
            "job-tokens-workspace.json",
            "a8e6ad7afd8fa79c0dc3efdca81068d4ad72b7a885866dfca6df54597e92ce39",
        ),
        (
            "lease.json",
            "7b66236303bc2d541f1dc5e0f7ec6dc50b54ad7258840858123c13e2170aa001",
        ),
        (
            "usage-settlement.json",
            "5af0bad18551107865747a1bdbdb70f4b0556effe7311ff79687b36b034ee54b",
        ),
        (
            "settled-reattach.json",
            "8dce06dd160f45d8c13d7b0aba1c8d8d25d9ec7bd1d6476366d3ca920261a66b",
        ),
        (
            "account-closure.json",
            "8e3ce5eae03d06e985194f02bd817b7b45a0340e65a4bda8193969cbb3b0569e",
        ),
        (
            "long-lease.json",
            "71feb561ca70e2989b6b2a1cdb149b4d99d5e4ba5583d571a2f45a5032bec73a",
        ),
        (
            "replace-lease.json",
            "9f4bbd885f2f001b89c35cf223ce8ffdc9a31c703d3e40e7985a905657b2d39f",
        ),
        (
            "listed-host-leases.json",
            "d45c13ea39d8e2af68a61979c43848c50a481a0315c24c3afdadee48264fd64d",
        ),
    ] {
        assert_eq!(
            sha256_hex(&std::fs::read(root.join(path)).unwrap()),
            digest,
            "{path}"
        );
    }
}
