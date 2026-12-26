# MotorHost state is separate from the replaceable payload and the runner's state.
$script:MotorHostState = 'C:\ProgramData\MotorHost'
$script:MotorHostPipePrefix = 'motor-runner-tenant'
$script:MotorHostAccount = 'NT SERVICE\MotorHost'

function New-MotorHostSettings([string[]]$Accounts, [string]$Endpoint, [string]$HostId) {
    if (-not $Accounts -or @($Accounts | Where-Object { $_ -cnotmatch '\A(acct|org):[0-7][0-9A-HJKMNP-TV-Z]{25}\z' }).Count) {
        throw 'Supply -Accounts with at least one acct: or org: subject followed by a ULID'
    }
    $match = [regex]::Match($Endpoint, '\A(\d{1,3}(?:\.\d{1,3}){3}):([1-9][0-9]{0,4})\z')
    $address = $null
    if (-not $match.Success -or [int]$match.Groups[2].Value -gt 65535 -or
        -not [Net.IPAddress]::TryParse($match.Groups[1].Value, [ref]$address) -or
        $address.ToString() -cne $match.Groups[1].Value) { throw '-Endpoint must be a canonical LAN IPv4 address and port' }
    $a, $b, $c = $address.GetAddressBytes()
    if ($a -in @(0,127) -or $a -ge 224 -or ($a -eq 169 -and $b -eq 254) -or
        ($a -eq 100 -and $b -ge 64 -and $b -le 127) -or ($a -eq 198 -and $b -in @(18,19)) -or
        ($a -eq 192 -and $b -eq 0 -and $c -eq 2) -or ($a -eq 198 -and $b -eq 51 -and $c -eq 100) -or
        ($a -eq 203 -and $b -eq 0 -and $c -eq 113)) { throw '-Endpoint must be a reachable public or RFC 1918 IPv4 address and port' }
    if ($HostId -cnotmatch '\A[A-Za-z0-9._-]{1,64}\z') { throw '-HostId must match [A-Za-z0-9._-]{1,64}' }
    $prefix = '\\.\pipe\' + $script:MotorHostPipePrefix
    $state = $script:MotorHostState
    return [ordered]@{
        mode = 'local_runner'; host_id = $HostId; listen = $Endpoint
        certificate = "$state\tls.crt"; private_key = "$state\tls.key"; host_signing_key = "$state\host.seed"
        journal_dir = "$state\journal"; storage = $state
        local_runner = [ordered]@{
            platform = 'windows-x64'; accounts = @($Accounts)
            job_channel = "$prefix-jobs"; event_channel = "$prefix-events"; admin_channel = "$prefix-admin"
        }
    }
}

function Get-MotorHostCommand([string]$Root) {
    return ('"{0}\bin\motor-host.exe" service "{1}\config.json"' -f $Root, $script:MotorHostState)
}

function Get-MotorHostScCreateArguments([string]$Root) {
    return @('create','MotorHost','binPath=',(Get-MotorHostCommand $Root),'start=','demand')
}

function Get-MotorHostSid {
    return (Resolve-RunnerTrusteeSid $script:MotorHostAccount)
}

function Get-MotorHostRunnerFlags([string]$Sid) {
    return " --vm-tenant-channels $script:MotorHostPipePrefix --vm-tenant-host $Sid"
}

function Get-OwnedMotorHostServiceDefinition([string]$Root) {
    $service = Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Services\MotorHost'
    if (-not $service.PSObject.Properties['ImagePath'] -or $service.ImagePath -cne (Get-MotorHostCommand $Root)) {
        throw 'Existing MotorHost service does not use the installed runner binary and config; refusing to touch it'
    }
    return $service
}

function Test-MotorHostVirtualServiceDefinition($Service) {
    return ($Service.PSObject.Properties['ObjectName'] -and $Service.ObjectName -ieq $script:MotorHostAccount -and
        $Service.PSObject.Properties['ServiceSidType'] -and $Service.ServiceSidType -eq 1)
}

function Assert-MotorHostService([string]$Root) {
    if (-not (Test-MotorHostVirtualServiceDefinition (Get-OwnedMotorHostServiceDefinition $Root))) {
        throw 'Existing MotorHost service does not match the owned virtual service definition'
    }
}

function Initialize-MotorHostFileChecks {
    if ('MotorHostInstallerFile' -as [type]) { return }
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;

public static class MotorHostInstallerFile {
    [DllImport("kernel32.dll")]
    private static extern IntPtr GetCurrentProcess();
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true, ExactSpelling = true)]
    private static extern bool ConvertStringSidToSidW(string text, out IntPtr sid);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool SetTokenInformation(IntPtr token, int informationClass, ref IntPtr owner, int length);
    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr memory);
    [DllImport("kernel32.dll")]
    private static extern bool CloseHandle(IntPtr handle);

    public static void SetAdministratorsTokenOwner() {
        const uint TokenAdjustDefault = 0x0080, TokenQuery = 0x0008;
        const int TokenOwner = 4;
        IntPtr token;
        if (!OpenProcessToken(GetCurrentProcess(), TokenAdjustDefault | TokenQuery, out token))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "OpenProcessToken failed");
        try {
            IntPtr sid;
            if (!ConvertStringSidToSidW("S-1-5-32-544", out sid))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "ConvertStringSidToSidW failed");
            try {
                // TOKEN_OWNER contains only a PSID. Windows checks that the token can use it as an owner.
                if (!SetTokenInformation(token, TokenOwner, ref sid, IntPtr.Size))
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "SetTokenInformation(TokenOwner) failed");
            } finally { LocalFree(sid); }
        } finally { CloseHandle(token); }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct SecurityAttributes {
        public int Length;
        public IntPtr Descriptor;
        public int InheritHandle;
    }
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true, ExactSpelling = true)]
    private static extern bool CreateDirectoryW(string path, ref SecurityAttributes attributes);

    public static void CreateStateRoot(string path, byte[] descriptor) {
        GCHandle pinned = GCHandle.Alloc(descriptor, GCHandleType.Pinned);
        try {
            var attributes = new SecurityAttributes {
                Length = Marshal.SizeOf(typeof(SecurityAttributes)), Descriptor = pinned.AddrOfPinnedObject()
            };
            // Unlike Directory.CreateDirectory, this refuses a name that already exists.
            if (!CreateDirectoryW(path, ref attributes)) throw new Win32Exception(Marshal.GetLastWin32Error());
        } finally { pinned.Free(); }
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct StreamData {
        public long Size;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 296)]
        public string Name;
    }
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true, ExactSpelling = true)]
    private static extern IntPtr FindFirstStreamW(string path, int level, out StreamData data, int flags);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true, ExactSpelling = true)]
    private static extern bool FindNextStreamW(IntPtr handle, out StreamData data);
    [DllImport("kernel32.dll")]
    private static extern bool FindClose(IntPtr handle);

    public static void RequireUnnamedStream(string path) {
        const int EndOfStreams = 38;
        StreamData data;
        IntPtr handle = FindFirstStreamW(path, 0, out data, 0);
        if (handle == new IntPtr(-1)) {
            int error = Marshal.GetLastWin32Error();
            if (error == EndOfStreams) return; // A directory may have no streams.
            throw new Win32Exception(error, "Cannot enumerate streams: " + path);
        }
        try {
            do {
                if (data.Name != "::$DATA") throw new IOException("MotorHost alternate stream refused: " + path);
            } while (FindNextStreamW(handle, out data));
            int error = Marshal.GetLastWin32Error();
            if (error != EndOfStreams) throw new Win32Exception(error, "Cannot enumerate streams: " + path);
        } finally { FindClose(handle); }
    }
}
'@
}

function Set-MotorHostInstallerTokenOwner {
    Initialize-MotorHostFileChecks
    try {
        # Keygen must create files owned by Administrators from the moment they exist.
        [MotorHostInstallerFile]::SetAdministratorsTokenOwner()
    } catch {
        throw "Cannot set MotorHost installer's process token default owner to BUILTIN\Administrators; run from an elevated administrator shell: $_"
    }
}

function Assert-MotorHostOrdinaryPath([string]$Path, [switch]$Ancestor) {
    $entry = Get-Item -LiteralPath $Path -Force
    if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "MotorHost reparse path refused: $Path" }
    if (-not $Ancestor) {
        Initialize-MotorHostFileChecks
        [MotorHostInstallerFile]::RequireUnnamedStream($entry.FullName)
    }
}

function Assert-MotorHostStateVolume {
    $root = [IO.Path]::GetPathRoot($script:MotorHostState)
    $drive = [IO.DriveInfo]::new($root)
    if ($drive.DriveType -ne 'Fixed' -or $drive.DriveFormat -ne 'NTFS') { throw 'MotorHost state requires a fixed local NTFS volume' }
    for ($path = Split-Path -Parent $script:MotorHostState; $path; $path = Split-Path -Parent $path) {
        Assert-MotorHostOrdinaryPath $path -Ancestor
    }
}

function Get-MotorHostStateAcl([string]$Sid) {
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetSecurityDescriptorSddlForm("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;$Sid)")
    return $acl
}

function Get-InstalledMotorHost([string]$Root, $Requested) {
    Assert-MotorHostStateVolume
    $state = $script:MotorHostState
    $service = Get-Service -Name MotorHost -ErrorAction SilentlyContinue
    if (-not $service) {
        if (Test-Path -LiteralPath $state) { throw 'MotorHost state exists without its registered service; restore the service before retrying' }
        return $null
    }
    Assert-MotorHostService $Root
    $sid = Get-MotorHostSid
    Assert-MotorHostOrdinaryPath $state
    $acl = Get-Acl -LiteralPath $state
    $section = [Security.AccessControl.AccessControlSections]::Access
    $expectedAcl = Get-MotorHostStateAcl $sid
    # Windows can add the auto-inherited control bit even to a protected DACL.
    $actual = $acl.GetSecurityDescriptorSddlForm($section) -replace '^D:PAI', 'D:P'
    if ($actual -cne $expectedAcl.GetSecurityDescriptorSddlForm($section) -or
        $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin @('S-1-5-18','S-1-5-32-544')) {
        throw 'MotorHost state root owner or protected DACL differs from the installer definition'
    }
    $path = "$state\config.json"
    Assert-MotorHostOrdinaryPath $path
    $saved = Get-Content -LiteralPath $path -Raw | ConvertFrom-Json
    $expected = New-MotorHostSettings $saved.local_runner.accounts $saved.listen $saved.host_id
    foreach ($field in @('mode','host_signing_key','private_key','certificate','journal_dir','storage')) {
        if ($saved.$field -cne $expected[$field]) { throw "Unexpected MotorHost setting: $field" }
    }
    foreach ($channel in @('platform','job_channel','event_channel','admin_channel')) {
        if ($saved.local_runner.$channel -cne $expected.local_runner[$channel]) { throw "Unexpected MotorHost setting: $channel" }
    }
    foreach ($path in @($expected.host_signing_key,$expected.private_key,$expected.certificate)) {
        Assert-MotorHostOrdinaryPath $path
    }
    # The host's store makes the journal readable by the service account only,
    # so an administrator cannot list its streams. Refuse a reparse point here;
    # the service checks the whole journal tree itself before it starts.
    Assert-MotorHostOrdinaryPath $expected.journal_dir -Ancestor
    if ($Requested -and ($Requested.host_id -cne $saved.host_id -or $Requested.listen -cne $saved.listen -or
        ($Requested.local_runner.accounts -join ',') -cne ($saved.local_runner.accounts -join ','))) {
        throw 'Enrollment inputs differ from the installed MotorHost; its host ID, endpoint and accounts are preserved'
    }
    return [pscustomobject]@{ Sid=$sid; Settings=$expected; WasRunning=$service.Status -ne 'Stopped' }
}

function Invoke-MotorHostSc([string[]]$Arguments, [string]$LogPath) {
    return Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\sc.exe" -ArgumentList $Arguments -Operation 'configure MotorHost services' -LogPath $LogPath
}

function Set-MotorHostServiceRecovery([string]$LogPath) {
    $null = Invoke-MotorHostSc @('failure','MotorHost','reset=','86400','actions=','restart/5000/restart/15000/restart/60000') $LogPath
    $null = Invoke-MotorHostSc @('failureflag','MotorHost','1') $LogPath
}

function Register-MotorHostService([string]$Root, [string]$LogPath) {
    $null = Invoke-MotorHostSc (Get-MotorHostScCreateArguments $Root) $LogPath
    # SCM accepts the virtual account only after create, with no password argument.
    $null = Invoke-MotorHostSc @('config','MotorHost','obj=',$script:MotorHostAccount) $LogPath
    $null = Invoke-MotorHostSc @('sidtype','MotorHost','unrestricted') $LogPath
    Assert-MotorHostService $Root
    Set-MotorHostServiceRecovery $LogPath
}

function Set-MotorHostBinaryAccess([string]$Binary, [string]$Sid, [string]$LogPath) {
    $null = Invoke-RunnerNative -FilePath "$env:SystemRoot\System32\icacls.exe" -ArgumentList @($Binary, '/grant:r', "*${Sid}:RX", '/Q') -Operation 'grant MotorHost executable read access' -LogPath $LogPath
}

function Grant-MotorHostRunnerStatus([string]$Sid, [string]$LogPath) {
    $result = Invoke-MotorHostSc @('sdshow','MotorRunner') $LogPath
    $sddl = ($result.stdout -split '\r?\n' | Where-Object { $_ -match '^[DOGS]:' }) -join ''
    $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($sddl)
    if ($null -eq $descriptor.DiscretionaryAcl) { throw 'MotorRunner service has an unexpected null DACL' }
    $trustee = [Security.Principal.SecurityIdentifier]::new($Sid)
    foreach ($entry in $descriptor.DiscretionaryAcl) {
        if ($entry -is [Security.AccessControl.CommonAce] -and $entry.SecurityIdentifier -eq $trustee -and
            $entry.AceQualifier -eq 'AccessAllowed' -and $entry.AccessMask -eq 4) { return }
    }
    # MotorHost authenticates the pipe server against SCM's PID; no other
    # service rights are needed for that comparison.
    $ace = [Security.AccessControl.CommonAce]::new([Security.AccessControl.AceFlags]::None, [Security.AccessControl.AceQualifier]::AccessAllowed, 4, $trustee, $false, $null)
    $descriptor.DiscretionaryAcl.InsertAce($descriptor.DiscretionaryAcl.Count, $ace)
    $null = Invoke-MotorHostSc @('sdset','MotorRunner',$descriptor.GetSddlForm([Security.AccessControl.AccessControlSections]::All)) $LogPath
}

function Set-MotorHostFileOwner([string]$Path) {
    $acl = Get-Acl -LiteralPath $Path
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    Set-Acl -LiteralPath $Path -AclObject $acl
}

function Get-MotorHostEnrollmentArguments([string]$Config, [string]$Endpoint, [bool]$ReuseKeys) {
    if ($ReuseKeys) { return @('show-enrollment',$Config,'--endpoint',$Endpoint) }
    return @('keygen','--config',$Config,'--endpoint',$Endpoint)
}

function Invoke-MotorHostEnrollment([string]$Root, $Settings, $Installed, [string]$LogPath) {
    $state = $script:MotorHostState
    $binary = "$Root\bin\motor-host.exe"
    $config = "$state\config.json"
    if ($Installed) {
        $sid = $Installed.Sid
        Set-MotorHostServiceRecovery $LogPath
    } else {
        # The virtual account must be registered before Windows can resolve its SID.
        Register-MotorHostService $Root $LogPath
        $sid = Get-MotorHostSid
        Initialize-MotorHostFileChecks
        [MotorHostInstallerFile]::CreateStateRoot($state, (Get-MotorHostStateAcl $sid).GetSecurityDescriptorBinaryForm())
        Set-MotorHostFileOwner $state
        $null = New-Item -ItemType Directory -Path $Settings.journal_dir
        Set-MotorHostFileOwner $Settings.journal_dir
        [IO.File]::WriteAllText($config, ($Settings | ConvertTo-Json -Depth 5), [Text.UTF8Encoding]::new($false))
        Set-MotorHostFileOwner $config
    }
    Set-MotorHostBinaryAccess $binary $sid $LogPath
    $null = Invoke-RunnerNative -FilePath $binary -ArgumentList @('check-config',$config) -Operation 'validate MotorHost settings' -LogPath $LogPath
    $arguments = @(Get-MotorHostEnrollmentArguments $config $Settings.listen ([bool]$Installed))
    $result = Invoke-RunnerNative -FilePath $binary -ArgumentList $arguments -Operation 'read MotorHost enrollment' -LogPath $LogPath
    if (-not $Installed) {
        foreach ($path in @($Settings.host_signing_key,$Settings.private_key,$Settings.certificate)) { Set-MotorHostFileOwner $path }
    }
    return [pscustomobject]@{ Sid=$sid; Registration=$result.stdout }
}

function Stop-OwnedMotorHost {
    $service = Get-Service -Name MotorHost
    if ($service.Status -eq 'Stopped') { return }
    if ($service.Status -ne 'StopPending') { $service.Stop() }
    $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(40))
}

# Starts MotorHost again after Stop-OwnedMotorHost, also when that gave up
# waiting: a service that is still stopping can't be started yet.
function Start-StoppedMotorHost {
    $service = Get-Service -Name MotorHost
    if ($service.Status -eq 'StopPending') {
        try { $service.WaitForStatus('Stopped', [TimeSpan]::FromMinutes(5)) } catch { throw "MotorHost is still stopping; once it has stopped, run Start-Service -Name MotorHost: $_" }
    }
    if ((Get-Service -Name MotorHost).Status -eq 'Stopped') { Start-Service -Name MotorHost -ErrorAction Stop }
}

function Uninstall-MotorHostService([string]$Root, [string]$LogPath) {
    $definition = Get-OwnedMotorHostServiceDefinition $Root
    Stop-OwnedMotorHost
    if (Test-MotorHostVirtualServiceDefinition $definition) {
        Set-Service -Name MotorHost -StartupType Disabled
        Write-Host 'MotorHost service disabled; the broker identity, TLS keys and journal are retained for reinstall.'
    } else {
        $null = Invoke-MotorHostSc @('delete','MotorHost') $LogPath
        Write-Host 'Removed incomplete MotorHost service.'
    }
}

function Write-MotorHostRegistration($Enrollment, [string]$MemoryMiB) {
    Write-Host $Enrollment.Registration.TrimEnd()
    # What a job books and pays for, even if vm_processors gives its VM more.
    Write-Host "Per-job ceiling: 4 vCPU / $MemoryMiB MiB"
}
