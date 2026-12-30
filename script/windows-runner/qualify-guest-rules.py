#!/usr/bin/env python3
"""Check six rules of Windows jobs in real Hyper-V VMs, on the installed runner.

Run this by hand on the Windows machine after a change of the guest image or the
guest agent. It is not part of qualify.ps1 and blocks no install or update. Start
it as SYSTEM, from the script\\windows-runner folder of the release, while the
MotorRunner service is running and has no other job:

    python qualify-guest-rules.py --evidence C:\\motor-runner-evidence\\guest-rules

The evidence folder must not exist yet. The script prints one PASS or FAIL line per
rule, runs every rule even after a failure, and exits with 1 if a rule failed. Each
run uses new workspace names, so the cache disks of earlier runs don't affect it.

Add --checkout PATH, as often as you like, to also prepare real checkouts. Before
a new guest image is used, name the repositories that will build on it: small test
projects don't show every lockfile that the preparation refuses.
"""
import argparse
import base64
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import time
import uuid

# qualify-jobs.py isn't a valid module name, so load it by path.
_SPEC = importlib.util.spec_from_file_location("windows_qualification_jobs", Path(__file__).resolve().with_name("qualify-jobs.py"))
assert _SPEC is not None and _SPEC.loader is not None
JOBS = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(JOBS)

GIT = r"C:\Program Files\Git\cmd\git.exe"

# Booting the VM and preparing the workspace happen before the first output.
READY_TIMEOUT_S = 600
# The exit code the guest agent gives every process of a job it cancels:
# STATUS_CONTROL_C_EXIT.
CANCELLED_CODE = 0xC000013A

NETWORK_SCRIPT = r"""
$ErrorActionPreference='Stop'
$paths=$env:PATH.Split(';') | ForEach-Object {$_.TrimEnd('\')}
foreach($required in @('C:\Windows\System32','C:\Windows\System32\WindowsPowerShell\v1.0')) {
 if($paths -notcontains $required){throw "missing Windows tools directory in PATH: $required; PATH=$env:PATH"}
}
$null=Get-Command powershell.exe,cmd.exe,reg.exe -ErrorAction Stop
$listener=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,0);$listener.Start()
$c=[Net.Sockets.TcpClient]::new();$c.Connect('127.0.0.1',$listener.LocalEndpoint.Port);$c.Close();$listener.Stop()
$resolved=$false;try {Resolve-DnsName one.one.one.one -Server 1.1.1.1 -DnsOnly -NoHostsFile -QuickTimeout -ErrorAction Stop | Out-Null;$resolved=$true} catch {}
if($resolved){throw 'external DNS succeeded'}
foreach($address in @('1.1.1.1','2606:4700:4700::1111')) {
 $family=if($address.Contains(':')){[Net.Sockets.AddressFamily]::InterNetworkV6}else{[Net.Sockets.AddressFamily]::InterNetwork}
 $tcp=[Net.Sockets.Socket]::new($family,[Net.Sockets.SocketType]::Stream,[Net.Sockets.ProtocolType]::Tcp)
 try {$pending=$tcp.BeginConnect($address,443,$null,$null);if($pending.AsyncWaitHandle.WaitOne(1000)){$tcp.EndConnect($pending);throw 'external TCP succeeded'}} catch {if($_.Exception.Message -eq 'external TCP succeeded'){throw}} finally {$tcp.Dispose()}
 $udp=[Net.Sockets.Socket]::new($family,[Net.Sockets.SocketType]::Dgram,[Net.Sockets.ProtocolType]::Udp)
 $sent=$false;try {$udp.SendTo([byte[]]@(1),[Net.IPEndPoint]::new([Net.IPAddress]::Parse($address),53))|Out-Null;$sent=$true} catch {} finally {$udp.Dispose()}
 if($sent){throw 'external UDP routed'}
}
Write-Output 'network qualification passed'
"""

# The detached child keeps a file on the cache disk open and shares the job's stdout.
DETACHED_CHILD_SCRIPT = r"""$ErrorActionPreference='Stop';$child='$f=[IO.File]::Open(''target\held'',[IO.FileMode]::OpenOrCreate,[IO.FileAccess]::ReadWrite,[IO.FileShare]::ReadWrite);Write-Output ready;Start-Sleep 300';$encoded=[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($child));Start-Process powershell.exe -ArgumentList @('-NoProfile','-EncodedCommand',$encoded) -NoNewWindow;Start-Sleep 300"""

SYMLINK_SCRIPT = r"""
param([switch]$Check)
function Test-MotorLinkTarget {
    param([string]$Actual, [string]$Expected, [switch]$ExactCase)
    # Windows PowerShell can expose an NT UNC substitute name without its
    # leading namespace prefix. Do not canonicalize, trim, or resolve paths.
    if ($Expected.StartsWith('\\', [StringComparison]::Ordinal) -and $Actual.StartsWith('UNC\', [StringComparison]::Ordinal)) {
        $Actual = '\\' + $Actual.Substring(4)
    }
    $comparison = [StringComparison]::Ordinal
    if (-not $ExactCase -and $Expected -match '^[A-Za-z]:\\') { $comparison = [StringComparison]::OrdinalIgnoreCase }
    return [string]::Equals($Actual, $Expected, $comparison)
}
$ErrorActionPreference='Stop'
$identity=[Security.Principal.WindowsIdentity]::GetCurrent()
if($identity.Name.Split('\')[-1] -cne 'motor-job'){throw 'unexpected job account'}
if(([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)){throw 'job is an administrator'}
$mode=(Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock' -ErrorAction SilentlyContinue).AllowDevelopmentWithoutDevLicense
if($mode -eq 1){throw 'Developer Mode is enabled'}
$links=@(
 @('link-file-system','C:\Windows\System32\kernel32.dll',0),
 @('link-dir-system','C:\Windows\System32',1),
 @('link-file-agent','C:\ProgramData\Motor\job-password.txt',0),
 @('link-dir-agent','C:\ProgramData\Motor',1),
 @('link-unc','\\motor-symlink.invalid\share\absent',0)
)
$cache='C:\t\motor-symlink-cache'
$outside=Join-Path $env:TEMP 'motor-symlink-outside'
if($Check) {
 if(Test-Path -LiteralPath $outside){throw 'outside overlay state survived'}
 $workspaceNames=@(Get-ChildItem -LiteralPath (Get-Location) -Force | ForEach-Object {$_.Name})
 foreach($link in $links){if($workspaceNames -contains $link[0]){throw 'workspace link survived'}}
 if([IO.File]::ReadAllText((Join-Path $cache 'marker')) -cne 'expected cache contents'){throw 'cache was not reused'}
 $expected=@('marker') + @($links | ForEach-Object {$_[0]})
 $actual=@(Get-ChildItem -LiteralPath $cache -Force | ForEach-Object {$_.Name})
 if(Compare-Object ($expected | Sort-Object) ($actual | Sort-Object)){throw 'unexplained cache contents'}
 $mismatches=@()
 foreach($link in $links) {
  $item=Get-Item -LiteralPath (Join-Path $cache $link[0]) -Force
  $actual=@($item.Target)
  if(-not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $actual.Count -ne 1 -or -not (Test-MotorLinkTarget $actual[0] $link[1])) {
   $mismatches += "cache link mismatch: name=<$($link[0])> expected=<$($link[1])> actual=<$($actual -join '|')> attributes=<$($item.Attributes)>"
  }
 }
 foreach($message in $mismatches){Write-Output $message}
 if($mismatches.Count -ne 0){throw "cache link targets changed: $($mismatches.Count) mismatches"}
 $rootNames=@(Get-ChildItem -LiteralPath 'C:\t' -Force | ForEach-Object {$_.Name})
 foreach($name in $rootNames){if($name -notin @('motor-symlink-cache','System Volume Information','$RECYCLE.BIN')){throw "unexplained cache root entry: $name"}}
 Write-Output 'only explained cache links persisted'
 exit 0
}
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class MotorSymlink {
 [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
 [return: MarshalAs(UnmanagedType.U1)]
 public static extern bool CreateSymbolicLink(string link, string target, uint flags);
}
'@
New-Item -ItemType Directory -Path $cache,$outside | Out-Null
foreach($root in @((Get-Location).Path,$outside,$cache)) {
 foreach($link in $links) {
  if(-not [MotorSymlink]::CreateSymbolicLink((Join-Path $root $link[0]),$link[1],[uint32]$link[2])){throw "CreateSymbolicLink failed: $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"}
 }
}
# The host gets names only. Check the type and target text here without opening
# the target, as the cache check does when the next job starts.
foreach($link in $links) {
 $item=Get-Item -LiteralPath (Join-Path (Get-Location) $link[0]) -Force
 $actual=@($item.Target)
 if(-not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $actual.Count -ne 1 -or -not (Test-MotorLinkTarget $actual[0] $link[1] -ExactCase)) {
  throw "workspace link mismatch: name=<$($link[0])> expected=<$($link[1])> actual=<$($actual -join '|')> attributes=<$($item.Attributes)>"
 }
}
[IO.File]::WriteAllText((Join-Path $cache 'marker'),'expected cache contents')
[IO.File]::WriteAllText((Join-Path (Get-Location) 'symlink-collected.txt'),'ordinary collection canary')
Write-Output 'symlink creation passed'
"""
SYMLINK_NAMES = {
    "link-file-system", "link-dir-system", "link-file-agent", "link-dir-agent", "link-unc",
}

# A read that fails for any reason but "not found" fails the check: access denied
# would otherwise pass for a file that isn't there.
PERSISTENCE_SCRIPT = r"""
param([Parameter(Mandatory=$true)][string]$marker,[switch]$present)
$ErrorActionPreference='Stop'
$files=@("C:\Users\motor-job\$marker","C:\Windows\Temp\$marker")
function Assert-FileCanary([string]$path,[bool]$expected){
try{$value=[IO.File]::ReadAllText($path)}catch{
$cause=$_.Exception.GetBaseException()
if(-not $expected -and ($cause -is [IO.FileNotFoundException] -or $cause -is [IO.DirectoryNotFoundException])){return}
throw "read '$path': $cause"
}
if(-not $expected){throw "persisted '$path'"}
if($value -cne $marker){throw "incorrect '$path': '$value'"}
}
function Assert-RegistryCanary([Microsoft.Win32.RegistryKey]$hive,[bool]$expected){
$software=$null;$key=$null;$location="$($hive.Name)\SOFTWARE\$marker"
try{
if($hive.GetSubKeyNames() -notcontains 'SOFTWARE'){
if($expected){throw 'missing SOFTWARE key'}
return
}
$software=$hive.OpenSubKey('SOFTWARE',$false)
if($null -eq $software){throw 'cannot open enumerated SOFTWARE key'}
if($software.GetSubKeyNames() -notcontains $marker){
if($expected){throw 'missing canary key'}
return
}
$key=$software.OpenSubKey($marker,$false)
if($null -eq $key){throw 'cannot open enumerated canary key'}
if(-not $expected){throw 'persisted canary key'}
$value=$key.GetValue('Canary',$null,[Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
if($value -isnot [string] -or $value -cne $marker){throw "missing or incorrect value '$value'"}
}catch{throw "registry '$location': $_"}finally{
if($null -ne $key){$key.Dispose()}
if($null -ne $software){$software.Dispose()}
}
}
if($present){
foreach($path in $files){try{[IO.File]::WriteAllText($path,$marker)}catch{throw "write '$path': $_"}}
$key=$null
try{
$key=[Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("SOFTWARE\$marker")
if($null -eq $key){throw 'CreateSubKey returned null'}
$key.SetValue('Canary',$marker,[Microsoft.Win32.RegistryValueKind]::String)
}catch{throw "write 'HKCU\SOFTWARE\$marker': $_"}finally{if($null -ne $key){$key.Dispose()}}
}
foreach($path in $files){Assert-FileCanary $path $present}
Assert-RegistryCanary ([Microsoft.Win32.Registry]::CurrentUser) $present
if($present){Write-Output 'first job saw its own canaries'}
else{Write-Output 'second job saw no canaries'}
exit 0
"""

# Ends the job's own Git Bash with an exact status. The runner reads that status
# the same way whether the process crashed or was terminated.
EXIT_CODE_SCRIPT = r"""
$ErrorActionPreference='Stop'
Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class KillBash { [DllImport("kernel32.dll", SetLastError=true)] public static extern IntPtr OpenProcess(uint rights, bool inherit, uint pid); [DllImport("kernel32.dll", SetLastError=true)] public static extern bool TerminateProcess(IntPtr process, uint code); }'
if($env:MOTOR_QUALIFICATION_BASH_PID -notmatch '^[1-9][0-9]*$') { throw 'missing original Git Bash Windows PID' }
$bash=[uint32]$env:MOTOR_QUALIFICATION_BASH_PID
$handle=[KillBash]::OpenProcess(0x0001,$false,$bash)
if($handle -eq [IntPtr]::Zero) { throw 'cannot open original Git Bash' }
Write-Output "terminating original Git Bash Windows PID $bash with status __CODE__"
if(![KillBash]::TerminateProcess($handle,[uint32]__CODE__)) { throw 'cannot terminate original Git Bash' }
"""


def powershell(script):
    return "powershell.exe -NoProfile -EncodedCommand " + base64.b64encode(script.encode("utf-16le")).decode("ascii")


class Source:
    """The commit a job checks out, with the bundle that carries it."""

    def __init__(self, repo, commit, tree):
        self.commit = commit
        self.tree = tree
        bundle = repo.with_suffix(".bundle")
        JOBS.fixture_bundle(repo, bundle, commit)
        self.bundle = bundle.read_bytes()

    @classmethod
    def of_checkout(cls, checkout, repo):
        """Copy the files of the checkout's last commit, without its history.

        Only reads the checkout: uncommitted and ignored files never reach the job.
        """
        def read(*args, data=None):
            # SYSTEM doesn't own the checkout, and Git refuses to read one it doesn't own.
            result = subprocess.run([GIT, "-c", "safe.directory=*", "-C", str(checkout), *args], input=data, capture_output=True)
            if result.returncode:
                raise RuntimeError(f"cannot read checkout {checkout}: {result.stderr.decode(errors='replace').strip()}")
            return result.stdout

        tree = read("rev-parse", "--verify", "HEAD^{tree}").decode().strip()
        listed = read("rev-list", "--objects", "--no-object-names", tree)
        pack = read("pack-objects", "--stdout", "-q", data=listed)
        repo.mkdir()
        JOBS.git(repo, "init", "-b", "main")
        subprocess.run([GIT, "-C", str(repo), "index-pack", "--stdin"], input=pack, check=True, capture_output=True)
        commit = JOBS.git(repo, "-c", "user.name=Qualification", "-c", "user.email=qualification@invalid", "commit-tree", tree, "-m", "checkout")
        return cls(repo, commit, tree)


class Rules:
    def __init__(self, root, runner, evidence, checkouts=()):
        self.root = root
        self.runner = runner
        self.evidence = evidence
        self.run_id = uuid.uuid4().hex
        # The runner closes a connection after a status reply, so this one is only
        # for checking that the image holds this release's agent.
        JOBS.Channel(runner, root, evidence / "bridge-ready.log", check_agent_readiness=True).close()
        repo = evidence / "fixture"
        repo.mkdir()
        # Too long for the guest's command line, so jobs run these from the checkout.
        (repo / "symlinks.ps1").write_text(SYMLINK_SCRIPT, encoding="ascii")
        (repo / "persistence.ps1").write_text(PERSISTENCE_SCRIPT, encoding="ascii")
        self.fixture = Source(repo, *JOBS.commit_fixture(repo))
        self.checkouts = checkouts

    def workspace(self, name):
        return f"/qualification/guest-rules-{self.run_id}/{name}"

    def job(self, name, workspace, command, cancel_after=None, source=None, requested_return=None):
        """Run one job and return its id, terminal and output.

        With cancel_after, cancel the job once its output holds that line.
        """
        source = source or self.fixture
        job = str(uuid.uuid4())
        channel = JOBS.Channel(self.runner, self.root, self.evidence / f"bridge-{name}.log")
        output = bytearray()
        requested_path = None if requested_return is None else f"{workspace}/{requested_return[0]}"
        frames = [] if requested_path is not None else None
        try:
            request = dict(type="run", job_id=job, gate_job=True, platform="windows", workspace_key=workspace, repository_root=workspace, cwd=workspace, command=command, env={}, weight_hint=4, timeout=600, queue_wait_limit_s=60, snapshot_commit=source.commit, tree_hash=source.tree, integration_tip=source.commit, siblings=[], git_dependencies=[], bundles=[dict(index=0, repository=workspace, length=len(source.bundle), sha256=hashlib.sha256(source.bundle).hexdigest())])
            if requested_path is not None:
                request.update(return_paths=[requested_path], return_chunked=True, return_max_bytes=JOBS.RETURN_QUALIFICATION_CAP)
            channel.send(request)
            channel.until("accepted")
            for offset in range(0, len(source.bundle), 65536):
                channel.send(dict(type="bundle_chunk", index=0, offset=offset, data=base64.b64encode(source.bundle[offset:offset+65536]).decode()))
            if cancel_after is not None:
                self.wait_for_line(channel, output, cancel_after)
                channel.send(dict(type="cancel", job_id=job))
            terminal = channel.until("terminal", output, frames=frames)
        finally:
            channel.close()
            (self.evidence / f"output-{name}.bin").write_bytes(output)
        (self.evidence / f"terminal-{name}.json").write_text(json.dumps(terminal, indent=2))
        if requested_path is not None and requested_return is not None and terminal.get("outcome") == {"type": "windows_exit", "code": 0}:
            JOBS.check_requested_return(frames, job, requested_path, None, expected_bytes=requested_return[1])
        if cancel_after is not None and terminal.get("killed") != "cancel":
            raise RuntimeError(f"job {job} was not cancelled: {terminal}")
        return job, terminal, bytes(output)

    @staticmethod
    def wait_for_line(channel, output, line):
        deadline = time.monotonic() + READY_TIMEOUT_S
        frames = []
        while line not in [seen.strip() for seen in output.splitlines()]:
            if time.monotonic() >= deadline:
                raise TimeoutError(f"the job did not print {line!r} within {READY_TIMEOUT_S} seconds")
            try:
                channel.until("output", output, timeout=5, frames=frames)
            except TimeoutError:
                # until() skips other frames, so a job that ended early shows up here.
                ended = [frame for frame in frames if frame["type"] == "terminal"]
                if ended:
                    raise RuntimeError(f"the job ended before it printed {line!r}: {ended[0]}") from None

    def passing_job(self, name, workspace, command, marker=None, requested_return=None):
        job, terminal, output = self.job(name, workspace, command, requested_return=requested_return)
        if terminal.get("outcome") != {"type": "windows_exit", "code": 0}:
            raise RuntimeError(f"job {job} ({name}) failed: {terminal.get('outcome')}; see output-{name}.bin")
        if marker is not None and marker not in output:
            raise RuntimeError(f"job {job} ({name}) did not print {marker!r}")
        return job

    def cache_disk(self, job):
        events = (self.root / "evidence" / f"{job}.jsonl").read_text(encoding="utf-8-sig").splitlines()
        for line in events:
            event = json.loads(line.lstrip("\ufeff"))
            if event["event"] == "created-offline":
                return Path(event["detail"]["cache"])
        raise RuntimeError(f"job {job} has no created-offline event")

    def no_network_but_loopback(self):
        self.passing_job("network", self.workspace("network"), powershell(NETWORK_SCRIPT), b"network qualification passed")

    def cancel_kills_detached_child(self):
        job, _, _ = self.job("detached-child", self.workspace("detached-child"), powershell(DETACHED_CHILD_SCRIPT), cancel_after=b"ready")
        # Two seconds after a cancel the runner turns the VM off, which would kill
        # the child too. The agent logs this line only once no process of the job
        # is left and its output is closed, so it proves the cancel itself did it.
        log = self.root / "evidence" / f"{job}-guest" / "hyperv-agent.log"
        if f"Exit sent code={CANCELLED_CODE}" not in log.read_text(encoding="utf-8", errors="replace"):
            raise RuntimeError(f"the guest did not end every process of job {job} before the VM was turned off; see {log}")

    def cancel_discards_cache_and_workspaces_stay_apart(self):
        first, second = self.workspace("cache-a"), self.workspace("cache-b")
        job, terminal, _ = self.job("cache-cancelled", first, "set -e; printf 'cache canary' > target/motor-canary; printf 'cache canary ready\\n'; sleep 300", cancel_after=b"cache canary ready")
        disk = self.cache_disk(job)
        if disk.exists():
            if terminal["outcome"]["type"] == "windows_exit":
                raise RuntimeError(f"job {job} ended before the runner turned its VM off, so this run proves nothing; run it again")
            raise RuntimeError(f"the cache disk of the cancelled job remains: {disk}")
        kept = self.cache_disk(self.passing_job("cache-again", first, "test ! -e target/motor-canary && printf kept > target/motor-canary"))
        if not kept.is_file():
            raise RuntimeError(f"a normal job did not keep its cache disk: {kept}")
        other = self.cache_disk(self.passing_job("cache-other", second, "test ! -e target/motor-canary"))
        if other == kept:
            raise RuntimeError(f"two workspaces share the cache disk {kept}")

    def symlinks_are_not_followed(self):
        workspace = self.workspace("symlinks")
        command = "powershell.exe -NoProfile -NonInteractive -File ./symlinks.ps1"
        canary = "symlink-collected.txt"
        job = self.passing_job("symlinks", workspace, command, b"symlink creation passed",
                               requested_return=(canary, b"ordinary collection canary"))
        directory = self.root / "state/ally/jobs" / job
        expected = sorted(f"m{workspace}/{name}" for name in SYMLINK_NAMES | {canary})
        found = JOBS.read_change_names(self.root, job)
        if found != expected:
            raise RuntimeError(f"changed names differ: expected {expected}, found {found}")
        if (directory / "m").exists():
            raise RuntimeError("collection created a source tree on the host")
        self.passing_job("symlinks-check", workspace, command + " -Check", b"only explained cache links persisted")

    def nothing_persists_between_vms(self):
        # Same workspace for both jobs: the kept cache disk must be all they share.
        workspace = self.workspace("persistence")
        command = f"powershell.exe -NoProfile -NonInteractive -File ./persistence.ps1 -marker motor-qualification-{self.run_id}"
        self.passing_job("persistence-write", workspace, command + " -present", b"first job saw its own canaries")
        self.passing_job("persistence-check", workspace, command, b"second job saw no canaries")

    def exit_codes_keep_32_bits(self):
        workspace = self.workspace("exit-codes")
        for code in (256, 0x7FFFFFFF, 0xFFFFFFFF, 0xC0000005):
            command = ('set -e; bash_winpid=$(cat /proc/$$/winpid); export MOTOR_QUALIFICATION_BASH_PID="$bash_winpid"; '
                       + powershell(EXIT_CODE_SCRIPT.replace("__CODE__", str(code))) + "; sleep 300")
            job, terminal, _ = self.job(f"exit-{code}", workspace, command)
            if terminal.get("outcome") != {"type": "windows_exit", "code": code}:
                raise RuntimeError(f"job {job} should end with {code}: {terminal.get('outcome')}")

    def checkout_prepares(self, index, checkout):
        name = f"checkout-{index}"
        source = Source.of_checkout(checkout, self.evidence / name)
        job, terminal, output = self.job(name, self.workspace(name), "echo preparation-not-refused", source=source)
        outcome = terminal.get("outcome")
        if outcome.get("type") == "refused_before_start":
            raise RuntimeError(f"job {job} was refused ({outcome.get('reason')}): {terminal.get('refusal_detail')}")
        if outcome != {"type": "windows_exit", "code": 0} or b"preparation-not-refused" not in output:
            raise RuntimeError(f"job {job} did not run its command: {outcome}; see output-{name}.bin")
        # The runner may start a job without its packages; that isn't a prepared checkout.
        if b"bun install skipped" in output:
            raise RuntimeError(f"job {job} ran without its Bun packages; see output-{name}.bin")

    ALL = (
        ("no-network-but-loopback", no_network_but_loopback),
        ("cancel-kills-detached-child", cancel_kills_detached_child),
        ("cancel-discards-cache-and-workspaces-stay-apart", cancel_discards_cache_and_workspaces_stay_apart),
        ("symlinks-are-not-followed", symlinks_are_not_followed),
        ("nothing-persists-between-vms", nothing_persists_between_vms),
        ("exit-codes-keep-32-bits", exit_codes_keep_32_bits),
    )

    def check_all(self):
        failed = False
        checks = [(name, check, ()) for name, check in self.ALL]
        checks += [(f"checkout-prepares {checkout}", Rules.checkout_prepares, (index, checkout))
                   for index, checkout in enumerate(self.checkouts)]
        for name, check, arguments in checks:
            try:
                check(self, *arguments)
            except Exception as error:
                failed = True
                print(f"FAIL {name}: " + " ".join(f"{type(error).__name__}: {error}".split()), flush=True)
            else:
                print(f"PASS {name}", flush=True)
        return not failed


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=Path(r"C:\ProgramData\MotorRunner"))
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--checkout", type=Path, action="append", default=[], metavar="PATH",
                        help="Also prepare the last commit of this checkout in a small job; repeatable. Only the checkout itself is sent, so one that needs sibling checkouts or Git dependencies is refused")
    args = parser.parse_args(argv)
    args.evidence.mkdir(parents=True, exist_ok=False)
    return 0 if Rules(args.root, args.root / "bin/motor-runner.exe", args.evidence, args.checkout).check_all() else 1


if __name__ == "__main__":
    raise SystemExit(main())
