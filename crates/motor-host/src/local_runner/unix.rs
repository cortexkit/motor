use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::os::unix::{fs::MetadataExt, net::UnixStream};
use std::path::{Component, Path};
use std::time::Duration;

fn directory_owner(path: &Path) -> Result<u32> {
    ensure!(
        path.is_absolute()
            && path.file_name().is_some()
            && !path.components().any(|c| c == Component::ParentDir),
        "local runner channel must be an absolute path without parent components"
    );
    let directory = path.parent().context("missing local runner directory")?;
    // The operator owns the ancestors; only the runner may write the leaf
    // directory. Without these restrictions an unrelated user could replace
    // the directory and establish a new, attacker-chosen expected UID.
    for ancestor in directory.ancestors().skip(1) {
        let metadata = std::fs::symlink_metadata(ancestor)?;
        ensure!(
            metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
            "untrusted local runner directory ancestor: {}",
            ancestor.display()
        );
    }
    let metadata = std::fs::symlink_metadata(directory)?;
    ensure!(
        metadata.is_dir() && metadata.mode() & 0o022 == 0,
        "local runner directory must not be a symlink or writable by group or others"
    );
    Ok(metadata.uid())
}

async fn authenticated(path: &Path) -> Result<tokio::net::UnixStream> {
    let uid = directory_owner(path)?;
    let stream = tokio::net::UnixStream::connect(path).await?;
    verify_peer(&stream, uid)?;
    Ok(stream)
}

fn verify_peer(stream: &tokio::net::UnixStream, uid: u32) -> Result<()> {
    // Tokio uses getpeereid on macOS and SO_PEERCRED on Linux. Missing
    // credentials must close the stream just as a mismatched UID would.
    let peer = stream
        .peer_cred()
        .context("local runner server credentials")?;
    ensure!(
        peer.uid() == uid,
        "local runner server uid does not match directory owner"
    );
    Ok(())
}

fn with_deadline<T>(future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), future)
                .await
                .context("local runner channel timed out")?
        })
}

pub(super) fn connect(path: &Path) -> Result<UnixStream> {
    let stream = with_deadline(async { Ok(authenticated(path).await?.into_std()?) })?;
    stream.set_nonblocking(false)?;
    Ok(stream)
}

pub(super) fn status(path: &Path, request: &Value) -> Result<Value> {
    with_deadline(async {
        let mut socket = authenticated(path).await?;
        crate::server::write_frame(&mut socket, request).await?;
        crate::server::read_frame(&mut socket).await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{LocalPlatform, LocalRunnerSettings},
        helper::Control,
        local_runner::LocalRunner,
    };
    use serde_json::json;
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    #[test]
    fn no_channel_connects_through_an_untrusted_ancestor() {
        let scratch = tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap();
        let parent = scratch.path().join("writable");
        let directory = parent.join("runner");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let settings = LocalRunnerSettings {
            platform: LocalPlatform::native().unwrap(),
            accounts: vec!["acct:01ARZ3NDEKTSV4RRFFQ69G5FAV".into()],
            job_channel: directory.join("j"),
            event_channel: directory.join("e"),
            admin_channel: directory.join("a"),
        };
        let listeners: Vec<_> = [
            &settings.job_channel,
            &settings.event_channel,
            &settings.admin_channel,
        ]
        .into_iter()
        .map(|path| UnixListener::bind(path).unwrap())
        .collect();
        let runner = LocalRunner::new(&settings);
        for error in [
            runner.relay("", 52).unwrap_err(),
            runner.relay("", 53).unwrap_err(),
            runner.admin("", &json!({"op":"status"})).unwrap_err(),
            runner.admin("", &json!({"op":"cancel"})).unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains("untrusted local runner directory ancestor"),
                "{error:#}"
            );
        }
        for listener in listeners {
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[tokio::test]
    async fn a_server_with_a_different_uid_gets_no_frame() {
        use tokio::io::AsyncReadExt;
        let (client, mut server) = tokio::net::UnixStream::pair().unwrap();
        let owner = client.peer_cred().unwrap().uid();
        assert!(verify_peer(&client, owner).is_ok());
        let error = verify_peer(&client, owner ^ 1).unwrap_err();
        assert!(error.to_string().contains("does not match directory owner"));
        drop(client);
        assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
    }
}
