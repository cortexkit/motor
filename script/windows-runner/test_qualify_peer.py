#!/usr/bin/env python3
"""Source-level checks, not Win32 execution tests, for peer qualification."""
from pathlib import Path
import re
import unittest

HERE = Path(__file__).resolve().parent


class PeerQualificationTests(unittest.TestCase):
    def setUp(self):
        self.control = (HERE / "qualify.ps1").read_text()
        self.helper = (HERE / "qualify-peer.ps1").read_text()

    def test_victim_boot_event_and_margin_precede_attacker_start(self):
        self.assertIn("Id=18601", self.helper)
        self.assertIn("Microsoft-Windows-Hyper-V-Worker-Admin", self.helper)
        self.assertIn("[Guid]::TryParse($node.InnerText, [ref]$actual)", self.helper)
        self.assertIn("$actual -ne $VmId", self.helper)
        self.assertIn("$utc -lt $Since.AddSeconds(-2)", self.helper)
        self.assertIn("$Timeline.boot_observed_ms + 20000", self.helper)
        boot = self.control.index("$boot = Wait-RunnerPeerBoot $victimVm")
        margin = self.control.index("Wait-RunnerQualificationWindow $peerClock $timeline.boot_observed_ms 20000", boot)
        attack = self.control.index("$timeline.attacker_start_ms", margin)
        self.assertLess(boot, margin)
        self.assertLess(margin, attack)
        self.assertLess(attack, self.control.index("'-Job',$attacker)", attack))

    def test_completed_attacker_is_collected_before_only_host_hello(self):
        harvest = self.control.index("-Operation Harvest -Root $Root -Job $attacker")
        proof = self.control.index('ReadAllText("$Root\\evidence\\$attacker-guest\\peer-proof.json")')
        hello = self.control.index("$hello = Receive-RunnerPeerHello")
        self.assertEqual(self.control.count("Receive-RunnerPeerHello"), 1)
        self.assertLess(harvest, proof)
        self.assertLess(proof, hello)
        self.assertLess(hello, self.control.index("-Operation Harvest -Root $Root -Job $victim"))
        self.assertIn("$proof[0].transport_connected -isnot [bool]", self.control)
        self.assertIn("$timeline.attacker_nonce", self.control)

    def test_production_validates_current_peer_evidence_after_settle(self):
        hello = self.control.index("$hello = Receive-RunnerPeerHello")
        settle = self.control.index("$timeline.settled_ms = Wait-RunnerQualificationWindow $peerClock $timeline.hello_ms 60000", hello)
        harvest = self.control.index("-Operation Harvest -Root $Root -Job $victim", settle)
        verify = self.control.index("$timeline.result = Assert-RunnerPeerEvidence $timeline.victim_nonce $victimVm $attackerVm $proof $timeline $nativeLog")
        self.assertLess(hello, settle)
        self.assertLess(settle, harvest)
        self.assertLess(harvest, verify)
        self.assertIn("$Timeline.settled_ms -lt $Timeline.hello_ms + 60000", self.helper)
        self.assertIn("peer-timeline.json", self.control)
        self.assertIn("peer-host-hello.json", self.control)

    def test_single_listener_proof_never_calls_false_a_native_refusal(self):
        self.assertIn("$boots -ne 1 -or $listens -ne 1 -or -not $loopback -or $accepts -ne 1", self.helper)
        self.assertIn("$entries[0].transport_connected -and -not $foreignRefused", self.helper)
        self.assertIn("$Matches[1] -cne 'a42e7cdad03f480c9cc2a4de20abb878'", self.helper)
        self.assertIn("$Timeline.hello_validated -ne $true", self.helper)
        self.assertIn("$Timeline.hello_nonce -cne $Nonce", self.helper)
        self.assertIn("cross-vm-attempt-did-not-consume-single-listener", self.helper)
        self.assertNotIn("PASS native-loopback-refused native-foreign-vm-refused", self.control)

    def test_hello_probe_pins_actual_wire_contract_and_sends_nothing(self):
        protocol = (HERE.parents[1] / "crates/motor-winagent/src/lib.rs").read_text()
        transport = (HERE.parents[1] / "crates/motor-winagent/src/transport.rs").read_text()
        version = re.search(r"PROTOCOL_VERSION: u32 = (\d+)", protocol)
        service = re.search(r'HVSOCK_SERVICE_ID: &str = "([^"]+)"', transport)
        assert version is not None and service is not None
        self.assertIn(f"$hello.version -ne {version.group(1)}", self.helper)
        self.assertIn(service.group(1), self.helper)
        self.assertIn("'kind,nonce,version'", self.helper)
        self.assertIn("$hello.nonce -cne $Nonce", self.helper)
        self.assertIn("[long]$Bytes[0] * 16777216", self.helper)
        self.assertIn("socket(34, 1, 1)", self.helper)
        self.assertIn("setsockopt(handle, 1, 1, ref timeout, 4)", self.helper)
        self.assertNotIn("extern int send(", self.helper)
        self.assertIn("closesocket(handle)", self.helper)
        self.assertIn("Do not retry after an accepted socket", self.helper)

    def test_native_fixtures_exercise_real_peer_validator(self):
        fixtures = (HERE / "test_scripts.ps1").read_text()
        self.assertIn('. "$PSScriptRoot\\qualify-peer.ps1"', fixtures)
        for name in (
            "peer-false-with-final-hello-and-single-parent-accept",
            "peer-host-hello-failure-is-unproven",
            "peer-attacker-before-boot-margin-is-unproven",
            "peer-connected-attacker-needs-native-refusal",
            "peer-requires-native-loopback-refusal",
            "peer-rejects-non-parent-accept",
        ):
            self.assertIn(name, fixtures)
        self.assertIn("Assert-RunnerPeerEvidence $nonce $victimVm $attackerVm", fixtures)
        self.assertIn("Convert-RunnerPeerHello $frame $nonce", fixtures)
        self.assertIn("Initialize-RunnerPeerSocket", fixtures)

    def test_hello_version_matches_the_guest_agent(self):
        # The fixtures run only on a Windows machine, during an installation.
        agent = (HERE.parents[1] / "crates/motor-winagent/src/lib.rs").read_text()
        version = re.search(r"pub const PROTOCOL_VERSION: u32 = (\d+);", agent)[1]
        fixtures = (HERE / "test_scripts.ps1").read_text()
        self.assertIn(f"$hello.version -ne {version} -or", self.helper)
        self.assertIn(f"[int]$Version = {version})", fixtures)

    def test_installer_deploys_peer_qualification_helper(self):
        self.assertIn("'qualify-peer.ps1'", (HERE / "install.ps1").read_text())
        self.assertIn('. "$PSScriptRoot\\qualify-peer.ps1"', self.control)

    def test_boot_event_uses_actual_userdata_and_retains_poll_diagnostics(self):
        self.assertIn("local-name()='UserData'", self.helper)
        self.assertIn("local-name()='VmlEventLog'", self.helper)
        self.assertIn("local-name()='VmId'", self.helper)
        self.assertIn("GetAttribute('SystemTime')", self.helper)
        self.assertNotIn("GetElementsByTagName('Data')", self.helper)
        self.assertIn("while ($clock.Elapsed.TotalSeconds -lt 90)", self.helper)
        self.assertIn("NoMatchingEventsFound*", self.helper)
        self.assertIn("Hyper-V OS-boot event query failed", self.helper)
        self.assertIn(".queries.json", self.helper)
        self.assertIn("candidates=$candidates", self.helper)

    def test_monitor_cleanup_records_intent_and_preserves_primary_failure(self):
        monitor = self.helper.split("function Stop-RunnerPeerMonitor(", 1)[1].split("function Assert-RunnerPeerCleanup(", 1)[0]
        self.assertLess(monitor.index("Save-RunnerPeerJson"), monitor.index("$Monitor.process.Kill()"))
        self.assertIn("Parent monitor disposition:", monitor)
        self.assertIn("$status.terminated = $true", monitor)
        self.assertIn("if (-not $PrimaryError) { $status.failure = $status.reason }", monitor)
        cleanup = self.helper.split("function Assert-RunnerPeerCleanup(", 1)[1]
        self.assertIn("if ($null -ne $PrimaryFailure) { throw $PrimaryFailure }", cleanup)
        self.assertLess(cleanup.index("throw $PrimaryFailure"), cleanup.index("$Failures.Count"))
        self.assertIn("$peerError = $_", self.control)
        self.assertIn("phase=$peerPhase; message=[string]$_", self.control)
        self.assertIn("Assert-RunnerPeerCleanup $peerError ($cleanupErrors.ToArray())", self.control)
        self.assertIn("if (-not $status.terminated) { $canRemove = $false }", self.control)
        self.assertNotIn("Host isolation monitor failed during peer qualification", self.control)

    def test_run_monitor_logs_original_error_before_evidence_and_vm_stop(self):
        run = (HERE / "hyperv.ps1").read_text().split("'Run' {", 1)[1].split("'Harvest' {", 1)[0]
        self.assertLess(run.index("try {"), run.index('$metadata = Get-Content'))
        failure = run.split("$failure = $_", 1)[1]
        self.assertLess(failure.index("[Console]::Error.WriteLine"), failure.index("Evidence $Job 'host-isolation-failed'"))
        self.assertLess(failure.index("[Console]::Error.WriteLine"), failure.index("Stop-VM"))
        self.assertIn("throw $failure", failure)
        self.assertIn("exited normally: VM off, parent unchanged", run)

    def test_run_monitor_tells_an_unanswered_question_from_a_refusal(self):
        script = (HERE / "hyperv.ps1").read_text()
        run = script.split("'Run' {", 1)[1].split("'Harvest' {", 1)[0]
        monitor = run.split("throw $startFailure", 1)[1]
        self.assertEqual(monitor.count("Get-IsolatedJobVM $Job"), 2)
        self.assertNotIn("Assert-Isolated", monitor)
        self.assertNotIn("Owned-VM", monitor)
        sample = monitor.split("Test-SampleDue $state $sampled $now", 1)[1]
        self.assertLess(sample.index("'host-isolation-sample'"), sample.index("Start-Sleep"))
        self.assertEqual(monitor.count("'host-isolation-sample'"), 1)
        questions = script.split("function Get-IsolationRefusal(", 1)[1].split("function Assert-Isolated(", 1)[0]
        asked = [line for line in questions.splitlines() if "(Get-VM" in line]
        self.assertEqual(len(asked), 4)
        for line in asked:
            self.assertIn("-ErrorAction Stop", line)

    def test_start_failure_evidence_uses_only_this_attempt_and_vm(self):
        run = (HERE / "hyperv.ps1").read_text().split("'Run' {", 1)[1].split("'Harvest' {", 1)[0]
        start, monitor = run.split("throw $startFailure", 1)
        self.assertLess(start.index("$startTime = Get-Date"), start.index("Start-VM -VM $vm"))
        self.assertIn("$detail = [string]$startFailure", start)
        self.assertIn("Id = 3122, 3050", start)
        self.assertIn("StartTime = $startTime", start)
        self.assertIn("-MaxEvents 32", start)
        self.assertIn("$eventVm -eq $vm.Id", start)
        self.assertLess(start.index("$eventVm -eq $vm.Id"), start.index('$message = "Hyper-V Worker'))
        self.assertIn("-or $event.Id -eq 3122", start)
        self.assertIn('$detail = "$workerDetail; Start-VM: $detail"', start)
        self.assertIn("Evidence $Job 'start-failed' $detail.Substring", start)
        self.assertNotIn("'start-failed'", monitor)

    def test_native_fixtures_cover_real_boot_shape_and_teardown_reasons(self):
        fixtures = (HERE / "test_scripts.ps1").read_text()
        for name in (
            "peer-boot-uppercase-userdata-guid-matches",
            "peer-boot-different-vm-is-rejected",
            "peer-boot-event-before-start-is-rejected",
            "peer-boot-polls-past-unrelated-event-and-retains-queries",
            "peer-monitor-intentional-kill-retains-reason-with-empty-output",
            "peer-monitor-unexpected-nonzero-has-explicit-reason",
            "peer-monitor-unreaped-preserves-disks",
            "peer-cleanup-preserves-primary-boot-gate-error",
            "peer-run-monitor-catch-retains-original-error-and-writes-reason",
            "peer-settle-production-window-is-anchored-to-recorded-hello",
        ):
            self.assertIn(name, fixtures)
        self.assertIn("Get-RunnerPeerBootMatch $bootXml $victimVm $since", fixtures)
        self.assertIn("Wait-RunnerPeerBoot $victimVm $since $eventPath", fixtures)
        self.assertIn("Stop-RunnerPeerMonitor (New-MonitorFixture", fixtures)

    def test_minimum_windows_use_one_monotonic_deadline(self):
        window = self.helper.split("function Wait-RunnerQualificationWindow(", 1)[1].split("function Assert-RunnerPeerEvidence(", 1)[0]
        self.assertIn("$deadline = $StartedMs + $MinimumMs", window)
        self.assertIn("while ($Clock.ElapsedMilliseconds -lt $deadline)", window)
        self.assertIn("return [long]$Clock.ElapsedMilliseconds", window)
        peer = self.control.split("$peerClock = [Diagnostics.Stopwatch]::StartNew()", 1)[1].split("Assert-RunnerPeerCleanup", 1)[0]
        self.assertNotIn("Start-Sleep -Seconds", peer)
        self.assertIn("Wait-RunnerQualificationWindow $peerClock $timeline.boot_observed_ms 20000", peer)
        self.assertIn("Wait-RunnerQualificationWindow $peerClock $timeline.attacker_boot_observed_ms 60000", peer)
        self.assertNotIn("Parse($Timeline.boot_observed_utc).AddSeconds(20)", self.helper)
        hello = peer.index("$hello = Receive-RunnerPeerHello")
        capture = peer.index("$timeline.hello_ms = $peerClock.ElapsedMilliseconds", hello)
        self.assertLess(capture, peer.index("$timeline.hello_utc", hello))


if __name__ == "__main__":
    unittest.main()
