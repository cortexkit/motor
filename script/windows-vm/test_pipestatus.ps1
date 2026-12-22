# Checks in a real Git Bash that recording a pipeline's exit codes changes nothing
# else. Run on Windows with Git installed, from any folder and account:
#   powershell -NoProfile -ExecutionPolicy Bypass -File script/windows-vm/test_pipestatus.ps1
# The job agent cannot be built or started here, so the three texts below repeat
# crates/motor-winagent (environment.rs and pipestatus.rs); a unit test there
# fails when they differ.
$ErrorActionPreference = 'Stop'
$bash = 'C:\Program Files\Git\bin\bash.exe'
$ordinary = @'
-c 'eval -- "$MOTOR_JOB_COMMAND"'
'@
$recorded = @'
-c 'BASH_ENV="C:/ProgramData/MotorPipestatus/pipestatus.sh" exec -a "$0" "$BASH" -c "$MOTOR_JOB_COMMAND"'
'@
$recorder = @'
unset BASH_ENV
trap '{ __motor_ps="${PIPESTATUS[*]}"; set +x; printf "%s\n" "$__motor_ps" 1<>"RECORD_FILE" || :; } 2>/dev/null' EXIT

'@

$work = Join-Path ([IO.Path]::GetTempPath()) ('motor-pipestatus-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $work | Out-Null
$utf8 = [Text.UTF8Encoding]::new($false)
$record = Join-Path $work 'pipestatus'
$startup = Join-Path $work 'pipestatus.sh'
$recorder = $recorder.Replace("`r`n", "`n").Replace('RECORD_FILE', $record.Replace('\', '/'))
[IO.File]::WriteAllText($startup, $recorder, $utf8)
$recorded = $recorded.Replace('C:/ProgramData/MotorPipestatus/pipestatus.sh', $startup.Replace('\', '/'))

function Invoke-Job([string]$Arguments, [string]$Command) {
    [IO.File]::WriteAllText($record, ' ' * 512, $utf8)
    $start = [Diagnostics.ProcessStartInfo]::new($bash, $Arguments)
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = $utf8
    $start.StandardErrorEncoding = $utf8
    $start.EnvironmentVariables['MOTOR_JOB_COMMAND'] = $Command
    # Bash ignores BASH_ENV in a first shell that SSH started. The job agent never
    # runs under SSH, but this script may.
    foreach ($name in 'SSH_CLIENT', 'SSH2_CLIENT') { $start.EnvironmentVariables.Remove($name) }
    $process = [Diagnostics.Process]::Start($start)
    $stdout = $process.StandardOutput.ReadToEndAsync()
    $stderr = $process.StandardError.ReadToEndAsync()
    $process.WaitForExit()
    # `set -x` may print the parts of a pipeline in either order, and starts its
    # lines with one more `+` inside `eval`.
    $lines = $stderr.Result -split "`n" | ForEach-Object { $_.TrimStart('+') }
    $errors = ($lines | Sort-Object -CaseSensitive) -join "`n"
    [pscustomobject]@{
        Result = "exit=$($process.ExitCode)`nstdout=$($stdout.Result)`nstderr=$errors"
        Record = [IO.File]::ReadAllText($record, $utf8).TrimEnd(' ')
    }
}

$none = ''
$cases = @(
    @('false | cat', "1 0`n"),
    @('(exit 4) | (exit 5) | cat', "4 5 0`n"),
    @('set -x; false | cat', "1 0`n"),
    @('set -euo pipefail; false | cat', "1 0`n"),
    @('no-such-tool | cat', "127 0`n"),
    @("cat <<'EOF' | cat`nT:\\ `"`$HOME`" $([char]0xE9)`nEOF`nexit 23", "0 0`n"),
    @('echo "$0 $- [${BASH_ENV-unset}]" | cat', "0 0`n"),
    @('cmd.exe //d //c "exit 7" | cat', "7 0`n"),
    # One entry only: the runner reports nothing for these.
    @('false | cat; echo hi', "0`n"),
    @('false | cat; exec true', $none),
    @("trap 'echo own' EXIT; false | cat", $none)
)
try {
    foreach ($case in $cases) {
        $before = Invoke-Job $ordinary $case[0]
        if ($before.Record -cne $none) { throw "ordinary launch recorded <$($before.Record)>: $($case[0])" }
        $after = Invoke-Job $recorded $case[0]
        if ($after.Result -cne $before.Result) {
            throw "recording changed the result of: $($case[0])`n--- ordinary`n$($before.Result)`n--- recorded`n$($after.Result)"
        }
        if ($after.Record -cne $case[1]) {
            throw "recorded <$($after.Record)>, expected <$($case[1])>: $($case[0])"
        }
    }
} finally {
    Remove-Item -Recurse -Force $work
}
Write-Host "Git Bash pipeline record checks: $($cases.Count) passed"
