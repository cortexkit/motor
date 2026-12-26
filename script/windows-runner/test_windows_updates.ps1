# Checks the switch for automatic Windows updates on a throwaway key of the
# current user, so it needs no elevation and never touches the machine's policy.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. "$PSScriptRoot\accounts.ps1"
$scratch = Join-Path $PSScriptRoot ('..\..\target\scratch\windows-updates-' + [Guid]::NewGuid())
$parent = 'HKCU:\Software\MotorRunnerTest-' + [Guid]::NewGuid()
$key = "$parent\WindowsUpdate\AU"
function New-Root([string]$Name) {
    $path = [IO.Path]::GetFullPath((Join-Path $scratch $Name))
    $null = [IO.Directory]::CreateDirectory($path)
    return $path
}
try {
    $root = New-Root 'fresh'
    if (-not (Disable-RunnerAutomaticUpdates $root $key)) { throw 'FAIL a new host was reported as already set' }
    if ((Get-Item -LiteralPath $key).GetValueKind('NoAutoUpdate') -ne 'DWord' -or (Get-RunnerWindowsUpdatePolicy $key) -ne 1) { throw 'FAIL automatic updates stayed on' }
    if (Disable-RunnerAutomaticUpdates $root $key) { throw 'FAIL an unchanged host was reported as changed' }
    Write-Host 'PASS automatic-updates-are-turned-off-once'

    # Somebody turns them on again; the next update of the runner corrects it
    # and leaves the other policies in the key alone.
    foreach ($drift in @(@{type='DWord'; value=0}, @{type='String'; value='1'})) {
        $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType $drift.type -Value $drift.value -Force
        $null = New-ItemProperty -LiteralPath $key -Name UseWUServer -PropertyType DWord -Value 1 -Force
        if (-not (Disable-RunnerAutomaticUpdates $root $key)) { throw "FAIL a changed setting was not noticed: $($drift.type)" }
        if ((Get-RunnerWindowsUpdatePolicy $key) -isnot [int] -or (Get-Item -LiteralPath $key).GetValue('UseWUServer') -ne 1) { throw "FAIL correction: $($drift.type)" }
    }
    Write-Host 'PASS a-changed-setting-is-corrected-and-other-policies-stay'

    Restore-RunnerAutomaticUpdates $root $key
    if ($null -ne (Get-RunnerWindowsUpdatePolicy $key)) { throw 'FAIL removal left automatic updates off' }
    $root = New-Root 'own-setting'
    $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType DWord -Value 0 -Force
    $null = Disable-RunnerAutomaticUpdates $root $key
    Restore-RunnerAutomaticUpdates $root $key
    if ((Get-RunnerWindowsUpdatePolicy $key) -ne 0) { throw 'FAIL removal lost the setting the host had before' }
    # Set to 0 after the installation: that is somebody else's choice.
    $root = New-Root 'changed-later'
    $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType DWord -Value 1 -Force
    $null = Disable-RunnerAutomaticUpdates $root $key
    $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType DWord -Value 0 -Force
    Restore-RunnerAutomaticUpdates $root $key
    if ((Get-RunnerWindowsUpdatePolicy $key) -ne 0) { throw 'FAIL removal overwrote a later choice' }
    Write-Host 'PASS removal-restores-the-setting-the-host-had'
} finally {
    if (Test-Path -LiteralPath $parent) { Remove-Item -LiteralPath $parent -Recurse -Force }
    if (Test-Path -LiteralPath $scratch) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
