# Runs without Hyper-V or elevation: the questions to Hyper-V are fixtures, while
# the production functions of the job monitor execute unchanged.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'hyperv.ps1'), [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw "Hyper-V script parse failed: $errors" }
foreach ($name in @('Owned-VM','Get-IsolationRefusal','Get-IsolatedJobVM','Test-SampleDue')) {
    $function = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name }, $true)
    if (-not $function) { throw "Missing production function $name" }
    . ([scriptblock]::Create($function.Extent.Text))
}
foreach ($name in @('ownershipRefusal','enhancedSessionRefusal')) {
    $assignment = $ast.Find({ param($node) $node -is [Management.Automation.Language.AssignmentStatementAst] -and $node.Left.Extent.Text -eq "`$$name" }, $true)
    if (-not $assignment) { throw "Missing production text $name" }
    . ([scriptblock]::Create($assignment.Extent.Text))
}
$prefix = 'motor-ally-'; $owner = 'MotorRunner:fixture'
$id = [Guid]::NewGuid().ToString()
$script:failures = 0; $script:enhanced = $false; $script:questions = 0; $script:events = @(); $script:notes = "$owner`:$id"
function Get-VM {
    param($Name, $ErrorAction)
    $script:questions++
    if ($script:failures -gt 0) {
        $script:failures--
        if ($ErrorAction -eq 'Stop') { throw 'fixture: the management service is restarting' }
        return
    }
    return [pscustomobject]@{Name=$Name; Notes=$script:notes; Generation=2; State='Running'}
}
function Get-VMHardDiskDrive { param($VM) return @() }
function Get-VMNetworkAdapter { param($VM, $ErrorAction) }
function Get-VMComPort { param($VMName, $ErrorAction) }
function Get-VMIntegrationService { param($VM, $ErrorAction) }
function Get-VMHost { param($ErrorAction) return [pscustomobject]@{EnableEnhancedSessionMode=$script:enhanced} }
function Job-Path([string]$Id) { return "fixture-$Id" }
function Evidence([string]$Id, [string]$Event, $Detail) { $script:events += $Event }
function Get-Failure([scriptblock]$Action) {
    try { $null = & $Action } catch { return [string]$_.Exception.Message }
    throw 'FAIL: expected an error'
}

$script:failures = 3
$vm = Get-IsolatedJobVM $id -PauseMilliseconds 1
if ($vm.State -ne 'Running' -or $script:questions -ne 4) { throw 'FAIL short outage ended the job' }
if ($script:events -notcontains 'host-isolation-unanswered') { throw 'FAIL the outage left no record' }
Write-Host 'PASS unanswered-questions-do-not-end-the-job'

$script:failures = [int]::MaxValue
$clock = [Diagnostics.Stopwatch]::StartNew()
$failure = Get-Failure { Get-IsolatedJobVM $id -UnansweredSeconds 0.2 -PauseMilliseconds 10 }
if ($failure -notmatch 'did not say for 0.2 seconds' -or $failure -notmatch 'restarting' -or $clock.ElapsedMilliseconds -lt 200) { throw "FAIL lasting outage: $failure" }
Write-Host 'PASS a-lasting-outage-ends-the-job-with-its-reason'

$script:failures = 0; $script:enhanced = $true; $script:questions = 0
$failure = Get-Failure { Get-IsolatedJobVM $id }
if ($failure -notmatch 'Enhanced Session Mode' -or $script:questions -ne 1) { throw "FAIL enhanced session: $failure" }
Write-Host 'PASS an-answer-that-the-vm-is-not-isolated-ends-the-job-at-once'

$script:enhanced = $false; $script:notes = 'someone else'; $script:questions = 0
$failure = Get-Failure { Get-IsolatedJobVM $id }
if ($failure -notmatch 'ownership mismatch' -or $script:questions -ne 1) { throw "FAIL ownership: $failure" }
Write-Host 'PASS a-foreign-vm-ends-the-job-at-once'

$start = [DateTime]::new(2026, 1, 1, 0, 0, 0, [DateTimeKind]::Utc)
$last = $null; $written = 0
# An hour of samples, four a second, with one change of state on the way.
foreach ($sample in 0..14399) {
    $now = $start.AddMilliseconds(250 * $sample)
    $state = 'Running'
    if ($sample -eq 7001) { $state = 'Paused' }
    if (Test-SampleDue $state $last $now) { $written++; $last = @{state=$state; utc=$now} }
}
if ($written -lt 60 -or $written -gt 63) { throw "FAIL an hour wrote $written samples" }
Write-Host 'PASS an-hour-of-samples-writes-changes-and-one-line-a-minute'
