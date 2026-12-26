#!/usr/bin/env python3
"""Static checks on the Windows installer that can't wait for a Windows host."""
import re
from pathlib import Path
import unittest

HERE = Path(__file__).resolve().parent

# New-LocalUser rejects a -Description longer than 48 characters, and the
# installer only discovers that after it has created its root, so an over-long
# literal leaves a half-finished install on the host.
LOCAL_USER_DESCRIPTION_MAX = 48


class InstallScriptTests(unittest.TestCase):
    def test_broker_service_enrollment_and_validated_payload_precede_start(self):
        install = (HERE / 'install.ps1').read_text()
        host = (HERE / 'hosted.ps1').read_text()
        self.assertLess(install.index('New-MotorHostSettings $Accounts $Endpoint $HostId'), install.index('New-Item $Root'))
        self.assertLess(install.index("'bin/motor-host.exe'"), install.index('New-Item $Root'))
        self.assertLess(install.index('Invoke-MotorHostEnrollment'), install.index('Start-Service MotorRunner'))
        self.assertIn("$serviceDefinition.binary += Get-MotorHostRunnerFlags $enrollment.Sid", install)
        self.assertIn('O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;$Sid)', host)
        enrollment = host.split('function Invoke-MotorHostEnrollment', 1)[1]
        self.assertLess(enrollment.index('Register-MotorHostService $Root $LogPath'), enrollment.index('Get-MotorHostEnrollmentArguments $config $Settings.listen ([bool]$Installed)'))
        for path in ('build-release.sh', 'bundle.py'):
            self.assertIn('motor-host', (HERE / path).read_text())

    def test_first_enrollment_sets_owner_in_the_installers_process_before_creating_state(self):
        install = (HERE / 'install.ps1').read_text()
        host = (HERE / 'hosted.ps1').read_text()
        owner_step = install.index('if (-not $installedHost) { Set-MotorHostInstallerTokenOwner }')
        self.assertLess(install.index("if (-not $admin -or -not $LicenseAcknowledged)"), owner_step)
        self.assertLess(owner_step, install.index('New-Item $Root'))
        self.assertLess(owner_step, install.index('Invoke-MotorHostEnrollment'))
        self.assertIn('[MotorHostInstallerFile]::SetAdministratorsTokenOwner()', host)
        self.assertIn('OpenProcessToken(GetCurrentProcess(), TokenAdjustDefault | TokenQuery, out token)', host)
        self.assertIn('ConvertStringSidToSidW("S-1-5-32-544", out sid)', host)
        self.assertIn('const int TokenOwner = 4;', host)
        self.assertIn('if (!SetTokenInformation(token, TokenOwner, ref sid, IntPtr.Size))', host)
        self.assertIn('Cannot set MotorHost installer\'s process token default owner', host)
        self.assertNotIn('[Security.Principal.WindowsIdentity]::GetCurrent().Owner', host)

    def test_motorhost_sc_arguments_create_then_configure_without_password_then_set_sid_type(self):
        host = (HERE / 'hosted.ps1').read_text()
        self.assertIn(r"$script:MotorHostAccount = 'NT SERVICE\MotorHost'", host)
        self.assertIn("return @('create','MotorHost','binPath=',(Get-MotorHostCommand $Root),'start=','demand')", host)
        registration = host.split('function Register-MotorHostService', 1)[1].split('\n}', 1)[0]
        calls = [line.strip() for line in registration.splitlines() if 'Invoke-MotorHostSc' in line]
        self.assertEqual(calls, [
            '$null = Invoke-MotorHostSc (Get-MotorHostScCreateArguments $Root) $LogPath',
            "$null = Invoke-MotorHostSc @('config','MotorHost','obj=',$script:MotorHostAccount) $LogPath",
            "$null = Invoke-MotorHostSc @('sidtype','MotorHost','unrestricted') $LogPath",
        ])

    def test_reinstall_checks_the_service_private_journal_without_reading_it(self):
        # The host's store gives only the service account access to the journal,
        # so an elevated administrator cannot list its streams on reinstall.
        host = (HERE / 'hosted.ps1').read_text()
        installed = host.split('function Get-InstalledMotorHost', 1)[1].split('\n}', 1)[0]
        self.assertIn('foreach ($path in @($expected.host_signing_key,$expected.private_key,$expected.certificate)) {', installed)
        self.assertIn('Assert-MotorHostOrdinaryPath $expected.journal_dir -Ancestor', installed)

    def test_install_refusal_explains_how_to_recover_without_deleting_the_provisioning_parent(self):
        install = (HERE / 'install.ps1').read_text()
        refusal = re.search(r'throw "(Root already exists\.[^"]+)"', install)
        self.assertIsNotNone(refusal)
        recovery = refusal.group(1)
        self.assertLess(install.index(recovery), install.index('Get-InstalledMotorHost $Root $hostSettings'))
        self.assertIn(r'$Root\installation.json records a provision_root', recovery)
        self.assertLess(recovery.index('move that sealed provisioning root aside'),
                        recovery.index('run uninstall.ps1 -ConfirmRemoveParentAndState'))
        self.assertLess(recovery.index('run uninstall.ps1 -ConfirmRemoveParentAndState'),
                        recovery.index('move the provisioning root back before retrying'))

    def test_uninstaller_checks_service_ownership_before_handling_partial_definition(self):
        uninstall = (HERE / 'uninstall.ps1').read_text()
        host = (HERE / 'hosted.ps1').read_text()
        body = host.split('function Uninstall-MotorHostService', 1)[1].split('\n}', 1)[0]
        self.assertIn('Uninstall-MotorHostService $Root $nativeLogPath', uninstall)
        self.assertLess(body.index('Get-OwnedMotorHostServiceDefinition $Root'), body.index('Stop-OwnedMotorHost'))
        self.assertLess(body.index('Test-MotorHostVirtualServiceDefinition $definition'), body.index("@('delete','MotorHost')"))
        self.assertIn("$Service.PSObject.Properties['ServiceSidType'] -and $Service.ServiceSidType -eq 1", host)

    def test_broker_update_uses_installed_identity_and_does_not_rebuild_hold_policy(self):
        update = (HERE / 'update-functions.ps1').read_text()
        self.assertLess(update.index('$HostSettings = $installedHost.Settings'), update.index('New-Item -ItemType Directory -Path $next'))
        self.assertIn('Invoke-MotorHostEnrollment $Root $HostSettings $installedHost $log', update)
        self.assertIn('(Get-RunnerVmMemoryField $config).Value', update)
        self.assertNotIn('Initialize-RunnerHoldDirectories', update)
        self.assertNotIn('Resolve-RunnerHoldWriter', update)
        self.assertIn('Write-MotorHostRegistration $enrollment $ceiling', update)

    def test_failed_update_restarts_a_motor_host_that_was_slow_to_stop(self):
        update = (HERE / 'update-functions.ps1').read_text()
        update = update.split('$installedHost.WasRunning) {', 1)[1]
        attempt, recovery = update.split('$reason = [string]$_', 1)
        self.assertLess(attempt.index('$hostStopped = $true'), attempt.index('Stop-OwnedMotorHost'))
        recovery = recovery.split('automatic rollback also failed', 1)[0]
        # The runner was not stopped yet when stopping MotorHost failed, so the
        # restart must not depend on it.
        self.assertRegex(recovery, r'\n            if \(\$hostStopped\) \{ Start-StoppedMotorHost \}\n')

    def test_windows_downloads_automatically_and_installs_in_the_weekly_window(self):
        install = (HERE / 'install.ps1').read_text()
        # The machine's own three values are recorded in the root for the uninstaller.
        switch = install.index('Set-RunnerWindowsUpdatePolicy $Root')
        self.assertLess(install.index('New-Item $Root -ItemType Directory'), switch)
        self.assertLess(switch, install.index('Start-Service MotorRunner'))
        self.assertIn('installs and restarts wait for the weekly window', install)
        self.assertNotIn('Automatic Windows updates are off', install)
        # Every update and rollback checks it, also on a host installed before.
        update = (HERE / 'update.ps1').read_text()
        self.assertLess(update.index('Assert-RunnerPrivateDirectory $Root\nif (Set-RunnerWindowsUpdatePolicy $Root) {\n    Write-Warning'),
                        update.index('Invoke-RunnerHostUpdate -Root $Root'))
        uninstall = (HERE / 'uninstall.ps1').read_text()
        self.assertLess(uninstall.index('Restore-RunnerWindowsUpdatePolicy $Root'),
                        uninstall.index('[IO.Directory]::Delete($longRoot, $true)'))
        accounts = (HERE / 'accounts.ps1').read_text()
        self.assertIn("'HKLM:\\SOFTWARE\\Policies\\Microsoft\\Windows\\WindowsUpdate\\AU'", accounts)
        for name, value in (('NoAutoUpdate', 0), ('AUOptions', 3), ('NoAutoRebootWithLoggedOnUsers', 1)):
            self.assertIn("@{ Name = '%s'; Value = %d }" % (name, value), accounts)
        for script in (install, update, uninstall, accounts):
            self.assertNotIn('Disable-RunnerAutomaticUpdates', script)
            self.assertNotIn('Restore-RunnerAutomaticUpdates', script)
        readme = (HERE / 'README.md').read_text()
        for literal in ('`NoAutoUpdate=0`', '`AUOptions=3`', '`NoAutoRebootWithLoggedOnUsers=1`'):
            self.assertIn(literal, readme)

    def test_vm_processors_key_is_written_only_when_the_operator_chooses(self):
        install = (HERE / 'install.ps1').read_text()
        self.assertIn("if ($PSBoundParameters.ContainsKey('VmProcessors')) { Add-Content \"$Root\\vm.toml\" \"vm_processors = $VmProcessors\" -Encoding ascii }", install)
        template = install.split('@"\nlayout_root', 1)[1].split('\n"@', 1)[0]
        self.assertNotIn('vm_processors', template)
        update = (HERE / 'update.ps1').read_text()
        self.assertIn("if ($PSBoundParameters.ContainsKey('VmProcessors')) { $sizeOptions.VmProcessors = $VmProcessors }", update)
        self.assertIn('-HostSettings $hostSettings @sizeOptions', update)
        # Every decision about the key precedes the first write to the host.
        helpers = (HERE / 'update-functions.ps1').read_text()
        self.assertLess(helpers.index("Set-RunnerVmProcessors $sizedConfig ''"), helpers.index('New-Item -ItemType Directory -Path $next'))

    def test_every_prepare_call_passes_the_installed_vm_size(self):
        hyperv = (HERE / 'hyperv.ps1').read_text()
        self.assertIn('-ProcessorCount ([int]$VmProcessors) ', hyperv)
        for name in ('qualify.ps1', 'diagnose-connect.ps1'):
            calls = re.findall(r'-Operation Prepare [^\n]*', (HERE / name).read_text())
            self.assertEqual(len(calls), 1, name)
            self.assertIn('-MemoryMiB $memoryMiB -VmProcessors $vmProcessors', calls[0])

    def test_hold_window_is_opt_in_and_requires_a_writer(self):
        install = (HERE / 'install.ps1').read_text()
        self.assertIn("[Parameter(ParameterSetName='Install')][ValidateNotNullOrEmpty()][string]$HoldWindow", install)
        self.assertIn("[Parameter(ParameterSetName='Install')][ValidateNotNullOrEmpty()][string]$HoldWriter", install)
        self.assertIn("if ($PSBoundParameters.ContainsKey('HoldWindow')) {\n    $holdSetting = Format-RunnerHoldWindow $HoldWindow", install)
        self.assertIn("if (-not $PSBoundParameters.ContainsKey('HoldWriter')) { throw '-HoldWriter is required with -HoldWindow' }", install)
        self.assertIn('$holdWriterSid = Resolve-RunnerHoldWriter $HoldWriter', install)
        self.assertIn("$holdRoot = 'C:\\ProgramData\\MotorHold'", install)
        self.assertIn('if ($holdSetting) { Initialize-RunnerHoldDirectories $holdRoot $holdWriterSid }', install)
        self.assertLess(install.index('Initialize-RunnerHoldDirectories'), install.index('New-Item $Root'))
        self.assertIn('if ($holdSetting) { Add-Content "$Root\\vm.toml" $holdSetting -Encoding ascii }', install)

    def test_hold_writer_identity_checks_are_wired(self):
        helpers = (HERE / 'accounts.ps1').read_text()
        resolver = helpers.split('function Resolve-RunnerHoldWriter', 1)[1].split('function Get-RunnerHoldDirectory', 1)[0]
        self.assertIn('Get-LocalUser -SID $sid', resolver)
        self.assertIn("$user.PrincipalSource -ne 'Local'", resolver)
        self.assertIn('cannot be a built-in or service identity', resolver)
        fixture = (HERE / 'test_hold.ps1').read_text()
        self.assertIn('Resolve-RunnerHoldWriter $name', fixture)
        self.assertIn('hold-writer-rejects-group', fixture)
        self.assertIn('hold-writer-rejects-built-in-identity', fixture)

    def test_cache_identity_records_guest_rust_toolchains_and_unchanged_default(self):
        install = (HERE / 'install.ps1').read_text()
        self.assertIn("toolchain_version = 'rustc 1.99.0 + 1.99.1 + 1.100.0 (Windows MSVC; default/stable 1.99.0)'", install)

    def test_metrics_install_update_key_and_stage_paths_are_wired(self):
        install = (HERE / 'install.ps1').read_text()
        update = (HERE / 'update.ps1').read_text()
        helpers = (HERE / 'service-definition.ps1').read_text()
        self.assertIn('Get-RunnerServiceDefinition $Root $MetricsEndpoint $MetricsHostId', install)
        self.assertIn('Assert-RunnerServiceCommand $serviceDefinition.binary', install)
        self.assertIn('if (-not $NoStart) {\n    Assert-RunnerQualificationCapable $Root\n    Start-Service MotorRunner\n}', install)
        for script in (install, update):
            key_path = script.split('if ($PrintMetricsKey)', 1)[1].split('return', 1)[0]
            self.assertIn('Invoke-RunnerMetricsKey $Root', key_path)
            self.assertNotIn('Start-Service', key_path)
        self.assertIn('metrics-key --instance ally --state-root "$batchRoot\\state"', helpers)
        stage = update.split('if ($StageMetrics)', 1)[1].split('return', 1)[0]
        self.assertIn('Set-RunnerMetricsCommand', stage)
        self.assertIn('Set-RunnerUpdateServiceDefinition', stage)
        self.assertNotIn('Start-Service', stage)
        self.assertNotIn('Stop-RunnerUpdateService', stage)
        fixtures = (HERE / 'test_scripts.ps1').read_text()
        for case in ('metrics-preserve', 'metrics-replace', 'metrics-disable'):
            self.assertIn("'" + case + "'", fixtures)

    def test_metrics_key_uses_private_bounded_system_task(self):
        helpers = (HERE / 'service-definition.ps1').read_text()
        key = helpers.split('function Invoke-RunnerMetricsKey', 1)[1].split('function Assert-RunnerServiceCommand', 1)[0]
        self.assertIn('Register-ScheduledTask', key)
        self.assertIn('-User SYSTEM -RunLevel Highest', key)
        self.assertIn('New-ScheduledTaskAction', key)
        self.assertIn('System32\\cmd.exe', key)
        self.assertIn('\\run.cmd', key)
        self.assertIn('C:\\motor-runner-evidence\\metrics-key-', key)
        self.assertIn('[Guid]::NewGuid()', key)
        self.assertIn("/inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F'", key)
        self.assertLess(key.index('Cannot protect metrics-key evidence'), key.index('Set-Content'))
        self.assertNotRegex(key, r'&\s*"\$Root\\bin\\motor-runner.exe"\s+metrics-key')
        self.assertIn('metrics-key --instance ally --state-root "$batchRoot\\state"', key)
        self.assertIn('2>&1', key)
        self.assertIn('set "runner_exit=%errorlevel%"', key)
        self.assertIn('exit /b %runner_exit%', key)
        self.assertIn('$deadline = [DateTime]::UtcNow.AddMinutes(1)', key)
        self.assertIn('[DateTime]::UtcNow -ge $deadline', key)
        self.assertIn('Stop-ScheduledTask $name', key)
        self.assertIn('$code = [int](Get-Content', key)
        self.assertIn('metrics-key failed with exit code ${code}:', key)
        self.assertIn('$output -join [Environment]::NewLine', key)
        self.assertIn('finally { Unregister-ScheduledTask $name -Confirm:$false', key)

    def test_update_vm_present_refuses_before_writes(self):
        update = (HERE / 'update-functions.ps1').read_text()
        guard = update.split('function Assert-RunnerUpdateIdle', 1)[1].split('function Wait-RunnerUpdateReady', 1)[0]
        self.assertIn("Get-VM | Where-Object { $_.Name -like 'motor-ally-*' }", guard)
        self.assertIn('if ($vms.Count) { throw "Host update blocked by job VM(s):', guard)
        self.assertIn('$status.running_jobs', guard)
        self.assertIn('$status.queue_depth -ne 0', guard)
        transaction = update.split('function Invoke-RunnerHostUpdate', 1)[1]
        self.assertLess(transaction.index('Assert-RunnerUpdateIdle $Root'), transaction.index('New-Item -ItemType Directory -Path $next'))
        fixture = (HERE / 'test_scripts.ps1').read_text()
        self.assertIn('FAIL update-$case-refuses-before-writes:', fixture)
        self.assertIn("Name='motor-ally-blocking-job'", fixture)

    def test_update_status_bridge_that_exits_on_its_own_is_not_a_failure(self):
        # Windows refuses to terminate a process that is already exiting
        # ("Access is denied"), so killing a bridge that exits on its own
        # after a good status reply must not fail the update.
        update = (HERE / 'update-functions.ps1').read_text()
        bridge = update.split('function Get-RunnerUpdateStatus', 1)[1].split('function Assert-RunnerUpdateIdle', 1)[0]
        cleanup = bridge.split('} finally {', 1)[1]
        self.assertIn('try { $process.Kill() } catch { if (-not $process.WaitForExit(5000)) { throw } }', cleanup)
        self.assertNotIn('$process.Kill();', cleanup)

    def test_update_agent_identity_and_checksums_precede_staging(self):
        update = (HERE / 'update-functions.ps1').read_text()
        transaction = update.split('function Invoke-RunnerHostUpdate', 1)[1]
        stage = transaction.index('New-Item -ItemType Directory -Path $next')
        for check in ('Test-RunnerUpdateManifest $source', '$candidateAgent -ine $agent[0].Groups[1].Value', 'Get-RunnerUpdateServiceDefinition'):
            self.assertLess(transaction.index(check), stage)
        self.assertIn('guest_agent_sha256', transaction)
        self.assertIn("$files[$payload['bin/motor-winagent.exe']]", transaction)
        self.assertIn('a parent rebuild is required; use the README full uninstall/reinstall path', transaction)
        self.assertIn('Release hash mismatch:', update)
        self.assertIn('Staged release hash mismatch:', update)
        self.assertIn('Unsafe or duplicate release manifest path:', update)
        self.assertIn('[IO.FileAttributes]::ReparsePoint', update)

    def test_update_swaps_and_rolls_back_without_reinstalling_state(self):
        update = (HERE / 'update-functions.ps1').read_text()
        self.assertIn('Move-Item -LiteralPath "$Root\\bin" -Destination "$backup\\bin"', update)
        self.assertIn('Move-Item -LiteralPath "$next\\bin" -Destination "$Root\\bin"', update)
        self.assertIn('Move-Item -LiteralPath "$oldContainer\\bin" -Destination "$Root\\bin"', update)
        self.assertIn('Set-RunnerUpdateServiceDefinition $oldDefinition $log', update)
        self.assertIn('Wait-RunnerUpdateReady $Root $ReadyTimeoutSeconds', update)
        self.assertIn('$status.health.windows_guest_agent.ready -eq $true', update)
        self.assertIn("Send-UpdateFrame @{type='status'}", update)
        self.assertIn('automatic rollback also failed:', update)
        self.assertIn('Set-Acl -LiteralPath "$next\\bin" -AclObject $binAcl', update)
        self.assertIn("'/setowner', '*S-1-5-32-544', '/T'", update)
        self.assertIn('Protect-RunnerPath $backup $log', update)
        for destructive in ('Remove-LocalUser', 'New-LocalUser', 'New-Service', 'Remove-Service', 'Mount-VHD', 'Set-RunnerSshConfigBlock'):
            self.assertNotIn(destructive, update)
        fixture = (HERE / 'test_scripts.ps1').read_text()
        for case in ('vm-present', 'agent-mismatch', 'swap', 'start-failure', 'manual-rollback'):
            self.assertIn(f"'{case}'", fixture)
        self.assertIn('state\\parent-verified.json', fixture)
        self.assertIn('preserves-bridge-acl', fixture)

    def test_update_requires_elevated_administrator_and_shared_service_definition(self):
        entry = (HERE / 'update.ps1').read_text()
        self.assertLess(entry.index("$identity.User.Value -eq 'S-1-5-18'"), entry.index('Invoke-RunnerHostUpdate'))
        self.assertIn('-not $admin', entry)
        install = (HERE / 'install.ps1').read_text()
        update = (HERE / 'update-functions.ps1').read_text()
        for text in (install, update):
            self.assertIn('service-definition.ps1', text)
            self.assertIn('Get-RunnerServiceDefinition $Root', text)
        self.assertIn('start=$start', update)
        self.assertIn("'config','MotorRunner'", update)

    def test_legacy_ssh_cleanup_validates_config_before_restart(self):
        accounts = (HERE / "accounts.ps1").read_text()
        fixture = (HERE / "test_scripts.ps1").read_text()
        config_writer, cleanup = accounts.split('function Remove-RunnerSshConfigBlock', 1)[1].split('function Remove-RunnerSshInstallState', 1)
        self.assertIn("$SshdArguments = @('-t', '-f', $ConfigPath)", config_writer)
        self.assertIn('[IO.File]::WriteAllText($ConfigPath, $block.Original,', config_writer)
        self.assertIn('$removedBlock = Remove-RunnerSshConfigBlock @sshValidation\n    if ($removedBlock) { Restart-Service sshd }', cleanup)
        self.assertIn("$sshDirectory = Join-Path $Installation.root 'ssh'", cleanup)
        self.assertIn('Remove-Item -LiteralPath $sshDirectory -Recurse -Force', cleanup)
        self.assertIn('ssh-removal-validation-restores-original-and-preserves-unrelated-config', fixture)
        self.assertIn('ssh-cleanup-old-hand-fixed-and-profile-free-layouts-is-idempotent', fixture)

    def test_installer_rejects_system_before_modifying_host(self):
        script = (HERE / "install.ps1").read_text()
        reject_system = script.index("if ($identity.User.Value -eq 'S-1-5-18')")
        self.assertLess(reject_system, script.index("New-Item $Root"))
        self.assertIn("elevated administrator shell, not a SYSTEM scheduled task", script)
        owner_failure = next(line for line in script.splitlines() if "Cannot set trusted parent owner" in line)
        self.assertIn("elevated administrator shell", owner_failure)

    def test_every_directory_the_runner_requires_private_is_protected_by_install(self):
        # hyperv.ps1 refuses a required directory that isn't SYSTEM or
        # Administrators owned with a private ACL. A directory the installer only
        # creates implicitly, as a parent, keeps its creator as owner on Windows
        # client editions, so each one needs its own Protect-RunnerPath.
        hyperv = (HERE / "hyperv.ps1").read_text()
        install = (HERE / "install.ps1").read_text()
        listed = re.search(r"foreach \(\$path in @\((\$Root, [^)]*)\)\) \{\s*if \(-not \(Test-Path -LiteralPath \$path -PathType Container\)\)", hyperv)
        self.assertIsNotNone(listed, "the required private directory list moved")
        required = [path.strip().strip('"') for path in listed.group(1).split(",")]
        self.assertIn("$Root\\state", required)
        protected = set(re.findall(r'Protect-RunnerPath "?(\$Root[^" ]*)"? \$nativeLogPath', install))
        protected |= set(re.findall(r"Protect-RunnerPath (\$Root) \$nativeLogPath", install))
        for path in required:
            with self.subTest(path=path):
                self.assertIn(path, protected)

    def test_no_drive_qualified_variable_inside_double_quoted_strings(self):
        # In PowerShell, "$Name:" in an expandable string parses as a drive-qualified
        # variable (like $env:PATH) and the whole script fails to load. Only
        # Windows parses these scripts, so catch it here, where CI runs.
        scopes = 'env|script|global|local|private|using|function|variable|alias'
        bad = re.compile(r'\$(?!(?:%s):)([A-Za-z_][A-Za-z0-9_]*):(?![:\\/])' % scopes)
        found = []
        for script in sorted(HERE.parent.rglob('*.ps1')):
            for number, line in enumerate(script.read_text(errors='replace').splitlines(), 1):
                for quoted in re.findall(r'"([^"]*)"', line):
                    found += [f'{script.relative_to(HERE.parent)}:{number}: ${name}:' for name in bad.findall(quoted)]
        self.assertEqual(found, [], 'write ${Name}: or $($Name): instead')

    def test_volume_reader_guards_optional_properties_and_wraps_cim_results(self):
        evidence = (HERE / "guest-evidence.ps1").read_text()
        self.assertIn("function Get-RunnerPropertyValue", evidence)
        self.assertIn("$Object.PSObject.Properties[$Name]", evidence)
        self.assertIn("$rawAccessPaths = Get-RunnerPropertyValue $partition 'AccessPaths'", evidence)
        self.assertIn("$accessPaths = @($rawAccessPaths)", evidence)
        self.assertIn("$guidPaths = @($accessPaths | Where-Object", evidence)
        self.assertIn("Test-RunnerVolumeGuidPath", evidence)
        self.assertIn("Get-RunnerPropertyValue $partition 'DriveLetter'", evidence)
        self.assertIn("if ($guidPaths.Count -eq 1)", evidence)
        self.assertNotIn("Get-Volume -Partition", evidence)
        self.assertNotIn("Get-Volume -DriveLetter", evidence)
        self.assertNotIn("| Get-Volume", evidence)
        self.assertNotIn("Get-Partition -Volume", evidence)
        self.assertIn("Get-RunnerPropertyValue $disk 'Number'", evidence)
        self.assertIn("Get-RunnerPropertyValue $disk 'UniqueId'", evidence)
        self.assertIn("Get-RunnerPropertyValue $disk 'Location'", evidence)
        self.assertIn("$mapped = @(Get-VHD -DiskNumber $diskNumber)", evidence)
        self.assertIn("if ($mapped.Count -ne 1)", evidence)
        self.assertNotIn("$mapped.Count -ne 1 -or", evidence)
        self.assertIn("$partitions = @(Get-Partition -DiskNumber $diskNumber", evidence)
        self.assertIn("if ($partitions.Count -ne 1)", evidence)
        self.assertIn("$identity['partition_access_paths'] = $accessPaths", evidence)
        self.assertIn("$identity['volume_guid_path'] = $volume", evidence)
        wait = evidence.split("function Wait-RunnerDiagnosticVolume", 1)[1].split("function Use-DiagnosticWindowsDisk", 1)[0]
        self.assertIn("$script:RunnerDiagnosticVolumeTimeoutFormat -f $TimeoutSeconds,$DiskNumber,$PartitionNumber,$lastError", wait)
        self.assertIn("$script:RunnerDiagnosticNoGuidPathMessage", wait)

        fixture = (HERE / "test_scripts.ps1").read_text()
        self.assertIn("$property = $identity.PSObject.Properties['volume_guid_path']", fixture)
        self.assertIn("Get-RunnerPropertyValue $identity 'volume_guid_path'", fixture)
        self.assertIn("AccessPaths=$accessPaths", fixture)
        self.assertIn("Get-Volume -Partition $volumePartition", fixture)
        self.assertIn("Get-Volume-must-return-no-object", fixture)
        self.assertIn("$expectedTimeout = $script:RunnerDiagnosticVolumeTimeoutFormat -f 1,42,1,$script:RunnerDiagnosticNoGuidPathMessage", fixture)
        self.assertNotIn("$identity.volume_path", fixture)


    def test_no_assignment_to_powershell_automatic_variables(self):
        # $Error, $Input, $Args and the like are PowerShell's own read-only or
        # automatic variables; assigning one fails at run time ("Cannot
        # overwrite variable Error") or silently misbehaves. Only Windows runs
        # these scripts, so catch it here, where CI runs.
        names = 'error|input|args|host|pid|home|true|false|psitem|this|executioncontext'
        assignment = re.compile(r'(?<![\w:.])\$(%s)\s*=(?!=)' % names, re.IGNORECASE)
        found = []
        for script in sorted(HERE.parent.rglob('*.ps1')):
            for number, line in enumerate(script.read_text(errors='replace').splitlines(), 1):
                code = line.split('#', 1)[0]
                found += [f'{script.relative_to(HERE.parent)}:{number}: ${m}' for m in assignment.findall(code)]
        self.assertEqual(found, [], 'use a name of your own')

    def test_local_user_descriptions_fit_windows_limit(self):
        for script in sorted(HERE.glob("*.ps1")):
            for match in re.finditer(r"New-LocalUser\b[^\n]*?-Description\s+'([^']*)'", script.read_text()):
                self.assertLessEqual(len(match.group(1)), LOCAL_USER_DESCRIPTION_MAX,
                                     f"{script.name}: {match.group(1)!r}")

    def test_installer_native_commands_capture_stderr_and_check_exit_code(self):
        install = (HERE / "install.ps1").read_text()
        accounts = (HERE / "accounts.ps1").read_text()
        fixture = (HERE / "test_scripts.ps1").read_text()
        self.assertIn("Invoke-RunnerNative", install)
        self.assertIn("installation-native.jsonl", install)
        self.assertNotRegex(install, r"(?m)^\s*&\s*(?:[^\r\n]*\\)?['\"]?(?:icacls|sshd|powercfg|sc)\.exe")
        self.assertIn("RedirectStandardError = $true", accounts)
        self.assertIn("stderr = $stderr", accounts)
        self.assertIn("if ($exitCode -ne 0)", accounts)
        self.assertIn("native-command-exit-code-ignores-stderr-and-logs-it", fixture)
        self.assertIn("stderr-success-probe 1>&2", fixture)
        self.assertIn("exit /b 0", fixture)
        self.assertIn('Invoke-RunnerNative -FilePath "$env:SystemRoot\\System32\\cmd.exe"', fixture)

    def test_native_commands_close_stdin_and_kill_timed_out_processes(self):
        accounts = (HERE / "accounts.ps1").read_text()
        fixture = (HERE / "test_scripts.ps1").read_text()
        self.assertIn("RedirectStandardInput = $true", accounts)
        self.assertIn("$process.StandardInput.Close()", accounts)
        self.assertIn("$process.WaitForExit([int]([TimeSpan]::FromSeconds($TimeoutSeconds).TotalMilliseconds))", accounts)
        self.assertIn("$process.Kill()", accounts)
        self.assertIn("Native command $Operation timed out after $TimeoutSeconds seconds", accounts)
        self.assertIn("native-command-closes-empty-stdin-before-waiting", fixture)
        self.assertIn("native-timeout-fixture", fixture)
        self.assertIn("termination_confirmed = $terminated", accounts)

    def test_fresh_install_does_not_provision_ssh(self):
        install = (HERE / "install.ps1").read_text()
        for legacy in ('VaultPublicKeyFile', 'New-LocalUser', 'sshd', 'ForceCommand', 'authorized_keys', 'ssh-sid.txt'):
            self.assertNotIn(legacy, install)
        self.assertFalse((HERE / 'verify-sshd-system.ps1').exists())
        self.assertNotIn('ssh-sid.txt', (HERE / 'hyperv.ps1').read_text())

    def test_update_and_rollback_preserve_legacy_ssh_state(self):
        entry = (HERE / 'update.ps1').read_text()
        self.assertRegex(entry, r'if \(\$RetireLegacySsh\) \{\n\s+Remove-RunnerLegacySsh [^\n]+\n\s+return\n\}')
        transaction = (HERE / 'update-functions.ps1').read_text().split('function Invoke-RunnerHostUpdate', 1)[1]
        for cleanup in ('Remove-RunnerLegacySsh', 'Remove-RunnerSshInstallState', 'Remove-RunnerSshConfigBlock', 'Remove-LocalUser'):
            self.assertNotIn(cleanup, transaction)
        self.assertIn('if ($Rollback) { Get-Acl -LiteralPath "$source\\bin" }', transaction)
        acl_staging = transaction.split('Set-Acl -LiteralPath "$next\\bin" -AclObject $binAcl', 1)[1].split("'/setowner'", 1)[0]
        self.assertIn('if (-not $Rollback -and (Test-Path -LiteralPath "$Root\\ssh-sid.txt") -and', acl_staging)
        self.assertIn('Test-RunnerSshIndependent "$next\\bin\\motor-runner.exe"', acl_staging)
        self.assertIn('@("$next\\bin", \'/remove:g\',', acl_staging)

    def test_explicit_ssh_retirement_requires_new_runner_and_retires_old_rollback_first(self):
        helpers = (HERE / 'update-functions.ps1').read_text()
        retire = helpers.split('function Remove-RunnerLegacySsh', 1)[1].split('function Invoke-RunnerHostUpdate', 1)[0]
        self.assertIn('& $Binary windows-no-ssh-version', helpers)
        self.assertIn('if (-not (Test-RunnerSshIndependent "$Root\\bin\\motor-runner.exe")) { throw', retire)
        self.assertIn('if (-not (Test-RunnerSshIndependent "$previous\\bin\\motor-runner.exe")) {', retire)
        cleanup = retire.index('Remove-RunnerSshInstallState')
        self.assertLess(retire.index('qualification-required'), retire.index('Remove-Item -LiteralPath $previous'))
        self.assertLess(retire.index('Remove-Item -LiteralPath $previous'), cleanup)
        self.assertLess(cleanup, retire.index("$record.accounts.PSObject.Properties.Remove('motor-ssh')"))
        self.assertIn("@('ssh_home', 'ssh_block')", retire)

    def test_explicit_ssh_retirement_returns_before_mutations_on_clean_host(self):
        retire = (HERE / 'update-functions.ps1').read_text().split('function Remove-RunnerLegacySsh', 1)[1].split('function Invoke-RunnerHostUpdate', 1)[0]
        early_exit = retire.index("Write-Host 'No legacy runner SSH state to retire.'\n        return")
        for mutation in ('Remove-Item', 'Remove-RunnerSshInstallState', '[IO.File]::Replace'):
            self.assertLess(early_exit, retire.index(mutation))
        for check in ('if (-not ($hasRecordState -or $sshBlock', 'Test-Path -LiteralPath $sidPath', 'Test-Path -LiteralPath "$Root\\ssh"'):
            self.assertIn(check, retire[:early_exit])

    def test_installer_pins_guest_agent_hash_from_sealed_provisioning_record(self):
        install = (HERE / "install.ps1").read_text()
        identity = (HERE / "guest-agent-identity.ps1").read_text()
        provision = (HERE / ".." / "windows-vm" / "setup-job-baseline.ps1").read_text()
        self.assertIn('. "$PSScriptRoot\\guest-agent-identity.ps1"', install)
        self.assertIn("Get-RunnerSealedAgentHash $parent", install)
        self.assertIn("guest_agent_sha256 = '$parentAgentHash'", install)
        self.assertIn("build\\provision\\winagent.sha256", identity)
        self.assertIn("Use-DiagnosticWindowsDisk -Path $Parent", identity)
        self.assertIn(r"\A([0-9A-Fa-f]{64})\s+motor-winagent\.exe\z", identity)
        self.assertIn("if (-not $match.Success) { return $null }", identity)
        self.assertIn("return $match.Groups[1].Value.ToUpperInvariant()", identity)
        self.assertIn("Get-RunnerProvisionedAgentHash ([IO.File]::ReadAllText($record.FullName))", identity)
        self.assertNotIn("ProgramData\\Motor\\motor-winagent.exe", identity)
        self.assertIn("$agentHash  motor-winagent.exe", provision)
        fixture = (HERE / "test_scripts.ps1").read_text()
        self.assertIn("parent-agent-record-match-mismatch-missing", fixture)
        self.assertIn("Get-RunnerProvisionedAgentHash $null", fixture)

    def test_sealed_agent_reader_waits_for_volume_and_always_removes_mount(self):
        install = (HERE / "install.ps1").read_text()
        evidence = (HERE / "guest-evidence.ps1").read_text()
        identity = (HERE / "guest-agent-identity.ps1").read_text()
        fixture = (HERE / "test_scripts.ps1").read_text()
        self.assertIn('Get-RunnerSealedAgentHash $parent "$Root\\evidence"', install)
        self.assertIn("function Wait-RunnerDiagnosticVolume", evidence)
        self.assertIn("VolumeWaitSeconds = 15", evidence)
        self.assertIn("Get-Partition -DiskNumber $DiskNumber -PartitionNumber $PartitionNumber", evidence)
        self.assertIn("$rawAccessPaths = Get-RunnerPropertyValue $partition 'AccessPaths'", evidence)
        self.assertIn("$guidPaths = @($accessPaths | Where-Object", evidence)
        self.assertIn("if ($guidPaths.Count -eq 1)", evidence)
        self.assertIn("Test-RunnerVolumeGuidPath", evidence)
        self.assertIn("Get-RunnerPropertyValue $partition 'DriveLetter'", evidence)
        self.assertNotIn("Get-Volume -Partition", evidence)
        self.assertNotIn("Get-Volume -DriveLetter", evidence)
        self.assertNotIn("| Get-Volume", evidence)
        self.assertNotIn("Get-Partition -Volume", evidence)
        self.assertNotIn("Add-PartitionAccessPath", evidence)
        self.assertNotIn("Remove-PartitionAccessPath", evidence)
        self.assertIn("[IO.File]::GetAttributes($path)", evidence)
        self.assertIn("[IO.FileAttributes]::ReparsePoint", evidence)
        self.assertIn("$identity['volume_guid_path'] = $volume", evidence)
        self.assertIn("[IO.File]::Copy($item.FullName", evidence)
        self.assertIn("Get-GuestFileSha256 $agent", evidence)
        self.assertIn("[IO.File]::Copy($Source, $stagedSource", evidence)
        self.assertIn("Get-WinEvent -Path $stagedSource", evidence)
        self.assertNotIn("Copy-Item -LiteralPath $item.FullName", evidence)
        self.assertNotIn("Get-FileHash -LiteralPath $agent.FullName", evidence)
        self.assertIn("$script:RunnerDiagnosticVolumeTimeoutFormat", evidence)
        self.assertIn("$timeoutMessage = $script:RunnerDiagnosticVolumeTimeoutFormat -f", evidence)
        self.assertIn("throw $timeoutMessage", evidence)
        self.assertIn("Dismount-VHD -Path $Path", evidence)
        self.assertIn("Use-DiagnosticWindowsDisk -Path $Parent -EvidenceDirectory $EvidenceDirectory -VolumeWaitSeconds $VolumeWaitSeconds", identity)
        self.assertIn("sealed-agent-volume-wait-retries-and-reads-identity", fixture)
        self.assertIn("sealed-agent-volume-ignores-existing-drive-letter", fixture)
        self.assertIn("sealed-agent-volume-timeout-unmounts", fixture)
        self.assertIn("sealed-agent-volume-guid-path-real-vhd", fixture)

    def test_service_refuses_mismatch_and_reports_readiness(self):
        root = HERE.parents[1] / "crates/motor-runner/src"
        host = (root / "windows/hyperv_host.rs").read_text()
        runner = (root / "engine.rs").read_text()
        status = (root / "disk.rs").read_text()
        protocol = (HERE.parents[1] / "crates/motor-protocol/src/types.rs").read_text()
        self.assertIn("vm.guest_agent_sha256.as_deref()", host)
        self.assertIn('join("bin/motor-winagent.exe")', host)
        self.assertIn("set_guest_agent_readiness(guest_agent_readiness)", host)
        self.assertIn("guest_agent_refusal(", runner)
        self.assertIn("windows_guest_agent: self.core.config.windows_runtime.guest_agent_readiness()", status)
        self.assertIn("pub windows_guest_agent: Option<WindowsGuestAgentReadiness>", protocol)
        qualification = (HERE / "qualify-jobs.py").read_text()
        self.assertIn("self.request_status(hello_timeout)", qualification)
        self.assertIn("require_windows_guest_agent_ready", qualification)

    def test_uninstaller_cleans_partial_ssh_block_without_late_install_flag(self):
        uninstall = (HERE / "uninstall.ps1").read_text()
        ssh_cleanup = uninstall.split("$sshdConfig = ", 1)[1].split("if ($record.PSObject.Properties['power'])", 1)[0]
        self.assertIn("Remove-RunnerSshInstallState", ssh_cleanup)
        self.assertNotIn("Properties['ssh_block']", ssh_cleanup)
        self.assertIn("if ($service) {", uninstall)
        self.assertLess(uninstall.index("if ($service) {"), uninstall.index("Remove-RunnerSshInstallState"))
        accounts = (HERE / "accounts.ps1").read_text().split("function Remove-RunnerSshInstallState", 1)[1]
        self.assertLess(accounts.index("Remove-RunnerSshConfigBlock"), accounts.index("Remove-LocalUser motor-ssh"))
        fixture = (HERE / "test_scripts.ps1").read_text()
        self.assertIn("partial-install-ssh-account-and-block-cleanup-without-ssh-block-record", fixture)
        self.assertIn("native-command-exit-code-ignores-stderr-and-logs-it", fixture)

    def test_uninstaller_removes_the_root_through_extended_length_paths(self):
        # Job checkouts under staging can exceed 260 characters, which Windows
        # PowerShell 5.1's Get-ChildItem and Remove-Item cannot reach; on
        # 2026-10-28 that stopped the Ally's uninstall halfway.
        uninstall = (HERE / "uninstall.ps1").read_text()
        removal = uninstall.split("restore owned parent ACL before removal", 1)[1].split("'Uninstall left owned state'", 1)[0]
        self.assertIn("$longRoot = '\\\\?\\' + $Root", removal)
        self.assertIn("[IO.Directory]::Delete($longRoot, $true)", removal)
        self.assertNotIn("Get-ChildItem -LiteralPath $Root", removal)
        self.assertNotIn("Remove-Item -LiteralPath $Root", removal)
        # The readonly clear never follows a link out of the root.
        self.assertLess(removal.index("ReparsePoint) { continue }"), removal.index("$pending.Push($entry)"))

    def test_cmd_never_echoes_a_variable_straight_into_a_redirect(self):
        # In cmd, `echo %errorlevel%>file` with a one-digit value reads as a
        # handle redirect (`0>`), so the file gets "ECHO is off." instead of
        # the code. Put the redirect first: `>file echo %errorlevel%`.
        for script in sorted(HERE.glob("*.ps1")):
            for number, line in enumerate(script.read_text().splitlines(), 1):
                self.assertIsNone(re.search(r"(?i)\becho\s+%\w+%\s*>", line), f"{script.name}:{number}: {line.strip()}")


if __name__ == "__main__":
    unittest.main()
