// The two volume losses seen in real jobs came while a build was writing to
// the build volume, so a background writer keeps it busy for the whole
// observation: repeated offline Cargo builds of the probe package and 16 MiB
// files created and deleted beside them, for about 118 s of the shell's own
// elapsed-seconds counter. Its failures are ignored; the poll below is what
// reports the volume's state.
//
// The Perl poll times itself with CLOCK_MONOTONIC and samples against that
// clock, so the work done by each poll does not extend the observation window
// or accumulate timing drift.
const WRITER: &str = r#"(
  end=$((SECONDS + 118)); n=0
  while [ "$SECONDS" -lt "$end" ]; do
    cargo build --offline -q
    rm -rf "$CARGO_TARGET_DIR/debug"
    d="$CARGO_TARGET_DIR/io-$((n % 8))"
    mkdir -p "$d" && /bin/dd if=/dev/zero of="$d/blob" bs=1048576 count=16
    rm -rf "$d"
    n=$((n + 1))
  done
) > /dev/null 2>&1 &
writer=$!
"#;

const POLL: &str = r#"/usr/bin/perl - <<'MOTOR_GRAPHICS_POLL' || poll_status=$?
use strict;
use warnings;
use POSIX qw(WNOHANG);
use Time::HiRes qw(clock_gettime CLOCK_MONOTONIC sleep);

$| = 1;
my $start = clock_gettime(CLOCK_MONOTONIC);
sub elapsed_ms { return int(1000 * (clock_gettime(CLOCK_MONOTONIC) - $start)); }

my $interval_ms = 100;
my $neighbour = $ENV{MOTOR_PROBE_NEIGHBOUR};
my $duration_ms = $neighbour ? undef : 120_000;
my ($worker, $last_heartbeat);
my ($previous, %seen);
for (my $sample_ms = 0; ; $sample_ms += $interval_ms) {
    # Skip missed intervals if the guest is busy, rather than sampling in bursts.
    my $now = elapsed_ms();
    if ($now > $sample_ms) {
        $sample_ms = int($now / $interval_ms) * $interval_ms;
    }
    $sample_ms = $duration_ms if defined($duration_ms) && $sample_ms > $duration_ms;
    my $wait = $start + $sample_ms / 1000 - clock_gettime(CLOCK_MONOTONIC);
    sleep($wait) if $wait > 0;

    # As in the reuse probe, target and CARGO_TARGET_DIR must reach the same
    # inode on a different device than the checkout. Comparing with the parent
    # also rules out the directory exposed on the guest root disk after unmount.
    my ($checkout_dev) = stat('.');
    my ($parent_dev) = stat('/private/var/motor');
    my ($target_dev, $target_ino) = stat('target');
    my ($mount_dev, $mount_ino) = stat($ENV{CARGO_TARGET_DIR} || '/nonexistent');
    my $state = defined($checkout_dev) && defined($parent_dev) && defined($target_dev) && defined($mount_dev)
        && $target_dev == $mount_dev && $target_ino == $mount_ino && $target_dev != $checkout_dev
        && $mount_dev != $parent_dev
        ? 'volume' : 'absent';
    if (!defined($previous) || $state ne $previous) {
        printf "graphics-probe: %d mount=%s\n", elapsed_ms(), $state;
        $previous = $state;
    }

    if ($neighbour) {
        # Do not start a build on the guest root disk. On loss, exiting lets
        # the agent stop the worker and report its own mount watch.
        if ($state eq 'absent') {
            die "neighbour: build volume is absent at startup\n" unless defined($worker);
            last;
        }
        if (!defined($worker)) {
            $worker = fork();
            die "neighbour: fork: $!\n" unless defined($worker);
            if ($worker == 0) {
                # `--release` keeps the clean below the volume root, where
                # Spotlight writes a root-owned .Spotlight-V100 that the job
                # account can't remove.
                my $build = <<'MOTOR_NEIGHBOUR_BUILD';
while :; do
  cargo build --release --locked --offline -p motor-runner || exit $?
  cargo clean --locked --offline --release || exit $?
done
MOTOR_NEIGHBOUR_BUILD
                exec '/bin/bash', '-c', $build or die "neighbour: exec bash: $!\n";
            }
            printf "graphics-probe: %d build=started\n", elapsed_ms();
            $last_heartbeat = $sample_ms;
        } elsif (waitpid($worker, WNOHANG) != 0) {
            die "neighbour: Cargo worker ended (wait status $?)\n";
        } elsif ($sample_ms - $last_heartbeat >= 30_000) {
            # A single compiler invocation can outlast the idle read timeout.
            printf "graphics-probe: %d build=running\n", elapsed_ms();
            $last_heartbeat = $sample_ms;
        }
    }

    if (!$seen{WindowServer} || !$seen{loginwindow}) {
        # The full WindowServer executable path can exceed ps's default width.
        open(my $ps, '-|', '/bin/ps', '-axww', '-o', 'pid=', '-o', 'comm=') or die "ps: $!\n";
        while (<$ps>) {
            if (m{^\s*(\d+)\s+(?:.*/)?(WindowServer|loginwindow)\s*$} && !$seen{$2}) {
                $seen{$2} = 1;
                printf "graphics-probe: %d %s pid=%s\n", elapsed_ms(), $2, $1;
            }
        }
        close($ps) or die "ps: exit status $?\n";
    }

    last if defined($duration_ms) && $sample_ms == $duration_ms;
}
MOTOR_GRAPHICS_POLL
"#;

const FINISH: &str = r#"kill "$writer" 2>/dev/null
wait "$writer" 2>/dev/null
if [ -e "$CARGO_TARGET_DIR/.Spotlight-V100" ] || [ -L "$CARGO_TARGET_DIR/.Spotlight-V100" ]; then
  printf '%s\n' 'spotlight: present'
else
  printf '%s\n' 'spotlight: absent'
fi
printf '%s\n' 'graphics-log: last 5 minutes, up to 300 lines (including any refusal)'
/usr/bin/log show --last 5m --style compact --predicate 'process IN {"diskarbitrationd", "loginwindow", "WindowServer"} OR eventMessage CONTAINS[c] "unmount" OR eventMessage CONTAINS[c] "eject" OR eventMessage CONTAINS[c] "dissent" OR eventMessage CONTAINS[c] "mount"' 2>&1 | /usr/bin/tail -n 300 || true
exit "$poll_status"
"#;

pub(super) fn command() -> String {
    format!("{WRITER}poll_status=0\n{POLL}{FINISH}")
}

pub(super) fn neighbour_command() -> String {
    format!("poll_status=0\nMOTOR_PROBE_NEIGHBOUR=1 {POLL}exit \"$poll_status\"\n")
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Summary {
    mount_ms: Option<u64>,
    windowserver_ms: Option<u64>,
    loginwindow_ms: Option<u64>,
    lost_ms: Option<u64>,
    watch_loss_ms: Option<u64>,
    spotlight: Option<&'static str>,
}

impl Summary {
    pub(super) fn parse(stdout: &str) -> Self {
        let mut summary = Self::default();
        for line in stdout.lines() {
            match line {
                "spotlight: present" => summary.spotlight = Some("present"),
                "spotlight: absent" => summary.spotlight = Some("absent"),
                _ => {
                    summary.observe(line);
                }
            }
        }
        summary
    }

    /// Returns true when the neighbour has launched its Cargo worker.
    pub(super) fn observe(&mut self, line: &str) -> bool {
        let Some((ms, event)) = line
            .strip_prefix("graphics-probe: ")
            .and_then(|line| line.split_once(' '))
        else {
            return false;
        };
        let Ok(ms) = ms.parse() else { return false };
        match event {
            "mount=volume" => self.mount_ms.get_or_insert(ms),
            "mount=absent" if self.mount_ms.is_some() => self.lost_ms.get_or_insert(ms),
            "build=started" if self.mount_ms.is_some() => return true,
            _ if event.starts_with("WindowServer pid=") => self.windowserver_ms.get_or_insert(ms),
            _ if event.starts_with("loginwindow pid=") => self.loginwindow_ms.get_or_insert(ms),
            _ => return false,
        };
        false
    }

    /// The agent can detect loss before the command takes its first sample.
    pub(super) fn with_watch(mut self, stderr: &str) -> Self {
        self.watch_loss_ms = stderr.lines().find_map(|line| {
            let line = line.strip_prefix(
                "motor: build-volume diagnostic watch: target stopped naming the build volume root at look ",
            )?;
            let (_, after_look) = line.split_once("), ")?;
            let (ms, _) = after_look.split_once(" ms after mounting,")?;
            ms.parse().ok()
        });
        self
    }

    pub(super) fn lost(&self) -> bool {
        self.lost_ms.is_some() || self.watch_loss_ms.is_some()
    }

    pub(super) fn neighbour_line(&self, complete: bool) -> String {
        format!("RESULT neighbour: {}", self.line(complete))
    }

    pub(super) fn graphics_line(&self, complete: bool) -> String {
        format!(
            "{} spotlight={}",
            self.line(complete),
            self.spotlight.unwrap_or("not-seen"),
        )
    }

    fn line(&self, complete: bool) -> String {
        let first_seen =
            |ms: Option<u64>| ms.map_or_else(|| "not-seen".into(), |ms| ms.to_string());
        let loss = match (self.lost_ms, self.watch_loss_ms) {
            (Some(ms), _) => format!("yes volume_lost_at_ms={ms}"),
            (None, Some(ms)) => format!("yes volume_lost_since_mount_ms={ms}"),
            (None, None) if complete && self.mount_ms.is_some() => "no".into(),
            (None, None) => "not-observed".into(),
        };
        format!(
            "mount_first_seen_ms={} WindowServer_first_seen_ms={} loginwindow_first_seen_ms={} volume_lost={loss} observation={}",
            first_seen(self.mount_ms),
            first_seen(self.windowserver_ms),
            first_seen(self.loginwindow_ms),
            if complete { "complete" } else { "failed" },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::neighbour::{Event, OutputWatch};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    #[test]
    fn graphics_command_polls_mount_and_processes_then_shows_bounded_logs() {
        let command = command();
        for expected in [
            "cargo build --offline -q",
            "of=\"$d/blob\" bs=1048576 count=16",
            "writer=$!",
            "kill \"$writer\"",
            "$CARGO_TARGET_DIR/.Spotlight-V100",
            "'spotlight: present'",
            "'spotlight: absent'",
            "CLOCK_MONOTONIC",
            "my $interval_ms = 100;",
            "my $duration_ms = $neighbour ? undef : 120_000;",
            "sleep($wait) if $wait > 0;",
            "last if defined($duration_ms) && $sample_ms == $duration_ms;",
            "stat('target')",
            "stat($ENV{CARGO_TARGET_DIR}",
            "$target_ino == $mount_ino",
            "$mount_dev != $parent_dev",
            "if (!defined($previous) || $state ne $previous)",
            "'/bin/ps', '-axww', '-o', 'pid=', '-o', 'comm='",
            "(WindowServer|loginwindow)",
            "&& !$seen{$2}",
            "log show --last 5m --style compact --predicate",
            r#"process IN {"diskarbitrationd", "loginwindow", "WindowServer"}"#,
            "2>&1 | /usr/bin/tail -n 300 || true",
        ] {
            assert!(command.contains(expected), "missing {expected}");
        }
        for word in ["unmount", "eject", "dissent", "mount"] {
            assert!(command.contains(&format!("eventMessage CONTAINS[c] \"{word}\"")));
        }
        assert!(
            command.find("wait \"$writer\"").unwrap()
                < command.find("'spotlight: present'").unwrap()
        );
    }

    #[test]
    fn graphics_summary_reports_first_mount_processes_and_loss_even_after_remount() {
        let summary = Summary::parse(
            "graphics-probe: bad mount=volume\n\
             graphics-probe: 0 mount=absent\n\
             graphics-probe: 104 mount=volume\n\
             graphics-probe: 215 WindowServer pid=81\n\
             graphics-probe: 302 loginwindow pid=95\n\
             graphics-probe: 2407 mount=absent\n\
             graphics-probe: 2910 mount=volume\n\
             graphics-probe: 3100 WindowServer pid=108\n\
             graphics-probe: 3200 loginwindow pid=109\n\
             graphics-probe: 7001 mount=absent\n\
             log: log show failed: access denied\n",
        );
        assert_eq!(
            summary.line(true),
            "mount_first_seen_ms=104 WindowServer_first_seen_ms=215 loginwindow_first_seen_ms=302 \
             volume_lost=yes volume_lost_at_ms=2407 observation=complete"
        );
    }

    #[test]
    fn graphics_summary_distinguishes_retention_from_inconclusive_observations() {
        let absent = Summary::parse("graphics-probe: 0 mount=absent\n");
        assert_eq!(
            absent.line(true),
            "mount_first_seen_ms=not-seen WindowServer_first_seen_ms=not-seen \
             loginwindow_first_seen_ms=not-seen volume_lost=not-observed observation=complete"
        );
        let mounted = Summary::parse("graphics-probe: 0 mount=volume\n");
        assert!(
            mounted
                .line(true)
                .contains("volume_lost=no observation=complete")
        );
        assert!(
            mounted
                .line(false)
                .contains("volume_lost=not-observed observation=failed")
        );
    }

    #[test]
    fn graphics_result_reports_spotlight_presence_absence_or_no_sample() {
        for (sample, expected) in [
            ("spotlight: present\n", "present"),
            ("spotlight: absent\n", "absent"),
            (
                "spotlight: unavailable\nlog: spotlight: present\n",
                "not-seen",
            ),
        ] {
            let summary = Summary::parse(&format!("graphics-probe: 0 mount=volume\n{sample}"));
            assert!(
                summary
                    .graphics_line(true)
                    .ends_with(&format!(" spotlight={expected}"))
            );
        }
    }

    #[test]
    fn neighbour_result_reports_first_loss_even_when_the_run_failed() {
        let summary = Summary::parse(
            "graphics-probe: 0 mount=volume\n\
             graphics-probe: 8 build=started\n\
             graphics-probe: 31 WindowServer pid=123\n\
             graphics-probe: 912 mount=absent\n\
             graphics-probe: 990 mount=volume\n\
             graphics-probe: 1022 mount=absent\n",
        );
        assert_eq!(
            summary.neighbour_line(false),
            "RESULT neighbour: mount_first_seen_ms=0 WindowServer_first_seen_ms=31 \
             loginwindow_first_seen_ms=not-seen volume_lost=yes volume_lost_at_ms=912 observation=failed"
        );
    }

    #[test]
    fn neighbour_result_reports_agent_loss_before_first_command_sample() {
        let summary = Summary::parse("graphics-probe: 0 mount=absent\n").with_watch(
            "motor: build-volume diagnostic watch: target stopped naming the build volume root at look 4 \
             (one every 250 ms), 747 ms after mounting, before the command started: \
             target missing; last good look 498 ms after mounting: target mounted\n",
        );
        assert!(summary.lost());
        assert_eq!(
            summary.neighbour_line(false),
            "RESULT neighbour: mount_first_seen_ms=not-seen WindowServer_first_seen_ms=not-seen \
             loginwindow_first_seen_ms=not-seen volume_lost=yes volume_lost_since_mount_ms=747 observation=failed"
        );

        let retained = Summary::parse("graphics-probe: 0 mount=volume\n")
            .with_watch("motor: build-volume diagnostic watch: target was not watched: the watch thread could not start\n");
        assert!(!retained.lost());
        assert!(
            retained
                .neighbour_line(true)
                .ends_with("volume_lost=no observation=complete")
        );
    }

    #[test]
    fn neighbour_watch_waits_for_complete_readiness_and_loss_lines() {
        let (session, _peer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut watch = OutputWatch::default();
        let mut stdout = "graphics-probe: 0 mount=volume\ngraphics-probe: 5 build=star".to_owned();
        watch.observe(&stdout, &session, &tx).unwrap();
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

        stdout.push_str("ted\n");
        watch.observe(&stdout, &session, &tx).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Event::Ready(_))));

        stdout.push_str("graphics-probe: 11 mount=absent");
        watch.observe(&stdout, &session, &tx).unwrap();
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        stdout.push('\n');
        watch.observe(&stdout, &session, &tx).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Event::Lost)));
    }
}
