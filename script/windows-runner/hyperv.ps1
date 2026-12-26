# Trusted control plane. Only installed, ACL-protected copies run as SYSTEM.
param(
    [Parameter(Mandatory)][ValidateSet('Validate','Prepare','Id','Run','Remove','Reconcile','Harvest','QualifyInspect','CacheUsage')][string]$Operation,
    [Parameter(Mandatory)][string]$Root,
    [string]$Job, [string]$Parent, [string]$ParentSha256, [string]$Cache,
    [string]$Nonce, [string]$PeerTargetsJson, [UInt64]$OverlayQuotaBytes = 42949672960,
    [ValidateSet('8192','9216','10240','11264','12288','13312','14336','15360','16384')][string]$MemoryMiB,
    [ValidateSet('4','5','6','7','8','9','10','11','12','13','14','15','16')][string]$VmProcessors,
    [switch]$LightweightHarvest, [switch]$ReuseVerifiedParent
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($Operation -eq 'Prepare' -and -not $PSBoundParameters.ContainsKey('MemoryMiB')) { throw 'Prepare requires -MemoryMiB from the installed runner configuration' }
if ($Operation -eq 'Prepare' -and -not $PSBoundParameters.ContainsKey('VmProcessors')) { throw 'Prepare requires -VmProcessors from the installed runner configuration' }
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
. "$PSScriptRoot\common.ps1"
. "$PSScriptRoot\parent-identity.ps1"
. "$PSScriptRoot\guest-evidence.ps1"
if ($Root -cne 'C:\ProgramData\MotorRunner' -or -not (Test-Path -LiteralPath "$Root\.motor-runner-root")) { throw 'Unowned runner root' }
foreach ($path in @('C:\ProgramData', $Root, "$Root\baselines", "$Root\state", "$Root\staging")) {
    if ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Reparse root refused: $path" }
}
foreach ($path in @($Root, "$Root\state", "$Root\state\ally", "$Root\state\ally\local-registry-cache", "$Root\staging")) {
    if (-not (Test-Path -LiteralPath $path -PathType Container)) { throw "Required private runner directory is missing: $path" }
    Assert-RunnerPrivateDirectory $path
}
Import-Module Hyper-V
$prefix = 'motor-ally-'
$owner = "MotorRunner:$Root"
$parentRecord = "$Root\state\parent-verified.json"
$ownershipRefusal = 'VM ownership mismatch; preserving it'
function Convert-RunnerPeerTargets([string]$Json) {
    if (-not $Json.TrimStart().StartsWith('[') -or -not $Json.TrimEnd().EndsWith(']')) { throw 'Peer targets must be a JSON array of UUID strings' }
    $decoded = ConvertFrom-Json -InputObject $Json
    $quoted = [Collections.Generic.List[string]]::new()
    foreach ($value in $decoded) {
        if ($value -isnot [string]) { throw 'Peer targets must be a flat JSON array of UUID strings' }
        $quoted.Add('"' + ([Guid]::Parse($value)).ToString('D') + '"')
    }
    # PowerShell 5.1 decorates Object[] passed to ConvertTo-Json with value/Count
    # and @(... ConvertFrom-Json) can nest arrays. Canonical UUIDs need no JSON
    # escaping, so join their quoted strings explicitly instead of serializing.
    return '[' + ($quoted -join ',') + ']'
}
function Job-Path([string]$Id) { return Join-Path "$Root\vm\jobs" $Id }
# -MustAnswer turns a failed question into an error. Without it a service that
# doesn't answer looks like a VM that isn't there.
function Owned-VM([string]$Id, [switch]$MustAnswer) {
    $whenFailing = 'SilentlyContinue'
    if ($MustAnswer) { $whenFailing = 'Stop' }
    $vm = Get-VM -Name "$prefix$Id" -ErrorAction $whenFailing
    if ($vm -and $vm.Notes -cne "$owner`:$Id") {
        # New-VM and Set-VM are separate calls. An off VM may survive a crash
        # between them; its prewritten journal and exact disk path bind it here.
        $directory = Job-Path $Id
        $disks = @(Get-VMHardDiskDrive -VM $vm)
        if ($vm.Notes -or -not (Test-Path -LiteralPath "$directory\job.json") -or $disks.Count -ne 1 -or $disks[0].Path -cne "$directory\os.vhdx") { throw $ownershipRefusal }
    }
    return $vm
}
function Evidence([string]$Id, [string]$Event, $Detail) {
    @{utc=[DateTime]::UtcNow.ToString('o'); job=$Id; event=$Event; detail=$Detail} | ConvertTo-Json -Compress -Depth 8 | Add-Content -LiteralPath "$Root\evidence\$Id.jsonl" -Encoding UTF8
}
# Whether the monitor writes this sample: the first, every change, and one a
# minute as a sign that it was still watching.
function Test-SampleDue([string]$State, $Last, [DateTime]$Now) {
    return (-not $Last) -or $Last.state -cne $State -or ($Now - $Last.utc).TotalSeconds -ge 60
}
$enhancedSessionRefusal = 'Enhanced Session Mode is turned on in the Hyper-V settings of this host; jobs need it off (Set-VMHost -EnableEnhancedSessionMode $false)'
# Returns why the VM may not run a job, or nothing. A question that Hyper-V
# doesn't answer is an error, not a reason.
function Get-IsolationRefusal($VM) {
    if (@(Get-VMNetworkAdapter -VM $VM -ErrorAction Stop).Count -ne 0) { return 'VM has a network adapter' }
    if (@(Get-VMComPort -VMName $VM.Name -ErrorAction Stop | Where-Object Path).Count -ne 0) { return 'VM has a COM mapping' }
    if (@(Get-VMIntegrationService -VM $VM -ErrorAction Stop | Where-Object Enabled).Count -ne 0) { return 'VM has an enabled integration service' }
    if ((Get-VMHost -ErrorAction Stop).EnableEnhancedSessionMode) { return $enhancedSessionRefusal }
    if ($VM.Generation -ne 2) { return 'Job VM is not Generation 2' }
}
function Assert-Isolated($VM) {
    $refusal = Get-IsolationRefusal $VM
    if ($refusal) { throw $refusal }
}
# Returns the running job's VM once Hyper-V confirms that it is isolated. A
# service restart leaves questions unanswered for a moment while the VM runs on,
# so only failures without a break for $UnansweredSeconds end the job. An answer
# that the VM isn't isolated ends it at once.
function Get-IsolatedJobVM([string]$Id, [double]$UnansweredSeconds = 5, [int]$PauseMilliseconds = 250) {
    $unanswered = $null
    while ($true) {
        $refusal = $null
        try {
            $vm = Owned-VM $Id -MustAnswer
            if (-not $vm) { throw 'Hyper-V does not list the job VM' }
            $refusal = Get-IsolationRefusal $vm
        } catch {
            $question = $_
            if ([string]$question.Exception.Message -ceq $ownershipRefusal) { throw }
            if (-not $unanswered) { $unanswered = [Diagnostics.Stopwatch]::StartNew() }
            if ($unanswered.Elapsed.TotalSeconds -ge $UnansweredSeconds) { throw "Hyper-V did not say for $UnansweredSeconds seconds whether the job VM is isolated: $($question.Exception.Message)" }
            Start-Sleep -Milliseconds $PauseMilliseconds
            continue
        }
        if ($refusal) { throw $refusal }
        if ($unanswered) { Evidence $Id 'host-isolation-unanswered' @{elapsed_ms=[long]$unanswered.ElapsedMilliseconds} }
        return $vm
    }
}
function Assert-JobDiskBinding([string]$Id) {
    $destination = "$Root\evidence\$Id-guest"
    New-Item -ItemType Directory -Path $destination -Force | Out-Null
    $expected = [IO.Path]::GetFullPath("$(Job-Path $Id)\os.vhdx")
    $binding = [ordered]@{utc=[DateTime]::UtcNow.ToString('o'); requested_child=$expected; vm_present=$false; disk_present=(Test-Path -LiteralPath $expected); matched=$false}
    try {
        $vm = Owned-VM $Id
        if ($vm) {
            $binding['vm_present'] = $true
            $binding['vm_id'] = $vm.Id.ToString()
            $binding['vm_state'] = [string]$vm.State
            $os = @(Get-VMHardDiskDrive -VM $vm | Where-Object { $_.ControllerNumber -eq 0 -and $_.ControllerLocation -eq 0 })
            if ($os.Count -ne 1) { throw 'Expected exactly one attached OS disk at controller 0/location 0' }
            $actual = [IO.Path]::GetFullPath($os[0].Path)
            $binding['attached_os_path'] = $actual
            if (-not [StringComparer]::OrdinalIgnoreCase.Equals($expected, $actual)) { throw 'Attached OS disk does not match the owned job child; preserving resources' }
        }
        if ($binding.disk_present) {
            $vhd = Get-VHD -Path $expected
            $binding['vhd_path'] = $vhd.Path
            $binding['parent_path'] = $vhd.ParentPath
            $binding['vhd_type'] = [string]$vhd.VhdType
            $binding['disk_identifier'] = [string]$vhd.DiskIdentifier
            if (-not [StringComparer]::OrdinalIgnoreCase.Equals($expected, [IO.Path]::GetFullPath($vhd.Path)) -or [string]$vhd.VhdType -ne 'Differencing') { throw 'Requested evidence disk is not the owned differencing child' }
        }
        $binding['matched'] = $true
        Save-Json "$destination\job-disk-binding.json" $binding
        Evidence $Id 'job-disk-binding' $binding
    } catch {
        $binding['error'] = [string]$_
        Save-Json "$destination\job-disk-binding.json" $binding
        Evidence $Id 'job-disk-binding-failed' $binding
        throw
    }
}
function Harvest-Job([string]$Id, [switch]$Lightweight) {
    $destination = "$Root\evidence\$Id-guest"
    New-Item -ItemType Directory -Path $destination -Force | Out-Null
    try {
        Assert-JobDiskBinding $Id
        $vm = Owned-VM $Id
        if ($vm -and $vm.State -ne 'Off') { Stop-VM -VM $vm -TurnOff -Force }
        $vm = Owned-VM $Id
        if ($vm -and $vm.State -ne 'Off') { throw 'VM is not Off; refusing to mount a running guest disk' }
        $disk = "$(Job-Path $Id)\os.vhdx"
        if (Test-Path -LiteralPath $disk) {
            Save-DiagnosticGuestEvidence $disk $destination -Lightweight:$Lightweight
            # Qualification consumers already use these flat names; preserve
            # them alongside the full path/absence manifest and event exports.
            foreach ($name in @('hyperv-agent.log','peer-proof.json')) {
                $source = "$destination\files\ProgramData\Motor\$name"
                if (Test-Path -LiteralPath $source) { Copy-Item -LiteralPath $source -Destination "$destination\$name" -Force }
            }
            Evidence $Id 'guest-evidence-harvested' @{destination=$destination; read_only=$true; lightweight=[bool]$Lightweight}
        } else {
            Save-Json "$destination\guest-disk-state.json" @{present=$false; reason='No disposable OS disk was created'}
            Evidence $Id 'guest-evidence-skipped' @{reason='no-job-disk'}
        }
    } catch {
        $_ | Out-String | Set-Content -LiteralPath "$destination\harvest-error.txt" -Encoding UTF8
        Evidence $Id 'guest-evidence-failed' ([string]$_)
        throw
    }
}
function Test-IncompleteJob([string]$Id) {
    $vm = Get-VM -Name "$prefix$Id" -ErrorAction SilentlyContinue
    if (-not $vm -or @(Get-VMHardDiskDrive -VM $vm).Count -ne 0) { return $false }
    # New-VM can survive a terminated Prepare without attaching its OS disk.
    # Never mount a disk for this case; require independent ownership evidence
    # before deleting the incomplete VM and its private files.
    if ($vm.State -ne 'Off') { throw 'Incomplete job VM is not Off; preserving resources' }
    if ($vm.Notes -cne "$owner`:$Id") { throw 'Incomplete job VM owner Notes mismatch or missing; preserving resources' }
    $directory = Job-Path $Id
    foreach ($path in @("$Root\vm", "$Root\vm\jobs", $directory, "$directory\job.json", "$directory\os.vhdx")) {
        if (-not (Test-Path -LiteralPath $path)) { throw "Incomplete job owned path missing: $path" }
        if ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Incomplete job reparse path refused: $path" }
    }
    $journal = Get-Content -LiteralPath "$directory\job.json" -Raw | ConvertFrom-Json
    if ([IO.Path]::GetDirectoryName($journal.parent) -cne "$Root\baselines" -or $journal.sha256 -notmatch '^[0-9a-f]{64}$' -or [UInt64]$journal.quota -eq 0) { throw 'Incomplete job journal mismatch; preserving resources' }
    $expected = [IO.Path]::GetFullPath("$directory\os.vhdx")
    $vhd = Get-VHD -Path $expected
    if (-not [StringComparer]::OrdinalIgnoreCase.Equals($expected, [IO.Path]::GetFullPath($vhd.Path)) -or [string]$vhd.VhdType -ne 'Differencing' -or -not [StringComparer]::OrdinalIgnoreCase.Equals($journal.parent, $vhd.ParentPath)) { throw 'Incomplete job child disk or journal parent mismatch; preserving resources' }
    $dvds = @(Get-VMDvdDrive -VM $vm)
    if ($dvds.Count -gt 1) { throw 'Incomplete job has unexpected DVD paths; preserving resources' }
    foreach ($dvd in $dvds) {
        if ($dvd.Path -and -not [StringComparer]::OrdinalIgnoreCase.Equals([IO.Path]::GetFullPath($dvd.Path), "$directory\nonce.iso")) { throw 'Incomplete job has unexpected DVD path; preserving resources' }
    }
    return $true
}
function Remove-Job([string]$Id, [switch]$LightweightHarvest) {
    # A binding mismatch is not an ordinary collection failure: never delete a
    # different attached disk after silently inspecting the expected path.
    $incomplete = Test-IncompleteJob $Id
    if (-not $incomplete) { Assert-JobDiskBinding $Id }
    $vm = Owned-VM $Id
    if ($vm -and $vm.State -ne 'Off') { Stop-VM -VM $vm -TurnOff -Force }
    # Attached guests are harvested before destruction. Incomplete creation is
    # never mounted; only protocol-complete jobs use the lightweight log copy.
    if ($incomplete) {
        Evidence $Id 'incomplete-creation-cleanup' @{disk_mounted=$false; vm_off=$true; no_attached_disks=$true}
        if (-not (Test-IncompleteJob $Id)) { throw 'Incomplete job changed before removal; preserving resources' }
    } else {
        try { Harvest-Job $Id -Lightweight:$LightweightHarvest } catch { Write-Warning "Guest harvest failed before removal; inspect $Root\evidence\$Id-guest: $_" }
    }
    $vm = Owned-VM $Id
    if ($vm) { Remove-VM -VM $vm -Force }
    $directory = Job-Path $Id
    if (Test-Path -LiteralPath $directory) { Remove-Item -LiteralPath $directory -Recurse -Force }
    if ((Owned-VM $Id) -or (Test-Path -LiteralPath $directory)) { throw 'Job VM or disk remains after removal' }
    Evidence $Id 'nothing-left-behind' @{vm_absent=$true; job_directory_absent=$true}
}
if ($Operation -in @('Prepare','Id','Run','Remove','Harvest','QualifyInspect')) {
    if ($Job -notmatch '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$') { throw 'Invalid job UUID' }
}
switch ($Operation) {
    'Validate' {
        if ((Get-Service vmms).Status -ne 'Running') { throw 'Hyper-V service unavailable' }
        if ((Get-VMHost).EnableEnhancedSessionMode) { throw $enhancedSessionRefusal }
        $key = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Virtualization\GuestCommunicationServices\92c268b0-cddd-40a4-a664-f32e50ad35ea'
        $servicesRoot = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Virtualization\GuestCommunicationServices'
        $registrations = @(Get-ChildItem -LiteralPath $servicesRoot | ForEach-Object { @{service=$_.PSChildName; properties=(Get-ItemProperty -LiteralPath $_.PSPath | Select-Object ElementName)} })
        $registrations | ConvertTo-Json -Depth 4 | Set-Content "$Root\evidence\host-hvsock-registrations.json" -Encoding UTF8
        # Windows registers the two PowerShell Direct session services on every
        # Hyper-V host (HV_GUID_VM_SESSION_SERVICE_ID and _ID_2). They name the
        # guest-side vmicvmsession service the host connects to; no host process
        # listens on them for guests. Any other registration still needs review.
        $windowsDefaults = @{ '999E53D4-3D5C-4C3E-8779-BED06EC056E1' = 'VM Session Service'; 'A5201C21-2770-4C11-A68E-F182EDB29220' = 'VM Session Service-2' }
        $foreign = @($registrations | Where-Object {
            $_.service -ne '92c268b0-cddd-40a4-a664-f32e50ad35ea' -and
            -not ($windowsDefaults.ContainsKey($_.service.ToUpperInvariant()) -and $_.properties.ElementName -ceq $windowsDefaults[$_.service.ToUpperInvariant()])
        })
        if ($foreign.Count) { throw 'Additional host hvsock registrations require an isolation review; no foreign registration was changed' }
        $registration = Get-ItemProperty -LiteralPath $key
        if ($registration.MotorOwner -ne 'motor-runner-hyperv' -or $registration.MotorRoot -cne $Root) { throw 'hvsock registration not owned by runner' }
        # Crate downloads are published by path only after checksum verification,
        # so the staging and persistent-cache directories must stay private.
        foreach ($path in @($Root, "$Root\bin", "$Root\state", "$Root\state\ally", "$Root\state\ally\local-registry-cache", "$Root\staging")) {
            $acl = Get-Acl -LiteralPath $path
            foreach ($rule in $acl.Access) {
                $sid = $rule.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value
                if ($rule.AccessControlType -eq 'Allow' -and $sid -notin @('S-1-5-18','S-1-5-32-544')) {
                    throw "Unexpected root grant $sid at $path"
                }
            }
        }
        if ([IO.Path]::GetDirectoryName($Parent) -cne "$Root\baselines") { throw 'Parent must be an owned sealed baseline' }
        $started = [Diagnostics.Stopwatch]::StartNew()
        try {
            if ($ReuseVerifiedParent) {
                $verification = Reuse-RunnerParentVerification $Parent $ParentSha256 $parentRecord
            } else {
                $verification = Confirm-RunnerParentVerification $Parent $ParentSha256 $parentRecord "$Root\evidence\parent-verification.jsonl"
            }
        } catch {
            Evidence 'parent-verification' 'startup-parent-verification-failed' @{elapsed_ms=$started.Elapsed.TotalMilliseconds; reused_record=[bool]$ReuseVerifiedParent; error=[string]$_}
            throw
        } finally { $started.Stop() }
        $verificationEvent = 'startup-parent-verification'
        if ($ReuseVerifiedParent) { $verificationEvent = 'startup-parent-verification-reused' }
        Evidence 'parent-verification' $verificationEvent $verification
        Write-Output "PASS native-host-validation cache_hit=$($verification.cache_hit) hash_duration_ms=$($verification.hash_duration_ms)"
    }
    'CacheUsage' {
        if ([IO.Path]::GetDirectoryName($Cache) -cne "$Root\vm\caches" -or [IO.Path]::GetFileName($Cache) -notmatch '^[0-9a-f]{64}\.vhdx$') { throw 'Invalid cache disk' }
        if ((Get-Item -LiteralPath $Cache -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Reparse cache disk refused' }
        # Read container metadata only, after Remove has stopped the VM.
        $disk = Get-VHD -Path $Cache
        @{allocated_bytes=[UInt64]$disk.FileSize; virtual_bytes=[UInt64]$disk.Size} | ConvertTo-Json -Compress
    }
    'Prepare' {
        if ($Nonce -notmatch '\A[0-9a-f]{32}\z') { throw 'Nonce must be exactly 32 hexadecimal characters, without hyphens, BOM or newline' }
        if ([IO.Path]::GetDirectoryName($Parent) -cne "$Root\baselines") { throw 'Parent must be an owned sealed baseline' }
        if ([IO.Path]::GetDirectoryName($Cache) -cne "$Root\vm\caches" -or [IO.Path]::GetFileName($Cache) -notmatch '^[0-9a-f]{64}\.vhdx$') { throw 'Invalid cache disk' }
        $parentGuard = Open-RunnerVerifiedParent $Parent $ParentSha256 $parentRecord
        try {
            $directory = Job-Path $Job
            if ((Test-Path -LiteralPath $directory) -or (Owned-VM $Job)) { throw 'Job resources already exist' }
            New-Item -ItemType Directory -Path "$directory\nonce" | Out-Null
            [IO.File]::WriteAllText("$directory\nonce\nonce.txt", $Nonce, [Text.UTF8Encoding]::new($false))
            if ($PeerTargetsJson) {
                [IO.File]::WriteAllText("$directory\nonce\peer-targets.json", (Convert-RunnerPeerTargets $PeerTargetsJson), [Text.UTF8Encoding]::new($false))
            }
            New-SpikeIso "$directory\nonce" "$directory\nonce.iso" 'MOTORNONCE'
            Remove-Item "$directory\nonce" -Recurse -Force
            New-VHD -Path "$directory\os.vhdx" -ParentPath $Parent -Differencing | Out-Null
            if (-not (Test-Path -LiteralPath $Cache)) { New-VHD -Path $Cache -Dynamic -SizeBytes 100GB | Out-Null }
            @{parent=$Parent; sha256=$ParentSha256; quota=$OverlayQuotaBytes} | ConvertTo-Json | Set-Content "$directory\job.json" -Encoding ascii
            $vm = New-VM -Name "$prefix$Job" -Generation 2 -MemoryStartupBytes ([uint64]$MemoryMiB * 1MB) -VHDPath "$directory\os.vhdx" -Path "$directory\config"
            Set-VM -VM $vm -Notes "$owner`:$Job" -ProcessorCount ([int]$VmProcessors) -AutomaticCheckpointsEnabled $false -CheckpointType Disabled -AutomaticStartAction Nothing -AutomaticStopAction TurnOff
            Set-VMMemory -VM $vm -DynamicMemoryEnabled $false
            Get-VMNetworkAdapter -VM $vm | Remove-VMNetworkAdapter
            Get-VMIntegrationService -VM $vm | Disable-VMIntegrationService
            Set-VMFirmware -VM $vm -EnableSecureBoot On -SecureBootTemplate MicrosoftWindows -FirstBootDevice (Get-VMHardDiskDrive -VM $vm)
            Add-VMHardDiskDrive -VM $vm -ControllerType SCSI -ControllerNumber 0 -ControllerLocation 1 -Path $Cache
            Add-VMDvdDrive -VM $vm -Path "$directory\nonce.iso"
            Assert-Isolated $vm
            Evidence $Job 'created-offline' @{vm_id=$vm.Id.Guid; adapters=0; com_ports=0; integration_services=0; enhanced_session=$false; parent_sha256=$ParentSha256; nonce_delivery='read-only-dvd'; cache=$Cache}
        } finally { $parentGuard.Dispose() }
    }
    'Id' { (Owned-VM $Job).Id.Guid }
    'QualifyInspect' {
        Assert-JobDiskBinding $Job
        $vm = Owned-VM $Job
        if (-not $vm -or $vm.State -ne 'Running') { throw 'Qualification VM is not Running' }
        $inspection = @{worker_pid=0; vm_id=$vm.Id.ToString(); requested_child="$(Job-Path $Job)\os.vhdx"}
        try {
            $worker = Get-CimInstance -Namespace root/virtualization/v2 -ClassName Msvm_ComputerSystem -Filter "Name='$($vm.Id)'" -OperationTimeoutSec 2
            $inspection.worker_pid = [uint32]$worker.ProcessID
        } catch { $inspection['worker_pid_error'] = [string]$_ }
        $inspection | ConvertTo-Json -Compress
    }
    'Run' {
        $vm = $null
        $parentGuard = $null
        try {
            $vm = Owned-VM $Job
            $directory = Job-Path $Job
            $metadata = Get-Content "$directory\job.json" -Raw | ConvertFrom-Json
            # Prepare and Run are separate processes; recheck before any VM boot.
            $parentGuard = Open-RunnerVerifiedParent $metadata.parent $metadata.sha256 $parentRecord
            $parentIdentity = Get-RunnerParentIdentity $parentGuard
            Assert-Isolated $vm
            $startTime = Get-Date
            try { Start-VM -VM $vm } catch {
                $startFailure = $_
                $detail = [string]$startFailure
                $memoryReason = 'not enough (host )?memory|insufficient (host )?memory|out of memory'
                if ($detail -notmatch $memoryReason) {
                    try {
                        # Some cmdlet errors omit the worker's reason. Only use
                        # events from this VM and this start attempt.
                        $events = Get-WinEvent -FilterHashtable @{
                            LogName = 'Microsoft-Windows-Hyper-V-Worker-Admin'
                            Id = 3122, 3050
                            StartTime = $startTime
                        } -MaxEvents 32 -ErrorAction Stop
                        $workerDetail = $null
                        foreach ($event in $events) {
                            $xml = [xml]$event.ToXml()
                            $node = $xml.SelectSingleNode("//*[local-name()='VmId'] | //*[local-name()='Data'][@Name='VmId' or @Name='VMId']")
                            $eventVm = [Guid]::Empty
                            if ($node -and [Guid]::TryParse($node.InnerText, [ref]$eventVm) -and $eventVm -eq $vm.Id -and $event.Message) {
                                # A later generic error can follow the memory-specific event.
                                $message = "Hyper-V Worker $($event.Id): $($event.Message)"
                                if ($workerDetail -eq $null -or $event.Id -eq 3122) { $workerDetail = $message }
                                if ($message -match "$memoryReason|0x8007000E") {
                                    $workerDetail = $message
                                    break
                                }
                            }
                        }
                        if ($workerDetail) { $detail = "$workerDetail; Start-VM: $detail" }
                    } catch { [Console]::Error.WriteLine("VM start event lookup failed: $_") }
                }
                try { Evidence $Job 'start-failed' $detail.Substring(0, [Math]::Min($detail.Length, 512)) } catch { [Console]::Error.WriteLine("VM start evidence write failed: $_") }
                throw $startFailure
            }
            $sampled = $null
            do {
                $vm = Get-IsolatedJobVM $Job
                if ((Get-Item "$directory\os.vhdx").Length -gt $metadata.quota) { throw 'Overlay growth quota exceeded' }
                $state = [string]$vm.State
                $now = [DateTime]::UtcNow
                if (Test-SampleDue $state $sampled $now) {
                    Evidence $Job 'host-isolation-sample' @{vm_id=$vm.Id.Guid; state=$state; adapters=0; integration_services=0; enhanced_session=$false}
                    $sampled = @{state=$state; utc=$now}
                }
                Start-Sleep -Milliseconds 250
            } while ($vm.State -ne 'Off')
            $null = Get-IsolatedJobVM $Job
            $identity = Get-RunnerParentIdentity $parentGuard
            foreach ($key in $identity.Keys) {
                if ($identity[$key] -cne $parentIdentity[$key]) { throw 'parent changed since verification; restart the service to re-verify' }
            }
            Evidence $Job 'normal-off' @{parent_unchanged=$true; parent_sha256=$metadata.sha256}
            [Console]::Error.WriteLine("Hyper-V Run monitor job=$Job exited normally: VM off, parent unchanged")
        } catch {
            $failure = $_
            # Emit the original reason before best-effort evidence or VM stop;
            # a disappearing VM must not turn a sample failure into empty output.
            [Console]::Error.WriteLine("Hyper-V Run monitor job=$Job failed: $failure")
            try { Evidence $Job 'host-isolation-failed' ([string]$failure) } catch { [Console]::Error.WriteLine("Monitor failure evidence write failed: $_") }
            try { if ($vm -and $vm.State -ne 'Off') { Stop-VM -VM $vm -TurnOff -Force } } catch { [Console]::Error.WriteLine("Monitor failure VM stop failed: $_") }
            throw $failure
        } finally { if ($parentGuard) { $parentGuard.Dispose() } }
    }
    'Harvest' { Harvest-Job $Job }
    'Remove' { Remove-Job $Job -LightweightHarvest:$LightweightHarvest }
    'Reconcile' {
        foreach ($vm in @(Get-VM -Name "$prefix*" -ErrorAction SilentlyContinue)) {
            $id = $vm.Name.Substring($prefix.Length)
            if ($id -notmatch '^[0-9a-f-]{36}$') { throw 'Unexpected runner VM name' }
            Remove-Job $id
        }
        foreach ($directory in @(Get-ChildItem "$Root\vm\jobs" -Directory)) {
            if ($directory.Name -notmatch '^[0-9a-f-]{36}$') { throw 'Unexpected job disk directory' }
            Remove-Job $directory.Name
        }
    }
}
