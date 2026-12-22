use super::*;
use cortexkit_test_support::ScratchDir;
use motor_protocol::{read_frame_async, write_frame_async, Frame, Uuid};
use std::{fs, time::Duration};
use tokio::net::{UnixListener, UnixStream};

struct SocketRoot(PathBuf);

impl Drop for SocketRoot {
    fn drop(&mut self) {
        fs::remove_file(&self.0).unwrap();
    }
}

async fn start_drain() -> (
    ScratchDir,
    SocketRoot,
    UnixStream,
    tokio::task::JoinHandle<io::Result<()>>,
) {
    let scratch = ScratchDir::new("drain-cli");
    // Use a short alias under the shared scratch root to fit macOS's socket path limit.
    let id = Uuid::now_v7().simple().to_string();
    let alias = scratch
        .path()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!("d{}", &id[26..]));
    std::os::unix::fs::symlink(scratch.path(), &alias).unwrap();
    let root = SocketRoot(alias);
    fs::create_dir(root.0.join("p")).unwrap();
    let listener = UnixListener::bind(root.0.join("p/runner.sock")).unwrap();
    let cli = tokio::spawn(run([
        "drain",
        "--instance",
        "p",
        "--state-root",
        root.0.to_str().unwrap(),
        "--drain-timeout-s",
        "2",
        "--exit-after-drain",
        "false",
    ]
    .map(str::to_owned)
    .into()));

    let (mut peer, _) = listener.accept().await.unwrap();
    let hello = read_frame_async(&mut peer).await.unwrap().unwrap();
    assert!(matches!(hello, Frame::Hello { .. }));
    write_frame_async(&mut peer, &hello).await.unwrap();
    assert_eq!(
        read_frame_async(&mut peer).await.unwrap(),
        Some(Frame::Drain {
            deadline_s: 2,
            exit_after: false
        })
    );
    (scratch, root, peer, cli)
}

#[tokio::test]
async fn drain_transport_times_out_even_if_the_socket_stays_open() {
    let (_scratch, _root, mut peer, cli) = start_drain().await;
    tokio::time::pause();
    write_frame_async(
        &mut peer,
        &Frame::Heartbeat {
            queue_wait_ms: None,
            queue_status: None,
            setup: None,
        },
    )
    .await
    .unwrap();
    tokio::time::advance(Duration::from_secs(22)).await;

    let error = tokio::time::timeout(Duration::from_secs(1), cli)
        .await
        .expect("CLI must not wait for the server to close the socket")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.to_string(), "drain transport deadline exceeded");
    assert_eq!(read_frame_async(&mut peer).await.unwrap(), None);
}

#[tokio::test]
async fn drain_transport_reports_disconnect_after_negotiation() {
    let (_scratch, _root, peer, cli) = start_drain().await;
    drop(peer);
    let error = tokio::time::timeout(Duration::from_secs(2), cli)
        .await
        .expect("CLI must not wait for the drain deadline after EOF")
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "runner closed before acknowledging drain"
    );
}
