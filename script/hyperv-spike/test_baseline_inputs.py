"""Check the inputs used to build and verify the Hyper-V job image."""
import json
from pathlib import Path
import re
import unittest

HERE = Path(__file__).resolve().parent.parent / "windows-vm"


class BaselineInputsTests(unittest.TestCase):
    def test_baseline_sets_fixed_16_gib_page_file(self):
        script = (HERE / "setup-job-baseline.ps1").read_text()
        self.assertRegex(
            script,
            r"Get-CimInstance -ClassName Win32_ComputerSystem \|\s+"
            r"Set-CimInstance -Property @\{ AutomaticManagedPagefile = \$false \}",
        )
        # Windows PowerShell 5.1 refuses UpdateOrCreate when Set-WmiInstance names
        # a class, so the script updates an existing setting and creates one only
        # when none exists.
        self.assertNotIn("UpdateOrCreate", script)
        self.assertRegex(
            script,
            r"Get-WmiObject -Class Win32_PageFileSetting -EnableAllPrivileges \|\s+"
            r"Where-Object Name -eq 'C:\\pagefile\.sys'",
        )
        self.assertRegex(
            script,
            r"Set-WmiInstance -Class Win32_PageFileSetting -PutType CreateOnly -EnableAllPrivileges -Arguments @\{\s+"
            r"Name = 'C:\\pagefile\.sys'\s+\}",
        )
        self.assertIn("$pageFileSetting.InitialSize = [uint32]16384", script)
        self.assertIn("$pageFileSetting.MaximumSize = [uint32]16384", script)
        self.assertIn("$null = $pageFileSetting.Put()", script)

    def test_baseline_enables_vm_local_minidumps_with_only_job_and_system_acl(self):
        script = (HERE / "setup-job-baseline.ps1").read_text()
        self.assertIn("# Crash dumps for job processes", script)
        block = script.split("# Crash dumps for job processes", 1)[1].split("$prebuiltHvsock", 1)[0]
        for required in (
            "$dumpFolder = 'C:\\CrashDumps'",
            "New-Item $dumpFolder -ItemType Directory -Force",
            "[Security.AccessControl.DirectorySecurity]::new()",
            "$dumpAcl.SetAccessRuleProtection($true, $false)",
            "@('S-1-5-18', 'S-1-5-32-544', $jobSid)",
            "$rights = if ($sid -eq $jobSid) { 'Modify' } else { 'FullControl' }",
            "'ContainerInherit,ObjectInherit', 'None', 'Allow'",
            "Set-Acl -LiteralPath $dumpFolder -AclObject $dumpAcl",
            "HKLM:\\SOFTWARE\\Microsoft\\Windows\\Windows Error Reporting\\LocalDumps",
            "-Name DumpFolder -PropertyType ExpandString -Value $dumpFolder -Force",
            "-Name DumpType -PropertyType DWord -Value 1 -Force",
            "-Name DumpCount -PropertyType DWord -Value 10 -Force",
            'throw "Job crash dump setup failed: $_"',
        ):
            self.assertIn(required, block)
        self.assertNotIn("SilentlyContinue", block)
        self.assertIn("$ErrorActionPreference = 'Stop'", script)

    def test_job_symlink_right_is_sid_scoped_and_verified_without_developer_mode(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        self.assertIn("@('SeBatchLogonRight', 'SeCreateSymbolicLinkPrivilege')", source)
        self.assertIn('if ($grantSids -notcontains $jobSid) { $grants += "*$jobSid" }', source)
        self.assertIn('if ($grantSids -notcontains $jobSid) { throw "Job SID missing from $right" }', source)
        self.assertIn("if ($developerMode -eq 1) { throw 'Job baseline must not enable Developer Mode' }", source)
        self.assertEqual(source.count('& secedit /export /cfg $policy /areas USER_RIGHTS /quiet'), 2)

    """Check required setup commands/paths, not whether installers work in a Windows VM."""

    def test_baseline_installs_pinned_machine_wide_read_only_rust(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        for expected in ("$toolchain = '1.99.0'", "$hostTriple = 'x86_64-pc-windows-msvc'",
                         "$env:RUSTUP_HOME = 'C:\\rust\\rustup'", "$env:CARGO_HOME = 'C:\\rust\\cargo'",
                         '--default-toolchain $toolchain --default-host $hostTriple --no-modify-path',
                         "SetEnvironmentVariable('RUSTUP_HOME', $env:RUSTUP_HOME, 'Machine')",
                         "'C:\\rust' /inheritance:r", ':(OI)(CI)RX'):
            self.assertIn(expected, source)

    def test_baseline_installs_checksum_pinned_bun_before_use(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        version = json.loads((HERE.parent / "runner/toolchain.json").read_text())["windows_tools"]["bun"]["version"]
        self.assertEqual(version, "1.4.4")
        for expected in (f"$bunVersion = '{version}'",
                         "https://github.com/oven-sh/bun/releases/download/bun-v1.4.4/SHASUMS256.txt",
                         "$bunSha256 = 'cd2c0fccc78f3ede1f50ca827a15f063eda13d4d150a3d0674f4f6e323d864a5'",
                         "Invoke-WebRequest 'https://github.com/oven-sh/bun/releases/download/bun-v1.4.4/bun-windows-x64.zip' -OutFile $bunArchive",
                         "if ((Get-FileHash -LiteralPath $bunArchive -Algorithm SHA256).Hash.ToLowerInvariant() -cne $bunSha256) {\n        throw 'Bun archive SHA-256 mismatch'\n    }"):
            self.assertIn(expected, source)
        self.assertLess(source.index("Invoke-WebRequest 'https://github.com/oven-sh/bun/"), source.index("Get-FileHash -LiteralPath $bunArchive"))
        self.assertLess(source.index("throw 'Bun archive SHA-256 mismatch'"), source.index("Expand-Archive -LiteralPath $bunArchive"))
        self.assertLess(source.index("Expand-Archive -LiteralPath $bunArchive"), source.index('& "$bunInstall\\bun.exe" --version'))

    def test_baseline_bun_is_protected_and_on_machine_path(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        for expected in ("$bunInstall = 'C:\\Program Files\\Bun'",
                         "& icacls $bunInstall /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX'",
                         '& icacls "$bunInstall\\*" /reset /T /C /L /Q',
                         "& icacls $bunInstall /setowner '*S-1-5-32-544' /T /C /L /Q",
                         "[Environment]::SetEnvironmentVariable('Path', \"$bunInstall;$machinePath\", 'Machine')",
                         '$env:Path = "$bunInstall;" + $env:Path',
                         'if ($LASTEXITCODE -ne 0 -or $installedBunVersion -cne $bunVersion) { throw'):
            self.assertIn(expected, source)
        self.assertLess(source.index("& icacls $bunInstall /inheritance:r"), source.index("Expand-Archive -LiteralPath $bunArchive"))
        self.assertLess(source.index("& icacls $bunInstall /setowner"), source.index('& "$bunInstall\\bun.exe" --version'))

    def test_bun_seed_is_read_only_and_disposable_cache_is_writable_for_the_job(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        for path, access in ((r"C:\motor-bun-seed", "RX"), (r"C:\motor-job", "M")):
            self.assertIn(
                f"& icacls '{path}' /inheritance:r /grant:r "
                "'*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' "
                f'"*${{jobSid}}:(OI)(CI){access}"', source)
        self.assertIn("throw 'Bun seed ACL setup failed'", source)
        self.assertIn("& icacls 'C:\\motor-bun-seed' /setowner '*S-1-5-32-544'", source)
        self.assertIn("throw 'Bun disposable cache ACL setup failed'", source)

    def test_bun_cache_and_seed_exclusions_follow_the_installed_agent(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        agent = (HERE.parent.parent / "crates/motor-winagent/src/main.rs").read_text()
        for expected in ('& "$motor\\motor-winagent.exe" --bun-paths',
                         "$bunPathsJson | ConvertFrom-Json",
                         "@($bunPaths.cache, $bunPaths.seed)",
                         "Add-MpPreference -ExclusionPath $path -ErrorAction Stop",
                         "throw 'Cannot read Bun paths from the installed agent'",
                         "throw 'Invalid agent Bun exclusion path'"):
            self.assertIn(expected, source)
        self.assertIn('eq(["--bun-paths"])', agent)
        self.assertIn('"cache": motor_winagent::bun::CACHE_DIR', agent)
        self.assertIn('"seed": motor_winagent::bun::SEED_DIR', agent)
        self.assertLess(source.index('Copy-Item "$AgentSource\\target\\$hostTriple\\release\\motor-winagent.exe"'),
                        source.index('--bun-paths'))
        self.assertLess(source.index('--bun-paths'), source.index('New-Service -Name motor-winagent'))

    def test_job_baseline_owns_bun_and_rust(self):
        guest = (HERE / "setup-guest.ps1").read_text()
        self.assertIn("& git --version", guest)
        self.assertNotIn("bun.sh/install.ps1", guest)
        self.assertNotIn("rustup-init.exe", guest)
        bootstrap = (HERE / "bootstrap.ps1").read_text()
        self.assertIn('setup-guest.ps1 -JobBaseline:$JobBaseline', bootstrap)
        self.assertIn('setup-job-baseline.ps1 -HyperVSpike:$HyperVSpike', bootstrap)
        baseline = (HERE / "setup-job-baseline.ps1").read_text().split("$bunVersion = ", 1)[1].split("$bytes = ", 1)[0]
        self.assertNotIn("$HasWinget", baseline)
        self.assertNotIn("$HyperVSpike", baseline)

    def test_windows_image_qualification_requires_bun_version(self):
        provision = (HERE.parent / "hyperv-spike/provision.ps1").read_text()
        self.assertIn("Assert-Spike ($bootstrap -match 'Verified machine-wide Bun 1\\.4\\.4 with protected user read/execute access')", provision)

    def test_baseline_installs_pinned_go_in_a_fresh_protected_tree(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        commands = (
            "$goVersion = '1.27.5'",
            "$goSha256 = 'd32fac0b088b92c35df5c230fd5e8a71f3b68c5196c5c53dd349cbcb989e1847'",
            "$goArchive = Join-Path $motor 'go1.27.5.windows-amd64.zip'",
            r"$goInstall = 'C:\Go'",
            "if (Test-Path -LiteralPath $goInstall) { throw 'Go destination already exists; use a fresh provisioning image' }",
            "Invoke-WebRequest 'https://go.dev/dl/go1.27.5.windows-amd64.zip' -OutFile $goArchive",
            "if ((Get-FileHash -LiteralPath $goArchive -Algorithm SHA256).Hash.ToLowerInvariant() -cne $goSha256) {\n"
            "        throw 'Go archive SHA-256 mismatch'\n    }",
            "New-Item $goInstall -ItemType Directory | Out-Null",
            "& icacls $goInstall /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX'",
            "if ($LASTEXITCODE -ne 0) { throw 'Go root ACL setup failed' }",
            "Expand-Archive -LiteralPath $goArchive -DestinationPath $goInstall",
            r'Get-ChildItem -LiteralPath "$goInstall\go" -Force | Move-Item -Destination $goInstall',
            r'& icacls "$goInstall\*" /reset /T /C /L /Q',
            "if ($LASTEXITCODE -ne 0) { throw 'Go ACL inheritance reset failed' }",
            "& icacls $goInstall /setowner '*S-1-5-32-544' /T /C /L /Q",
            "if ($LASTEXITCODE -ne 0) { throw 'Go ownership setup failed' }",
            "Remove-Item -LiteralPath $goArchive -Force -ErrorAction SilentlyContinue",
            r'$goBin = "$goInstall\bin"',
            r'if ((Get-Content -LiteralPath "$goInstall\VERSION" -TotalCount 1) -cne "go$goVersion") {',
            "foreach ($command in @('go.exe', 'gofmt.exe')) {",
            '[Environment]::SetEnvironmentVariable(\'Path\', "$goBin;$machinePath", \'Machine\')',
        )
        for expected in commands:
            self.assertTrue(expected in source, f"missing Go provisioning step: {expected}")
        self.assertEqual(list(map(source.index, commands)), sorted(map(source.index, commands)))
        go_setup = source.split(commands[0], 1)[1].split("$bytes = ", 1)[0]
        self.assertNotIn("$HyperVSpike", go_setup)
        for key in ("GOTOOLCHAIN", "GOPATH", "GOCACHE", "GOMODCACHE", "GOMAXPROCS"):
            self.assertNotIn(key, source)

    def test_baseline_installs_checksum_pinned_cmake_ninja_node_on_path_for_both_images(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        tools = json.loads((HERE.parent / "runner/toolchain.json").read_text())["windows_tools"]
        pins = {
            "cmake": ("CMake", "4.4.5", "326c826486d46a23cf9d5a1c9ee3a567d427bdd02c4a34071937a2a675cff004"),
            "ninja": ("Ninja", "1.13.2", "07fc8261b42b20e71d1720b39068c2e14ffcee6396b76fb7a795fb460b78dc65"),
            "jq": ("jq", "1.8.2", "a6fc67fedaf9128a3309a1e2ebb8b986aeccf70122ee46d2cb4849e423f0c627"),
            "node": ("Node", "24.22.2", "ca1bff5d8ead13c9f2ea404a176db46bd430704d5b5113734049fa365e7799e2"),
        }
        for tool, (label, version, sha256) in pins.items():
            with self.subTest(tool=tool):
                pin = tools[tool]
                self.assertEqual(pin["version"], version)
                self.assertEqual(pin["sha256"], sha256)
                path = f"${tool}Bin" if tool == "cmake" else f"${tool}Install"
                verify = f"& {tool}.exe --version"
                download = f"Invoke-WebRequest '{pin['url']}' -OutFile ${tool}Archive"
                hash_check = f"Get-FileHash -LiteralPath ${tool}Archive -Algorithm SHA256"
                mismatch = f"throw '{label} archive SHA-256 mismatch'"
                extract = f"Expand-Archive -LiteralPath ${tool}Archive -DestinationPath ${tool}Install"
                if tool == "jq":
                    extract = 'Move-Item -LiteralPath $jqArchive -Destination "$jqInstall\\jq.exe"'
                root_acl = f"& icacls ${tool}Install /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX'"
                owner = f"& icacls ${tool}Install /setowner '*S-1-5-32-544' /T /C /L /Q"
                for expected in (
                    f"${tool}Version = '{version}'", f"${tool}Sha256 = '{sha256}'",
                    f"${tool}Install = '{pin['install_dir']}'", pin["digest_source"], download,
                    f"if (({hash_check}).Hash.ToLowerInvariant() -cne ${tool}Sha256) {{\n        {mismatch}\n    }}",
                    f"if (Test-Path -LiteralPath ${tool}Install) {{ throw '{label} destination already exists; use a fresh provisioning image' }}",
                    extract, root_acl, owner,
                    f'& icacls "${tool}Install\\*" /reset /T /C /L /Q',
                    f"if ($LASTEXITCODE -ne 0) {{ throw '{label} root ACL setup failed' }}",
                    f"if ($LASTEXITCODE -ne 0) {{ throw '{label} ACL inheritance reset failed' }}",
                    f"if ($LASTEXITCODE -ne 0) {{ throw '{label} ownership setup failed' }}",
                    f"Remove-Item -LiteralPath ${tool}Archive -Force -ErrorAction SilentlyContinue",
                    f"[Environment]::SetEnvironmentVariable('Path', \"{path};$machinePath\", 'Machine')",
                    f'$env:Path = "{path};" + $env:Path', verify,
                ):
                    self.assertIn(expected, source)
                for before, after in ((download, hash_check), (mismatch, extract), (root_acl, extract),
                                      (extract, owner), (owner, verify)):
                    self.assertLess(source.index(before), source.index(after))
        for expected in (
            r'$cmakeBin = "$cmakeInstall\bin"',
            r'Get-ChildItem -LiteralPath "$cmakeInstall\cmake-$cmakeVersion-windows-x86_64" -Force | Move-Item -Destination $cmakeInstall',
            r'Get-ChildItem -LiteralPath "$nodeInstall\node-v$nodeVersion-win-x64" -Force | Move-Item -Destination $nodeInstall',
            'if ($LASTEXITCODE -ne 0 -or ($installedCmakeVersion | Select-Object -First 1) -cne "cmake version $cmakeVersion") { throw',
            'if ($LASTEXITCODE -ne 0 -or $installedNinjaVersion -cne $ninjaVersion) { throw',
            'if ($LASTEXITCODE -ne 0 -or $installedJqVersion -cne "jq-$jqVersion") { throw',
            'if ($LASTEXITCODE -ne 0 -or $installedNodeVersion -cne "v$nodeVersion") { throw',
            "$npmVersion = '11.19.1'", '& npm.cmd --version',
            'if ($LASTEXITCODE -ne 0 -or $installedNpmVersion -cne $npmVersion) { throw',
            'SHASUMS256.txt.sig was verified with the nodejs/release-keys keyring',
        ):
            self.assertIn(expected, source)
        self.assertEqual(tools["node"]["npm_version"], "11.19.1")
        setup = source.split("$cmakeVersion = ", 1)[1].split("$bytes = ", 1)[0]
        self.assertNotIn("$HyperVSpike", setup)
        self.assertNotIn("$HasWinget", setup)

    def test_hyperv_parent_requires_cmake_ninja_node_and_npm_build_verification(self):
        provision = (HERE.parent / "hyperv-spike/provision.ps1").read_text()
        baseline = (HERE / "setup-job-baseline.ps1").read_text()
        for label, version in (("CMake", "4.4.5"), ("Ninja", "1.13.2"), ("jq", "1.8.2"), ("Node", "24.22.2 and npm 11.19.1")):
            message = f"Verified machine-wide {label} {version} with protected user read/execute access"
            pattern = message.replace(".", "\\.")
            self.assertIn(f"Assert-Spike ($bootstrap -match '{pattern}')", provision)
            template = message.replace(version, {"CMake": "$cmakeVersion", "Ninja": "$ninjaVersion", "jq": "$jqVersion", "Node": "$nodeVersion and npm $npmVersion"}[label])
            self.assertIn(f'Write-Host "{template}"', baseline)
        seed = (HERE.parent / "hyperv-spike/seed.py").read_text()
        self.assertIn('"setup-job-baseline.ps1"', seed)

    def test_baseline_preinstalls_rust_1100_without_moving_default_or_stable(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        install = '& $rustup toolchain install "$additionalToolchain-$hostTriple" --profile minimal --component clippy --component rustfmt --target aarch64-pc-windows-msvc'
        for expected in (
            "$toolchain = '1.99.0'", "$additionalToolchain = '1.100.0'",
            install,
            'if ($LASTEXITCODE -ne 0) { throw \'Additional job image Rust toolchain failed to install\' }',
            r'''$additionalRustc = & 'C:\rust\cargo\bin\rustc.exe' "+$additionalToolchain" -vV''',
            '$LASTEXITCODE -ne 0 -or $additionalRustc -notcontains "release: $additionalToolchain" -or $additionalRustc -notcontains "host: $hostTriple"',
            r'''& 'C:\rust\cargo\bin\cargo.exe' "+$additionalToolchain" --version''',
            '& $rustup component list --installed --toolchain $additionalToolchain',
            'Compare-Object $components $additionalComponents',
            '& $rustup target list --installed --toolchain $additionalToolchain',
            'Compare-Object $targets $additionalTargets',
        ):
            self.assertIn(expected, source)
        self.assertLess(source.index('Compare-Object $targets $stableTargets'), source.index(install))
        self.assertLess(source.index(install), source.index('# Freeze toolchain files'))
        extra_setup = source.split(install, 1)[1].split('$nextestVersion = ', 1)[0]
        self.assertNotIn('$HyperVSpike', extra_setup)
        self.assertNotIn('rustup default', source)
        self.assertNotIn('--default-toolchain $additionalToolchain', source)
        freeze = source.split('# Freeze toolchain files', 1)[1]
        for expected in (
            'foreach ($installedToolchain in @($toolchain, $additionalToolchain, $runeToolchain))',
            r'''& 'C:\rust\cargo\bin\rustc.exe' "+$installedToolchain" -vV''',
            '$rustc -notcontains "release: $installedToolchain"',
            '$rustc -notcontains "host: $hostTriple"',
            r'''& 'C:\rust\cargo\bin\cargo.exe' "+$installedToolchain" --version''',
        ):
            self.assertIn(expected, freeze)

    def test_baseline_preinstalls_rune_msvc_rust_with_clippy_rustfmt_and_wasm(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        install = '& $rustup toolchain install "$runeToolchain-$hostTriple" --profile minimal --component clippy --component rustfmt --target wasm32-unknown-unknown'
        self.assertIn("$runeToolchain = '1.99.1'", source)
        self.assertNotIn('--default-toolchain $runeToolchain', source)
        self.assertLess(source.index('Compare-Object $targets $stableTargets'), source.index(install))
        self.assertLess(source.index(install), source.index('# Freeze toolchain files'))
        setup = source.split(install, 1)[1].split('$nextestVersion = ', 1)[0]
        for expected in (
            'component list --installed --toolchain "$runeToolchain-$hostTriple"',
            '$runeComponents -notcontains "clippy-$hostTriple"',
            '$runeComponents -notcontains "rustfmt-$hostTriple"',
            'target list --installed --toolchain "$runeToolchain-$hostTriple"',
            "$runeTargets -notcontains 'wasm32-unknown-unknown'",
        ):
            self.assertIn(expected, setup)
        self.assertNotIn('$HyperVSpike', setup)

    def test_baseline_installs_and_verifies_rustfmt_and_clippy_for_all_images(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        self.assertIn("\n& $rustup component add clippy rustfmt --toolchain $toolchain\n", source)
        for expected in ("component list --installed --toolchain $toolchain",
                         "@('clippy', 'rustfmt')",
                         'if ($components -notcontains "$component-$hostTriple") { throw'):
            self.assertIn(expected, source)
        rust_setup = source.split("$rustup = ", 1)[1].split("$git = ", 1)[0]
        self.assertNotIn("$HyperVSpike", rust_setup)
        self.assertNotIn("hyperv-runner", rust_setup)

    def test_baseline_installs_and_verifies_both_windows_rust_targets(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        self.assertIn("\n& $rustup target add aarch64-pc-windows-msvc --toolchain $toolchain\n", source)
        for expected in ("target list --installed --toolchain $toolchain",
                         "@($hostTriple, 'aarch64-pc-windows-msvc')",
                         'if ($targets -notcontains $target) { throw'):
            self.assertIn(expected, source)

    def test_baseline_installs_checksum_pinned_nextest_beside_cargo_for_all_images(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        catalogue = json.loads((HERE.parent / "runner/toolchain.json").read_text())
        version = next(tool["version"] for tool in catalogue["cargo_installs"] if tool["crate"] == "cargo-nextest")
        self.assertEqual(version, "0.9.152")
        for expected in (f"$nextestVersion = '{version}'",
                         "$nextestSha256 = '0384fc89a5a547d4fd5e183fcc101d31dba2837feafd8e64d5ea003a0ddb1941'",
                         f"Invoke-WebRequest 'https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-{version}/cargo-nextest-{version}-x86_64-pc-windows-msvc.tar.gz' -OutFile $nextestArchive",
                         "if ((Get-FileHash -LiteralPath $nextestArchive -Algorithm SHA256).Hash.ToLowerInvariant() -cne $nextestSha256) {\n        throw 'cargo-nextest archive SHA-256 mismatch'\n    }",
                         r"""& "$env:SystemRoot\System32\tar.exe" -xzf $nextestArchive -C 'C:\rust\cargo\bin' cargo-nextest.exe""",
                         "if ($LASTEXITCODE -ne 0) { throw 'cargo-nextest extraction failed' }",
                         "Remove-Item -LiteralPath $nextestArchive -Force -ErrorAction SilentlyContinue",
                         r"$nextestOutput = @(& 'C:\rust\cargo\bin\cargo.exe' nextest --version)",
                         "if ($LASTEXITCODE -ne 0 -or [string]($nextestOutput | Select-Object -First 1) -notmatch ('^cargo-nextest ' + [regex]::Escape($nextestVersion) + '(?:\\s|$)')) {",
                         'throw "Machine-wide cargo-nextest version verification failed: '):
            self.assertIn(expected, source)
        self.assertLess(source.index("-OutFile $nextestArchive"), source.index("Get-FileHash -LiteralPath $nextestArchive"))
        self.assertLess(source.index("throw 'cargo-nextest archive SHA-256 mismatch'"), source.index("-xzf $nextestArchive"))
        self.assertLess(source.index("-xzf $nextestArchive"), source.index("nextest --version"))
        self.assertLess(source.index("nextest --version"), source.index("# Freeze toolchain files"))
        nextest_setup = source.split("$nextestVersion = ", 1)[1].split("$vswhere = ", 1)[0]
        self.assertNotIn("$HyperVSpike", nextest_setup)
        self.assertNotIn("hyperv-runner", nextest_setup)

    def test_baseline_installs_checksum_pinned_machine_wide_python_on_path(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        for expected in (
            "$pythonVersion = '3.14.8'",
            "https://www.python.org/ftp/python/3.14.8/python-3.14.8-amd64.exe.spdx.json",
            "$pythonSha256 = '759be887b96e736a3ca886daf8d575f18fcae1a09efab6902f42d59e8999f8ef'",
            "$pythonInstaller = Join-Path $motor 'python-3.14.8-amd64.exe'",
            "Invoke-WebRequest 'https://www.python.org/ftp/python/3.14.8/python-3.14.8-amd64.exe' -OutFile $pythonInstaller",
            "Get-FileHash -LiteralPath $pythonInstaller -Algorithm SHA256",
            "throw 'Python installer SHA-256 mismatch'",
            "$pythonInstall = 'C:\\Python314'",
            "'/quiet', 'InstallAllUsers=1', 'PrependPath=0', 'Include_launcher=0', 'Include_test=0'",
            '"TargetDir=$pythonInstall"',
            "Start-Process -FilePath $pythonInstaller -ArgumentList $pythonArguments -Wait -PassThru",
            "Remove-Item -LiteralPath $pythonInstaller -Force -ErrorAction SilentlyContinue",
            r'Copy-Item -LiteralPath "$pythonInstall\python.exe" -Destination "$pythonInstall\python3.exe"',
            "& icacls $pythonInstall /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX'",
            r'& icacls "$pythonInstall\*" /reset /T /C /L /Q',
            "& icacls $pythonInstall /setowner '*S-1-5-32-544' /T /C /L /Q",
            "[Environment]::SetEnvironmentVariable('Path', \"$pythonInstall;$machinePath\", 'Machine')",
            '$env:Path = "$pythonInstall;" + $env:Path',
            r'& "$pythonInstall\$command" --version',
            r'& "$pythonInstall\python3.exe" -c "import json, hashlib, subprocess, tomllib, compression.zstd"',
            "throw 'Machine-wide Python stdlib verification failed'",
        ):
            self.assertIn(expected, source)
        self.assertLess(source.index('-OutFile $pythonInstaller'), source.index('Get-FileHash -LiteralPath $pythonInstaller'))
        self.assertLess(source.index("throw 'Python installer SHA-256 mismatch'"), source.index('Start-Process -FilePath $pythonInstaller'))
        self.assertLess(source.index('& icacls $pythonInstall /inheritance:r'), source.index('Start-Process -FilePath $pythonInstaller'))
        self.assertLess(source.index('& icacls $pythonInstall /setowner'), source.index(r'& "$pythonInstall\$command" --version'))
        setup = source.split("$pythonVersion = ", 1)[1].split("$bytes = ", 1)[0]
        self.assertNotIn('$HyperVSpike', setup)
        self.assertNotIn('$HasWinget', setup)

    def test_windows_image_qualification_requires_python_version_and_stdlib(self):
        provision = (HERE.parent / "hyperv-spike/provision.ps1").read_text()
        self.assertIn("Assert-Spike ($bootstrap -match 'Verified machine-wide Python 3\\.14\\.8 with protected user read/execute access')", provision)
        self.assertIn("Assert-Spike ($bootstrap -match 'Verified machine-wide Python stdlib imports: json, hashlib, subprocess, tomllib, compression.zstd')", provision)

    def test_baseline_installs_checksum_pinned_machine_wide_nats_on_path(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        version = json.loads((HERE.parent / "runner/toolchain.json").read_text())["tools"]["nats-server"]["version"].removeprefix("nats-server: v")
        self.assertEqual(version, "2.15.0")
        for expected in (
            f"$natsVersion = '{version}'",
            "https://github.com/nats-io/nats-server/releases/download/v2.15.0/SHA256SUMS",
            "$natsSha256 = '2d0861dc2ca3567d17f7d19611d7b346cc2ccbd7086a0a77cc957a2c71663200'",
            "Invoke-WebRequest 'https://github.com/nats-io/nats-server/releases/download/v2.15.0/nats-server-v2.15.0-windows-amd64.zip' -OutFile $natsArchive",
            "Get-FileHash -LiteralPath $natsArchive -Algorithm SHA256",
            "throw 'nats-server archive SHA-256 mismatch'",
            "$natsInstall = 'C:\\Program Files\\NATS'",
            "& icacls $natsInstall /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX'",
            'Expand-Archive -LiteralPath $natsArchive -DestinationPath $natsInstall',
            r'Move-Item -LiteralPath "$natsInstall\nats-server-v$natsVersion-windows-amd64\nats-server.exe" -Destination "$natsInstall\nats-server.exe"',
            r'& icacls "$natsInstall\*" /reset /T /C /L /Q',
            "& icacls $natsInstall /setowner '*S-1-5-32-544' /T /C /L /Q",
            "Remove-Item -LiteralPath $natsArchive -Force -ErrorAction SilentlyContinue",
            "[Environment]::SetEnvironmentVariable('Path', \"$natsInstall;$machinePath\", 'Machine')",
            '$env:Path = "$natsInstall;" + $env:Path',
            r'& "$natsInstall\nats-server.exe" --version',
            '$installedNatsVersion -cne "nats-server: v$natsVersion"',
        ):
            self.assertIn(expected, source)
        self.assertLess(source.index('-OutFile $natsArchive'), source.index('Get-FileHash -LiteralPath $natsArchive'))
        self.assertLess(source.index("throw 'nats-server archive SHA-256 mismatch'"), source.index('Expand-Archive -LiteralPath $natsArchive'))
        self.assertLess(source.index('& icacls $natsInstall /inheritance:r'), source.index('Expand-Archive -LiteralPath $natsArchive'))
        self.assertLess(source.index('& icacls $natsInstall /setowner'), source.index(r'& "$natsInstall\nats-server.exe" --version'))
        setup = source.split("$natsVersion = ", 1)[1].split("$bytes = ", 1)[0]
        self.assertNotIn('$HyperVSpike', setup)
        self.assertNotIn('$HasWinget', setup)

    def test_baseline_copies_complete_pinned_rust_to_stable_before_freeze(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        copy = r'Copy-Item -LiteralPath "$env:RUSTUP_HOME\toolchains\$toolchain-$hostTriple" -Destination $stableInstall -Recurse'
        for expected in (
            r'$stableInstall = Join-Path $env:RUSTUP_HOME "toolchains\stable-$hostTriple"',
            copy,
            r"& 'C:\rust\cargo\bin\rustc.exe' +stable -vV",
            '$stableRustc -notcontains "release: $toolchain"',
            '$stableRustc -notcontains "host: $hostTriple"',
            '& $rustup component list --installed --toolchain stable',
            'Compare-Object $components $stableComponents',
            '& $rustup target list --installed --toolchain stable',
            'Compare-Object $targets $stableTargets',
        ):
            self.assertIn(expected, source)
        self.assertLess(source.index('component add clippy rustfmt'), source.index(copy))
        self.assertLess(source.index('target add aarch64-pc-windows-msvc'), source.index(copy))
        self.assertLess(source.index(copy), source.index("& 'C:\\rust\\cargo\\bin\\rustc.exe' +stable -vV"))
        self.assertLess(source.index('Compare-Object $targets $stableTargets'), source.index('# Freeze toolchain files'))
        setup = source.split('$stableInstall = ', 1)[1].split('$nextestVersion = ', 1)[0]
        self.assertNotIn('$HyperVSpike', setup)

    def test_baseline_installs_checksum_pinned_machine_wide_llvm(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        tools = json.loads((HERE.parent / "runner/toolchain.json").read_text())["windows_tools"]
        llvm = tools["llvm"]
        self.assertEqual(llvm["version"], "21.1.8")
        self.assertIn(f"$llvmVersion = '{llvm['version']}'", source)
        self.assertIn(f"$llvmSha256 = '{llvm['sha256']}'", source)
        self.assertIn(llvm["url"], source)
        self.assertIn(llvm["digest_source"], source)
        self.assertIn(f"$llvmInstall = '{llvm['install_dir']}'", source)
        self.assertIn(f"$pythonVersion = '{tools['python']['version']}'", source)
        self.assertIn(f"$natsVersion = '{tools['nats-server']['version']}'", source)
        for expected in (
            "$llvmVersion = '21.1.8'",
            "https://api.github.com/repos/llvm/llvm-project/releases/assets/329799346",
            "$llvmSha256 = '7a5386c26497db1691f320121e5b113364dd0274b98e55f15f4dbc00c0450113'",
            "$llvmInstaller = Join-Path $motor 'LLVM-21.1.8-win64.exe'",
            "Invoke-WebRequest 'https://github.com/llvm/llvm-project/releases/download/llvmorg-21.1.8/LLVM-21.1.8-win64.exe' -OutFile $llvmInstaller",
            "Get-FileHash -LiteralPath $llvmInstaller -Algorithm SHA256",
            "throw 'LLVM installer SHA-256 mismatch'",
            r"$llvmInstall = 'C:\Program Files\LLVM'",
            "& icacls $llvmInstall /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX'",
            'Start-Process -FilePath $llvmInstaller -ArgumentList "/S /D=$llvmInstall" -Wait -PassThru',
            r'& icacls "$llvmInstall\*" /reset /T /C /L /Q',
            "& icacls $llvmInstall /setowner '*S-1-5-32-544' /T /C /L /Q",
            "Remove-Item -LiteralPath $llvmInstaller -Force -ErrorAction SilentlyContinue",
            r'$llvmBin = "$llvmInstall\bin"',
            "[Environment]::SetEnvironmentVariable('Path', \"$llvmBin;$machinePath\", 'Machine')",
            "[Environment]::SetEnvironmentVariable('LIBCLANG_PATH', $llvmBin, 'Machine')",
            '$env:LIBCLANG_PATH = $llvmBin',
            '$env:Path = "$llvmBin;" + $env:Path',
            r'Test-Path -LiteralPath "$llvmBin\libclang.dll" -PathType Leaf',
            r'& "$llvmBin\clang.exe" --version',
            '($installedClangVersion | Select-Object -First 1) -cne "clang version $llvmVersion"',
            "throw 'Machine-wide LLVM version verification failed'",
        ):
            self.assertIn(expected, source)
        self.assertLess(source.index('-OutFile $llvmInstaller'), source.index('Get-FileHash -LiteralPath $llvmInstaller'))
        self.assertLess(source.index("throw 'LLVM installer SHA-256 mismatch'"), source.index('Start-Process -FilePath $llvmInstaller'))
        self.assertLess(source.index('& icacls $llvmInstall /inheritance:r'), source.index('Start-Process -FilePath $llvmInstaller'))
        self.assertLess(source.index('& icacls $llvmInstall /setowner'), source.index(r'& "$llvmBin\clang.exe" --version'))
        setup = source.split("$llvmVersion = ", 1)[1].split("$bytes = ", 1)[0]
        self.assertNotIn('$HyperVSpike', setup)
        self.assertNotIn('$HasWinget', setup)

    def test_windows_image_qualification_requires_llvm(self):
        provision = (HERE.parent / "hyperv-spike/provision.ps1").read_text()
        self.assertIn("Assert-Spike ($bootstrap -match 'Verified machine-wide LLVM 21\\.1\\.8 and libclang\\.dll with protected user read/execute access')", provision)

    def test_windows_image_qualification_requires_nats_and_stable(self):
        provision = (HERE.parent / "hyperv-spike/provision.ps1").read_text()
        self.assertIn("Assert-Spike ($bootstrap -match 'Verified machine-wide nats-server v2\\.15\\.0 with protected user read/execute access')", provision)
        self.assertIn("Assert-Spike ($bootstrap -match 'Verified machine-wide Rust stable 1\\.99\\.0 with matching components and targets')", provision)

    def test_guest_requests_arm64_msvc_on_every_install_path(self):
        source = (HERE / "setup-guest.ps1").read_text()
        winget = source.split("$vsArgs = @(", 1)[1].split(") -join", 1)[0]
        self.assertIn('"Microsoft.VisualStudio.Component.VC.Tools.ARM64"', winget)
        installs = re.findall(r'^\s*\$p = Start-Process .*vs_buildtools\.exe.*$', source, re.MULTILINE)
        self.assertEqual(len(installs), 2, "expected fresh installation and existing-instance repair")
        for install in installs:
            self.assertIn("--add Microsoft.VisualStudio.Component.VC.Tools.ARM64", install)
        self.assertIn('modify --quiet --wait', installs[0])
        self.assertIn('-requires Microsoft.VisualStudio.Workload.VCTools Microsoft.VisualStudio.Component.VC.Tools.ARM64', source)

    def test_baseline_checks_arm64_linker_and_builds_offline_executable(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        for expected in ('-requires Microsoft.VisualStudio.Workload.VCTools Microsoft.VisualStudio.Component.VC.Tools.ARM64',
                         r'VC\Tools\MSVC\*\bin\Hostx64\arm64\link.exe',
                         "if (-not $arm64Linker) { throw",
                         'fn main() { println!("ARM64 toolchain verified"); }',
                         '[workspace]',
                         '"+$toolchain" build --offline --target aarch64-pc-windows-msvc',
                         'if ($LASTEXITCODE -ne 0) { throw "Offline ARM64 Cargo build failed:',
                         r'target\aarch64-pc-windows-msvc\debug\motor-arm64-toolchain-probe.exe'):
            self.assertIn(expected, source)
        manifest = source.split('Set-Content "$arm64Probe\\Cargo.toml"', 1)[1].split("'@", 1)[0]
        self.assertNotIn("[dependencies]", manifest)
        self.assertLess(source.index('build --offline'), source.index('# Freeze toolchain files'))

    def test_baseline_installs_pinned_protected_powershell(self):
        source = (HERE / "install-powershell.ps1").read_text()
        for expected in ("7.6.7", "d2f952ebdbf24386cb8923553aa58e41a846db35a6155ea04c58142a4b16dbb7",
                         "C:\\Program Files\\PowerShell\\7", "Get-FileHash", "Expand-Archive",
                         "/inheritance:r", "*S-1-5-32-545:(OI)(CI)RX", "/reset /T /C /L /Q",
                         "GetAccessRules", "PowerShell ACL inheritance reset failed",
                         "'$PSVersionTable.PSVersion.ToString()'", "Assert-MotorPowerShellProbe $probe '7.6.7'",
                         "RedirectStandardError = $true", "-NonInteractive -EncodedCommand"):
            self.assertIn(expected, source)
        self.assertIn('& "$PSScriptRoot\\install-powershell.ps1"', (HERE / "setup-job-baseline.ps1").read_text())
        self.assertIn('PowerShell-7.6.7-win-x64.zip', (HERE / "bootstrap.ps1").read_text())

    def test_powershell_machine_and_process_path_commands_are_present(self):
        source = (HERE / "install-powershell.ps1").read_text()
        self.assertIn("[Environment]::GetEnvironmentVariable('Path', 'Machine')", source)
        self.assertIn("-notcontains $destination", source)
        self.assertIn("[Environment]::SetEnvironmentVariable('Path', \"$destination;$machinePath\", 'Machine')", source)
        self.assertIn('$env:Path = "$destination;" + $env:Path', source)

    def test_job_bootstrap_schedules_system_finalization_and_records_license(self):
        register = (HERE / "register-job-bootstrap.ps1").read_text()
        bootstrap = (HERE / "bootstrap.ps1").read_text()
        finalize = (HERE / "finalize-job-baseline.ps1").read_text()
        for expected in ("New-ScheduledTaskTrigger -AtLogOn", "-User SYSTEM -RunLevel Highest", "MotorBootstrap"):
            self.assertIn(expected, register)
        for expected in ("Unregister-ScheduledTask -TaskName MotorBootstrap", "'/dlv', '/xpr'",
                         "New-ScheduledTaskTrigger -AtStartup", "-User SYSTEM -RunLevel Highest",
                         "Start-ScheduledTask -TaskName MotorFinalize"):
            self.assertIn(expected, bootstrap)
        for expected in ("ResultCode -ne 2", "HResult -ne 0", "Microsoft.Update.SystemInfo",
                         "Updates did not settle within five", "Set-Content $complete",
                         "Set-Content C:\\build\\provision\\FAILED.txt"):
            self.assertIn(expected, finalize)

    def test_definition_updates_never_keep_the_image_unsettled(self):
        # On 5 Nov 2026 five finalize passes each found a newer Defender
        # definition (KB2267602) and the build failed. Definitions still install,
        # but only OS updates, a reboot, or a pending reboot repeat the pass.
        finalize = (HERE / "finalize-job-baseline.ps1").read_text()
        self.assertIn("$definitionUpdates = 'e0789628-ce08-4437-be74-2495b842f43b'", finalize)
        self.assertIn("if ($reboot -or $pending -or $osUpdates -gt 0) {", finalize)
        self.assertNotIn("$pending -or $result.Updates.Count -gt 0", finalize)
        self.assertIn("$updates = New-Object -ComObject Microsoft.Update.UpdateColl", finalize)

    def test_baseline_inputs_include_identity_service_and_hardening(self):
        source = (HERE / "setup-job-baseline.ps1").read_text()
        for expected in ("$jobUser = 'motor-job'", 'New-LocalUser $jobUser',
                         'Remove-LocalGroupMember $admins', 'SeBatchLogonRight',
                         'CreateProfile($jobSid', 'job-password.txt', '$credential /inheritance:r',
                         'build --release --locked', 'New-Service -Name motor-winagent',
                         '-StartupType Automatic', "StartName -ne 'LocalSystem'", 'Get-FileHash',
                         'config --system core.longpaths true', 'LongPathsEnabled -PropertyType DWord -Value 1',
                         "@('C:\\m', 'C:\\rust', $jobCargo)", 'Add-MpPreference -ExclusionPath $path',
                         'Stop-Service sshd', 'Remove-WindowsCapability -Online -Name OpenSSH.Server',
                         "'C:\\ProgramData\\ssh'", 'authorized_keys', "Join-Path $_.FullName '.ssh'"):
            self.assertIn(expected, source)
