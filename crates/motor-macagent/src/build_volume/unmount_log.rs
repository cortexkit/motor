use std::collections::VecDeque;
use std::io;
use std::process::Stdio;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::Instant;

const PREFIX: &str = "motor: build-volume unmount log: ";
const MAX_LINES: usize = 40;
// The prefix counts toward the limit; the newline only separates lines.
const MAX_LINE_BYTES: usize = 300;

#[cfg(target_os = "macos")]
pub(super) fn capture_on_fault() -> impl FnOnce() -> Query {
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
    const PREDICATE: &str = r#"(process == "kernel" AND eventMessage CONTAINS "MotorBuild") OR process == "diskarbitrationd""#;
    let agent = tokio::runtime::Handle::current();
    move || {
        let deadline = Instant::now() + LIMIT;
        let mut command = Command::new("/usr/bin/log");
        command.args([
            "show",
            "--last",
            "3m",
            "--style",
            "compact",
            "--predicate",
            PREDICATE,
        ]);
        agent.spawn(run(command, deadline))
    }
}

pub(crate) type Query = tokio::task::JoinHandle<io::Result<String>>;

/// Drain stdout while the child runs, retaining only the newest bounded lines.
/// Own the child outside the timed future so errors and timeouts reap it.
async fn run(mut command: Command, deadline: Instant) -> io::Result<String> {
    let timed_out = || io::Error::new(io::ErrorKind::TimedOut, "log show timed out");
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    let mut child = command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let captured = tokio::time::timeout_at(deadline, async {
        let mut tail = Tail::default();
        let mut bytes = [0; 8192];
        loop {
            let count = stdout.read(&mut bytes).await?;
            if count == 0 {
                break;
            }
            tail.push(&bytes[..count]);
        }
        Ok::<_, io::Error>((child.wait().await?, tail))
    })
    .await;
    let error = match captured {
        Ok(Ok((status, tail))) if status.success() => return Ok(tail.finish()),
        Ok(Ok((status, _))) => return Err(io::Error::other(status.to_string())),
        Ok(Err(error)) => error,
        Err(_) => timed_out(),
    };
    drop(stdout);
    let _ = child.start_kill();
    let _ = child.wait().await;
    Err(error)
}

#[derive(Default)]
struct Tail {
    lines: VecDeque<String>,
    partial: Vec<u8>,
}

impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        for segment in bytes.split_inclusive(|&byte| byte == b'\n') {
            let (segment, complete) = match segment.strip_suffix(b"\n") {
                Some(line) => (line, true),
                None => (segment, false),
            };
            let count = segment.len().min(MAX_LINE_BYTES - self.partial.len());
            self.partial.extend_from_slice(&segment[..count]);
            if complete {
                self.finish_line();
            }
        }
    }

    fn finish_line(&mut self) {
        if self.lines.len() == MAX_LINES {
            self.lines.pop_front();
        }
        let line = String::from_utf8_lossy(&self.partial);
        self.lines.push_back(prefixed(line.trim_end_matches('\r')));
        self.partial.clear();
    }

    fn finish(mut self) -> String {
        if !self.partial.is_empty() {
            self.finish_line();
        }
        self.lines.into_iter().collect()
    }
}

fn prefixed(detail: &str) -> String {
    let mut line = format!("{PREFIX}{}", detail.replace(['\r', '\n'], " "));
    let mut end = line.len().min(MAX_LINE_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line.truncate(end);
    line.push('\n');
    line
}

pub(crate) fn report_lines(result: io::Result<String>) -> String {
    match result {
        // Say so, rather than print nothing: an empty log is evidence too.
        Ok(lines) if lines.is_empty() => {
            prefixed("no matching lines in the guest log's last 3 minutes")
        }
        Ok(lines) => lines,
        Err(error) => prefixed(&format!("unavailable ({error})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn unmount_log_keeps_only_the_latest_bounded_lines() {
        let mut command = Command::new("/bin/bash");
        command
            .env("MOTOR_LOG_TEST", "should not be inherited")
            .args([
                "-c",
                r#"test -z "${MOTOR_LOG_TEST+x}" || exit 9
               for ((i=0; i<44; i++)); do printf 'line-%02d %s\n' "$i" "$1"; done
               printf 'last line without a newline'"#,
                "log",
                &"é".repeat(4500),
            ]);
        let output = run(command, Instant::now() + Duration::from_secs(10))
            .await
            .unwrap();
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 40);
        for (number, line) in (5..44).zip(&lines) {
            assert!(line.starts_with(&format!("{PREFIX}line-{number:02} é")));
            assert!((299..=300).contains(&line.len()), "{} bytes", line.len());
        }
        assert_eq!(
            lines[39],
            "motor: build-volume unmount log: last line without a newline"
        );
    }

    #[tokio::test]
    async fn unmount_log_timeout_reports_one_unavailable_line() {
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let output = report_lines(run(command, Instant::now() + Duration::from_millis(100)).await);
        assert_eq!(
            output,
            "motor: build-volume unmount log: unavailable (log show timed out)\n"
        );
    }

    #[tokio::test]
    async fn unmount_log_command_failure_reports_one_unavailable_line() {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut failing = Command::new("/bin/bash");
        failing.args(["-c", "printf 'partial stdout\\n'; exit 7"]);
        assert_eq!(
            report_lines(run(failing, deadline).await),
            "motor: build-volume unmount log: unavailable (exit status: 7)\n"
        );

        let missing = Command::new("/dev/null/missing-log-command");
        let output = report_lines(run(missing, deadline).await);
        assert!(output.starts_with("motor: build-volume unmount log: unavailable ("));
        assert_eq!(output.lines().count(), 1);
    }

    #[test]
    fn empty_unmount_log_says_so() {
        assert_eq!(
            report_lines(Ok(String::new())),
            "motor: build-volume unmount log: no matching lines in the guest log's last 3 minutes\n"
        );
    }
}
