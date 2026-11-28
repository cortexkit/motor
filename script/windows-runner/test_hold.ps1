# Hold installer fixtures. Run elevated on Windows PowerShell without starting a VM.
param([string]$ScratchRoot = $env:TMPDIR)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. "$PSScriptRoot\accounts.ps1"

foreach ($valid in @('always', '03:00-05:00', '23:00-01:00', '00:00-23:59')) {
    if ((Format-RunnerHoldWindow $valid) -cne "hold_window = '$valid'") { throw "FAIL hold window $valid" }
}
foreach ($invalid in @('', 'Always', 'always ', '01:00-01:00', '3:00-05:00', '24:00-05:00', '03:60-05:00', "03:00-05:00`n")) {
    $refused = $false
    try { $null = Format-RunnerHoldWindow $invalid } catch { $refused = $_.Exception.Message -like '-HoldWindow must be*' }
    if (-not $refused) { throw "FAIL accepted invalid hold window: [$invalid]" }
}
Write-Host 'PASS hold-window-validation'

foreach ($case in @(
    @{sid='S-1-5-32-545'; check='hold-writer-rejects-group'; detail='*must name a local Windows user*'},
    @{sid='S-1-5-18'; check='hold-writer-rejects-built-in-identity'; detail='*cannot be a built-in or service identity*'}
)) {
    $name = ([Security.Principal.SecurityIdentifier]::new($case.sid)).Translate([Security.Principal.NTAccount]).Value
    $refused = $false
    try { $null = Resolve-RunnerHoldWriter $name } catch { $refused = $_.Exception.Message -like $case.detail }
    if (-not $refused) { throw "FAIL $($case.check): $name" }
    Write-Host "PASS $($case.check)"
}

if (-not $ScratchRoot) { $ScratchRoot = Join-Path (Get-Location).Path 'target\scratch' }
$fixture = Join-Path $ScratchRoot ('motor-hold-' + [Guid]::NewGuid().ToString('N'))
$root = Join-Path $fixture 'MotorHold'
$target = Join-Path $fixture 'junction-target'
$writer = [Security.Principal.SecurityIdentifier]::new('S-1-5-21-111-222-333-1001')
$system = 'S-1-5-18'
$users = 'S-1-5-32-545'
$read = [Security.AccessControl.FileSystemRights]'ReadAndExecute, Synchronize'
$write = [Security.AccessControl.FileSystemRights]'ReadAndExecute, CreateFiles, Synchronize'
$modify = [Security.AccessControl.FileSystemRights]'Modify, Synchronize'
New-Item -Path $target -ItemType Directory -Force | Out-Null
try {
    Initialize-RunnerHoldDirectories $root $writer
    Initialize-RunnerHoldDirectories $root $writer
    foreach ($folder in @('hold', 'grant')) {
        $acl = Get-Acl -LiteralPath (Join-Path $root $folder)
        $rules = @($acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]))
        if (-not $acl.AreAccessRulesProtected -or @($rules | Where-Object { $_.IsInherited -or $_.AccessControlType -ne 'Allow' }).Count) {
            throw "FAIL hold directory inherited or unexpected rules: $folder"
        }
        $systemRules = @($rules | Where-Object { $_.IdentityReference.Value -eq $system })
        if ($systemRules.Count -ne 1 -or $systemRules[0].InheritanceFlags -ne 'ObjectInherit') { throw "FAIL hold SYSTEM rule: $folder" }
        if ($folder -eq 'hold') {
            if ($rules.Count -ne 3 -or $systemRules[0].FileSystemRights -ne $read -or
                @($rules | Where-Object { $_.IdentityReference -eq $writer -and $_.FileSystemRights -eq $write -and $_.InheritanceFlags -eq 'None' }).Count -ne 1 -or
                @($rules | Where-Object { $_.IdentityReference -eq $writer -and $_.FileSystemRights -eq $modify -and $_.InheritanceFlags -eq 'ObjectInherit' -and $_.PropagationFlags -eq 'InheritOnly' }).Count -ne 1) {
                throw 'FAIL hold folder writer/reader separation'
            }
        } elseif ($rules.Count -ne 2 -or $systemRules[0].FileSystemRights -ne 'FullControl' -or
            @($rules | Where-Object { $_.IdentityReference.Value -eq $users -and $_.FileSystemRights -eq $read -and $_.InheritanceFlags -eq 'ObjectInherit' }).Count -ne 1) {
            throw 'FAIL grant folder writer/reader separation'
        }
    }
    Write-Host 'PASS hold-directories-separate-writers-and-readers'

    foreach ($folder in @('hold', 'grant')) {
        $path = Join-Path $root $folder
        [IO.Directory]::Delete($path)
        New-Item -Path $path -ItemType Junction -Target $target | Out-Null
        $refused = $false
        try { Initialize-RunnerHoldDirectories $root $writer }
        catch { $refused = $_.Exception.Message -eq "Reparse hold directory refused: $path" }
        if (-not $refused) { throw "FAIL hold installer did not refuse a reparse point: $folder" }
        [IO.Directory]::Delete($path)
        Initialize-RunnerHoldDirectories $root $writer
    }
    Write-Host 'PASS hold-directories-refuse-reparse-points'
} finally {
    foreach ($folder in @('hold', 'grant')) {
        $path = Join-Path $root $folder
        if ([IO.Directory]::Exists($path)) { [IO.Directory]::Delete($path) }
    }
    Remove-Item -LiteralPath $fixture -Recurse -Force
}
