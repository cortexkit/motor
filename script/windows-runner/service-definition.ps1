# Keep fresh installs and host-only updates on the same SCM command and environment.
function Get-RunnerVmMemoryField([string]$Config) {
    # The installer writes a decimal value at the top level of vm.toml.
    $topLevel = [regex]::new('(?m)^[ \t]*\[').Split($Config, 2)[0]
    $fields = [regex]::Matches($topLevel, '(?m)^[ \t]*memory_mib[ \t]*=[ \t]*([0-9]+)[ \t]*(?:#[^\r\n]*)?\r?$')
    if ($fields.Count -ne 1) { throw 'Expected one top-level decimal memory_mib in the installed vm.toml' }
    return $fields[0].Groups[1]
}

# Processors of the job VM. The key is absent until an operator chooses a count;
# the runner then gives the VM 4. Jobs book and pay for 4 vCPUs either way.
function Get-RunnerVmProcessorsLine([string]$Config) {
    $topLevel = [regex]::new('(?m)^[ \t]*\[').Split($Config, 2)[0]
    $lines = [regex]::Matches($topLevel, '(?m)^[ \t]*[''"]?vm_processors\b[^\r\n]*(?:\r?\n|\z)')
    if (-not $lines.Count) { return $null }
    $line = [regex]::Match($lines[0].Value, '\A[ \t]*vm_processors[ \t]*=[ \t]*([0-9]+)[ \t]*(?:#[^\r\n]*)?\r?\n?\z')
    if ($lines.Count -ne 1 -or -not $line.Success) { throw 'Expected at most one top-level decimal vm_processors in the installed vm.toml' }
    return [pscustomobject]@{
        Index=$lines[0].Index; Length=$lines[0].Length
        ValueIndex=$lines[0].Index + $line.Groups[1].Index; Value=$line.Groups[1].Value
    }
}

function Get-RunnerVmProcessors([string]$Config) {
    $line = Get-RunnerVmProcessorsLine $Config
    if ($line) { return $line.Value }
    return '4'
}

# Return the configuration with this processor count, or without the key when
# the count is empty. Every other byte stays as it was.
function Set-RunnerVmProcessors([string]$Config, [string]$VmProcessors) {
    $line = Get-RunnerVmProcessorsLine $Config
    if (-not $VmProcessors) {
        if ($line) { return $Config.Remove($line.Index, $line.Length) }
        return $Config
    }
    if ($line) { return $Config.Remove($line.ValueIndex, $line.Value.Length).Insert($line.ValueIndex, $VmProcessors) }
    # Put a new key above memory_mib: that is always at the top level, before
    # any table, and works even if the file has no final line break.
    $memory = (Get-RunnerVmMemoryField $Config).Index
    $start = $Config.LastIndexOf([char]10, $memory) + 1
    $newline = if ($Config.Contains("`r`n")) { "`r`n" } else { "`n" }
    return $Config.Insert($start, "vm_processors = $VmProcessors$newline")
}

# Older runners refuse to start when vm.toml has a key they don't know. A
# release's runner and hyperv.ps1 ship together, so the script's parameters
# tell whether that runner knows vm_processors, without running it.
function Test-RunnerVmProcessorsSupport([string]$HypervScript) {
    $tokens = $null; $errors = $null
    $ast = [Management.Automation.Language.Parser]::ParseFile($HypervScript, [ref]$tokens, [ref]$errors)
    if ($errors.Count -or -not $ast.ParamBlock) { return $false }
    return [bool]@($ast.ParamBlock.Parameters | Where-Object { $_.Name.VariablePath.UserPath -ceq 'VmProcessors' }).Count
}

function Close-RunnerQualificationGate([string]$Root) {
    Assert-RunnerPrivateDirectory "$Root\state\ally"
    $marker = [IO.File]::Open("$Root\state\ally\qualification-required", [IO.FileMode]::Create, [IO.FileAccess]::Write, [IO.FileShare]::Read)
    try { $marker.Flush($true) } finally { $marker.Dispose() }
    Write-Host 'Fleet admission closed: runner awaiting qualification. Only a full passing qualification or an elevated operator override opens it.'
}

function Assert-RunnerQualificationCapable([string]$Root) {
    if ((Get-RunnerQualificationGateVersion $Root) -cne 'qualification-gate-v1') {
        Set-Service -Name MotorRunner -StartupType Disabled -ErrorAction Stop
        throw 'MotorRunner left stopped with startup disabled: this binary cannot gate fleet admission. Install a gate-capable release before starting it. To accept ungated fleet jobs deliberately, run from an elevated shell: Set-Service -Name MotorRunner -StartupType Automatic; Start-Service -Name MotorRunner'
    }
}

function Set-RunnerServiceRecovery([string]$LogPath) {
    $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\sc.exe" -ArgumentList @('failure', 'MotorRunner', 'reset=', '86400', 'actions=', 'restart/5000/restart/15000/restart/60000') -Operation 'configure runner service recovery' -LogPath $LogPath
    $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\sc.exe" -ArgumentList @('failureflag', 'MotorRunner', '1') -Operation 'enable runner recovery on service failure' -LogPath $LogPath
}

function Open-RunnerQualificationGate([string]$Root) {
    & "$Root\bin\motor-runner.exe" resume --instance ally-qualification --state-root "$Root\state"
    if ($LASTEXITCODE -ne 0) { throw 'Qualification passed but fleet admission could not be opened; runner remains gated' }
}

function Get-RunnerMetricsArguments([string]$MetricsEndpoint, [string]$MetricsHostId) {
    if ([bool]$MetricsEndpoint -ne [bool]$MetricsHostId) { throw 'MetricsEndpoint and MetricsHostId must be supplied together' }
    if (-not $MetricsEndpoint) { return '' }
    $uri = $null
    if ($MetricsEndpoint -cnotmatch '\Ahttps://[A-Za-z0-9.\-:\[\]]+/?\z' -or
        -not [Uri]::TryCreate($MetricsEndpoint, [UriKind]::Absolute, [ref]$uri) -or
        -not $uri.Host -or $uri.Port -lt 1 -or $uri.Port -gt 65535) { throw 'MetricsEndpoint must be an HTTPS origin' }
    if ($MetricsHostId -cnotmatch '\A[A-Za-z0-9._-]{1,64}\z') { throw 'MetricsHostId must match [A-Za-z0-9._-]{1,64}' }
    return " --metrics-push --metrics-endpoint $MetricsEndpoint --metrics-host-id $MetricsHostId"
}

function Get-RunnerMetricsSettings([string]$Binary) {
    $tokens = @([regex]::Matches($Binary, '"[^"]*"|\S+') | ForEach-Object { $_.Value.Trim('"') })
    $endpoint = ''; $hostId = ''; $push = $false
    for ($i = 0; $i -lt $tokens.Count; $i++) {
        switch -CaseSensitive -Regex ($tokens[$i]) {
            '^--metrics-push$' { $push = $true }
            '^--metrics-(endpoint|host-id)(?:=(.*))?$' {
                $name = $Matches[1]
                if ($Matches.ContainsKey(2)) { $value = $Matches[2] } else {
                    $i++; if ($i -ge $tokens.Count) { throw 'Missing metrics option value in service command' }; $value = $tokens[$i]
                }
                if ($name -eq 'endpoint') { $endpoint = $value } else { $hostId = $value }
            }
        }
    }
    $null = Get-RunnerMetricsArguments $endpoint $hostId
    if ($push -ne [bool]$endpoint) { throw 'Incomplete metrics settings in service command' }
    return @{ MetricsEndpoint=$endpoint; MetricsHostId=$hostId }
}

function Set-RunnerMetricsCommand([string]$Binary, [string]$MetricsEndpoint, [string]$MetricsHostId) {
    $null = Get-RunnerMetricsSettings $Binary
    $suffix = Get-RunnerMetricsArguments $MetricsEndpoint $MetricsHostId
    return ([regex]::Replace($Binary, '\s+--metrics-(?:push\b|(?:endpoint|host-id)(?:=|\s+)(?:"[^"]*"|\S+))', '') + $suffix)
}

function Invoke-RunnerMetricsKey([string]$Root) {
    # Monitor storage belongs to the LocalSystem service, not the elevated operator.
    # The wrapper and captured key must stay private to SYSTEM and Administrators.
    $evidence = 'C:\motor-runner-evidence\metrics-key-' + [Guid]::NewGuid().ToString('N')
    if (Test-Path -LiteralPath $evidence) { throw 'Fresh metrics-key evidence directory required' }
    New-Item -ItemType Directory -Path $evidence -ErrorAction Stop | Out-Null
    & icacls.exe $evidence /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' /Q | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Cannot protect metrics-key evidence directory' }
    $wrapper = "$evidence\run.cmd"
    # Batch expansion must not reinterpret percent signs in an installation path.
    $batchRoot = $Root.Replace('%', '%%')
    @"
@echo off
setlocal DisableDelayedExpansion
"$batchRoot\bin\motor-runner.exe" metrics-key --instance ally --state-root "$batchRoot\state" > "$evidence\metrics-key.log" 2>&1
set "runner_exit=%errorlevel%"
>"$evidence\exit.tmp" echo %runner_exit%
move /y "$evidence\exit.tmp" "$evidence\exit.txt" >nul
exit /b %runner_exit%
"@ | Set-Content -LiteralPath $wrapper -Encoding ascii -ErrorAction Stop
    $name = 'MotorRunnerMetricsKey-' + [Guid]::NewGuid().ToString('N')
    try {
        $action = New-ScheduledTaskAction -Execute "$env:SystemRoot\System32\cmd.exe" -Argument "/d /c `"$wrapper`"" -ErrorAction Stop
        $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 1) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ErrorAction Stop
        Register-ScheduledTask -TaskName $name -Action $action -Settings $settings -User SYSTEM -RunLevel Highest -Force -ErrorAction Stop | Out-Null
        Start-ScheduledTask $name -ErrorAction Stop
        $deadline = [DateTime]::UtcNow.AddMinutes(1)
        while (-not (Test-Path -LiteralPath "$evidence\exit.txt")) {
            if ([DateTime]::UtcNow -ge $deadline) {
                Stop-ScheduledTask $name -ErrorAction SilentlyContinue
                throw "metrics-key timeout; preserve $evidence"
            }
            Start-Sleep -Milliseconds 200
        }
        $code = [int](Get-Content -LiteralPath "$evidence\exit.txt" -Raw -ErrorAction Stop).Trim()
        $output = @(Get-Content -LiteralPath "$evidence\metrics-key.log" -ErrorAction Stop)
        if ($code -ne 0) { throw "metrics-key failed with exit code ${code}:`n$($output -join [Environment]::NewLine)" }
        $output
    } finally { Unregister-ScheduledTask $name -Confirm:$false -ErrorAction SilentlyContinue }
}

function Assert-RunnerServiceCommand([string]$Expected) {
    $actual = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\MotorRunner').ImagePath
    if ($actual -cne $Expected) { throw "MotorRunner service command mismatch: $actual" }
    Write-Host "Verified MotorRunner command: $actual"
}

function Get-RunnerServiceDefinition([string]$Root, [string]$MetricsEndpoint = '', [string]$MetricsHostId = '') {
    $metrics = Get-RunnerMetricsArguments $MetricsEndpoint $MetricsHostId
    # Returned files hold their budget for an hour after their job ends. A budget
    # for only one or two maximum-size returns leaves the slot idle for that hour.
    return [pscustomobject]@{
        binary = ('"{0}\bin\motor-runner.exe" service --instance ally --state-root "{0}\state" --backend windows-vm --vm-config "{0}\vm.toml" --return-chunked-max-bytes 134217728 --return-budget-bytes 2147483648' -f $Root) + $metrics
        display_name = 'Motor offline Hyper-V runner'
        start = 'auto'
        dependencies = @('vmms')
        environment = @("HOME=$Root\service-home", 'PATH=C:\Windows\System32;C:\Windows;C:\Program Files\Git\cmd;C:\Program Files\Git\bin')
    }
}
