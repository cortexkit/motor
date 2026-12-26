use super::*;

async fn connect_tip(socket: &Path, capable: bool) -> UnixStream {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    let hello = if capable {
        Frame::Hello {
            return_paths: false,
            return_chunked_max_bytes: None,
            job_vm_memory_mib: None,
            return_chunked: false,
            queue_move: false,
            sibling_paths: false,
            dependency_deltas: false,
            protocol_version: PROTOCOL_VERSION,
            started: true,
            default_branch_tip: true,
            gate_jobs: false,
            platforms: Vec::new(),
        }
    } else {
        serde_json::from_str(r#"{"type":"hello","protocol_version":1,"started":true}"#).unwrap()
    };
    write_frame_async(&mut stream, &hello).await.unwrap();
    let mut expected = hello;
    if let Frame::Hello {
        return_paths,
        return_chunked,
        dependency_deltas,
        default_branch_tip,
        ..
    } = &mut expected
    {
        // Whatever the caller offers, no runner asks for the tip.
        *default_branch_tip = false;
        *return_paths = true;
        *return_chunked = true;
        *dependency_deltas = true;
    }
    assert_eq!(read_next(&mut stream).await, expected);
    stream
}

async fn request_over_wire(
    socket: &Path,
    run: &Run,
    bytes: &[Vec<u8>],
    capable: bool,
    prepare: bool,
) {
    let mut stream = connect_tip(socket, capable).await;
    if prepare {
        let mut request = prepare_for(run);
        request.bundles = run.bundles.clone();
        write_frame_async(&mut stream, &Frame::Prepare(request.clone()))
            .await
            .unwrap();
        assert_eq!(
            read_next(&mut stream).await,
            Frame::PrepareAccepted {
                transfer_id: request.transfer_id,
            }
        );
        chunks(&mut stream, bytes).await;
        assert_eq!(
            read_next(&mut stream).await,
            Frame::Prepared {
                transfer_id: request.transfer_id,
            }
        );
    } else {
        write_frame_async(&mut stream, &Frame::Run(run.clone()))
            .await
            .unwrap();
        assert!(matches!(read_next(&mut stream).await, Frame::Accepted(_)));
        chunks(&mut stream, bytes).await;
        assert_eq!(
            wire_terminal(&mut stream).await.outcome,
            Outcome::Exit { code: 0 }
        );
        assert_eq!(
            fs::read_to_string(Path::new(&run.workspace_key).join("marker")).unwrap(),
            "ran"
        );
    }
}

/// An older client still uploads its default branch with a job. The runner
/// keeps the commit as mirror history and builds nothing from it.
#[tokio::test]
async fn an_uploaded_tip_is_history_and_queues_no_build() {
    for capable in [false, true] {
        for prepare in [false, true] {
            let f = Fixture::new();
            let runner = Runner::open(f.config()).unwrap();
            let (socket, server) = listener(&f, &runner);
            let (run, bytes) = f.run("printf ran > marker");
            request_over_wire(&socket, &run, &bytes, capable, prepare).await;
            assert_eq!(
                git(
                    &runner.core.trees.mirror(&f.root),
                    &["for-each-ref", "--format=%(objectname)", "refs/tips"]
                ),
                run.integration_tip
            );
            runner.tick().unwrap();
            assert_eq!(
                runner.core.inner.lock().unwrap().jobs.len(),
                usize::from(!prepare)
            );
            server.abort();
        }
    }
}

#[tokio::test]
async fn an_empty_tip_skips_verification_and_pinning() {
    for prepare in [false, true] {
        let f = Fixture::new();
        let runner = Runner::open(f.config()).unwrap();
        let (socket, server) = listener(&f, &runner);
        let (mut run, bytes) = f.run("printf ran > marker");
        run.integration_tip.clear();
        request_over_wire(&socket, &run, &bytes, true, prepare).await;
        let mirror = runner.core.trees.mirror(&f.root);
        assert!(git(&mirror, &["for-each-ref", "refs/tips"]).is_empty());
        assert_eq!(
            git(
                &mirror,
                &[
                    "rev-parse",
                    &format!("refs/snapshots/{}", run.snapshot_commit)
                ]
            ),
            run.snapshot_commit,
            "the job snapshot must still be pinned when there is no integration tip"
        );
        runner.maintenance().unwrap();
        assert!(git(&mirror, &["for-each-ref", "refs/tips"]).is_empty());
        server.abort();
    }
}

#[test]
fn hello_never_asks_for_the_default_branch() {
    let f = Fixture::new();
    let mut config = f.config();
    config.tenant_vm = true;
    for per_job in [false, true] {
        config.per_job = per_job;
        let Frame::Hello {
            default_branch_tip, ..
        } = crate::server::runner_hello(&config, true, false)
        else {
            panic!("expected runner hello");
        };
        assert!(!default_branch_tip, "per_job={per_job}");
    }
}
