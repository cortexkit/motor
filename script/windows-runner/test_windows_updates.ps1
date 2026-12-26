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
    $null = New-Item -Path $Key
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
    $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType DWord -Value 0
    $noRecordRoot = New-Root 'no-record'
    Restore-RunnerWindowsUpdatePolicy $noRecordRoot $key
    Assert-Value $key 'NoAutoUpdate' 'DWord' 0
    Write-Host 'PASS automatic-downloads-and-weekly-installs-are-set-once-and-restored'

    # Drift in any of the three values, including a string or QWORD holding the
    # expected number, is corrected without touching other policies or the record.
    Reset-PolicyKey $key
    $null = New-ItemProperty -LiteralPath $key -Name UseWUServer -PropertyType DWord -Value 1
    $null = New-ItemProperty -LiteralPath $key -Name WUServer -PropertyType String -Value 'http://wsus.invalid'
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
    $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType String -Value '1'
    $null = New-ItemProperty -LiteralPath $key -Name AUOptions -PropertyType DWord -Value 2
    $null = New-ItemProperty -LiteralPath $key -Name TargetReleaseVersionInfo -PropertyType String -Value '23H2'
    $root = New-Root 'mixed-one'
    $null = Set-RunnerWindowsUpdatePolicy $root $key
    Assert-InstalledSet $key
    Restore-RunnerWindowsUpdatePolicy $root $key
    Assert-Value $key 'NoAutoUpdate' 'String' '1'
    Assert-Value $key 'AUOptions' 'DWord' 2
    Assert-Absent $key 'NoAutoRebootWithLoggedOnUsers'
    Assert-Value $key 'TargetReleaseVersionInfo' 'String' '23H2'

    Reset-PolicyKey $key
    $null = New-ItemProperty -LiteralPath $key -Name AUOptions -PropertyType String -Value '2'
    $null = New-ItemProperty -LiteralPath $key -Name NoAutoRebootWithLoggedOnUsers -PropertyType DWord -Value 0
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
        $null = New-ItemProperty -LiteralPath $key -Name AUOptions -PropertyType DWord -Value 2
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

    # A first Set refuses an original type it cannot restore: no backup file (not
    # even a temporary one) and no registry change at all.
    $unsupported = @(
        @{ kind = 'QWord'; value = 1 },
        @{ kind = 'ExpandString'; value = '%SystemRoot%\policy' },
        @{ kind = 'MultiString'; value = ([string[]]@('one', 'two')) },
        @{ kind = 'Binary'; value = ([byte[]](1, 2, 3)) }
    )
    foreach ($bad in $unsupported) {
        Reset-PolicyKey $key
        $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType String -Value '7'
        $null = New-ItemProperty -LiteralPath $key -Name AUOptions -PropertyType DWord -Value 2
        $null = New-ItemProperty -LiteralPath $key -Name NoAutoRebootWithLoggedOnUsers -PropertyType $bad.kind -Value $bad.value
        $null = New-ItemProperty -LiteralPath $key -Name UseWUServer -PropertyType DWord -Value 1
        $root = New-Root ('refuse-install-last-' + $bad.kind)
        $refused = $false
        try { $null = Set-RunnerWindowsUpdatePolicy $root $key } catch { $refused = $true }
        if (-not $refused) { throw "FAIL install did not refuse original type $($bad.kind)" }
        if (@(Get-ChildItem -LiteralPath $root -Force).Count -ne 0) { throw "FAIL refused install wrote a backup or temp file for $($bad.kind)" }
        Assert-Value $key 'NoAutoUpdate' 'String' '7'
        Assert-Value $key 'AUOptions' 'DWord' 2
        Assert-Value $key 'UseWUServer' 'DWord' 1
        $item = Get-Item -LiteralPath $key
        if ($item.GetValueKind('NoAutoRebootWithLoggedOnUsers').ToString() -cne $bad.kind) { throw "FAIL refused install changed $($bad.kind) value" }
    }
    # Unsupported original on the first entry, with another value still absent.
    Reset-PolicyKey $key
    $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType QWord -Value 0
    $null = New-ItemProperty -LiteralPath $key -Name NoAutoRebootWithLoggedOnUsers -PropertyType String -Value '9'
    $root = New-Root 'refuse-install-first'
    $refused = $false
    try { $null = Set-RunnerWindowsUpdatePolicy $root $key } catch { $refused = $true }
    if (-not $refused) { throw 'FAIL install did not refuse a QWord original on the first entry' }
    if (@(Get-ChildItem -LiteralPath $root -Force).Count -ne 0) { throw 'FAIL refused install on first entry wrote files' }
    Assert-Value $key 'NoAutoUpdate' 'QWord' 0
    Assert-Absent $key 'AUOptions'
    Assert-Value $key 'NoAutoRebootWithLoggedOnUsers' 'String' '9'
    Write-Host 'PASS install-refuses-unsupported-original-types-without-changing-anything'

    # Restoration refuses a backup naming an unsupported original type without
    # touching anything, whether that entry comes first or last.
    foreach ($bad in $unsupported) {
        Reset-PolicyKey $key
        $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType String -Value '7'
        $null = New-ItemProperty -LiteralPath $key -Name AUOptions -PropertyType DWord -Value 2
        $root = New-Root ('refuse-restore-last-' + $bad.kind)
        $null = Set-RunnerWindowsUpdatePolicy $root $key
        $recordPath = "$root\windows-update-policy-before.json"
        $saved = Get-Content -LiteralPath $recordPath -Raw | ConvertFrom-Json
        foreach ($entry in $saved.values) { if ($entry.name -eq 'NoAutoRebootWithLoggedOnUsers') { $entry.present = $true; $entry.kind = $bad.kind } }
        $saved | ConvertTo-Json -Depth 4 -Compress | Set-Content -LiteralPath $recordPath -Encoding UTF8
        Assert-InstalledSet $key
        $refused = $false
        try { Restore-RunnerWindowsUpdatePolicy $root $key } catch { $refused = $true }
        if (-not $refused) { throw "FAIL restore did not refuse backup type $($bad.kind)" }
        Assert-InstalledSet $key
    }
    Reset-PolicyKey $key
    $null = New-ItemProperty -LiteralPath $key -Name AUOptions -PropertyType String -Value '9'
    $root = New-Root 'refuse-restore-first'
    $null = Set-RunnerWindowsUpdatePolicy $root $key
    $recordPath = "$root\windows-update-policy-before.json"
    $saved = Get-Content -LiteralPath $recordPath -Raw | ConvertFrom-Json
    foreach ($entry in $saved.values) { if ($entry.name -eq 'NoAutoUpdate') { $entry.present = $true; $entry.kind = 'QWord' } }
    $saved | ConvertTo-Json -Depth 4 -Compress | Set-Content -LiteralPath $recordPath -Encoding UTF8
    $refused = $false
    try { Restore-RunnerWindowsUpdatePolicy $root $key } catch { $refused = $true }
    if (-not $refused) { throw 'FAIL restore did not refuse a QWord backup entry on the first value' }
    Assert-InstalledSet $key
    Write-Host 'PASS restore-refuses-unsupported-backup-types-untouched'

    # Malformed backups (wrong name, duplicate name, missing entry, non-boolean
    # present) are refused by both Set on an existing backup and Restore, before
    # either changes the policy.
    $malformed = @('wrong-name', 'duplicate', 'missing-entry', 'non-boolean-present')
    foreach ($case in $malformed) {
        Reset-PolicyKey $key
        $null = New-ItemProperty -LiteralPath $key -Name NoAutoUpdate -PropertyType DWord -Value 2
        $root = New-Root ('malformed-' + $case)
        $null = Set-RunnerWindowsUpdatePolicy $root $key
        $recordPath = "$root\windows-update-policy-before.json"
        $saved = Get-Content -LiteralPath $recordPath -Raw | ConvertFrom-Json
        switch ($case) {
            'wrong-name' { $saved.values[0].name = 'UseWUServer' }
            'duplicate' { $saved.values[1].name = $saved.values[0].name }
            'missing-entry' { $saved.values = @($saved.values[0], $saved.values[1]) }
            'non-boolean-present' { $saved.values[0].present = 'false' }
        }
        $saved | ConvertTo-Json -Depth 4 -Compress | Set-Content -LiteralPath $recordPath -Encoding UTF8

        # An update must refuse the bad record before correcting this drift.
        $null = New-ItemProperty -LiteralPath $key -Name AUOptions -PropertyType DWord -Value 4 -Force
        $refused = $false
        try { $null = Set-RunnerWindowsUpdatePolicy $root $key } catch { $refused = $true }
        if (-not $refused) { throw "FAIL Set accepted malformed backup: $case" }
        Assert-Value $key 'NoAutoUpdate' 'DWord' 0
        Assert-Value $key 'AUOptions' 'DWord' 4
        Assert-Value $key 'NoAutoRebootWithLoggedOnUsers' 'DWord' 1

        # Put our set back so an unguarded Restore would have rewritten NoAutoUpdate.
        $null = New-ItemProperty -LiteralPath $key -Name AUOptions -PropertyType DWord -Value 3 -Force
        $refused = $false
        try { Restore-RunnerWindowsUpdatePolicy $root $key } catch { $refused = $true }
        if (-not $refused) { throw "FAIL Restore accepted malformed backup: $case" }
        Assert-InstalledSet $key
    }
    Write-Host 'PASS malformed-backups-refuse-before-policy-or-restore-changes'
} finally {
    if (Test-Path -LiteralPath $parent) { Remove-Item -LiteralPath $parent -Recurse -Force }
    if (Test-Path -LiteralPath $scratch) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
