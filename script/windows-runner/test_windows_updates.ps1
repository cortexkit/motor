# Checks the Windows Update policy for automatic downloads and weekly-window
# installs on throwaway keys of the current user, so it needs no elevation and
# never touches the machine's policy.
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
function Reset-PolicyKey([string]$Key) {
    if (Test-Path -LiteralPath $Key) { Remove-Item -LiteralPath $Key -Recurse -Force }
}
function Assert-Absent([string]$Key, [string]$Name) {
    $item = Get-Item -LiteralPath $Key
    if ($item.GetValueNames() -contains $Name) { throw "FAIL $Name should be absent" }
}
function Assert-Value([string]$Key, [string]$Name, [string]$Kind, $Expected) {
    $item = Get-Item -LiteralPath $Key
    if ($item.GetValueNames() -notcontains $Name) { throw "FAIL $Name is absent, expected $Kind value '$Expected'" }
    $actualKind = $item.GetValueKind($Name).ToString()
    if ($actualKind -cne $Kind) { throw "FAIL $Name has type $actualKind, expected $Kind" }
    $actual = $item.GetValue($Name, $null)
    if ($Kind -eq 'String') {
        if ($actual -cne $Expected) { throw "FAIL $Name is '$actual', expected '$Expected'" }
    } elseif ($actual -ne $Expected) {
        throw "FAIL $Name is '$actual', expected '$Expected'"
    }
}
function Assert-InstalledSet([string]$Key) {
    Assert-Value $Key 'NoAutoUpdate' 'DWord' 0
    Assert-Value $Key 'AUOptions' 'DWord' 3
    Assert-Value $Key 'NoAutoRebootWithLoggedOnUsers' 'DWord' 1
}
try {
    # Fresh key: the three DWORDs are written, recorded as absent, and a second
    # run changes nothing. Restoring puts the key back to all three absent.
    $root = New-Root 'fresh'
    if (-not (Set-RunnerWindowsUpdatePolicy $root $key)) { throw 'FAIL a fresh key was reported as already correct' }
    Assert-InstalledSet $key
    $recordPath = "$root\windows-update-policy-before.json"
    $recordBefore = Get-Content -LiteralPath $recordPath -Raw
    foreach ($entry in @((Get-Content -LiteralPath $recordPath -Raw | ConvertFrom-Json).values)) {
        if ($entry.present) { throw "FAIL $($entry.name) was not recorded as absent" }
    }
    if (Set-RunnerWindowsUpdatePolicy $root $key) { throw 'FAIL an unchanged policy was reported as changed' }
    if ((Get-Content -LiteralPath $recordPath -Raw) -cne $recordBefore) { throw 'FAIL an unchanged run rewrote the record' }
    Restore-RunnerWindowsUpdatePolicy $root $key
    Assert-Absent $key 'NoAutoUpdate'
    Assert-Absent $key 'AUOptions'
    Assert-Absent $key 'NoAutoRebootWithLoggedOnUsers'
    Restore-RunnerWindowsUpdatePolicy $root $key
    Assert-Absent $key 'NoAutoUpdate'
    # Without a record, restore leaves the key alone.
    Reset-PolicyKey $key
    $null = New-ItemProperty -Path $key -Name NoAutoUpdate -PropertyType DWord -Value 0 -Force
    $noRecordRoot = New-Root 'no-record'
    Restore-RunnerWindowsUpdatePolicy $noRecordRoot $key
    Assert-Value $key 'NoAutoUpdate' 'DWord' 0
    Write-Host 'PASS automatic-downloads-and-weekly-installs-are-set-once-and-restored'

    # Drift in any of the three values, including a string or QWORD holding the
    # expected number, is corrected without touching other policies or the record.
    Reset-PolicyKey $key
    $null = New-ItemProperty -Path $key -Name UseWUServer -PropertyType DWord -Value 1 -Force
    $null = New-ItemProperty -Path $key -Name WUServer -PropertyType String -Value 'http://wsus.invalid' -Force
    $root = New-Root 'drift'
    $null = Set-RunnerWindowsUpdatePolicy $root $key
    $recordBefore = Get-Content -LiteralPath "$root\windows-update-policy-before.json" -Raw
    $drifts = @(
        @{ name = 'NoAutoUpdate'; kind = 'DWord'; value = 1 },
        @{ name = 'AUOptions'; kind = 'DWord'; value = 4 },
        @{ name = 'NoAutoRebootWithLoggedOnUsers'; kind = 'DWord'; value = 0 },
        @{ name = 'NoAutoUpdate'; kind = 'String'; value = '0' },
        @{ name = 'AUOptions'; kind = 'String'; value = '3' },
        @{ name = 'NoAutoRebootWithLoggedOnUsers'; kind = 'String'; value = '1' },
        @{ name = 'NoAutoUpdate'; kind = 'QWord'; value = 0 },
        @{ name = 'AUOptions'; kind = 'QWord'; value = 3 },
        @{ name = 'NoAutoRebootWithLoggedOnUsers'; kind = 'QWord'; value = 1 }
    )
    foreach ($drift in $drifts) {
        $null = New-ItemProperty -LiteralPath $key -Name $drift.name -PropertyType $drift.kind -Value $drift.value -Force
        if (Test-RunnerWindowsUpdatePolicy $key) { throw "FAIL a wrong setting counted as correct: $($drift.name) $($drift.kind)" }
        if (-not (Set-RunnerWindowsUpdatePolicy $root $key)) { throw "FAIL drift was not corrected: $($drift.name) $($drift.kind)" }
        Assert-InstalledSet $key
        Assert-Value $key 'UseWUServer' 'DWord' 1
        Assert-Value $key 'WUServer' 'String' 'http://wsus.invalid'
    }
    Remove-ItemProperty -LiteralPath $key -Name AUOptions
    if (Test-RunnerWindowsUpdatePolicy $key) { throw 'FAIL a missing value counted as correct' }
    if (-not (Set-RunnerWindowsUpdatePolicy $root $key)) { throw 'FAIL a removed value was not restored' }
    Assert-InstalledSet $key
    if ((Get-Content -LiteralPath "$root\windows-update-policy-before.json" -Raw) -cne $recordBefore) { throw 'FAIL drift correction overwrote the first record' }
    Restore-RunnerWindowsUpdatePolicy $root $key
    Assert-Absent $key 'NoAutoUpdate'
    Assert-Absent $key 'AUOptions'
    Assert-Absent $key 'NoAutoRebootWithLoggedOnUsers'
    Assert-Value $key 'UseWUServer' 'DWord' 1
    Assert-Value $key 'WUServer' 'String' 'http://wsus.invalid'
    Write-Host 'PASS drift-and-wrong-types-are-corrected-and-other-policies-stay'

    # Mixed absent and present originals come back with their exact types.
    Reset-PolicyKey $key
    $null = New-ItemProperty -Path $key -Name NoAutoUpdate -PropertyType String -Value '1' -Force
    $null = New-ItemProperty -Path $key -Name AUOptions -PropertyType DWord -Value 2 -Force
    $null = New-ItemProperty -Path $key -Name TargetReleaseVersionInfo -PropertyType String -Value '23H2' -Force
    $root = New-Root 'mixed-one'
    $null = Set-RunnerWindowsUpdatePolicy $root $key
    Assert-InstalledSet $key
    Restore-RunnerWindowsUpdatePolicy $root $key
    Assert-Value $key 'NoAutoUpdate' 'String' '1'
    Assert-Value $key 'AUOptions' 'DWord' 2
    Assert-Absent $key 'NoAutoRebootWithLoggedOnUsers'
    Assert-Value $key 'TargetReleaseVersionInfo' 'String' '23H2'

    Reset-PolicyKey $key
    $null = New-ItemProperty -Path $key -Name AUOptions -PropertyType String -Value '2' -Force
    $null = New-ItemProperty -Path $key -Name NoAutoRebootWithLoggedOnUsers -PropertyType DWord -Value 0 -Force
    $root = New-Root 'mixed-two'
    $null = Set-RunnerWindowsUpdatePolicy $root $key
    if (Set-RunnerWindowsUpdatePolicy $root $key) { throw 'FAIL mixed policy was not idempotent once set' }
    Restore-RunnerWindowsUpdatePolicy $root $key
    Assert-Absent $key 'NoAutoUpdate'
    Assert-Value $key 'AUOptions' 'String' '2'
    Assert-Value $key 'NoAutoRebootWithLoggedOnUsers' 'DWord' 0
    Write-Host 'PASS removal-restores-mixed-values-and-their-types'

    # If the installed set changed in any way after installation, an operator
    # made a later choice: uninstall leaves all three values untouched.
    $laterChoices = @(
        @{ name = 'AUOptions'; kind = 'DWord'; value = 4 },
        @{ name = 'NoAutoUpdate'; kind = 'String'; value = '0' },
        @{ name = 'NoAutoRebootWithLoggedOnUsers'; kind = 'DWord'; value = 0 }
    )
    foreach ($choice in $laterChoices) {
        Reset-PolicyKey $key
        $null = New-ItemProperty -Path $key -Name AUOptions -PropertyType DWord -Value 2 -Force
        $root = New-Root ('later-' + $choice.name + '-' + $choice.kind)
        $null = Set-RunnerWindowsUpdatePolicy $root $key
        $null = New-ItemProperty -LiteralPath $key -Name $choice.name -PropertyType $choice.kind -Value $choice.value -Force
        Restore-RunnerWindowsUpdatePolicy $root $key
        Assert-Value $key $choice.name $choice.kind $choice.value
        # Values of ours that nobody changed are not reverted to pre-install either.
        foreach ($expected in @(@{ name = 'NoAutoUpdate'; value = 0 }, @{ name = 'AUOptions'; value = 3 }, @{ name = 'NoAutoRebootWithLoggedOnUsers'; value = 1 })) {
            if ($expected.name -ne $choice.name) { Assert-Value $key $expected.name 'DWord' $expected.value }
        }
    }
    Reset-PolicyKey $key
    $root = New-Root 'later-removed'
    $null = Set-RunnerWindowsUpdatePolicy $root $key
    Remove-ItemProperty -LiteralPath $key -Name NoAutoRebootWithLoggedOnUsers
    Restore-RunnerWindowsUpdatePolicy $root $key
    Assert-Absent $key 'NoAutoRebootWithLoggedOnUsers'
    Assert-Value $key 'NoAutoUpdate' 'DWord' 0
    Assert-Value $key 'AUOptions' 'DWord' 3
    Write-Host 'PASS removal-never-overwrites-a-later-choice'

    # An original type other than DWord or String refuses before any value changes.
    $unsupported = @(
        @{ kind = 'QWord'; value = 1 },
        @{ kind = 'ExpandString'; value = '%SystemRoot%\policy' },
        @{ kind = 'MultiString'; value = ([string[]]@('one', 'two')) },
        @{ kind = 'Binary'; value = ([byte[]](1, 2, 3)) }
    )
    foreach ($bad in $unsupported) {
        Reset-PolicyKey $key
        # Put other originals on earlier entries: a partial restore would write them.
        $null = New-ItemProperty -Path $key -Name NoAutoUpdate -PropertyType String -Value '7' -Force
        $null = New-ItemProperty -Path $key -Name AUOptions -PropertyType DWord -Value 2 -Force
        $null = New-ItemProperty -Path $key -Name NoAutoRebootWithLoggedOnUsers -PropertyType $bad.kind -Value $bad.value -Force
        $root = New-Root ('refuse-last-' + $bad.kind)
        $null = Set-RunnerWindowsUpdatePolicy $root $key
        $refused = $false
        try { Restore-RunnerWindowsUpdatePolicy $root $key } catch { $refused = $true }
        if (-not $refused) { throw "FAIL original type $($bad.kind) was not refused" }
        Assert-InstalledSet $key
    }
    # The same when the unsupported original is the very first entry.
    Reset-PolicyKey $key
    $null = New-ItemProperty -Path $key -Name NoAutoUpdate -PropertyType QWord -Value 0 -Force
    $null = New-ItemProperty -Path $key -Name NoAutoRebootWithLoggedOnUsers -PropertyType String -Value '9' -Force
    $root = New-Root 'refuse-first'
    $null = Set-RunnerWindowsUpdatePolicy $root $key
    $refused = $false
    try { Restore-RunnerWindowsUpdatePolicy $root $key } catch { $refused = $true }
    if (-not $refused) { throw 'FAIL a QWord original was not refused' }
    Assert-InstalledSet $key
    Write-Host 'PASS unsupported-original-types-refuse-before-changing-anything'
} finally {
    if (Test-Path -LiteralPath $parent) { Remove-Item -LiteralPath $parent -Recurse -Force }
    if (Test-Path -LiteralPath $scratch) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
