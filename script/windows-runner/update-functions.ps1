# The bridge authenticates SCM's process ID, so a pipe planted while the service
# is stopped cannot supply a false idle or ready reply to the updater.
function Get-RunnerUpdateStatus([string]$Root) {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = "$Root\bin\motor-runner.exe"
    $info.Arguments = [string]::Join(' ', [string[]]@(@('connect','--instance','ally','--state-root',"$Root\state") | ForEach-Object { ConvertTo-RunnerNativeArgument $_ }))
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $info
    $started = $false
    try {
        $null = $process.Start()
        $started = $true
        $stderr = $process.StandardError.ReadToEndAsync()
        $clock = [Diagnostics.Stopwatch]::StartNew()
        function Send-UpdateFrame($Value) {
            $bytes = [Text.Encoding]::UTF8.GetBytes(($Value | ConvertTo-Json -Compress))
            $length = [BitConverter]::GetBytes([uint32]$bytes.Length)
            [Array]::Reverse($length)
            $process.StandardInput.BaseStream.Write($length, 0, 4)
            $process.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
            $process.StandardInput.BaseStream.Flush()
        }
        function Read-UpdateBytes([int]$Length) {
            $bytes = New-Object byte[] $Length
            $offset = 0
            while ($offset -lt $Length) {
                $read = $process.StandardOutput.BaseStream.ReadAsync($bytes, $offset, $Length - $offset)
                $remaining = [Math]::Max(1, 10000 - [int]$clock.ElapsedMilliseconds)
                if ($clock.ElapsedMilliseconds -ge 10000 -or -not $read.Wait($remaining)) { throw 'MotorRunner status timed out after 10 seconds' }
                $size = $read.Result
                if (-not $size) {
                    $detail = if ($stderr.IsCompleted) { $stderr.GetAwaiter().GetResult() } else { 'bridge stderr is still open' }
                    throw "MotorRunner bridge closed before status: $detail"
                }
                $offset += $size
            }
            return ,$bytes
        }
        function Read-UpdateFrame([string]$Kind) {
            while ($true) {
                $length = Read-UpdateBytes 4
                [Array]::Reverse($length)
                $size = [BitConverter]::ToUInt32($length, 0)
                if ($size -lt 1 -or $size -gt 1048576) { throw 'MotorRunner status frame exceeds protocol bounds' }
                $frame = [Text.Encoding]::UTF8.GetString((Read-UpdateBytes $size)) | ConvertFrom-Json
                if ($frame.type -eq $Kind) { return $frame }
                if ($frame.type -ne 'heartbeat') { throw "Unexpected MotorRunner reply: $($frame.type)" }
            }
        }
        Send-UpdateFrame @{type='hello'; protocol_version=1; started=$true; gate_jobs=$true}
        $hello = Read-UpdateFrame 'hello'
        if ($hello.protocol_version -ne 1 -or ($hello.platforms -join ',') -cne 'windows') { throw 'MotorRunner did not negotiate the Windows protocol' }
        Send-UpdateFrame @{type='status'}
        return Read-UpdateFrame 'status_reply'
    } finally {
        if ($started -and -not $process.HasExited) {
            # Windows refuses to terminate a process that is already exiting
            # ("Access is denied"), and the bridge exits on its own once it
            # has replied. Only a bridge that is still running is a failure.
            try { $process.Kill() } catch { if (-not $process.WaitForExit(5000)) { throw } }
            $null = $process.WaitForExit(5000)
        }
        $process.Dispose()
    }
}

function Assert-RunnerUpdateIdle([string]$Root) {
    $vms = @(Get-VM | Where-Object { $_.Name -like 'motor-ally-*' })
    if ($vms.Count) { throw "Host update blocked by job VM(s): $(($vms | ForEach-Object Name) -join ', '); remove them through the owned runner cleanup first" }
    $service = Get-Service -Name MotorRunner -ErrorAction Stop
    if ($service.Status -eq 'Stopped') { return }
    if ($service.Status -ne 'Running') { throw "Host update blocked by MotorRunner service state $($service.Status)" }
    $status = Get-RunnerUpdateStatus $Root
    if (@($status.running_jobs).Count -or $status.queue_depth -ne 0) {
        throw "Host update blocked by MotorRunner job(s): $(($status.running_jobs | ForEach-Object job_id) -join ', '); queued=$($status.queue_depth)"
    }
}

function Wait-RunnerUpdateReady([string]$Root, [int]$TimeoutSeconds) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $reason = 'service has not reported Windows readiness'
    while ($clock.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
        $service = Get-Service -Name MotorRunner -ErrorAction Stop
        if ($service.Status -notin @('Running','StartPending')) { throw "MotorRunner failed to start: $($service.Status)" }
        try {
            $status = Get-RunnerUpdateStatus $Root
            if ($status.health.windows_guest_agent.ready -eq $true) { return }
            $reason = 'Windows guest agent is not ready'
        } catch { $reason = [string]$_ }
        Start-Sleep -Milliseconds 500
    }
    throw "MotorRunner did not report ready within $TimeoutSeconds seconds: $reason"
}

function Stop-RunnerUpdateService {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $reason = ''
    while ($clock.Elapsed.TotalSeconds -lt 120) {
        $service = Get-Service -Name MotorRunner -ErrorAction Stop
        if ($service.Status -eq 'Stopped') { return }
        try { if ($service.Status -ne 'StopPending') { $service.Stop() } } catch { $reason = [string]$_ }
        Start-Sleep -Milliseconds 250
    }
    throw "MotorRunner did not stop within 120 seconds: $reason"
}

function Get-RunnerUpdateServiceDefinition {
    $key = Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\MotorRunner'
    $start = switch ($key.Start) { 2 { 'auto' } 3 { 'demand' } 4 { 'disabled' } default { throw 'Unexpected MotorRunner service start mode' } }
    return [pscustomobject]@{ binary=$key.ImagePath; display_name=$key.DisplayName; start=$start; dependencies=@($key.DependOnService); environment=@($key.Environment) }
}

function Set-RunnerUpdateServiceDefinition($Definition, [string]$LogPath) {
    # Reconfigure in place to preserve the service DACL and recovery policy.
    $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\sc.exe" -ArgumentList @('config','MotorRunner','binPath=', $Definition.binary, 'DisplayName=', $Definition.display_name, 'start=', $Definition.start, 'depend=', ($Definition.dependencies -join '/')) -Operation 'configure runner host payload' -LogPath $LogPath
    Set-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\MotorRunner' -Name Environment -Value ([string[]]$Definition.environment)
    Assert-RunnerServiceCommand $Definition.binary
}

function Assert-RunnerUpdateTree([string]$Path) {
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Reparse payload refused: $Path" }
    if ($item.PSIsContainer) {
        foreach ($child in @(Get-ChildItem -LiteralPath $Path -Force)) { Assert-RunnerUpdateTree $child.FullName }
    }
}

function Test-RunnerUpdateManifest([string]$Directory) {
    Assert-RunnerUpdateTree $Directory
    $manifest = Get-Content -LiteralPath "$Directory\manifest.json" -Raw | ConvertFrom-Json
    if ($manifest.schema -ne 1 -or -not @($manifest.files).Count) { throw 'Invalid release manifest' }
    $files = @{}
    foreach ($file in $manifest.files) {
        if ($file.path -notmatch '\A[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*\z' -or $file.path -match '(^|/)\.\.?(?:/|$)' -or $files.ContainsKey($file.path) -or $file.sha256 -notmatch '\A[0-9A-Fa-f]{64}\z') { throw "Unsafe or duplicate release manifest path: $($file.path)" }
        if ((Get-FileHash -LiteralPath (Join-Path $Directory $file.path) -Algorithm SHA256).Hash -ne $file.sha256) { throw "Release hash mismatch: $($file.path)" }
        $files[$file.path] = $file.sha256
    }
    return $files
}

function Set-RunnerUpdatePrivateFile([string]$Path) {
    $acl = [Security.AccessControl.FileSecurity]::new()
    $acl.SetSecurityDescriptorSddlForm('O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)')
    Set-Acl -LiteralPath $Path -AclObject $acl
}

function Write-RunnerUpdateManifest([string]$Directory) {
    $files = @(Get-ChildItem -LiteralPath $Directory -Recurse -File | ForEach-Object {
        @{ path=$_.FullName.Substring($Directory.Length + 1).Replace('\','/'); sha256=(Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash }
    })
    @{schema=1; files=$files} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath "$Directory\manifest.json" -Encoding UTF8
}

function Test-RunnerSshIndependent([string]$Binary) {
    try {
        $marker = & $Binary windows-no-ssh-version 2>$null
        return ($LASTEXITCODE -eq 0 -and [string]$marker -ceq 'windows-no-ssh-v1')
    } catch { return $false }
}

function Get-RunnerUpdateOwnershipRecord([string]$Root) {
    $path = "$Root\installation.json"
    Assert-RunnerUpdateTree $path
    $record = Get-Content -LiteralPath $path -Raw | ConvertFrom-Json
    if ($record.root -cne $Root -or $record.schema -ne 1 -or $null -eq $record.accounts) { throw 'Invalid installation ownership record' }
    return $record
}

function Remove-RunnerLegacySsh {
    param([string]$Root, [string]$SshdConfig)
    Assert-RunnerPrivateDirectory $Root
    if ((Get-Content -LiteralPath "$Root\.motor-runner-root" -Raw).Trim() -cne 'motor-runner-hyperv-v1') { throw 'Installed runner root marker is missing or invalid' }
    Assert-RunnerUpdateTree "$Root\bin"
    if (-not (Test-RunnerSshIndependent "$Root\bin\motor-runner.exe")) { throw 'The installed runner still requires SSH; update and qualify it before retiring SSH' }
    $record = Get-RunnerUpdateOwnershipRecord $Root
    $sidPath = "$Root\ssh-sid.txt"
    $recordFields = @('ssh_home', 'ssh_block')
    $hasRecordState = $record.accounts.PSObject.Properties['motor-ssh'] -or
        ($recordFields | Where-Object { $record.PSObject.Properties[$_] })
    $sshBlock = Get-RunnerSshConfigBlock $SshdConfig
    if (-not ($hasRecordState -or $sshBlock -or (Test-Path -LiteralPath $sidPath) -or (Test-Path -LiteralPath "$Root\ssh"))) {
        Write-Host 'No legacy runner SSH state to retire.'
        return
    }
    if (Test-Path -LiteralPath "$Root\state\ally\qualification-required") { throw 'Run full qualification and reopen runner admission before retiring SSH' }
    if ((Get-Service -Name MotorRunner).Status -ne 'Running') { throw 'Start the qualified runner before retiring SSH' }
    foreach ($path in @('payload-next','payload-backup','payload-retired')) {
        if (Test-Path -LiteralPath "$Root\$path") { throw "Incomplete host update at $Root\$path; resolve it before retiring SSH" }
    }
    if (Test-Path -LiteralPath $sidPath) { Assert-RunnerUpdateTree $sidPath }
    $stagedRecord = "$Root\installation.json.next"
    if (Get-Item -LiteralPath $stagedRecord -Force -ErrorAction SilentlyContinue) { throw "Inspect $stagedRecord before retrying SSH retirement" }
    $previous = "$Root\payload-previous"
    if (Test-Path -LiteralPath $previous) {
        Assert-RunnerPrivateDirectory $previous
        $null = Test-RunnerUpdateManifest $previous
        if (-not (Test-RunnerSshIndependent "$previous\bin\motor-runner.exe")) {
            # The previous executable cannot start after its SSH SID file is removed.
            Remove-Item -LiteralPath $previous -Recurse -Force
        }
    }
    $null = Remove-RunnerSshInstallState -Installation $record -SshdConfig $SshdConfig -LogPath "$Root\installation-native.jsonl"
    if (Test-Path -LiteralPath $sidPath) { Remove-Item -LiteralPath $sidPath -Force }
    $record.accounts.PSObject.Properties.Remove('motor-ssh')
    foreach ($field in $recordFields) { $record.PSObject.Properties.Remove($field) }
    # Create a new file without following a pre-existing path, then replace the record.
    $stream = [IO.File]::Open($stagedRecord, [IO.FileMode]::CreateNew)
    try {
        try {
            $encoding = [Text.UTF8Encoding]::new($true)
            $bom = $encoding.GetPreamble()
            $json = $encoding.GetBytes(($record | ConvertTo-Json -Depth 6))
            $stream.Write($bom, 0, $bom.Length)
            $stream.Write($json, 0, $json.Length)
        } finally { $stream.Dispose() }
        Set-RunnerUpdatePrivateFile $stagedRecord
        [IO.File]::Replace($stagedRecord, "$Root\installation.json", [NullString]::Value)
    } finally { if (Test-Path -LiteralPath $stagedRecord) { Remove-Item -LiteralPath $stagedRecord -Force } }
    Write-Host 'Retired the legacy runner SSH login.'
}

function Invoke-RunnerHostUpdate {
    param([string]$Root, [string]$Bundle, [switch]$Rollback, [int]$ReadyTimeoutSeconds = 300,
          [string]$MetricsEndpoint = '', [string]$MetricsHostId = '', [switch]$DisableMetrics,
          [ValidateSet('8192','9216','10240','11264','12288','13312','14336','15360','16384')][string]$MemoryMiB,
          [ValidateSet('4','5','6','7','8','9','10','11','12','13','14','15','16')][string]$VmProcessors,
          $HostSettings)
    . "$PSScriptRoot\service-definition.ps1"
    $null = Get-RunnerMetricsArguments $MetricsEndpoint $MetricsHostId
    if ($DisableMetrics -and ($MetricsEndpoint -or $MetricsHostId)) { throw 'DisableMetrics cannot be combined with metrics settings' }
    Assert-RunnerPrivateDirectory $Root
    if ((Get-Content -LiteralPath "$Root\.motor-runner-root" -Raw).Trim() -cne 'motor-runner-hyperv-v1') { throw 'Installed runner root marker is missing or invalid' }
    Assert-RunnerUpdateTree "$Root\bin"
    $next = "$Root\payload-next"
    $backup = "$Root\payload-backup"
    $previous = "$Root\payload-previous"
    $retired = "$Root\payload-retired"
    foreach ($path in @($next,$backup,$retired)) {
        if (Test-Path -LiteralPath $path) { throw "Incomplete host update at $path; preserve and inspect it before retrying" }
    }
    if (Test-Path -LiteralPath $previous) { Assert-RunnerPrivateDirectory $previous; Assert-RunnerUpdateTree $previous }
    Import-Module Hyper-V
    Assert-RunnerUpdateIdle $Root
    $configPath = "$Root\vm.toml"
    if ($MemoryMiB) { Assert-RunnerUpdateTree $configPath }
    $config = Get-Content -LiteralPath $configPath -Encoding UTF8 -Raw
    $agent = [regex]::Matches($config, '(?m)^guest_agent_sha256\s*=\s*[''"]([0-9A-Fa-f]{64})[''"]\s*\r?$')
    if ($agent.Count -ne 1) { throw 'Installed parent guest-agent identity is missing; rebuild the parent using the README full uninstall/reinstall path' }
    $newConfig = $null
    if ($MemoryMiB) {
        $field = Get-RunnerVmMemoryField $config
        if ($field.Value -cne $MemoryMiB) {
            $newConfig = $config.Remove($field.Index, $field.Length).Insert($field.Index, $MemoryMiB)
        }
    }
    if ($Rollback) {
        $source = $previous
        $files = Test-RunnerUpdateManifest $source
        $definition = Get-Content -LiteralPath "$source\service.json" -Raw | ConvertFrom-Json
        $payload = @{}
        foreach ($path in $files.Keys) { if ($path -like 'bin/*') { $payload[$path] = $path } }
    } else {
        $source = (Resolve-Path -LiteralPath $Bundle).Path
        $files = Test-RunnerUpdateManifest $source
        $payload = @{}
        foreach ($path in $files.Keys) { if ($path -match '^bin/[^/]+$') { $payload[$path] = $path } }
        foreach ($name in @('hyperv.ps1','parent-identity.ps1','guest-agent-identity.ps1','guest-evidence.ps1','accounts.ps1','qualify.ps1','qualify-peer.ps1','uninstall.ps1','run-system.ps1','qualify-jobs.py','qualify-crash-dumps.ps1','update.ps1','update-functions.ps1','service-definition.ps1')) {
            $payload["bin/$name"] = "script/windows-runner/$name"
        }
        if ($payload.ContainsKey('bin/motor-host.exe')) { $payload['bin/hosted.ps1'] = 'script/windows-runner/hosted.ps1' }
        foreach ($name in @('common.ps1','process.ps1')) { $payload["bin/$name"] = "script/hyperv-spike/$name" }
        foreach ($path in $payload.Values) { if (-not $files.ContainsKey($path)) { throw "Release manifest omits host payload: $path" } }
        . "$source\script\windows-runner\service-definition.ps1"
        $metrics = Get-RunnerMetricsSettings (Get-RunnerUpdateServiceDefinition).binary
        if ($DisableMetrics -or $MetricsEndpoint) { $metrics = @{MetricsEndpoint=$MetricsEndpoint; MetricsHostId=$MetricsHostId} }
        $definition = Get-RunnerServiceDefinition $Root @metrics
    }
    if ($Rollback -and ($DisableMetrics -or $MetricsEndpoint)) {
        $definition.binary = Set-RunnerMetricsCommand $definition.binary $MetricsEndpoint $MetricsHostId
    }
    foreach ($path in @('bin/motor-runner.exe','bin/motor-winagent.exe')) {
        if (-not $payload.ContainsKey($path) -or -not $files.ContainsKey($payload[$path])) { throw "Release manifest omits $path" }
    }
    $knowsProcessors = $payload.ContainsKey('bin/hyperv.ps1') -and (Test-RunnerVmProcessorsSupport (Join-Path $source $payload['bin/hyperv.ps1']))
    if ($VmProcessors -and -not $knowsProcessors) { throw 'This release always gives the job VM 4 processors; repeat the command without -VmProcessors' }
    $sizedConfig = if ($null -ne $newConfig) { $newConfig } else { $config }
    $removedProcessors = $null
    if ($knowsProcessors) {
        if ($VmProcessors) { $sizedConfig = Set-RunnerVmProcessors $sizedConfig $VmProcessors }
    } else {
        $line = Get-RunnerVmProcessorsLine $sizedConfig
        if ($line) { $removedProcessors = $line.Value; $sizedConfig = Set-RunnerVmProcessors $sizedConfig '' }
    }
    if ($sizedConfig -cne $config) {
        Assert-RunnerUpdateTree $configPath
        $newConfig = $sizedConfig
    }
    # This is the same sidecar hash the runner compares at startup. The parent
    # pin was read from its sealed provisioning record by the original install.
    $candidateAgent = $files[$payload['bin/motor-winagent.exe']]
    if ($candidateAgent -ine $agent[0].Groups[1].Value) { throw "Guest agent hash mismatch: release=$candidateAgent parent=$($agent[0].Groups[1].Value); a parent rebuild is required; use the README full uninstall/reinstall path" }
    $oldDefinition = Get-RunnerUpdateServiceDefinition
    $hasHostPayload = $payload.ContainsKey('bin/motor-host.exe')
    $previouslyEnrolled = $oldDefinition.binary -match ' --vm-tenant-channels '
    $installedHost = $null
    if ($hasHostPayload) {
        . "$PSScriptRoot\hosted.ps1"
        $installedHost = Get-InstalledMotorHost $Root $HostSettings
        if (-not $installedHost -and ($previouslyEnrolled -or $Rollback)) { throw 'Installed MotorHost identity is missing; restore its protected state before updating' }
        if ($installedHost) { $HostSettings = $installedHost.Settings }
        if (-not $HostSettings) { throw 'Migrating to this release requires -Accounts, -Endpoint and -HostId' }
        if ($Rollback -and -not ($definition.binary + ' ').Contains((Get-MotorHostRunnerFlags $installedHost.Sid) + ' ')) {
            throw 'Cannot roll back to a runner service definition without the installed MotorHost channels'
        }
        $ceiling = if ($MemoryMiB) { $MemoryMiB } else { (Get-RunnerVmMemoryField $config).Value }
    } elseif ($previouslyEnrolled -or $HostSettings) {
        throw 'Cannot update an enrolled runner or enroll with a release that omits motor-host.exe'
    }
    $binAcl = if ($Rollback) { Get-Acl -LiteralPath "$source\bin" } else { Get-Acl -LiteralPath "$Root\bin" }
    # All refusal checks above are read-only. Stage on the same volume so each
    # directory rename is atomic, without touching state, the parent or caches.
    New-Item -ItemType Directory -Path $next | Out-Null
    $log = "$next\native.jsonl"
    $stagedConfig = "$next\vm.toml"
    $savedConfig = "$next\vm.toml.original"
    $movedOld = $false
    $movedNew = $false
    $serviceStopped = $false
    $hostStopped = $false
    $hostStarting = $false
    $ready = $false
    $preserveRecovery = $false
    $oldContainer = $backup
    $previousRetired = $false
    try {
        Set-Content -LiteralPath $log -Value '' -Encoding UTF8
        Set-RunnerUpdatePrivateFile $log
        Protect-RunnerPath $next $log
        if ($null -ne $newConfig) {
            [IO.File]::WriteAllText($stagedConfig, $newConfig)
            Set-Acl -LiteralPath $stagedConfig -AclObject (Get-Acl -LiteralPath $configPath)
        }
        New-Item -ItemType Directory -Path "$next\bin" | Out-Null
        Protect-RunnerPath "$next\bin" $log
        foreach ($target in $payload.Keys) {
            $destination = Join-Path $next $target
            $null = New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force
            Copy-Item -LiteralPath (Join-Path $source $payload[$target]) -Destination $destination
            if ((Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash -ine $files[$payload[$target]]) { throw "Staged release hash mismatch: $target" }
        }
        # A rollback needs the saved payload's ACL. Drop the SSH grant only on
        # the new SSH-independent copy so the old payload remains usable.
        Set-Acl -LiteralPath "$next\bin" -AclObject $binAcl
        if (-not $Rollback -and (Test-Path -LiteralPath "$Root\ssh-sid.txt") -and
            (Test-RunnerSshIndependent "$next\bin\motor-runner.exe")) {
            $legacy = Get-RunnerUpdateOwnershipRecord $Root
            $sid = $legacy.accounts.PSObject.Properties['motor-ssh']
            if (-not $sid) { throw 'Legacy SSH grant lacks a recorded account SID' }
            $trustee = [Security.Principal.SecurityIdentifier]::new([string]$sid.Value)
            $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\icacls.exe" -ArgumentList @("$next\bin", '/remove:g', "*$($trustee.Value)", '/Q') -Operation 'remove legacy SSH grant from staged payload' -LogPath $log
        }
        $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\icacls.exe" -ArgumentList @("$next\bin", '/setowner', '*S-1-5-32-544', '/T', '/Q') -Operation 'set staged payload owners' -LogPath $log
        Assert-RunnerUpdateIdle $Root
        if ($installedHost -and $installedHost.WasRunning) {
            # Set before stopping: a stop that takes too long fails the update,
            # and the service still stops a moment later.
            $hostStopped = $true
            Stop-OwnedMotorHost
        }
        $serviceStopped = $true
        Stop-RunnerUpdateService
        Close-RunnerQualificationGate $Root
        # Catch a VM created after the last live status probe; never reconcile
        # or delete job resources as part of a host update.
        Assert-RunnerUpdateIdle $Root
        New-Item -ItemType Directory -Path $backup | Out-Null
        Protect-RunnerPath $backup $log
        $oldDefinition | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath "$backup\service.json" -Encoding UTF8
        Set-RunnerUpdatePrivateFile "$backup\service.json"
        Move-Item -LiteralPath "$Root\bin" -Destination "$backup\bin"
        $movedOld = $true
        Move-Item -LiteralPath "$next\bin" -Destination "$Root\bin"
        $movedNew = $true
        Write-RunnerUpdateManifest $backup
        Set-RunnerUpdatePrivateFile "$backup\manifest.json"
        if ($hasHostPayload) {
            $enrollment = Invoke-MotorHostEnrollment $Root $HostSettings $installedHost $log
            Grant-MotorHostRunnerStatus $enrollment.Sid $log
            if (-not $Rollback) { $definition.binary += Get-MotorHostRunnerFlags $enrollment.Sid }
        }
        Set-RunnerUpdateServiceDefinition $definition $log
        Assert-RunnerQualificationCapable $Root
        # Swap the config only while the service is stopped. Keep the exact
        # original for recovery until the new service has proved readiness.
        if ($null -ne $newConfig) { [IO.File]::Replace($stagedConfig, $configPath, $savedConfig) }
        Set-RunnerServiceRecovery $log
        Start-Service -Name MotorRunner -ErrorAction Stop
        Wait-RunnerUpdateReady $Root $ReadyTimeoutSeconds
        if ($hasHostPayload -and ($hostStopped -or -not $previouslyEnrolled)) {
            $hostStarting = $true
            Start-Service -Name MotorHost
        }
        if ($hasHostPayload -and -not $previouslyEnrolled) { Set-Service -Name MotorHost -StartupType Automatic }
        if (Test-Path -LiteralPath $previous) {
            Move-Item -LiteralPath $previous -Destination $retired
            $previousRetired = $true
        }
        Move-Item -LiteralPath $backup -Destination $previous
        $oldContainer = $previous
        $ready = $true
    } catch {
        $reason = [string]$_
        try {
            if ($hostStarting) {
                Stop-OwnedMotorHost
                if (-not $previouslyEnrolled) { Set-Service -Name MotorHost -StartupType Manual }
            }
            if ($movedOld) {
                Stop-RunnerUpdateService
                if (Test-Path -LiteralPath $savedConfig) {
                    if (Test-Path -LiteralPath $configPath) {
                        [IO.File]::Replace($savedConfig, $configPath, [NullString]::Value)
                    } else {
                        Move-Item -LiteralPath $savedConfig -Destination $configPath
                    }
                }
                if ($movedNew) { Move-Item -LiteralPath "$Root\bin" -Destination "$next\failed-bin" }
                Move-Item -LiteralPath "$oldContainer\bin" -Destination "$Root\bin"
                Set-RunnerUpdateServiceDefinition $oldDefinition $log
            }
            if ($serviceStopped) {
                Close-RunnerQualificationGate $Root
                Assert-RunnerQualificationCapable $Root
                Set-RunnerServiceRecovery $log
                Start-Service -Name MotorRunner -ErrorAction Stop
                Wait-RunnerUpdateReady $Root $ReadyTimeoutSeconds
            }
            if ($hostStopped) { Start-StoppedMotorHost }
            if (Test-Path -LiteralPath $oldContainer) { Remove-Item -LiteralPath $oldContainer -Recurse -Force }
            if ($previousRetired) { Move-Item -LiteralPath $retired -Destination $previous }
        } catch {
            $preserveRecovery = $true
            throw "Host update failed: $reason; automatic rollback also failed: $_; preserve $next, $oldContainer and $retired for manual recovery"
        }
        throw "Host update failed: $reason; previous payload restored (if swapped) and MotorRunner and MotorHost restarted (if stopped)"
    } finally {
        # Keep failed recovery material rather than removing the only copy of
        # a payload when rollback itself could not finish.
        if (-not $preserveRecovery -and -not $ready -and (Test-Path -LiteralPath $next)) { Remove-Item -LiteralPath $next -Recurse -Force }
    }
    if ($ready) {
        if ($hasHostPayload) { Write-MotorHostRegistration $enrollment $ceiling }
        foreach ($path in @($next,$retired)) {
            if (Test-Path -LiteralPath $path) {
                try { Remove-Item -LiteralPath $path -Recurse -Force } catch { Write-Warning "MotorRunner is ready, but scratch cleanup failed at $path; inspect it before the next update: $_" -WarningAction Continue }
            }
        }
        if ($removedProcessors) { Write-Host "Removed vm_processors = $removedProcessors from vm.toml: this release always gives the job VM 4 processors. Pass -VmProcessors $removedProcessors when you update to a release that supports it." }
        Write-Host "Host payload ready; fleet admission remains closed until full qualification passes. Previous payload retained at $previous; restore it with update.ps1 -Rollback."
    }
}
