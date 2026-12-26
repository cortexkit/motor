# Exercise the command/config contract without creating services or starting Hyper-V.
param([switch]$LifecycleOnly, [string]$ScratchRoot = $env:TMPDIR)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. "$PSScriptRoot\accounts.ps1"
. "$PSScriptRoot\hosted.ps1"
. "$PSScriptRoot\service-definition.ps1"

& {
    function Get-LifecycleScriptAst([string]$ScriptName) {
        $tokens = $errors = $null
        $ast = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot $ScriptName), [ref]$tokens, [ref]$errors)
        if ($errors.Count) { throw ($errors -join "`n") }
        return $ast
    }
    function Find-LifecycleCommand($Ast, [string]$Name) {
        return $Ast.FindAll({
            param($node)
            $node -is [Management.Automation.Language.CommandAst] -and $node.GetCommandName() -ceq $Name
        }, $false)
    }

    # Run the same disk operations as the entry scripts, without touching services.
    # Check their placement independently: an automatic service can start as soon as it exists.
    $install = Get-LifecycleScriptAst 'install.ps1'
    $seed = @(Find-LifecycleCommand $install 'Initialize-RunnerEventSequence')
    $create = @(Find-LifecycleCommand $install 'New-Service')
    if ($seed.Count -ne 1 -or $create.Count -ne 1 -or $seed[0].Extent.EndOffset -ge $create[0].Extent.StartOffset) {
        throw 'FAIL install must seed tenant-events.json before registering MotorRunner'
    }
    $start = @(Find-LifecycleCommand $install 'Start-Service')
    $registration = @(Find-LifecycleCommand $install 'Write-MotorHostRegistration')
    $cleanup = @(Find-LifecycleCommand $install 'Remove-Item' | Where-Object { $_.Extent.Text -eq 'Remove-Item -LiteralPath $savedEventSequence' })
    if ($start.Count -ne 2 -or $registration.Count -ne 1 -or $cleanup.Count -ne 1 -or
        $start[-1].Extent.EndOffset -ge $cleanup[0].Extent.StartOffset -or $registration[0].Extent.EndOffset -ge $cleanup[0].Extent.StartOffset) {
        throw 'FAIL install must remove the saved event sequence only after service setup succeeds'
    }
    $uninstall = Get-LifecycleScriptAst 'uninstall.ps1'
    $read = @(Find-LifecycleCommand $uninstall 'Read-DrainedRunnerEventSequence')
    $save = @(Find-LifecycleCommand $uninstall 'Save-RunnerEventSequence')
    $stop = @(Find-LifecycleCommand $uninstall 'Stop-Service')
    $removeHost = @(Find-LifecycleCommand $uninstall 'Uninstall-MotorHostService')
    if ($read.Count -ne 2 -or $stop.Count -ne 1 -or $save.Count -ne 1 -or $removeHost.Count -ne 1 -or
        $read[0].Extent.EndOffset -ge $stop[0].Extent.StartOffset -or $stop[0].Extent.EndOffset -ge $read[1].Extent.StartOffset -or
        $read[1].Extent.EndOffset -ge $save[0].Extent.StartOffset -or $save[0].Extent.EndOffset -ge $removeHost[0].Extent.StartOffset) {
        throw 'FAIL uninstall must check pending events before shutdown and save the final sequence before removal'
    }

    if (-not $ScratchRoot) { $ScratchRoot = Join-Path (Get-Location).Path 'target\scratch' }
    $fixture = Join-Path $ScratchRoot ('motor-event-reinstall-' + [Guid]::NewGuid().ToString('N'))
    $Root = Join-Path $fixture 'runner'
    $hostSettings = @{ storage = (Join-Path $fixture 'host') }
    $installedHost = @{ Settings = $hostSettings }
    $runnerState = Join-Path $Root 'state\ally'
    $eventPath = Join-Path $runnerState 'tenant-events.json'
    $savedEventSequence = Join-Path $hostSettings.storage 'runner-next-seq'
    $seedState = [scriptblock]::Create($seed[0].Extent.Text)
    $readSequence = [scriptblock]::Create($read[1].Extent.Text)
    $saveSequence = [scriptblock]::Create($save[0].Extent.Text)
    try {
        $null = New-Item -ItemType Directory -Path $runnerState, $hostSettings.storage -Force
        Set-Content -LiteralPath $eventPath -Encoding ascii -Value '{"next_seq":4294967321,"pending":[{"event_seq":4294967321,"event":"Started"}],"jobs":{},"idle":false}'
        $failure = $null
        try { $null = & $readSequence } catch { $failure = $_.Exception.Message }
        if ($failure -notlike '*unsent lifecycle events*' -or -not (Test-Path -LiteralPath $eventPath) -or
            (Test-Path -LiteralPath $savedEventSequence)) { throw "FAIL uninstall pending event refusal: $failure" }
        Write-Host 'PASS uninstall refuses a log with unsent events'

        Set-Content -LiteralPath $eventPath -Encoding ascii -Value '{"next_seq":4294967321,"pending":[],"jobs":{},"idle":true}'
        $sequence = & $readSequence
        & $saveSequence
        if ((Get-Content -LiteralPath $savedEventSequence -Raw) -cne '4294967321') {
            throw 'FAIL uninstall did not save the last allocated sequence under retained MotorHost state'
        }
        Set-Content -LiteralPath $savedEventSequence -Encoding ascii -Value '1'
        & $saveSequence
        if ((Get-Content -LiteralPath $savedEventSequence -Raw) -cne '4294967321') { throw 'FAIL uninstall retry left a stale sequence' }
        Write-Host 'PASS uninstall saves the drained runner event counter'

        Remove-Item -LiteralPath $eventPath
        & $seedState
        $contents = Get-Content -LiteralPath $eventPath -Raw
        $bytes = [IO.File]::ReadAllBytes($eventPath)
        $state = $contents | ConvertFrom-Json
        if ($bytes[0] -ne [byte][char]'{' -or $state.next_seq -is [string] -or $state.next_seq -ne 4294967321 -or
            $state.pending -isnot [array] -or $state.pending.Length -ne 0 -or $null -eq $state.jobs -or
            @($state.jobs.PSObject.Properties).Count -or $state.idle -cne $false -or -not (Test-Path -LiteralPath $savedEventSequence)) {
            throw "FAIL carried tenant-events.json bytes, shape or value: $contents"
        }
        $existing = $contents.Replace('4294967321', '4294967400')
        [IO.File]::WriteAllText($eventPath, $existing)
        & $seedState
        if ((Get-Content -LiteralPath $eventPath -Raw) -cne $existing) { throw 'FAIL install replaced existing event state' }
        Write-Host 'PASS install writes BOM-free lifecycle state before the runner can start, without consuming the saved counter early'

        Remove-Item -LiteralPath $eventPath, $savedEventSequence
        $before = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
        $warning = @(& $seedState 3>&1)
        $after = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
        $state = Get-Content -LiteralPath $eventPath -Raw | ConvertFrom-Json
        if ($state.next_seq -lt (1000000000 + $before) -or $state.next_seq -gt (1000000000 + $after) -or
            ($warning -join ' ') -notlike "*retained MotorHost journal*seeding next_seq at $($state.next_seq)*") {
            throw 'FAIL install did not log and use the time-based fallback for a retained journal'
        }
        Write-Host 'PASS install seeds a high fallback if the MotorHost journal is retained but no counter was saved'

        Remove-Item -LiteralPath $eventPath
        $installedHost = $null
        & $seedState
        if (Test-Path -LiteralPath $eventPath) { throw 'FAIL fresh install wrote event state instead of leaving the runner to begin at zero' }
        Write-Host 'PASS fresh install leaves the runner event counter at its zero default'
    } finally { Remove-Item -LiteralPath $fixture -Recurse -Force -ErrorAction SilentlyContinue }
}
if ($LifecycleOnly) { return }

$subject = 'acct:01ARZ3NDEKTSV4RRFFQ69G5FAV'
$endpoint = '192.168.10.8:4433'
$hostId = 'broker-windows'

foreach ($missing in @('Accounts','Endpoint','HostId')) {
    $installArgs = @{Bundle='must-not-open'; ParentPath='must-not-open'; LicenseAcknowledged=$true;
              Accounts=@($subject); Endpoint=$endpoint; HostId=$hostId}
    $installArgs.Remove($missing)
    $failure = $null
    try { & "$PSScriptRoot\install.ps1" @installArgs } catch { $failure = $_.Exception.Message }
    if (-not $failure -or -not $failure.Contains("-$missing")) { throw "FAIL MotorHost preflight $missing`: $failure" }
}
Write-Host 'PASS MotorHost install refuses each missing input before elevation, disk or services'

$root = 'C:\Runner With Spaces'
$settings = New-MotorHostSettings @($subject) $endpoint $hostId
$definition = Get-RunnerServiceDefinition $root
$sid = 'S-1-5-80-1234-2345-3456-4567-5678'
$definition.binary += Get-MotorHostRunnerFlags $sid
$tenantFlags = [regex]::Match($definition.binary, ' --vm-tenant-channels ([A-Za-z0-9_-]+) --vm-tenant-host (S-1-5-80-[0-9-]+)$')
if (-not $tenantFlags.Success -or $tenantFlags.Groups[2].Value -cne $sid) {
    throw "FAIL MotorHost runner identity flags: $($definition.binary)"
}
$pipe = '\\.\pipe\' + $tenantFlags.Groups[1].Value
$config = ($settings | ConvertTo-Json -Depth 5 | ConvertFrom-Json)
if ($config.mode -cne 'local_runner' -or $config.host_id -cne $hostId -or $config.listen -cne $endpoint -or
    $config.local_runner.platform -cne 'windows-x64' -or ($config.local_runner.accounts -join ',') -cne $subject -or
    $config.local_runner.job_channel -cne "$pipe-jobs" -or $config.local_runner.event_channel -cne "$pipe-events" -or
    $config.local_runner.admin_channel -cne "$pipe-admin" -or $config.PSObject.Properties['admin_socket'] -or
    $config.PSObject.Properties['fake_broker_url']) { throw 'FAIL MotorHost config does not match the runner flags' }
Write-Host 'PASS MotorHost settings and pipe names agree'

# Compile the Win32 declarations without opening or changing a real token.
Initialize-MotorHostFileChecks

$script:nativeCalls = [Collections.Generic.List[object]]::new()
$script:registration = "register-host $hostId $('a' * 64) $endpoint $('A' * 43) windows-x64"
function Invoke-RunnerNative($FilePath, $ArgumentList, $Operation, $LogPath) {
    $script:nativeCalls.Add($ArgumentList)
    return @{stdout=$script:registration}
}
$installed = [pscustomobject]@{ Sid=$sid; Settings=$settings }
$firstInstall = Get-MotorHostEnrollmentArguments 'C:\ProgramData\MotorHost\config.json' $endpoint $false
if (($firstInstall -join '|') -cne "keygen|--config|C:\ProgramData\MotorHost\config.json|--endpoint|$endpoint") { throw 'FAIL first-time MotorHost keygen command' }
$enrolled = Invoke-MotorHostEnrollment $root $settings $installed 'unused'
$expectedUpdate = @('failure|MotorHost|reset=|86400|actions=|restart/5000/restart/15000/restart/60000',
    'failureflag|MotorHost|1')
if ($script:nativeCalls.Count -ne 5 -or
    ($script:nativeCalls[0] -join '|') -cne $expectedUpdate[0] -or
    ($script:nativeCalls[1] -join '|') -cne $expectedUpdate[1]) { throw 'FAIL MotorHost update recovery configuration' }
if (($script:nativeCalls[3] -join '|') -cne 'check-config|C:\ProgramData\MotorHost\config.json' -or
    ($script:nativeCalls[4] -join '|') -cne "show-enrollment|C:\ProgramData\MotorHost\config.json|--endpoint|$endpoint" -or
    @($script:nativeCalls | Where-Object { $_[0] -eq 'keygen' }).Count) { throw 'FAIL MotorHost re-enrollment attempted to replace keys' }
$output = @(Write-MotorHostRegistration $enrolled '16384' 6>&1 | ForEach-Object ToString)
if (($output -join '|') -cne "$script:registration|Per-job ceiling: 4 vCPU / 16384 MiB") {
    throw "FAIL MotorHost registration output: $output"
}
Write-Host 'PASS MotorHost update configures recovery, reuses the keys and prints existing registration and ceiling'

& {
    $script:serviceCalls = [Collections.Generic.List[string]]::new()
    function Get-ItemProperty([string]$LiteralPath) {
        if ($LiteralPath -cne 'HKLM:\SYSTEM\CurrentControlSet\Services\MotorHost') { throw 'Unexpected service registry path' }
        return $script:serviceDefinition
    }
    function Stop-OwnedMotorHost { $script:serviceCalls.Add('stop') }
    function Set-Service([string]$Name, [string]$StartupType) { $script:serviceCalls.Add("set|$Name|$StartupType") }

    $command = '"C:\Runner With Spaces\bin\motor-host.exe" service "C:\ProgramData\MotorHost\config.json"'
    $script:serviceDefinition = [pscustomobject]@{ ImagePath=$command; ObjectName='NT SERVICE\MotorHost'; ServiceSidType=1 }
    $script:nativeCalls.Clear()
    Register-MotorHostService $root 'unused'
    $expected = @("create|MotorHost|binPath=|$command|start=|demand", 'config|MotorHost|obj=|NT SERVICE\MotorHost', 'sidtype|MotorHost|unrestricted',
        'failure|MotorHost|reset=|86400|actions=|restart/5000/restart/15000/restart/60000', 'failureflag|MotorHost|1')
    if ($script:nativeCalls.Count -ne $expected.Count) { throw 'FAIL wrong number of MotorHost registration calls' }
    for ($i = 0; $i -lt $expected.Count; $i++) {
        $actual = $script:nativeCalls[$i] -join '|'
        if ($actual -cne $expected[$i]) { throw "FAIL MotorHost registration arguments: $actual" }
    }
    Write-Host 'PASS MotorHost service is created with the virtual account, unrestricted service SID and recovery actions'

    $script:nativeCalls.Clear()
    Uninstall-MotorHostService $root 'unused'
    if (($script:serviceCalls -join ',') -cne 'stop,set|MotorHost|Disabled' -or $script:nativeCalls.Count -ne 0) {
        throw 'FAIL uninstall did not retain the complete MotorHost service'
    }

    foreach ($account in @('LocalSystem', 'NT SERVICE\MotorHost')) {
        $script:serviceCalls.Clear()
        $script:nativeCalls.Clear()
        $script:serviceDefinition = [pscustomobject]@{ ImagePath=$command; ObjectName=$account }
        Uninstall-MotorHostService $root 'unused'
        if (($script:serviceCalls -join ',') -cne 'stop' -or $script:nativeCalls.Count -ne 1 -or
            ($script:nativeCalls[0] -join '|') -cne 'delete|MotorHost') { throw 'FAIL uninstall did not delete the partial MotorHost service' }
    }

    $script:serviceCalls.Clear()
    $script:nativeCalls.Clear()
    $script:serviceDefinition = [pscustomobject]@{ ImagePath='C:\other\motor-host.exe'; ObjectName='LocalSystem' }
    $failure = $null
    try { Uninstall-MotorHostService $root 'unused' } catch { $failure = $_.Exception.Message }
    if ($failure -notlike '*refusing to touch it*' -or $script:serviceCalls.Count -or $script:nativeCalls.Count) {
        throw 'FAIL uninstall touched a foreign MotorHost service'
    }
    Write-Host 'PASS uninstall retains the complete service, deletes owned partial registrations and refuses foreign registrations'
}

& {
    $script:hostStatus = 'StopPending'; $script:hostCalls = [Collections.Generic.List[string]]::new()
    function Get-Service {
        param($Name)
        $service = [pscustomobject]@{Status=$script:hostStatus}
        $service | Add-Member -MemberType ScriptMethod -Name WaitForStatus -Value { param($Status, $Timeout) $script:hostCalls.Add("wait|$Status"); $script:hostStatus = $Status }
        return $service
    }
    function Start-Service { param($Name, $ErrorAction) $script:hostCalls.Add("start|$Name") }
    Start-StoppedMotorHost
    if (($script:hostCalls -join ',') -cne 'wait|Stopped,start|MotorHost') { throw "FAIL slow MotorHost stop: $($script:hostCalls -join ',')" }
    $script:hostCalls.Clear(); $script:hostStatus = 'Running'
    Start-StoppedMotorHost
    if ($script:hostCalls.Count) { throw 'FAIL a running MotorHost was started again' }
    Write-Host 'PASS a MotorHost that was slow to stop is started again'
}
