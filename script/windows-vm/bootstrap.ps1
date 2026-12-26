# Runs elevated once from the unattended first logon. No fleet credentials are used.
param([switch]$JobBaseline, [switch]$ResumeAfterUpdates)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
if ($ResumeAfterUpdates) {
    $JobBaseline = $true
    $HyperVSpike = Test-Path C:\build\provision\hyperv-spike
} else {
    $seed = Get-Volume | Where-Object { $_.DriveLetter -and (Test-Path "$($_.DriveLetter):\bootstrap.ps1") } | Select-Object -First 1
    if (-not $seed) { throw 'Provisioning CD not found' }
    $JobBaseline = $JobBaseline -or (Test-Path "$($seed.DriveLetter):\job-baseline")
    $HyperVSpike = Test-Path "$($seed.DriveLetter):\hyperv-spike"
    if (-not ($JobBaseline -and $HyperVSpike)) { throw 'Hyper-V job-image seed markers are required' }
    New-Item C:\build\provision -ItemType Directory -Force | Out-Null
    Copy-Item "$($seed.DriveLetter):\*.ps1" C:\build\provision -Force
    Copy-Item "$($seed.DriveLetter):\hyperv-spike" C:\build\provision -Force
    Copy-Item "$($seed.DriveLetter):\PowerShell-7.6.7-win-x64.zip" C:\build\provision -Force
    if (Test-Path "$($seed.DriveLetter):\hyperv-runner") {
        Copy-Item "$($seed.DriveLetter):\hyperv-runner" C:\build\provision -Force
        Copy-Item "$($seed.DriveLetter):\motor-winagent-prebuilt.exe","$($seed.DriveLetter):\motor-runner-prebuilt.exe" C:\build\provision -Force
    } else {
        Copy-Item "$($seed.DriveLetter):\motor-winagent" C:\build\provision -Recurse -Force
    }
    # Files copied from a CD retain its read-only attribute; allow later maintenance.
    Get-ChildItem C:\build\provision -File -Recurse | ForEach-Object { $_.IsReadOnly = $false }
}
Start-Transcript C:\build\provision\bootstrap.log -Append
if (-not $ResumeAfterUpdates) { Remove-Item C:\build\provision\FAILED.txt -Force -ErrorAction SilentlyContinue }
try {
    if ($ResumeAfterUpdates) {
        if (-not $HyperVSpike -or -not (Test-Path C:\build\provision\os-updated)) { throw 'OS servicing must complete before resuming Hyper-V setup' }
        if (Test-Path C:\build\provision\FAILED.txt) { throw 'Refusing to resume a failed image' }
        Write-Host 'PASS OS servicing completed before toolchain and PowerShell installation'
    }
    Unregister-ScheduledTask -TaskName MotorBootstrap -Confirm:$false -ErrorAction SilentlyContinue
    # Provisioning needs the synthetic NIC for Windows Update and tool installers.
    $nic = Get-NetAdapter | Where-Object { $_.InterfaceDescription -like '*Hyper-V*' -and $_.Status -eq 'Up' }
    if (-not $nic) { throw 'Hyper-V provisioning network unavailable' }

    if (-not $ResumeAfterUpdates) {
        # Clear autologon and replace the temporary setup passwords with random,
        # guest-local values. Neither password is saved or used for remote access.
        $winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
        Set-ItemProperty $winlogon AutoAdminLogon '0'
        Remove-ItemProperty $winlogon DefaultPassword -ErrorAction SilentlyContinue
        Remove-ItemProperty $winlogon AutoLogonCount -ErrorAction SilentlyContinue
        foreach ($account in @('builder','Administrator')) {
            $bytes = New-Object byte[] 48
            $rng = [Security.Cryptography.RandomNumberGenerator]::Create()
            $rng.GetBytes($bytes)
            $rng.Dispose()
            $password = ConvertTo-SecureString ('Aa1!' + [Convert]::ToBase64String($bytes)) -AsPlainText -Force
            Set-LocalUser $account -Password $password -PasswordNeverExpires $true
        }
        Disable-LocalUser Administrator
        # Permit clean host-initiated shutdown when nobody is logged on.
        New-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' -Name ShutdownWithoutLogon -PropertyType DWord -Value 1 -Force | Out-Null
        Remove-Item C:\Windows\Panther\unattend.xml,C:\Windows\Panther\Unattend\unattend.xml,C:\Windows\System32\Sysprep\unattend.xml -Force -ErrorAction SilentlyContinue
    }

    if (-not $ResumeAfterUpdates) {
        # The offline-applied ISO lacks CET servicing required by .NET 10.
        # Resume as SYSTEM after updates; do not weaken a runtime mitigation.
        $action = New-ScheduledTaskAction -Execute 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' -Argument '-NoProfile -ExecutionPolicy Bypass -File C:\build\provision\finalize-job-baseline.ps1 -BeforeToolchain'
        $trigger = New-ScheduledTaskTrigger -AtStartup
        $trigger.Delay = 'PT30S'
        Register-ScheduledTask -TaskName MotorUpdateFirst -Action $action -Trigger $trigger -User SYSTEM -RunLevel Highest -Force | Out-Null
        Start-ScheduledTask -TaskName MotorUpdateFirst
        return
    }

    & C:\build\provision\setup-guest.ps1 -JobBaseline:$JobBaseline
    if (-not $?) { throw 'Guest toolchain setup failed' }
    & C:\build\provision\setup-job-baseline.ps1 -HyperVSpike:$HyperVSpike
    if (-not $?) { throw 'Job baseline setup failed' }
    foreach ($option in @('/dlv', '/xpr')) {
        & cscript.exe //nologo C:\Windows\System32\slmgr.vbs $option
        if ($LASTEXITCODE -ne 0) { throw "Licensing status collection failed: $option" }
    }
    $action = New-ScheduledTaskAction -Execute 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' -Argument '-NoProfile -ExecutionPolicy Bypass -File C:\build\provision\finalize-job-baseline.ps1'
    $trigger = New-ScheduledTaskTrigger -AtStartup
    Register-ScheduledTask -TaskName MotorFinalize -Action $action -Trigger $trigger -User SYSTEM -RunLevel Highest -Force | Out-Null
    Set-Content C:\build\provision\provisioned (Get-Date -Format o)
} catch {
    if (-not (Test-Path C:\build\provision\FAILED.txt)) { $_ | Out-String | Set-Content C:\build\provision\FAILED.txt }
    # Setup can fail before the finalizer exists. Close the transcript and
    # power off the failed image rather than leaving the VM slot occupied.
    Stop-Transcript
    Stop-Computer -Force
    exit 1
} finally {
    if (-not (Test-Path C:\build\provision\FAILED.txt)) { Stop-Transcript }
}
# Start only after successful setup and a closed transcript; later passes run at startup.
Start-ScheduledTask -TaskName MotorFinalize
