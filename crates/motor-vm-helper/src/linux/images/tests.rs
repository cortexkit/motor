use super::*;
use cortexkit_test_support::ScratchDir;

use motor_runner::image_source_tree_already_readable as runner_readable;

fn readiness() -> Operation {
    Operation::Readiness {
        job_vms_configured: true,
        memory_max_bytes: Some(4194304),
        workspace_disk_max_bytes: Some(8388608),
    }
}

#[test]
fn readiness_prepares_slice_before_any_job_start() {
    for fail_at in [1, 2] {
        let scratch = ScratchDir::new("motor-readiness-slice-command");
        let slice = scratch.join("motorvm.slice");
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let invoked = calls.clone();
        let error = super::super::cgroup::with_test_job_slice(
            slice.clone(),
            move |args| {
                invoked.borrow_mut().push(args.to_vec());
                if invoked.borrow().len() == fail_at {
                    return Err(Error(format!(
                        "systemctl {} refused by fixture",
                        args.join(" ")
                    )));
                }
                Ok(())
            },
            || {
                handle(readiness())
                    .err()
                    .expect("readiness must fail when slice setup fails")
            },
        );
        let expected = [
            vec!["start", "motorvm.slice"],
            vec![
                "set-property",
                "--runtime",
                "motorvm.slice",
                "MemoryMax=4194304",
            ],
        ];
        assert_eq!(*calls.borrow(), expected[..fail_at]);
        assert!(error.0.contains(slice.to_str().unwrap()), "{error}");
        assert!(error.0.contains("refused by fixture"), "{error}");
        assert!(!slice.exists());
    }
}

#[test]
fn readiness_keeps_real_slice_trust_checks_after_systemctl() {
    let scratch = ScratchDir::new("motor-readiness-slice-trust");
    let slice = scratch.join("motorvm.slice");
    let created = slice.clone();
    let error = super::super::cgroup::with_test_job_slice(
        slice.clone(),
        move |args| {
            if args[0] == "set-property" {
                std::fs::create_dir(&created)?;
                std::fs::set_permissions(&created, std::fs::Permissions::from_mode(0o777))?;
                std::fs::write(created.join("memory.max"), "4194304\n")?;
                std::fs::write(created.join("cgroup.subtree_control"), "unchanged")?;
            }
            Ok(())
        },
        || {
            handle(readiness())
                .err()
                .expect("readiness must reject an untrusted slice")
        },
    );
    assert!(
        error
            .0
            .contains("root-owned, non-writable and not a symlink"),
        "{error}"
    );
    assert!(error.0.contains(slice.to_str().unwrap()), "{error}");
    assert_eq!(
        std::fs::read_to_string(slice.join("cgroup.subtree_control")).unwrap(),
        "unchanged"
    );
}

#[test]
fn legacy_readiness_does_not_prepare_a_job_slice() {
    let scratch = ScratchDir::new("motor-readiness-legacy");
    super::super::cgroup::with_test_job_slice(
        scratch.join("motorvm.slice"),
        |_| panic!("legacy readiness must not invoke systemctl"),
        || {
            let response = handle(Operation::Readiness {
                job_vms_configured: false,
                memory_max_bytes: None,
                workspace_disk_max_bytes: None,
            })
            .unwrap();
            assert!(matches!(
                response.reply,
                Reply::PerJobReadiness {
                    job_vms_configured: false,
                    ..
                }
            ));
        },
    );
}

#[test]
fn expired_account_copy_removes_partial_files_without_publishing_a_target() {
    let scratch = ScratchDir::new("motor-image-copy-timeout");
    let source = scratch.join("source");
    std::fs::write(&source, vec![7_u8; 8192]).unwrap();
    let partial_path = scratch.join(".account.partial");
    {
        let partial = Partial(partial_path.clone());
        std::fs::create_dir(&partial.0).unwrap();
        let mut source = File::open(&source).unwrap();
        let error = physical_copy_until(
            &mut source,
            &partial.0.join("toolchain.ext4"),
            Some(Instant::now()),
        )
        .unwrap_err();
        assert!(error.0.contains("preparation deadline exceeded"));
        assert!(digest_until(&mut source, Some(Instant::now())).is_err());
    }
    assert!(!partial_path.exists());
    assert!(!scratch.join("account").exists());
}

#[test]
fn account_copies_have_full_private_extents_even_when_source_is_reflinked() {
    let scratch = ScratchDir::new("motor-image-physical-copy");
    let source = scratch.join("source");
    let mut file = File::create(&source).unwrap();
    file.write_all(&vec![0u8; 4 * 1024 * 1024]).unwrap();
    file.sync_all().unwrap();
    let clone = scratch.join("source-clone");
    let mut cloned = File::create(&clone).unwrap();
    fs::reflink(&File::open(&source).unwrap(), &cloned).unwrap();
    assert_eq!(
        super::super::job::image_copy_exclusive_bytes(&cloned).unwrap(),
        0
    );
    assert!(require_physical_copy(&cloned).is_err());
    cloned = File::open(&clone).unwrap();
    for name in ["account-a", "account-b"] {
        let path = scratch.join(name);
        physical_copy(&mut cloned, &path).unwrap();
        let mut copy = File::open(&path).unwrap();
        assert_eq!(copy.metadata().unwrap().len(), 4 * 1024 * 1024);
        assert_eq!(
            super::super::job::image_copy_exclusive_bytes(&copy).unwrap(),
            4 * 1024 * 1024
        );
        assert_eq!(digest(&mut copy).unwrap(), digest(&mut cloned).unwrap());
        assert_ne!(
            copy.metadata().unwrap().ino(),
            cloned.metadata().unwrap().ino()
        );
    }
    std::fs::hard_link(scratch.join("account-a"), scratch.join("linked-account")).unwrap();
    assert!(require_physical_copy(&File::open(scratch.join("account-a")).unwrap()).is_err());
}

#[test]
fn publication_acl_provisioner_satisfies_the_runners_actual_startup_check() {
    let scratch = ScratchDir::new("motor-image-source-acls");
    let uid = unsafe { libc::geteuid() } + 1;
    for name in ["registry", "git"] {
        let root = scratch.join(name);
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/source"), b"crate").unwrap();
        assert!(!runner_readable(&root, uid, true));
        provision_tree(&root, uid).unwrap();
        assert!(runner_readable(&root, uid, true));
        // A newly fetched source must inherit the same read/search grant.
        std::fs::create_dir(root.join("new")).unwrap();
        std::fs::write(root.join("new/entry"), b"new source").unwrap();
        assert!(runner_readable(&root, uid, true));
    }
}

#[test]
fn image_requests_are_identity_only_and_reject_paths_and_unknown_fields() {
    for op in [
        "inspect_job_images",
        "publish_job_images",
        "prepare_job_images",
        "remove_job_images",
        "remove_job_image_originals",
    ] {
        let mut value = serde_json::json!({"op":op,"generation":"gen-1"});
        if op == "prepare_job_images" {
            value["account"] = serde_json::json!("account-a");
        }
        assert!(serde_json::from_value::<crate::Request>(value.clone()).is_ok());
        value["path"] = serde_json::json!("/elsewhere");
        assert!(serde_json::from_value::<crate::Request>(value).is_err());
    }
    for id in ["../gen", "/gen", "", "gen.name"] {
        assert!(Operation::Publish(id.into()).validate().is_err());
        assert!(Operation::RemoveOriginals(id.into()).validate().is_err());
        assert!(Operation::Prepare {
            generation: "gen".into(),
            account: id.into()
        }
        .validate()
        .is_err());
    }
}

#[test]
fn the_folder_of_an_unfinished_copy_can_name_no_image_and_no_account() {
    for name in [".gen-1.partial", ".gen-1.aborted", ".gen-1.deleted"] {
        assert!(crate::images::validate_generation(name).is_err(), "{name}");
    }
    assert!(job::validate_account("account-a").is_ok());
    assert!(job::validate_account(".account-a.partial").is_err());
}

#[cfg(feature = "linux-root-tests")]
mod root {
    use super::*;
    use crate::linux::root_test_support::ReflinkStore;

    /// An image of three small files, which needs no filesystem image.
    fn small_stage(scratch: &Path) -> (PathBuf, PathBuf) {
        let staging = scratch.join("staging");
        let root = scratch.join("images");
        directory(&staging.join("gen-1")).unwrap();
        directory(&root).unwrap();
        for name in ["kernel", "rootfs.ext4", "toolchain.ext4"] {
            std::fs::write(staging.join("gen-1").join(name), name.as_bytes()).unwrap();
        }
        let artifact = |name: &str| {
            digest(&mut File::open(staging.join("gen-1").join(name)).unwrap()).unwrap()
        };
        let pinned = Manifest {
            kernel: artifact("kernel"),
            rootfs: artifact("rootfs.ext4"),
            toolchain: artifact("toolchain.ext4"),
            hello: serde_json::json!({"type":"hello","protocol_version":1}),
            guest_init: serde_json::json!({}),
        };
        std::fs::write(
            staging.join("gen-1/manifest.json"),
            serde_json::to_vec(&pinned).unwrap(),
        )
        .unwrap();
        (staging, root)
    }

    #[test]
    fn isolated_a_copy_cut_off_by_a_crash_is_no_image_and_the_next_attempt_replaces_it() {
        let scratch = root_scratch("motor-image-crash");
        let (staging, root) = small_stage(scratch.path());
        // What a crash leaves in the middle of a publication: every file is
        // there, but the last one is cut off and the folder was never renamed.
        let partial = root.join(".gen-1.partial");
        directory(&partial).unwrap();
        for name in ["kernel", "rootfs.ext4", "manifest.json"] {
            std::fs::copy(staging.join("gen-1").join(name), partial.join(name)).unwrap();
        }
        std::fs::write(partial.join("toolchain.ext4"), b"tool").unwrap();
        assert!(published_generations(&root).unwrap().is_empty());
        assert!(prepare(&root, "gen-1", "account-a").is_err());
        publish(&staging, &root, "gen-1", |_, _| Ok(())).unwrap();
        assert!(!partial.exists());
        assert_eq!(published_generations(&root).unwrap(), ["gen-1"]);

        // The same for one account's copy. A start opens accounts/account-a.
        let accounts = root.join("gen-1/accounts");
        let partial = accounts.join(".account-a.partial");
        directory(&partial).unwrap();
        std::fs::write(partial.join("toolchain.ext4"), b"tool").unwrap();
        assert!(!accounts.join("account-a").exists());
        prepare(&root, "gen-1", "account-a").unwrap();
        assert!(!partial.exists());
        assert_eq!(
            std::fs::read(accounts.join("account-a/toolchain.ext4")).unwrap(),
            b"toolchain.ext4"
        );
    }

    #[test]
    fn isolated_a_removal_leaves_an_image_that_is_being_copied() {
        let scratch = root_scratch("motor-image-removal-lock");
        let (staging, root) = small_stage(scratch.path());
        let remove = || handle_in(&staging, &root, Operation::Remove("gen-1".into()));
        // A publication and an account's copy hold this lock from start to end.
        let publishing = lock(&root, "gen-1").unwrap();
        directory(&root.join(".gen-1.partial")).unwrap();
        assert!(remove().err().unwrap().0.contains("already in progress"));
        assert!(root.join(".gen-1.partial").exists());
        drop(publishing);
        publish(&staging, &root, "gen-1", |_, _| Ok(())).unwrap();
        let copying = lock(&root, "gen-1").unwrap();
        assert!(remove().err().unwrap().0.contains("already in progress"));
        assert!(root.join("gen-1/toolchain.ext4").exists());
        drop(copying);
        remove().unwrap();
        assert!(!root.join("gen-1").exists());
    }

    #[test]
    fn isolated_originals_go_only_once_their_image_is_published() {
        let scratch = root_scratch("motor-image-originals");
        let (staging, root) = small_stage(scratch.path());
        let originals = staging.join("gen-1");
        let ask = |op: Operation| handle_in(&staging, &root, op).map(|_| ());
        let remove = || ask(Operation::RemoveOriginals("gen-1".into()));
        ask(Operation::Inspect("gen-1".into())).unwrap();
        directory(&root.join(".gen-1.partial")).unwrap();
        assert!(remove().unwrap_err().0.contains("unpublished"));
        publish(&staging, &root, "gen-1", |_, _| Ok(())).unwrap();
        // An image with a file cut short is not complete either.
        let kernel = root.join("gen-1/kernel");
        std::fs::remove_file(&kernel).unwrap();
        std::fs::write(&kernel, b"kern").unwrap();
        seal(&kernel).unwrap();
        assert!(remove().unwrap_err().0.contains("unpublished"));
        assert!(originals.join("toolchain.ext4").exists());
        std::fs::remove_file(&kernel).unwrap();
        std::fs::copy(originals.join("kernel"), &kernel).unwrap();
        seal(&kernel).unwrap();

        // A link in place of the folder leads nowhere.
        let aside = scratch.join("aside");
        std::fs::rename(&originals, &aside).unwrap();
        std::os::unix::fs::symlink(&aside, &originals).unwrap();
        assert!(remove().is_err());
        assert!(aside.join("kernel").exists());
        std::fs::remove_file(&originals).unwrap();
        remove().unwrap();
        std::fs::rename(&aside, &originals).unwrap();

        // A link inside the folder is deleted, not followed.
        let kept = scratch.join("kept");
        std::fs::write(&kept, b"kept").unwrap();
        std::os::unix::fs::symlink(&kept, originals.join("link")).unwrap();
        directory(&staging.join("gen-2")).unwrap();
        remove().unwrap();
        assert!(!originals.exists());
        assert!(kept.exists());
        assert!(staging.join("gen-2").exists());
        remove().unwrap();

        // A later account and a repeated publication need no originals.
        prepare(&root, "gen-1", "account-late").unwrap();
        ask(Operation::Inspect("gen-1".into())).unwrap();
        publish(&staging, &root, "gen-1", |_, _| Ok(())).unwrap();
        assert_eq!(published_generations(&root).unwrap(), ["gen-1"]);
    }

    #[test]
    fn isolated_a_removed_image_comes_back_only_from_its_own_staged_files() {
        let scratch = root_scratch("motor-image-back");
        let (staging, root) = small_stage(scratch.path());
        let originals = staging.join("gen-1");
        let ask = |op: Operation| handle_in(&staging, &root, op).map(|_| ());
        let publish = || publish(&staging, &root, "gen-1", |_, _| Ok(()));
        let remove = || {
            ask(Operation::Remove("gen-1".into())).unwrap();
            // The service deletes these files right after its answer.
            std::fs::remove_dir_all(root.join(".gen-1.deleted")).unwrap();
        };
        publish().unwrap();
        remove();
        let rootfs = originals.join("rootfs.ext4");
        std::fs::write(&rootfs, b"rootfs.ext5").unwrap();
        assert!(publish().unwrap_err().0.contains("hash mismatch"));
        assert!(!root.join("gen-1").exists());
        std::fs::write(&rootfs, b"rootfs.ext4").unwrap();
        publish().unwrap();
        assert_eq!(published_generations(&root).unwrap(), ["gen-1"]);
        remove();
        // The host now gives it up for good.
        ask(Operation::RemoveOriginals("gen-1".into())).unwrap();
        assert!(!originals.exists());
        let error = publish().unwrap_err().0;
        assert!(
            error.contains("staged files of image gen-1 are gone"),
            "{error}"
        );
    }

    #[test]
    fn isolated_readiness_lists_only_published_verified_generations() {
        let scratch = root_scratch("motor-image-readiness");
        let (staging, root) = small_stage(scratch.path());
        assert!(published_generations(&root).unwrap().is_empty());
        publish(&staging, &root, "gen-1", |_, _| Ok(())).unwrap();
        assert_eq!(published_generations(&root).unwrap(), ["gen-1"]);
        directory(&root.join(".gen-2.partial")).unwrap();
        for name in ["kernel", "rootfs.ext4", "toolchain.ext4"] {
            let path = root.join("gen-1").join(name);
            std::fs::write(&path, b"corrupt").unwrap();
            assert!(published_generations(&root).unwrap().is_empty());
            std::fs::remove_file(&path).unwrap();
            assert!(published_generations(&root).unwrap().is_empty());
            std::os::unix::fs::symlink(staging.join("gen-1").join(name), &path).unwrap();
            assert!(published_generations(&root).unwrap().is_empty());
            std::fs::remove_file(&path).unwrap();
            std::fs::copy(staging.join("gen-1").join(name), &path).unwrap();
            seal(&path).unwrap();
            assert_eq!(published_generations(&root).unwrap(), ["gen-1"]);
        }
    }

    fn root_scratch(name: &str) -> ScratchDir {
        assert_eq!(
            unsafe { libc::geteuid() },
            0,
            "run outside remote jobs as root"
        );
        ScratchDir::new(name)
    }

    fn ext4(path: &Path, tree: &Path) {
        File::create(path)
            .unwrap()
            .set_len(32 * 1024 * 1024)
            .unwrap();
        assert!(Command::new("/usr/sbin/mkfs.ext4")
            .args(["-q", "-F", "-d"])
            .arg(tree)
            .arg(path)
            .status()
            .unwrap()
            .success());
    }

    fn stage(base: &Path) -> (PathBuf, PathBuf, Manifest) {
        let staging = base.join("staging");
        let root = base.join("images");
        directory(&staging.join("gen-1")).unwrap();
        directory(&root).unwrap();
        let source = staging.join("gen-1");
        let tree = base.join("root-tree");
        directory(&tree.join("etc")).unwrap();
        std::fs::write(
            tree.join("etc/passwd"),
            "root:x:0:0::/:/bin/sh\nmotor-job:x:12345:12345::/:/bin/sh\n",
        )
        .unwrap();
        ext4(&source.join("rootfs.ext4"), &tree);
        let tools = base.join("tool-tree");
        for name in ["registry", "git"] {
            directory(
                &tools
                    .join("usr/local/lib/motor/cargo")
                    .join(name)
                    .join("nested"),
            )
            .unwrap();
            std::fs::write(
                tools
                    .join("usr/local/lib/motor/cargo")
                    .join(name)
                    .join("nested/source"),
                b"crate",
            )
            .unwrap();
        }
        ext4(&source.join("toolchain.ext4"), &tools);
        std::fs::write(source.join("kernel"), b"pinned kernel").unwrap();
        let hash = |name| digest(&mut File::open(source.join(name)).unwrap()).unwrap();
        let pinned = Manifest {
            kernel: hash("kernel"),
            rootfs: hash("rootfs.ext4"),
            toolchain: hash("toolchain.ext4"),
            hello: serde_json::json!({"type":"hello","protocol_version":1}),
            guest_init: serde_json::json!({}),
        };
        std::fs::write(
            source.join("manifest.json"),
            serde_json::to_vec(&pinned).unwrap(),
        )
        .unwrap();
        (staging, root, pinned)
    }

    #[test]
    fn isolated_publication_verifies_pins_and_seals_acl_ready_physical_account_images() {
        let scratch = root_scratch("motor-image-publication");
        // The shared scratch root may be ext4. A disposable XFS store makes
        // the shared-extent rejection case exercise real reflinks everywhere.
        let store = ReflinkStore::new(scratch.path());
        let (staging, root, pinned) = stage(&store.0);
        publish(&staging, &root, "gen-1", provision).unwrap();
        let image = root.join("gen-1");
        let sealed = manifest(&image).unwrap();
        assert_eq!(sealed.kernel, pinned.kernel);
        assert_eq!(sealed.rootfs, pinned.rootfs);
        assert_ne!(sealed.toolchain.sha256, pinned.toolchain.sha256);
        for account in ["account-a", "account-b"] {
            prepare(&root, "gen-1", account).unwrap();
            let path = image.join("accounts").join(account).join("toolchain.ext4");
            let file = verify(&path, &sealed.toolchain).unwrap();
            assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o444);
            assert_eq!(
                super::super::super::job::image_copy_exclusive_bytes(&file).unwrap(),
                sealed.toolchain.bytes
            );
            let mounted = Mount::open(&path, &scratch.join("check-mount"), true).unwrap();
            for name in ["registry", "git"] {
                assert!(runner_readable(
                    &mounted.0.join("usr/local/lib/motor/cargo").join(name),
                    12345,
                    true
                ));
            }
            mounted.close().unwrap();
        }
        let shared = image.join("accounts/account-shared");
        directory(&shared).unwrap();
        let file = File::create(shared.join("toolchain.ext4")).unwrap();
        fs::reflink(&File::open(image.join("toolchain.ext4")).unwrap(), &file).unwrap();
        seal(&shared.join("toolchain.ext4")).unwrap();
        assert!(prepare(&root, "gen-1", "account-shared").is_err());
        let linked = image.join("accounts/account-linked");
        directory(&linked).unwrap();
        std::fs::hard_link(
            image.join("accounts/account-a/toolchain.ext4"),
            linked.join("toolchain.ext4"),
        )
        .unwrap();
        assert!(prepare(&root, "gen-1", "account-linked").is_err());
        // Publication is idempotent, but an identity cannot be overwritten.
        publish(&staging, &root, "gen-1", provision).unwrap();
        let mut changed = pinned;
        changed.kernel.sha256 = "b".repeat(64);
        std::fs::write(
            staging.join("gen-1/manifest.json"),
            serde_json::to_vec(&changed).unwrap(),
        )
        .unwrap();
        assert!(publish(&staging, &root, "gen-1", provision).is_err());
        assert_eq!(manifest(&image).unwrap(), sealed);
    }

    #[test]
    fn isolated_publication_refuses_every_artifact_hash_mismatch_without_visible_generation() {
        for name in ["kernel", "rootfs.ext4", "toolchain.ext4"] {
            let scratch = root_scratch("motor-image-pin-mismatch");
            let (staging, root, _) = stage(scratch.path());
            let path = staging.join("gen-1").join(name);
            let mut file = OpenOptions::new().write(true).open(path).unwrap();
            file.write_all(b"corrupt").unwrap();
            file.sync_all().unwrap();
            assert!(publish(&staging, &root, "gen-1", provision)
                .unwrap_err()
                .0
                .contains("hash mismatch"));
            assert!(!root.join("gen-1").exists());
        }
    }
}
