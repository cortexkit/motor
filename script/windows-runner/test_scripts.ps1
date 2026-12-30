# Windows PowerShell parser, policy, and temporary-VHD fixtures. Never boots a VM.
param([switch]$UpdateOnly, [string]$UpdateCase = '', [string]$ScratchRoot = $env:TMPDIR, [switch]$MetricsKeyOnly, [switch]$PeerHelloOnly, [switch]$MemoryOnly)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
# Any failure that escapes a check reports its script line and stack, so even
# a bare .NET exception says where it was thrown; break then rethrows it.
$count = 0
trap { Write-Host "FAILED at $($_.InvocationInfo.ScriptName):$($_.InvocationInfo.ScriptLineNumber) after $count passing checks: $($_.Exception.GetType().FullName): $($_.Exception.Message)"; Write-Host $_.ScriptStackTrace; break }
$files = @(Get-ChildItem $PSScriptRoot -Filter '*.ps1') + @(
    Get-Item "$PSScriptRoot\..\hyperv-spike\common.ps1"
    Get-Item "$PSScriptRoot\..\hyperv-spike\boot-files.ps1"
    Get-Item "$PSScriptRoot\..\hyperv-spike\diagnostics.ps1"
    Get-Item "$PSScriptRoot\..\hyperv-spike\measure.ps1"
    Get-Item "$PSScriptRoot\..\hyperv-spike\provision.ps1"
    Get-Item "$PSScriptRoot\..\windows-vm\bootstrap.ps1"
    Get-Item "$PSScriptRoot\..\windows-vm\setup-job-baseline.ps1"
)
$count = 0
foreach ($file in $files) {
    $tokens = $null; $errors = $null
    $null = [Management.Automation.Language.Parser]::ParseFile($file.FullName, [ref]$tokens, [ref]$errors)
    if ($errors.Count) { throw "Parse failure $($file.Name): $($errors | Out-String)" }
    Write-Host "PASS powershell-parse-$($file.Name)"
    $count++
}
foreach ($fixture in @(
    @{name='hyperv'; arguments=@{Operation='Prepare'; Root='unused-before-size-refusal'}},
    @{name='install'; arguments=@{Bundle='unused'; ParentPath='unused'; LicenseAcknowledged=$true}},
    @{name='update-release'; script='update'; arguments=@{Bundle='unused'}},
    @{name='update-rollback'; script='update'; arguments=@{Rollback=$true}}
)) {
    $name = $fixture.name
    $scriptName = if ($fixture.ContainsKey('script')) { $fixture.script } else { $name }
    $tokens = $null; $errors = $null
    $ast = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot "$scriptName.ps1"), [ref]$tokens, [ref]$errors)
    # Exercise the real parameter declarations without running a host operation.
    $bind = [scriptblock]::Create($ast.ParamBlock.Extent.Text + "`n" + 'return $MemoryMiB')
    $arguments = $fixture.arguments
    foreach ($memory in @('8192','9216','10240','11264','12288','13312','14336','15360','16384')) {
        if ((& $bind @arguments -MemoryMiB $memory) -cne $memory) { throw "FAIL $name-accepts-memory-$memory" }
    }
    foreach ($memory in @('7168','16385','17408','9000','8192.1')) {
        $failure = $null
        try { $null = & $bind @arguments -MemoryMiB $memory } catch { $failure = $_ }
        if (-not $failure -or $failure.FullyQualifiedErrorId -notlike 'ParameterArgumentValidationError*') { throw "FAIL $name-refuses-memory-$memory`: $failure" }
    }
    if ($name -eq 'install' -and (& $bind @arguments) -cne '8192') { throw 'FAIL install-defaults-to-8192-mib' }
    Write-Host "PASS $name-memory-parameter"
    $count++
    $bind = [scriptblock]::Create($ast.ParamBlock.Extent.Text + "`n" + 'return @([string]$VmProcessors, $PSBoundParameters.ContainsKey("VmProcessors"))')
    foreach ($processors in 4..16) {
        if ((& $bind @arguments -VmProcessors $processors)[0] -cne [string]$processors) { throw "FAIL $name-accepts-processors-$processors" }
    }
    foreach ($processors in @('','0','3','17','04','8.0','-8','0x8','eight')) {
        $failure = $null
        try { $null = & $bind @arguments -VmProcessors $processors } catch { $failure = $_ }
        if (-not $failure -or $failure.FullyQualifiedErrorId -notlike 'ParameterArgumentValidationError*') { throw "FAIL $name-refuses-processors-$processors`: $failure" }
    }
    if ((& $bind @arguments)[1]) { throw "FAIL $name-processors-are-optional" }
    Write-Host "PASS $name-processors-parameter"
    $count++
}
$memoryFailure = $null
try { & "$PSScriptRoot\hyperv.ps1" -Operation Prepare -Root 'unused-before-memory-refusal' } catch { $memoryFailure = [string]$_ }
if ($memoryFailure -notmatch '^Prepare requires -MemoryMiB') { throw "FAIL prepare-requires-memory-before-host-operations: $memoryFailure" }
Write-Host 'PASS prepare-requires-memory-before-host-operations'
$count++
$processorsFailure = $null
try { & "$PSScriptRoot\hyperv.ps1" -Operation Prepare -Root 'unused-before-processors-refusal' -MemoryMiB 8192 } catch { $processorsFailure = [string]$_ }
if ($processorsFailure -notmatch '^Prepare requires -VmProcessors') { throw "FAIL prepare-requires-processors-before-host-operations: $processorsFailure" }
Write-Host 'PASS prepare-requires-processors-before-host-operations'
$count++
& {
    . "$PSScriptRoot\service-definition.ps1"
    $vmConfig = "# memory_mib = 8192`r`nmemory_mib = 12288 # startup RAM`r`n[bun]`r`nmemory_mib = 16384`r`n"
    $field = Get-RunnerVmMemoryField $vmConfig
    if ($field.Value -cne '12288' -or $vmConfig.Substring($field.Index, $field.Length) -cne '12288') { throw 'FAIL installed-memory-top-level-field' }
}
Write-Host 'PASS installed-memory-top-level-field'
$count++
& {
    . "$PSScriptRoot\service-definition.ps1"
    foreach ($newline in @("`r`n", "`n")) {
        $table = "[bun]${newline}vm_processors = 9$newline"
        $before = "parent = 'p'${newline}# vm_processors = 7$newline"
        $memory = "memory_mib = 12288 # startup RAM$newline"
        $plain = $before + $memory + $table
        $added = $before + "vm_processors = 8$newline" + $memory + $table
        if ((Get-RunnerVmProcessors $plain) -cne '4' -or (Get-RunnerVmProcessors $added) -cne '8') { throw 'FAIL installed-processors-default-and-value' }
        if ((Set-RunnerVmProcessors $plain '8') -cne $added) { throw 'FAIL installed-processors-add-one-line' }
        if ((Set-RunnerVmProcessors $added '') -cne $plain -or (Set-RunnerVmProcessors $plain '') -cne $plain) { throw 'FAIL installed-processors-remove-line' }
        $commented = $before + $memory + "vm_processors = 8 # chosen$newline" + $table
        if ((Set-RunnerVmProcessors $commented '16') -cne $commented.Replace('= 8 #', '= 16 #')) { throw 'FAIL installed-processors-replace-value-only' }
    }
    if ((Set-RunnerVmProcessors 'memory_mib = 8192' '6') -cne "vm_processors = 6`nmemory_mib = 8192") { throw 'FAIL installed-processors-without-final-newline' }
    if ((Set-RunnerVmProcessors "memory_mib = 8192`nvm_processors = 6" '') -cne "memory_mib = 8192`n") { throw 'FAIL installed-processors-remove-last-line' }
    foreach ($invalid in @("vm_processors = 'eight'`n", "vm_processors = 0x8`n", "'vm_processors' = 8`n", "vm_processors = 8`nvm_processors = 8`n")) {
        $failure = $null
        try { $null = Get-RunnerVmProcessors $invalid } catch { $failure = [string]$_ }
        if ($failure -notmatch 'at most one top-level decimal vm_processors') { throw "FAIL installed-processors-refuses-unreadable: $invalid" }
    }
    if (-not (Test-RunnerVmProcessorsSupport (Join-Path $PSScriptRoot 'hyperv.ps1'))) { throw 'FAIL this-release-knows-vm-processors' }
    # A script without the parameter stands for the runner released before it.
    if (Test-RunnerVmProcessorsSupport (Join-Path $PSScriptRoot 'uninstall.ps1')) { throw 'FAIL release-without-the-parameter-does-not-know-vm-processors' }
}
Write-Host 'PASS installed-processors-default-add-replace-remove-and-release-support'
$count++
if ($MemoryOnly) { Write-Host "PASS $count PowerShell parser/VM size checks"; return }
& "$PSScriptRoot\test_hosted.ps1"
& "$PSScriptRoot\test_isolation_monitor.ps1"
& "$PSScriptRoot\test_windows_updates.ps1"
$count += 3

function New-PeerHelloFixture([string]$Nonce, [int]$Version = 11) {
    $frameText = ConvertTo-Json -InputObject ([ordered]@{kind='hello'; nonce=$Nonce; version=$Version}) -Compress
    $framePayload = [Text.UTF8Encoding]::new($false, $true).GetBytes($frameText)
    $frameLength = $framePayload.Length
    $frame = [byte[]]::new($frameLength + 4)
    $frame[0] = [byte](($frameLength -shr 24) -band 0xff)
    $frame[1] = [byte](($frameLength -shr 16) -band 0xff)
    $frame[2] = [byte](($frameLength -shr 8) -band 0xff)
    $frame[3] = [byte]($frameLength -band 0xff)
    [Array]::Copy($framePayload, 0, $frame, 4, $frameLength)
    return ,$frame
}
if ($PeerHelloOnly) {
    . "$PSScriptRoot\qualify-peer.ps1"
    $nonce = '0123456789abcdef0123456789abcdef'
    $frame = New-PeerHelloFixture $nonce
    $null = Convert-RunnerPeerHello $frame $nonce
    Write-Host 'PASS peer-current-protocol-hello'
    $rejected = $false
    try { $null = Convert-RunnerPeerHello (New-PeerHelloFixture $nonce 10) $nonce } catch { $rejected = $true }
    if (-not $rejected) { throw 'FAIL peer-previous-protocol-hello-rejected' }
    Write-Host 'PASS peer-previous-protocol-hello-rejected'
    Write-Host "PASS $($count + 2) PowerShell parser/peer Hello checks"
    return
}
. "$PSScriptRoot\accounts.ps1"
. "$PSScriptRoot\service-definition.ps1"
& {
    $root = 'C:\Runner With Spaces'
    $plain = Get-RunnerServiceDefinition $root
    $expected = '"C:\Runner With Spaces\bin\motor-runner.exe" service --instance ally --state-root "C:\Runner With Spaces\state" --backend windows-vm --vm-config "C:\Runner With Spaces\vm.toml" --return-chunked-max-bytes 134217728 --return-budget-bytes 2147483648'
    if ($plain.binary -cne $expected) { throw 'FAIL returned-file-cap-and-budget-command' }
    if ($plain.binary -match '--metrics-') { throw 'FAIL metrics-default-off' }
    $flags = ' --metrics-push --metrics-endpoint https://metrics.example:8443 --metrics-host-id monitor-1'
    $enabled = Get-RunnerServiceDefinition $root 'https://metrics.example:8443' 'monitor-1'
    if ($enabled.binary -cne ($plain.binary + $flags)) { throw 'FAIL metrics-render-command' }
    foreach ($pair in @(
        @('https://metrics.example', ''), @('', 'monitor-1'),
        @('http://metrics.example', 'monitor-1'), @('https://metrics.example/path', 'monitor-1'),
        @('https://user@metrics.example', 'monitor-1'), @('https://metrics.example?x', 'monitor-1'),
        @('https://metrics.example#x', 'monitor-1'), @('https://metrics.example:99999', 'monitor-1'),
        @('https://metrics.example', 'bad id'), @('https://metrics.example', ('x' * 65)))) {
        $refused = $false
        try { $null = Get-RunnerServiceDefinition $root $pair[0] $pair[1] } catch { $refused = $true }
        if (-not $refused) { throw "FAIL metrics-invalid-pair: $pair" }
    }
    $settings = Get-RunnerMetricsSettings $enabled.binary
    $preserved = Get-RunnerServiceDefinition $root @settings
    if ($preserved.binary -cne $enabled.binary) { throw 'FAIL metrics-preserve' }
    if ((Set-RunnerMetricsCommand $enabled.binary '' '') -cne $plain.binary) { throw 'FAIL metrics-disable' }
    $replaced = Set-RunnerMetricsCommand $enabled.binary 'https://new.example' 'monitor-2'
    if ($replaced -cne ($plain.binary + ' --metrics-push --metrics-endpoint https://new.example --metrics-host-id monitor-2')) { throw 'FAIL metrics-replace' }
    function Get-ItemProperty { return [pscustomobject]@{ImagePath=$enabled.binary} }
    Assert-RunnerServiceCommand $enabled.binary
    $refused = $false
    try { Assert-RunnerServiceCommand $plain.binary } catch { $refused = $true }
    if (-not $refused) { throw 'FAIL metrics-verification-checks-flags' }
    Write-Host 'PASS metrics-default-render-validation-preserve-replace-disable-verification'
}
$count++
$count += & {
    $keyAst = (Get-Command Invoke-RunnerMetricsKey).ScriptBlock.Ast
    $commands = @($keyAst.FindAll({ param($node) $node -is [Management.Automation.Language.CommandAst] }, $true))
    $registration = @($commands | Where-Object { $_.GetCommandName() -eq 'Register-ScheduledTask' })
    $directKey = @($commands | Where-Object { $_.Extent.Text -match 'motor-runner\.exe.*\smetrics-key\b' })
    if ($registration.Count -ne 1 -or $registration[0].Extent.Text -notmatch '-User SYSTEM\b' -or $directKey.Count) { throw 'FAIL metrics-key-system-task-private-output-and-exit: key must run in a SYSTEM scheduled task, never as the caller' }
    if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT -and (-not $UpdateOnly -or $MetricsKeyOnly)) {
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        if (-not ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Run metrics-key fixtures in an elevated administrator shell' }
        if (-not $ScratchRoot) { $ScratchRoot = Join-Path (Get-Location).Path 'target\scratch' }
        $fixture = Join-Path $ScratchRoot ('metrics key %PATH% & fixture-' + [Guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Path "$fixture\bin","$fixture\state" -Force | Out-Null
        $fixtureKey = 'fixture-key-' + [Guid]::NewGuid().ToString('N')
        [IO.File]::WriteAllText("$fixture\state\key.txt", $fixtureKey)
        $captures = @()
        try {
            # The stand-in executable uses the real task identity and checks the
            # real arguments; Task Scheduler and filesystem ACLs are not mocked.
            Add-Type -OutputAssembly "$fixture\bin\motor-runner.exe" -OutputType ConsoleApplication -TypeDefinition @'
using System;
using System.IO;
using System.Security.Principal;
public static class MetricsKeyFixture {
    public static int Main(string[] args) {
        if (WindowsIdentity.GetCurrent().User.Value != "S-1-5-18") {
            Console.Error.WriteLine("fixture requires SYSTEM"); return 19;
        }
        if (args.Length != 5 || args[0] != "metrics-key" || args[1] != "--instance" || args[2] != "ally" || args[3] != "--state-root") {
            Console.Error.WriteLine("unexpected metrics-key arguments"); return 20;
        }
        string key = File.ReadAllText(Path.Combine(args[4], "key.txt"));
        if (File.Exists(Path.Combine(args[4], "fail"))) {
            Console.Error.WriteLine("fixture metrics failure " + key); return 23;
        }
        Console.WriteLine(key); return 0;
    }
}
'@
            $output = @(Invoke-RunnerMetricsKey $fixture)
            if ($output.Count -ne 1 -or $output[0] -cne $fixtureKey) { throw "FAIL metrics-key-system-task-private-output-and-exit: unexpected key output: $output" }
            [IO.File]::WriteAllText("$fixture\state\fail", '')
            $failure = $null
            try { Invoke-RunnerMetricsKey $fixture } catch { $failure = [string]$_ }
            if ($failure -notlike "*metrics-key failed with exit code 23:*fixture metrics failure $fixtureKey*") { throw "FAIL metrics-key-system-task-private-output-and-exit: $failure" }
        } finally {
            # Select only captures belonging to this fixture, even if another
            # operator printed a real key while the checks were running.
            $captures = @(Get-ChildItem 'C:\motor-runner-evidence' -Directory -Filter 'metrics-key-*' | Where-Object {
                $cmd = Join-Path $_.FullName 'run.cmd'
                (Test-Path -LiteralPath $cmd) -and ([IO.File]::ReadAllText($cmd).Contains($fixture.Replace('%', '%%')))
            })
            try {
                if ($captures.Count -ne 2) { throw "FAIL metrics-key-system-task-private-output-and-exit: expected two private captures, got $($captures.Count)" }
                foreach ($capture in $captures) {
                    foreach ($item in @($capture) + @(Get-ChildItem -LiteralPath $capture.FullName)) {
                        $acl = Get-Acl -LiteralPath $item.FullName
                        if ($item.PSIsContainer -and -not $acl.AreAccessRulesProtected) { throw 'FAIL metrics-key-system-task-private-output-and-exit: evidence DACL inherits access' }
                        $sids = @($acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]) | ForEach-Object { $_.IdentityReference.Value } | Sort-Object -Unique)
                        if (($sids -join ',') -cne 'S-1-5-18,S-1-5-32-544') { throw "FAIL metrics-key-system-task-private-output-and-exit: evidence accessible to $sids" }
                    }
                    $tasks = @(Get-ScheduledTask | Where-Object { $_.TaskName -like 'MotorRunnerMetricsKey-*' -and ($_.Actions.Arguments -join ' ').Contains($capture.FullName) })
                    if ($tasks.Count) { throw 'FAIL metrics-key-system-task-private-output-and-exit: scheduled task was not unregistered' }
                }
            } finally {
                foreach ($capture in $captures) { Remove-Item -LiteralPath $capture.FullName -Recurse -Force }
                Remove-Item -LiteralPath $fixture -Recurse -Force
            }
        }
    }
    Write-Host 'PASS metrics-key-system-task-private-output-and-exit'
    return 1
}
if ($MetricsKeyOnly) {
    Write-Host "PASS $count PowerShell parser/metrics checks"
    return
}
if ($UpdateOnly -and $UpdateCase -eq 'vm-present') {
    & {
        . "$PSScriptRoot\update-functions.ps1"
        function Get-VM { return [pscustomobject]@{Name='motor-ally-blocking-job'} }
        function Get-Service { return [pscustomobject]@{Status='Running'} }
        function Get-RunnerUpdateStatus { return [pscustomobject]@{running_jobs=@();queue_depth=0} }
        $failure = $null
        try { Assert-RunnerUpdateIdle 'unused-before-vm-refusal' } catch { $failure = [string]$_ }
        if ($failure -notmatch 'blocked by job VM\(s\): motor-ally-blocking-job') { throw "FAIL update-vm-present-refuses-before-writes: $failure" }
        Write-Host 'PASS update-vm-present-refuses-before-writes'
    }
    Write-Host "PASS $($count + 1) PowerShell parser/update fixture checks"
    return
}
if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) {
    $fixtureIdentity = [Security.Principal.WindowsIdentity]::GetCurrent()
    if (-not ([Security.Principal.WindowsPrincipal]$fixtureIdentity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Run the Windows update/ACL fixtures in an elevated administrator shell; -UpdateOnly -UpdateCase vm-present needs no elevation' }
    $count += & {
        . "$PSScriptRoot\parent-identity.ps1"
        . "$PSScriptRoot\update-functions.ps1"
        if (-not $ScratchRoot) { $ScratchRoot = Join-Path (Get-Location).Path 'target\scratch' }
        $fixture = Join-Path $ScratchRoot ('motor-update-' + [Guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Path $fixture -Force | Out-Null
        $script:updateStartMode = 'auto'
        function Set-Service {
            param([string]$Name, [string]$StartupType)
            if ($Name -cne 'MotorRunner' -or $StartupType -cne 'Disabled') { throw 'Unexpected fixture service configuration' }
            $script:updateStartMode = 'disabled'
        }
        $capabilityProbe = Join-Path $fixture 'capability-probe'
        New-Item -ItemType Directory -Path "$capabilityProbe\bin" -Force | Out-Null
        [IO.File]::WriteAllText("$capabilityProbe\bin\motor-runner.exe", 'not-an-executable')
        $capabilityFailure = $null
        try { Assert-RunnerQualificationCapable $capabilityProbe } catch { $capabilityFailure = [string]$_ }
        if ($capabilityFailure -notmatch 'cannot gate fleet admission' -or $capabilityFailure -notmatch 'Set-Service -Name MotorRunner -StartupType Automatic; Start-Service -Name MotorRunner' -or $script:updateStartMode -cne 'disabled') { throw "FAIL non-runnable-binary-has-no-gate-capability: $capabilityFailure" }
        Write-Host 'PASS non-runnable-binary-has-no-gate-capability'
        $script:updateServiceState = 'Running'
        $script:updateStops = 0
        $script:updateStarts = 0
        $script:updateSets = 0
        $script:updateVms = @()
        $script:updateJobs = @()
        $script:updateQueue = 0
        $script:updateFailNew = $false
        $script:updateReady = $true
        $script:updateRoot = ''
        $script:updateDefinition = $null
        $script:updateUnsupportedOld = $false
        $script:updateStartMemory = [Collections.Generic.List[string]]::new()
        $script:updateStartProcessors = [Collections.Generic.List[bool]]::new()
        # The payload files stand in for binaries. Only their version response is
        # simulated; filesystem protection and marker writes use the real helpers.
        function Get-RunnerQualificationGateVersion([string]$Root) {
            if ($script:updateUnsupportedOld -and [IO.File]::ReadAllText("$Root\bin\motor-runner.exe") -ceq 'old-runner') { return '' }
            return 'qualification-gate-v1'
        }
        function Import-Module([string]$Name) { if ($Name -cne 'Hyper-V') { throw "Unexpected fixture module $Name" } }
        function Get-VM { return $script:updateVms }
        function Get-Service { param([string]$Name) if ($Name -cne 'MotorRunner') { throw 'Unexpected fixture service' }; return [pscustomobject]@{Status=$script:updateServiceState} }
        function Stop-RunnerUpdateService { $script:updateStops++; $script:updateServiceState = 'Stopped' }
        $nativeFixtureCommand = ${function:Invoke-RunnerNative}
        $script:updateRecoveryCalls = [Collections.Generic.List[object]]::new()
        function Invoke-RunnerNative {
            param([string]$FilePath, [string[]]$ArgumentList, [string]$Operation, [string]$LogPath, [int]$TimeoutSeconds = 180)
            if ([IO.Path]::GetFileName($FilePath) -ieq 'sc.exe') {
                if ($Operation -notin @('configure runner service recovery', 'enable runner recovery on service failure')) { throw "Unexpected fixture SCM operation: $Operation" }
                $script:updateRecoveryCalls.Add($ArgumentList)
                return [pscustomobject]@{exit_code=0;stdout='';stderr=''}
            }
            & $nativeFixtureCommand @PSBoundParameters
        }
        function Start-Service {
            param([string]$Name)
            if (-not (Test-Path -LiteralPath "$script:updateRoot\state\ally\qualification-required")) { throw 'FAIL update-started-without-qualification-gate' }
            if ($script:updateStartMode -eq 'disabled') { throw 'FAIL update-started-disabled-service' }
            $script:updateStarts++
            $startConfig = [IO.File]::ReadAllText("$script:updateRoot\vm.toml")
            $script:updateStartMemory.Add((Get-RunnerVmMemoryField $startConfig).Value)
            $script:updateStartProcessors.Add([bool](Get-RunnerVmProcessorsLine $startConfig))
            if ($script:updateFailNew -and [IO.File]::ReadAllText("$script:updateRoot\bin\motor-runner.exe") -ceq 'new-runner') { throw 'fixture new service failed to start' }
            $script:updateServiceState = 'Running'
        }
        function Get-RunnerUpdateStatus {
            return [pscustomobject]@{running_jobs=$script:updateJobs; queue_depth=$script:updateQueue; health=[pscustomobject]@{windows_guest_agent=[pscustomobject]@{ready=$script:updateReady}}}
        }
        function Get-RunnerUpdateServiceDefinition { return $script:updateDefinition }
        function Set-RunnerUpdateServiceDefinition($Definition, [string]$LogPath) {
            $script:updateSets++; $script:updateDefinition = $Definition
            $script:updateStartMode = $Definition.start
        }
        $checks = 1
        try {
            foreach ($case in @('vm-present','job-present','queue-present','agent-mismatch','checksum-mismatch','swap','recover-disabled','start-failure','legacy-start-failure','readiness-failure','manual-rollback','legacy-manual-rollback','metrics-preserve','metrics-replace','metrics-disable','memory-replace','memory-rollback','processors-preserve','processors-add','processors-replace','processors-start-failure','processors-unsupported','processors-rollback','processors-rollback-supported')) {
                if ($UpdateCase -and $case -cne $UpdateCase) { continue }
                $caseRoot = Join-Path $fixture $case
                $installed = Join-Path $caseRoot 'installed'
                $bundle = Join-Path $caseRoot 'bundle'
                New-Item -ItemType Directory -Path "$installed\bin","$installed\state\ally\local-registry-cache","$installed\state\ally\mirrors","$installed\baselines","$installed\ssh","$installed\prep-toolchain\bin","$bundle\bin","$bundle\script\windows-runner","$bundle\script\hyperv-spike" -Force | Out-Null
                $nativeLog = Join-Path $caseRoot 'fixture-native.jsonl'
                Protect-RunnerPath $installed $nativeLog
                Protect-RunnerPath "$installed\bin" $nativeLog
                Protect-RunnerPath "$installed\state" $nativeLog
                Protect-RunnerPath "$installed\state\ally" $nativeLog
                # Stand-in for the SSH bridge account's read grant, which update must
                # keep. Real icacls refuses a SID that no account maps to (exit 1332),
                # so use the built-in Guests group: always present, otherwise absent here.
                $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\icacls.exe" -ArgumentList @("$installed\bin", '/grant:r', '*S-1-5-32-546:(OI)(CI)RX', '/Q') -Operation 'fixture bridge read access' -LogPath $nativeLog
                [IO.File]::WriteAllText("$installed\bin\motor-runner.exe", 'old-runner')
                # An update reads these scripts' parameters to learn whether the
                # release knows vm_processors; plain text stands for one that does not.
                $oldScript = 'old-script'
                $newScript = 'new-script'
                if ($case -like 'processors-*' -and $case -cne 'processors-unsupported') { $newScript = 'param([string]$VmProcessors) # new' }
                if ($case -eq 'processors-rollback-supported') { $oldScript = 'param([string]$VmProcessors) # old' }
                [IO.File]::WriteAllText("$installed\bin\hyperv.ps1", $oldScript)
                [IO.File]::WriteAllText("$installed\.motor-runner-root", 'motor-runner-hyperv-v1')
                [IO.File]::WriteAllText("$bundle\bin\motor-runner.exe", 'new-runner')
                [IO.File]::WriteAllText("$bundle\bin\motor-winagent.exe", 'sealed-agent')
                Copy-Item -LiteralPath "$bundle\bin\motor-winagent.exe" -Destination "$installed\bin\motor-winagent.exe"
                $hash = (Get-FileHash -LiteralPath "$bundle\bin\motor-winagent.exe" -Algorithm SHA256).Hash
                if ($case -eq 'agent-mismatch') { $hash = 'B' * 64 }
                $configTemplate = "guest_agent_sha256 = '$hash'`r`nhold_window = 'always'`r`nmemory_mib = {0} # VM startup memory`n"
                $expectedMemory = '12288'
                $processorsLine = "vm_processors = {0}`r`n"
                $expectedProcessors = if ($case -in @('processors-preserve','processors-replace','processors-rollback-supported')) { $processorsLine -f '6' } else { '' }
                # A new key goes directly above memory_mib, the template's last line.
                $configTemplate = $configTemplate.Replace('memory_mib', '{1}memory_mib')
                [IO.File]::WriteAllText("$installed\vm.toml", ($configTemplate -f $expectedMemory, $expectedProcessors))
                foreach ($name in @('hyperv.ps1','parent-identity.ps1','guest-agent-identity.ps1','guest-evidence.ps1','accounts.ps1','qualify.ps1','qualify-peer.ps1','uninstall.ps1','run-system.ps1','qualify-jobs.py','qualify-crash-dumps.ps1','update.ps1','update-functions.ps1','service-definition.ps1')) {
                    [IO.File]::WriteAllText("$bundle\script\windows-runner\$name", 'new-script')
                }
                [IO.File]::WriteAllText("$bundle\script\windows-runner\hyperv.ps1", $newScript)
                Copy-Item -LiteralPath "$PSScriptRoot\service-definition.ps1" -Destination "$bundle\script\windows-runner\service-definition.ps1" -Force
                foreach ($name in @('common.ps1','process.ps1')) { [IO.File]::WriteAllText("$bundle\script\hyperv-spike\$name", 'new-common-script') }
                Write-RunnerUpdateManifest $bundle
                if ($case -eq 'checksum-mismatch') { [IO.File]::WriteAllText("$bundle\bin\motor-runner.exe", 'corrupt-runner') }
                $preserved = @('state\ally\local-registry-cache\cache.bin','state\ally\mirrors\mirror.bin','state\parent-verified.json','baselines\ally-hvsock.vhdx','installation.json','ssh\authorized_keys','prep-toolchain\bin\cargo.exe')
                foreach ($path in $preserved) { [IO.File]::WriteAllText((Join-Path $installed $path), "keep-$path") }
                $preserved += 'vm.toml'
                $before = @{}
                foreach ($path in $preserved) {
                    $full = Join-Path $installed $path
                    $before[$path] = @([IO.File]::ReadAllText($full), (Get-Acl -LiteralPath $full).Sddl)
                }
                $binAcl = (Get-Acl -LiteralPath "$installed\bin").Sddl
                $script:updateRoot = $installed
                $script:updateServiceState = 'Running'
                $script:updateStartMode = 'auto'
                $script:updateStops = 0; $script:updateStarts = 0; $script:updateSets = 0
                $script:updateStartMemory.Clear(); $script:updateStartProcessors.Clear()
                $script:updateVms = @(); $script:updateJobs = @(); $script:updateQueue = 0
                $script:updateFailNew = $case -in @('start-failure','legacy-start-failure','processors-start-failure')
                $script:updateUnsupportedOld = $case -like 'legacy-*'
                $script:updateReady = $true
                $script:updateDefinition = [pscustomobject]@{binary='old-service-command';display_name='old-service';start='auto';dependencies=@('vmms');environment=@('HOME=old-home')}
                $script:updateRecoveryCalls.Clear()
                if ($case -eq 'recover-disabled') { $script:updateServiceState = 'Stopped'; $script:updateStartMode = 'disabled'; $script:updateDefinition.start = 'disabled' }
                if ($case -like 'metrics-*') { $script:updateDefinition.binary += ' --metrics-push --metrics-endpoint https://old.example --metrics-host-id old-monitor' }
                function Get-RunnerUpdateStatus {
                    return [pscustomobject]@{running_jobs=$script:updateJobs; queue_depth=$script:updateQueue; health=[pscustomobject]@{windows_guest_agent=[pscustomobject]@{ready=$script:updateReady}}}
                }
                if ($case -eq 'vm-present') { $script:updateVms = @([pscustomobject]@{Name='motor-ally-blocking-job'}) }
                if ($case -eq 'job-present') { $script:updateJobs = @([pscustomobject]@{job_id='blocking-job-id'}) }
                if ($case -eq 'queue-present') { $script:updateQueue = 1 }
                if ($case -eq 'readiness-failure') {
                    function Get-RunnerUpdateStatus {
                        $isOld = [IO.File]::ReadAllText("$script:updateRoot\bin\motor-runner.exe") -ceq 'old-runner'
                        return [pscustomobject]@{running_jobs=@();queue_depth=0;health=[pscustomobject]@{windows_guest_agent=[pscustomobject]@{ready=$isOld}}}
                    }
                }
                $failure = $null
                $options = @{}
                if ($case -eq 'metrics-replace') { $options = @{MetricsEndpoint='https://new.example'; MetricsHostId='new-monitor'} }
                if ($case -eq 'metrics-disable') { $options = @{DisableMetrics=$true} }
                if ($case -in @('memory-replace','start-failure')) { $options.MemoryMiB = '16384' }
                if ($case -in @('processors-add','processors-replace','processors-start-failure','processors-unsupported','processors-rollback')) { $options.VmProcessors = '8' }
                try { Invoke-RunnerHostUpdate -Root $installed -Bundle $bundle -ReadyTimeoutSeconds 1 @options } catch { $failure = [string]$_ }
                if ($case -in @('vm-present','job-present','queue-present','agent-mismatch','checksum-mismatch','processors-unsupported')) {
                    $expected = switch ($case) {
                        'vm-present' { 'blocked by job VM\(s\): motor-ally-blocking-job' }
                        'job-present' { 'blocked by MotorRunner job\(s\): blocking-job-id' }
                        'queue-present' { 'queued=1' }
                        'agent-mismatch' { 'a parent rebuild is required.*full uninstall/reinstall' }
                        'checksum-mismatch' { 'Release hash mismatch: bin/motor-runner.exe' }
                        'processors-unsupported' { 'always gives the job VM 4 processors; repeat the command without -VmProcessors' }
                    }
                    if ($failure -notmatch $expected -or $script:updateStops -or $script:updateStarts -or $script:updateSets -or (Test-Path -LiteralPath "$installed\payload-next") -or (Test-Path -LiteralPath "$installed\payload-backup") -or [IO.File]::ReadAllText("$installed\bin\motor-runner.exe") -cne 'old-runner') { throw "FAIL update-$case-refuses-before-writes: $failure" }
                } elseif ($case -eq 'legacy-start-failure') {
                    if ($failure -notmatch 'cannot gate fleet admission' -or $failure -notmatch 'Start-Service -Name MotorRunner' -or $script:updateServiceState -cne 'Stopped' -or $script:updateStartMode -cne 'disabled' -or $script:updateStarts -ne 1 -or [IO.File]::ReadAllText("$installed\bin\motor-runner.exe") -cne 'old-runner') { throw "FAIL update-legacy-rollback-left-stopped: $failure" }
                } elseif ($case -in @('start-failure','readiness-failure','processors-start-failure')) {
                    $expected = if ($case -like '*start-failure') { 'fixture new service failed to start' } else { 'did not report ready' }
                    if ($failure -notmatch $expected -or $failure -notmatch 'previous payload restored' -or $script:updateStarts -ne 2 -or $script:updateServiceState -cne 'Running' -or $script:updateDefinition.binary -cne 'old-service-command' -or [IO.File]::ReadAllText("$installed\bin\motor-runner.exe") -cne 'old-runner' -or [IO.File]::ReadAllText("$installed\bin\hyperv.ps1") -cne 'old-script') { throw "FAIL update-$case-rolls-back: $failure" }
                    if ($case -eq 'start-failure' -and ($script:updateStartMemory -join ',') -cne '16384,12288') { throw 'FAIL update-restores-installed-memory-before-restart' }
                    if ($case -eq 'processors-start-failure' -and ($script:updateStartProcessors -join ',') -cne 'True,False') { throw 'FAIL update-removes-new-processors-key-before-the-old-runner-restarts' }
                } else {
                    if ($failure -or [IO.File]::ReadAllText("$installed\bin\motor-runner.exe") -cne 'new-runner' -or [IO.File]::ReadAllText("$installed\bin\hyperv.ps1") -cne $newScript -or [IO.File]::ReadAllText("$installed\payload-previous\bin\motor-runner.exe") -cne 'old-runner' -or $script:updateServiceState -cne 'Running' -or $script:updateDefinition.binary -notlike '*motor-runner.exe* service *') { throw "FAIL update-$case-swap: $failure" }
                    if ((Get-Acl -LiteralPath "$installed\bin").Sddl -cne $binAcl) { throw "FAIL update-$case-preserves-bridge-acl" }
                    if ($script:updateStartMode -cne 'auto' -or $script:updateRecoveryCalls.Count -ne 2 -or ($script:updateRecoveryCalls[0] -join ' ') -cne 'failure MotorRunner reset= 86400 actions= restart/5000/restart/15000/restart/60000' -or ($script:updateRecoveryCalls[1] -join ' ') -cne 'failureflag MotorRunner 1') { throw "FAIL update-$case-restores-automatic-start-and-recovery" }
                    if ($case -eq 'metrics-preserve' -and -not $script:updateDefinition.binary.EndsWith(' --metrics-push --metrics-endpoint https://old.example --metrics-host-id old-monitor')) { throw 'FAIL update-metrics-preserve' }
                    if ($case -eq 'metrics-replace' -and -not $script:updateDefinition.binary.EndsWith(' --metrics-push --metrics-endpoint https://new.example --metrics-host-id new-monitor')) { throw 'FAIL update-metrics-replace' }
                    if ($case -eq 'metrics-disable' -and $script:updateDefinition.binary -match '--metrics-') { throw 'FAIL update-metrics-disable' }
                    foreach ($item in @(Get-Item -LiteralPath "$installed\bin") + @(Get-ChildItem -LiteralPath "$installed\bin" -Recurse)) {
                        if ((Get-Acl -LiteralPath $item.FullName).GetOwner([Security.Principal.SecurityIdentifier]).Value -cne 'S-1-5-32-544') { throw "FAIL update-$case-administrators-owner: $($item.FullName)" }
                    }
                    if ($case -eq 'memory-replace') { $expectedMemory = '16384' }
                    if ($case -in @('processors-add','processors-replace','processors-rollback')) { $expectedProcessors = $processorsLine -f '8' }
                    if ($case -in @('manual-rollback','memory-rollback','processors-rollback','processors-rollback-supported')) {
                        $options = @{}
                        if ($case -eq 'memory-rollback') { $expectedMemory = '8192'; $options.MemoryMiB = $expectedMemory }
                        Invoke-RunnerHostUpdate -Root $installed -Rollback -ReadyTimeoutSeconds 1 @options
                        if ([IO.File]::ReadAllText("$installed\bin\motor-runner.exe") -cne 'old-runner' -or [IO.File]::ReadAllText("$installed\payload-previous\bin\motor-runner.exe") -cne 'new-runner' -or $script:updateDefinition.binary -cne 'old-service-command') { throw 'FAIL update-manual-rollback-restores-previous-payload-and-service' }
                        if ($case -eq 'processors-rollback') {
                            if (($script:updateStartProcessors -join ',') -cne 'True,False') { throw 'FAIL update-rollback-removes-the-key-before-the-old-runner-starts' }
                            $expectedProcessors = ''
                        }
                    }
                    if ($case -eq 'legacy-manual-rollback') {
                        $rollbackFailure = $null
                        try { Invoke-RunnerHostUpdate -Root $installed -Rollback -ReadyTimeoutSeconds 1 } catch { $rollbackFailure = [string]$_ }
                        if ($rollbackFailure -notmatch 'cannot gate fleet admission' -or $script:updateStarts -ne 2 -or [IO.File]::ReadAllText("$installed\bin\motor-runner.exe") -cne 'new-runner') { throw "FAIL update-legacy-manual-rollback-refused: $rollbackFailure" }
                    }
                }
                if ($case -notin @('vm-present','job-present','queue-present','agent-mismatch','checksum-mismatch','processors-unsupported') -and -not (Test-Path -LiteralPath "$installed\state\ally\qualification-required")) { throw "FAIL update-$case-lost-qualification-gate" }
                foreach ($path in $preserved) {
                    $full = Join-Path $installed $path
                    if ($path -eq 'vm.toml') {
                        $expectedBytes = [Text.Encoding]::UTF8.GetBytes(($configTemplate -f $expectedMemory, $expectedProcessors))
                        if ([Convert]::ToBase64String([IO.File]::ReadAllBytes($full)) -cne [Convert]::ToBase64String($expectedBytes)) { throw "FAIL update-$case-vm-config-bytes" }
                    } elseif ([IO.File]::ReadAllText($full) -cne $before[$path][0]) { throw "FAIL update-$case-preserves-$path" }
                    if ((Get-Acl -LiteralPath $full).Sddl -cne $before[$path][1]) { throw "FAIL update-$case-preserves-$path-acl" }
                }
                Write-Host "PASS update-$case"
                $checks++
            }
        } finally {
            try { Remove-Item -LiteralPath $fixture -Recurse -Force } catch { Write-Warning "Fixture cleanup failed at ${fixture}: $_" -WarningAction Continue }
        }
        if ($UpdateCase -and -not $checks) { throw "Unknown update fixture case: $UpdateCase" }
        return $checks
    }
}
if ($UpdateOnly) { Write-Host "PASS $count PowerShell parser/update fixture checks"; return }
. "$PSScriptRoot\qualify-peer.ps1"
$root = Join-Path ([IO.Path]::GetTempPath()) ('motor-runner-script-tests-' + [Guid]::NewGuid())
New-Item $root -ItemType Directory | Out-Null
$script:effective = @('[Unicode]','Unicode=yes','[Version]','signature="$CHICAGO$"','Revision=1','[Privilege Rights]','SeBatchLogonRight = motor-prep,*S-1-5-32-544','SeDenyInteractiveLogonRight = *S-1-5-32-546')
# The old installation's policy export names motor-prep, so resolve it to the recorded SID.
$script:RunnerResolveTrusteeName = { param($name) if ($name -eq 'motor-prep') { 'S-1-5-21-111-222-333-1001' } else { throw "unknown account $name" } }
function global:secedit.exe {
    $cfg = $args[[array]::IndexOf($args,'/cfg') + 1]
    if ($args -contains '/export') { $script:effective | ForEach-Object { $_ -replace '\*S-1-5-21-111-222-333-1001','motor-prep' } | Set-Content -LiteralPath $cfg -Encoding Unicode }
    elseif ($args -contains '/configure') { $script:effective = @(Get-Content -LiteralPath $cfg) }
    else { throw 'Unexpected secedit operation in fixture' }
    $global:LASTEXITCODE = 0
}
$script:prepPresent = $true
$script:prepRemoved = $false
function global:Get-LocalUser { if ($script:prepPresent) { return [pscustomobject]@{ SID=[pscustomobject]@{Value='S-1-5-21-111-222-333-1001'} } }; return $null }
function global:Get-CimInstance { return @() }
function global:Remove-LocalUser { $script:prepRemoved = $true }
if ((Get-Command secedit.exe).CommandType -ne 'Function') { throw 'Policy fixture mock is not installed; refusing to run a real secedit command' }
try {
    $sid = 'S-1-5-21-111-222-333-1001'
    Remove-RunnerPrepAccount $root $sid
    if (-not $script:prepRemoved) { throw 'Legacy install retained its prep account' }
    if (($script:effective -join "`n") -match ([regex]::Escape($sid) + '|motor-prep')) { throw 'Legacy install retained prep batch rights' }
    if (($script:effective -join "`n") -notmatch 'SeBatchLogonRight = \*S-1-5-32-544') { throw 'Cleanup lost unrelated administrator rights' }
    Write-Host 'PASS legacy-install-removes-prep-account-rights'
    $count++
    $script:prepPresent = $false
    $script:prepRemoved = $false
    $script:effective = @('[Unicode]','Unicode=yes','[Version]','signature="$CHICAGO$"','Revision=1','[Privilege Rights]','SeBatchLogonRight = *S-1-5-32-544')
    Remove-RunnerPrepAccount $root $sid
    if ($script:prepRemoved -or (($script:effective -join "`n") -notmatch 'SeBatchLogonRight = \*S-1-5-32-544')) { throw 'Cleanup of an already-removed prep account was not idempotent' }
    Write-Host 'PASS already-removed-prep-account-cleanup-is-idempotent'
    $count++
    $rejected = $false
    try { Remove-RunnerBatchRights $root 'S-1-5-32-545' } catch { $rejected = $true }
    if (-not $rejected) { throw 'Policy cleanup accepted a broad Users group SID' }
    Write-Host 'PASS legacy-prep-cleanup-rejects-broad-group-sid'
    $count++
} finally {
    Remove-Item Function:\secedit.exe,Function:\Get-LocalUser,Function:\Get-CimInstance,Function:\Remove-LocalUser
    Remove-Item $root -Recurse -Force
}

if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) {
    & "$PSScriptRoot\test_hold.ps1" -ScratchRoot $ScratchRoot
    $count += 5
    $nativeFixtureRoot = Join-Path ([IO.Path]::GetTempPath()) ('motor-runner-native-tests-' + [Guid]::NewGuid())
    New-Item -ItemType Directory -Path $nativeFixtureRoot | Out-Null
    try {
        $nativeLog = Join-Path $nativeFixtureRoot 'native-commands.jsonl'
        $nativeScript = Join-Path $nativeFixtureRoot 'stderr-success.cmd'
        [IO.File]::WriteAllText($nativeScript, "@echo off`r`necho stderr-success-probe 1>&2`r`nexit /b 0`r`n", [Text.Encoding]::ASCII)
        $native = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\cmd.exe" -ArgumentList @('/d', '/c', $nativeScript) -Operation 'stderr-success-fixture' -LogPath $nativeLog
        if ($native.exit_code -ne 0 -or $native.stderr -notmatch 'stderr-success-probe' -or (Get-Content -LiteralPath $nativeLog -Raw) -notmatch 'stderr-success-probe') {
            throw 'FAIL native-command-exit-code-ignores-stderr-and-logs-it'
        }
        Write-Host 'PASS native-command-exit-code-ignores-stderr-and-logs-it'
        $count++

        $stdinScript = Join-Path $nativeFixtureRoot 'stdin-eof.ps1'
        [IO.File]::WriteAllText($stdinScript, '[Console]::In.ReadToEnd(); [Console]::Out.WriteLine("native-stdin-eof-probe")', [Text.UTF8Encoding]::new($false))
        $stdinResult = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-File',$stdinScript) -Operation 'native-empty-stdin-fixture' -LogPath $nativeLog -TimeoutSeconds 5
        if ($stdinResult.exit_code -ne 0 -or $stdinResult.stdout -notmatch 'native-stdin-eof-probe') {
            throw 'FAIL native-command-closes-empty-stdin-before-waiting'
        }
        Write-Host 'PASS native-command-closes-empty-stdin-before-waiting'
        $count++

        $timeoutScript = Join-Path $nativeFixtureRoot 'timeout.ps1'
        [IO.File]::WriteAllText($timeoutScript, 'Start-Sleep -Seconds 30', [Text.UTF8Encoding]::new($false))
        $timeoutStarted = [Diagnostics.Stopwatch]::StartNew()
        $timeoutError = $null
        try {
            $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-File',$timeoutScript) -Operation 'native-timeout-fixture' -LogPath $nativeLog -TimeoutSeconds 1
        } catch {
            $timeoutError = $_.Exception.Message
        }
        $timeoutRecords = @(Get-Content -LiteralPath $nativeLog | ForEach-Object { $_ | ConvertFrom-Json } | Where-Object operation -eq 'native-timeout-fixture')
        if ($timeoutError -notmatch 'Native command native-timeout-fixture timed out after 1 seconds' -or $timeoutStarted.Elapsed.TotalSeconds -gt 10 -or $timeoutRecords.Count -ne 1 -or -not $timeoutRecords[0].timed_out -or -not $timeoutRecords[0].termination_confirmed -or $timeoutRecords[0].process_id -le 0) {
            throw "FAIL native-command-timeout-kills-and-identifies-operation: $timeoutError"
        }
        Write-Host 'PASS native-command-timeout-kills-and-identifies-operation'
        $count++

        # A directory an elevated administrator creates on a client edition of
        # Windows is owned by that user; Protect-RunnerPath must leave it owned
        # by Administrators, or the runner and uninstaller refuse it.
        $ownedRoot = Join-Path $nativeFixtureRoot 'protected-owner'
        New-Item -ItemType Directory -Path $ownedRoot | Out-Null
        Protect-RunnerPath $ownedRoot $nativeLog
        $owner = (Get-Acl -LiteralPath $ownedRoot).GetOwner([Security.Principal.SecurityIdentifier]).Value
        if ($owner -ne 'S-1-5-32-544') { throw "FAIL protect-runner-path-sets-administrators-owner (owner $owner)" }
        Write-Host 'PASS protect-runner-path-sets-administrators-owner'
        $count++

        $sshBlock = "# BEGIN MOTOR RUNNER`r`nMatch User motor-ssh`r`n    ForceCommand C:/ProgramData/MotorRunner/bin/motor-runner.exe connect`r`nMatch all`r`n# END MOTOR RUNNER`r`n"
        $configFixture = Join-Path $nativeFixtureRoot 'sshd_config'
        $originalConfig = "Port 22`r`n# unrelated configuration`r`n"
        $configWithBlock = $originalConfig + $sshBlock
        [IO.File]::WriteAllText($configFixture, $configWithBlock, [Text.UTF8Encoding]::new($false))
        $rejectScript = Join-Path $nativeFixtureRoot 'sshd-reject.cmd'
        [IO.File]::WriteAllText($rejectScript, "@echo off`r`nexit /b 1`r`n", [Text.Encoding]::ASCII)
        $configRejected = $false
        try {
            $null = Remove-RunnerSshConfigBlock -ConfigPath $configFixture -LogPath $nativeLog -SshdPath "$env:SystemRoot\System32\cmd.exe" -SshdArguments @('/d', '/c', $rejectScript)
        } catch { $configRejected = $true }
        if (-not $configRejected -or [IO.File]::ReadAllText($configFixture) -cne $configWithBlock) { throw 'FAIL ssh-removal-validation-restores-original' }
        $removed = Remove-RunnerSshConfigBlock -ConfigPath $configFixture -LogPath $nativeLog -SshdPath "$env:SystemRoot\System32\cmd.exe" -SshdArguments @('/d', '/c', $nativeScript)
        if (-not $removed -or [IO.File]::ReadAllText($configFixture) -cne $originalConfig) { throw 'FAIL ssh-removal-preserves-unrelated-config' }
        Write-Host 'PASS ssh-removal-validation-restores-original-and-preserves-unrelated-config'
        $count++

        $partialRoot = Join-Path $nativeFixtureRoot 'partial-install'
        New-Item -ItemType Directory -Path $partialRoot | Out-Null
        $partialSid = 'S-1-5-21-111-222-333-1001'
        $sshHomeFixture = "C:\Users\motor-ssh.test-$([Guid]::NewGuid().ToString('N'))"
        if (Test-Path -LiteralPath $sshHomeFixture) { throw 'FAIL partial-install-test-profile-path-not-fresh' }
        $partialRecord = @{schema=1; root=$partialRoot; accounts=@{'motor-ssh'=$partialSid}; ssh_home=$sshHomeFixture}
        $partialRecordPath = Join-Path $partialRoot 'installation.json'
        [IO.File]::WriteAllText($partialRecordPath, (ConvertTo-Json -InputObject $partialRecord -Compress), [Text.UTF8Encoding]::new($false))
        $originalSshd = "Port 22`r`n"
        $ownedSshd = $originalSshd + $sshBlock
        $sshdConfig = Join-Path $partialRoot 'sshd_config'
        [IO.File]::WriteAllText($sshdConfig, $ownedSshd, [Text.UTF8Encoding]::new($false))
        $partialRecordRead = Get-Content -LiteralPath $partialRecordPath -Raw | ConvertFrom-Json
        if ($partialRecordRead.PSObject.Properties['ssh_block']) { throw 'FAIL partial-install-fixture-omits-late-ssh-block-flag' }
        $global:partialSshSid = $partialSid
        $global:partialSshAccountRemoved = $false
        $global:partialSshdRestarted = $false
        function global:Get-LocalUser {
            [CmdletBinding()]
            param([string]$Name)
            if ($Name -eq 'motor-ssh' -and -not $global:partialSshAccountRemoved) { return [pscustomobject]@{SID=[pscustomobject]@{Value=$global:partialSshSid}} }
            return $null
        }
        function global:Remove-LocalUser {
            param([string]$Name)
            if ($Name -eq 'motor-ssh') { $global:partialSshAccountRemoved = $true }
        }
        function global:Get-CimInstance { return @() }
        function global:Restart-Service {
            param([string]$Name)
            if ($Name -eq 'sshd') { $global:partialSshdRestarted = $true }
        }
        try {
            $keyLine = 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFixture fixture'
            $sshDirectory = Join-Path $partialRoot 'ssh'
            New-Item -Path "$sshHomeFixture\.ssh" -ItemType Directory -Force | Out-Null
            Set-Content -LiteralPath "$sshHomeFixture\.ssh\authorized_keys" -Value $keyLine
            New-Item -Path $sshDirectory -ItemType Directory | Out-Null
            Set-Content -LiteralPath "$sshDirectory\authorized_keys" -Value $keyLine
            $removedSshState = Remove-RunnerSshInstallState -Installation $partialRecordRead -SshdConfig $sshdConfig -LogPath $nativeLog -SshdPath "$env:SystemRoot\System32\cmd.exe" -SshdArguments @('/d', '/c', $nativeScript)
            if (-not $removedSshState -or [IO.File]::ReadAllText($sshdConfig) -cne $originalSshd -or -not $global:partialSshAccountRemoved -or -not $global:partialSshdRestarted) {
                throw 'FAIL partial-install-ssh-account-and-block-cleanup'
            }
            if ((Test-Path -LiteralPath $sshHomeFixture) -or (Test-Path -LiteralPath (Join-Path $partialRoot 'ssh'))) { throw 'FAIL ssh-cleanup-removes-old-and-hand-fixed-key-layouts' }
            $removedAgain = Remove-RunnerSshInstallState -Installation $partialRecordRead -SshdConfig $sshdConfig -LogPath $nativeLog -SshdPath "$env:SystemRoot\System32\cmd.exe" -SshdArguments @('/d', '/c', $nativeScript)
            if ($removedAgain -or [IO.File]::ReadAllText($sshdConfig) -cne $originalSshd) { throw 'FAIL ssh-cleanup-idempotent' }
            $freshRecord = [pscustomobject]@{schema=1; root=$partialRoot; accounts=[pscustomobject]@{}}
            New-Item -Path $sshDirectory -ItemType Directory | Out-Null
            Set-Content -LiteralPath "$sshDirectory\authorized_keys" -Value $keyLine
            $null = Remove-RunnerSshInstallState -Installation $freshRecord -SshdConfig $sshdConfig -LogPath $nativeLog
            if (Test-Path -LiteralPath (Join-Path $partialRoot 'ssh')) { throw 'FAIL ssh-cleanup-without-profile-record' }
            Write-Host 'PASS ssh-cleanup-old-hand-fixed-and-profile-free-layouts-is-idempotent'
            $count++
        } finally {
            Remove-Item Function:\Get-LocalUser,Function:\Remove-LocalUser,Function:\Get-CimInstance,Function:\Restart-Service
            Remove-Variable -Name partialSshAccountRemoved,partialSshdRestarted,partialSshSid -Scope Global -ErrorAction SilentlyContinue
            if (Test-Path -LiteralPath $sshHomeFixture) { Remove-Item -LiteralPath $sshHomeFixture -Recurse -Force }
        }
        Write-Host 'PASS partial-install-ssh-account-and-block-cleanup-without-ssh-block-record'
        $count++
    } finally { Remove-Item -LiteralPath $nativeFixtureRoot -Recurse -Force }
    . "$PSScriptRoot\guest-agent-identity.ps1"
    . "$PSScriptRoot\guest-evidence.ps1"
    $parentAgentHash = 'A' * 64
    $otherAgentHash = 'B' * 64
    if ((Get-RunnerProvisionedAgentHash "$parentAgentHash  motor-winagent.exe") -cne $parentAgentHash) { throw 'FAIL parent-agent-record-match' }
    if ((Get-RunnerProvisionedAgentHash "$otherAgentHash  motor-winagent.exe") -cne $otherAgentHash) { throw 'FAIL parent-agent-record-mismatch' }
    if (Get-RunnerProvisionedAgentHash $null) { throw 'FAIL parent-agent-record-missing' }
    Write-Host 'PASS parent-agent-record-match-mismatch-missing'
    $count++
    $identityFixture = Join-Path ([IO.Path]::GetTempPath()) ('motor-agent-identity-' + [Guid]::NewGuid())
    $identityVolumeVhdx = Join-Path $identityFixture 'volume-guid-fixture.vhdx'
    $identityVolumeMounted = $false
    New-Item -ItemType Directory -Path $identityFixture | Out-Null
    try {
        Import-Module Hyper-V
        # Keep a drive letter and GUID path together; the reader must not require Get-Volume.
        New-VHD -Path $identityVolumeVhdx -Dynamic -SizeBytes 128MB | Out-Null
        $volumeImage = Mount-VHD -Path $identityVolumeVhdx -Passthru
        $identityVolumeMounted = $true
        $volumeDisk = $volumeImage | Get-Disk
        $volumeDiskNumber = Get-RunnerPropertyValue $volumeDisk 'Number'
        if ($null -eq $volumeDiskNumber) { throw 'FAIL sealed-agent-volume-fixture-disk-number-missing' }
        $volumeDiskNumber = [int]$volumeDiskNumber
        Initialize-Disk -Number $volumeDiskNumber -PartitionStyle GPT | Out-Null
        $volumePartition = New-Partition -DiskNumber $volumeDiskNumber -UseMaximumSize -AssignDriveLetter
        Format-Volume -Partition $volumePartition -FileSystem NTFS -NewFileSystemLabel IdentityFixture -Confirm:$false | Out-Null
        $volumePartitionNumber = Get-RunnerPropertyValue $volumePartition 'PartitionNumber'
        if ($null -eq $volumePartitionNumber) { throw 'FAIL sealed-agent-volume-fixture-partition-number-missing' }
        $volumePartitionNumber = [int]$volumePartitionNumber
        $volumePartition = Get-Partition -DiskNumber $volumeDiskNumber -PartitionNumber $volumePartitionNumber
        $volumeBinding = Wait-RunnerDiagnosticVolume -DiskNumber $volumeDiskNumber -PartitionNumber $volumePartitionNumber -TimeoutSeconds 15
        $identityVolumePath = [string]$volumeBinding.volume_path
        $identityVolumeAccessPaths = @($volumeBinding.access_paths)
        $identityVolumeDriveLetter = [string](Get-RunnerPropertyValue $volumePartition 'DriveLetter')
        $guidAccessPaths = @($identityVolumeAccessPaths | Where-Object { Test-RunnerVolumeGuidPath ([string]$_) })
        $letterAccessPaths = @($identityVolumeAccessPaths | Where-Object { [string]$_ -match '\A[A-Z]:\\\z' })
        if ($guidAccessPaths.Count -ne 1 -or -not $identityVolumeDriveLetter -or $letterAccessPaths.Count -lt 1) {
            throw 'FAIL sealed-agent-volume-fixture-requires-a-letter-and-one-volume-guid-access-path'
        }
        [IO.Directory]::CreateDirectory([IO.Path]::Combine($identityVolumePath, 'Windows')) | Out-Null
        $identityVolumeRecord = [IO.Path]::Combine($identityVolumePath, 'build\provision\winagent.sha256')
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($identityVolumeRecord)) | Out-Null
        [IO.File]::WriteAllText($identityVolumeRecord, "$parentAgentHash  motor-winagent.exe`n", [Text.UTF8Encoding]::new($false))

        $global:identityFixtureParent = Join-Path $identityFixture 'parent.vhdx'
        $global:identityFixtureVolumePath = $identityVolumePath
        $global:identityFixtureDriveLetter = $identityVolumeDriveLetter
        $global:identityFixtureDismounted = $false
        $global:identityFixtureNeverGuidPath = $false
        $global:identityFixtureAccessPathQueries = 0
        $global:identityFixtureVolumeQueries = 0
        $global:identityFixtureAddCalls = 0
        $global:identityFixtureAccessPathTouched = $false
        [IO.File]::WriteAllText($global:identityFixtureParent, 'fixture VHDX')
        function global:Mount-VHD {
            [CmdletBinding()]
            param([string]$Path, [switch]$ReadOnly, [switch]$Passthru)
            if (-not $ReadOnly -or -not $Passthru) { throw 'Fixture requires read-only passthrough mount' }
            return [pscustomobject]@{Path=$Path}
        }
        function global:Get-Disk {
            [CmdletBinding()]
            param([Parameter(ValueFromPipeline=$true)]$InputObject)
            process { return [pscustomobject]@{Number=42; UniqueId='fixture-disk'; Location='fixture'} }
        }
        function global:Get-VHD {
            [CmdletBinding()]
            param([int]$DiskNumber)
            return [pscustomobject]@{Path=$global:identityFixtureParent; ParentPath='fixture-parent'}
        }
        function global:Get-Partition {
            [CmdletBinding()]
            param([int]$DiskNumber, [int]$PartitionNumber)
            $global:identityFixtureAccessPathQueries++
            $accessPaths = @([string]$global:identityFixtureDriveLetter + ':\')
            if (-not $global:identityFixtureNeverGuidPath -and $global:identityFixtureAccessPathQueries -ge 3) { $accessPaths += $global:identityFixtureVolumePath }
            return [pscustomobject]@{DiskNumber=42; PartitionNumber=1; DriveLetter=$global:identityFixtureDriveLetter; AccessPaths=$accessPaths; GptType='{ebd0a0a2-b9e5-4433-87c0-68b6b72699c7}'; Guid='fixture-partition'}
        }
        function global:Add-PartitionAccessPath {
            [CmdletBinding()]
            param([Parameter(ValueFromPipeline=$true)]$InputObject, [switch]$AssignDriveLetter)
            process { $global:identityFixtureAddCalls++ }
        }
        function global:Get-Volume {
            [CmdletBinding()]
            param($Partition, [string]$DriveLetter, [string[]]$Path)
            $global:identityFixtureVolumeQueries++
            return
        }
        if (@(Get-Volume -Partition $volumePartition).Count -ne 0) { throw 'FAIL sealed-agent-volume-fixture-Get-Volume-must-return-no-object' }
        $global:identityFixtureVolumeQueries = 0
        function global:Remove-PartitionAccessPath {
            [CmdletBinding()]
            param([Parameter(ValueFromPipeline=$true)]$InputObject, [string]$AccessPath)
            process { $global:identityFixtureAccessPathTouched = $true }
        }
        function global:Dismount-VHD {
            [CmdletBinding()]
            param([string]$Path)
            if ($global:identityFixtureAddCalls -ne 0 -or $global:identityFixtureAccessPathTouched) { throw 'Fixture access path was modified' }
            $global:identityFixtureDismounted = $true
        }
        try {
            $identityEvidence = Join-Path $identityFixture 'evidence'
            New-Item -ItemType Directory -Path $identityEvidence | Out-Null
            $hash = Get-RunnerSealedAgentHash $global:identityFixtureParent $identityEvidence 3
            $identity = Get-Content -LiteralPath (Join-Path $identityEvidence 'mounted-disk-identity.json') -Raw | ConvertFrom-Json
            $identityAccessPaths = @(Get-RunnerPropertyValue $identity 'partition_access_paths')
            $identityVolumeGuidPath = Get-RunnerPropertyValue $identity 'volume_guid_path'
            $identityDriveLetter = Get-RunnerPropertyValue $identity 'drive_letter'
            $fixtureLetterPath = [string]$global:identityFixtureDriveLetter + ':\'
            if ($hash -cne $parentAgentHash -or $global:identityFixtureAccessPathQueries -lt 3 -or $global:identityFixtureVolumeQueries -ne 0 -or $global:identityFixtureAddCalls -ne 0 -or $global:identityFixtureAccessPathTouched -or -not $global:identityFixtureDismounted -or $identityVolumeGuidPath -cne $identityVolumePath -or $identityDriveLetter -cne $global:identityFixtureDriveLetter -or $identityAccessPaths -notcontains $identityVolumePath -or $identityAccessPaths -notcontains $fixtureLetterPath) { throw 'FAIL sealed-agent-volume-wait-retries-and-reads-identity' }
            Write-Host 'PASS sealed-agent-volume-wait-retries-and-reads-identity'
            $count++

            $global:identityFixtureDriveLetter = 'F'
            $global:identityFixtureDismounted = $false
            $global:identityFixtureAccessPathQueries = 0
            $global:identityFixtureVolumeQueries = 0
            $hash = Get-RunnerSealedAgentHash $global:identityFixtureParent $identityEvidence 3
            $identity = Get-Content -LiteralPath (Join-Path $identityEvidence 'mounted-disk-identity.json') -Raw | ConvertFrom-Json
            $identityVolumeGuidPath = Get-RunnerPropertyValue $identity 'volume_guid_path'
            $identityDriveLetter = Get-RunnerPropertyValue $identity 'drive_letter'
            if ($hash -cne $parentAgentHash -or $global:identityFixtureAccessPathQueries -lt 3 -or $global:identityFixtureVolumeQueries -ne 0 -or $global:identityFixtureAddCalls -ne 0 -or $global:identityFixtureAccessPathTouched -or -not $global:identityFixtureDismounted -or $identityVolumeGuidPath -cne $identityVolumePath -or $identityDriveLetter -cne 'F') { throw 'FAIL sealed-agent-volume-ignores-existing-drive-letter' }
            Write-Host 'PASS sealed-agent-volume-ignores-existing-drive-letter'
            $count++

            $global:identityFixtureDismounted = $false
            $global:identityFixtureNeverGuidPath = $true
            $global:identityFixtureAccessPathQueries = 0
            $global:identityFixtureVolumeQueries = 0
            $failure = $null
            $expectedTimeout = $script:RunnerDiagnosticVolumeTimeoutFormat -f 1,42,1,$script:RunnerDiagnosticNoGuidPathMessage
            # Start without the previous case's record, so a stale volume path can't
            # satisfy or fail this check; under strict mode an absent property throws.
            $identityFile = Join-Path $identityEvidence 'mounted-disk-identity.json'
            Remove-Item -LiteralPath $identityFile -ErrorAction SilentlyContinue
            try { $null = Get-RunnerSealedAgentHash $global:identityFixtureParent $identityEvidence 1 } catch { $failure = [string]$_ }
            $recordedVolumePath = $null
            if (Test-Path -LiteralPath $identityFile) {
                $identity = Get-Content -LiteralPath $identityFile -Raw | ConvertFrom-Json
                $property = $identity.PSObject.Properties['volume_guid_path']
                if ($property) { $recordedVolumePath = $property.Value }
            }
            if ($failure -notlike ('*' + $expectedTimeout + '*') -or $global:identityFixtureVolumeQueries -ne 0 -or $global:identityFixtureAddCalls -ne 0 -or $global:identityFixtureAccessPathTouched -or -not $global:identityFixtureDismounted -or $recordedVolumePath) { throw "FAIL sealed-agent-volume-timeout-unmounts: $failure" }
            Write-Host 'PASS sealed-agent-volume-timeout-unmounts'
            $count++
        } finally {
            Remove-Item Function:\Mount-VHD,Function:\Get-Disk,Function:\Get-VHD,Function:\Get-Partition,Function:\Add-PartitionAccessPath,Function:\Remove-PartitionAccessPath,Function:\Dismount-VHD -ErrorAction SilentlyContinue
            Remove-Variable -Name identityFixtureParent,identityFixtureVolumePath,identityFixtureDriveLetter,identityFixtureDismounted,identityFixtureNeverGuidPath,identityFixtureAccessPathQueries,identityFixtureAddCalls,identityFixtureAccessPathTouched -Scope Global -ErrorAction SilentlyContinue
        }

        Dismount-VHD -Path $identityVolumeVhdx
        $identityVolumeMounted = $false
        $identityEvidence = Join-Path $identityFixture 'real-vhd-evidence'
        New-Item -ItemType Directory -Path $identityEvidence | Out-Null
        $global:identityFixtureVolumeQueries = 0
        $hash = Get-RunnerSealedAgentHash $identityVolumeVhdx $identityEvidence 15
        $identity = Get-Content -LiteralPath (Join-Path $identityEvidence 'mounted-disk-identity.json') -Raw | ConvertFrom-Json
        $actualVolumeGuidPath = Get-RunnerPropertyValue $identity 'volume_guid_path'
        $actualDriveLetter = Get-RunnerPropertyValue $identity 'drive_letter'
        $actualVolumePath = Get-RunnerPropertyValue $identity 'volume_path'
        $actualAccessPaths = @(Get-RunnerPropertyValue $identity 'partition_access_paths')
        $actualLetterPath = $identityVolumeDriveLetter + ':\'
        if ($hash -cne $parentAgentHash -or $global:identityFixtureVolumeQueries -ne 0 -or -not (Test-RunnerVolumeGuidPath $actualVolumeGuidPath) -or $actualDriveLetter -cne $identityVolumeDriveLetter -or $actualVolumePath -cne $identityVolumePath -or $actualAccessPaths -notcontains $identityVolumePath -or $actualAccessPaths -notcontains $actualLetterPath) { throw 'FAIL sealed-agent-volume-guid-path-real-vhd' }
        Write-Host 'PASS sealed-agent-volume-guid-path-real-vhd'
        $count++
    } finally {
        Remove-Item Function:\Mount-VHD,Function:\Get-Disk,Function:\Get-VHD,Function:\Get-Partition,Function:\Add-PartitionAccessPath,Function:\Get-Volume,Function:\Remove-PartitionAccessPath,Function:\Dismount-VHD -ErrorAction SilentlyContinue
        Remove-Variable -Name identityFixtureVolumeQueries -Scope Global -ErrorAction SilentlyContinue
        if ($identityVolumeMounted) { Dismount-VHD -Path $identityVolumeVhdx -ErrorAction SilentlyContinue }
        if (Test-Path -LiteralPath $identityVolumeVhdx) { Remove-Item -LiteralPath $identityVolumeVhdx -Force -ErrorAction SilentlyContinue }
        Remove-Item -LiteralPath $identityFixture -Recurse -Force -ErrorAction SilentlyContinue
    }
    . "$PSScriptRoot\parent-identity.ps1"
    $hypervPath = Join-Path $PSScriptRoot 'hyperv.ps1'
    $hypervTokens = $null
    $hypervErrors = $null
    $hypervAst = [Management.Automation.Language.Parser]::ParseFile($hypervPath, [ref]$hypervTokens, [ref]$hypervErrors)
    if ($hypervErrors.Count) { throw "FAIL parent-identity-guard-fixture-source-parse: $($hypervErrors | Out-String)" }
    $guards = @($hypervAst.FindAll({
        param($node)
        $node -is [Management.Automation.Language.AssignmentStatementAst] -and
        $node.Left -is [Management.Automation.Language.VariableExpressionAst] -and
        $node.Left.VariablePath.UserPath -ieq 'parentGuard' -and
        $node.Right.Extent.Text -match 'Open-RunnerVerifiedParent'
    }, $true) | Sort-Object { $_.Extent.StartOffset })
    if ($guards.Count -ne 2) {
        throw "FAIL parent-identity-guard-fixture-expected-two-assignments-found-$($guards.Count)"
    }
    if ($guards[0].Right.Extent.Text -notmatch '\$Parent\s+\$ParentSha256\s+\$parentRecord') {
        throw 'FAIL parent-identity-guard-fixture-Prepare-assignment-not-found'
    }
    if ($guards[1].Right.Extent.Text -notmatch '\$metadata\.parent\s+\$metadata\.sha256\s+\$parentRecord') {
        throw 'FAIL parent-identity-guard-fixture-Run-assignment-not-found'
    }
    Write-Host 'PASS parent-identity-guard-fixture-found-Prepare-and-Run-assignments'
    $count++
    $fixture = Join-Path ([IO.Path]::GetTempPath()) ('motor-parent-tests-' + [Guid]::NewGuid())
    New-Item $fixture -ItemType Directory | Out-Null
    $Parent = Join-Path $fixture 'parent.vhdx'
    $record = Join-Path $fixture 'parent-verified.json'
    $parentRecord = $record
    $parentGuard = $null
    $lifetimeGuard = $null
    $capability = 'S-1-15-3-1024-2268835264-3721307629-241982045-173645152-1490879176-104643441-2915960892-1612460704'
    $readAcl = [Security.AccessControl.FileSecurity]::new()
    $readSddl = "O:BAG:BAD:P(A;;FR;;;SY)(A;;FR;;;BA)(A;;FR;;;S-1-5-83-0)(A;;FR;;;$capability)"
    $readAcl.SetSecurityDescriptorSddlForm($readSddl)
    $writeAcl = [Security.AccessControl.FileSecurity]::new()
    $writeAcl.SetSecurityDescriptorSddlForm('O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)')
    function Set-FixtureParent([string]$Contents, [DateTime]$LastWrite) {
        if (Test-Path -LiteralPath $Parent) {
            Set-Acl -LiteralPath $Parent -AclObject $writeAcl
            [IO.File]::SetAttributes($Parent, [IO.FileAttributes]::Normal)
        }
        [IO.File]::WriteAllText($Parent, $Contents, [Text.UTF8Encoding]::new($false))
        [IO.File]::SetLastWriteTimeUtc($Parent, $LastWrite)
        [IO.File]::SetAttributes($Parent, [IO.FileAttributes]::ReadOnly)
        Set-Acl -LiteralPath $Parent -AclObject $readAcl
    }
    function Assert-FixtureRejected([string]$Name) {
        $rejected = $false
        try {
            $unexpected = Open-RunnerVerifiedParent $Parent $ParentSha256 $record
            $unexpected.Dispose()
        } catch {
            if ([string]$_ -notlike '*parent changed since verification; restart the service to re-verify*') { throw }
            $rejected = $true
        }
        if (-not $rejected) { throw "FAIL $Name : changed parent was accepted" }
        $reuseRejected = $false
        try { $null = Reuse-RunnerParentVerification $Parent $ParentSha256 $record } catch {
            if ([string]$_ -notlike '*parent changed since verification; restart the service to re-verify*') { throw }
            $reuseRejected = $true
        }
        if (-not $reuseRejected) { throw "FAIL $Name : reused parent record accepted" }
        Write-Host "PASS $Name"
        $script:count++
    }
    try {
        $lastWrite = [DateTime]::UtcNow.AddDays(-1)
        Set-FixtureParent 'original' $lastWrite
        $ParentSha256 = (Get-FileHash -LiteralPath $Parent -Algorithm SHA256).Hash
        $hashLog = Join-Path $fixture 'parent-hash.jsonl'
        $verification = Confirm-RunnerParentVerification $Parent $ParentSha256 $record $hashLog
        if ($verification.cache_hit) { throw 'FAIL parent-identity-record-written: missing record did not require verification' }
        if (-not (Test-Path -LiteralPath $record)) { throw 'FAIL parent-identity-record-written' }
        Write-Host 'PASS parent-identity-record-written'
        $count++
        $verification = Reuse-RunnerParentVerification $Parent $ParentSha256 $record
        if (-not $verification.cache_hit -or $verification.hash_duration_ms -ne 0) { throw 'FAIL parent-identity-reuses-valid-record-without-hashing' }
        Write-Host 'PASS parent-identity-reuses-valid-record-without-hashing'
        $count++
        $hashEvent = Get-Content -LiteralPath $hashLog -Raw | ConvertFrom-Json
        if ($hashEvent.event -ne 'parent-sha256' -or -not $hashEvent.hash_matches_configuration -or $hashEvent.hash_duration_ms -lt 0 -or -not $hashEvent.change_time_filetime) { throw 'FAIL parent-identity-startup-hash-duration-logged' }
        $recordData = Get-Content -LiteralPath $record -Raw | ConvertFrom-Json
        if ($recordData.schema -ne 2 -or -not $recordData.change_time_filetime) { throw 'FAIL parent-identity-change-time-recorded' }
        Write-Host 'PASS parent-identity-change-time-recorded'
        $count++
        Write-Host 'PASS parent-identity-startup-hash-duration-logged'
        $count++
        $verification = Confirm-RunnerParentVerification $Parent $ParentSha256 $record $hashLog
        if ($verification.cache_hit -or $verification.hash_duration_ms -lt 0 -or -not $verification.change_time_filetime) { throw 'FAIL parent-identity-startup-rehashes-existing-record' }
        $hashEvents = @(Get-Content -LiteralPath $hashLog | ForEach-Object { $_ | ConvertFrom-Json })
        if ($hashEvents.Count -ne 2 -or -not $hashEvents[1].hash_matches_configuration -or -not $hashEvents[1].change_time_filetime) { throw 'FAIL parent-identity-startup-rehashes-existing-record' }
        Write-Host 'PASS parent-identity-startup-rehashes-existing-record'
        $count++
        # Run the exact assignment from Prepare against the tiny sealed file.
        . ([scriptblock]::Create($guards[0].Extent.Text))
        $before = Get-RunnerParentIdentity $parentGuard
        $reader = [Motor.ParentFile]::Open($Parent)
        $reader.Dispose()
        $parentGuard.Dispose(); $parentGuard = $null
        Write-Host 'PASS parent-identity-unchanged-and-concurrent-reader'
        $count++

        foreach ($sddl in @($readSddl.Replace("(A;;FR;;;$capability)", "(A;;FRFW;;;$capability)"), ($readSddl + '(A;;FR;;;BU)'))) {
            $badAcl = [Security.AccessControl.FileSecurity]::new()
            $badAcl.SetSecurityDescriptorSddlForm($sddl)
            Set-Acl -LiteralPath $Parent -AclObject $badAcl
            $probe = [Motor.ParentFile]::Open($Parent)
            $rejected = $false
            try { Assert-RunnerFileAcl $probe -ParentFile } catch { $rejected = $true } finally {
                $probe.Dispose()
                Set-Acl -LiteralPath $Parent -AclObject $readAcl
            }
            if (-not $rejected) { throw 'FAIL parent-capability-read-only-and-no-other-grant' }
        }
        Write-Host 'PASS parent-capability-read-only-and-no-other-grant'
        $count++

        # Model the runner's lifetime guard, not just a per-job check. Make the
        # ACL writable so the failure proves sharing rather than access denial.
        $lifetimeGuard = [Motor.ParentFile]::Open($Parent)
        Set-Acl -LiteralPath $Parent -AclObject $writeAcl
        [IO.File]::SetAttributes($Parent, [IO.FileAttributes]::Normal)
        $denied = $false
        try {
            $writer = [IO.File]::Open($Parent, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, ([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
            try {
                $bytes = [Text.Encoding]::UTF8.GetBytes('modified')
                $writer.Write($bytes, 0, $bytes.Length)
            } finally { $writer.Dispose() }
        } catch {
            if (($_.Exception.GetBaseException().HResult -band 0xffff) -ne 32) { throw }
            $denied = $true
        } finally {
            [IO.File]::SetAttributes($Parent, [IO.FileAttributes]::ReadOnly)
            Set-Acl -LiteralPath $Parent -AclObject $readAcl
        }
        if (-not $denied) { throw 'FAIL parent-lifetime-guard-blocks-same-size-content-rewrite' }
        Write-Host 'PASS parent-lifetime-guard-blocks-same-size-content-rewrite'
        $count++
        # The parent is fresh under a GUID-named directory on every run. Do not
        # infer a ChangeTime update from the preceding sharing test's ACL writes:
        # they can finish within one filesystem timestamp tick. Repeatedly flip
        # Hidden to its opposite and back, preserving every original attribute,
        # until the held handle observes the change or the bounded window ends.
        $changeBefore = [Motor.ParentFile]::ChangeTime($lifetimeGuard)
        $changeAfter = $changeBefore
        $originalAttributes = [IO.File]::GetAttributes($Parent)
        $flippedAttributes = [IO.FileAttributes]([int]$originalAttributes -bxor [int][IO.FileAttributes]::Hidden)
        $changeClock = [Diagnostics.Stopwatch]::StartNew()
        try {
            Set-Acl -LiteralPath $Parent -AclObject $writeAcl
            do {
                [IO.File]::SetAttributes($Parent, $flippedAttributes)
                [IO.File]::SetAttributes($Parent, $originalAttributes)
                $changeAfter = [Motor.ParentFile]::ChangeTime($lifetimeGuard)
                if ($changeAfter -gt $changeBefore) { break }
                Start-Sleep -Milliseconds 25
            } while ($changeClock.ElapsedMilliseconds -lt 2000)
        } finally {
            [IO.File]::SetAttributes($Parent, $originalAttributes)
            Set-Acl -LiteralPath $Parent -AclObject $readAcl
        }
        $after = Get-RunnerParentIdentity $lifetimeGuard
        foreach ($key in $before.Keys) {
            if ($before[$key] -cne $after[$key]) { throw "FAIL ChangeTime-only fixture unexpectedly changed $key" }
        }
        if ($changeAfter -le $changeBefore) { throw 'FAIL ChangeTime-only fixture did not advance ChangeTime within 2 seconds of attribute flips' }
        $parentGuard = Open-RunnerVerifiedParent $Parent $ParentSha256 $record
        $parentGuard.Dispose(); $parentGuard = $null
        Write-Host 'PASS parent-identity-accepts-changetime-only-update'
        $count++
        $verification = Reuse-RunnerParentVerification $Parent $ParentSha256 $record
        if (-not $verification.cache_hit -or $verification.hash_duration_ms -ne 0) { throw 'FAIL parent-identity-reuse-ignores-changetime-only-update' }
        Write-Host 'PASS parent-identity-reuse-ignores-changetime-only-update'
        $count++

        $changeProbe = Join-Path $fixture 'same-size-change-probe.bin'
        [IO.File]::WriteAllText($changeProbe, 'original', [Text.UTF8Encoding]::new($false))
        $probe = [Motor.ParentFile]::Open($changeProbe)
        $probeBefore = [Motor.ParentFile]::ChangeTime($probe)
        $probe.Dispose()
        $probeLastWrite = [IO.File]::GetLastWriteTimeUtc($changeProbe)
        $probeAfter = $probeBefore
        $probeClock = [Diagnostics.Stopwatch]::StartNew()
        do {
            $contents = if (([IO.File]::ReadAllText($changeProbe) -ceq 'original')) { 'modified' } else { 'original' }
            [IO.File]::WriteAllText($changeProbe, $contents, [Text.UTF8Encoding]::new($false))
            [IO.File]::SetLastWriteTimeUtc($changeProbe, $probeLastWrite)
            $probe = [Motor.ParentFile]::Open($changeProbe)
            $probeAfter = [Motor.ParentFile]::ChangeTime($probe)
            $probe.Dispose()
            if ($probeAfter -gt $probeBefore) { break }
            Start-Sleep -Milliseconds 25
        } while ($probeClock.ElapsedMilliseconds -lt 2000)
        if ($probeAfter -le $probeBefore) { throw 'FAIL parent-identity-change-time-detects-same-size-rewrite-restored-lastwrite' }
        Write-Host 'PASS parent-identity-change-time-detects-same-size-rewrite-restored-lastwrite'
        $count++
        $lifetimeGuard.Dispose(); $lifetimeGuard = $null

        # The service is stopped here. Reuse applies the same identity-only
        # rule as Prepare/Run; the next service start's full hash rejects content
        # rewritten with the original size and LastWriteTime.
        Set-FixtureParent 'modified' $lastWrite
        $verification = Reuse-RunnerParentVerification $Parent $ParentSha256 $record
        if (-not $verification.cache_hit -or $verification.hash_duration_ms -ne 0) { throw 'FAIL parent-identity-reuse-uses-stable-identity-only' }
        Write-Host 'PASS parent-identity-reuse-uses-stable-identity-only'
        $count++
        $denied = $false
        try { $null = Confirm-RunnerParentVerification $Parent $ParentSha256 $record $hashLog } catch {
            if ([string]$_ -notlike '*parent SHA-256 mismatch*') { throw }
            $denied = $true
        }
        if (-not $denied -or (Test-Path -LiteralPath $record)) { throw 'FAIL parent-identity-startup-rehash-catches-same-size-rewrite-restored-lastwrite' }
        Write-Host 'PASS parent-identity-startup-rehash-catches-same-size-rewrite-restored-lastwrite'
        $count++

        Set-FixtureParent 'original' $lastWrite
        $ParentSha256 = (Get-FileHash -LiteralPath $Parent -Algorithm SHA256).Hash
        $null = Write-RunnerParentVerification $Parent $ParentSha256 $record
        Set-FixtureParent 'modified' $lastWrite.AddMinutes(1)
        Assert-FixtureRejected 'parent-identity-rejects-same-size-rewrite-with-changed-lastwrite'
        $metadata = @{parent=$Parent; sha256=$ParentSha256}
        $denied = $false
        try {
            . ([scriptblock]::Create($guards[1].Extent.Text))
            $parentGuard.Dispose(); $parentGuard = $null
        } catch {
            if ([string]$_ -notlike '*parent changed since verification; restart the service to re-verify*') { throw }
            $denied = $true
        }
        if (-not $denied) { throw 'FAIL parent-identity-run-rejects-change-before-boot' }
        Write-Host 'PASS parent-identity-run-rejects-change-before-boot'
        $count++
        $denied = $false
        try { $null = Confirm-RunnerParentVerification $Parent $ParentSha256 $record } catch {
            if ([string]$_ -notlike '*parent SHA-256 mismatch*') { throw }
            $denied = $true
        }
        if (-not $denied -or (Test-Path -LiteralPath $record)) { throw 'FAIL parent-identity-startup-rejects-changed-content' }
        Write-Host 'PASS parent-identity-startup-rejects-changed-content'
        $count++

        Set-FixtureParent 'original' $lastWrite
        $null = Write-RunnerParentVerification $Parent $ParentSha256 $record
        Set-Acl -LiteralPath $Parent -AclObject $writeAcl
        [IO.File]::SetAttributes($Parent, [IO.FileAttributes]::Normal)
        [IO.File]::SetLastWriteTimeUtc($Parent, $lastWrite.AddHours(1))
        [IO.File]::SetAttributes($Parent, [IO.FileAttributes]::ReadOnly)
        Set-Acl -LiteralPath $Parent -AclObject $readAcl
        Assert-FixtureRejected 'parent-identity-rejects-timestamp-change'
        $verification = Confirm-RunnerParentVerification $Parent $ParentSha256 $record
        if ($verification.cache_hit) { throw 'FAIL parent-identity-startup-refreshes-changed-identity' }
        $parentGuard = Open-RunnerVerifiedParent $Parent $ParentSha256 $record
        $parentGuard.Dispose(); $parentGuard = $null
        Write-Host 'PASS parent-identity-startup-refreshes-changed-identity'
        $count++

        Set-FixtureParent 'original' $lastWrite
        $null = Write-RunnerParentVerification $Parent $ParentSha256 $record
        $metadata = @{parent=$Parent; sha256=$ParentSha256}
        . ([scriptblock]::Create($guards[1].Extent.Text))
        $parentGuard.Dispose(); $parentGuard = $null
        Write-Host 'PASS parent-identity-run-rechecks-before-boot'
        $count++
        Remove-Item -LiteralPath $record -Force
        Assert-FixtureRejected 'parent-identity-rejects-missing-record'
        $null = Write-RunnerParentVerification $Parent $ParentSha256 $record
        Set-Content -LiteralPath $record -Value '{broken json' -Encoding ascii
        Assert-FixtureRejected 'parent-identity-rejects-unreadable-record'
        $verification = Confirm-RunnerParentVerification $Parent $ParentSha256 $record
        if ($verification.cache_hit) { throw 'FAIL parent-identity-startup-refreshes-unreadable-record' }
        Write-Host 'PASS parent-identity-startup-refreshes-unreadable-record'
        $count++
        $failed = $false
        try { Write-RunnerParentVerification $Parent ('0' * 64) $record } catch { $failed = $true }
        if (-not $failed -or (Test-Path -LiteralPath $record)) { throw 'FAIL parent-identity-failed-validation-invalidates-record' }
        Write-Host 'PASS parent-identity-failed-validation-invalidates-record'
        $count++

        # Use a writable file so a denied write proves sharing, not the sealed ACL.
        $sharingFile = Join-Path $fixture 'sharing.bin'
        [IO.File]::WriteAllText($sharingFile, 'sharing')
        $parentGuard = [Motor.ParentFile]::Open($sharingFile)
        foreach ($access in @([IO.FileAccess]::ReadWrite, [IO.FileAccess]::Write)) {
            $denied = $false
            try {
                $writer = [IO.File]::Open($sharingFile, [IO.FileMode]::Open, $access, [IO.FileShare]::ReadWrite)
                $writer.Dispose()
            } catch { $denied = $true }
            if (-not $denied) { throw 'FAIL parent-guard-denies-write-and-delete: write admitted' }
        }
        $denied = $false
        try { [IO.File]::Delete($sharingFile) } catch { $denied = $true }
        if (-not $denied) { throw 'FAIL parent-guard-denies-write-and-delete: delete admitted' }
        $parentGuard.Dispose(); $parentGuard = $null
        $writer = [IO.File]::Open($sharingFile, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::ReadWrite)
        $denied = $false
        try { $unexpected = [Motor.ParentFile]::Open($sharingFile); $unexpected.Dispose() } catch { $denied = $true } finally { $writer.Dispose() }
        if (-not $denied) { throw 'FAIL parent-guard-refuses-existing-writer' }
        [IO.File]::Delete($sharingFile)
        Write-Host 'PASS parent-guard-denies-write-and-delete-and-refuses-existing-writer'
        $count++

        # Run the production peer evidence validators with synthetic VM logs.
        $peerNonce = '0123456789abcdef0123456789abcdef'
        $nonce = $peerNonce
        $victimVm = [Guid]'11111111-2222-3333-4444-555555555555'
        $attackerVm = [Guid]'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee'
        $frame = New-PeerHelloFixture $nonce
        $null = Convert-RunnerPeerHello $frame $nonce
        $peerStart = [DateTimeOffset]::Parse('2026-10-22T10:00:00Z')
        $peerTimeline = [ordered]@{
            hello_validated=$true; victim_start_ms=1000; boot_observed_ms=2000
            attacker_start_ms=22000; proof_observed_ms=23000; host_connect_ms=24000
            hello_ms=25000; settled_ms=85000; victim_start_utc=$peerStart.ToString('o')
            boot_utc=$peerStart.AddSeconds(1).ToString('o')
            boot_observed_utc=$peerStart.AddSeconds(2).ToString('o')
            attacker_start_utc=$peerStart.AddSeconds(22).ToString('o')
            proof_observed_utc=$peerStart.AddSeconds(23).ToString('o')
            host_connect_utc=$peerStart.AddSeconds(24).ToString('o')
            hello_utc=$peerStart.AddSeconds(25).ToString('o')
            boot_event_id=18601; boot_record_id=42; boot_vm_id=$victimVm.ToString('D')
            victim_vm_id=$victimVm.ToString('D'); attacker_vm_id=$attackerVm.ToString('D')
            hello_nonce=$peerNonce
        }
        $peerProof = @([pscustomobject]@{target=$victimVm.ToString('D'); transport_connected=$false})
        $peerLog = "boot nonce=$peerNonce`nhvsock listening`nhvsock refused peer vm_id=e0e16197dd564a1091955ee7a155a838`nhvsock accepted peer vm_id=a42e7cdad03f480c9cc2a4de20abb878`n"
        $peerResult = Assert-RunnerPeerEvidence $nonce $victimVm $attackerVm $peerProof $peerTimeline $peerLog
        if ($peerResult -ne 'cross-vm-attempt-did-not-consume-single-listener') { throw 'FAIL peer-false-with-final-hello-and-single-parent-accept' }
        Write-Host 'PASS peer-false-with-final-hello-and-single-parent-accept'
        $count++
        function Assert-PeerFixtureFailure([string]$Name, [scriptblock]$Action) {
            $rejected = $false
            try { & $Action | Out-Null } catch { $rejected = $true }
            if (-not $rejected) { throw "FAIL $Name" }
            Write-Host "PASS $Name"
            $script:count++
        }
        function Copy-PeerTimeline($Timeline) {
            $copy = [ordered]@{}
            foreach ($key in $Timeline.Keys) { $copy[$key] = $Timeline[$key] }
            return $copy
        }
        $badTimeline = Copy-PeerTimeline $peerTimeline
        $badTimeline['hello_validated'] = $false
        Assert-PeerFixtureFailure 'peer-host-hello-failure-is-unproven' {
            Assert-RunnerPeerEvidence $peerNonce $victimVm $attackerVm $peerProof $badTimeline $peerLog
        }
        $badTimeline = Copy-PeerTimeline $peerTimeline
        $badTimeline['attacker_start_ms'] = 21999
        $badTimeline['attacker_start_utc'] = $peerStart.AddMilliseconds(21999).ToString('o')
        Assert-PeerFixtureFailure 'peer-attacker-before-boot-margin-is-unproven' {
            Assert-RunnerPeerEvidence $peerNonce $victimVm $attackerVm $peerProof $badTimeline $peerLog
        }
        $connectedProof = @([pscustomobject]@{target=$victimVm.ToString('D'); transport_connected=$true})
        Assert-PeerFixtureFailure 'peer-connected-attacker-needs-native-refusal' {
            Assert-RunnerPeerEvidence $peerNonce $victimVm $attackerVm $connectedProof $peerTimeline $peerLog
        }
        $noLoopback = $peerLog.Replace("hvsock refused peer vm_id=e0e16197dd564a1091955ee7a155a838`n", '')
        Assert-PeerFixtureFailure 'peer-requires-native-loopback-refusal' {
            Assert-RunnerPeerEvidence $peerNonce $victimVm $attackerVm $peerProof $peerTimeline $noLoopback
        }
        $nonParent = $peerLog.Replace('a42e7cdad03f480c9cc2a4de20abb878', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb')
        Assert-PeerFixtureFailure 'peer-rejects-non-parent-accept' {
            Assert-RunnerPeerEvidence $peerNonce $victimVm $attackerVm $peerProof $peerTimeline $nonParent
        }

        function New-PeerBootXml([Guid]$VmId, [string]$SystemTime, [long]$RecordId) {
            return "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System><EventID>18601</EventID><Channel>Microsoft-Windows-Hyper-V-Worker-Admin</Channel><TimeCreated SystemTime='$SystemTime'/><EventRecordID>$RecordId</EventRecordID></System><UserData><VmlEventLog><VmId>$VmId</VmId></VmlEventLog></UserData></Event>"
        }
        function New-PeerEvent([long]$RecordId, [string]$Xml) {
            $event = [pscustomobject]@{RecordId=$RecordId; Xml=$Xml}
            $event | Add-Member -MemberType ScriptMethod -Name ToXml -Value { $this.Xml }
            return $event
        }
        Initialize-RunnerPeerSocket
        $upperXml = New-PeerBootXml $victimVm $peerStart.AddSeconds(1).ToString('o') 42
        $upperXml = $upperXml.Replace($victimVm.ToString('D'), $victimVm.ToString('D').ToUpperInvariant())
        $bootXml = $upperXml
        $since = $peerStart.UtcDateTime
        if (-not (Get-RunnerPeerBootMatch $bootXml $victimVm $since)) { throw 'FAIL peer-boot-uppercase-userdata-guid-matches' }
        Write-Host 'PASS peer-boot-uppercase-userdata-guid-matches'
        $count++
        $otherXml = New-PeerBootXml $attackerVm $peerStart.AddSeconds(1).ToString('o') 43
        if ($null -ne (Get-RunnerPeerBootMatch $otherXml $victimVm $peerStart.UtcDateTime)) { throw 'FAIL peer-boot-different-vm-is-rejected' }
        Write-Host 'PASS peer-boot-different-vm-is-rejected'
        $count++
        $oldXml = New-PeerBootXml $victimVm $peerStart.AddSeconds(-5).ToString('o') 44
        if ($null -ne (Get-RunnerPeerBootMatch $oldXml $victimVm $peerStart.UtcDateTime)) { throw 'FAIL peer-boot-event-before-start-is-rejected' }
        Write-Host 'PASS peer-boot-event-before-start-is-rejected'
        $count++
        $script:peerBootPoll = 0
        # A real event's RecordId equals the EventRecordID in its XML, which is
        # what the match reports, so each fixture event carries its XML's id.
        $script:peerBootUnrelated = New-PeerEvent 43 $otherXml
        $script:peerBootCurrent = New-PeerEvent 42 $upperXml
        function global:Get-WinEvent {
            [CmdletBinding()]
            param([hashtable]$FilterHashtable)
            $script:peerBootPoll++
            if ($script:peerBootPoll -eq 1) { return $script:peerBootUnrelated }
            return $script:peerBootCurrent
        }
        $eventPath = Join-Path $fixture 'peer-boot-fixture.xml'
        $bootMatch = Wait-RunnerPeerBoot $victimVm $since $eventPath
        $queryEvidence = Get-Content -LiteralPath ($eventPath + '.queries.json') -Raw | ConvertFrom-Json
        if ($script:peerBootPoll -lt 2 -or $bootMatch.record_id -ne 42 -or $queryEvidence.queries.Count -lt 2) { throw 'FAIL peer-boot-polls-past-unrelated-event-and-retains-queries' }
        Write-Host 'PASS peer-boot-polls-past-unrelated-event-and-retains-queries'
        $count++
        Remove-Item Function:\Get-WinEvent

        function global:Complete-SpikeNativeProcess($Monitor, [string]$Stdout, [string]$Stderr) {
            [IO.File]::WriteAllText($Stdout, '')
            [IO.File]::WriteAllText($Stderr, '')
            return [pscustomobject]@{exitCode=$script:peerMonitorExit; stdout=''; stderr=''}
        }
        function New-MonitorFixture([int]$ExitAfterWaits, [int]$ProcessId) {
            $process = [pscustomobject]@{Id=$ProcessId; Waits=0; ExitAfterWaits=$ExitAfterWaits; Killed=$false}
            $process | Add-Member -MemberType ScriptMethod -Name WaitForExit -Value {
                param([int]$Milliseconds)
                $this.Waits++
                return $this.Waits -ge $this.ExitAfterWaits
            }
            $process | Add-Member -MemberType ScriptMethod -Name Kill -Value { $this.Killed = $true }
            return [pscustomobject]@{job="fixture-$ProcessId"; process=$process}
        }
        $script:peerMonitorExit = 137
        $monitorStatus = Stop-RunnerPeerMonitor (New-MonitorFixture 2 43210) $fixture 'fixture boot-gate failure'
        if (-not $monitorStatus.forced -or -not $monitorStatus.terminated -or $monitorStatus.reason -notmatch 'fixture boot-gate failure' -or -not (Test-Path (Join-Path $fixture 'peer-monitor-43210.status.json'))) { throw 'FAIL peer-monitor-intentional-kill-retains-reason-with-empty-output' }
        Write-Host 'PASS peer-monitor-intentional-kill-retains-reason-with-empty-output'
        $count++
        $script:peerMonitorExit = 7
        $monitorStatus = Stop-RunnerPeerMonitor (New-MonitorFixture 1 43211) $fixture $null
        if (-not $monitorStatus.terminated -or $monitorStatus.failure -notmatch 'Run monitor exited nonzero') { throw 'FAIL peer-monitor-unexpected-nonzero-has-explicit-reason' }
        Write-Host 'PASS peer-monitor-unexpected-nonzero-has-explicit-reason'
        $count++
        $monitorStatus = Stop-RunnerPeerMonitor (New-MonitorFixture 99 43212) $fixture $null
        $qualifySource = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'qualify.ps1'))
        if ($monitorStatus.terminated -or $qualifySource -notmatch 'if \(-not \$status\.terminated\) \{ \$canRemove = \$false \}') { throw 'FAIL peer-monitor-unreaped-preserves-disks' }
        Write-Host 'PASS peer-monitor-unreaped-preserves-disks'
        $count++
        $primaryMessage = 'primary boot-gate failure'
        $observed = $null
        try { Assert-RunnerPeerCleanup ([IO.InvalidDataException]::new($primaryMessage)) @('secondary cleanup failure') } catch { $observed = $_.Exception.Message }
        if ($observed -cne $primaryMessage) { throw 'FAIL peer-cleanup-preserves-primary-boot-gate-error' }
        Write-Host 'PASS peer-cleanup-preserves-primary-boot-gate-error'
        $count++

        $qualifySource = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'qualify.ps1'))
        $helloCapture = $qualifySource.IndexOf('$timeline.hello_ms = $peerClock.ElapsedMilliseconds')
        $settleWait = $qualifySource.IndexOf('Wait-RunnerQualificationWindow $peerClock $timeline.hello_ms 60000')
        if ($helloCapture -lt 0 -or $settleWait -lt $helloCapture) { throw 'FAIL peer-settle-production-window-is-anchored-to-recorded-hello' }
        Write-Host 'PASS peer-settle-production-window-is-anchored-to-recorded-hello'
        $count++
        if ($qualifySource.IndexOf('$peerError = $_') -lt 0 -or $qualifySource.IndexOf('phase=$peerPhase; message=[string]$_') -lt 0) { throw 'FAIL peer-run-monitor-catch-retains-original-error-and-writes-reason' }
        Write-Host 'PASS peer-run-monitor-catch-retains-original-error-and-writes-reason'
        $count++
        Remove-Item Function:\Complete-SpikeNativeProcess,Function:\Get-WinEvent -ErrorAction SilentlyContinue
    } finally {
        if ($lifetimeGuard) { $lifetimeGuard.Dispose() }
        if ($parentGuard) { $parentGuard.Dispose() }
        if (Test-Path -LiteralPath $Parent) { Set-Acl -LiteralPath $Parent -AclObject $writeAcl }
        Remove-Item -LiteralPath $fixture -Recurse -Force
    }
} else {
    Write-Host 'SKIP native parent-identity fixtures: Windows and an elevated token are required'
}
Write-Host "PASS Windows runner PowerShell tests: $count checks; PowerShell=$($PSVersionTable.PSVersion)"
