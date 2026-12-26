<#
.SYNOPSIS
Replace the host payload from a verified release, in elevated Windows PowerShell 5.1.
.NOTES
Rolling back to a release without configurable VM memory requires -MemoryMiB 8192, because older runners accept only 8192 MiB.
Rolling back to a release without configurable VM processors removes vm_processors from vm.toml, because older runners refuse the key.
#>
[CmdletBinding(DefaultParameterSetName='Release')]
param(
    [Parameter(Mandatory, ParameterSetName='Release')][string]$Bundle,
    [Parameter(Mandatory, ParameterSetName='Rollback')][switch]$Rollback,
    [Parameter(Mandatory, ParameterSetName='Metrics')][switch]$StageMetrics,
    [Parameter(Mandatory, ParameterSetName='Key')][switch]$PrintMetricsKey,
    [Parameter(Mandatory, ParameterSetName='RetireSsh')][switch]$RetireLegacySsh,
    [Parameter(ParameterSetName='Release')][Parameter(ParameterSetName='Rollback')]
    [ValidateSet('8192','9216','10240','11264','12288','13312','14336','15360','16384')][string]$MemoryMiB,
    [Parameter(ParameterSetName='Release')][Parameter(ParameterSetName='Rollback')]
    [ValidateSet('4','5','6','7','8','9','10','11','12','13','14','15','16')][string]$VmProcessors,
    [Parameter(ParameterSetName='Release')][string[]]$Accounts,
    [Parameter(ParameterSetName='Release')][string]$Endpoint,
    [Parameter(ParameterSetName='Release')][string]$HostId,
    [ValidateNotNullOrEmpty()][string]$MetricsEndpoint = '',
    [ValidateNotNullOrEmpty()][string]$MetricsHostId = '',
    [switch]$DisableMetrics,
    [ValidateRange(1, 1800)][int]$ReadyTimeoutSeconds = 300
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$admin = ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin -or $identity.User.Value -eq 'S-1-5-18') { throw 'Run update.ps1 from an elevated administrator shell, not SYSTEM; Administrators ownership is required' }
. "$PSScriptRoot\accounts.ps1"
. "$PSScriptRoot\parent-identity.ps1"
. "$PSScriptRoot\update-functions.ps1"
. "$PSScriptRoot\service-definition.ps1"
$Root = 'C:\ProgramData\MotorRunner'
if ($RetireLegacySsh) {
    Remove-RunnerLegacySsh -Root $Root -SshdConfig 'C:\ProgramData\ssh\sshd_config'
    return
}
$null = Get-RunnerMetricsArguments $MetricsEndpoint $MetricsHostId
if ($DisableMetrics -and ($MetricsEndpoint -or $MetricsHostId)) { throw 'DisableMetrics cannot be combined with metrics settings' }
if ($PrintMetricsKey) {
    Assert-RunnerPrivateDirectory $Root
    Invoke-RunnerMetricsKey $Root
    return
}
if ($StageMetrics) {
    if (-not $MetricsEndpoint -and -not $DisableMetrics) { throw 'StageMetrics requires a metrics pair or DisableMetrics' }
    Assert-RunnerPrivateDirectory $Root
    $definition = Get-RunnerUpdateServiceDefinition
    $definition.binary = Set-RunnerMetricsCommand $definition.binary $MetricsEndpoint $MetricsHostId
    Set-RunnerUpdateServiceDefinition $definition "$Root\installation-native.jsonl"
    Write-Host 'Metrics command staged; MotorRunner was not stopped or started. Applies at the next planned restart.'
    return
}
$sizeOptions = @{}
if ($PSBoundParameters.ContainsKey('MemoryMiB')) { $sizeOptions.MemoryMiB = $MemoryMiB }
if ($PSBoundParameters.ContainsKey('VmProcessors')) { $sizeOptions.VmProcessors = $VmProcessors }
$hostSettings = $null
if ($PSBoundParameters.ContainsKey('Accounts') -or $PSBoundParameters.ContainsKey('Endpoint') -or $PSBoundParameters.ContainsKey('HostId')) {
    . "$PSScriptRoot\hosted.ps1"
    $hostSettings = New-MotorHostSettings $Accounts $Endpoint $HostId
}
Assert-RunnerPrivateDirectory $Root
if (Disable-RunnerAutomaticUpdates $Root) {
    Write-Warning 'Windows could install updates and restart by itself on this host; that is turned off now. Install updates by hand in the weekly window, see README.md.'
}
Invoke-RunnerHostUpdate -Root $Root -Bundle $Bundle -Rollback:$Rollback -ReadyTimeoutSeconds $ReadyTimeoutSeconds -MetricsEndpoint $MetricsEndpoint -MetricsHostId $MetricsHostId -DisableMetrics:$DisableMetrics -HostSettings $hostSettings @sizeOptions
