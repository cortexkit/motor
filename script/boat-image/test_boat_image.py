#!/usr/bin/env python3
"""Portable recipe integrity tests, not proof of a functioning Boat host."""
import base64
import contextlib
import copy
import hashlib
import importlib.util
import inspect
import io
from importlib.machinery import SourceFileLoader
import json
import os
import pwd
import shlex
import stat
import subprocess
import sys
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch, Mock, MagicMock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("boat_image_install", HERE / "install.py")
if spec is None or spec.loader is None:
    raise ImportError("cannot load Boat recipe")
install = importlib.util.module_from_spec(spec)
spec.loader.exec_module(install)
start_spec = importlib.util.spec_from_file_location("boat_start", HERE / "motor-boat-start.py")
if start_spec is None or start_spec.loader is None:
    raise ImportError("cannot load Boat startup budget helper")
start = importlib.util.module_from_spec(start_spec)
start_spec.loader.exec_module(start)
network_spec = importlib.util.spec_from_loader('boat_network', SourceFileLoader('boat_network', str(HERE / 'motor-boat-network')))
if network_spec is None or network_spec.loader is None:
    raise ImportError('cannot load Boat network preflight')
network = importlib.util.module_from_spec(network_spec)
network_spec.loader.exec_module(network)
credentials_spec = importlib.util.spec_from_file_location('boat_credentials', HERE / 'motor-boat-credentials.py')
if credentials_spec is None or credentials_spec.loader is None:
    raise ImportError('cannot load Boat credential hygiene')
credentials = importlib.util.module_from_spec(credentials_spec)
credentials_spec.loader.exec_module(credentials)


class RecipeTests(unittest.TestCase):
    def setUp(self):
        self.pins = json.loads((HERE / "pins.json").read_text())

    def test_pins_match_real_runner_inputs(self):
        install.validate(self.pins)
        manifest = json.loads(install.PARITY_PATH.read_text())
        self.assertEqual(manifest["tools"]["nats-server"]["version"], "nats-server: v2.15.0")
        self.assertIn("libsqlite3-dev", manifest["apt_packages"]["required"])
        self.assertIn("python3", manifest["apt_packages"]["required"])
        for role in ("boat", "tenant"):
            with self.subTest(role=role):
                selected = install.parity.role_manifest(manifest, role)
                self.assertEqual(set(selected["rust_toolchains"]), {
                    name + "-x86_64-unknown-linux-gnu"
                    for name in ("1.91.0", "1.92.0", "1.96.0", "1.99.0", "1.99.1", "1.100.0", "stable")})

    def test_rust_1_100_is_default_with_previous_toolchains_still_installed(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        self.assertEqual(manifest['rust_default'], '1.100.0-x86_64-unknown-linux-gnu')
        previous = manifest['rust_toolchains']['1.99.0-x86_64-unknown-linux-gnu']
        added = manifest['rust_toolchains']['1.100.0-x86_64-unknown-linux-gnu']
        self.assertEqual(added['components'], previous['components'])
        self.assertEqual(added['targets'], previous['targets'])
        self.assertEqual(added['rustc'], 'rustc 1.100.0 (0ef1bc386 2026-11-09)')
        with patch.object(install, 'run', return_value='') as run:
            install.install_rust(manifest, '/rustup-init')
        self.assertEqual(run.call_args.args, ('rustup', 'default', manifest['rust_default']))
        installed = {call.args[3] for call in run.call_args_list
                     if call.args[:3] == ('rustup', 'toolchain', 'install')}
        self.assertTrue({'1.96.0-x86_64-unknown-linux-gnu',
                         '1.99.0-x86_64-unknown-linux-gnu'} <= installed)

    def test_linux_images_install_rust_1_99_1_with_only_clippy_rustfmt_and_wasm(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        name = '1.99.1-x86_64-unknown-linux-gnu'
        for role in ('boat', 'tenant'):
            with self.subTest(role=role), patch.object(install, 'run', return_value='') as run:
                install.install_rust(manifest, '/rustup-init', role=role)
                commands = [call.args for call in run.call_args_list
                            if call.args[:4] == ('rustup', 'toolchain', 'install', name)]
                self.assertEqual(commands, [('rustup', 'toolchain', 'install', name, '--profile', 'minimal',
                                             '--component', 'clippy', '--component', 'rustfmt',
                                             '--target', 'wasm32-unknown-unknown',
                                             '--target', 'x86_64-unknown-linux-gnu')])

    def test_accounts_use_boats_system_assigned_rule(self):
        with patch.object(install.job_account, 'ensure') as ensure, \
             patch.object(install.job_account, 'ensure_setup') as ensure_setup, \
             patch.object(install.subprocess, 'run', return_value=Mock(returncode=0)):
            install.accounts()
        ensure.assert_called_once_with('system-assigned', install.run)
        ensure_setup.assert_called_once_with(install.run)

    def test_wrong_input_hash_is_refused(self):
        pins = copy.deepcopy(self.pins)
        pins["runner_inputs_sha256"]["script/runner/tools.txt"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "input changed"):
            install.validate(pins)

    def test_endpoint_port_is_refused(self):
        with self.assertRaises(ValueError):
            install.validate(dict(self.pins, probe_port=9443))

    def test_recipe_preinstalls_wasm32_unknown_unknown(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        selected = install.parity.role_manifest(manifest, 'boat')
        with patch.object(install, "run", return_value="") as run:
            install.install_rust(manifest, "/rustup-init")
        commands = [call.args for call in run.call_args_list if call.args[:3] == ('rustup', 'toolchain', 'install')]
        self.assertEqual({command[3] for command in commands}, {name for name in selected['rust_toolchains'] if not name.startswith('stable-')})
        for command in commands:
            components = [command[i + 1] for i, arg in enumerate(command) if arg == '--component']
            targets = [command[i + 1] for i, arg in enumerate(command) if arg == '--target']
            if command[3] in ('1.99.0-x86_64-unknown-linux-gnu', 'stable-x86_64-unknown-linux-gnu'):
                self.assertIn('wasm32-unknown-unknown', targets)
                self.assertIn('x86_64-pc-windows-gnu', targets)
                self.assertIn('x86_64-unknown-linux-musl', targets)
            # Components follow the manifest, so a minimal MSRV toolchain such as
            # 1.92.0 stays without clippy, exactly as on the build server.
            host = command[3].split('-', 1)[1]
            expected = {install.rustup_component_name(component, host)
                        for component in selected['rust_toolchains'][command[3]]['components']
                        if not component.startswith('rust-std-')} - {'cargo', 'rustc'}
            self.assertEqual(set(components), expected)
        self.assertNotIn('clippy', [c for cmd in commands if cmd[3].startswith('1.92.0-')
                                    for c in cmd])

    def test_recipe_disables_rustup_self_update_before_installing_toolchains(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        with patch.object(install, 'run', return_value='') as run:
            install.install_rust(manifest, '/rustup-init')
        calls = [call.args for call in run.call_args_list]
        disable = calls.index(('rustup', 'set', 'auto-self-update', 'disable'))
        installs = [i for i, args in enumerate(calls) if args[:3] == ('rustup', 'toolchain', 'install')]
        self.assertTrue(installs and disable < min(installs))
        self.assertEqual(calls[0][0], '/rustup-init')
        self.assertLess(0, disable)

    def test_bunx_link_can_be_installed_again(self):
        with tempfile.TemporaryDirectory() as directory:
            bun = Path(directory) / 'bun'
            bun.write_text('binary')
            for _ in range(2):
                install.link_bunx(bun)
                self.assertEqual(os.readlink(bun.parent / 'bunx'), 'bun')
        self.assertIn('    link_bunx(bun_path)\n', (HERE / 'install.py').read_text())

    def test_recipe_uses_server_bun_home_and_preserves_job_path_order(self):
        unit = (HERE / 'motor-boat.service').read_text()
        self.assertIn('Environment=HOME=/home/ubuntu\n', unit)
        self.assertIn('Environment=PATH=/home/ubuntu/.bun/bin:/srv/build/cargo-home/bin:/usr/local/bin:/usr/bin:/bin:', unit)

    def test_pinned_git_is_built_and_precedes_ubuntu_git_for_runner_and_jobs(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        link_dir = manifest['tools']['git']['path_by_role']['boat'].rsplit('/', 1)[0]
        unit = (HERE / 'motor-boat.service').read_text()
        runner_path = next(line.split('=', 2)[2] for line in unit.splitlines() if line.startswith('Environment=PATH='))
        job_path = manifest['job_environment_by_role']['boat']['PATH']
        for path in (runner_path, job_path):
            entries = path.split(':')
            self.assertLess(entries.index(link_dir), entries.index('/usr/bin'), path)
        source = (HERE / 'install.py').read_text()
        self.assertIn('run("bash", str(ROOT / "script/runner/build-git.sh"))', source)
        self.assertIn('manifest["tools"]["git"]["source"]["build_packages"]', source)

    def test_binaryen_120_replaces_the_distro_tool_and_is_pinned(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        spec = manifest['tools']['wasm-opt']
        self.assertEqual('wasm-opt version 120', spec['version'])
        self.assertEqual('/usr/local/bin/wasm-opt', spec['path_by_role']['boat'])
        self.assertEqual('ddb097af51d1bdb17300d986b0de7d97422f1933dedb4c9eda3510e0bf4076cc',
                         spec['source']['sha256'])
        self.assertNotIn('binaryen', manifest['apt_packages']['required'])
        self.assertIn('binaryen', install.BOAT_BASE_PURGE)
        self.assertIn('script/runner/install-binaryen.py', install.RUNNER_INPUTS)
        self.assertIn("run('/usr/bin/python3', str(ROOT / 'script/runner/install-binaryen.py')",
                      (HERE / 'install.py').read_text())
        self.assertIn('"wasm-opt": ["wasm-opt", "--version"]', (HERE / 'install.py').read_text())

    def test_pinned_go_installs_only_after_provider_layout_cleanup(self):
        import inspect
        self.assertIn('script/runner/go-toolchain.py', install.RUNNER_INPUTS)
        main = inspect.getsource(install.main)
        self.assertLess(main.index('base_layout = boat_base_layout(preserve_go=args.reapply_prepared_image)'),
                        main.index('tools(manifest, reuse_go=args.reapply_prepared_image)'))
        tools = inspect.getsource(install.tools)
        self.assertIn("go_options = ('--reuse-verified',) if role == 'boat' and reuse_go else ()", tools)
        self.assertIn("run('/usr/bin/python3', str(ROOT / 'script/runner/go-toolchain.py'), '--install', *go_options)",
                      tools)

    def test_recipe_passes_exact_rustup_component_and_target_argv(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        with patch.object(install, 'run', return_value='') as run:
            install.install_rust(manifest, '/rustup-init')
        names = ('1.99.0-x86_64-unknown-linux-gnu', '1.100.0-x86_64-unknown-linux-gnu',
                 'stable-x86_64-unknown-linux-gnu')
        actual = {call.args[3]: call.args for call in run.call_args_list
                  if call.args[:3] == ('rustup', 'toolchain', 'install') and call.args[3] in names}
        targets = ('--target', 'aarch64-apple-ios', '--target', 'aarch64-apple-ios-sim',
                   '--target', 'aarch64-pc-windows-gnullvm',
                   '--target', 'aarch64-pc-windows-msvc', '--target', 'wasm32-unknown-unknown',
                   '--target', 'wasm32-wasip1', '--target', 'x86_64-pc-windows-gnu',
                   '--target', 'x86_64-pc-windows-msvc', '--target', 'x86_64-unknown-linux-gnu',
                   '--target', 'x86_64-unknown-linux-musl')
        self.assertEqual(actual, {
            name: ('rustup', 'toolchain', 'install', name, '--profile', 'minimal',
                       '--component', 'clippy', '--component', 'llvm-tools',
                       '--component', 'rust-analyzer', '--component', 'rustfmt', *targets)
            for name in names[:2]
        })
        root = manifest['rustup_home'] + '/toolchains/'
        run.assert_any_call('cp', '-a', '--reflink=auto', root + names[0] + '/.', root + names[2])

    def test_recipe_normalizes_preview_names_and_removes_extra_parts(self):
        host = 'x86_64-unknown-linux-gnu'
        self.assertEqual(install.rustup_component_name('clippy-preview-' + host, host), 'clippy')
        self.assertEqual(install.rustup_component_name('rustfmt-preview-' + host, host), 'rustfmt')
        manifest = json.loads(install.PARITY_PATH.read_text())
        name = '1.91.0-' + host
        def run(*args, **kwargs):
            if args == ('rustup', 'component', 'list', '--installed', '--toolchain', name):
                return '\n'.join([*manifest['rust_toolchains'][name]['components'],
                                  'rust-std-wasm32-unknown-unknown', 'rust-analyzer-' + host])
            return ''
        with patch.object(install, 'run', side_effect=run) as execute:
            install.install_rust(manifest, '/rustup-init')
        execute.assert_any_call('rustup', 'target', 'remove', '--toolchain', name, 'wasm32-unknown-unknown')
        execute.assert_any_call('rustup', 'component', 'remove', '--toolchain', name, 'rust-analyzer')

    def test_recipe_freezes_stable_when_upstream_has_moved(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        chains = install.parity.role_manifest(manifest, 'boat')['rust_toolchains']
        stable = 'stable-x86_64-unknown-linux-gnu'
        numbered = '1.99.0-x86_64-unknown-linux-gnu'
        state = copy.deepcopy(chains)
        state[stable]['rustc'] = 'rustc 1.99.1 (58cf8f9c3 2026-10-13)'
        def run(*args, **kwargs):
            if args[:3] == ('rustup', 'toolchain', 'list'):
                return '\n'.join(state)
            if args[:3] == ('rustup', 'toolchain', 'install'):
                name = args[3]
                state[name] = copy.deepcopy(chains[name])
                if name == stable:
                    state[name]['rustc'] = 'rustc 1.99.1 (58cf8f9c3 2026-10-13)'
            elif args[:3] == ('rustup', 'toolchain', 'uninstall'):
                state.pop(args[3], None)
            elif args[0] == 'cp':
                state[Path(args[-1]).name] = copy.deepcopy(state[Path(args[-2]).name])
            elif args[:3] == ('rustup', 'component', 'list'):
                return '\n'.join(state[args[-1]]['components'])
            elif args[:3] == ('rustup', 'component', 'remove'):
                state[args[4]]['components'].remove(args[5] + '-x86_64-unknown-linux-gnu')
            elif args[:3] == ('rustup', 'target', 'remove'):
                state[args[4]]['targets'].remove(args[5])
                state[args[4]]['components'].remove('rust-std-' + args[5])
            return ''
        with patch.object(install, 'run', side_effect=run) as execute:
            install.install_rust(manifest, '/rustup-init')
        self.assertNotIn('rust-analyzer-x86_64-unknown-linux-gnu', manifest['rust_toolchains'][stable]['components'])
        execute.assert_any_call('rustup', 'component', 'remove', '--toolchain', stable, 'rust-analyzer')
        execute.assert_any_call('rustup', 'target', 'remove', '--toolchain', stable, 'aarch64-pc-windows-gnullvm')
        self.assertEqual(state[stable], manifest['rust_toolchains'][stable])
        self.assertEqual(state[numbered], manifest['rust_toolchains'][numbered])

    def test_tenant_freezes_stable_inside_the_install_rustup_home(self):
        # tools() installs every role under the base RUSTUP_HOME; the tenant
        # layout's rustup_home is where its guest keeps Rust afterwards, so the
        # frozen stable copy must not read from it.
        manifest = json.loads(install.PARITY_PATH.read_text())
        with patch.object(install, 'run', return_value='') as run:
            install.install_rust(manifest, '/rustup-init', role='tenant')
        copies = [call.args for call in run.call_args_list if call.args[0] == 'cp']
        self.assertEqual(len(copies), 1)
        root = Path(manifest['rustup_home']) / 'toolchains'
        self.assertEqual(Path(copies[0][-2]).parent, root)
        self.assertEqual(Path(copies[0][-1]).parent, root)

    def test_recipe_bootstraps_empty_rustup_and_removes_unlisted_toolchains(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        stable = 'stable-x86_64-unknown-linux-gnu'
        for listed, removed in (('no installed toolchains', [stable]),
                                ('1.89.0-x86_64-unknown-linux-gnu', ['1.89.0-x86_64-unknown-linux-gnu', stable])):
            def run(*args, **kwargs):
                return listed if args == ('rustup', 'toolchain', 'list') else ''
            with self.subTest(listed=listed), patch.object(install, 'run', side_effect=run) as execute:
                install.install_rust(manifest, '/rustup-init')
                self.assertEqual([call.args[3] for call in execute.call_args_list if call.args[:3] == ('rustup', 'toolchain', 'uninstall')], removed)

    def test_coreutils_aliases_point_at_gnu_executables(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp, 'cp')
            source.write_text('GNU coreutils fixture')
            alias = Path(tmp, 'gnucp')
            install.gnu_aliases({'gnu_coreutils': {'gnucp': str(alias)}})
            self.assertEqual(alias.resolve(), source)
            install.gnu_aliases({'gnu_coreutils': {'gnucp': str(alias)}})

    def test_checksum_parser_rejects_missing_ambiguous_and_malformed(self):
        sha = "a" * 64
        self.assertEqual(install.checksum(f"{sha} *file.tgz\n", "file.tgz"), sha)
        for text in ("bad file.tgz", f"{sha} other", f"{sha} file.tgz\n{sha} file.tgz"):
            with self.subTest(text=text), self.assertRaises(ValueError):
                install.checksum(text, "file.tgz")

    def test_download_verifies_bytes_not_filename(self):
        with tempfile.TemporaryDirectory() as tmp:
            source, target = Path(tmp, "source"), Path(tmp, "target")
            source.write_bytes(b"hello")
            expected = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
            self.assertEqual(install.digest(source), expected)
            install.download(source.as_uri(), target, expected)
            self.assertEqual(target.read_bytes(), b"hello")
            with self.assertRaisesRegex(ValueError, "mismatch"):
                install.download(source.as_uri(), target, "0" * 64)

    def test_host_unit_has_explicit_boat_profile_and_no_enabled_bridge(self):
        unit = (HERE / "motor-boat.service").read_text()
        self.assertIn("--boat-profile", unit)
        # The runner's CPU counts are set at start (sandbox_cpus feeds sized_runner_args), not in the unit.
        self.assertNotIn("--max-weight", unit)
        self.assertNotIn("--rustc-slots", unit)
        self.assertNotIn("@VCPUS@", unit)
        # CLOUD's broker installs /run/motor/cache on every create and resume;
        # the runner reads it only when its own switch is on.
        self.assertIn("--remote-cache true", unit)
        self.assertIn("--job-network veth", unit)
        self.assertIn("User=root", unit)
        self.assertIn('--tenant-vm --tenant-socket-dir /run/motor-tenant', unit)
        self.assertIn('--reserve-daemon-core false', unit)
        self.assertIn('--free-space-floor-bytes 34426847232', unit)
        self.assertIn('--free-space-eviction-bytes 42949672960', unit)
        self.assertIn('--return-chunked-max-bytes 134217728 --return-budget-bytes 2147483648', unit)
        self.assertIn('RuntimeDirectoryMode=0700', unit)
        self.assertIn('LimitNOFILE=65536:524288', unit)
        # systemd removes the quotes and expands no wildcard, so the runner gets a
        # bare *. The image is the same for every account and must name none.
        command = next(line for line in unit.splitlines() if line.startswith('ExecStart='))
        words = shlex.split(command)
        self.assertEqual(words.count('--fixed-path-repository'), 1)
        self.assertEqual(words[words.index('--fixed-path-repository') + 1], '*')
        self.assertNotIn('--account-subject', words)
        kept = start.sized_runner_args(start.boat_runner_args(words[2:]), 4)
        self.assertEqual(kept[kept.index('--fixed-path-repository') + 1], '*')
        self.assertNotIn("[Install]", (HERE / "motor-boat-bridge.service").read_text())
        self.assertEqual(self.pins["probe_port"], 19443)

    def test_target_directories_exist_before_installing_binaries_or_units(self):
        with patch.object(install, 'run') as run:
            install.target_directories()
        self.assertEqual(run.call_args.args[:8], ('install','-d','-o','root','-g','root','-m','0755'))
        self.assertTrue({'/usr/local/bin','/usr/local/libexec','/etc/systemd/system','/etc/ssh/sshd_config.d','/etc/motor','/etc/motor/tenant'} <= set(run.call_args.args[8:]))

    def test_jobs_memory_policy_is_installed_from_shared_runner_source(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(install, 'run'):
            systemd = Path(directory)
            install.install_units(systemd)
            source = install.ROOT / 'script/runner/units/system/motor-jobs.slice'
            self.assertEqual((systemd / 'motor-jobs.slice').read_bytes(), source.read_bytes())
            self.assertIn('script/runner/units/system/motor-jobs.slice', install.RUNNER_INPUTS)

    def test_absent_tool_home_is_created_root_owned_before_tools_install(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(install, 'run') as run:
            home = Path(tmp, 'ubuntu')
            self.assertEqual(install.tool_home(home), {'path': str(home), 'created': True})
        run.assert_called_once_with('install', '-d', '-o', 'root', '-g', 'root', '-m', '0755', str(home))
        main = (HERE / 'install.py').read_text().split('def main():', 1)[1]
        self.assertLess(main.index('tool_home()'), main.index('tools(manifest,'))

    def test_tool_home_owned_by_another_account_is_refused_with_its_identity(self):
        if os.geteuid() == 0:
            self.skipTest('needs a directory a non-root account owns')
        uid = os.getuid()
        with tempfile.TemporaryDirectory() as tmp, patch.object(install, 'run') as run:
            home, proc = Path(tmp, 'ubuntu'), Path(tmp, 'proc')
            home.mkdir(mode=0o755)
            for pid, owner in (('123', uid), ('456', uid + 1)):
                (proc / pid).mkdir(parents=True)
                (proc / pid / 'status').write_text(f'Name:\tfixture\nUid:\t{owner}\t{owner}\t{owner}\t{owner}\n')
            (proc / 'self').mkdir()
            with self.assertRaises(ValueError) as refused:
                install.tool_home(home, proc)
        run.assert_not_called()
        message = str(refused.exception)
        self.assertIn(f'is owned by uid {uid} (', message)
        try:
            self.assertIn(pwd.getpwuid(uid).pw_name + ':x:' + str(uid), message)
        except KeyError:
            self.assertIn('no passwd entry', message)
        self.assertIn('running processes: [123]', message)

    def test_tool_home_must_be_a_root_directory_without_group_or_other_write(self):
        for mode, expected in ((0o040755, None), (0o040775, 'mode 0775'), (0o040757, 'mode 0757'),
                               (0o120777, 'physical directory')):
            home = Mock()
            home.lstat.return_value = Mock(st_uid=0, st_mode=mode)
            home.__str__ = lambda _self: '/home/ubuntu'
            with self.subTest(mode=oct(mode)), patch.object(install, 'run') as run:
                if expected is None:
                    self.assertEqual(install.tool_home(home), {'path': '/home/ubuntu', 'created': False})
                else:
                    with self.assertRaisesRegex(ValueError, expected):
                        install.tool_home(home)
                run.assert_not_called()

    def test_archives_are_extracted_without_recorded_owners_under_a_fixed_umask(self):
        seen = []
        def record(*args, **_kwargs):
            seen.append((args, os.umask(0o022)))
        previous = os.umask(0o077)
        try:
            with patch.object(install, 'run', side_effect=record):
                install.extract('/srv/build/downloads/node.tar.xz', '/usr/local', '-J', '--strip-components=1')
            self.assertEqual(os.umask(previous), 0o077)
        finally:
            os.umask(previous)
        self.assertEqual(seen, [(('tar', '--no-same-owner', '--no-same-permissions', '-J', '--strip-components=1',
                                  '-xf', '/srv/build/downloads/node.tar.xz', '-C', '/usr/local'), 0o022)])

    def test_rendered_helper_install_normalizes_every_parent_and_fixed_binary(self):
        calls = []
        with patch.object(install, 'run', side_effect=lambda *args, **kwargs: calls.append(args)):
            install.install_permission_helper('/srv/build/candidate')
        directory = calls[0]
        self.assertEqual(directory[:8], ('install','-d','-o','root','-g','root','-m','0755'))
        self.assertTrue({'/','/usr','/usr/local','/usr/local/libexec'} <= set(directory[8:]))
        self.assertEqual(calls[-1], ('install','-o','root','-g','root','-m','0755','/srv/build/candidate','/usr/local/libexec/motor-runner-permissions'))

    def test_admission_endpoint_waits_for_identity_without_baking_it_into_image(self):
        unit = (HERE / 'motor-boat-host.service').read_text()
        watcher = (HERE / 'motor-boat-identity.service').read_text()
        self.assertIn('ConditionPathExists=/etc/motor/tenant/id', unit)
        self.assertIn('motor-boat-start.py --host-exec --sandbox /etc/motor/sandbox.json', unit)
        self.assertIn('motor-boat-start.py --watch-identity', watcher)
        self.assertIn('WantedBy=multi-user.target', watcher)
        # The inotify path unit is gone: on Boat it armed on the temporary FUSE
        # /etc used during the snapshot restore and missed the real file.
        self.assertFalse((HERE / 'motor-boat-host.path').exists())
        self.assertIn('motor-boat-host.path', install.RETIRED_UNITS)
        self.assertNotIn('motor-boat-host.path', install.UNITS)

    def test_fresh_state_image_is_sparse_and_matches_build_root_total(self):
        for root_bytes in (157154062336, 50 * 1024**3):
            with self.subTest(root_bytes=root_bytes), tempfile.TemporaryDirectory() as directory:
                image = Path(directory) / 'state.xfs'
                original_open = Path.open
                def open_image(path, *args, **kwargs):
                    self.assertEqual(str(path), '/var/lib/motor-boat.xfs')
                    return original_open(image, *args, **kwargs)
                with patch.object(install.Path, 'open', autospec=True, side_effect=open_image), \
                     patch.object(install.Path, 'exists', return_value=False), \
                     patch.object(install.Path, 'mkdir'), patch.object(install.Path, 'write_text'), \
                     patch.object(install, 'run') as run, patch.object(install, 'tempfile'), \
                     patch.object(install, 'fcntl'), patch.object(install.Path, 'read_bytes', return_value=b''), \
                     patch.object(install.os, 'statvfs', return_value=Mock(
                         f_blocks=root_bytes // 4096, f_frsize=4096, f_bavail=1)) as geometry:
                    install.state()
                geometry.assert_called_once_with('/')
                self.assertEqual(image.stat().st_size, root_bytes)
                self.assertEqual(image.stat().st_blocks, 0)
                self.assertEqual(run.call_args_list[0].args,
                                 ('mkfs.xfs', '-q', '-m', 'reflink=1', '/var/lib/motor-boat.xfs'))

    def test_existing_state_image_is_never_resized_or_reformatted(self):
        with patch.object(install.Path, 'exists', return_value=True), \
             patch.object(install.Path, 'open') as open_image, \
             patch.object(install.Path, 'mkdir'), patch.object(install.Path, 'write_text'), \
             patch.object(install, 'run') as run, patch.object(install, 'tempfile'), \
             patch.object(install, 'fcntl'), patch.object(install.Path, 'read_bytes', return_value=b''), \
             patch.object(install.os, 'statvfs') as geometry:
            install.state()
        open_image.assert_not_called()
        geometry.assert_not_called()
        self.assertNotIn('mkfs.xfs', [call.args[0] for call in run.call_args_list])

    def test_runner_mount_and_identity_watcher_wait_for_boat_restore(self):
        for name in ('motor-boat.service', 'motor-boat-host.service', 'motor-boat-identity.service'):
            text = (HERE / name).read_text()
            with self.subTest(unit=name):
                self.assertRegex(text, r'(?m)^Requires=.*\bmotor-boat-restored\.service\b')
                self.assertRegex(text, r'(?m)^After=.*\bmotor-boat-restored\.service\b')
        gate = (HERE / 'motor-boat-restored.service').read_text()
        self.assertIn('DefaultDependencies=no', gate)
        self.assertIn('RemainAfterExit=yes', gate)
        self.assertIn('motor-boat-start.py --wait-restored', gate)
        self.assertNotIn('[Install]', gate)
        writes = {}
        with patch.object(install, 'run'), patch.object(install.Path, 'mkdir'), \
             patch.object(install.Path, 'exists', return_value=True), \
             patch.object(install.Path, 'write_text', lambda path, text: writes.__setitem__(str(path), text)), \
             patch.object(install, 'tempfile'), patch.object(install, 'fcntl'), \
             patch.object(install.Path, 'read_bytes', return_value=b''):
            install.run.return_value = 'xfs'
            install.state()
        mount = writes['/etc/systemd/system/var-lib-motor\\x2dboat.mount']
        self.assertIn('Requires=motor-boat-restored.service', mount)
        self.assertIn('After=motor-boat-restored.service', mount)
        self.assertIn('Options=loop,noatime,prjquota\n', mount)
        self.assertNotIn(',discard', mount)
        for name in ('/etc/systemd/system/var-lib-motor\\x2dboat.mount', '/etc/systemd/system/Users.mount'):
            for directive in ('Requires', 'After'):
                values = next(line.split('=', 1)[1].split() for line in writes[name].splitlines() if line.startswith(directive + '='))
                self.assertNotIn('motor-boat-storage.service', values)
            self.assertIn('ConditionPathExists=!/run/motor-boat-storage.json', writes[name])
            self.assertNotIn('WantedBy=', writes[name])

    def test_storage_service_orders_all_storage_writers(self):
        for name in ('motor-boat.service', 'motor-boat-host.service'):
            unit = (HERE / name).read_text()
            for directive in ('Requires', 'After'):
                values = next(line.split('=', 1)[1].split() for line in unit.splitlines() if line.startswith(directive + '='))
                self.assertIn('motor-boat-storage.service', values)
                self.assertNotIn('Users.mount', values)
                self.assertNotIn(r'var-lib-motor\x2dboat.mount', values)
        storage = (HERE / 'motor-boat-storage.service').read_text()
        self.assertIn('DefaultDependencies=no', storage)
        self.assertIn('Requires=motor-boat-restored.service', storage)
        self.assertIn('After=motor-boat-restored.service', storage)
        self.assertIn('motor-boat-start.py --prepare-storage', storage)
        self.assertIn('motor-boat-storage.service', install.UNITS)

    def test_storage_rejects_boat_sysbind_even_when_mount_unit_would_be_active(self):
        root = '32 2 253:1 / / rw - ext4 /dev/vda1 rw\n'
        sysbind = root + '1200 32 253:1 /var/lib/motor-boat /var/lib/motor-boat rw - ext4 /dev/vda1 rw\n'
        for table in (root, sysbind):
            with self.subTest(table=table), self.assertRaisesRegex(RuntimeError, 'must be an XFS mount'):
                start.state_mount(start.mount_table(table))
        rows = start.mount_table('1200 32 7:0 / /var/lib/motor-boat rw - xfs /dev/loop0 rw\n')
        with patch.object(start.Path, 'stat', return_value=Mock(st_dev=1792)), \
             patch.object(start.Path, 'is_file', return_value=True), \
             patch.object(start.Path, 'read_text', return_value='/var/lib/wrong.xfs'), \
             patch.object(start.Path, 'samefile', return_value=False), \
             self.assertRaisesRegex(RuntimeError, 'not backed by'):
            start.state_mount(rows)

    def test_users_requires_exact_bind_not_just_any_xfs_mount(self):
        rows = start.mount_table('1 0 7:0 /elsewhere /Users rw - xfs /dev/loop0 rw\n')
        with patch.object(start.Path, 'samefile', return_value=False), self.assertRaisesRegex(RuntimeError, 'must bind'):
            start.users_mount(rows)

    def test_storage_rejects_stacked_targets_even_when_top_mount_is_correct(self):
        rows = start.mount_table('1 0 253:1 /var/lib/motor-boat /var/lib/motor-boat rw - ext4 /dev/vda1 rw\n'
                                 '2 1 7:0 / /var/lib/motor-boat rw - xfs /dev/loop0 rw\n')
        with self.assertRaisesRegex(RuntimeError, 'stacked mount targets'):
            start.state_mount(rows)
        users = start.mount_table('3 0 253:1 /Users /Users rw - ext4 /dev/vda1 rw\n'
                                  '4 3 7:0 /state/workspaces /Users rw - xfs /dev/loop0 rw\n')
        with patch.object(start.Path, 'samefile', return_value=True), self.assertRaisesRegex(RuntimeError, 'stacked mount targets'):
            start.users_mount(users)

    def test_storage_rejects_non_reflink_xfs_and_failed_clone(self):
        with patch.object(start, 'mounts', return_value=[]), patch.object(start, 'state_mount'), \
             patch.object(start, 'users_mount'), patch.object(start.subprocess, 'check_output', side_effect=['rw,prjquota', 'reflink=0']), \
             self.assertRaisesRegex(RuntimeError, 'reflink enabled'):
            start.check_storage()
        with tempfile.TemporaryDirectory() as tmp, patch.object(start, 'STATE', Path(tmp)), \
             patch.object(start, 'USERS', Path(tmp)), patch.object(start, 'mounts', return_value=[]), \
             patch.object(start, 'state_mount'), patch.object(start, 'users_mount'), \
             patch.object(start.subprocess, 'check_output', side_effect=['rw,prjquota', 'reflink=1']), \
             patch.object(start.fcntl, 'ioctl', side_effect=OSError(95, 'unsupported')), self.assertRaises(OSError):
             start.check_storage()

    def test_storage_requires_enforced_project_quota(self):
        with patch.object(start, 'mounts', return_value=[]), patch.object(start, 'state_mount'), \
             patch.object(start, 'users_mount'), patch.object(start.subprocess, 'check_output', return_value='rw,noquota'), \
             self.assertRaisesRegex(RuntimeError, 'requires enforced XFS project quotas'):
            start.check_storage()

    def test_trim_storage_invokes_bounded_fstrim_on_verified_mount(self):
        with self.storage_watch_paths(), patch.object(start, 'mounts', return_value=['verified']), \
             patch.object(start, 'state_mount') as mount, patch.object(start.subprocess, 'run') as run:
            start.trim_storage()
        mount.assert_called_once_with(['verified'])
        run.assert_called_once_with(['/usr/sbin/fstrim', '--verbose', str(start.STATE)], check=True, timeout=30)

    def test_trim_storage_refuses_changed_identity_or_mount(self):
        with self.storage_watch_paths(), patch.object(start, 'storage_identity', return_value=(1792, 128, 999)), \
             patch.object(start.subprocess, 'run') as run, self.assertRaisesRegex(RuntimeError, 'changed Boat storage'):
            start.trim_storage()
        run.assert_not_called()
        with self.storage_watch_paths(), patch.object(start, 'mounts', return_value=[]), \
             patch.object(start, 'state_mount', side_effect=RuntimeError('not XFS')), \
             patch.object(start.subprocess, 'run') as run, self.assertRaisesRegex(RuntimeError, 'not XFS'):
            start.trim_storage()
        run.assert_not_called()

    def test_trim_storage_propagates_failure_and_timeout(self):
        for error in (subprocess.CalledProcessError(1, 'fstrim'), subprocess.TimeoutExpired('fstrim', 30)):
            with self.subTest(error=error), self.storage_watch_paths(), patch.object(start, 'mounts', return_value=[]), \
                 patch.object(start, 'state_mount'), patch.object(start.subprocess, 'run', side_effect=error), \
                 self.assertRaises(type(error)):
                start.trim_storage()

    def test_prepare_storage_never_mounts_over_nonempty_views(self):
        with tempfile.TemporaryDirectory() as tmp:
            state, users = Path(tmp, 'state'), Path(tmp, 'Users')
            state.mkdir()
            users.mkdir()
            (users / 'job-stdin').touch()
            with patch.object(start, 'STATE', state), patch.object(start, 'USERS', users), \
                 patch.object(start.Path, 'read_text', return_value=''), \
                 patch.object(start, 'restore_pending', return_value=None), patch.object(start, 'mounts', return_value=[]), \
                 patch.object(start.subprocess, 'check_output', return_value='0'), \
                 patch.object(start, 'state_mount', side_effect=RuntimeError('ext4')), \
                 patch.object(start, 'users_mount', side_effect=RuntimeError('ext4')), patch.object(start.subprocess, 'run') as run:
                with self.assertRaisesRegex(RuntimeError, 'non-empty directory'):
                    start.prepare_storage()
                run.assert_not_called()
            self.assertTrue((users / 'job-stdin').exists())

    def test_only_files_older_than_the_image_are_moved_off_a_mount_point(self):
        with tempfile.TemporaryDirectory() as tmp:
            path, saved_at = Path(tmp, 'motor-boat'), Path(tmp, 'image-saved-at')
            aside = Path(tmp, 'motor-boat-build-residue-motor-boat')
            (path / 'state/jobs').mkdir(parents=True)
            (path / 'state/catalog.json').write_text('{}')
            for entry in (path / 'state/jobs', path / 'state/catalog.json', path / 'state'):
                os.utime(entry, ns=(1_000, 1_000))
            with patch.object(start, 'IMAGE_SAVED_AT', saved_at):
                start.set_aside_build_residue(path)
                self.assertTrue((path / 'state').exists(), 'an image without the mark')
                saved_at.write_text('1000\n')
                start.set_aside_build_residue(path)
                self.assertTrue((path / 'state').exists(), 'files as new as the image')
                saved_at.write_text('2000\n')
                (path / 'state/jobs/late').touch()
                os.utime(path / 'state/jobs/late', ns=(1_000, 1_000))
                start.set_aside_build_residue(path)
                self.assertTrue((path / 'state').exists(), 'an entry added after the image')
                os.utime(path / 'state/jobs', ns=(1_000, 1_000))
                start.set_aside_build_residue(path)
                self.assertEqual(list(path.iterdir()), [])
                self.assertEqual((aside / 'state/catalog.json').read_text(), '{}')
                start.set_aside_build_residue(path)
                self.assertEqual(list(path.iterdir()), [])

    def test_prepare_storage_uses_systemd_owners_and_records_readiness(self):
        with tempfile.TemporaryDirectory() as tmp:
            state, users, evidence = Path(tmp, 'state'), Path(tmp, 'Users'), Path(tmp, 'evidence')
            with patch.object(start, 'STATE', state), patch.object(start, 'USERS', users), \
                 patch.object(start.Path, 'read_text', return_value=''), \
                 patch.object(start, 'STORAGE_EVIDENCE', evidence), patch.object(start, 'restore_pending', return_value=None), \
                 patch.object(start, 'mounts', return_value=[]), \
                 patch.object(start, 'state_mount', side_effect=[RuntimeError('ext4'), ('state', 'xfs', 'loop')]), \
                 patch.object(start, 'users_mount', side_effect=RuntimeError('ext4')), \
                 patch.object(start, 'storage_identity', return_value=(1792, 128, 131)), \
                 patch.object(start.subprocess, 'check_output', return_value='0'), \
                 patch.object(start, 'check_storage', return_value={'reflink': True}), patch.object(start.subprocess, 'run') as run:
                start.prepare_storage()
            self.assertEqual([call.args[0] for call in run.call_args_list], [
                ['/usr/bin/systemctl', 'daemon-reload'],
                ['/usr/bin/systemctl', 'start', r'var-lib-motor\x2dboat.mount'],
                ['/usr/bin/systemctl', 'start', 'Users.mount'],
                ['/usr/bin/systemctl', 'is-active', '--quiet', r'var-lib-motor\x2dboat.mount', 'Users.mount']])
            self.assertGreater(json.loads(evidence.read_text())['verified_monotonic_ns'], 0)
            self.assertTrue((state / 'state/workspaces').is_dir())

    def test_storage_prepare_refuses_live_consumers_without_clearing_fence(self):
        with patch.object(start.Path, 'read_text', return_value=''), \
             patch.object(start, 'restore_pending', return_value=None), \
             patch.object(start.subprocess, 'check_output', return_value='123'), \
             patch.object(start.Path, 'unlink') as unlink, patch.object(start.subprocess, 'run') as run, \
             self.assertRaisesRegex(RuntimeError, 'refusing to change storage'):
            start.prepare_storage()
        unlink.assert_not_called()
        run.assert_not_called()

    def test_deferred_public_bind_cleanup_blocks_readiness_after_marker_removal(self):
        root = '32 2 253:1 / / rw - ext4 /dev/vda1 rw\n'
        public = '100 32 253:1 /Users /Users rw - ext4 /dev/vda1 rw\n'
        self.assertIn('not been retired', start.restore_pending(root + public, False))
        state = public.replace('/Users', '/var/lib/motor-boat')
        self.assertIn('not been retired', start.restore_pending(root + state, False))
        self.assertIsNone(start.restore_pending(root, False))
        now = [0]
        def pause(seconds):
            now[0] += seconds
        # Model marker removal at zero, deferred cleanup at three, then require
        # five uninterrupted seconds before storage can be established.
        def table():
            return root + (public if now[0] < 3 else '')
        with patch.object(start.Path, 'read_text', side_effect=table), \
             patch.object(start.RESTORE_ACTIVE.__class__, 'exists', return_value=False):
            start.wait_restored(clock=lambda: now[0], pause=pause)
        self.assertEqual(now[0], 3 + start.RESTORE_STABLE_S)

    def test_storage_identity_rejects_users_reverting_to_root_disk(self):
        root_device = Path('/').stat().st_dev
        state, users = Mock(), Mock()
        state.stat.return_value = Mock(st_dev=root_device + 1, st_ino=128)
        users.stat.return_value = Mock(st_dev=root_device, st_ino=131)
        with patch.object(start, 'STATE', state), patch.object(start, 'USERS', users), \
             self.assertRaisesRegex(RuntimeError, 'Boat storage view changed'):
            start.storage_identity()
        users.samefile.assert_not_called()

    def test_storage_identity_requires_same_workspace_directory_not_just_device(self):
        root_device = Path('/').stat().st_dev
        state, users = MagicMock(), Mock()
        state.stat.return_value = Mock(st_dev=root_device + 1, st_ino=128)
        users.stat.return_value = Mock(st_dev=root_device + 1, st_ino=131)
        users.samefile.return_value = False
        with patch.object(start, 'STATE', state), patch.object(start, 'USERS', users), \
             self.assertRaisesRegex(RuntimeError, 'Boat storage view changed'):
            start.storage_identity()
        users.samefile.assert_called_once_with(state / 'state/workspaces')

    @contextlib.contextmanager
    def storage_watch_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            evidence, marker, health, lock = (Path(tmp, name) for name in ('evidence', 'ready', 'health.json', 'lock'))
            evidence.write_text(json.dumps({'identity': [1792, 128, 131]}))
            marker.touch()
            with patch.object(start, 'STORAGE_EVIDENCE', evidence), patch.object(start, 'ENDPOINT_READY', marker), \
                 patch.object(start, 'STORAGE_HEALTH', health), patch.object(start, 'STORAGE_LOCK', lock), \
                 patch.object(start, 'storage_identity', return_value=(1792, 128, 131)), \
                 patch.object(start, 'notify_systemd'), \
                 patch.object(start.os, 'statvfs', return_value=Mock(f_bavail=64 << 30, f_frsize=1, f_favail=10000)):
                yield evidence, marker, health

    def test_cold_quota_shortage_withdraws_until_both_filesystems_recover(self):
        required = (32 << 30) + (64 << 20)
        available = {'root': required - 4096, 'xfs': 64 << 30}
        def stats(path):
            return Mock(f_bavail=available['root' if str(path) == '/' else 'xfs'], f_frsize=1, f_favail=10000)
        with self.storage_watch_paths() as (_, marker, health):
            polls = []
            def pause(_):
                polls.append(json.loads(health.read_text())['status'])
                self.assertFalse(marker.exists())
                if len(polls) == 1:
                    available['root'] = 64 << 30
                    available['xfs'] = required - 1
                elif len(polls) == 2:
                    available['xfs'] = required
                else:
                    raise InterruptedError('stop after recovery')
            with patch.object(start.os, 'statvfs', side_effect=stats), self.assertRaises(InterruptedError):
                start.watch_storage(pause=pause)
            self.assertEqual(polls, ['unhealthy', 'unhealthy', 'healthy'])

    def test_root_shortage_without_capacity_recovery_stays_withdrawn(self):
        with self.storage_watch_paths() as (_, marker, health):
            def stats(path):
                return Mock(f_bavail=(10 if str(path) == '/' else 60) << 30, f_frsize=1, f_favail=10000)
            polls = []
            def pause(_):
                polls.append(json.loads(health.read_text())['status'])
                self.assertFalse(marker.exists())
                if len(polls) == 3:
                    raise InterruptedError('no evictable capacity')
            with patch.object(start.os, 'statvfs', side_effect=stats), self.assertRaises(InterruptedError):
                start.watch_storage(pause=pause)
            self.assertEqual(polls, ['unhealthy'] * 3)

    def test_idle_25gb_workspace_reclamation_restores_watcher_health(self):
        with self.storage_watch_paths() as (_, marker, health):
            xfs_free = 33_494_822_912
            polls = []
            def stats(path):
                return Mock(f_bavail=(60 << 30) if str(path) == '/' else xfs_free,
                            f_frsize=1, f_favail=10000)
            def pause(_):
                nonlocal xfs_free
                polls.append(json.loads(health.read_text())['status'])
                self.assertFalse(marker.exists())
                if len(polls) == 1:
                    # Runner eviction and FITRIM recover the retained workspace;
                    # only the watcher may turn the new sample into healthy state.
                    xfs_free += 25_501_368_320
                else:
                    raise InterruptedError('observed healthy recovery')
            with patch.object(start.os, 'statvfs', side_effect=stats), self.assertRaises(InterruptedError):
                start.watch_storage(pause=pause)
            self.assertEqual(polls, ['unhealthy', 'healthy'])

    def test_capacity_sample_cannot_overwrite_a_newer_locked_withdrawal(self):
        with self.storage_watch_paths() as (_, marker, health):
            available = {'root': 64 << 30}
            locks = []
            @contextlib.contextmanager
            def ordered_lock():
                locks.append(True)
                if len(locks) == 2:
                    # A setup acquired the lock after an old healthy sample,
                    # withdrew readiness, and released it before publication.
                    available['root'] = (32 << 30) - 1
                    marker.unlink(missing_ok=True)
                    start.write_storage_health('unhealthy', reason='newer setup withdrawal')
                yield
            def stats(path):
                return Mock(f_bavail=available['root'] if str(path) == '/' else 64 << 30, f_frsize=1, f_favail=10000)
            def pause(_):
                self.assertFalse(marker.exists())
                self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy', 'stale healthy sample replaced the newer withdrawal')
                raise InterruptedError('publication observed')
            with patch.object(start, 'storage_lock', ordered_lock), patch.object(start.os, 'statvfs', side_effect=stats), self.assertRaises(InterruptedError):
                start.watch_storage(pause=pause)

    def test_healthy_publication_rechecks_capacity_under_a_nonrecursive_lock(self):
        with self.storage_watch_paths() as (_, marker, health):
            held = False
            samples = []
            @contextlib.contextmanager
            def lock():
                nonlocal held
                self.assertFalse(held, 'storage lock was acquired recursively')
                held = True
                try:
                    yield
                finally:
                    held = False
            def capacity():
                samples.append(held)
                return True
            def pause(_):
                self.assertEqual(samples, [False, True])
                self.assertEqual(json.loads(health.read_text())['status'], 'healthy')
                raise InterruptedError('publication checked')
            with patch.object(start, 'storage_lock', lock), patch.object(start, 'quota_capacity_ready', capacity), self.assertRaises(InterruptedError):
                start.watch_storage(pause=pause)

    def test_capacity_check_is_lock_free_and_samples_only_two_filesystems(self):
        stats = Mock(f_bavail=64 << 30, f_frsize=1)
        with patch.object(start, 'storage_lock', side_effect=AssertionError('caller already holds this lock')), patch.object(start.os, 'statvfs', return_value=stats) as probe:
            self.assertTrue(start.quota_capacity_ready())
        self.assertEqual(probe.call_args_list, [unittest.mock.call(start.STATE), unittest.mock.call('/')])

    def test_storage_withdrawal_records_root_capacity_and_inodes(self):
        with self.storage_watch_paths() as (_, marker, _):
            def stats(path):
                return Mock(f_bavail=123 if str(path) == '/' else 456, f_frsize=4096,
                            f_favail=789 if str(path) == '/' else 987)
            with patch.object(start.os, 'statvfs', side_effect=stats):
                start.withdraw_storage('cold_quota_capacity_below_floor')
            volumes = json.loads(marker.with_name('endpoint-withdrawal.json').read_text())['volumes']
            self.assertEqual(volumes['root'], {'volume': '/', 'free_bytes': 123 * 4096, 'free_inodes': 789})
            self.assertEqual(set(volumes), {'root', 'runner_state', 'workspace'})

    def test_storage_withdrawal_records_root_probe_failure(self):
        with self.storage_watch_paths() as (_, marker, _):
            def stats(path):
                if str(path) == '/':
                    raise OSError('root unavailable')
                return Mock(f_bavail=456, f_frsize=4096, f_favail=987)
            with patch.object(start.os, 'statvfs', side_effect=stats):
                start.withdraw_storage()
            root = json.loads(marker.with_name('endpoint-withdrawal.json').read_text())['volumes']['root']
            self.assertEqual(root, {'volume': '/', 'probe_error': 'root unavailable'})

    def test_storage_watch_starts_withdrawn_before_reading_evidence(self):
        with self.storage_watch_paths() as (_, marker, health):
            def read_evidence():
                self.assertFalse(marker.exists())
                self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')
                raise ValueError('bad evidence')
            with patch.object(start, 'STORAGE_EVIDENCE', Mock(read_text=read_evidence)), \
                 self.assertRaisesRegex(ValueError, 'bad evidence'):
                start.watch_storage()
            self.assertFalse(marker.exists())

    def test_storage_watch_starts_before_endpoint_runtime_directory_exists(self):
        with self.storage_watch_paths() as (_, old_marker, health):
            marker = old_marker.parent / 'motor' / 'endpoint-ready'
            self.assertFalse(marker.parent.exists())
            notifications = []
            def notify(message):
                notifications.append(message)
                self.assertFalse(marker.exists())
                self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')
            def pause(_):
                self.assertEqual(json.loads(health.read_text())['status'], 'healthy')
                self.assertFalse(marker.exists())
                raise InterruptedError('first healthy poll completed')
            with patch.object(start, 'ENDPOINT_READY', marker), self.assertRaisesRegex(InterruptedError, 'first healthy poll'):
                start.watch_storage(pause=pause, notify=notify)
            self.assertEqual(notifications, ['READY=1'])
            self.assertEqual(marker.parent.stat().st_mode & 0o777, 0o755)
            withdrawal = json.loads(marker.with_name('endpoint-withdrawal.json').read_text())
            self.assertEqual(withdrawal['rule'], 'storage_watch_failed: first healthy poll completed')
            self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')

    def test_storage_watch_withdraws_before_logging_even_when_logging_fails(self):
        with self.storage_watch_paths() as (_, marker, health):
            def pause(_):
                marker.touch()
            def log(*args, **kwargs):
                self.assertFalse(marker.exists())
                self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')
                raise BrokenPipeError('journal unavailable')
            with patch.object(start, 'storage_identity', side_effect=[(1792, 128, 131), RuntimeError('view lost')]), \
                 patch('builtins.print', side_effect=log), self.assertRaises(BrokenPipeError):
                start.watch_storage(pause=pause)
            self.assertFalse(marker.exists())

    def test_storage_watch_all_loop_exceptions_withdraw_and_escape(self):
        for source in ('evidence_json', 'evidence_missing', 'identity', 'pause', 'notify', 'health_write'):
            with self.subTest(source=source), self.storage_watch_paths() as (evidence, marker, health), contextlib.ExitStack() as stack:
                if source == 'evidence_json':
                    evidence.write_text('{')
                elif source == 'evidence_missing':
                    evidence.unlink()
                elif source == 'identity':
                    stack.enter_context(patch.object(start, 'storage_identity', side_effect=ValueError('stat failed')))
                elif source == 'notify':
                    stack.enter_context(patch.object(start, 'notify_systemd', side_effect=OSError('notify failed')))
                elif source == 'health_write':
                    original = start.write_storage_health
                    def write(status, identity=None, reason=None):
                        if status == 'healthy':
                            raise OSError('health write failed')
                        original(status, identity, reason)
                    stack.enter_context(patch.object(start, 'write_storage_health', side_effect=write))
                def pause(_):
                    marker.touch()
                    raise InterruptedError('pause failed')
                with self.assertRaises((OSError, ValueError)):
                    start.watch_storage(pause=pause)
                self.assertFalse(marker.exists())
                self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')

    def test_storage_watch_unlink_failure_is_fatal_and_cleanup_retries(self):
        with self.storage_watch_paths() as (_, marker, health):
            unlink, attempts = Path.unlink, []
            def remove(path, **kwargs):
                if path == marker:
                    attempts.append(path)
                    if len(attempts) == 1:
                        raise PermissionError('unlink failed')
                return unlink(path, **kwargs)
            with patch.object(Path, 'unlink', remove), self.assertRaises(PermissionError):
                start.watch_storage()
            self.assertGreaterEqual(len(attempts), 2)
            self.assertFalse(marker.exists())
            self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')

    def test_storage_watch_failed_revocation_write_cannot_leave_healthy_lease(self):
        with self.storage_watch_paths() as (_, marker, health):
            original, revocations = start.write_storage_health, []
            def write(status, identity=None, reason=None):
                if status == 'unhealthy':
                    revocations.append(status)
                    if len(revocations) > 1:
                        raise OSError('cannot write unhealthy state')
                original(status, identity, reason)
            def pause(_):
                self.assertEqual(json.loads(health.read_text())['status'], 'healthy')
                marker.touch()
                raise InterruptedError('stop watcher')
            with patch.object(start, 'write_storage_health', side_effect=write), self.assertRaises(InterruptedError):
                start.watch_storage(pause=pause)
            self.assertFalse(marker.exists())
            self.assertFalse(health.exists(), 'failed revocation must invalidate the old healthy lease')

    def test_storage_watch_heartbeats_only_after_completed_polls_and_never_publishes(self):
        with self.storage_watch_paths() as (_, marker, health):
            notifications, pauses = [], []
            def notify(message):
                notifications.append(message)
                self.assertFalse(marker.exists())
                status = 'unhealthy' if message == 'READY=1' else 'healthy'
                self.assertEqual(json.loads(health.read_text())['status'], status)
            def pause(seconds):
                pauses.append(seconds)
                self.assertFalse(marker.exists())
                state = json.loads(health.read_text())
                self.assertEqual(state['status'], 'healthy')
                self.assertEqual(state['identity'], [1792, 128, 131])
                self.assertGreater(state['expires_monotonic_ns'], start.time.monotonic_ns())
                self.assertLessEqual(state['expires_monotonic_ns'], start.time.monotonic_ns() + 5_000_000_000)
                self.assertEqual(health.stat().st_mode & 0o777, 0o600)
                if len(pauses) == 2:
                    raise InterruptedError('stop watcher')
            with self.assertRaises(InterruptedError):
                start.watch_storage(pause=pause, notify=notify)
            self.assertEqual(notifications, ['READY=1', 'WATCHDOG=1'])
            self.assertEqual(pauses, [1, 1])
            self.assertFalse(marker.exists())
            self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')

    def test_storage_watch_restart_requires_matching_identity_before_healthy(self):
        with self.storage_watch_paths() as (_, marker, health):
            for identity in ((1792, 128, 999), (1792, 128, 999)):
                marker.touch()
                with patch.object(start, 'storage_identity', return_value=identity), self.assertRaises(RuntimeError):
                    start.watch_storage()
                self.assertFalse(marker.exists())
                self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')
            def pause(_):
                self.assertEqual(json.loads(health.read_text())['status'], 'healthy')
                self.assertFalse(marker.exists())
                raise InterruptedError('stop recovered watcher')
            with self.assertRaises(InterruptedError):
                start.watch_storage(pause=pause)

    def test_storage_watch_clean_exit_in_poll_is_still_a_failure(self):
        with self.storage_watch_paths() as (_, marker, health):
            def pause(_):
                marker.touch()
                raise SystemExit(0)
            with self.assertRaisesRegex(RuntimeError, 'exited during a poll'):
                start.watch_storage(pause=pause)
            self.assertFalse(marker.exists())
            self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')

    def test_storage_watch_health_lease_expires_without_further_polls(self):
        with self.storage_watch_paths() as (_, marker, health), patch.object(start.time, 'monotonic_ns', return_value=100):
            start.write_storage_health('healthy', (1792, 128, 131))
            self.assertEqual(json.loads(health.read_text())['expires_monotonic_ns'], 5_000_000_100)
            start.withdraw_storage('storage_identity_changed')
            withdrawal = json.loads(marker.with_name('endpoint-withdrawal.json').read_text())
            self.assertEqual(withdrawal['rule'], 'storage_identity_changed')
            self.assertIn('runner_state', withdrawal['volumes'])
            self.assertIn('workspace', withdrawal['volumes'])
            self.assertEqual(json.loads(health.read_text())['expires_monotonic_ns'], 0)

    def test_storage_watch_unit_has_watchdog_cleanup_and_explicit_crash_limit(self):
        unit = (HERE / 'motor-boat-storage-watch.service').read_text()
        for setting in ('Type=notify', 'NotifyAccess=main', 'WatchdogSec=5', 'Restart=on-failure',
                        'RestartSec=1', 'StartLimitIntervalSec=60', 'StartLimitBurst=5',
                        'RuntimeDirectory=motor-boat-storage', 'RuntimeDirectoryMode=0700',
                        'RuntimeDirectoryPreserve=yes',
                        'ExecStopPost=/usr/bin/python3 /usr/local/libexec/motor-boat-start.py --withdraw-storage'):
            self.assertIn(setting, unit)

    def test_image_config_gates_the_endpoint_marker_writer_on_watcher_health(self):
        writes = {}
        with patch.object(install, 'target_directories'), patch.object(install, 'accounts'), \
             patch.object(install, 'install_units'), patch.object(install, 'state'), \
             patch.object(install, 'run', return_value='8') as run, patch.object(install.shutil, 'copy2') as copy, \
             patch.object(Path, 'mkdir'), patch.object(Path, 'unlink'), \
             patch.object(Path, 'read_text', return_value='Include /etc/ssh/sshd_config.d/*.conf\n'), \
             patch.object(Path, 'write_text', lambda path, text: writes.__setitem__(str(path), text)):
            install.configure(self.pins, 'revision')
        copy.assert_called_once_with(install.ROOT / 'script/runner/sysctl/60-motor-inotify.conf', '/etc/sysctl.d/60-motor-inotify.conf')
        run.assert_any_call('sysctl', '-p', '/etc/sysctl.d/60-motor-inotify.conf')
        config = json.loads(writes['/etc/motor/sandbox.json'])
        self.assertEqual(config['ready_marker'], str(start.ENDPOINT_READY))
        self.assertEqual(config['storage_health'], {'state_file': str(start.STORAGE_HEALTH),
            'lock_file': str(start.STORAGE_LOCK), 'identity_paths': [str(start.STATE), str(start.USERS)]})
        # The endpoint's readiness floor is the runner's admission floor on the
        # runner's state disk, the one the unit passes the runner.
        unit = (HERE / 'motor-boat.service').read_text()
        self.assertIn(f"--free-space-floor-bytes {config['disk_floor']['floor_bytes']} ", unit)
        self.assertIn(f"--state-root {config['disk_floor']['path']} ", unit)

    def test_storage_watch_notify_uses_systemd_datagram_socket(self):
        with tempfile.TemporaryDirectory() as tmp, start.socket.socket(start.socket.AF_UNIX, start.socket.SOCK_DGRAM) as receiver:
            address = str(Path(tmp, 'notify'))
            receiver.bind(address)
            receiver.settimeout(1)
            with patch.dict(start.os.environ, {'NOTIFY_SOCKET': address}):
                start.notify_systemd('WATCHDOG=1')
            self.assertEqual(receiver.recv(128), b'WATCHDOG=1')

    def test_storage_withdraw_entry_point_only_revokes(self):
        with self.storage_watch_paths() as (_, marker, health), \
             patch.object(sys, 'argv', ['start', '--withdraw-storage']):
            start.main()
            self.assertFalse(marker.exists())
            self.assertEqual(json.loads(health.read_text())['status'], 'unhealthy')

    def test_runner_refuses_unmounted_storage_before_spawning(self):
        with patch.object(sys, 'argv', ['start', 'serve']), \
             patch.object(start, 'check_storage', side_effect=RuntimeError('wrong storage')), \
             patch.object(start.subprocess, 'Popen') as spawn, self.assertRaisesRegex(RuntimeError, 'wrong storage'):
            start.main()
        spawn.assert_not_called()

    def test_host_refuses_unmounted_storage_before_exec(self):
        with patch.object(sys, 'argv', ['start', '--host-exec']), \
             patch.object(start, 'check_storage', side_effect=RuntimeError('wrong storage')), \
             patch.object(start.os, 'execv') as execute, self.assertRaisesRegex(RuntimeError, 'wrong storage'):
            start.main()
        execute.assert_not_called()

    def test_endpoint_unit_publishes_marker_directory_and_keeps_restarting(self):
        unit = (HERE / 'motor-boat-host.service').read_text()
        self.assertIn('RuntimeDirectory=motor', unit)
        self.assertIn('RuntimeDirectoryMode=0755', unit)
        self.assertIn('StartLimitIntervalSec=0', unit)
        self.assertIn('/run/motor/endpoint-revision', unit)

    def test_restore_gate_waits_for_boat_marker_and_fuse_system_paths(self):
        live = ('442 32 253:1 /etc /var/lib/ascii-lazy/sysbind/etc rw - ext4 /dev/vda1 rw\n'
                '32 2 253:1 / / rw,relatime shared:1 - ext4 /dev/vda1 rw\n'
                '1897 32 0:52 / /etc rw,relatime shared:1791 - fuse ascii-lazyfs-sys rw,user_id=0\n')
        reason = start.restore_pending(live, False)
        self.assertIn('/etc is still served by ascii-lazyfs-sys (fuse)', reason)
        # After the restore Boat mounts the real directory on top and retires
        # the FUSE view elsewhere; the later entry on /etc wins.
        done = live.replace(' /etc rw,relatime shared:1791', ' /var/lib/ascii-lazy/retired/etc rw,relatime shared:1791') + \
            '1224 32 253:1 /etc /etc rw,relatime - ext4 /dev/vda1 rw\n'
        self.assertIsNone(start.restore_pending(done, False))
        self.assertIn('restore marker', start.restore_pending(done, True))
        stacked = done + '1999 1224 0:90 / /etc rw - fuse ascii-lazyfs-sys rw\n'
        self.assertIsNotNone(start.restore_pending(stacked, False))
        escaped = start.mount_table('5 1 0:1 / /var/lib/motor\\040boat rw - ext4 /dev/vda1 rw\n')
        self.assertEqual(escaped[0][0], '/var/lib/motor boat')
        self.assertIsNone(start.serving_mount('/etcetera', start.mount_table('1224 32 253:1 /etc /etc rw - fuse x rw\n')))

    def test_restore_gate_reports_then_gives_up_after_its_deadline(self):
        now = [0.0]
        def pause(seconds):
            now[0] += seconds
        output = io.StringIO()
        with patch.object(start.Path, 'read_text', return_value='1 0 0:52 / /usr rw - fuse lazy rw\n'), \
             patch.object(start, 'RESTORE_ACTIVE', Mock(exists=Mock(return_value=False))), \
             contextlib.redirect_stdout(output), self.assertRaisesRegex(RuntimeError, 'did not finish'):
            start.wait_restored(clock=lambda: now[0], pause=pause)
        self.assertEqual(output.getvalue().count('waiting for Boat'), 1)
        self.assertGreaterEqual(now[0], start.RESTORE_DEADLINE_S)

    def test_identity_watcher_starts_endpoint_once_for_either_write_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            identity = Path(tmp, 'id')
            starts = []
            # Already present when the watcher starts: no wait at all.
            identity.write_text('bx_23456789')
            start.watch_identity(lambda: starts.append('start'), lambda: start.identity_present(identity),
                                 pause=lambda _: self.fail('waited for an existing file'))
            self.assertEqual(starts, ['start'])
            identity.unlink()
            # Appears later, by rename into the directory: polled until present.
            polls = []
            def pause(_):
                polls.append(1)
                if len(polls) == 3:
                    staged = Path(tmp, '.staged')
                    staged.write_text('bx_23456789')
                    staged.rename(identity)
            start.watch_identity(lambda: starts.append('start'), lambda: start.identity_present(identity), pause=pause)
            self.assertEqual((starts, len(polls)), (['start', 'start'], 3))
            # A directory or dangling link at the path is not an identity file.
            identity.unlink()
            identity.symlink_to(Path(tmp, 'missing'))
            self.assertFalse(start.identity_present(identity))

    def test_provider_config_and_profiles_are_redacted_then_removed(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            config = home / '.config/ascii/boat/config.json'
            config.parent.mkdir(parents=True)
            config.write_text(json.dumps({'apiKey':'canary-never-print', 'url':'metadata', 'nested':{'token':None}}))
            profile = home / '.bashrc'
            profile.write_text('export ASCII_TOKEN="canary-never-print"\nexport BOAT_CURRENT_ID_FILE=/neutral/path\nexport BOAT_FUTURE="canary-never-print"\nexport PATH=/kept\n')
            result = credentials.sanitize([str(home)], [profile])
            self.assertEqual(result['config_before'][0]['key_names'], ['apiKey','nested','nested.token','url'])
            self.assertEqual(result['config_before'][0]['nonempty_credential_field_names'], ['apiKey'])
            self.assertNotIn('canary-never-print', json.dumps(result))
            self.assertFalse(config.exists())
            self.assertEqual(profile.read_text(), ':\n:\n:\nexport PATH=/kept\n')
            self.assertEqual(credentials.clean_environment({'ASCII_TOKEN':'secret','BOAT_UNKNOWN':'secret','PATH':'kept'}), {'PATH':'kept'})

    def test_bootstrap_and_host_exec_clear_every_provider_prefix(self):
        class ExecObserved(Exception):
            pass
        with tempfile.TemporaryDirectory() as tmp:
            source, sized = Path(tmp, 'sandbox.json'), Path(tmp, 'run-sandbox.json')
            source.write_text(json.dumps({'vcpu_ceiling': 8, 'job_socket': '/run/motor-tenant/jobs.sock'}))
            def execv(program, args):
                self.assertEqual(program, '/usr/local/bin/motor-host')
                self.assertEqual(args, [program, '--sandbox', str(sized)])
                self.assertEqual(dict(start.os.environ), {'PATH':'kept'})
                raise ExecObserved()
            with patch.dict(start.os.environ, {'ASCII_TOKEN':'secret','BOAT_FUTURE':'secret','BOAT_ID':'id','PATH':'kept'}, clear=True), \
                 patch.object(start, 'check_storage'), patch.object(start, 'SIZED_SANDBOX', sized), \
                 patch.object(start, 'sandbox_cpus', return_value=4), \
                 patch.object(sys, 'argv', ['start','--host-exec','--sandbox',str(source)]), patch.object(start.os, 'execv', execv):
                with self.assertRaises(ExecObserved):
                    start.main()
            self.assertEqual(json.loads(sized.read_text()), {'vcpu_ceiling': 4, 'job_socket': '/run/motor-tenant/jobs.sock'})

    def test_runner_and_endpoint_cpu_counts_follow_the_running_sandbox(self):
        # An image built on an 8-vCPU large and cloned onto a 4-vCPU default must
        # admit 4, whatever count an older unit file still carries.
        self.assertEqual(start.sized_runner_args(['serve', '--max-weight', '8', '--rustc-slots', '8', '--job-network', 'veth'], 4),
                         ['serve', '--job-network', 'veth', '--max-weight', '4', '--rustc-slots', '4'])
        self.assertEqual(start.sized_runner_args(['serve'], 2), ['serve', '--max-weight', '2', '--rustc-slots', '2'])

    def test_remote_cache_switch_is_always_passed_once_and_not_duplicated(self):
        # The runner ignores provisioning unless its switch is on, so every Boat
        # start must carry --remote-cache true exactly once, whatever an older
        # unit file still says.
        self.assertEqual(start.boat_runner_args(['serve', '--job-network', 'veth']),
                         ['serve', '--job-network', 'veth', '--remote-cache', 'true'])
        self.assertEqual(start.boat_runner_args(['serve', '--remote-cache', 'false', '--job-network', 'veth']),
                         ['serve', '--job-network', 'veth', '--remote-cache', 'true'])
        unit = (HERE / 'motor-boat.service').read_text()
        self.assertEqual(unit.count('--remote-cache'), 1)
        with tempfile.TemporaryDirectory() as tmp:
            source, sized = Path(tmp, 'sandbox.json'), Path(tmp, 'sized.json')
            source.write_text(json.dumps({'vcpu_ceiling': 8, 'ready_marker': '/run/motor/endpoint-ready'}))
            self.assertEqual(start.sized_host_args(['--sandbox', str(source)], 4, sized), ['--sandbox', str(sized)])
            self.assertEqual(json.loads(sized.read_text()), {'vcpu_ceiling': 4, 'ready_marker': '/run/motor/endpoint-ready'})
            self.assertEqual(sized.stat().st_mode & 0o777, 0o600)
            self.assertEqual(json.loads(source.read_text())['vcpu_ceiling'], 8)

    def test_runner_is_started_with_the_measured_cpu_count(self):
        launched = []
        class Stop(Exception):
            pass
        def popen(argv):
            launched.append(argv)
            raise Stop()
        with patch.object(sys, 'argv', ['start', 'serve', '--boat-profile',
                                      '--return-chunked-max-bytes', '134217728',
                                      '--return-budget-bytes', '2147483648']), patch.object(start, 'check_storage'), \
             patch.object(start.Path, 'read_text', return_value=json.dumps({'mem_available_bytes': 8 << 30})), \
             patch.object(start, 'sandbox_cpus', return_value=4), patch.object(start.subprocess, 'Popen', popen), \
             self.assertRaises(Stop):
            start.main()
        # Capacity, cache and returned-file arguments must survive the wrapper;
        # their relative order is not a contract.
        self.assertEqual(launched[0][:3], ['/usr/local/bin/motor-runner', 'serve', '--boat-profile'])
        self.assertEqual(launched[0][launched[0].index('--max-weight') + 1], '4')
        self.assertEqual(launched[0][launched[0].index('--rustc-slots') + 1], '4')
        self.assertEqual(launched[0][launched[0].index('--return-chunked-max-bytes') + 1], '134217728')
        self.assertEqual(launched[0][launched[0].index('--return-budget-bytes') + 1], '2147483648')
        self.assertIn('--remote-cache', launched[0])
        self.assertEqual(launched[0][launched[0].index('--remote-cache') + 1], 'true')

    def test_network_preflight_uses_absolute_admin_paths_and_never_applies_rules(self):
        calls = []
        def run(*args, **kwargs):
            calls.append(args)
            return Mock(stdout='[{"dev":"eth0"}]' if args[0] == network.IP else '')
        template = install.ROOT / 'script/runner/motor-net.nft'
        with patch.object(network, 'run', run), patch.object(network.subprocess, 'run', return_value=Mock(returncode=1)), \
             patch.object(network.Path, 'is_file', return_value=True), \
             patch.object(sys, 'argv', ['network','--check','--template',str(template)]):
            network.main()
        self.assertTrue(all(call[0].startswith('/usr/sbin/') for call in calls))
        self.assertIn((network.NFT, '--check', '-f', '-'), calls)
        self.assertTrue(any(call[:2] == (network.UFW, '--dry-run') for call in calls))
        self.assertFalse(any('-w' in call for call in calls))
        self.assertFalse(any(call[:2] == (network.NFT, '-f') for call in calls))

    def test_failed_existing_table_reload_clears_boat_readiness_before_any_setup(self):
        clear, publish = Mock(), Mock()
        def run(*args, **kwargs):
            clear.assert_called_once()
            if args[:2] == (network.NFT, '--check'):
                raise RuntimeError('existing-table reload failed')
            return Mock(stdout='[{"dev":"eth0"}]')
        template = install.ROOT / 'script/runner/motor-net.nft'
        with patch.object(network.runpy, 'run_path', return_value={'invalidate': clear, 'publish': publish}), \
                patch.object(network, 'run', run), patch.object(network.subprocess, 'run', return_value=Mock(returncode=0)), \
                patch.object(network.Path, 'is_file', return_value=True), \
                patch.object(sys, 'argv', ['network', '--template', str(template)]):
            with self.assertRaisesRegex(RuntimeError, 'reload failed'):
                network.main()
        publish.assert_not_called()

    def test_unit_preflight_collects_all_statuses_and_journals_before_stopping(self):
        failure = install.subprocess.CalledProcessError(1, 'systemctl start')
        with patch.object(install, 'run', side_effect=failure), patch.object(install.subprocess, 'run') as collect:
            with self.assertRaises(install.subprocess.CalledProcessError):
                install.service_preflight()
        calls = [call.args[0] for call in collect.call_args_list]
        for unit in ('motor-boat-restored.service','motor-boat-storage.service',r'var-lib-motor\x2dboat.mount','Users.mount','motor-boat.service','motor-boat-host.service','motor-boat-identity.service','motor-boat-bridge.service'):
            self.assertIn(['/usr/bin/systemctl','status','--no-pager','-l',unit], calls)
            self.assertIn(['/usr/bin/journalctl','-u',unit,'-b','--no-pager','-n','200'], calls)
        self.assertEqual(calls[-1], ['/usr/bin/systemctl','stop','motor-boat.service'])

    def test_memory_budget_subtracts_measured_idle_and_margin(self):
        self.assertEqual(start.budget(16*(1<<30), 1<<30), 15569256448)
        self.assertEqual(start.budget(16*(1<<30)+123, 1<<30), 15569256448)
        with self.assertRaises(ValueError):
            start.budget(1<<30, 1<<29)

    def test_jobs_slice_takes_the_measured_budget_at_runtime(self):
        # The installed slice's generic percentages would clamp a Boat job below its
        # measured budget (live: 14.25 GB slice against a 14.64 GB budget).
        with patch.object(start.subprocess, 'run') as run:
            start.size_jobs_slice(14638120960)
        run.assert_called_once_with(
            ['/usr/bin/systemctl', 'set-property', '--runtime', 'motor-jobs.slice',
             'MemoryMax=14638120960', f'MemoryHigh={14638120960 - start.MARGIN}'], check=True)
        # The runner refuses a slice whose MemoryHigh is not below MemoryMax
        # (systemd.rs job_memory_budget), so the two must differ.
        self.assertLess(14638120960 - start.MARGIN, 14638120960)
        with self.assertRaises(ValueError):
            start.size_jobs_slice(start.MARGIN)

    def test_start_sizes_the_slice_before_the_runner_is_executed(self):
        source = Path(start.__file__).read_text()
        main = source[source.index("Path('/var/lib/motor-boat/budget.json')"):]
        self.assertLess(main.index('size_jobs_slice(limit)'), main.index('os.execv('))

    def test_apt_index_failure_is_fatal_and_transient_retry_is_bounded(self):
        failed = Mock(returncode=100, stdout="", stderr="503 Service Unavailable")
        with patch.object(install.subprocess, 'run', return_value=failed) as run:
            pauses = []
            with self.assertRaisesRegex(RuntimeError, "refusing package installation"):
                install.apt_update(pause=pauses.append)
            self.assertEqual(run.call_count, 3)
            self.assertEqual(pauses, [1, 2])
            self.assertIn('APT::Update::Error-Mode=any', run.call_args.args[0])
        failed.stderr = 'signature verification failed'
        with patch.object(install.subprocess, 'run', return_value=failed) as run:
            with self.assertRaises(RuntimeError):
                install.apt_update(pause=lambda _: None)
            self.assertEqual(run.call_count, 1)

    def test_archive_preflight_retries_official_indexes_only(self):
        calls = []
        def fetch(url, timeout):
            calls.append(url)
            if 'security.ubuntu.com' in url:
                raise install.urllib.error.HTTPError(url, 503, 'unavailable', {}, None)
            response = Mock(status=200)
            response.read.return_value = b'-----BEGIN PGP SIGNED MESSAGE-----\n'
            response.__enter__ = Mock(return_value=response)
            response.__exit__ = Mock(return_value=False)
            return response
        evidence = install.archive_preflight(self.pins, fetch=fetch, pause=lambda _: None)
        self.assertEqual(evidence[0]['attempts'][0]['status'], 200)
        self.assertEqual(len(evidence[2]['attempts']), 3)
        self.assertEqual(evidence[2]['attempts'][-1]['status'], 503)
        self.assertTrue(all(url.startswith(('https://archive.ubuntu.com/', 'https://security.ubuntu.com/')) for url in calls))

    def test_unsigned_or_third_party_sources_and_missing_release_dates_refuse(self):
        self.assertIn('Dir::Etc::sourcelist=/dev/null', install.APT_OPTIONS)
        self.assertIn('Dir::Etc::sourceparts=/etc/apt/motor-boat.sources.d', install.APT_OPTIONS)
        self.assertIn('Acquire::AllowInsecureRepositories=false', install.APT_OPTIONS)
        self.assertIn('APT::Get::AllowUnauthenticated=false', install.APT_OPTIONS)
        with self.assertRaises(ValueError):
            install.validate(dict(self.pins, ubuntu_archive='https://untrusted.invalid/ubuntu'))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for suite in ('noble', 'noble-updates', 'noble-security'):
                (root / (suite + '_InRelease')).write_text('-----BEGIN PGP SIGNED MESSAGE-----\nDate: Wed, 01 Jan 2025 12:00:00 UTC\n')
            manifest = install.release_manifest(root)
            self.assertEqual(len(manifest), 3)
            self.assertEqual(manifest['noble_InRelease']['date'], 'Wed, 01 Jan 2025 12:00:00 UTC')
            (root / 'noble_InRelease').write_text('Date: Wed, 01 Jan 2025 12:00:00 UTC\n')
            with self.assertRaises(ValueError):
                install.release_manifest(root)


class AptInstallTests(unittest.TestCase):
    def test_held_installed_packages_are_skipped_and_recorded(self):
        def execute(*args, **kwargs):
            if args == ('apt-mark', 'showhold'):
                self.assertTrue(kwargs['capture'])
                return 'openssh-server\nsystemd'
            if args == ('dpkg-query', '-W', '-f=${db:Status-Status}\t${Version}', 'openssh-server'):
                self.assertTrue(kwargs['capture'])
                return 'installed\t1:9.6p1-3ubuntu13.8'
            if args[:2] == ('apt-get', 'install'):
                return ''
            self.fail(f'unexpected command: {args}')
        with patch.object(install, 'run', side_effect=execute) as run:
            record = install.apt_install(['python3', 'openssh-server', 'git'])
        self.assertEqual(record, {'openssh-server': '1:9.6p1-3ubuntu13.8'})
        self.assertEqual(run.call_args.args[-2:], ('python3', 'git'))
        self.assertNotIn('openssh-server', run.call_args.args)
        self.assertEqual(run.call_args.args[:2], ('apt-get', 'install'))

    def test_held_missing_package_fails_before_install(self):
        missing = install.subprocess.CalledProcessError(1, 'dpkg-query')
        for status in (missing, 'config-files\t1:9.6p1', 'unpacked\t1:9.6p1', 'not-installed\t', 'installed\t'):
            def execute(*args, **kwargs):
                if args == ('apt-mark', 'showhold'):
                    return 'openssh-server'
                if args[:2] == ('dpkg-query', '-W'):
                    if isinstance(status, Exception):
                        raise status
                    return status
                self.fail(f'package installation must not run: {args}')
            with self.subTest(status=status), patch.object(install, 'run', side_effect=execute):
                with self.assertRaisesRegex(RuntimeError, 'required held package openssh-server is not installed'):
                    install.apt_install(['python3', 'openssh-server'])

    def test_unheld_packages_keep_normal_install_arguments(self):
        with patch.object(install, 'run', return_value='') as run:
            self.assertEqual(install.apt_install(['python3', 'git']), {})
        self.assertEqual(run.call_count, 2)
        self.assertEqual(run.call_args_list[0].args, ('apt-mark', 'showhold'))
        self.assertEqual(run.call_args.args,
                         ('apt-get', 'install', *install.APT_OPTIONS, '-y', '--no-install-recommends', 'python3', 'git'))

    def test_all_held_packages_need_no_install(self):
        with patch.object(install, 'run', side_effect=['python3', 'installed\t3.12.3']) as run:
            self.assertEqual(install.apt_install(['python3']), {'python3': '3.12.3'})
        self.assertEqual(run.call_count, 2)
        self.assertFalse(any(call.args[:2] == ('apt-get', 'install') for call in run.call_args_list))

    def test_recipe_never_overrides_or_removes_holds(self):
        source = (HERE / 'install.py').read_text()
        self.assertNotIn('--allow-change-held-packages', source)
        self.assertNotIn('unhold', source)

    def install_image(self, **options):
        """Run the recipe's main() with every host change replaced by a record,
        and return the inventory it wrote, its commands and the build commits."""
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            for directory in ('etc/apt', 'srv/build', 'var/lib/motor-boat'):
                (root / directory).mkdir(parents=True)
            (root / 'etc/os-release').write_text('VERSION_ID="24.04"\n')
            (root / 'srv/build/boat-provider-audit.json').write_text('{}')
            args = Mock(revision='abc', apt_preflight_only=False, cargo_seed_manifest=Path('seed.json'),
                        cargo_seed_archive=Path('seed.tar'), cargo_seed_sha256='a' * 64,
                        acknowledge_tenant_one_private_cache=True,
                        **{'git_seed_manifest': None, 'git_seed_sha256': None, 'git_seed_bundles': None, **options})
            stack.enter_context(patch.object(install.argparse.ArgumentParser, 'parse_args', return_value=args))
            stack.enter_context(patch.object(install.os, 'geteuid', return_value=0))
            stack.enter_context(patch.object(install.os, 'chdir'))
            stack.enter_context(patch.dict(install.os.environ))
            stack.enter_context(patch.object(install, 'Path', side_effect=lambda path: root / str(path).lstrip('/')))
            for name, value in (('BUILD', root / 'srv/build'), ('STATE', root / 'var/lib/motor-boat'),
                                ('APT_LISTS', root / 'var/lib/apt/lists/motor-boat')):
                stack.enter_context(patch.object(install, name, value))
            for name in ('validate', 'apt_update', 'target_directories', 'accounts', 'tools', 'configure',
                         'service_preflight', 'install_permission_helper'):
                stack.enter_context(patch.object(install, name))
            for name in ('release_manifest', 'boat_base_layout', 'tool_home'):
                stack.enter_context(patch.object(install, name, return_value={}))
            stack.enter_context(patch.object(install, 'digest', return_value='a' * 64))
            stack.enter_context(patch.object(install.parity.seed, 'verified_manifest', return_value={}))
            stack.enter_context(patch.object(install.parity.seed, 'install', return_value={}))
            stack.enter_context(patch.object(install.parity, 'check', return_value={'passed': True}))
            stack.enter_context(patch.object(install.root_paths, 'require', return_value={}))
            build_commits = []
            def execute(*command, **kwargs):
                if command[:3] == ('git', '-C', str(install.ROOT)):
                    return 'abc' if command[3] == 'rev-parse' else ''
                if command[:2] == ('cargo', 'build'):
                    build_commits.append(install.os.environ.get('MOTOR_BUILD_COMMIT'))
                if command[:2] == ('systemctl', 'show'):
                    return '255.4'
                if command == ('systemd-analyze', 'cat-config', 'systemd/journald.conf'):
                    return '[Journal]\nMaxRetentionSec=14day\n'
                if command == ('apt-mark', 'showhold'):
                    return 'openssh-server'
                if command == ('dpkg-query', '-W', '-f=${db:Status-Status}\t${Version}', 'openssh-server'):
                    return 'installed\t1:9.6p1-3ubuntu13.8'
                if 'seed-git' in command:
                    return json.dumps({'entries': 3, 'repositories': 1, 'dependencies': 2, 'bytes': 9, 'seconds': 0.5})
                return ''
            run = stack.enter_context(patch.object(install, 'run', side_effect=execute))
            with contextlib.redirect_stdout(io.StringIO()):
                install.main()
            inventory = json.loads((root / 'var/lib/motor-boat/inventory.json').read_text())
        return inventory, run, build_commits

    def test_a_git_seed_is_installed_after_the_preflight_and_recorded_without_paths(self):
        inventory, run, _ = self.install_image()
        self.assertNotIn('git_seed', inventory)
        self.assertFalse([call for call in run.call_args_list if 'seed-git' in call.args])
        seed = {'git_seed_manifest': Path('/in/git-seed.json'), 'git_seed_sha256': 'a' * 64,
                'git_seed_bundles': Path('/in/git-seed')}
        inventory, run, _ = self.install_image(**seed)
        self.assertEqual(inventory['git_seed'], {'manifest_sha256': 'a' * 64, 'entries': 3, 'repositories': 1,
                                                 'dependencies': 2, 'bytes': 9, 'seconds': 0.5})
        command = next(call.args for call in run.call_args_list if 'seed-git' in call.args)
        self.assertEqual(command[:4], ('env', 'HOME=/home/ubuntu', '/usr/local/bin/motor-runner', 'seed-git'))
        # The same state root and instance as the runner this image starts.
        unit = (HERE / 'motor-boat.service').read_text()
        self.assertIn('--instance boat --state-root /var/lib/motor-boat/state ', unit)
        self.assertEqual(command[command.index('--instance') + 1], 'boat')
        self.assertTrue(command[command.index('--state-root') + 1].endswith('/var/lib/motor-boat/state'))
        with self.assertRaisesRegex(ValueError, 'Git seed manifest SHA-256 mismatch'):
            self.install_image(**dict(seed, git_seed_sha256='b' * 64))
        with contextlib.redirect_stderr(io.StringIO()) as errors, self.assertRaises(SystemExit):
            self.install_image(**dict(seed, git_seed_bundles=None))
        self.assertIn('a Git seed requires', errors.getvalue())
        main = (HERE / 'install.py').read_text().split('def main():', 1)[1]
        self.assertLess(main.index('service_preflight()'), main.index('install_git_seed('))
        self.assertLess(main.index('install_git_seed('), main.index('root_paths.require('))

    def test_image_inventory_records_held_packages(self):
        manifest = json.loads(install.PARITY_PATH.read_text())
        inventory, run, build_commits = self.install_image()
        self.assertEqual(inventory['apt_held_packages'], {'openssh-server': '1:9.6p1-3ubuntu13.8'})
        self.assertEqual(build_commits, ['abc'])
        command = next(call.args for call in run.call_args_list if call.args[:2] == ('apt-get', 'install'))
        self.assertNotIn('openssh-server', command)
        self.assertIn('musl-tools', command)
        self.assertIn('cmake', command)
        self.assertIn('gdb', command)
        self.assertIn('elfutils', command)
        self.assertIn('libasound2-dev', command)
        self.assertIn('pkg-config', command)
        self.assertIn('zip', command)
        self.assertIn('gnome-keyring', command)
        self.assertIn('python3-pil', command)
        self.assertIn('python3-venv', command)
        for package in manifest['apt_packages']['required'] + manifest['apt_packages']['by_role']['boat']:
            if package != 'openssh-server':
                self.assertIn(package, command)
        pil_probe = ('python3', '-c', 'from PIL import Image, ImageChops')
        self.assertIn(pil_probe, [call.args for call in run.call_args_list])
        run.assert_any_call('pkg-config', '--exists', 'alsa', capture=True)
        run.assert_any_call('test', '-f', '/usr/include/alsa/asoundlib.h', capture=True)
        run.assert_any_call('zip', '-v', capture=True)
        run.assert_any_call('gnome-keyring-daemon', '--version', capture=True)


class JournalRetentionTests(unittest.TestCase):
    """journald reads drop-ins from all its configuration directories sorted
    together by file name, and the file sorted last sets a single-value option.
    Boat's base image ships a drop-in setting MaxRetentionSec=7day, so the
    installer must name the file that wins and refuse a later override."""

    BASE = "# /etc/systemd/journald.conf\n[Journal]\n#MaxRetentionSec=0\n\n"

    def test_a_later_drop_in_overrides_and_is_named(self):
        config = (self.BASE + "# /etc/systemd/journald.conf.d/60-motor-retention.conf\n[Journal]\n"
                  "MaxRetentionSec=14day\n\n# /usr/lib/systemd/journald.conf.d/boat.conf\n[Journal]\nMaxRetentionSec=7day\n")
        self.assertEqual(install.effective_journal_retention(config),
                         ("7day", "/usr/lib/systemd/journald.conf.d/boat.conf"))
        with patch.object(install, "run", side_effect=lambda *c, **k: config if c[:1] == ("systemd-analyze",) else ""):
            with self.assertRaisesRegex(ValueError, "observed '7day' set by /usr/lib/systemd/journald.conf.d/boat.conf"):
                install.install_journal_retention()

    def test_the_motor_drop_in_sorts_after_base_image_drop_ins(self):
        name = Path(install.JOURNAL_RETENTION_DROP_IN).name
        for base in ("boat.conf", "99-boat.conf", "60-motor-retention.conf", "syslog.conf"):
            self.assertGreater(name, base)
        config = (self.BASE + "# /usr/lib/systemd/journald.conf.d/boat.conf\n[Journal]\nMaxRetentionSec=7day\n\n"
                  f"# {install.JOURNAL_RETENTION_DROP_IN}\n[Journal]\nMaxRetentionSec=14day\n")
        with patch.object(install, "run", side_effect=lambda *c, **k: config if c[:1] == ("systemd-analyze",) else "") as run:
            install.install_journal_retention()
        self.assertIn(install.JOURNAL_RETENTION_DROP_IN, run.call_args_list[0].args)


class PnpmInstallTests(unittest.TestCase):
    """pnpm is installed from its pinned registry release by the shared npm
    global tree installer, not by `npm install --global`: npm creates the tree
    with the caller's umask and marks the launcher executable with chmod,
    neither of which a root-owned, archive-extracted install promises."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.build = Path(temp.name)
        (self.build / "downloads").mkdir()
        patch.object(install, "BUILD", self.build).start()
        self.addCleanup(patch.stopall)

    def manifest(self):
        return json.loads(install.PARITY_PATH.read_text())

    def test_pnpm_is_installed_from_its_pinned_release_not_by_npm(self):
        manifest = self.manifest()
        source = manifest["tools"]["pnpm"]["source"]
        # The real digest runs on the downloaded bytes: the pin is npm's base64
        # integrity, digest() is hex, and a mocked digest hid that mismatch.
        source["sha512"] = base64.b64encode(hashlib.sha512(b"release").digest()).decode()
        tarball = "https://registry.npmjs.org/pnpm/-/pnpm-11.1.2.tgz"
        with patch.object(install.urllib.request, "urlretrieve",
                          side_effect=lambda url, path: Path(path).write_bytes(b"release")) as retrieve, \
             patch.object(install.urllib.request, "urlopen",
                          return_value=io.BytesIO(json.dumps({"dist": {
                              "integrity": "sha512-" + source["sha512"], "tarball": tarball}}).encode())) as metadata, \
             patch.object(install, "run") as run:
            install.install_pnpm(manifest)
        # The registry's per-version metadata path; name@version 404s there.
        self.assertEqual(metadata.call_args.args[0], "https://registry.npmjs.org/pnpm/11.1.2")
        commands = [call.args for call in run.call_args_list]
        self.assertFalse([args for args in commands if args[:2] == ("npm", "install")])
        installer = commands[-1]
        self.assertIn(str(install.ROOT / "script/runner/install-npm-tool.py"), installer)
        option = {installer[index]: installer[index + 1] for index in range(len(installer) - 1)}
        # Under /usr/local with npm's global layout, and pinned by the exact
        # registry integrity the manifest records.
        self.assertEqual(option["--prefix"], "/usr/local")
        self.assertEqual(option["--name"], "pnpm")
        self.assertEqual(option["--sha512"], hashlib.sha512(b"release").hexdigest())
        self.assertEqual(option["--url"], tarball)
        self.assertEqual(retrieve.call_args.args[0], tarball)
        self.assertEqual(retrieve.call_args.args[1], self.build / "downloads/pnpm.tgz")

    def test_a_release_that_differs_from_the_pin_is_refused(self):
        manifest = self.manifest()
        source = manifest["tools"]["pnpm"]["source"]
        with patch.object(install.urllib.request, "urlretrieve",
                          side_effect=lambda url, path: Path(path).write_bytes(b"release")), \
             patch.object(install.urllib.request, "urlopen",
                          return_value=io.BytesIO(json.dumps({"dist": {
                              "integrity": "sha512-" + "A" * 86 + "==",
                              "tarball": "https://registry.npmjs.org/pnpm/-/pnpm-11.1.2.tgz"}}).encode())), \
             patch.object(install, "run") as run:
            with self.assertRaisesRegex(ValueError, "integrity differs from the manifest pin"):
                install.install_pnpm(manifest)
        self.assertEqual(run.call_args_list, [])
        with patch.object(install.urllib.request, "urlretrieve",
                          side_effect=lambda url, path: Path(path).write_bytes(b"release")), \
             patch.object(install, "digest", return_value="0" * 128), \
             patch.object(install.urllib.request, "urlopen",
                          return_value=io.BytesIO(json.dumps({"dist": {
                              "integrity": "sha512-" + source["sha512"], "tarball": "x"}}).encode())), \
             patch.object(install, "run") as run:
            with self.assertRaisesRegex(ValueError, "pnpm integrity mismatch"):
                install.install_pnpm(manifest)
        self.assertEqual(run.call_args_list, [])

    def test_the_installer_is_a_pinned_recipe_input(self):
        # The recipe runs script/runner/install-npm-tool.py from the source
        # checkout, so its own content must be pinned like the other installers.
        self.assertIn("script/runner/install-npm-tool.py", install.RUNNER_INPUTS)
        for pins in (json.loads((HERE / "pins.json").read_text()),
                     json.loads((install.ROOT / "script/tenant-image/versions.txt").read_text())):
            self.assertIn("script/runner/install-npm-tool.py", pins["runner_inputs_sha256"])


class BoatBaseLayoutTests(unittest.TestCase):
    """Boat's base image ships /usr/local owned by its sandbox account, with
    the provider's Go, rustup, Cargo and Ruby installs inside Ubuntu's skeleton
    directories. The fixture reproduces that layout; ownership is simulated
    through a table that Path.lstat reports and the injected chown updates, so
    the tests need not run as root and every re-own call is observable."""
    # A stand-in for Boat's uid 1000; any non-root uid shows the same.
    PROVIDER = install.BOAT_BASE_UID
    SKELETON = ("usr/local", "usr/local/bin", "usr/local/etc", "usr/local/games", "usr/local/include",
                "usr/local/lib", "usr/local/sbin", "usr/local/share", "usr/local/share/man", "usr/local/src",
                "usr/local/share/ca-certificates")
    # Every entry at or beneath these belongs to the provider unless ROOT_INSIDE names it.
    PROVIDER_TREES = ("usr/local/go", "usr/local/rustup", "usr/local/cargo", "usr/local/include/ruby-4.0.0",
                      "usr/local/lib/ruby", "usr/local/share/doc/ruby", "opt/provider")
    PROVIDER_ENTRIES = ("usr/local/man", "usr/local/bin/go", "usr/local/bin/cargo", "usr/local/bin/ruby",
                        "usr/local/lib/libruby.so.4.0", "usr/local/lib/provider-opt",
                        "usr/local/share/ca-certificates/provider.crt")
    # A root-owned file inside a provider tree goes with the tree.
    ROOT_INSIDE = ("usr/local/include/ruby-4.0.0/ruby/config.h",)
    # What the layout step removes, grouped as the inventory records it.
    REMOVED = {
        "/usr/local/bin/cargo": 1, "/usr/local/bin/go": 1, "/usr/local/bin/ruby": 1,
        "/usr/local/cargo": 3, "/usr/local/go": 5,
        "/usr/local/include/ruby-4.0.0": 5,
        "/usr/local/lib/libruby.so.4.0": 1, "/usr/local/lib/provider-opt": 1, "/usr/local/lib/ruby": 7,
        "/usr/local/rustup": 5,
        "/usr/local/share/ca-certificates": 1, "/usr/local/share/doc": 2,
    }

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.image = Path(os.path.realpath(temp.name), "image")
        directories = ("usr/local/go/bin", "usr/local/go/src", "usr/local/rustup/toolchains/stable/bin",
                       "usr/local/cargo/bin", "usr/local/include/ruby-4.0.0/ruby",
                       "usr/local/lib/ruby/4.0.0/x86_64-linux", "usr/local/share/doc/ruby", "opt/provider",
                       # Ours, root-owned, already present before the step.
                       "usr/bin", "usr/local/lib/git/2.53.0/bin", "home/ubuntu/.bun/bin", "home/ubuntu/.rustup",
                       "srv/build/cargo-home/bin")
        for relative in self.SKELETON + directories:
            (self.image / relative).mkdir(parents=True, exist_ok=True)
        for relative in ("usr/local/go/bin/go", "usr/local/go/src/main.go", "usr/local/cargo/bin/cargo",
                         "usr/local/rustup/toolchains/stable/bin/rustc", "usr/local/include/ruby-4.0.0/ruby.h",
                         "usr/local/include/ruby-4.0.0/ruby/version.h", "usr/local/include/ruby-4.0.0/ruby/config.h",
                         "usr/local/lib/ruby/4.0.0/set.rb", "usr/local/lib/ruby/4.0.0/x86_64-linux/rbconfig.rb",
                         "usr/local/lib/ruby/4.0.0/ruby", "usr/local/lib/ruby/4.0.0/gem",
                         "usr/local/lib/libruby.so.4.0", "usr/local/share/ca-certificates/provider.crt",
                         "usr/local/share/doc/ruby/README", "opt/provider/tool",
                         "usr/local/bin/motor-runner", "usr/local/lib/git/2.53.0/bin/git", "usr/bin/python3"):
            (self.image / relative).write_text("#!/bin/sh\n")
            (self.image / relative).chmod(0o755)
        (self.image / "usr/local/man").symlink_to("share/man")
        (self.image / "usr/local/bin/git").symlink_to("../lib/git/2.53.0/bin/git")
        # Provider command links into its trees, absolute and relative.
        (self.image / "usr/local/bin/go").symlink_to("/usr/local/go/bin/go")
        (self.image / "usr/local/bin/cargo").symlink_to("../cargo/bin/cargo")
        (self.image / "usr/local/bin/ruby").symlink_to("../lib/ruby/4.0.0/ruby")
        # Root-owned links into provider trees, in and outside /usr/local.
        (self.image / "usr/local/bin/gem").symlink_to("../lib/ruby/4.0.0/gem")
        (self.image / "usr/bin/go").symlink_to("/usr/local/go/bin/go")
        # Links out of /usr/local to a provider directory elsewhere: the
        # provider's own link is removed as a link, root's stays, and neither
        # leads the walk to opt/provider.
        (self.image / "usr/local/lib/provider-opt").symlink_to("../../../opt/provider")
        (self.image / "usr/local/share/opt-view").symlink_to("../../../opt/provider")
        (self.image / "bin").symlink_to("usr/bin")
        # Boat's /usr/local/share is also group-writable in this fixture.
        (self.image / "usr/local/share").chmod(0o775)
        self.owners = {}
        for path in self.entries():
            relative = str(path.relative_to(self.image))
            provider = (relative in self.SKELETON + self.PROVIDER_ENTRIES or any(
                relative == tree or relative.startswith(tree + "/") for tree in self.PROVIDER_TREES))
            self.owners[path] = (self.PROVIDER, self.PROVIDER) if provider and relative not in self.ROOT_INSIDE else (0, 0)
        self.chowned = []

    def entries(self):
        """Every path in the fixture, without following symlinks."""
        for directory, directories, files in os.walk(self.image):
            for name in ["", *directories, *files]:
                yield Path(directory, name) if name else Path(directory)

    def snapshot(self):
        return {path: path.lstat().st_mode for path in self.entries()}

    @staticmethod
    def inode(path):
        """The key lstat and lchown act on: every directory above the last
        component resolved, the last component itself not, so a path reached
        through a symlinked directory reports the owner of what it reaches."""
        path = Path(path)
        return Path(os.path.realpath(path.parent), path.name)

    def chown(self, path, uid, gid):
        self.chowned.append(Path(path))
        self.owners[self.inode(path)] = (uid, gid)

    def simulated(self):
        real = Path.lstat

        def lstat(path):
            metadata = real(path)
            uid, gid = self.owners.get(self.inode(path), (0, 0))
            return Mock(st_uid=uid, st_gid=gid, st_mode=metadata.st_mode)

        return patch.object(Path, "lstat", lstat)

    def check(self):
        # The report keeps only the first few offenders, in directory walk
        # order, which differs between filesystems; ask for all of them so a
        # named offender is found wherever the walk meets it.
        with self.simulated():
            return install.root_paths.check(install.root_paths.BOAT_ROOTS, self.image, 0,
                                            limit=None)

    def apply(self, **options):
        with self.simulated():
            return install.boat_base_layout(self.image, chown=self.chown, **options)

    def test_build_refuses_before_the_layout_step_and_passes_after_it(self):
        before = self.check()
        self.assertGreater(before["offender_count"], 0)
        for offender in ("usr/local/go", "usr/local/include/ruby-4.0.0", "usr/local/bin/ruby"):
            self.assertIn(f"{self.image}/{offender}: uid={self.PROVIDER} gid={self.PROVIDER}", before["offenders"])
        with self.simulated(), self.assertRaisesRegex(ValueError, "root executes from are not owned by uid 0"):
            install.root_paths.require(install.root_paths.BOAT_ROOTS, self.image, 0)
        report = self.apply()
        after = self.check()
        self.assertEqual((after["offender_count"], after["offenders"]), (0, []))
        with self.simulated():
            install.root_paths.require(install.root_paths.BOAT_ROOTS, self.image, 0)
        self.assertEqual(report["removed"], self.REMOVED)
        self.assertEqual(report["removed_entries"], sum(self.REMOVED.values()))
        for tree in self.PROVIDER_TREES[:-1] + self.PROVIDER_ENTRIES[1:]:
            self.assertFalse(os.path.lexists(self.image / tree), tree)
        self.assertFalse(os.path.lexists(self.image / self.ROOT_INSIDE[0]))
        # Root's links into removed entries go too; the provider's own links
        # were removed as entries and are not listed twice.
        self.assertEqual([(row["path"], row["uid"]) for row in report["unlinked"]],
                         [("/usr/local/bin/gem", 0), ("/usr/bin/go", 0)])
        # Our own installs beside the provider's survive untouched.
        for kept in ("usr/local/bin/motor-runner", "usr/local/bin/git", "usr/local/lib/git/2.53.0/bin/git",
                     "usr/local/share/doc", "usr/local/man", "usr/bin/python3"):
            self.assertTrue(os.path.lexists(self.image / kept), kept)
        self.assertEqual(stat.S_IMODE((self.image / "usr/local/share").lstat().st_mode), 0o755)

    def test_only_the_skeleton_is_re_owned(self):
        report = self.apply()
        named = {self.image / name.lstrip("/") for name in install.BOAT_BASE_USR_LOCAL["skeleton"]}
        self.assertTrue(set(self.chowned) <= named)
        self.assertEqual(len(self.chowned), len(set(self.chowned)))
        present = {path for path in named if os.path.lexists(path)}
        self.assertEqual(set(self.chowned), present)
        self.assertEqual({self.image / row["path"].lstrip("/") for row in report["reowned"]}, present)
        self.assertEqual(sorted(report["absent"]), ["/usr/local/lib/python3.12", "/usr/local/lib/python3.12/dist-packages"])

    def test_provider_entries_go_at_any_depth_while_unsafe_root_entries_still_fail_the_check(self):
        # The layout step removes what the sandbox account owns, wherever it is
        # under /usr/local. This root-owned directory is not a skeleton path,
        # so the step leaves its group-write bit set and the root-owned path
        # check must still report it by name.
        deep = self.image / "usr/local/lib/git/2.53.0/bin/provider-extra"
        deep.write_text("")
        self.owners[deep] = (self.PROVIDER, self.PROVIDER)
        writable = self.image / "usr/local/share/root-writable"
        writable.mkdir()
        writable.chmod(0o777)
        report = self.apply()
        self.assertFalse(os.path.lexists(deep))
        self.assertEqual(report["removed"]["/usr/local/lib/git"], 1)
        self.assertNotIn(writable, self.chowned)
        self.assertEqual(self.check()["offenders"], [f"{writable}: mode=0777 (group or other may write)"])

    def test_the_walk_never_follows_symlinks(self):
        self.apply()
        # Both links lead to a provider directory outside /usr/local; the
        # provider's link is removed as a link and root's stays, while the
        # directory they point at, and the provider file in it, are untouched.
        self.assertFalse(os.path.lexists(self.image / "usr/local/lib/provider-opt"))
        self.assertTrue((self.image / "usr/local/share/opt-view").is_symlink())
        self.assertTrue((self.image / "opt/provider/tool").is_file())

    def test_an_unexpected_owner_refuses_before_anything_changes(self):
        cases = (("usr/local/lib", "refusing to re-own /usr/local/lib: owned by uid 4321", 4321),
                 ("usr/local/lib/ruby/4.0.0/set.rb", "refusing to remove /usr/local/lib/ruby/4.0.0/set.rb: "
                  "owned by uid 1001", 1001),
                 ("usr/local/lib/git/2.53.0/bin/git", "refusing to leave in place "
                  "/usr/local/lib/git/2.53.0/bin/git: owned by uid 1001", 1001))
        for relative, message, uid in cases:
            with self.subTest(relative):
                before = self.snapshot()
                saved = self.owners[self.image / relative]
                self.owners[self.image / relative] = (uid, uid)
                with self.assertRaisesRegex(ValueError, message):
                    self.apply()
                self.assertEqual(self.chowned, [])
                self.assertEqual(self.snapshot(), before)
                self.owners[self.image / relative] = saved

    def test_a_removal_that_would_take_the_running_recipe_refuses_first(self):
        # As if the recipe ran on the provider's interpreter, whose standard
        # library sits in a tree the step would remove.
        stdlib = self.image / "usr/local/lib/ruby/4.0.0"
        before = self.snapshot()
        with self.assertRaisesRegex(ValueError, f"{stdlib} is among them and this recipe runs from it"):
            self.apply(protected={stdlib})
        self.assertEqual((self.chowned, self.snapshot()), ([], before))
        running = install.running_paths()
        self.assertIn(Path(os.path.realpath(sys.executable)), running)
        self.assertIn(install.ROOT, running)

    def test_reapplying_changes_nothing(self):
        self.apply()
        self.chowned.clear()
        again = self.apply()
        self.assertEqual((again["removed"], again["removed_entries"], again["unlinked"], again["reowned"],
                          self.chowned), ({}, 0, [], [], []))

    def test_prepared_cleanup_leaves_older_image_without_go_ready_for_fresh_install(self):
        self.apply()
        self.chowned.clear()
        paths = ('usr/local/go', 'usr/local/bin/go', 'usr/local/bin/gofmt')
        self.assertFalse(any(os.path.lexists(self.image / path) for path in paths))
        self.assertEqual(0, self.apply(preserve_go=True)['removed_entries'])
        self.assertFalse(any(os.path.lexists(self.image / path) for path in paths))
        self.assertEqual([], self.chowned)

    def test_prepared_cleanup_refuses_to_mutate_the_go_tree_or_aliases(self):
        self.apply()
        self.chowned.clear()
        go = self.image / 'usr/local/go'
        go.mkdir()
        file = go / 'damaged'
        file.write_text('leave the existing tree intact')
        alias = self.image / 'usr/local/bin/go'
        alias.symlink_to('/usr/local/go/bin/go')
        for path in (go, file, alias, self.image / 'usr/local/bin', self.image / 'usr/local'):
            with self.subTest(path=path):
                before = self.snapshot()
                self.owners[path] = (self.PROVIDER, self.PROVIDER)
                message = 'refusing to alter a prepared Go installation during provider cleanup'
                with self.assertRaisesRegex(ValueError, message):
                    self.apply(preserve_go=True)
                self.assertEqual(before, self.snapshot())
                self.assertEqual([], self.chowned)
                self.owners[path] = (0, 0)
        self.assertEqual('leave the existing tree intact', file.read_text())
        self.assertEqual('/usr/local/go/bin/go', os.readlink(alias))

    def test_prepared_cleanup_does_not_unlink_a_go_alias_to_a_removed_provider_tree(self):
        self.apply()
        self.chowned.clear()
        provider = self.image / 'usr/local/rustup'
        provider.mkdir()
        self.owners[provider] = (self.PROVIDER, self.PROVIDER)
        alias = self.image / 'usr/local/bin/gofmt'
        alias.symlink_to('../rustup/unexpected')
        before = self.snapshot()
        with self.assertRaisesRegex(ValueError, 'prepared Go installation during provider cleanup: /usr/local/bin/gofmt'):
            self.apply(preserve_go=True)
        self.assertEqual(before, self.snapshot())
        self.assertEqual([], self.chowned)
        self.assertEqual('../rustup/unexpected', os.readlink(alias))

    def test_the_recipe_settles_the_layout_before_installing_and_checks_after(self):
        main = inspect.getsource(install.main)
        step = main.index("boat_base_layout(")
        self.assertLess(main.index("target_directories()"), step)
        for later in ("tool_home()", "tools(manifest,", "service_preflight()",
                      "root_paths.require(root_paths.BOAT_ROOTS)"):
            self.assertLess(step, main.index(later), later)
        self.assertIn("boat_base_layout=base_layout", main)


if __name__ == "__main__":
    unittest.main()
