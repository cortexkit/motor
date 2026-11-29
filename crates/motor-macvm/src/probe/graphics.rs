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
pub(super) const COMMAND: &str = r#"(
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
poll_status=0
/usr/bin/perl - <<'MOTOR_GRAPHICS_POLL' || poll_status=$?
use strict;
use warnings;
use Time::HiRes qw(clock_gettime CLOCK_MONOTONIC sleep);

$| = 1;
my $start = clock_gettime(CLOCK_MONOTONIC);
sub elapsed_ms { return int(1000 * (clock_gettime(CLOCK_MONOTONIC) - $start)); }

my $interval_ms = 100;
my $duration_ms = 120_000;
my ($previous, %seen);
for (my $sample_ms = 0; ; $sample_ms += $interval_ms) {
    # Skip missed intervals if the guest is busy, rather than sampling in bursts.
    my $now = elapsed_ms();
    if ($now > $sample_ms) {
        $sample_ms = int($now / $interval_ms) * $interval_ms;
    }
    $sample_ms = $duration_ms if $sample_ms > $duration_ms;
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

    last if $sample_ms == $duration_ms;
}
MOTOR_GRAPHICS_POLL
kill "$writer" 2>/dev/null
wait "$writer" 2>/dev/null
printf '%s\n' 'graphics-log: last 5 minutes, up to 300 lines (including any refusal)'
/usr/bin/log show --last 5m --style compact --predicate 'process IN {"diskarbitrationd", "loginwindow", "WindowServer"} OR eventMessage CONTAINS[c] "unmount" OR eventMessage CONTAINS[c] "eject" OR eventMessage CONTAINS[c] "dissent" OR eventMessage CONTAINS[c] "mount"' 2>&1 | /usr/bin/tail -n 300 || true
exit "$poll_status"
"#;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Summary {
    mount_ms: Option<u64>,
    windowserver_ms: Option<u64>,
    loginwindow_ms: Option<u64>,
    lost_ms: Option<u64>,
}

impl Summary {
    pub(super) fn parse(stdout: &str) -> Self {
        let mut summary = Self::default();
        for line in stdout.lines() {
            let Some((ms, event)) = line
                .strip_prefix("graphics-probe: ")
                .and_then(|line| line.split_once(' '))
            else {
                continue;
            };
            let Ok(ms) = ms.parse() else { continue };
            match event {
                "mount=volume" => summary.mount_ms.get_or_insert(ms),
                "mount=absent" if summary.mount_ms.is_some() => summary.lost_ms.get_or_insert(ms),
                _ if event.starts_with("WindowServer pid=") => {
                    summary.windowserver_ms.get_or_insert(ms)
                }
                _ if event.starts_with("loginwindow pid=") => {
                    summary.loginwindow_ms.get_or_insert(ms)
                }
                _ => continue,
            };
        }
        summary
    }

    pub(super) fn line(&self, complete: bool) -> String {
        let first_seen =
            |ms: Option<u64>| ms.map_or_else(|| "not-seen".into(), |ms| ms.to_string());
        let loss = match self.lost_ms {
            Some(ms) => format!("yes volume_lost_at_ms={ms}"),
            None if complete && self.mount_ms.is_some() => "no".into(),
            None => "not-observed".into(),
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

    #[test]
    fn graphics_command_polls_mount_and_processes_then_shows_bounded_logs() {
        for expected in [
            "cargo build --offline -q",
            "of=\"$d/blob\" bs=1048576 count=16",
            "writer=$!",
            "kill \"$writer\"",
            "CLOCK_MONOTONIC",
            "my $interval_ms = 100;",
            "my $duration_ms = 120_000;",
            "sleep($wait) if $wait > 0;",
            "last if $sample_ms == $duration_ms;",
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
            assert!(COMMAND.contains(expected), "missing {expected}");
        }
        for word in ["unmount", "eject", "dissent", "mount"] {
            assert!(COMMAND.contains(&format!("eventMessage CONTAINS[c] \"{word}\"")));
        }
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
}
