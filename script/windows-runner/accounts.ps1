# SID-based local policy edits. Preserve every unrelated trustee and assignment.

# secedit /export lists a local account by its name, not its SID, so a trustee
# is resolved to a SID before any comparison. Tests replace the name lookup.
$script:RunnerResolveTrusteeName = {
    param($name)
    ([Security.Principal.NTAccount]::new($name)).Translate([Security.Principal.SecurityIdentifier]).Value
}
function Resolve-RunnerTrusteeSid([string]$Trustee) {
    $Trustee = $Trustee.Trim()
    if ($Trustee -match '^\*?(S-\d+(?:-\d+)+)$') { return $Matches[1] }
    try { $sid = & $script:RunnerResolveTrusteeName $Trustee } catch { throw "Cannot resolve policy trustee '$Trustee': $_" }
    if ($sid -notmatch '^S-\d+(?:-\d+)+$') { throw "Cannot resolve policy trustee '$Trustee'" }
    $sid
}
function Remove-RunnerBatchRights([string]$Root, [string]$Sid) {
    if ($Sid -notmatch '^S-1-5-21-(\d+-){3}\d+$') { throw 'Expected the owned local account SID' }
    $policy = "$Root\rights.inf"
    $database = "$Root\rights.sdb"
    $rights = @('SeBatchLogonRight','SeDenyInteractiveLogonRight','SeDenyRemoteInteractiveLogonRight','SeDenyNetworkLogonRight','SeDenyServiceLogonRight')
    try {
        & secedit.exe /export /cfg $policy /areas USER_RIGHTS /quiet
        if ($LASTEXITCODE -ne 0) { throw 'Cannot export local user rights' }
        $lines = @(Get-Content -LiteralPath $policy)
        foreach ($right in $rights) {
            $pattern = '^' + $right + '\s*='
            $entry = @($lines | Where-Object { $_ -match $pattern })
            if ($entry.Count -gt 1) { throw "Duplicate assignment $right" }
            $grants = @()
            if (-not $entry.Count) { continue }
            $grants = @(($entry[0] -split '=',2)[1] -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ -and (Resolve-RunnerTrusteeSid $_) -ne $Sid })
            $lines = @($lines | ForEach-Object { if ($_ -match $pattern) { "$right = " + ($grants -join ',') } else { $_ } })
        }
        $lines | Set-Content -LiteralPath $policy -Encoding Unicode
        & secedit.exe /configure /db $database /cfg $policy /areas USER_RIGHTS /quiet
        if ($LASTEXITCODE -ne 0) { throw 'Cannot remove obsolete local account rights' }
        & secedit.exe /export /cfg $policy /areas USER_RIGHTS /quiet
        if ($LASTEXITCODE -ne 0) { throw 'Cannot verify local user rights cleanup' }
        foreach ($right in $rights) {
            $line = @(Get-Content -LiteralPath $policy | Where-Object { $_ -match ('^' + $right + '\s*=') })
            $present = $line.Count -eq 1 -and @((($line[0] -split '=',2)[1] -split ',') | Where-Object { $_.Trim() -and (Resolve-RunnerTrusteeSid $_) -eq $Sid }).Count -eq 1
            if ($present) { throw "Effective $right still contains obsolete SID" }
        }
    } finally { Remove-Item $policy,$database -Force -ErrorAction SilentlyContinue }
}
function Remove-RunnerPrepAccount([string]$Root, [string]$Sid) {
    if ($Sid -notmatch '^S-1-5-21-(\d+-){3}\d+$') { throw 'Expected the owned motor-prep SID' }
    $account = Get-LocalUser motor-prep -ErrorAction SilentlyContinue
    if ($account -and $account.SID.Value -ne $Sid) { throw 'motor-prep SID changed; refusing legacy account cleanup' }
    Remove-RunnerBatchRights $Root $Sid
    $profiles = @(Get-CimInstance Win32_UserProfile | Where-Object SID -eq $Sid)
    if ($profiles.Count -gt 1) { throw 'Ambiguous motor-prep profile ownership' }
    if ($profiles.Count -eq 1) {
        $profile = $profiles[0]
        if ($profile.LocalPath -notmatch '^C:\\Users\\motor-prep(?:\.[^\\]+)?$' -or $profile.Loaded) {
            throw 'motor-prep profile path changed or is still loaded; preserving it'
        }
        $path = [string]$profile.LocalPath
        if ((Test-Path -LiteralPath $path) -and ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'Reparse motor-prep profile refused'
        }
        $profile | Remove-CimInstance
        if (Test-Path -LiteralPath $path) { throw 'motor-prep profile cleanup did not complete' }
    }
    if ($account) { Remove-LocalUser motor-prep }
}
function Protect-RunnerPath {
    param([string]$Path, [string]$LogPath)
    if (-not $LogPath) { $LogPath = Join-Path $Path 'native-command.jsonl' }
    $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\icacls.exe" -ArgumentList @(
        $Path, '/inheritance:r', '/grant:r', '*S-1-5-18:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F', '/Q'
    ) -Operation "protect runner path $Path" -LogPath $LogPath
    # On Windows client editions a directory an elevated administrator creates
    # is owned by that user, not by Administrators, and the runner refuses a
    # private directory with any other owner. icacls can't set the owner in the
    # same call as the grants.
    $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\icacls.exe" -ArgumentList @(
        $Path, '/setowner', '*S-1-5-32-544', '/Q'
    ) -Operation "set runner path owner $Path" -LogPath $LogPath
}

function Assert-RunnerEventFile([string]$Path) {
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected an ordinary runner event file: $Path"
    }
}

function ConvertTo-RunnerEventSequence([string]$Value, [string]$Path) {
    $sequence = [uint64]0
    if (-not [uint64]::TryParse($Value, [Globalization.NumberStyles]::None, [Globalization.CultureInfo]::InvariantCulture, [ref]$sequence)) {
        throw "Invalid runner event sequence in $Path"
    }
    return $sequence
}

function Read-DrainedRunnerEventSequence([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    Assert-RunnerEventFile $Path
    try {
        $events = Get-Content -LiteralPath $Path -Raw | ConvertFrom-Json
        $pending = $events.pending
    } catch { throw "Cannot read runner lifecycle state at ${Path}: $_" }
    if ($pending -isnot [array]) { throw "Invalid pending lifecycle events in $Path" }
    if ($pending.Length) {
        throw "Refusing to uninstall: $Path contains unsent lifecycle events. Start MotorRunner and MotorHost if stopped, wait for the events to drain, then retry."
    }
    return (ConvertTo-RunnerEventSequence $events.next_seq $Path)
}

function Write-RunnerEventFile([string]$Path, [string]$Content, [switch]$Replace) {
    # Create the file under its destination directory's private ACL and publish
    # it only after the write succeeds. Never truncate an existing file in place.
    $temporary = "$Path.$([Guid]::NewGuid()).tmp"
    try {
        [IO.File]::WriteAllText($temporary, $Content, [Text.UTF8Encoding]::new($false))
        if ($Replace -and (Test-Path -LiteralPath $Path)) {
            Assert-RunnerEventFile $Path
            [IO.File]::Replace($temporary, $Path, [NullString]::Value)
        } else {
            [IO.File]::Move($temporary, $Path)
        }
    } finally { Remove-Item -LiteralPath $temporary -Force -ErrorAction SilentlyContinue }
}

function Save-RunnerEventSequence([string]$Path, [uint64]$Sequence) {
    Write-RunnerEventFile $Path ($Sequence.ToString([Globalization.CultureInfo]::InvariantCulture)) -Replace
}

function Initialize-RunnerEventSequence([string]$Path, [string]$SavedPath, [bool]$RetainedJournal) {
    if (-not $RetainedJournal -or (Test-Path -LiteralPath $Path)) { return }
    if (Test-Path -LiteralPath $SavedPath) {
        Assert-RunnerEventFile $SavedPath
        $sequence = ConvertTo-RunnerEventSequence (Get-Content -LiteralPath $SavedPath -Raw).Trim() $SavedPath
    } else {
        $sequence = 1000000000 + [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
        Write-Warning "No saved runner event sequence for the retained MotorHost journal; seeding next_seq at $sequence."
    }
    $number = $sequence.ToString([Globalization.CultureInfo]::InvariantCulture)
    Write-RunnerEventFile $Path ('{"next_seq":' + $number + ',"pending":[],"jobs":{},"idle":false}')
}

function ConvertTo-RunnerNativeArgument {
    param([AllowNull()][string]$Argument)
    if ($null -eq $Argument -or $Argument.Length -eq 0) { return '""' }
    if ($Argument -notmatch '[\s"]') { return $Argument }
    $builder = [Text.StringBuilder]::new()
    [void]$builder.Append([char]34)
    $backslashes = 0
    foreach ($character in $Argument.ToCharArray()) {
        if ($character -eq [char]92) { $backslashes++; continue }
        if ($character -eq [char]34) {
            for ($index = 0; $index -lt ($backslashes * 2 + 1); $index++) { [void]$builder.Append([char]92) }
            [void]$builder.Append([char]34)
        } else {
            for ($index = 0; $index -lt $backslashes; $index++) { [void]$builder.Append([char]92) }
            [void]$builder.Append($character)
        }
        $backslashes = 0
    }
    for ($index = 0; $index -lt ($backslashes * 2); $index++) { [void]$builder.Append([char]92) }
    [void]$builder.Append([char]34)
    return $builder.ToString()
}

function Get-RunnerQualificationGateVersion([string]$Root) {
    try {
        $version = & "$Root\bin\motor-runner.exe" qualification-gate-version
        if ($LASTEXITCODE -ne 0) { return '' }
        return $version
    } catch {
        return ''
    }
}

function Invoke-RunnerNative {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [string[]]$ArgumentList = @(),
        [Parameter(Mandatory)][string]$Operation,
        [Parameter(Mandatory)][string]$LogPath,
        [ValidateRange(1, 3600)][int]$TimeoutSeconds = 180
    )
    $quotedArguments = @($ArgumentList | ForEach-Object { ConvertTo-RunnerNativeArgument $_ })
    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $FilePath
    $startInfo.Arguments = [string]::Join(' ', [string[]]$quotedArguments)
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardInput = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    $timedOut = $false
    $terminated = $true
    $killError = $null
    $processId = $null
    $exitCode = $null
    $stdout = ''
    $stderr = ''
    try {
        if (-not $process.Start()) { throw "Cannot start native command $Operation" }
        $processId = $process.Id
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        # Native diagnostics are noninteractive; EOF prevents commands waiting for console input.
        $process.StandardInput.Close()
        $finished = $process.WaitForExit([int]([TimeSpan]::FromSeconds($TimeoutSeconds).TotalMilliseconds))
        if (-not $finished) {
            $timedOut = $true
            try { $process.Kill() } catch { $killError = [string]$_ }
            $terminated = $process.WaitForExit(5000)
        }
        if ($stdoutTask.Wait(5000)) { $stdout = $stdoutTask.GetAwaiter().GetResult() }
        if ($stderrTask.Wait(5000)) { $stderr = $stderrTask.GetAwaiter().GetResult() }
        if ($process.HasExited) { $exitCode = $process.ExitCode }
    } finally {
        $process.Dispose()
    }
    $entry = [ordered]@{
        utc = [DateTime]::UtcNow.ToString('o')
        operation = $Operation
        executable = $FilePath
        arguments = [string]::Join(' ', [string[]]$quotedArguments)
        process_id = $processId
        timeout_seconds = $TimeoutSeconds
        timed_out = $timedOut
        termination_confirmed = $terminated
        kill_error = $killError
        exit_code = $exitCode
        stderr = $stderr
    }
    [IO.File]::AppendAllText($LogPath, (ConvertTo-Json -InputObject $entry -Compress) + "`r`n", [Text.UTF8Encoding]::new($false))
    if ($timedOut) { throw "Native command $Operation timed out after $TimeoutSeconds seconds; process_id=$processId; terminated=$terminated; see $LogPath" }
    if ($exitCode -ne 0) { throw "Native command $Operation failed exit=$exitCode; see $LogPath" }
    return [pscustomobject]@{ exit_code=$exitCode; stdout=$stdout; stderr=$stderr }
}

function Format-RunnerHoldWindow([string]$Window) {
    if ($Window -cne 'always') {
        $clock = '(?:[01][0-9]|2[0-3]):[0-5][0-9]'
        $range = [regex]::Match($Window, "\A($clock)-($clock)\z")
        if (-not $range.Success -or $range.Groups[1].Value -ceq $range.Groups[2].Value) {
            throw '-HoldWindow must be always or UTC HH:MM-HH:MM with distinct endpoints'
        }
    }
    return "hold_window = '$Window'"
}

function Resolve-RunnerHoldWriter([string]$Account) {
    try { $sid = ([Security.Principal.NTAccount]::new($Account)).Translate([Security.Principal.SecurityIdentifier]) }
    catch { throw "Cannot resolve -HoldWriter '$Account' to a Windows account: $_" }
    if ($sid.Value -match '\AS-1-5-(?:18|19|20|80-[0-9-]+|82-[0-9-]+)\z') {
        throw "-HoldWriter '$Account' cannot be a built-in or service identity; the Motor runner service uses LocalSystem"
    }
    $user = Get-LocalUser -SID $sid -ErrorAction SilentlyContinue
    if (-not $user -or $user.PrincipalSource -ne 'Local') {
        throw "-HoldWriter '$Account' must name a local Windows user, not a group or a domain account"
    }
    # The local account's RID identifies built-in users even after a rename.
    if ([uint32]($sid.Value.Split('-')[-1]) -lt 1000) {
        throw "-HoldWriter '$Account' cannot be a built-in Windows user"
    }
    if ($user.Name -in @('motor-prep', 'motor-ssh')) { throw "-HoldWriter '$Account' cannot be a Motor runner account" }
    return $sid
}

function Get-RunnerHoldDirectory([string]$Path) {
    try { $item = Get-Item -LiteralPath $Path -Force -ErrorAction Stop }
    catch [Management.Automation.ItemNotFoundException] { return $null }
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Reparse hold directory refused: $Path" }
    if (-not $item.PSIsContainer) { throw "Hold path is not a directory: $Path" }
    return $item
}

function Get-RunnerHoldAccessRules([Security.AccessControl.DirectorySecurity]$Acl) {
    $Acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]) | ForEach-Object {
        "$($_.IdentityReference.Value):$($_.FileSystemRights):$($_.AccessControlType):$($_.IsInherited):$($_.InheritanceFlags):$($_.PropagationFlags)"
    } | Sort-Object
}

function Set-RunnerHoldDirectory([string]$Path, [string]$Sddl) {
    $expected = [Security.AccessControl.DirectorySecurity]::new()
    $expected.SetSecurityDescriptorSddlForm($Sddl)
    if (-not (Get-RunnerHoldDirectory $Path)) {
        # Create with the protected ACL, not ProgramData's inherited rights.
        $null = [IO.Directory]::CreateDirectory($Path, $expected)
    }
    if (-not (Get-RunnerHoldDirectory $Path)) { throw "Missing hold directory: $Path" }
    $acl = Get-Acl -LiteralPath $Path
    # Do not adopt an untrusted directory or a different writer's files.
    if (-not $acl.AreAccessRulesProtected -or
        $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne 'S-1-5-32-544' -or
        ((Get-RunnerHoldAccessRules $acl) -join ',') -cne ((Get-RunnerHoldAccessRules $expected) -join ',')) {
        throw "Unexpected hold directory permissions: $Path"
    }
}

function Initialize-RunnerHoldDirectories([string]$Root, [Security.Principal.SecurityIdentifier]$Writer) {
    if (-not (Get-RunnerHoldDirectory (Split-Path -Parent $Root))) { throw "Missing parent of hold directory: $Root" }
    # Protect the parent as well: permission to delete its children would let
    # another user replace an otherwise protected hold or grant directory.
    Set-RunnerHoldDirectory $Root 'O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;BU)'
    # The writer can read the hold directory and create files (0x1200ab),
    # but can modify/delete only its files (inherit-only 0x1301bf), not the directory.
    Set-RunnerHoldDirectory (Join-Path $Root 'hold') "O:BAG:BAD:P(A;OI;FRFX;;;SY)(A;;0x1200ab;;;$($Writer.Value))(A;OIIO;0x1301bf;;;$($Writer.Value))"
    Set-RunnerHoldDirectory (Join-Path $Root 'grant') 'O:BAG:BAD:P(A;OI;FA;;;SY)(A;OI;FRFX;;;BU)'
}

function Get-RunnerSshConfigBlock([string]$ConfigPath) {
    $item = Get-Item -LiteralPath $ConfigPath -Force -ErrorAction SilentlyContinue
    if (-not $item) { return }
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Refusing a reparse SSH config' }
    $config = [IO.File]::ReadAllText($ConfigPath)
    $markers = [regex]::Matches($config, '(?m)^# (?:BEGIN|END) MOTOR RUNNER[^\r\n]*')
    if ($markers.Count -eq 0) { return }
    $match = [regex]::Match($config, '(?ms)^# BEGIN MOTOR RUNNER\r?\n.*?^# END MOTOR RUNNER(?:\r?\n|\z)')
    if ($markers.Count -ne 2 -or -not $match.Success) { throw 'Ambiguous or malformed SSH ownership block; manual reconciliation required' }
    return @{ Original = $config; Updated = $config.Remove($match.Index, $match.Length) }
}

function Remove-RunnerSshConfigBlock {
    param(
        [Parameter(Mandatory)][string]$ConfigPath,
        [Parameter(Mandatory)][string]$LogPath,
        [string]$SshdPath,
        [string[]]$SshdArguments
    )
    $block = Get-RunnerSshConfigBlock $ConfigPath
    if (-not $block) { return $false }
    [IO.File]::WriteAllText($ConfigPath, $block.Updated, [Text.UTF8Encoding]::new($false))
    if (-not $SshdPath) { $SshdPath = "$env:SystemRoot\System32\OpenSSH\sshd.exe" }
    if (-not $PSBoundParameters.ContainsKey('SshdArguments')) { $SshdArguments = @('-t', '-f', $ConfigPath) }
    try {
        $null = Invoke-RunnerNative -FilePath $SshdPath -ArgumentList $SshdArguments -Operation 'validate SSH config after runner block removal' -LogPath $LogPath
    } catch {
        [IO.File]::WriteAllText($ConfigPath, $block.Original, [Text.UTF8Encoding]::new($false))
        throw "SSH configuration removal failed validation; original restored: $_"
    }
    return $true
}


function Remove-RunnerSshInstallState {
    param(
        [Parameter(Mandatory)]$Installation,
        [Parameter(Mandatory)][string]$SshdConfig,
        [Parameter(Mandatory)][string]$LogPath,
        [string]$SshdPath,
        [string[]]$SshdArguments
    )
    $sshAccount = $Installation.accounts.PSObject.Properties['motor-ssh']
    $account = Get-LocalUser motor-ssh -ErrorAction SilentlyContinue
    if ($account -and (-not $sshAccount -or $account.SID.Value -ne $sshAccount.Value)) { throw 'Account SID changed: motor-ssh; refusing deletion' }
    $homeRecord = $Installation.PSObject.Properties['ssh_home']
    if ($homeRecord -and -not $sshAccount) { throw 'SSH profile lacks an owned account SID' }
    $homePath = if ($homeRecord) { $homeRecord.Value }
    $profiles = if ($sshAccount) { Get-CimInstance Win32_UserProfile | Where-Object SID -eq $sshAccount.Value }
    if (@($profiles).Count -gt 1) { throw 'Ambiguous SSH profile ownership' }
    if ($profiles) {
        if (($homeRecord -and $profiles.LocalPath -ine $homePath) -or $profiles.Loaded) { throw 'SSH profile path changed or is still loaded; close its sessions and retry removal' }
        $homePath = $profiles.LocalPath
    }
    $profileDirectory = if ($homeRecord -or $profiles) {
        if ($homePath -notmatch '^C:\\Users\\motor-ssh(?:\.[^\\/:]+)?$') { throw 'Unexpected SSH home path' }
        Get-Item -LiteralPath $homePath -Force -ErrorAction SilentlyContinue
    }
    if ($profileDirectory -and ($profileDirectory.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Refusing a reparse SSH home' }
    $sshDirectory = Join-Path $Installation.root 'ssh'
    $keys = Get-Item -LiteralPath $sshDirectory -Force -ErrorAction SilentlyContinue
    if ($keys -and ($keys.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Refusing a reparse SSH key directory' }

    $sshValidation = @{ConfigPath=$SshdConfig; LogPath=$LogPath}
    if ($SshdPath) { $sshValidation.SshdPath = $SshdPath }
    if ($PSBoundParameters.ContainsKey('SshdArguments')) { $sshValidation.SshdArguments = $SshdArguments }
    $removedBlock = Remove-RunnerSshConfigBlock @sshValidation
    if ($removedBlock) { Restart-Service sshd }
    if ($keys) { Remove-Item -LiteralPath $sshDirectory -Recurse -Force }
    if ($profiles) { $profiles | Remove-CimInstance }
    if ($profileDirectory -and (Test-Path -LiteralPath $homePath)) { Remove-Item -LiteralPath $homePath -Recurse -Force }
    if ($account) { Remove-LocalUser motor-ssh }
    return $removedBlock
}

# Windows downloads updates by itself (NoAutoUpdate = 0 and AUOptions = 3 of
# "Configure Automatic Updates": download automatically and notify to install),
# while installs and restarts wait for the weekly maintenance window.
# NoAutoRebootWithLoggedOnUsers = 1 also stops restarts while a user is logged on.
$script:RunnerWindowsUpdateKey = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU'
$script:RunnerWindowsUpdateSettings = @(
    @{ Name = 'NoAutoUpdate'; Value = 0 }
    @{ Name = 'AUOptions'; Value = 3 }
    @{ Name = 'NoAutoRebootWithLoggedOnUsers'; Value = 1 }
)

function Get-RunnerWindowsUpdateValue([string]$Key, [string]$Name) {
    if (-not (Test-Path -LiteralPath $Key)) { return @{ present = $false; kind = $null; value = $null } }
    $item = Get-Item -LiteralPath $Key
    # Presence comes from the value list, not from the data being non-empty.
    if ($item.GetValueNames() -notcontains $Name) { return @{ present = $false; kind = $null; value = $null } }
    return @{ present = $true; kind = $item.GetValueKind($Name).ToString(); value = $item.GetValue($Name, $null) }
}

# True only when all three values exist as DWORDs with our numbers: a string or
# QWORD holding the same number is not what Windows reads for these policies.
function Test-RunnerWindowsUpdatePolicy([string]$Key) {
    foreach ($setting in $script:RunnerWindowsUpdateSettings) {
        $current = Get-RunnerWindowsUpdateValue $Key $setting.Name
        if ((-not $current.present) -or $current.kind -ne 'DWord' -or $current.value -isnot [int] -or $current.value -ne $setting.Value) { return $false }
    }
    return $true
}

# Accepts only records holding each of the three names once, with a boolean
# present flag and a restorable kind (DWord or String) for every present value.
function Assert-RunnerWindowsUpdateRecord([object[]]$Entries) {
    $names = @($script:RunnerWindowsUpdateSettings | ForEach-Object { $_.Name })
    if ($Entries.Count -ne $names.Count) { throw 'Windows update policy record must hold exactly the three policy values' }
    $seen = @{}
    foreach ($entry in $Entries) {
        foreach ($prop in @('name', 'present', 'kind', 'value')) {
            if ($null -eq $entry -or $null -eq $entry.PSObject.Properties[$prop]) { throw "Malformed Windows update policy record entry (missing $prop)" }
        }
        if ($names -notcontains $entry.name -or $seen.ContainsKey($entry.name)) { throw "Unexpected or duplicate entry '$($entry.name)' in Windows update policy record" }
        $seen[$entry.name] = $true
        if ($entry.present -isnot [bool]) { throw "Entry '$($entry.name)' in Windows update policy record has a non-boolean present flag" }
        if ($entry.present -and $entry.kind -notin @('DWord', 'String')) {
            throw "Cannot restore Windows update policy value '$($entry.name)' of registry type '$($entry.kind)'; only DWord and String are supported"
        }
    }
}

# Returns whether this call had to set or correct the policy. The first call
# validates and records the machine's own three values (or their absence)
# atomically before touching the policy; later calls validate the saved record.
function Set-RunnerWindowsUpdatePolicy([string]$Root, [string]$Key = $script:RunnerWindowsUpdateKey) {
    $record = "$Root\windows-update-policy-before.json"
    if (Test-Path -LiteralPath $record) {
        Assert-RunnerWindowsUpdateRecord @((Get-Content -LiteralPath $record -Raw | ConvertFrom-Json).values)
    } else {
        $entries = @(foreach ($setting in $script:RunnerWindowsUpdateSettings) {
            $current = Get-RunnerWindowsUpdateValue $Key $setting.Name
            [pscustomobject]@{ name = $setting.Name; present = $current.present; kind = $current.kind; value = $current.value }
        })
        # Refuse an original type we cannot restore before writing backup or policy.
        Assert-RunnerWindowsUpdateRecord $entries
        $temp = "$record.$([Guid]::NewGuid()).tmp"
        try {
            [IO.File]::WriteAllText($temp, (@{ values = $entries } | ConvertTo-Json -Depth 4 -Compress), [Text.Encoding]::UTF8)
            [IO.File]::Move($temp, $record)
        } finally {
            if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Force -ErrorAction SilentlyContinue }
        }
    }
    if (Test-RunnerWindowsUpdatePolicy $Key) { return $false }
    # Create the key only when missing so unrelated policies in it stay intact.
    if (-not (Test-Path -LiteralPath $Key)) { New-Item -Path $Key -Force | Out-Null }
    foreach ($setting in $script:RunnerWindowsUpdateSettings) {
        # -Force also replaces a value of a different registry type.
        New-ItemProperty -LiteralPath $Key -Name $setting.Name -PropertyType DWord -Value $setting.Value -Force -ErrorAction Stop | Out-Null
    }
    if (-not (Test-RunnerWindowsUpdatePolicy $Key)) { throw "Cannot set the Windows update policy in $Key" }
    return $true
}

# Restores the recorded values only while our whole set is still on the key, so
# a later choice by an operator is left alone.
function Restore-RunnerWindowsUpdatePolicy([string]$Root, [string]$Key = $script:RunnerWindowsUpdateKey) {
    $record = "$Root\windows-update-policy-before.json"
    if (-not (Test-Path -LiteralPath $record)) { return }
    $entries = @((Get-Content -LiteralPath $record -Raw | ConvertFrom-Json).values)
    Assert-RunnerWindowsUpdateRecord $entries
    if (-not (Test-RunnerWindowsUpdatePolicy $Key)) { return }
    foreach ($entry in $entries) {
        if (-not $entry.present) {
            Remove-ItemProperty -LiteralPath $Key -Name $entry.name -ErrorAction Stop
        } elseif ($entry.kind -eq 'DWord') {
            New-ItemProperty -LiteralPath $Key -Name $entry.name -PropertyType DWord -Value ([int]$entry.value) -Force -ErrorAction Stop | Out-Null
        } else {
            New-ItemProperty -LiteralPath $Key -Name $entry.name -PropertyType String -Value ([string]$entry.value) -Force -ErrorAction Stop | Out-Null
        }
    }
}
