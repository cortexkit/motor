# Exercise the command/config contract without creating services or starting Hyper-V.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. "$PSScriptRoot\hosted.ps1"
. "$PSScriptRoot\service-definition.ps1"
$subject = 'acct:01ARZ3NDEKTSV4RRFFQ69G5FAV'
$endpoint = '192.168.10.8:4433'
$hostId = 'broker-windows'

foreach ($missing in @('Accounts','Endpoint','HostId')) {
    $installArgs = @{Bundle='must-not-open'; ParentPath='must-not-open'; VaultPublicKeyFile='must-not-open'; LicenseAcknowledged=$true;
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
$create = Get-MotorHostScCreateArguments $root
if (($create -join '|') -cne 'create|MotorHost|binPath=|"C:\Runner With Spaces\bin\motor-host.exe" service "C:\ProgramData\MotorHost\config.json"|obj=|NT SERVICE\MotorHost|password=||start=|demand') {
    throw "FAIL MotorHost virtual service command: $create"
}
Write-Host 'PASS MotorHost settings, pipe names and virtual service command agree'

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
if (($script:nativeCalls[1] -join '|') -cne 'check-config|C:\ProgramData\MotorHost\config.json' -or
    ($script:nativeCalls[2] -join '|') -cne "show-enrollment|C:\ProgramData\MotorHost\config.json|--endpoint|$endpoint" -or
    @($script:nativeCalls | Where-Object { $_[0] -eq 'keygen' }).Count) { throw 'FAIL MotorHost re-enrollment attempted to replace keys' }
$output = @(Write-MotorHostRegistration $enrolled '16384' 6>&1 | ForEach-Object ToString)
if (($output -join '|') -cne "$script:registration|Per-job ceiling: 4 vCPU / 16384 MiB") {
    throw "FAIL MotorHost registration output: $output"
}
Write-Host 'PASS MotorHost update reuses the keys and prints existing registration and ceiling'
