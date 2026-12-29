import ast
import importlib.util
import contextlib
import copy
import ctypes
import errno
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tarfile
from types import SimpleNamespace
import unittest
from xml.etree import ElementTree
import zipfile
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("toolchain_parity", Path(__file__).with_name("toolchain-parity.py"))
if spec is None or spec.loader is None:
    raise ImportError("cannot load toolchain parity checker")
parity = importlib.util.module_from_spec(spec)
spec.loader.exec_module(parity)


class ModulePageTests(unittest.TestCase):
    """The page for customers names the tools that a build finds."""

    @classmethod
    def setUpClass(cls):
        repository = parity.HERE.parents[1]
        page = (repository / 'docs/module/motor.md').read_text(encoding='utf-8')
        section = page.split('### Tools that a build finds\n', 1)[1].split('\n### ', 1)[0]
        cls.linux, others = section.split('\nOn Windows: ', 1)
        cls.windows, cls.macos = others.split(' On macOS: ', 1)
        cls.lines = dict(re.findall(r'^- \*\*(.+?):\*\* (.+)$', cls.linux, re.MULTILINE))
        cls.linux_list = json.loads((parity.HERE / 'toolchain.json').read_text(encoding='utf-8'))
        cls.macos_list = json.loads(
            (repository / 'script/macos-runner/toolchain.json').read_text(encoding='utf-8'))

    @staticmethod
    def versions(toolchains):
        """The numbered toolchains, by version."""
        named = {name.split('-', 1)[0]: toolchain for name, toolchain in toolchains.items()}
        return {name: toolchain for name, toolchain in named.items() if name[0].isdigit()}

    def rust(self):
        return {**self.linux_list['rust_toolchains'], **self.linux_list['image_only_rust_toolchains']}

    def test_rust_versions_are_exactly_the_installed_ones(self):
        line = self.lines['Rust']
        installed = self.versions(self.rust())
        self.assertEqual(set(installed), set(re.findall(r'1\.\d+\.\d+', line)))
        default = self.linux_list['rust_default'].split('-', 1)[0]
        self.assertIn(f'{default}, which is the default', line)
        stable = self.rust()['stable-x86_64-unknown-linux-gnu']
        self.assertIn(f"`stable`, which is {stable['rustc'].split()[1]}.", line)
        # The page's own example has to work.
        self.assertIn(f'channel = "{default}"', self.macos)

    def test_versions_without_clippy_and_rustfmt_are_named(self):
        without = []
        for name, toolchain in self.rust().items():
            tools = {component.split('-', 1)[0] for component in toolchain['components']}
            self.assertEqual('clippy' in tools, 'rustfmt' in tools, name)
            if 'clippy' not in tools:
                version = name.split('-', 1)[0]
                without.append(version if version[0].isdigit() else f'`{version}`')
        self.assertIn(f"{' and '.join(sorted(without))} have no Clippy and no rustfmt",
                      self.lines['Rust'])

    def test_macos_has_the_same_rust_versions(self):
        self.assertTrue(self.macos.startswith('the same Rust versions as on Linux.'))
        self.assertEqual(set(self.versions(self.rust())),
                         set(self.versions(self.macos_list['rust_toolchains'])))
        self.assertEqual(self.linux_list['rust_default'].split('-', 1)[0],
                         self.macos_list['rust_default'].split('-', 1)[0])

    def test_go_version_matches_the_job_images(self):
        version = self.linux_list['windows_tools']['go']['version']
        self.assertEqual(self.linux_list['tools']['go']['version'],
                         f'go version go{version} linux/amd64')
        self.assertIn(version, self.lines['Go'])
        self.assertIn(f'Go {version}', self.windows)
        if 'go' in self.macos_list['tools']:
            self.assertEqual(self.macos_list['tools']['go']['version'],
                             f'go version go{version} darwin/arm64')
            self.assertIn(f'Go {version}', self.macos)
        else:
            self.assertIn('does not include Go', self.macos)

    def test_tool_versions_are_the_installed_ones(self):
        tools = self.linux_list['tools']
        crates = {crate['crate']: crate['version'] for crate in self.linux_list['cargo_installs']
                  if 'version' in crate}
        android = tools['android-sdk']['packages']
        packages = dict(name.split(';', 1) for name in android if ';' in name)
        for line, words in {
            'Rust': [f"cargo-nextest {crates['cargo-nextest']}",
                     f"wasm-bindgen {crates['wasm-bindgen-cli']}",
                     f"worker-build {crates['worker-build']}"],
            'JavaScript': [f"Node.js {tools['node']['version'].removeprefix('v')}",
                           f"npm {tools['npm']['version']}", f"pnpm {tools['pnpm']['version']}",
                           f"Bun {tools['bun']['version']}"],
            'Android': [f"platform {packages['platforms'].removeprefix('android-')} ",
                        f"build tools {packages['build-tools']}", f"NDK {packages['ndk']}"],
        }.items():
            for word in words:
                self.assertIn(word, self.lines[line])

    def test_named_packages_are_installed(self):
        packages = self.linux_list['apt_packages']
        both = set(packages['required']) | (
            set(packages['by_role']['tenant']) & set(packages['by_role']['boat']))
        for line in ('Libraries with headers', 'Others'):
            named = set(re.findall(r'`([^`]+)`', self.lines[line]))
            self.assertTrue(named)
            self.assertEqual(set(), named - both)
        for package in ('build-essential', 'clang', 'lld', 'cmake', 'gdb', 'pkg-config',
                        'musl-tools', 'gcc-mingw-w64-x86-64', 'python3'):
            self.assertIn(package, both)
        self.assertIn('openjdk-21-jdk-headless', packages['by_role']['tenant'])
        self.assertNotIn('openjdk-21-jdk-headless', packages['by_role']['boat'])


class ParityBundleTests(unittest.TestCase):
    def test_declared_files_load_without_the_repository(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in parity.PARITY_FILES:
                shutil.copy2(parity.HERE / name, root / name)
            result = subprocess.run([sys.executable, '-I', str(root / 'toolchain-parity.py'), '--help'],
                                    cwd=root, text=True, capture_output=True)
            self.assertEqual(0, result.returncode, result.stderr)
            self.assertIn('--capture', result.stdout)

    def test_declared_files_cover_sibling_imports(self):
        imported = set()
        original = importlib.util.spec_from_file_location

        def record(name, location, *args, **kwargs):
            path = Path(location).resolve()
            if path.parent == parity.HERE:
                imported.add(path.name)
            return original(name, location, *args, **kwargs)

        with patch.object(importlib.util, 'spec_from_file_location', side_effect=record):
            spec = importlib.util.spec_from_file_location('isolated_parity', parity.HERE / 'toolchain-parity.py')
            assert spec is not None and spec.loader is not None
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
        # The AST scan finds literal sibling imports even in uncalled functions
        # and ordinary imports that do not use spec_from_file_location.
        for name in module.PARITY_FILES:
            if not name.endswith('.py'):
                continue
            for node in ast.walk(ast.parse((parity.HERE / name).read_text())):
                if isinstance(node, ast.Constant) and isinstance(node.value, str):
                    if node.value.endswith('.py') and Path(node.value).name == node.value:
                        imported.add(node.value)
                if isinstance(node, (ast.Import, ast.ImportFrom)):
                    modules = [alias.name for alias in node.names] if isinstance(node, ast.Import) else [node.module or '']
                    for dependency in modules:
                        sibling = parity.HERE / (dependency.split('.')[0] + '.py')
                        if sibling.is_file():
                            imported.add(sibling.name)
        self.assertFalse(imported - set(module.PARITY_FILES),
                         f'undeclared sibling imports: {sorted(imported - set(module.PARITY_FILES))}')


class SyscallSurfaceTests(unittest.TestCase):
    def test_raw_probe_calls_fchmodat2_on_a_retained_directory_without_fallback(self):
        chmod_calls = []

        def syscall(number, *args):
            if number.value == 452:
                fd, path, mode, flags = args
                self.assertTrue(os.path.isdir(f'/proc/self/fd/{fd}'))
                self.assertEqual((b'', 0o700, 0x1000), (path, mode, flags))
                chmod_calls.append(fd)
            ctypes.set_errno(errno.ENOSYS)
            return -1

        with patch.object(parity.syscall_surface.ctypes, 'CDLL') as library:
            library.return_value.syscall.side_effect = syscall
            actual = parity.syscall_surface.capture()
        self.assertEqual(1, len(chmod_calls))
        self.assertEqual({'errno': errno.ENOSYS, 'result': 'ENOSYS'}, actual['fchmodat2.EMPTY_PATH'])
        self.assertEqual(31, len(actual))
        self.assertEqual(set(parity.syscall_surface.expectations(True)), set(actual))

    def test_landlock_probe_reports_abi_and_syscall_errors(self):
        for result, error, passes in ((1, 0, True), (8, 0, True), (0, 0, False),
                                      (-1, errno.ENOSYS, False), (-1, errno.EOPNOTSUPP, False)):
            with self.subTest(result=result, error=error):
                calls = []

                def syscall(number, *args):
                    if number.value == 444:
                        calls.append(args)
                        ctypes.set_errno(error)
                        return result
                    ctypes.set_errno(errno.ENOSYS)
                    return -1

                with patch.object(parity.syscall_surface.ctypes, 'CDLL') as library:
                    library.return_value.syscall.side_effect = syscall
                    actual = parity.syscall_surface.capture()
                self.assertEqual(1, len(calls))
                attributes, size, flags = calls[0]
                self.assertIsNone(attributes.value)
                self.assertEqual((0, 1), (size.value, flags.value))
                self.assertEqual({'abi': result, 'errno': error,
                                  'result': errno.errorcode.get(error, 'OK')},
                                 actual['landlock_create_ruleset.VERSION'])
                errors = parity.syscall_surface.differences(actual)
                landlock_errors = [message for message in errors if 'landlock_create_ruleset.VERSION' in message]
                self.assertEqual(passes, not landlock_errors, errors)

    def test_job_clone3_denial_is_required_but_not_expected_on_the_host(self):
        self.assertEqual({errno.ENOSYS}, parity.syscall_surface.expectations(True)['clone3.invalid'])
        self.assertEqual({errno.EINVAL}, parity.syscall_surface.expectations(False)['clone3.invalid'])

    def test_missing_probe_results_fail_closed(self):
        errors = parity.syscall_surface.differences({})
        self.assertIn('syscall fchmodat2.EMPTY_PATH', '\n'.join(errors))
        self.assertEqual(32, len(errors))


class JobAccountTests(unittest.TestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location('job_account', parity.HERE / 'job-account.py')
        assert spec is not None and spec.loader is not None
        self.account = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.account)
        self.identity = {'uid': 999, 'gid': 986}

    def test_fresh_identity_is_created_with_exact_uid_and_gid(self):
        with patch.object(self.account.pwd, 'getpwuid', side_effect=KeyError), \
             patch.object(self.account.grp, 'getgrgid', side_effect=KeyError), \
             patch.object(self.account.pwd, 'getpwnam', side_effect=KeyError), \
             patch.object(self.account.grp, 'getgrnam', side_effect=KeyError), \
             patch.object(parity, 'output') as run:
            self.account.ensure(self.identity, run)
        self.assertEqual([('groupadd', '--system', '--gid', '986', 'motor-job'),
                          ('useradd', '--system', '--uid', '999', '--gid', '986', '--home-dir',
                           '/nonexistent', '--shell', '/usr/sbin/nologin', 'motor-job')],
                         [call.args for call in run.call_args_list])

    def test_numeric_collisions_name_the_owner_and_do_not_create_accounts(self):
        for namespace in ('uid', 'gid'):
            with self.subTest(namespace=namespace), \
                 patch.object(self.account.pwd, 'getpwuid', side_effect=KeyError if namespace == 'gid' else None,
                              return_value=('base-user',)), \
                 patch.object(self.account.grp, 'getgrgid', return_value=('base-group',)), \
                 patch.object(self.account.pwd, 'getpwnam', side_effect=KeyError), \
                 patch.object(self.account.grp, 'getgrnam', side_effect=KeyError), \
                 patch.object(parity, 'output') as run:
                with self.assertRaisesRegex(ValueError, 'already owned by base-' + ('user' if namespace == 'uid' else 'group')):
                    self.account.ensure(self.identity, run)
                run.assert_not_called()

    def test_boat_system_identity_leaves_occupied_numbers_untouched(self):
        users = {'dnsmasq': SimpleNamespace(pw_uid=999, pw_gid=986)}
        groups = {'dnsmasq': SimpleNamespace(gr_gid=986)}
        commands = []

        def run(*args):
            commands.append(args)
            if args[0] == 'groupadd':
                self.assertEqual(('groupadd', '--system', 'motor-job'), args)
                groups['motor-job'] = SimpleNamespace(gr_gid=985)
            else:
                self.assertEqual(('useradd', '--system', '--gid', 'motor-job', '--home-dir',
                                  '/nonexistent', '--shell', '/usr/sbin/nologin', 'motor-job'), args)
                users['motor-job'] = SimpleNamespace(pw_uid=998, pw_gid=985)

        with patch.object(self.account.pwd, 'getpwnam', side_effect=users.__getitem__), \
             patch.object(self.account.grp, 'getgrnam', side_effect=groups.__getitem__), \
             patch.object(self.account.pwd, 'getpwuid', return_value=('dnsmasq',)), \
             patch.object(self.account.grp, 'getgrgid', return_value=('dnsmasq',)):
            self.account.ensure('system-assigned', run)
            self.account.ensure('system-assigned', run)
        self.assertEqual(2, len(commands))
        self.assertEqual((998, 985), (users['motor-job'].pw_uid, users['motor-job'].pw_gid))
        self.assertEqual((999, 986), (users['dnsmasq'].pw_uid, groups['dnsmasq'].gr_gid))

    def test_boat_existing_account_must_have_its_own_primary_group(self):
        with patch.object(self.account.pwd, 'getpwnam', return_value=SimpleNamespace(pw_gid=986)), \
             patch.object(self.account.grp, 'getgrnam', return_value=SimpleNamespace(gr_gid=985)), \
             patch.object(parity, 'output') as run:
            with self.assertRaisesRegex(ValueError, 'own primary group'):
                self.account.ensure('system-assigned', run)
            run.assert_not_called()

    def setup_account(self, users, groups, memberships, run=None):
        """Run ensure_setup against account tables given as dictionaries."""
        def by_number(table, field):
            def lookup(number):
                for entry in table.values():
                    if getattr(entry, field) == number:
                        return entry
                raise KeyError(number)
            return lookup

        with patch.object(self.account.pwd, 'getpwnam', side_effect=users.__getitem__), \
             patch.object(self.account.pwd, 'getpwuid', side_effect=by_number(users, 'pw_uid')), \
             patch.object(self.account.grp, 'getgrgid', side_effect=by_number(groups, 'gr_gid')), \
             patch.object(self.account.os, 'getgrouplist', side_effect=lambda name, gid: memberships):
            self.account.ensure_setup(run or self.fail)

    @staticmethod
    def setup_tables(**changes):
        user = {'pw_name': 'motor-setup', 'pw_uid': 995, 'pw_gid': 994, 'pw_shell': '/usr/sbin/nologin'}
        user.update(changes)
        return ({'motor-setup': SimpleNamespace(**user)},
                {'motor-setup': SimpleNamespace(gr_name='motor-setup', gr_gid=994, gr_mem=[]),
                 'motor-job': SimpleNamespace(gr_name='motor-job', gr_gid=986, gr_mem=[])})

    def test_setup_account_is_created_without_login_and_checked(self):
        users, groups = {}, {}
        commands = []

        def run(*args):
            commands.append(args)
            made_users, made_groups = self.setup_tables()
            users.update(made_users)
            groups.update(made_groups)

        self.setup_account(users, groups, [994], run)
        self.assertEqual([('useradd', '--system', '--user-group', '--home-dir', '/nonexistent',
                           '--shell', '/usr/sbin/nologin', 'motor-setup')], commands)
        # A second run finds the account and creates nothing.
        self.setup_account(users, groups, [994])

    def test_setup_account_that_reaches_others_or_logs_in_is_refused(self):
        for changes, memberships, message in (
                ({'pw_uid': 0}, [994], 'user id of its own'),
                ({'pw_shell': '/bin/bash'}, [994], 'login shell'),
                ({'pw_gid': 986}, [986], 'primary group of its own'),
                ({}, [994, 986], r'no other group: \[986\]')):
            users, groups = self.setup_tables(**changes)
            with self.subTest(message=message), self.assertRaisesRegex(ValueError, message):
                self.setup_account(users, groups, memberships)
        users, groups = self.setup_tables()
        groups['motor-setup'].gr_mem.append('motor-job')
        with self.assertRaisesRegex(ValueError, 'primary group of its own'):
            self.setup_account(users, groups, [994])
        users, groups = self.setup_tables()
        users = {'alias': SimpleNamespace(pw_name='alias', pw_uid=995), **users}
        with self.assertRaisesRegex(ValueError, 'user id of its own'):
            self.setup_account(users, groups, [994])


class CaptureTests(unittest.TestCase):
    def test_host_capture_measures_declared_policy_and_records_its_removal(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'bin').mkdir()
            policy = root / 'retention.conf'
            policy.write_bytes(b'[Journal]\nMaxRetentionSec=14day\n')
            policy.chmod(0o644)
            manifest = {'cargo_home': tmp, 'rustup_home': tmp, 'host_files': {str(policy): {}}}

            def output(*args, **kwargs):
                if args[0] == 'dpkg-query' or args[1:] == ('toolchain', 'list'):
                    return ''
                return 'stable (default)' if args[1:] == ('default',) else 'rustup 1.29.1'

            original_read = Path.read_text

            def read(path, *args, **kwargs):
                return 'ID=ubuntu\n' if str(path) == '/etc/os-release' else original_read(path, *args, **kwargs)

            with patch.object(parity, 'output', side_effect=output), \
                 patch.object(parity.shutil, 'which', return_value=None), \
                 patch.object(parity.syscall_surface, 'capture', return_value={}), \
                 patch.object(parity.seed, 'capture', return_value={}), \
                 patch.object(Path, 'read_text', read):
                present = parity.capture(manifest)['host_files']
                policy.unlink()
                missing = parity.capture(manifest)['host_files']
            self.assertEqual({str(policy): {'sha256': hashlib.sha256(b'[Journal]\nMaxRetentionSec=14day\n').hexdigest(),
                                           'uid': os.getuid(), 'gid': os.getgid(), 'mode': 0o644}}, present)
            self.assertEqual({str(policy): None}, missing)

    def test_host_file_capture_records_bytes_and_permissions_and_rejects_links(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'retention.conf'
            self.assertIsNone(parity.host_file(path))
            path.write_bytes(b'[Journal]\nMaxRetentionSec=14day\n')
            path.chmod(0o644)
            self.assertEqual({'sha256': hashlib.sha256(path.read_bytes()).hexdigest(),
                              'uid': os.getuid(), 'gid': os.getgid(), 'mode': 0o644}, parity.host_file(path))
            link = path.with_suffix('.link')
            link.symlink_to(path)
            self.assertIsNone(parity.host_file(link))

    def test_ipv6_loopback_probe_binds_and_connects(self):
        observed = parity.ipv6_loopback_capture()
        self.assertTrue(observed['connected'], observed)
        self.assertEqual(('complete', 0), (observed['step'], observed['errno']))

    def test_ipv6_loopback_probe_records_namespace_diagnostics(self):
        import socket
        values = {'/proc/cmdline': 'test-kernel ipv6.disable=1',
                  '/proc/sys/net/ipv6/conf/all/disable_ipv6': '1',
                  '/proc/sys/net/ipv6/conf/default/disable_ipv6': '1',
                  '/proc/sys/net/ipv6/conf/lo/disable_ipv6': '0'}
        with patch.object(parity, 'optional_text', side_effect=values.get), \
             patch.object(Path, 'exists', return_value=False) as exists, \
             patch.object(socket, 'socket', side_effect=OSError(errno.EAFNOSUPPORT, 'family refused')):
            observed = parity.ipv6_loopback_capture()
        self.assertEqual('test-kernel ipv6.disable=1', observed['cmdline'])
        self.assertFalse(observed['if_inet6_present'])
        exists.assert_called_once_with()
        self.assertEqual({'all': '1', 'default': '1', 'lo': '0'}, observed['disable_ipv6'])

    def test_ipv6_loopback_probe_records_socket_and_bind_failures(self):
        import socket
        for failure in ('socket', 'bind', 'connect'):
            with self.subTest(failure=failure), patch.object(socket, 'socket') as create:
                if failure == 'socket':
                    create.side_effect = OSError(errno.EAFNOSUPPORT, 'family refused')
                else:
                    endpoint = create.return_value.__enter__.return_value
                    getattr(endpoint, failure).side_effect = OSError(errno.EADDRNOTAVAIL, 'no loopback')
                observed = parity.ipv6_loopback_capture()
                self.assertFalse(observed['connected'])
                self.assertEqual(errno.EAFNOSUPPORT if failure == 'socket' else errno.EADDRNOTAVAIL,
                                 observed['errno'])
                self.assertEqual({'socket': 'socket(AF_INET6) listener', 'bind': 'bind ::1',
                                  'connect': 'connect ::1'}[failure], observed['step'])

    def test_job_identity_is_the_process_not_a_host_account_lookup(self):
        with patch.object(parity.os, 'getuid', return_value=997), patch.object(parity.os, 'getgid', return_value=996):
            self.assertEqual({'uid': 997, 'gid': 996}, parity.job_identity(True))
            self.assertEqual({'uid': 997, 'gid': 996}, parity.job_identity(True, 'boat'))

    def test_boat_host_capture_records_account_properties_and_login_defs_limit(self):
        import grp
        import pwd
        user = SimpleNamespace(pw_uid=798, pw_gid=797, pw_shell='/usr/sbin/nologin')
        with patch.object(pwd, 'getpwnam', return_value=user) as lookup, \
             patch.object(grp, 'getgrgid', return_value=SimpleNamespace(gr_name='motor-job')) as group, \
             patch.object(parity, 'optional_text', return_value='# UID_MIN 1000\nUID_MIN 800 # local policy\n') as text:
            self.assertEqual({'uid': 798, 'gid': 797, 'primary_group': 'motor-job',
                              'shell': '/usr/sbin/nologin', 'uid_min': 800}, parity.job_identity(False, 'boat'))
        lookup.assert_called_once_with('motor-job')
        group.assert_called_once_with(797)
        text.assert_called_once_with('/etc/login.defs')

    def test_missing_boat_host_account_is_recorded(self):
        import pwd
        with patch.object(pwd, 'getpwnam', side_effect=KeyError):
            self.assertIsNone(parity.job_identity(False, 'boat'))

    def test_runtime_capture_executes_in_tmpdir_and_records_noexec_failure(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, TMPDIR=tmp), \
             patch.object(parity.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0)) as run:
            # tempfile caches its selected directory, so reset it for this probe.
            with patch.object(tempfile, 'tempdir', tmp):
                runtime = parity.runtime_capture()
        self.assertTrue(runtime['tmpdir_exec'])
        self.assertTrue(str(run.call_args.args[0][0]).startswith(tmp + '/'))
        with patch.object(parity.subprocess, 'run', side_effect=PermissionError('noexec')):
            self.assertFalse(parity.runtime_capture()['tmpdir_exec'])

    def test_timeout_and_missing_binary_are_recorded(self):
        for error, message in ((subprocess.TimeoutExpired("tool", 30), "timeout"),
                               (FileNotFoundError("missing"), "missing")):
            with self.subTest(error=message), patch.object(parity.subprocess, "run", side_effect=error):
                self.assertEqual(parity.binary_version("/bin/tool", {}), {"version": None, "error": message})

    def test_package_alias_version_comes_from_its_pinned_package(self):
        observed = {'pnpm': {'version': '11.1.2', 'exit_code': 0}}
        with patch.object(parity, 'binary_version', side_effect=AssertionError('alias must not be executed')):
            self.assertEqual({'version': '11.1.2', 'exit_code': 0},
                             parity.tool_version('/usr/local/bin/pnpx', {}, observed, 'pnpm'))
        self.assertEqual({'version': None, 'exit_code': 1},
                         parity.tool_version('/usr/local/bin/pnpx', {}, {}, 'pnpm'))

    def test_package_alias_sorting_before_its_package_still_takes_its_version(self):
        # pn sorts before pnpm, so capture must measure pnpm first.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'bin').mkdir()
            (root / 'bin/rustup').write_text('proxy fixture')
            manifest = {'cargo_home': str(root), 'rustup_home': str(root), 'tools': {
                'pn': {'path': '/usr/local/bin/pn', 'version_from': 'pnpm'},
                'pnpm': {'path': '/usr/local/bin/pnpm'}}}
            def output(*args, **kwargs):
                if args[0] == 'dpkg-query' or args[1:] == ('toolchain', 'list'):
                    return ''
                if args[1:] == ('default',):
                    return 'stable (default)'
                return 'rustup 1.29.1'
            def version(path, env):
                if Path(path).name != 'pnpm':
                    raise AssertionError('only pnpm itself is executed: ' + str(path))
                return {'version': '11.1.2', 'exit_code': 0}
            original_read = Path.read_text
            def read(path, *args, **kwargs):
                return 'ID=ubuntu\n' if str(path) == '/etc/os-release' else original_read(path, *args, **kwargs)
            which = {name: '/usr/local/bin/' + name for name in ('pn', 'pnpm')}
            with patch.object(parity, 'output', side_effect=output), \
                 patch.object(parity.shutil, 'which', side_effect=lambda name, path=None: which.get(name)), \
                 patch.object(parity, 'binary_version', side_effect=version), \
                 patch.object(parity.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0, '', '')), \
                 patch.object(parity.syscall_surface, 'capture', return_value={}), \
                 patch.object(parity.seed, 'capture', return_value={}), \
                 patch.object(Path, 'read_text', read):
                tools = parity.capture(manifest)['tools']
        self.assertEqual(('11.1.2', 0), (tools['pn']['version'], tools['pn']['exit_code']))
        self.assertEqual(('11.1.2', 0), (tools['pnpm']['version'], tools['pnpm']['exit_code']))

    def test_sccache_inventory_never_runs_a_cache_process(self):
        with patch.object(parity.subprocess, "run") as run:
            self.assertEqual(parity.binary_version("/cargo/bin/sccache", {}),
                             {"version": None, "error": "not-probed: sccache"})
            run.assert_not_called()

    def test_gnu_test_inventory_never_passes_a_version_flag(self):
        with patch.object(parity.subprocess, 'run') as run:
            self.assertEqual(parity.binary_version('/usr/bin/gnutest', {}),
                             {'version': None, 'error': 'not-probed: test has no version flag'})
            run.assert_not_called()

    def test_coreutils_prefixed_true_uses_canonical_argv0(self):
        with patch.object(parity.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0, 'true (GNU coreutils) 9.7', '')) as run:
            parity.binary_version('/usr/bin/gnutrue', {})
        self.assertEqual(run.call_args.args[0], ['true', '--version'])
        self.assertEqual(run.call_args.kwargs['executable'], '/usr/bin/gnutrue')

    def test_go_inventory_version_never_uses_caller_directory_or_go_configuration(self):
        version = 'go version go1.27.5 linux/amd64'
        completed = subprocess.CompletedProcess([], 0, version, '')
        with patch.object(parity.subprocess, 'run', return_value=completed) as run:
            observed = parity.binary_version('/usr/local/bin/go', {'PATH': '/usr/local/bin',
                                                                  'GOTOOLCHAIN': 'auto', 'GOFLAGS': '-x'})
        self.assertEqual({'version': version, 'exit_code': 0}, observed)
        self.assertEqual(['/usr/local/bin/go', 'version'], run.call_args.args[0])
        self.assertEqual('/', run.call_args.kwargs['cwd'])
        env = run.call_args.kwargs['env']
        self.assertNotIn('GOFLAGS', env)
        self.assertEqual(('local', 'off', 'off'), (env['GOTOOLCHAIN'], env['GOENV'], env['GOWORK']))

    def test_capture_runs_the_go_fixture_in_real_job_mode(self):
        manifest = json.loads(parity.MANIFEST.read_text())
        job_paths = parity.role_manifest(manifest, 'boat', True)
        report = {'passed': False, 'error': 'missing job cache'}
        with patch.object(parity, 'output', return_value='stub'), \
             patch.object(parity.Path, 'iterdir', return_value=iter(())), \
             patch.object(parity.Path, 'glob', return_value=iter(())), \
             patch.object(parity.shutil, 'which', return_value=None), \
             patch.object(parity, 'runtime_capture', return_value={}), \
             patch.object(parity.syscall_surface, 'capture', return_value={}), \
             patch.object(parity.seed, 'capture', return_value={}), \
             patch.object(parity.llvm_mingw, 'probe', return_value={}), \
             patch.object(parity.go_toolchain, 'probe', return_value=report) as verify:
            observed = parity.capture(job_paths, job=True, role='boat')
            verify.assert_called_once_with(job_paths, job=True, role='boat')
            self.assertEqual(report, observed['go_probe'])

    def test_capture_reads_live_installed_target_list(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'bin').mkdir()
            (root / 'bin/rustup').write_text('proxy fixture')
            name = '1.99.0-x86_64-unknown-linux-gnu'
            targets = root / 'toolchains' / name / 'lib/rustlib'
            targets.mkdir(parents=True)
            for target in ('x86_64-unknown-linux-gnu', 'wasm32-unknown-unknown'):
                (targets / target / 'lib').mkdir(parents=True)
                (targets / target / 'lib/libstd-fixture.rlib').write_bytes(b'std fixture')
            def output(*args, **kwargs):
                if args[1:] == ('toolchain', 'list'):
                    return name + ' (default)'
                if args[1:] == ('target', 'list', '--installed', '--toolchain', name):
                    return '\n'.join(sorted(path.name for path in targets.iterdir()))
                if args[1:] == ('component', 'list', '--installed', '--toolchain', name):
                    return 'cargo-x86_64-unknown-linux-gnu\nrustc-x86_64-unknown-linux-gnu'
                if args[1:] == ('default',):
                    return name + ' (default)'
                if args[1:] == ('show', 'profile'):
                    return 'minimal'
                if args[1:] == ('--version',):
                    return 'rustup 1.29.1' if args[0].endswith('/bin/rustup') else 'rustc 1.99.0 (b940084d7 2026-09-28)'
                if args[0] == 'dpkg-query':
                    return ''
                self.fail('unexpected command: ' + repr(args))
            original_read = Path.read_text
            def read(path, *args, **kwargs):
                if str(path) == '/etc/os-release':
                    return 'ID=ubuntu\n'
                return original_read(path, *args, **kwargs)
            with patch.object(parity, 'output', side_effect=output), patch.object(parity.shutil, 'which', return_value=None), \
                 patch.object(Path, 'read_text', read):
                before = parity.capture({'cargo_home': str(root), 'rustup_home': str(root)})
                (targets / 'wasm32-unknown-unknown/lib/libstd-fixture.rlib').unlink()
                incomplete = parity.capture({'cargo_home': str(root), 'rustup_home': str(root)})
                (targets / 'wasm32-unknown-unknown/lib').rmdir()
                (targets / 'wasm32-unknown-unknown').rmdir()
                after = parity.capture({'cargo_home': str(root), 'rustup_home': str(root)})
            self.assertIn('wasm32-unknown-unknown', before['rust_toolchains'][name]['targets'])
            self.assertTrue(before['rust_target_payloads'][name]['wasm32-unknown-unknown'])
            self.assertIn('wasm32-unknown-unknown', incomplete['rust_toolchains'][name]['targets'])
            self.assertFalse(incomplete['rust_target_payloads'][name]['wasm32-unknown-unknown'])
            self.assertNotIn('wasm32-unknown-unknown', after['rust_toolchains'][name]['targets'])
            # A plain --capture, without a manifest, measures git too.
            self.assertIn('git', before['tools'])


class ParityTests(unittest.TestCase):
    def setUp(self):
        self.manifest = json.loads(parity.MANIFEST.read_text())

    def test_go_is_pinned_only_for_linux_job_images(self):
        version = 'go version go1.27.5 linux/amd64'
        url = 'https://go.dev/dl/go1.27.5.linux-amd64.tar.gz'
        sha256 = '174b28eaedab04ef98bf14ee72d24122d14f66fcde618c76028b61d9f88fff91'
        self.assertNotIn('go', parity.role_manifest(self.manifest, 'build-server')['tools'])
        self.assertNotIn('gofmt', parity.role_manifest(self.manifest, 'build-server')['tools'])
        for role in ('boat', 'tenant'):
            with self.subTest(role=role):
                tools = parity.role_manifest(self.manifest, role, job=True)['tools']
                self.assertIn('go', tools)
                self.assertEqual(version, tools['go']['version'])
                self.assertEqual(url, tools['go']['source']['url'])
                self.assertEqual(sha256, tools['go']['source']['sha256'])
                for name in ('go', 'gofmt'):
                    self.assertEqual(f'/usr/local/bin/{name}', parity.tool_path(tools[name], role, job=True))
                    self.assertEqual(f'/usr/local/go/bin/{name}', tools[name]['realpath'])

    def test_go_job_parity_rejects_wrong_realpath_and_failed_build(self):
        for role in ('boat', 'tenant'):
            with self.subTest(role=role):
                actual = self.observed(role, job=True)
                actual['compile_wrapper'].update(resolved=None, sccache_path=None)
                self.assertTrue(self.report(actual, role=role, job=True)['passed'])
                actual['tools']['gofmt']['realpath'] = '/opt/rogue/usr/local/go/bin/gofmt'
                actual['go_probe'] = {'passed': False, 'error': 'build failed'}
                errors = self.report(actual, role=role, job=True)['errors']
                self.assertEqual(2, len(errors), errors)
                self.assertTrue(any(error.startswith('gofmt resolved executable path:') for error in errors))
                self.assertTrue(any(error.startswith('Go format/build/test probe:') for error in errors))

    def registry(self):
        checksum = 'a' * 64
        path = 'registry/cache/index.crates.io-fixture/cortexkit-cow-0.1.0.crate'
        return {'schema': 1, 'scope': 'tenant-1-private-fleet', 'crate_count': 1,
                'crates': [{'registry': 'index.crates.io-fixture', 'name': 'cortexkit-cow',
                            'version': '0.1.0', 'checksum': checksum, 'bytes': 7}],
                'files': {path: {'sha256': checksum, 'bytes': 7}}}

    def observed(self, role='build-server', job=False):
        manifest = parity.role_manifest(self.manifest, role, job=True)
        bins = {}
        for name, expected in manifest['cargo_binaries'].items():
            bins[name] = {'symlink': 'rustup' if expected.get('proxy') else None,
                          'sha256': manifest['sccache']['build_server_sha256'].get(name, name),
                          'version': expected.get('version'), 'exit_code': 0}
        for name, expected in manifest['cargo_binaries'].items():
            if 'matches' in expected:
                bins[name]['sha256'] = bins[expected['matches']]['sha256']
        tools = {name: {'path': parity.tool_path(spec, role, job),
                        'realpath': spec.get('realpath', spec['path'] + spec.get(
                            'realpath_suffix', spec.get('realpath_suffix_by_role', {}).get(role, ''))),
                        'version': spec.get('version', spec.get('observed_build_server_version')), 'exit_code': 0}
                 for name, spec in manifest['tools'].items()}
        if 'musl-gcc' in tools:
            tools['musl-gcc']['version'] = 'x86_64-linux-gnu-gcc (Ubuntu 13.2.0-23ubuntu4) 13.2.0'
        if 'llvm-mingw' in tools:
            tools['llvm-mingw']['version'] = 'clang version 23.1.5'
        tools.update({name: {'path': path, 'version': name[3:] + ' (GNU coreutils) 9.7', 'exit_code': 0}
                      for name, path in manifest['gnu_coreutils'].items()})
        for name, row in tools.items():
            if name in manifest['gnu_coreutils']:
                row['package'] = 'gnu-coreutils: ' + row['path']
        tools['gnutest'].update(version=None, sha256='package-qualified-test')
        return {**{key: copy.deepcopy(manifest[key]) for key in ('rust_default', 'rust_profile', 'rust_toolchains', 'cargo_home', 'rustup_home')},
                'rustup_version': 'rustup ' + manifest['rustup'], 'cargo_binaries': bins, 'tools': tools,
                'rust_target_payloads': {name: {target: True for target in spec['targets']} for name, spec in manifest['rust_toolchains'].items()},
                'apt_packages': {name: 'distro-version' for name in manifest['apt_packages']['required']
                                 + manifest['apt_packages']['by_role'][role] + ['coreutils', 'gnu-coreutils']},
                'sccache_inputs_sha256': manifest['sccache']['inputs_sha256'],
                'host_files': {} if job else copy.deepcopy(
                    parity.role_manifest(self.manifest, role)['host_files']),
                'job_environment': {**manifest['job_environment'], **manifest['job_environment_by_role'][role]},
                'runtime': {'proc': {name: True for name in ('self/mountinfo', 'cpuinfo', 'meminfo')},
                            'inotify': {'max_user_instances': 8192}, 'dev_shm_writable': True,
                            'tmpdir_exec': True, 'sshd_executable': True,
                            'ipv6_loopback': {'connected': True, 'errno': 0}},
                'job_identity': ({'uid': 998, 'gid': 985, 'uid_min': 1000,
                                  'primary_group': 'motor-job', 'shell': '/usr/sbin/nologin'}
                                 if role == 'boat' else dict(manifest['job_identity_by_role'][role])),
                'syscalls': {**{name: {'errno': 0} for name in parity.syscall_surface.SUCCESS},
                             'landlock_create_ruleset.VERSION': {'errno': 0, 'abi': 1},
                             'openat2.reject_symlink': {'errno': errno.ELOOP},
                             'mount_setattr.invalid': {'errno': errno.EINVAL},
                             'open_tree.invalid': {'errno': errno.EBADF},
                             'move_mount.invalid': {'errno': errno.EPERM},
                             'clone3.invalid': {'errno': errno.EINVAL}},
                'compile_wrapper': {
                    **manifest['compile_wrapper'],
                    'resolved': '/motor-tools/sccache' if role == 'boat' else '/motor-tools/prefrontal-build-slot',
                    'supervisor_cache': '' if role == 'build-server' else None,
                    'wrapper_readonly': True, 'backend_readonly': True,
                },
                'local_bin_entries': sorted(name for name, spec in manifest['tools'].items()
                                            if spec['path'].startswith('/usr/local/bin/')),
                'mountinfo': '1 0 0:0 / ' + manifest['rustup_home'] + ' ro - ext4 /dev/example rw',
                'cargo_registry': self.registry(),
                'llvm_mingw': {'passed': True} if 'llvm-mingw' in tools else None,
                'android_sdk': {'passed': True} if 'android-sdk' in tools else None,
                'go_probe': {'passed': True} if 'go' in tools else None}

    def observed_host(self, role):
        actual = self.observed(role)
        actual.update(self.manifest['layout_by_role'].get(role, {}).get('host', {}))
        if role in ('boat', 'tenant'):
            actual['sccache_artifacts'] = {
                'inputs_sha256': self.manifest['sccache']['inputs_sha256'],
                'binaries': {name: actual['cargo_binaries'][name]['sha256']
                             for name in self.manifest['sccache']['build_server_sha256']},
            }
        return actual

    def test_fchmodat2_enosys_fails_every_role_and_mode(self):
        for role in ('build-server', 'boat', 'tenant'):
            for job in (False, True):
                with self.subTest(role=role, job=job):
                    actual = self.observed(role)
                    actual['syscalls']['clone3.invalid']['errno'] = errno.ENOSYS if job else errno.EINVAL
                    self.assertFalse(any('syscall ' in error for error in
                                         parity.differences(self.manifest, actual, role, job)))
                    actual['syscalls']['fchmodat2.EMPTY_PATH']['errno'] = errno.ENOSYS
                    errors = parity.differences(self.manifest, actual, role, job)
                    self.assertEqual(["syscall fchmodat2.EMPTY_PATH: expected ['OK'], observed errno 38"],
                                     [error for error in errors if error.startswith('syscall ')])

    def test_landlock_requires_abi_one_on_every_linux_role_and_mode(self):
        for role in ('build-server', 'boat', 'tenant'):
            for job in (False, True):
                for abi, passes in ((1, True), (8, True), (0, False), (None, False), (-1, False), (True, False)):
                    with self.subTest(role=role, job=job, abi=abi):
                        actual = self.observed(role)
                        actual['syscalls']['clone3.invalid']['errno'] = errno.ENOSYS if job else errno.EINVAL
                        actual['syscalls']['landlock_create_ruleset.VERSION']['abi'] = abi
                        errors = parity.differences(self.manifest, actual, role, job)
                        self.assertEqual(passes,
                                         not any('landlock_create_ruleset.VERSION' in error for error in errors), errors)
                for error in (errno.ENOSYS, errno.EOPNOTSUPP, errno.EPERM):
                    with self.subTest(role=role, job=job, error=error):
                        actual = self.observed(role)
                        actual['syscalls']['clone3.invalid']['errno'] = errno.ENOSYS if job else errno.EINVAL
                        actual['syscalls']['landlock_create_ruleset.VERSION'] = {'errno': error, 'abi': -1}
                        errors = parity.differences(self.manifest, actual, role, job)
                        self.assertTrue(any('syscall landlock_create_ruleset.VERSION' in error for error in errors), errors)
                with self.subTest(role=role, job=job, missing=True):
                    actual = self.observed(role)
                    del actual['syscalls']['landlock_create_ruleset.VERSION']
                    errors = parity.differences(self.manifest, actual, role, job)
                    self.assertTrue(any('landlock_create_ruleset.VERSION' in error for error in errors), errors)

    def report(self, actual, job=False, role='build-server', remote_cache_on=False):
        captured = copy.deepcopy(actual)
        captured['syscalls']['clone3.invalid']['errno'] = errno.ENOSYS if job else errno.EINVAL
        with patch.object(parity, 'capture', return_value=captured):
            return parity.check(self.manifest, role=role, job=job, gnu_test_sha256='package-qualified-test',
                                cargo_registry=self.registry(), remote_cache_on=remote_cache_on)

    def test_journal_retention_is_required_on_every_linux_host_but_not_in_jobs(self):
        path = '/etc/systemd/journald.conf.d/60-motor-retention.conf'
        source = parity.HERE / 'journald/60-motor-retention.conf'
        self.assertEqual({'sha256': hashlib.sha256(source.read_bytes()).hexdigest(),
                          'uid': 0, 'gid': 0, 'mode': 0o644}, self.manifest['host_files'][path])
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role):
                # Boat installs the same file under a later-sorting name.
                [role_path] = parity.role_manifest(self.manifest, role)['host_files']
                actual = self.observed(role)
                if role in ('boat', 'tenant'):
                    actual.update({key: value for key, value in
                                   self.manifest['layout_by_role'].get(role, {}).get('host', {}).items()
                                   if key != 'host_files'})
                    actual['sccache_artifacts'] = {
                        'inputs_sha256': self.manifest['sccache']['inputs_sha256'],
                        'binaries': {name: actual['cargo_binaries'][name]['sha256']
                                     for name in self.manifest['sccache']['build_server_sha256']}}
                self.assertEqual([], parity.differences(self.manifest, actual, role=role))
                del actual['host_files'][role_path]
                errors = parity.differences(self.manifest, actual, role=role)
                self.assertEqual(1, len(errors))
                self.assertIn('host file ' + role_path, errors[0])
                job_actual = self.observed(role, job=True)
                job_actual['host_files'] = {}
                self.assertTrue(self.report(job_actual, role=role, job=True)['passed'])

    def test_journal_retention_content_owner_and_mode_drift_fail_parity(self):
        path = '/etc/systemd/journald.conf.d/60-motor-retention.conf'
        for key, value in (('sha256', '0' * 64), ('uid', 1000), ('gid', 1000), ('mode', 0o600)):
            with self.subTest(key=key):
                actual = self.observed()
                actual['host_files'][path][key] = value
                report = self.report(actual)
                self.assertFalse(report['passed'])
                self.assertEqual(1, len(report['errors']))
                self.assertIn('host file ' + path, report['errors'][0])

    def test_host_file_contract_requires_valid_pins_and_metadata(self):
        path = '/etc/systemd/journald.conf.d/60-motor-retention.conf'
        for key, value in (('sha256', 'bad'), ('uid', -1), ('gid', True), ('mode', 0o10000)):
            with self.subTest(key=key):
                manifest = copy.deepcopy(self.manifest)
                manifest['host_files'][path][key] = value
                with self.assertRaisesRegex(ValueError, 'invalid host file contract'):
                    parity.validate(manifest)
        for missing in (None, {}):
            manifest = copy.deepcopy(self.manifest)
            manifest['host_files'] = missing
            with self.assertRaisesRegex(ValueError, 'missing host file contract'):
                parity.validate(manifest)

    # Settings the machine running the tests may export are not part of any
    # role's declared job environment, but the cache capture records them
    # when it is run inside a real job. A test that reads them from the host
    # would pass on one machine and fail on another, so every test that calls
    # capture() itself clears them first.
    AMBIENT_CACHE_SETTINGS = ('RUSTC_WRAPPER', 'SCCACHE_DIR', 'SCCACHE_BUCKET', 'SCCACHE_LOG',
                              'SCCACHE_S3_RW_MODE', 'SCCACHE_MULTILEVEL_CHAIN',
                              'AWS_ACCESS_KEY_ID', 'AWS_SECRET_ACCESS_KEY')

    def hermetic(self, environ):
        """`environ` with the host's own cache settings removed."""
        return {name: value for name, value in environ.items()
                if name not in self.AMBIENT_CACHE_SETTINGS
                and not name.startswith(('SCCACHE_', 'AWS_'))}

    def test_missing_registry_crate_fails_boat_qualification(self):
        actual = self.observed('boat')
        actual['cargo_registry']['crates'] = []
        report = self.report(actual, job=True, role='boat')
        self.assertFalse(report['passed'])
        self.assertEqual(report['cargo_registry']['missing_crates'], 1)
        self.assertEqual(report['cargo_registry']['missing_examples'], ['index.crates.io-fixture/cortexkit-cow 0.1.0'])

    def test_boat_qualification_requires_operator_seed_inventory(self):
        with patch.object(parity, 'capture', return_value=self.observed('boat')):
            report = parity.check(self.manifest, role='boat', job=True)
        self.assertFalse(report['passed'])
        self.assertIn('Cargo registry parity requires the operator-supplied server seed manifest', report['errors'])

    def test_boat_job_has_no_compile_cache_environment(self):
        actual = self.observed('boat')
        actual['compile_wrapper'] = {}
        self.assertTrue(self.report(actual, job=True, role='boat')['passed'])
        actual['job_environment'].update(RUSTC_WRAPPER='sccache', SCCACHE_DIR='/motor-cache')
        report = self.report(actual, job=True, role='boat')
        self.assertFalse(report['passed'])
        self.assertIn("job RUSTC_WRAPPER: expected None, observed 'sccache'", report['errors'])

    def test_measured_contract_passes(self):
        self.assertTrue(self.report(self.observed())['passed'])
        self.assertTrue(self.report(self.observed(), job=True)['passed'])

    def test_tenant_role_checks_the_job_layout_without_compile_cache(self):
        actual = self.observed('tenant', job=True)
        actual['compile_wrapper'] = {}
        self.assertEqual([], self.report(actual, job=True, role='tenant')['errors'])
        for name, value in (('PATH', '/tenant/cargo-home/bin:/usr/local/bin:/usr/bin:/bin'),
                            ('RUSTUP_HOME', '/home/ubuntu/.rustup'), ('RUSTC_WRAPPER', 'sccache')):
            with self.subTest(name=name):
                drift = copy.deepcopy(actual)
                drift['job_environment'][name] = value
                self.assertTrue(self.report(drift, job=True, role='tenant')['errors'])

    def test_every_linux_job_requires_ipv6_loopback(self):
        for role in ('build-server', 'tenant', 'boat'):
            for observed in ({}, {'connected': False, 'errno': errno.EAFNOSUPPORT},
                             {'connected': False, 'errno': errno.EADDRNOTAVAIL}):
                with self.subTest(role=role, observed=observed):
                    actual = self.observed(role, job=True)
                    actual['runtime']['ipv6_loopback'] = observed
                    self.assertEqual([
                        f'job IPv6 loopback bind/connect: expected success, observed {observed!r}'
                    ], self.report(actual, job=True, role=role)['errors'])

    def test_tenant_job_requires_sshd_and_runtime_capabilities(self):
        for name in ('dev_shm_writable', 'tmpdir_exec', 'sshd_executable'):
            with self.subTest(name=name):
                actual = self.observed('tenant', job=True)
                actual['runtime'][name] = False
                self.assertEqual([f'job {name}: expected True, observed False'],
                                 self.report(actual, job=True, role='tenant')['errors'])
        actual = self.observed('tenant', job=True)
        actual['runtime']['proc']['meminfo'] = False
        actual['runtime']['inotify']['max_user_instances'] = 128
        self.assertEqual(['/proc/meminfo readable: expected True, observed False',
                          'inotify max_user_instances: expected at least 8192, observed 128'],
                         self.report(actual, job=True, role='tenant')['errors'])

    def test_tenant_host_requires_openssh_package_and_cache_provenance(self):
        actual = self.observed('tenant')
        actual.update(self.manifest['layout_by_role']['tenant']['host'])
        actual['sccache_artifacts'] = {'inputs_sha256': self.manifest['sccache']['inputs_sha256'],
                                     'binaries': {name: actual['cargo_binaries'][name]['sha256']
                                                  for name in self.manifest['sccache']['build_server_sha256']}}
        self.assertEqual([], parity.differences(self.manifest, actual, role='tenant'))
        del actual['apt_packages']['openssh-server']
        self.assertEqual(['missing apt package: openssh-server'],
                         parity.differences(self.manifest, actual, role='tenant'))
        actual['cargo_binaries']['sccache']['sha256'] = 'replaced'
        self.assertIn('sccache built artifact hash', '\n'.join(parity.differences(self.manifest, actual, role='tenant')))

    def test_tenant_host_runs_bun_outside_home_and_jobs_see_it_at_the_shared_path(self):
        # A tenant VM's /home is the tenant's own workspace root, bound over the
        # image's /home before the runner starts, so the image's Bun lives in
        # /usr/local/lib/motor and the runner mounts it at job_path for jobs.
        host = self.observed('tenant')
        host.update(self.manifest['layout_by_role']['tenant']['host'])
        host['sccache_artifacts'] = {'inputs_sha256': self.manifest['sccache']['inputs_sha256'],
                                     'binaries': {name: host['cargo_binaries'][name]['sha256']
                                                  for name in self.manifest['sccache']['build_server_sha256']}}
        self.assertEqual('/usr/local/lib/motor/bun/bin/bun', host['tools']['bun']['path'])
        self.assertEqual([], parity.differences(self.manifest, host, role='tenant'))
        host['tools']['bun']['path'] = '/home/ubuntu/.bun/bin/bun'
        self.assertEqual(["bun path: expected '/usr/local/lib/motor/bun/bin/bun', observed '/home/ubuntu/.bun/bin/bun'"],
                         parity.differences(self.manifest, host, role='tenant'))
        job = self.observed('tenant', job=True)
        job['compile_wrapper'] = {}
        self.assertEqual('/home/ubuntu/.bun/bin/bun', job['tools']['bun']['path'])
        self.assertEqual([], self.report(job, job=True, role='tenant')['errors'])
        for role in ('build-server', 'boat'):
            self.assertEqual('/home/ubuntu/.bun/bin/bun', self.observed(role)['tools']['bun']['path'])

    def test_tenant_bun_under_a_bound_workspace_root_is_refused(self):
        for path in ('/home/ubuntu/.bun/bin/bun', '/Users/shared/bun'):
            with self.subTest(path=path):
                manifest = copy.deepcopy(self.manifest)
                manifest['tools']['bun']['path_by_role']['tenant'] = path
                with self.assertRaisesRegex(ValueError, 'hidden by the tenant'):
                    parity.validate(manifest)

    def test_host_capture_searches_the_roles_bun_directory(self):
        searched = []
        class Searched(Exception):
            pass
        def which(name, path=None):
            searched.append(path)
            raise Searched
        with patch.object(parity, 'output', return_value='stub'), \
             patch.object(Path, 'iterdir', return_value=iter(())), \
             patch.object(Path, 'glob', return_value=iter(())), \
             patch.object(parity.shutil, 'which', side_effect=which), \
             self.assertRaises(Searched):
            parity.capture(parity.role_manifest(self.manifest, 'tenant'), role='tenant')
        self.assertEqual('/usr/local/lib/motor/bun/bin', searched[0].split(':')[1])

    def test_pinned_roles_check_exact_job_uid_and_gid(self):
        for role in ('build-server', 'tenant'):
            for field in ('uid', 'gid'):
                with self.subTest(role=role, field=field):
                    actual = self.observed(role, job=True)
                    actual['job_identity'][field] = 997
                    errors = self.report(actual, job=True, role=role)['errors']
                    self.assertEqual(1, len(errors))
                    self.assertIn('motor-job identity:', errors[0])

    def test_boat_parity_accepts_system_assigned_numbers(self):
        actual = self.observed('boat')
        actual['sccache_artifacts'] = {'inputs_sha256': self.manifest['sccache']['inputs_sha256'], 'binaries': {
            name: actual['cargo_binaries'][name]['sha256'] for name in self.manifest['sccache']['build_server_sha256']}}
        self.assertEqual([], parity.differences(self.manifest, actual, role='boat'))
        self.assertEqual([], self.report(actual, job=True, role='boat')['errors'])

    def test_sccache_images_require_their_own_build_receipt_not_the_server_hash(self):
        for role in ('boat', 'tenant'):
            with self.subTest(role=role):
                actual = self.observed_host(role)
                actual['cargo_binaries']['sccache']['sha256'] = 'a' * 64
                actual['sccache_artifacts'] = {
                    'inputs_sha256': self.manifest['sccache']['inputs_sha256'],
                    'binaries': {'sccache': 'a' * 64},
                }
                self.assertEqual([], parity.differences(self.manifest, actual, role=role))
                actual['cargo_binaries']['sccache']['sha256'] = 'b' * 64
                errors = parity.differences(self.manifest, actual, role=role)
                self.assertTrue(any(error.startswith('sccache built artifact hash:') for error in errors), errors)

    def test_sccache_server_requires_the_pinned_hash_and_one_binary(self):
        actual = self.observed()
        self.assertEqual([], parity.differences(self.manifest, actual))
        actual['cargo_binaries']['sccache']['sha256'] = 'a' * 64
        actual['cargo_binaries']['sccache-0.18.0-stock'] = {'sha256': 'b' * 64}
        errors = parity.differences(self.manifest, actual)
        self.assertTrue(any(error.startswith('sccache SHA-256:') for error in errors), errors)
        self.assertTrue(any(error.startswith('cargo binary names:') for error in errors), errors)

    def test_sccache_install_receipt_binds_the_version_pin(self):
        version = self.manifest['sccache']['version']
        inputs = self.manifest['sccache']['inputs_sha256']
        self.assertEqual(inputs, parity.sccache_inputs_sha256(version))
        self.assertNotEqual(inputs, parity.sccache_inputs_sha256('0.0.0'))

    def test_boat_host_parity_requires_system_account_properties(self):
        for change, expected in ((None, 'missing non-root job account'),
                                 ({'uid': 0}, 'missing non-root job account'),
                                 ({'gid': 0}, 'missing non-root job account'),
                                 ({'uid': 1000}, 'uid must be below UID_MIN'),
                                 ({'uid_min': None}, 'uid must be below UID_MIN'),
                                 ({'primary_group': 'dnsmasq'}, 'motor-job primary group:'),
                                 ({'shell': '/bin/bash'}, 'login shell is not disabled')):
            with self.subTest(change=change):
                actual = self.observed('boat')
                if change is None:
                    actual['job_identity'] = None
                else:
                    actual['job_identity'].update(change)
                errors = parity.differences(self.manifest, actual, role='boat')
                identity_errors = [error for error in errors if error.startswith('motor-job')]
                self.assertEqual(1, len(identity_errors), errors)
                self.assertIn(expected, identity_errors[0])

    def test_role_identity_rules_survive_server_refresh(self):
        expected = {'boat': 'system-assigned', 'build-server': {'uid': 999, 'gid': 986},
                    'tenant': {'uid': 999, 'gid': 986}}
        self.assertEqual(expected, self.manifest['job_identity_by_role'])
        refreshed = parity.refresh(self.manifest, self.observed())
        self.assertEqual(expected, refreshed['job_identity_by_role'])
        self.assertNotIn('job_identity', refreshed)

    def test_gnu_dd_and_test_exact_server_outputs_are_accepted(self):
        actual = self.observed()
        actual['tools']['gnudd'].update(version='dd (coreutils) 9.7', exit_code=0, package='gnu-coreutils: /usr/bin/gnudd')
        actual['tools']['gnutest'].update(version='', exit_code=0, package='gnu-coreutils: /usr/bin/gnutest')
        self.assertTrue(self.report(actual)['passed'])
        actual['tools']['gnudd']['package'] = ''
        self.assertTrue(self.report(actual)['passed'])
        actual['tools']['gnutest']['package'] = 'coreutils-from-uutils: /usr/bin/gnutest'
        self.assertFalse(self.report(actual)['passed'])

    def test_job_versionless_gnu_test_requires_fresh_host_hash(self):
        actual = self.observed()
        actual['tools']['gnutest']['package'] = ''
        self.assertTrue(self.report(actual, job=True)['passed'])
        actual['tools']['gnutest']['sha256'] = 'different-file'
        self.assertFalse(self.report(actual, job=True)['passed'])

    def test_build_server_compiler_wrapper_reaches_the_trusted_cache_wrapper(self):
        self.assertTrue(self.report(self.switched_on('build-server'), job=True, remote_cache_on=True)['passed'])
        for key, value in (('sccache_sha256', 'untrusted-script'), ('backend', '/tmp/sccache'),
                           ('sccache_path', '/usr/local/bin/sccache'), ('backend_readonly', False)):
            actual = self.switched_on('build-server')
            actual['compile_wrapper'][key] = value
            self.assertFalse(self.report(actual, job=True, remote_cache_on=True)['passed'])

    def test_server_supervisor_cache_cannot_bypass_the_trusted_wrapper(self):
        for remote_cache_on, actual in ((False, self.observed()), (True, self.switched_on('build-server'))):
            for cache in ('/srv/build/cargo-home/bin/sccache', '' if remote_cache_on else '/motor-tools/sccache'):
                actual['compile_wrapper']['supervisor_cache'] = cache
                self.assertFalse(self.report(actual, job=True, remote_cache_on=remote_cache_on)['passed'])

    def test_trusted_compiler_wrapper_hash_matches_runner_source(self):
        source = parity.HERE.parents[1] / 'crates/motor-runner/src/sccache-wrapper.sh'
        self.assertEqual(parity.hashlib.sha256(source.read_bytes()).hexdigest(), self.manifest['compile_wrapper']['sccache_sha256'])

    def test_missing_image_wasm_target_fails_check(self):
        actual = self.observed()
        actual['rust_toolchains']['1.99.0-x86_64-unknown-linux-gnu']['targets'].remove('wasm32-unknown-unknown')
        report = self.report(actual)
        self.assertFalse(report['passed'])
        self.assertEqual(len(report['errors']), 1)
        self.assertIn('1.99.0-x86_64-unknown-linux-gnu targets:', report['errors'][0])

    def test_arm64_windows_is_image_only_and_qualifies_compile_and_environment(self):
        target = 'aarch64-pc-windows-gnullvm'
        for role in ('build-server', 'boat', 'tenant'):
            actual = self.observed(role, job=True)
            report = self.report(actual, role=role, job=True)
            self.assertTrue(report['passed'], report['errors'])
            for name in ('1.100.0', '1.99.0'):
                self.assertEqual(target in actual['rust_toolchains'][name + '-x86_64-unknown-linux-gnu']['targets'],
                                 role != 'build-server')
            if role == 'build-server':
                self.assertNotIn('llvm-mingw', actual['tools'])
                continue
            for name in ('1.100.0', '1.99.0'):
                broken = copy.deepcopy(actual)
                broken['rust_target_payloads'][name + '-x86_64-unknown-linux-gnu'][target] = False
                report = self.report(broken, role=role, job=True)
                self.assertEqual(report['errors'], [name + '-x86_64-unknown-linux-gnu: missing libstd payload for ' + target])
            for variable in parity.llvm_mingw.ENVIRONMENT:
                broken = copy.deepcopy(actual)
                broken['job_environment'].pop(variable)
                report = self.report(broken, role=role, job=True)
                self.assertFalse(report['passed'])
                self.assertTrue(any(variable in error for error in report['errors']))
            for key, value in (('llvm_mingw', {'passed': False, 'error': 'missing assert.h'}),
                               ('llvm_mingw', None)):
                broken = copy.deepcopy(actual)
                broken[key] = value
                report = self.report(broken, role=role, job=True)
                self.assertFalse(report['passed'])
                self.assertTrue(any('C compile/archive/link probe:' in error for error in report['errors']))
            actual['tools'].pop('llvm-mingw')
            report = self.report(actual, role=role, job=True)
            self.assertFalse(report['passed'])
            self.assertTrue(any('llvm-mingw path:' in error for error in report['errors']))

    def test_android_tools_are_tenant_only_and_a_failed_probe_fails_parity(self):
        name = self.manifest['rust_default']
        for role in ('build-server', 'boat', 'tenant'):
            actual = self.observed(role, job=True)
            report = self.report(actual, role=role, job=True)
            self.assertTrue(report['passed'], report['errors'])
            tenant = role == 'tenant'
            self.assertEqual('android-sdk' in actual['tools'], tenant)
            for target in parity.android_sdk.TARGETS:
                self.assertEqual(target in actual['rust_toolchains'][name]['targets'], tenant)
                self.assertEqual('rust-std-' + target in actual['rust_toolchains'][name]['components'], tenant)
            for variable, value in parity.android_sdk.ENVIRONMENT.items():
                self.assertEqual(actual['job_environment'][variable], value if tenant else None)
                broken = copy.deepcopy(actual)
                broken['job_environment'][variable] = None if tenant else value
                report = self.report(broken, role=role, job=True)
                self.assertTrue(any('job ' + variable in error for error in report['errors']), report['errors'])
        for value in (None, {'passed': False, 'error': 'no jvm.cfg'}):
            broken = copy.deepcopy(actual)
            broken['android_sdk'] = value
            report = self.report(broken, role='tenant', job=True)
            self.assertEqual(report['errors'], ['Android SDK build probe: ' + repr(value)])

    def test_android_pins_must_stay_exact_and_tenant_only(self):
        def tools(manifest):
            return manifest['tools']['android-sdk']
        ndk = 'ndk;29.0.14206865'
        changes = {
            'url': lambda m: tools(m)['packages'][ndk].update(url='https://dl.google.com/android/repository/latest.zip'),
            'host': lambda m: tools(m)['packages'][ndk].update(url='https://example.com/android-ndk-r29-linux.zip'),
            'sha256': lambda m: tools(m)['packages'][ndk].update(sha256='latest'),
            'package': lambda m: tools(m)['packages'].pop('platform-tools'),
            'roles': lambda m: tools(m).update(roles=['boat', 'tenant']),
            'jdk': lambda m: m['apt_packages']['by_role']['boat'].append('openjdk-21-jdk-headless'),
            'boat environment': lambda m: m['job_environment_by_role']['boat'].update(ANDROID_HOME='/opt/android'),
            'tenant environment': lambda m: m['job_environment_by_role']['tenant'].pop('JAVA_HOME'),
            'boat targets': lambda m: m['rust_targets_by_role'].update(boat=m['rust_targets_by_role']['tenant']),
            'targets': lambda m: m['rust_targets_by_role']['tenant'][m['rust_default']].pop(),
        }
        parity.validate(self.manifest)
        for name, change in changes.items():
            with self.subTest(name=name):
                manifest = copy.deepcopy(self.manifest)
                change(manifest)
                with self.assertRaisesRegex(ValueError, 'Android|JAVA_HOME|ANDROID_HOME|openjdk'):
                    parity.validate(manifest)

    def test_server_refresh_preserves_the_tenant_android_pins(self):
        refreshed = parity.refresh(self.manifest, self.observed())
        for key in ('rust_targets_by_role', 'rust_toolchains'):
            self.assertEqual(refreshed[key], self.manifest[key])
        self.assertEqual(refreshed['tools']['android-sdk'], self.manifest['tools']['android-sdk'])

    def test_arm64_windows_pins_targets_and_environment_cannot_be_omitted(self):
        for field in ('sha256', 'url', 'digest_source'):
            manifest = copy.deepcopy(self.manifest)
            manifest['tools']['llvm-mingw']['archive'][field] = 'latest'
            with self.assertRaisesRegex(ValueError, 'pinned llvm-mingw'):
                parity.validate(manifest)
        manifest = copy.deepcopy(self.manifest)
        manifest['tools'].pop('llvm-mingw')
        with self.assertRaisesRegex(ValueError, 'pinned llvm-mingw'):
            parity.validate(manifest)
        for variable in parity.llvm_mingw.ENVIRONMENT:
            manifest = copy.deepcopy(self.manifest)
            manifest['job_environment'].pop(variable)
            with self.assertRaisesRegex(ValueError, variable):
                parity.validate(manifest)
        for name in ('1.100.0', '1.99.0'):
            manifest = copy.deepcopy(self.manifest)
            spec = manifest['rust_toolchains'][name + '-x86_64-unknown-linux-gnu']
            spec['targets'].remove('aarch64-pc-windows-gnullvm')
            spec['components'].remove('rust-std-aarch64-pc-windows-gnullvm')
            with self.assertRaisesRegex(ValueError, 'missing gnullvm Rust target'):
                parity.validate(manifest)

    def test_server_refresh_preserves_image_only_arm64_windows_support(self):
        actual = self.observed()
        original = copy.deepcopy(actual)
        refreshed = parity.refresh(self.manifest, actual)
        self.assertEqual(actual, original)
        self.assertEqual(refreshed['tools']['llvm-mingw'], self.manifest['tools']['llvm-mingw'])
        self.assertIn('aarch64-pc-windows-gnullvm',
                      refreshed['rust_toolchains']['1.99.0-x86_64-unknown-linux-gnu']['targets'])

    def test_rust_1_99_1_is_required_only_in_linux_job_images(self):
        name = '1.99.1-x86_64-unknown-linux-gnu'
        server = self.observed()
        self.assertNotIn(name, server['rust_toolchains'])
        report = self.report(server)
        self.assertTrue(report['passed'], report['errors'])
        for role in ('boat', 'tenant'):
            with self.subTest(role=role):
                actual = self.observed(role, job=True)
                self.assertIn(name, actual['rust_toolchains'])
                report = self.report(actual, role=role, job=True)
                self.assertTrue(report['passed'], report['errors'])
                del actual['rust_toolchains'][name]
                del actual['rust_target_payloads'][name]
                report = self.report(actual, role=role, job=True)
                self.assertFalse(report['passed'])
                self.assertIn(name + ': missing libstd payload for wasm32-unknown-unknown', report['errors'])

    def test_server_refresh_preserves_image_only_rust_toolchain(self):
        actual = self.observed()
        refreshed = parity.refresh(self.manifest, actual)
        self.assertEqual(refreshed['image_only_rust_toolchains'], self.manifest['image_only_rust_toolchains'])
        self.assertNotIn('1.99.1-x86_64-unknown-linux-gnu', refreshed['rust_toolchains'])

    def test_image_only_rust_toolchains_cannot_override_shared_toolchains(self):
        name = self.manifest['rust_default']
        self.manifest['image_only_rust_toolchains'][name] = self.manifest['rust_toolchains'][name]
        with self.assertRaisesRegex(ValueError, 'overlapping image-only Rust toolchains'):
            parity.validate(self.manifest)

    def test_toolchain_component_and_default_drift_fail(self):
        for key in ('rust_default', 'rust_profile'):
            with self.subTest(key=key):
                actual = self.observed()
                actual[key] = 'unexpected'
                self.assertFalse(self.report(actual)['passed'])
        actual = self.observed()
        actual['rust_toolchains']['stable-x86_64-unknown-linux-gnu']['components'].append('clippy-x86_64-unknown-linux-gnu')
        self.assertFalse(self.report(actual)['passed'])

    def test_rust_1_100_is_default_and_previous_installed_default_is_rejected(self):
        self.assertEqual(self.manifest['rust_default'], '1.100.0-x86_64-unknown-linux-gnu')
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role):
                actual = self.observed(role=role, job=True)
                self.assertIn('1.96.0-x86_64-unknown-linux-gnu', actual['rust_toolchains'])
                self.assertIn('1.99.0-x86_64-unknown-linux-gnu', actual['rust_toolchains'])
                actual['rust_default'] = '1.99.0-x86_64-unknown-linux-gnu'
                report = self.report(actual, role=role, job=True)
                self.assertFalse(report['passed'])
                self.assertEqual(len(report['errors']), 1)
                self.assertIn('rust_default:', report['errors'][0])

    def test_missing_rust_analyzer_component_fails_for_every_role(self):
        toolchain = '1.99.0-x86_64-unknown-linux-gnu'
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role):
                actual = self.observed(role=role, job=True)
                actual['rust_toolchains'][toolchain]['components'].remove('rust-analyzer-x86_64-unknown-linux-gnu')
                report = self.report(actual, role=role, job=True)
                self.assertFalse(report['passed'])
                self.assertEqual(len(report['errors']), 1)
                self.assertIn(toolchain + ' components:', report['errors'][0])

    def test_missing_target_payload_fails_even_with_rustup_receipt(self):
        actual = self.observed()
        actual['rust_target_payloads']['1.99.0-x86_64-unknown-linux-gnu']['wasm32-unknown-unknown'] = False
        report = self.report(actual)
        self.assertEqual(report['errors'], ['1.99.0-x86_64-unknown-linux-gnu: missing libstd payload for wasm32-unknown-unknown'])
        self.assertFalse(report['passed'])

    def test_cargo_versions_proxies_default_and_stock_cache_are_checked(self):
        for name, key, value in (('cargo-nextest', 'version', 'cargo-nextest 0.0.1'),
                                 ('rust-analyzer', 'symlink', None),
                                 ('ckdev-mutate', 'sha256', 'wrong-default'),
                                 ('sccache', 'sha256', 'stock')):
            with self.subTest(name=name):
                actual = self.observed()
                actual['cargo_binaries'][name][key] = value
                self.assertFalse(self.report(actual)['passed'])

    def test_linux_roles_require_bun_1_4_4(self):
        # Bun 1.4.2 ignores the root workspace lockfile when installation starts
        # inside a workspace member; every Linux role needs the fixed release.
        for role in ('build-server', 'boat', 'tenant'):
            for job in (False, True):
                with self.subTest(role=role, job=job):
                    manifest = parity.role_manifest(self.manifest, role, job=job)
                    self.assertEqual('1.4.4', manifest['tools']['bun']['version'])
                    actual = self.observed(role, job=job)
                    actual['tools']['bun']['version'] = '1.4.2'
                    self.assertIn("bun version: expected '1.4.4', observed '1.4.2'",
                                  parity.differences(self.manifest, actual, role=role, job=job))

    def test_linux_roles_require_versioned_bun_1_4_2(self):
        for role in ('build-server', 'boat', 'tenant'):
            for job in (False, True):
                with self.subTest(role=role, job=job):
                    manifest = parity.role_manifest(self.manifest, role, job=job)
                    self.assertIn('bun-1.4.2', manifest['tools'])
                    self.assertEqual('1.4.2', manifest['tools']['bun-1.4.2']['version'])
                    self.assertEqual('/usr/local/bin/bun-1.4.2', manifest['tools']['bun-1.4.2']['path'])
                    actual = self.observed(role, job=job)
                    errors = parity.differences(self.manifest, actual, role=role, job=job)
                    self.assertEqual([], [error for error in errors if error.startswith('bun-1.4.2')])
                    del actual['tools']['bun-1.4.2']
                    self.assertIn("bun-1.4.2 path: expected '/usr/local/bin/bun-1.4.2', observed None",
                                  parity.differences(self.manifest, actual, role=role, job=job))

    def test_tools_and_packages_are_checked(self):
        for name in ('bun', 'wasm-opt', 'x86_64-w64-mingw32-gcc', 'gnucp'):
            with self.subTest(name=name):
                actual = self.observed()
                del actual['tools'][name]
                self.assertFalse(self.report(actual)['passed'])
        actual = self.observed()
        del actual['apt_packages']['libsqlite3-dev']
        self.assertFalse(self.report(actual)['passed'])

    def test_build_server_requires_apt_binaryen_but_boat_does_not(self):
        manifest = self.manifest
        self.assertIn('binaryen', manifest['apt_packages']['by_role']['build-server'])
        self.assertNotIn('binaryen', manifest['apt_packages']['required'])
        self.assertNotIn('binaryen', manifest['apt_packages']['by_role']['boat'])
        setup = (parity.HERE / 'setup.sh').read_text()
        self.assertIn('ca-certificates unzip xz-utils binaryen unattended-upgrades', setup)
        server = self.observed('build-server')
        server['apt_packages'].pop('binaryen')
        self.assertIn('missing apt package: binaryen',
                      parity.differences(manifest, server, role='build-server'))
        boat_errors = parity.differences(manifest, self.observed('boat'), role='boat')
        self.assertNotIn('missing apt package: binaryen', boat_errors)

    def test_file_package_is_required_on_every_linux_role(self):
        for role in ('build-server', 'tenant', 'boat'):
            with self.subTest(role=role):
                packages = self.manifest['apt_packages']
                self.assertIn('file', packages['required'] + packages['by_role'][role])
                actual = self.observed(role)
                actual['apt_packages'].pop('file')
                self.assertIn('missing apt package: file',
                              parity.differences(self.manifest, actual, role=role))

    def test_lsof_package_is_required_on_every_linux_role(self):
        for role in ('build-server', 'tenant', 'boat'):
            with self.subTest(role=role):
                packages = self.manifest['apt_packages']
                self.assertIn('lsof', packages['required'] + packages['by_role'][role])
                actual = self.observed(role)
                actual['apt_packages'].pop('lsof')
                self.assertIn('missing apt package: lsof',
                              parity.differences(self.manifest, actual, role=role))

    def test_web_view_build_packages_are_required_on_every_linux_role(self):
        # CKDESK embeds a web view through wry, whose Linux builds need WebKitGTK
        # 4.1 and GTK 3 development files in every job image, not just on the host.
        for role in ('build-server', 'tenant', 'boat'):
            for name in ('libwebkit2gtk-4.1-dev', 'libgtk-3-dev'):
                with self.subTest(role=role, package=name):
                    packages = self.manifest['apt_packages']
                    self.assertIn(name, packages['required'] + packages['by_role'][role])
                    actual = self.observed(role)
                    actual['apt_packages'].pop(name)
                    self.assertIn('missing apt package: ' + name,
                                  parity.differences(self.manifest, actual, role=role))

    def test_chromium_runtime_packages_are_required_on_every_linux_role(self):
        # Repository-downloaded browsers need the same runtime libraries in jobs
        # as on the build host; installing a browser on the host is not enough.
        required = (
            'libnspr4', 'libnss3', 'libatk1.0-0t64', 'libatk-bridge2.0-0t64',
            'libcups2t64', 'libasound2t64', 'libcairo2', 'libpango-1.0-0',
            'libxcomposite1', 'libxdamage1', 'libatspi2.0-0t64',
        )
        for role in ('build-server', 'tenant', 'boat'):
            for name in required:
                with self.subTest(role=role, package=name):
                    packages = self.manifest['apt_packages']
                    self.assertIn(name, packages['required'] + packages['by_role'][role])
                    actual = self.observed(role)
                    actual['apt_packages'].pop(name)
                    self.assertIn('missing apt package: ' + name,
                                  parity.differences(self.manifest, actual, role=role))

    def test_zstd_and_ripgrep_packages_are_required_on_every_linux_role(self):
        for package in ('zstd', 'ripgrep'):
            for role in ('build-server', 'tenant', 'boat'):
                with self.subTest(package=package, role=role):
                    packages = self.manifest['apt_packages']
                    self.assertIn(package, packages['required'] + packages['by_role'][role])
                    actual = self.observed(role)
                    actual['apt_packages'].pop(package)
                    self.assertIn(f'missing apt package: {package}',
                                  parity.differences(self.manifest, actual, role=role))

    def test_portable_build_and_test_packages_are_required_on_every_linux_role(self):
        # Host-global utilities and native headers do not follow a workspace's
        # lockfile install; job images must supply these dependencies themselves.
        required = (
            '7zip', 'bc', 'bind9-dnsutils', 'bubblewrap', 'cpio', 'ed', 'fakeroot',
            'fontconfig', 'gawk', 'less', 'netcat-openbsd', 'psmisc', 'strace',
            'time', 'wabt', 'wget', 'x11-utils', 'x11-xserver-utils', 'xauth',
            'xdg-utils', 'xxd', 'libarchive13t64', 'libfl-dev', 'libjemalloc2',
            'liblzma-dev', 'libncurses-dev', 'libsodium23', 'libuv1-dev',
            'libxml2-dev', 'python3-gdbm', 'python3-packaging',
            'python3-setuptools', 'python3-yaml',
        )
        for role in ('build-server', 'tenant', 'boat'):
            for name in required:
                with self.subTest(role=role, package=name):
                    packages = self.manifest['apt_packages']
                    self.assertIn(name, packages['required'] + packages['by_role'][role])
                    actual = self.observed(role)
                    actual['apt_packages'].pop(name)
                    self.assertIn('missing apt package: ' + name,
                                  parity.differences(self.manifest, actual, role=role))

    def test_musl_tools_is_required_on_every_linux_role(self):
        manifest = self.manifest
        self.assertNotIn('musl-tools', manifest['apt_packages']['required'])
        setup = (parity.HERE / 'setup.sh').read_text()
        self.assertIn('build-essential clang lld musl-tools pkg-config', setup)
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role):
                self.assertIn('musl-tools', manifest['apt_packages']['by_role'][role])
                actual = self.observed_host(role)
                self.assertEqual([], parity.differences(manifest, actual, role=role))
                del actual['apt_packages']['musl-tools']
                self.assertIn('missing apt package: musl-tools',
                              parity.differences(manifest, actual, role=role))

    def test_debugging_packages_are_required_on_every_linux_role(self):
        for package in ('gdb', 'elfutils'):
            self.assertIn(package, self.manifest['apt_packages']['required'])
            for role in ('build-server', 'boat', 'tenant'):
                with self.subTest(package=package, role=role):
                    actual = self.observed_host(role)
                    self.assertEqual([], parity.differences(self.manifest, actual, role=role))
                    del actual['apt_packages'][package]
                    self.assertIn(f'missing apt package: {package}',
                                  parity.differences(self.manifest, actual, role=role))

    def test_debugging_tools_are_required_on_every_linux_host_and_job_path(self):
        for tool in ('gdb', 'eu-stack'):
            self.assertIn(tool, self.manifest['tools'])
            self.assertEqual(f'/usr/bin/{tool}', self.manifest['tools'][tool]['path'])
            for role in ('build-server', 'boat', 'tenant'):
                for job in (False, True):
                    for drift in ('missing', 'path', 'exit_code', 'version'):
                        with self.subTest(tool=tool, role=role, job=job, drift=drift):
                            actual = self.observed(role, job=True) if job else self.observed_host(role)
                            actual['syscalls']['clone3.invalid']['errno'] = errno.ENOSYS if job else errno.EINVAL
                            self.assertEqual([], parity.differences(self.manifest, actual, role, job,
                                                                   gnu_test_sha256='package-qualified-test'))
                            if drift == 'missing':
                                actual['tools'][tool] = None
                            else:
                                actual['tools'][tool][drift] = {
                                    'path': f'/usr/local/bin/{tool}',
                                    'exit_code': 1,
                                    'version': f'not {tool}',
                                }[drift]
                            errors = parity.differences(self.manifest, actual, role, job,
                                                       gnu_test_sha256='package-qualified-test')
                            self.assertTrue(any(tool in error for error in errors), errors)

    def test_debugging_tools_accept_distribution_versions(self):
        versions = {
            'gdb': ('GNU gdb (Ubuntu 17.1-2ubuntu1) 17.1', 'GNU gdb (Debian 13.1-3) 13.1'),
            'eu-stack': ('eu-stack (elfutils) 0.194', 'eu-stack (elfutils) 0.190'),
        }
        for tool, outputs in versions.items():
            for role in ('build-server', 'boat', 'tenant'):
                for job in (False, True):
                    for version in outputs:
                        with self.subTest(tool=tool, role=role, job=job, version=version):
                            actual = self.observed(role, job=True) if job else self.observed_host(role)
                            actual['syscalls']['clone3.invalid']['errno'] = errno.ENOSYS if job else errno.EINVAL
                            actual['tools'][tool]['version'] = version
                            self.assertEqual([], parity.differences(self.manifest, actual, role, job,
                                                                   gnu_test_sha256='package-qualified-test'))

    def test_cmake_is_required_on_every_linux_role(self):
        self.assertIn('cmake', self.manifest['apt_packages']['required'])
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role):
                actual = self.observed_host(role)
                self.assertEqual([], parity.differences(self.manifest, actual, role=role))
                del actual['apt_packages']['cmake']
                self.assertIn('missing apt package: cmake',
                              parity.differences(self.manifest, actual, role=role))

    def test_cmake_is_required_on_every_linux_host_and_job_path(self):
        self.assertIn('cmake', self.manifest['tools'])
        self.assertEqual('/usr/bin/cmake', self.manifest['tools']['cmake']['path'])
        for role in ('build-server', 'boat', 'tenant'):
            for job in (False, True):
                for drift in ('missing', 'path', 'exit_code', 'version'):
                    with self.subTest(role=role, job=job, drift=drift):
                        actual = self.observed(role, job=True) if job else self.observed_host(role)
                        actual['syscalls']['clone3.invalid']['errno'] = errno.ENOSYS if job else errno.EINVAL
                        self.assertEqual([], parity.differences(self.manifest, actual, role, job,
                                                               gnu_test_sha256='package-qualified-test'))
                        if drift == 'missing':
                            actual['tools']['cmake'] = None
                        else:
                            actual['tools']['cmake'][drift] = {
                                'path': '/usr/local/bin/cmake',
                                'exit_code': 1,
                                'version': 'not cmake',
                            }[drift]
                        errors = parity.differences(self.manifest, actual, role, job,
                                                   gnu_test_sha256='package-qualified-test')
                        self.assertTrue(any('cmake' in error for error in errors), errors)

    def test_cmake_accepts_distribution_versions(self):
        for role in ('build-server', 'boat', 'tenant'):
            for job in (False, True):
                for version in ('cmake version 3.28.3', 'cmake version 3.31.6', 'cmake version 4.2.3'):
                    with self.subTest(role=role, job=job, version=version):
                        actual = self.observed(role, job=True) if job else self.observed_host(role)
                        actual['syscalls']['clone3.invalid']['errno'] = errno.ENOSYS if job else errno.EINVAL
                        actual['tools']['cmake']['version'] = version
                        self.assertEqual([], parity.differences(self.manifest, actual, role, job,
                                                               gnu_test_sha256='package-qualified-test'))

    def test_python3_pil_is_required_on_every_linux_role(self):
        self.assertIn('python3-pil', self.manifest['apt_packages']['required'])
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role):
                actual = self.observed_host(role)
                self.assertEqual([], parity.differences(self.manifest, actual, role=role))
                del actual['apt_packages']['python3-pil']
                self.assertIn('missing apt package: python3-pil',
                              parity.differences(self.manifest, actual, role=role))

    def test_alsa_dev_and_pkg_config_are_required_on_every_linux_role(self):
        for package in ('libasound2-dev', 'pkg-config'):
            self.assertIn(package, self.manifest['apt_packages']['required'])
            for role in ('build-server', 'boat', 'tenant'):
                with self.subTest(package=package, role=role):
                    actual = self.observed_host(role)
                    self.assertEqual([], parity.differences(self.manifest, actual, role=role))
                    del actual['apt_packages'][package]
                    self.assertIn(f'missing apt package: {package}',
                                  parity.differences(self.manifest, actual, role=role))

    def test_zip_is_required_on_every_linux_role(self):
        # Release packaging scripts shell out to `zip`, so every Linux job
        # image carries it next to `unzip`.
        self.assertIn('zip', self.manifest['apt_packages']['required'])
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role):
                actual = self.observed_host(role)
                self.assertEqual([], parity.differences(self.manifest, actual, role=role))
                del actual['apt_packages']['zip']
                self.assertIn('missing apt package: zip',
                              parity.differences(self.manifest, actual, role=role))

    def test_gnome_keyring_is_required_on_every_linux_role(self):
        # Keyring tests start a throwaway Secret Service under a temporary
        # HOME with dbus-run-session and gnome-keyring-daemon, so every Linux
        # job image carries gnome-keyring.
        self.assertIn('gnome-keyring', self.manifest['apt_packages']['required'])
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role):
                actual = self.observed_host(role)
                self.assertEqual([], parity.differences(self.manifest, actual, role=role))
                del actual['apt_packages']['gnome-keyring']
                self.assertIn('missing apt package: gnome-keyring',
                              parity.differences(self.manifest, actual, role=role))

    def test_python3_venv_is_required_only_on_boat_and_tenant_roles(self):
        manifest = self.manifest
        self.assertNotIn('python3-venv', manifest['apt_packages']['required'])
        self.assertNotIn('python3-venv', manifest['apt_packages']['by_role']['build-server'])
        for role in ('boat', 'tenant'):
            with self.subTest(role=role):
                self.assertIn('python3-venv', manifest['apt_packages']['by_role'][role])
                actual = self.observed_host(role)
                self.assertEqual([], parity.differences(manifest, actual, role=role))
                del actual['apt_packages']['python3-venv']
                self.assertIn('missing apt package: python3-venv',
                              parity.differences(manifest, actual, role=role))

    def test_musl_gcc_is_required_on_every_linux_host_and_job_path(self):
        self.assertIn('musl-gcc', self.manifest['tools'])
        self.assertEqual('/usr/bin/musl-gcc', self.manifest['tools']['musl-gcc']['path'])
        for role in ('build-server', 'boat', 'tenant'):
            for job in (False, True):
                for drift in ('missing', 'path', 'exit_code', 'version'):
                    with self.subTest(role=role, job=job, drift=drift):
                        actual = self.observed(role, job=True) if job else self.observed_host(role)
                        actual['syscalls']['clone3.invalid']['errno'] = errno.ENOSYS if job else errno.EINVAL
                        self.assertEqual([], parity.differences(self.manifest, actual, role, job,
                                                               gnu_test_sha256='package-qualified-test'))
                        if drift == 'missing':
                            actual['tools']['musl-gcc'] = None
                        else:
                            actual['tools']['musl-gcc'][drift] = {
                                'path': '/usr/local/bin/musl-gcc',
                                'exit_code': 1,
                                'version': 'not a compiler',
                            }[drift]
                        errors = parity.differences(self.manifest, actual, role, job,
                                                   gnu_test_sha256='package-qualified-test')
                        self.assertTrue(any('musl-gcc' in error for error in errors), errors)

    def test_musl_gcc_accepts_distribution_compiler_versions(self):
        for role, version in (
                ('build-server', 'x86_64-linux-gnu-gcc (Ubuntu 15.2.0-13ubuntu3) 15.2.0'),
                ('boat', 'x86_64-linux-gnu-gcc (Ubuntu 13.2.0-23ubuntu4) 13.2.0'),
                ('tenant', 'x86_64-linux-gnu-gcc (Debian 14.2.0-19) 14.2.0')):
            with self.subTest(role=role):
                actual = self.observed(role, job=True)
                actual['tools']['musl-gcc']['version'] = version
                self.assertTrue(self.report(actual, role=role, job=True)['passed'])

    def test_build_server_job_visible_tools_are_in_the_catalogue(self):
        actual = self.observed()
        actual['local_bin_entries'].extend(
            ('bun-1.3.14', 'bun-1.4.2', 'node22', 'corepack', 'npx', 'pn', 'pnpx', 'pnx'))
        errors = self.report(actual)['errors']
        self.assertFalse(errors, errors)

    def test_uncatalogued_local_bin_entries_fail_except_host_services(self):
        actual = self.observed()
        actual['local_bin_entries'].extend(
            ('unlisted-tool', 'motor-host-agent', 'firecracker-worker', 'jailer-worker', 'firecracker', 'jailer'))
        errors = self.report(actual)['errors']
        inventory_errors = [error for error in errors if error.startswith('uncatalogued job-visible /usr/local/bin entries:')]
        self.assertEqual(['uncatalogued job-visible /usr/local/bin entries: firecracker, jailer, unlisted-tool'],
                         inventory_errors)

    def test_local_bin_capture_includes_only_executable_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            executable = root / 'visible'
            executable.write_text('#!/bin/sh\nexit 0\n')
            executable.chmod(0o755)
            (root / 'non-executable').write_text('data')
            (root / 'directory').mkdir()
            (root / 'visible-link').symlink_to(executable)
            self.assertEqual(['visible', 'visible-link'], parity.local_bin_entries(root))

    def test_readonly_rustup_and_exact_job_path_are_checked(self):
        actual = self.observed()
        actual['mountinfo'] = actual['mountinfo'].replace('ro -', 'rw -')
        self.assertIn('job rustup home is not mounted read-only', self.report(actual, job=True)['errors'])
        actual = self.observed()
        actual['job_environment']['PATH'] = '/usr/local/bin:/usr/bin:/bin'
        self.assertFalse(self.report(actual, job=True)['passed'])

    def switched_on(self, role):
        """`role`'s job as it measures with the remote cache on."""
        actual = self.observed(role, job=True)
        baseline = dict(actual['job_environment'])
        actual['job_environment'].update(parity.remote_cache_environment.environment(role))
        if role == 'build-server':
            # The supervisor stays the wrapper and starts the runner's sccache.
            actual['job_environment'].update(RUSTC_WRAPPER=baseline['RUSTC_WRAPPER'],
                                             PATH='/motor-tools:' + baseline['PATH'])
            actual['compile_wrapper'].update(supervisor_cache='/motor-tools/sccache')
        else:
            # The runner's own sccache is the wrapper; there is no supervisor
            # file or backend beside it.
            actual['compile_wrapper'].update(
                resolved='/motor-tools/sccache', supervisor_cache=None, backend=None,
                backend_readonly=None, wrapper_readonly=True)
        return actual

    def test_every_role_qualifies_in_both_switch_states(self):
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role, state='off'):
                self.assertEqual([], self.report(self.observed(role, job=True), job=True, role=role)['errors'])
            with self.subTest(role=role, state='on'):
                report = self.report(self.switched_on(role), job=True, role=role, remote_cache_on=True)
                self.assertEqual([], report['errors'])
                self.assertTrue(report['remote_cache'])

    def test_switch_state_is_part_of_the_job_contract(self):
        # Leftovers of the other state are drift, not accepted extras, and the
        # remote delta is required only while the cache is on.
        for role in ('build-server', 'boat', 'tenant'):
            with self.subTest(role=role, state='on'):
                report = self.report(self.observed(role, job=True), job=True, role=role,
                                     remote_cache_on=True)
                self.assertFalse(report['passed'])
                self.assertIn("job SCCACHE_S3_RW_MODE: expected 'READ_ONLY'",
                              '\n'.join(report['errors']))
                if role != 'build-server':
                    self.assertIn('job RUSTC_WRAPPER: expected', '\n'.join(report['errors']))
            with self.subTest(role=role, state='off'):
                report = self.report(self.switched_on(role), job=True, role=role)
                self.assertFalse(report['passed'])
                # The delta's variables are not part of the switch-off contract.
                self.assertIn('job SCCACHE_S3_RW_MODE: expected None', '\n'.join(report['errors']))
                self.assertIn('job SCCACHE_S3_USE_SSL: expected None', '\n'.join(report['errors']))

    def test_switch_on_role_markers_are_checked(self):
        # The bucket and region come from the provisioning generation, so the
        # comparison pins them to the role's declared placeholder rather than
        # to a value this repository could not know.
        for role in ('build-server', 'boat', 'tenant'):
            for field, value in (('SCCACHE_ENDPOINT', 'http://127.0.0.1:1'),
                                 ('SCCACHE_BUCKET', 'other-bucket'),
                                 ('SCCACHE_S3_RW_MODE', 'READ_WRITE')):
                with self.subTest(role=role, field=field):
                    actual = self.switched_on(role)
                    actual['job_environment'][field] = value
                    report = self.report(actual, job=True, role=role, remote_cache_on=True)
                    self.assertIn('job ' + field + ': expected', '\n'.join(report['errors']))
            # No role keeps a cache on disk, so sccache has only one level.
            self.assertNotIn('SCCACHE_MULTILEVEL_CHAIN', self.switched_on(role)['job_environment'])
            actual = self.switched_on(role)
            actual['compile_wrapper']['resolved'] = '/srv/build/cargo-home/bin/sccache'
            report = self.report(actual, job=True, role=role, remote_cache_on=True)
            self.assertIn('compiler wrapper resolution', '\n'.join(report['errors']))
            actual = self.switched_on(role)
            actual['compile_wrapper']['wrapper_readonly'] = False
            report = self.report(actual, job=True, role=role, remote_cache_on=True)
            self.assertIn('compiler cache wrapper_readonly', '\n'.join(report['errors']))

    def test_switch_on_capture_collects_the_remote_variables(self):
        def capture(remote_cache_on):
            # The capture records the process environment of the job it runs
            # in. This test gives it one it controls, so the host's own cache
            # settings and wrapper never decide the result.
            environment = self.hermetic({
                'PATH': self.manifest['job_environment_by_role']['boat']['PATH'],
            })
            with patch.object(parity, 'output', return_value='stub'), \
                 patch.object(parity.Path, 'iterdir', return_value=iter(())), \
                 patch.object(parity.Path, 'glob', return_value=iter(())), \
                 patch.object(parity.shutil, 'which', return_value=None), \
                 patch.object(parity.os, 'environ', environment), \
                 patch.object(parity, 'runtime_capture', return_value={}), \
                 patch.object(parity.syscall_surface, 'capture', return_value={}):
                return parity.capture(parity.role_manifest(self.manifest, 'boat', True),
                                      job=True, role='boat', remote_cache_on=remote_cache_on)

        on, off = capture(True), capture(False)
        translated = {name: parity.remote_cache_environment.expand(value)
                      for name, value in parity.remote_cache_environment.JOB_ENVIRONMENT_BY_ROLE['boat'].items()}
        for name in translated:
            self.assertIn(name, on['job_environment'])
        # RUSTC_WRAPPER is a Boat baseline name that is absent (None) with the
        # switch off; every other remote name does not appear at all until it
        # is on.
        self.assertIsNone(off['job_environment']['RUSTC_WRAPPER'])
        declared = {**self.manifest['job_environment'],
                    **self.manifest['job_environment_by_role']['boat']}
        for name in set(translated) - set(declared):
            self.assertNotIn(name, off['job_environment'])
        # The capture resolves the wrapper the runner installs from PATH.
        self.assertIn('compile_wrapper', on)

    def test_boat_cache_artifact_hashes_bind_the_build_record_to_live_binaries(self):
        actual = self.observed('boat')
        actual['sccache_artifacts'] = {'inputs_sha256': self.manifest['sccache']['inputs_sha256'], 'binaries': {
            name: actual['cargo_binaries'][name]['sha256'] for name in self.manifest['sccache']['build_server_sha256']}}
        self.assertEqual(parity.differences(self.manifest, actual, role='boat'), [])
        actual['cargo_binaries']['sccache']['sha256'] = 'replaced-after-build'
        self.assertTrue(any('sccache built artifact hash' in error for error in parity.differences(self.manifest, actual, role='boat')))

    def test_unpinned_versions_and_inconsistent_components_are_refused(self):
        manifest = copy.deepcopy(self.manifest)
        manifest['tools']['bun']['version'] = 'latest'
        with self.assertRaisesRegex(ValueError, 'unpinned version: bun'):
            parity.validate(manifest)
        manifest = copy.deepcopy(self.manifest)
        manifest['rust_toolchains']['1.99.0-x86_64-unknown-linux-gnu']['targets'].remove('wasm32-unknown-unknown')
        with self.assertRaisesRegex(ValueError, 'targets and components disagree'):
            parity.validate(manifest)

    def test_check_cli_returns_nonzero_on_drift(self):
        with patch.object(parity.sys, 'argv', ['toolchain-parity.py', '--check']), \
             patch.object(parity, 'check', return_value={'passed': False, 'errors': ['missing target']}), \
             contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(parity.main(), 1)
        self.assertFalse(json.loads(out.getvalue())['passed'])

    def test_capture_cli_measures_the_tools_the_manifest_names(self):
        seen = []
        with patch.object(parity.sys, 'argv', ['toolchain-parity.py', '--capture']), \
             patch.object(parity, 'capture', side_effect=lambda manifest=None, job=False, role=None, **_: seen.append(manifest) or {}), \
             contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(parity.main(), 0)
        self.assertEqual(1, len(seen))
        self.assertIn('bun-1.3.14', seen[0]['tools'])
        self.assertIn('bun-1.4.2', seen[0]['tools'])

    def test_versioned_bun_archives_require_pinned_versions_and_layouts(self):
        parity.validate(self.manifest)
        for name in ('bun-1.3.14', 'bun-1.4.2'):
            for field, value, error in (
                    ('version', 'latest', 'unpinned version'),
                    ('version', '1.0.0', 'invalid archive install layout'),
                    ('path', '/usr/local/bin/bun', 'invalid archive install layout'),
                    ('sha256', 'latest', 'invalid pinned archive'),
                    ('url', 'https://example.com/bun.zip', 'invalid pinned archive'),
                    ('format', 'tar.xz', 'invalid archive install layout'),
                    ('install_dir', '/usr/local/lib/bun', 'invalid archive install layout'),
                    ('install_path', 'bun', 'invalid archive install layout'),
                    ('archive_path', 'bun', 'invalid Bun archive binary')):
                with self.subTest(name=name, field=field, value=value):
                    manifest = copy.deepcopy(self.manifest)
                    spec = manifest['tools'][name]
                    (spec if field in ('version', 'path') else spec['archive'])[field] = value
                    with self.assertRaisesRegex(ValueError, error + ': ' + name):
                        parity.validate(manifest)

    def test_capture_cli_honors_tenant_and_job_without_rewriting_path(self):
        with patch.object(parity.sys, 'argv', ['toolchain-parity.py', '--capture', '--job', '--role', 'tenant']), \
             patch.object(parity, 'capture', return_value={}) as capture, \
             contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(0, parity.main())
        self.assertEqual('/tenant/cargo-home', capture.call_args.args[0]['cargo_home'])
        # The switch state is passed through; it defaults to the switch-off
        # contract, which is what this command line asks for.
        self.assertEqual({'job': True, 'role': 'tenant', 'remote_cache_on': False}, capture.call_args.kwargs)

    def test_check_cli_fails_when_git_version_differs_from_the_server(self):
        actual = self.observed()
        actual['tools']['git']['version'] = 'git version 2.43.0'
        with patch.object(parity.sys, 'argv', ['toolchain-parity.py', '--check']), \
             patch.object(parity, 'capture', return_value=actual), \
             contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(parity.main(), 1)
        self.assertEqual(["git version: expected 'git version 2.53.0', observed 'git version 2.43.0'"],
                         json.loads(out.getvalue())['errors'])

    def test_boat_git_is_the_servers_release_ahead_of_the_distribution_git(self):
        self.assertEqual([], self.report(self.observed('boat'), job=True, role='boat')['errors'])
        actual = self.observed('boat')
        actual['tools']['git'].update(version='git version 2.43.0')
        self.assertEqual(["git version: expected 'git version 2.53.0', observed 'git version 2.43.0'"],
                         self.report(actual, job=True, role='boat')['errors'])
        # Ubuntu's own git found first: wrong directory and not the pinned build.
        actual = self.observed('boat')
        actual['tools']['git'].update(path='/usr/bin/git', realpath='/usr/bin/git', version='git version 2.43.0')
        errors = self.report(actual, job=True, role='boat')['errors']
        self.assertIn("git path: expected '/usr/local/bin/git', observed '/usr/bin/git'", errors)
        self.assertIn('git: wrong resolved executable path', errors)

    def test_boat_wasm_opt_must_match_the_build_server_major_version(self):
        actual = self.observed('boat')
        self.assertEqual([], self.report(actual, job=True, role='boat')['errors'])
        actual['tools']['wasm-opt']['version'] = 'wasm-opt version 120 (version_120)'
        self.assertEqual([], self.report(actual, job=True, role='boat')['errors'])
        actual['tools']['wasm-opt']['version'] = 'wasm-opt version 116'
        self.assertEqual(["wasm-opt major version: expected '120', observed '116'"],
                         self.report(actual, job=True, role='boat')['errors'])

    def test_binaryen_source_pin_and_install_layout_are_versioned_together(self):
        parity.validate(self.manifest)
        for change in ({'version': 'wasm-opt version 121'},
                       {'source': dict(self.manifest['tools']['wasm-opt']['source'], sha256='latest')},
                       {'source': dict(self.manifest['tools']['wasm-opt']['source'], install_dir='/usr/local/lib')}):
            with self.subTest(change=change):
                manifest = copy.deepcopy(self.manifest)
                manifest['tools']['wasm-opt'].update(change)
                with self.assertRaisesRegex(ValueError, 'Binaryen'):
                    parity.validate(manifest)

    def test_pnpm_release_pin_names_the_registry_archive_and_its_commands(self):
        parity.validate(self.manifest)
        pnpm = self.manifest['tools']['pnpm']
        self.assertEqual(pnpm['source']['package'], 'pnpm@' + pnpm['version'])
        self.assertEqual(pnpm['layout']['root'], '/usr/local/lib/node_modules/pnpm')
        # The images install this release themselves; a pin that names another
        # package, a different registry or no integrity must not be range-checked
        # into acceptance.
        for change in ({'package': 'pnpm@11.2.0'},
                       {'registry': 'https://mirror.example/'},
                       {'sha512': 'latest'},
                       {'sha512': pnpm['source']['sha512'][:-4]},
                       {}):
            with self.subTest(change=change):
                manifest = copy.deepcopy(self.manifest)
                manifest['tools']['pnpm']['source'] = {**pnpm['source'], **change} if change else {}
                with self.assertRaisesRegex(ValueError, 'pnpm'):
                    parity.validate(manifest)

    def test_every_pnpm_command_must_be_an_alias_into_the_package_tree(self):
        parity.validate(self.manifest)
        self.assertEqual([name for name in parity.PNPM_COMMANDS], ['pnpm', 'pn', 'pnpx', 'pnx'])
        changes = {'pn': {'version_from': None},
                   'pnpx': {'realpath_suffix': '/lib/node_modules/corepack/dist/pnpx.js'},
                   'pnx': {'path': '/usr/bin/pnx'}}
        for name, change in changes.items():
            with self.subTest(command=name):
                manifest = copy.deepcopy(self.manifest)
                for key, value in change.items():
                    if value is None:
                        manifest['tools'][name].pop(key)
                    else:
                        manifest['tools'][name][key] = value
                with self.assertRaisesRegex(ValueError, 'pnpm command'):
                    parity.validate(manifest)
        with self.subTest(command='missing'):
            manifest = copy.deepcopy(self.manifest)
            del manifest['tools']['pnx']
            with self.assertRaisesRegex(ValueError, 'pnpm command'):
                parity.validate(manifest)
        with self.subTest(layout='unknown command'):
            manifest = copy.deepcopy(self.manifest)
            manifest['tools']['pnpm']['layout']['commands'].append('/usr/local/bin/pn2')
            with self.assertRaisesRegex(ValueError, 'pnpm install layout'):
                parity.validate(manifest)

    def test_git_source_pin_follows_the_measured_version(self):
        parity.validate(self.manifest)
        for change in ({'version': 'git version 2.54.0'}, {'version': 'git version 2.53'},
                       {'source': dict(self.manifest['tools']['git']['source'], sha256='latest')},
                       {'source': dict(self.manifest['tools']['git']['source'], install_dir='/usr/local')},
                       {'source': dict(self.manifest['tools']['git']['source'], build_packages=[])},
                       {'path_by_role': {'boat': '/usr/bin/git'}}):
            with self.subTest(change=change):
                manifest = copy.deepcopy(self.manifest)
                manifest['tools']['git'].update(change)
                with self.assertRaisesRegex(ValueError, 'git'):
                    parity.validate(manifest)


class GoToolchainTests(unittest.TestCase):
    def setUp(self):
        self.manifest = json.loads(parity.MANIFEST.read_text())
        self.go = parity.go_toolchain
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / 'usr/local/bin').mkdir(parents=True)
        self.local = self.root / 'usr/local'

    @contextlib.contextmanager
    def installer(self, downloaded=None, *, unowned=None):
        archive = self.archive()
        self.manifest['tools']['go']['source']['sha256'] = hashlib.sha256(archive).hexdigest()
        lstat = Path.lstat

        def image_metadata(path):
            info = list(lstat(path))
            info[4:6] = (123, 123) if path == unowned else (0, 0)
            return os.stat_result(info)

        with patch.object(self.go.os, 'geteuid', return_value=0), \
             patch.object(Path, 'lstat', image_metadata), \
             patch.object(self.go.urllib.request, 'urlopen',
                          side_effect=lambda *a, **k: io.BytesIO(archive if downloaded is None else downloaded)) as download:
            yield download

    def archive(self):
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode='w:gz') as bundle:
            for name in ('go', 'go/bin'):
                entry = tarfile.TarInfo(name)
                entry.type, entry.mode, entry.uid, entry.gid = tarfile.DIRTYPE, 0o775, 123, 123
                bundle.addfile(entry)
            for name in ('go', 'gofmt'):
                entry = tarfile.TarInfo('go/bin/' + name)
                entry.mode, entry.uid, entry.gid, entry.size = 0o6755, 123, 123, len(name)
                bundle.addfile(entry, io.BytesIO(name.encode()))
            link = tarfile.TarInfo('go/compiler')
            link.type, link.linkname = tarfile.SYMTYPE, 'bin/go'
            bundle.addfile(link)
        return stream.getvalue()

    def test_bad_go_checksum_stops_before_opening_the_archive(self):
        with self.installer(downloaded=b'tampered'), patch.object(self.go.tarfile, 'open') as extract:
            with self.assertRaisesRegex(ValueError, 'Go archive SHA-256 mismatch'):
                self.go.install(self.manifest, self.root)
        extract.assert_not_called()
        self.assertEqual(['bin'], sorted(path.name for path in (self.root / 'usr/local').iterdir()))

    def test_verified_go_archive_installs_a_fresh_nonwritable_tree_and_exact_aliases(self):
        with self.installer() as download:
            self.go.install(self.manifest, self.root)
            with self.assertRaisesRegex(FileExistsError, 'refusing to overlay'):
                self.go.install(self.manifest, self.root)
        download.assert_called_once_with('https://go.dev/dl/go1.27.5.linux-amd64.tar.gz', timeout=60)
        for name in ('go', 'gofmt'):
            self.assertEqual(f'/usr/local/go/bin/{name}', os.readlink(self.local / 'bin' / name))
            path = self.local / 'go/bin' / name
            self.assertEqual(name, path.read_text())
            self.assertEqual(os.getuid(), path.stat().st_uid)
            self.assertEqual(0o755, path.stat().st_mode & 0o7777)
        self.assertEqual(0, (self.local / 'go').stat().st_mode & 0o022)

    def test_boat_reuses_the_complete_verified_tree_without_replacing_it(self):
        with self.installer() as download:
            self.go.install(self.manifest, self.root, reuse_verified=True)
            paths = [self.local / name for name in ('go', 'go/bin/go', 'go/compiler', 'bin/go', 'bin/gofmt')]
            original = [path.lstat().st_ino for path in paths]
            self.go.install(self.manifest, self.root, reuse_verified=True)
            self.assertEqual(original, [path.lstat().st_ino for path in paths])
        self.assertEqual(2, download.call_count)
        self.assertEqual(['bin', 'go'], sorted(path.name for path in self.local.iterdir()))

    def test_boat_reuse_rejects_different_unsafe_or_partial_installations_without_repair(self):
        tree, binary, link, alias = [self.local / name for name in ('go', 'go/bin/go', 'go/compiler', 'bin/go')]
        with self.installer():
            self.go.install(self.manifest, self.root)

        with self.installer(downloaded=b'tampered'):
            with self.assertRaisesRegex(ValueError, 'Go archive SHA-256 mismatch'):
                self.go.install(self.manifest, self.root, reuse_verified=True)
        with self.installer(unowned=binary):
            with self.assertRaisesRegex(ValueError, 'unsafe ownership or permissions'):
                self.go.install(self.manifest, self.root, reuse_verified=True)

        with self.installer():
            binary.chmod(0o775)
            with self.assertRaisesRegex(ValueError, 'unsafe ownership or permissions'):
                self.go.install(self.manifest, self.root, reuse_verified=True)
            self.assertEqual(0o775, binary.stat().st_mode & 0o7777)
            binary.chmod(0o700)
            with self.assertRaisesRegex(ValueError, 'type or mode'):
                self.go.install(self.manifest, self.root, reuse_verified=True)
            binary.chmod(0o755)

            binary.write_text('xx')
            with self.assertRaisesRegex(ValueError, 'contents differ'):
                self.go.install(self.manifest, self.root, reuse_verified=True)
            self.assertEqual('xx', binary.read_text())
            binary.write_text('go')

            extra = tree / 'unexpected'
            extra.touch()
            with self.assertRaisesRegex(ValueError, 'different entries'):
                self.go.install(self.manifest, self.root, reuse_verified=True)
            self.assertTrue(extra.exists())
            extra.unlink()

            link.unlink()
            link.write_text('go')
            with self.assertRaisesRegex(ValueError, 'type or mode'):
                self.go.install(self.manifest, self.root, reuse_verified=True)
            link.unlink()
            link.symlink_to('bin/gofmt')
            with self.assertRaisesRegex(ValueError, 'symlink target differs'):
                self.go.install(self.manifest, self.root, reuse_verified=True)
            self.assertEqual('bin/gofmt', os.readlink(link))
            link.unlink()
            link.symlink_to('bin/go')

            alias.unlink()
            with self.assertRaises(FileNotFoundError):
                self.go.install(self.manifest, self.root, reuse_verified=True)
            self.assertFalse(os.path.lexists(alias))
            alias.symlink_to('/usr/local/go/bin/gofmt')
            with self.assertRaisesRegex(ValueError, 'alias differs'):
                self.go.install(self.manifest, self.root, reuse_verified=True)
            self.assertEqual('/usr/local/go/bin/gofmt', os.readlink(alias))
        self.assertEqual(['bin', 'go'], sorted(path.name for path in self.local.iterdir()))

    def test_probe_uses_offline_private_scratch_and_formats_builds_and_tests_as_job_user(self):
        def resolve(path):
            return Path('/usr/local/go/bin') / path.name

        def run(args, cwd, env, **kwargs):
            temporary = Path(env['TMPDIR'])
            self.assertNotEqual(cwd, temporary, 'Go ignores go.mod at the system temp root')
            self.assertEqual(temporary, cwd.parent)
            self.assertEqual(self.root, temporary.parent)
            self.assertEqual(temporary, Path(env['HOME']))
            self.assertFalse((temporary / 'go.mod').exists())
            for name in ('GOPATH', 'GOMODCACHE', 'GOCACHE'):
                self.assertEqual(temporary, Path(env[name]).parent)
                self.assertNotEqual(cwd, Path(env[name]))
            self.assertNotIn('GOROOT', env)
            self.assertEqual('local', env['GOTOOLCHAIN'])
            self.assertEqual('off', env['GOPROXY'])
            self.assertEqual('off', env['GOSUMDB'])
            self.assertEqual('off', env['GOWORK'])
            self.assertEqual('off', env['GOENV'])
            self.assertEqual('3', env['GOMAXPROCS'])
            if args == ('gofmt', '-w', 'main.go', 'main_test.go'):
                self.assertTrue((cwd / 'main_test.go').is_file())
                self.assertEqual('module example.invalid/imagecheck\n\ngo 1.27.5\n', (cwd / 'go.mod').read_text())
                source = cwd / 'main.go'
                source.write_text(source.read_text().replace('{return strings.ToUpper(s)}', '{ return strings.ToUpper(s) }'))
            outputs = {('go', 'version'): 'go version go1.27.5 linux/amd64',
                       ('go', 'env', 'GOROOT'): '/usr/local/go'}
            return subprocess.CompletedProcess(args, 0, stdout=outputs.get(args, ''))

        with patch.dict(os.environ, {'TMPDIR': str(self.root), 'PATH': '/usr/local/bin:/usr/bin', 'GOMAXPROCS': '3',
                                     'GOTOOLCHAIN': 'auto', 'GOROOT': '/other', 'GOCACHE': '/shared'}), \
             patch.object(self.go.os, 'geteuid', return_value=999), \
             patch.object(self.go.shutil, 'which', side_effect=lambda name, **_: '/usr/local/bin/' + name), \
             patch.object(Path, 'resolve', resolve), patch.object(self.go.subprocess, 'run', side_effect=run) as execute:
            self.assertEqual({'passed': True, 'version': 'go version go1.27.5 linux/amd64'}, self.go.probe(self.manifest))
        self.assertEqual([('go', 'version'), ('go', 'env', 'GOROOT'), ('gofmt', '-w', 'main.go', 'main_test.go'),
                          ('go', 'build', '-o', 'imagecheck', '.'), ('go', 'test', '-count=1', '.')],
                         [call.args[0] for call in execute.call_args_list])
        self.assertEqual(['usr'], sorted(path.name for path in self.root.iterdir()))

    def test_probe_refuses_to_build_as_root_or_with_shadow_go(self):
        with patch.object(self.go.subprocess, 'run') as run:
            with patch.object(self.go.os, 'geteuid', return_value=0):
                self.assertIn('unprivileged job user', self.go.probe(self.manifest)['error'])
            with patch.object(self.go.os, 'geteuid', return_value=999), \
                 patch.object(self.go.shutil, 'which', return_value='/home/ubuntu/.bun/bin/go'):
                self.assertIn('pinned Go tool on the job PATH', self.go.probe(self.manifest)['error'])
        run.assert_not_called()

    def job_layout(self, *, fixed=False):
        checkout = self.root / 'checkout'
        (checkout / 'target').mkdir(parents=True)
        (checkout / '.git').mkdir()
        (checkout / 'subdir').mkdir()
        tool_root, bin_dir = self.local / 'go', self.local / 'bin'
        (tool_root / 'bin').mkdir(parents=True)
        self.manifest['tools']['go']['source']['install_dir'] = str(tool_root)
        for name in ('go', 'gofmt'):
            executable = tool_root / 'bin' / name
            executable.touch(mode=0o755)
            (bin_dir / name).symlink_to(executable)
            self.manifest['tools'][name].update(path=str(bin_dir / name), realpath=str(executable))
        environment = {'PATH': str(bin_dir), 'TMPDIR': str(self.root), 'GOTOOLCHAIN': 'local', 'GOMAXPROCS': '2'}
        if fixed:
            # A second path to the same checkout and target models the runner's
            # caller-path bind without needing a privileged mount in the test.
            alias = self.root / 'caller'
            alias.symlink_to(checkout, target_is_directory=True)
            environment['MOTOR_CALLER_WORKSPACE'] = str(alias)
        else:
            alias = checkout
        go = alias / 'target/.go'
        environment.update(GOPATH=str(go), GOCACHE=str(go / 'build'), GOMODCACHE=str(go / 'pkg/mod'))
        return checkout / 'subdir', tool_root, bin_dir, environment

    @contextlib.contextmanager
    def job_process(self, layout, *, denied=None, granted=None):
        cwd, tool_root, bin_dir, environment = layout
        access = os.access

        def image_access(path, mode, **kwargs):
            if Path(path).is_relative_to(self.local):
                self.assertTrue(kwargs.get('effective_ids'))
                return path == granted if mode == os.W_OK else path != denied
            return access(path, mode, **kwargs)

        with patch.dict(os.environ, environment, clear=True), patch.object(Path, 'cwd', return_value=cwd), \
             patch.object(self.go, 'ROOT', tool_root), patch.object(self.go, 'BIN', bin_dir), \
             patch.object(self.go.os, 'geteuid', return_value=999), \
             patch.object(self.go.os, 'sched_getaffinity', return_value={1, 3}), \
             patch.object(self.go.os, 'sysconf', return_value=2), \
             patch.object(self.go.shutil, 'which', side_effect=lambda name, **_: str(bin_dir / name)), \
             patch.object(self.go.os, 'access', side_effect=image_access):
            yield

    def test_real_boat_probe_builds_and_tests_with_the_actual_fixed_checkout_caches(self):
        layout = self.job_layout(fixed=True)
        source, tool_root, _, job_env = layout
        (source / 'go.mod').write_text('not a valid Go module')
        (source / 'main.go').write_text('not part of the fixture')

        def run(args, cwd, env, **kwargs):
            self.assertNotEqual(source, cwd)
            self.assertEqual(Path(env['TMPDIR']), cwd.parent)
            for name in ('GOPATH', 'GOCACHE', 'GOMODCACHE', 'GOMAXPROCS', 'GOTOOLCHAIN'):
                self.assertEqual(job_env[name], env[name], name)
            for name in ('GOPROXY', 'GOSUMDB', 'GOENV', 'GOWORK'):
                self.assertEqual('off', env[name], name)
            self.assertNotIn('GOFLAGS', env)
            if args[0] == 'gofmt':
                self.assertIn('module example.invalid/imagecheck', (cwd / 'go.mod').read_text())
                main = cwd / 'main.go'
                main.write_text(main.read_text().replace('{return strings.ToUpper(s)}', '{ return strings.ToUpper(s) }'))
            outputs = {('go', 'version'): self.manifest['tools']['go']['version'],
                       ('go', 'env', 'GOROOT'): str(tool_root)}
            return subprocess.CompletedProcess(args, 0, stdout=outputs.get(args, ''))

        with self.job_process(layout), patch.dict(os.environ, {'GOFLAGS': '-x', 'CARGO_BUILD_JOBS': '1'}), \
             patch.object(self.go.subprocess, 'run', side_effect=run) as execute:
            self.assertEqual({'passed': True, 'version': self.manifest['tools']['go']['version']},
                             self.go.probe(self.manifest, job=True, role='boat'))
        self.assertEqual([('go', 'version'), ('go', 'env', 'GOROOT'), ('gofmt', '-w', 'main.go', 'main_test.go'),
                          ('go', 'build', '-o', 'imagecheck', '.'), ('go', 'test', '-count=1', '.')],
                         [call.args[0] for call in execute.call_args_list])

    def test_real_job_probe_rejects_bad_cache_paths_toolchain_selection_and_concurrency(self):
        layout = self.job_layout()
        _, _, _, environment = layout
        with self.job_process(layout), patch.object(self.go.subprocess, 'run') as execute:
            self.assertEqual(environment['GOPATH'], self.go.job_environment('tenant')['GOPATH'])
            alternatives = {'GOTOOLCHAIN': 'auto', 'GOPATH': '/run/motor/target/.go',
                            'GOCACHE': environment['GOPATH'] + '/other', 'GOMODCACHE': '/shared/pkg/mod',
                            'GOMAXPROCS': '1'}
            for name, value in alternatives.items():
                for actual in (value, ''):
                    with self.subTest(variable=name, value=actual), patch.dict(os.environ, {name: actual}):
                        report = self.go.probe(self.manifest, job=True, role='tenant')
                        self.assertFalse(report['passed'])
                        self.assertIn(name, report['error'])
            with patch.object(self.go.os, 'sysconf', return_value=4):
                report = self.go.probe(self.manifest, job=True, role='boat')
                self.assertIn('expected 4 CPUs, affinity has 2', report['error'])
            Path(environment['GOPATH']).symlink_to(self.root, target_is_directory=True)
            self.assertIn('not a real directory', self.go.probe(self.manifest, job=True, role='tenant')['error'])
        execute.assert_not_called()

    def test_real_job_probe_refuses_unreadable_unsearchable_or_writable_go_tree(self):
        layout = self.job_layout()
        _, tree, _, _ = layout
        data = tree / 'src/example.go'
        data.parent.mkdir()
        data.touch()
        with patch.object(self.go.subprocess, 'run') as execute:
            for overrides, error in (({'denied': data}, 'not readable/searchable'),
                                     ({'denied': data.parent}, 'not readable/searchable'),
                                     ({'granted': data}, 'writable by the job'),
                                     ({'granted': tree}, 'writable by the job')):
                with self.subTest(overrides=overrides), self.job_process(layout, **overrides):
                    self.assertIn(error, self.go.probe(self.manifest, job=True, role='tenant')['error'])
        execute.assert_not_called()


class AndroidSdkTests(unittest.TestCase):
    android = parity.android_sdk

    def test_job_system_paths_match_the_runners_sandbox(self):
        source = (parity.HERE.parents[1] / 'crates/motor-runner/src/isolation.rs').read_text()
        body = source.split('const SYSTEM_READ_PATHS', 1)[1].split('= [', 1)[1].split('];', 1)[0]
        paths = [line.strip().strip('",') for line in body.splitlines() if line.strip().startswith('"')]
        self.assertEqual(tuple(paths), self.android.JOB_SYSTEM_PATHS)

    def install(self, root, manifest, archives):
        def fetch(url, timeout):
            return io.BytesIO(archives[url])
        with patch.object(self.android.urllib.request, 'urlopen', side_effect=fetch), \
             patch.dict(os.environ, {'TMPDIR': str(root)}), contextlib.redirect_stdout(io.StringIO()):
            return self.android.install(manifest, str(root / 'image'))

    def test_install_lays_out_every_package_and_refuses_other_bytes(self):
        manifest = json.loads(parity.MANIFEST.read_text())
        packages = manifest['tools']['android-sdk']['packages']
        archives = {}
        for name, package in packages.items():
            stream = io.BytesIO()
            with zipfile.ZipFile(stream, 'w') as bundle:
                prefix = package['archive_root'] + '/' if package['archive_root'] else ''
                entry = zipfile.ZipInfo(prefix + 'bin/tool')
                entry.create_system, entry.external_attr = 3, 0o100755 << 16
                bundle.writestr(entry, name)
            archives[package['url']] = stream.getvalue()
            package.update(size=len(stream.getvalue()), sha256=hashlib.sha256(stream.getvalue()).hexdigest())
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            sizes = self.install(root, manifest, archives)
            self.assertEqual(set(sizes), set(self.android.PACKAGES))
            sdk = root / 'image' / self.android.ROOT.lstrip('/')
            for name, package in packages.items():
                folder = sdk.joinpath(*name.split(';'))
                self.assertEqual((folder / 'bin/tool').read_text(), name)
                self.assertTrue(os.access(folder / 'bin/tool', os.X_OK))
                local = ElementTree.parse(folder / 'package.xml').getroot().find('localPackage')
                self.assertEqual(local.get('path'), name)
                self.assertEqual('.'.join(part.text for part in local.find('revision')), package['revision'])
            self.assertEqual((sdk / 'licenses/android-sdk-license').read_text(),
                             '\n24333f8a63b6825ea9c5514f83c2829b004d1fee')
            # Only the SDK is left: no archive and no half-unpacked package.
            self.assertEqual([path.name for path in sdk.parent.iterdir()], ['android-sdk'])
            self.assertEqual([path.name for path in root.iterdir()], ['image'])
            shutil.rmtree(root / 'image')
            packages['platform-tools']['sha256'] = '0' * 64
            with self.assertRaisesRegex(ValueError, 'SHA-256 or size mismatch: .*platform-tools'):
                self.install(root, manifest, archives)
            self.assertFalse(sdk.exists())

    def test_links_leaving_a_jobs_view_are_named(self):
        with tempfile.TemporaryDirectory() as temporary:
            image = os.path.realpath(temporary)
            root = Path(image, 'usr/lib/jvm')
            root.mkdir(parents=True)
            (root / 'inside').symlink_to('../jvm')
            (root / 'jvm.cfg').symlink_to('/etc/other/jvm.cfg')
            (root / 'escape').symlink_to('../../../srv/file')
            hidden = self.android.hidden_links(root, install_root=image)
            self.assertEqual([line.rsplit('/jvm/', 1)[1] for line in hidden],
                             ['escape -> ../../../srv/file', 'jvm.cfg -> /etc/other/jvm.cfg'])

    def test_installed_package_table_ignores_progress_and_headers(self):
        listing = ('[====] 25% Loading local repository...\rInstalled packages:\n'
                   '  Path               | Version | Description | Location\n'
                   '  -------            | ------- | -------     | -------\n'
                   '  build-tools;37.0.0 | 37.0.0  | Build-Tools | build-tools/37.0.0\n')
        self.assertEqual(self.android.installed_packages(listing), {'build-tools;37.0.0': '37.0.0'})

    def test_probe_refuses_missing_job_variables_and_folders(self):
        manifest = json.loads(parity.MANIFEST.read_text())
        with tempfile.TemporaryDirectory() as root:
            with patch.dict(os.environ, {'ANDROID_HOME': ''}):
                result = self.android.probe(manifest, job=True, install_root=root)
            self.assertEqual(result, {'passed': False,
                                      'error': 'missing or incorrect Android job variable: ANDROID_HOME'})
            result = self.android.probe(manifest, install_root=root)
            self.assertEqual(result, {'passed': False, 'error': 'ANDROID_HOME names no folder: ' + self.android.ROOT})


class LlvmMingwTests(unittest.TestCase):
    def tree(self, root):
        for name in ('bin', 'lib/clang/23/lib/windows', 'generic-w64-mingw32/include',
                     'aarch64-w64-mingw32/lib', 'i686-w64-mingw32/lib',
                     'x86_64-w64-mingw32/lib', 'armv7-w64-mingw32/lib', 'share'):
            (root / name).mkdir(parents=True, exist_ok=True)
        for name in ('clang-23', 'clang-target-wrapper.sh', 'llvm-ar', 'lld', 'llvm-objdump',
                     'llvm-rc', 'llvm-cvtres', 'clang-tidy'):
            path = root / 'bin' / name
            path.write_text('#!/bin/sh\nexit 0\n')
            path.chmod(0o755)
        for name, target in (('clang', 'clang-23'), ('aarch64-w64-mingw32-clang', 'clang-target-wrapper.sh'),
                             ('aarch64-w64-mingw32-ar', 'llvm-ar'), ('ld.lld', 'lld'),
                             ('x86_64-w64-mingw32-clang', 'clang-target-wrapper.sh')):
            (root / 'bin' / name).symlink_to(target)
        for name in ('libclang_rt.builtins-aarch64.a', 'libclang_rt.builtins-x86_64.a'):
            (root / 'lib/clang/23/lib/windows' / name).write_bytes(b'runtime')
        (root / 'generic-w64-mingw32/include/assert.h').write_text('/* CRT header */')
        (root / 'aarch64-w64-mingw32/include').symlink_to('../generic-w64-mingw32/include')

    def test_shared_installer_checks_digest_prunes_and_keeps_private_wrappers_for_both_images(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tree = root / 'release'
            self.tree(tree)
            archive = root / 'release.tar.xz'
            with tarfile.open(archive, 'w:xz') as bundle:
                bundle.add(tree, arcname='llvm-mingw-fixture')
            manifest = json.loads(parity.MANIFEST.read_text())
            spec = manifest['tools']['llvm-mingw']
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            spec['archive']['sha256'] = digest
            manifest['tools'] = {'llvm-mingw': spec}
            (root / 'toolchain.json').write_text(json.dumps(manifest))
            shutil.copy2(parity.HERE / 'llvm-mingw.py', root)
            script = root / 'install-tools.sh'
            script.write_text((parity.HERE / script.name).read_text().replace('/srv/build', str(root)))
            fake_bin = root / 'fake-bin'
            fake_bin.mkdir()
            curl = fake_bin / 'curl'
            curl.write_text('#!/usr/bin/env python3\nimport os, pathlib, shutil, sys\n'
                            'args = sys.argv[1:]\n'
                            'pathlib.Path(os.environ["CURL_LOG"]).write_text("downloaded")\n'
                            'shutil.copyfile(os.environ["ARCHIVE"], args[args.index("-o") + 1])\n')
            curl.chmod(0o755)
            for role in ('boat', 'tenant', 'build-server'):
                prefix = root / role
                env = dict(os.environ, ARCHIVE=str(archive), CURL_LOG=str(root / 'curl.log'),
                           TOOLCHAIN_INSTALL_ROOT=str(prefix), PATH=str(fake_bin) + ':' + os.environ['PATH'])
                result = subprocess.run(['bash', str(script), role, 'runtime-only'], env=env,
                                        text=True, capture_output=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                destination = prefix / parity.llvm_mingw.ROOT.lstrip('/')
                if role == 'build-server':
                    self.assertFalse(destination.exists())
                    self.assertFalse((root / 'curl.log').exists())
                    continue
                self.assertIn('before pruning;', result.stdout)
                self.assertEqual((destination / '.motor-archive-sha256').read_text().strip(), digest)
                compiler = destination / 'bin/aarch64-w64-mingw32-clang'
                self.assertEqual(compiler.resolve(), destination / 'bin/clang-target-wrapper.sh')
                self.assertTrue((destination / 'bin/clang').resolve().is_file())
                self.assertTrue((destination / 'aarch64-w64-mingw32/include/assert.h').is_file())
                for name in ('i686-w64-mingw32', 'x86_64-w64-mingw32', 'armv7-w64-mingw32',
                             'share', 'bin/clang-tidy', 'bin/x86_64-w64-mingw32-clang',
                             'lib/clang/23/lib/windows/libclang_rt.builtins-x86_64.a'):
                    self.assertFalse((destination / name).exists(), name)
                self.assertFalse((prefix / 'usr/local/bin/clang').exists())
                (root / 'curl.log').unlink()
            spec['archive']['sha256'] = '0' * 64
            (root / 'toolchain.json').write_text(json.dumps(manifest))
            env['TOOLCHAIN_INSTALL_ROOT'] = str(root / 'bad-digest')
            result = subprocess.run(['bash', str(script), 'tenant', 'runtime-only'], env=env,
                                    text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('archive SHA-256 mismatch', result.stderr)
            self.assertFalse((root / 'bad-digest').exists())

    def test_c_probe_requires_receipt_and_job_variables_and_executes_all_three_tools(self):
        with tempfile.TemporaryDirectory() as temporary:
            prefix = Path(temporary)
            root = prefix / parity.llvm_mingw.ROOT.lstrip('/')
            root.mkdir(parents=True)
            manifest = json.loads(parity.MANIFEST.read_text())
            digest = manifest['tools']['llvm-mingw']['archive']['sha256']
            (root / '.motor-archive-sha256').write_text(digest)
            def compile(command, **kwargs):
                if '-c' in command:
                    source = Path(command[command.index('-c') + 1])
                    self.assertIn('#include <assert.h>', source.read_text())
                    Path(command[-1]).write_bytes(b'\x64\xaaobject')
                elif '-o' in command:
                    Path(command[-1]).write_bytes(b'MZexecutable')
            with patch.dict(os.environ, parity.llvm_mingw.ENVIRONMENT), \
                 patch.object(parity.llvm_mingw.subprocess, 'run', side_effect=compile) as run:
                self.assertEqual(parity.llvm_mingw.probe(manifest, job=True, install_root=str(prefix)), {'passed': True})
                self.assertEqual(run.call_count, 3)
                self.assertEqual(Path(run.call_args_list[1].args[0][0]).name, 'llvm-ar')
                for variable in parity.llvm_mingw.ENVIRONMENT:
                    with patch.dict(os.environ, {variable: ''}):
                        result = parity.llvm_mingw.probe(manifest, job=True, install_root=str(prefix))
                        self.assertFalse(result['passed'])
                        self.assertIn(variable, result['error'])
                (root / '.motor-archive-sha256').write_text('unverified')
                self.assertFalse(parity.llvm_mingw.probe(manifest, install_root=str(prefix))['passed'])


class JournalRetentionHostFileTests(unittest.TestCase):
    """The Boat image installs the shared journald retention file under
    zz-motor-retention.conf so it sorts after the drop-in Boat's base image
    ships; the build server and tenant keep 60-motor-retention.conf. Each role
    must check the name it actually installs, with identical contents."""

    def test_each_role_checks_the_retention_file_it_installs(self):
        manifest = json.loads(parity.MANIFEST.read_text())
        shared = '/etc/systemd/journald.conf.d/60-motor-retention.conf'
        boat = '/etc/systemd/journald.conf.d/zz-motor-retention.conf'
        for role in ('build-server', 'tenant'):
            self.assertEqual([shared], list(parity.role_manifest(manifest, role)['host_files']))
        boat_files = parity.role_manifest(manifest, 'boat')['host_files']
        self.assertEqual([boat], list(boat_files))
        self.assertEqual(manifest['host_files'][shared], boat_files[boat])
        install = (parity.HERE.parent / 'boat-image' / 'install.py').read_text()
        self.assertIn(f'JOURNAL_RETENTION_DROP_IN = "{boat}"', install)


class InstallerTests(unittest.TestCase):
    def test_default_toolchain_lists_and_installs_rust_analyzer_for_all_roles(self):
        manifest = json.loads(parity.MANIFEST.read_text())
        toolchain = '1.100.0-x86_64-unknown-linux-gnu'
        self.assertEqual(manifest['rust_default'], toolchain)
        self.assertIn('rust-analyzer-x86_64-unknown-linux-gnu',
                      manifest['rust_toolchains'][toolchain]['components'])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest['cargo_installs'] = []
            manifest['tools'] = {}
            (root / 'toolchain.json').write_text(json.dumps(manifest))
            script = root / 'install-tools.sh'
            script.write_text((parity.HERE / 'install-tools.sh').read_text().replace('/srv/build', str(root)))
            bins = root / 'cargo-home/bin'
            bins.mkdir(parents=True)
            rustup = bins / 'rustup'
            rustup.write_text('#!/usr/bin/env python3\nimport json, os, sys\n'
                              'with open(os.environ["TEST_RUSTUP_LOG"], "a") as stream:\n'
                              '    stream.write(json.dumps(sys.argv[1:]) + "\\n")\n')
            rustup.chmod(0o755)
            log = root / 'rustup.jsonl'
            for role in ('build-server', 'boat', 'tenant'):
                with self.subTest(role=role):
                    log.write_text('')
                    result = subprocess.run(['bash', str(script), role],
                                            env=dict(os.environ, TEST_RUSTUP_LOG=str(log)),
                                            capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    commands = [json.loads(line) for line in log.read_text().splitlines()]
                    for component in ('clippy', 'rustfmt', 'rust-analyzer'):
                        self.assertIn(['component', 'add', '--toolchain', toolchain, component], commands)

    def test_cargo_installer_consumes_manifest_and_places_pinned_defaults(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = json.loads(parity.MANIFEST.read_text())
            # llvm-mingw's private archive/pruning path has its own fixture tests.
            manifest['tools'].pop('llvm-mingw')
            archive_dir = root / 'archive-fixtures'
            archive_dir.mkdir()
            bun_payload = b'#!/bin/sh\necho 1.3.14\n'
            bun_archive = archive_dir / 'bun.zip'
            with zipfile.ZipFile(bun_archive, 'w') as archive:
                archive.writestr('bun-linux-x64/bun', bun_payload)
            bun_1_4_2_payload = b'#!/bin/sh\necho 1.4.2\n'
            bun_1_4_2_archive = archive_dir / 'bun-1.4.2.zip'
            with zipfile.ZipFile(bun_1_4_2_archive, 'w') as archive:
                archive.writestr('bun-linux-x64/bun', bun_1_4_2_payload)
            node_payload = b'#!/bin/sh\necho v22.22.1\n'
            node_archive = archive_dir / 'node.tar.xz'
            with tarfile.open(node_archive, 'w:xz') as archive:
                entry = tarfile.TarInfo('node-v22.22.1-linux-x64/bin/node')
                entry.size = len(node_payload)
                entry.mode = 0o755
                archive.addfile(entry, io.BytesIO(node_payload))
            for name, archive_path in (('bun-1.3.14', bun_archive), ('bun-1.4.2', bun_1_4_2_archive),
                                       ('node22', node_archive)):
                manifest['tools'][name]['archive']['sha256'] = hashlib.sha256(archive_path.read_bytes()).hexdigest()
            (root / 'toolchain.json').write_text(json.dumps(manifest))
            script = root / 'install-tools.sh'
            script.write_text((parity.HERE / 'install-tools.sh').read_text().replace('/srv/build', str(root)))
            fake_bin = root / 'fake-bin'
            fake_bin.mkdir()
            cargo = fake_bin / 'cargo'
            cargo.write_text('#!/usr/bin/env python3\nimport json, os, pathlib, sys\n'
                             'args = sys.argv[1:]\n'
                             'open(os.environ["TEST_CARGO_LOG"], "a").write("install\\n")\n'
                             'manifest = json.loads(pathlib.Path(os.environ["TEST_MANIFEST"]).read_text())\n'
                             'tool = next(row for row in manifest["cargo_installs"] if row["crate"] == args[-1])\n'
                             'root = pathlib.Path(args[args.index("--root")+1] if "--root" in args else os.environ["CARGO_HOME"])\n'
                             '(root / "bin").mkdir(parents=True, exist_ok=True)\n'
                              'for name in tool["bins"]: (root / "bin" / name).write_text("binary:" + " ".join(args))\n')
            cargo.chmod(0o755)
            curl = fake_bin / 'curl'
            curl.write_text('#!/usr/bin/env python3\nimport os, pathlib, shutil, sys\n'
                            'args = sys.argv[1:]\n'
                            'url = next(arg for arg in args if arg.startswith("https://"))\n'
                            'target = pathlib.Path(args[args.index("-o") + 1])\n'
                            'source = pathlib.Path(os.environ["TEST_ARCHIVE_DIR"]) / ("bun.zip" if "bun-linux-x64.zip" in url else "node.tar.xz")\n'
                            'if "/bun-v1.4.2/" in url: source = source.with_name("bun-1.4.2.zip")\n'
                            'shutil.copyfile(source, target)\n')
            curl.chmod(0o755)
            rustup = fake_bin / 'rustup'
            rustup.write_text('#!/bin/sh\nexit 0\n')
            rustup.chmod(0o755)
            env = dict(os.environ, TEST_MANIFEST=str(root / 'toolchain.json'), TEST_ARCHIVE_DIR=str(archive_dir),
                       TEST_CARGO_LOG=str(root / 'cargo-installs.log'),
                       TOOLCHAIN_INSTALL_ROOT=str(root / 'sysroot'),
                       PATH=str(fake_bin) + os.pathsep + os.environ['PATH'])
            result = subprocess.run(['bash', str(script), 'boat'], env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            bins = root / 'cargo-home/bin'
            nextest = next(t['version'] for t in manifest['cargo_installs'] if t['crate'] == 'cargo-nextest')
            self.assertIn(f'--locked --version ={nextest} cargo-nextest', (bins / 'cargo-nextest').read_text())
            default = bins / 'ckdev-mutate'
            default_rev = next(t['rev'] for t in manifest['cargo_installs'] if t.get('default'))
            self.assertEqual(default.read_bytes(), (bins / ('ckdev-mutate-' + default_rev[:8])).read_bytes())
            self.assertTrue((bins / 'worker-codegen').is_file())
            sysroot = root / 'sysroot'
            self.assertEqual(str(sysroot / 'usr/local/lib/bun/1.3.14/bin/bun'),
                             os.readlink(sysroot / 'usr/local/bin/bun-1.3.14'))
            self.assertEqual(bun_payload, (sysroot / 'usr/local/lib/bun/1.3.14/bin/bun').read_bytes())
            self.assertEqual(str(sysroot / 'usr/local/lib/bun/1.4.2/bin/bun'),
                             os.readlink(sysroot / 'usr/local/bin/bun-1.4.2'))
            self.assertEqual(bun_1_4_2_payload, (sysroot / 'usr/local/lib/bun/1.4.2/bin/bun').read_bytes())
            self.assertEqual(str(sysroot / 'usr/local/lib/nodejs/22.22.1/bin/node'),
                             os.readlink(sysroot / 'usr/local/bin/node22'))
            self.assertEqual(node_payload,
                             (sysroot / 'usr/local/lib/nodejs/22.22.1/bin/node').read_bytes())
            cargo_log = (root / 'cargo-installs.log').read_text()
            runtime = subprocess.run(['bash', str(script), 'build-server', 'runtime-only'], env=env,
                                     capture_output=True, text=True)
            self.assertEqual(runtime.returncode, 0, runtime.stderr)
            self.assertEqual(cargo_log, (root / 'cargo-installs.log').read_text())
            for tool in manifest['cargo_installs']:
                if 'git' in tool:
                    self.assertIn('--rev ' + tool['rev'], (bins / ('ckdev-mutate-' + tool['rev'][:8])).read_text())

    def test_sccache_installs_only_the_pinned_stock_release_and_retires_legacy_copy(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'toolchain.json').write_text(parity.MANIFEST.read_text())
            script = root / 'build-sccache.sh'
            script.write_text((parity.HERE / 'build-sccache.sh').read_text())
            fake_bin = root / 'fake-bin'
            fake_bin.mkdir()
            cargo_home = root / 'cargo'
            (cargo_home / 'bin').mkdir(parents=True)
            legacy = cargo_home / 'bin/sccache-0.18.0-stock'
            legacy.write_text('legacy stock comparison binary')
            unmanaged = cargo_home / 'bin/sccache-custom'
            unmanaged.write_text('not created by the installer')
            cargo = fake_bin / 'cargo'
            cargo.write_text('#!/usr/bin/env python3\nimport os, pathlib, sys\n'
                             'root = pathlib.Path(os.environ["CARGO_HOME"])\n'
                             'assert sys.argv[1:] == ["install", "--locked", "--version", "=0.20.0", '
                             '"--force", "--no-track", "--root", str(root), "sccache"], sys.argv\n'
                             'path = root / "bin/sccache"\n'
                             'path.write_text("#!/bin/sh\\nexit 77\\n")\n'
                             'path.chmod(0o755)\n')
            cargo.chmod(0o755)
            result = subprocess.run(['sh', str(script)], env=dict(os.environ, CARGO_HOME=str(cargo_home), TMPDIR=str(root),
                                    PATH=str(fake_bin) + os.pathsep + os.environ['PATH']), capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual({'sccache', 'sccache-custom'}, {path.name for path in (cargo_home / 'bin').iterdir()})
            self.assertEqual('not created by the installer', unmanaged.read_text())


FAKE_GIT = '''#!/bin/sh
case "$*" in
  --version) echo 'git version 2.53.0' ;;
  '--version --build-options') printf 'git version 2.53.0\\nlibcurl: 8.18.0\\n' ;;
  grep*) grep -q motor pcre.txt ;;
  *) exit 2 ;;
esac
'''

# Stands in for git's own Makefile: records each target and installs the fake
# git under the prefix and DESTDIR that build-git.sh passes.
FAKE_GIT_MAKEFILE = '''all:
\techo all >> $(TEST_MAKE_LOG)
install:
\techo install $(prefix) $(sysconfdir) $(USE_LIBPCRE2) >> $(TEST_MAKE_LOG)
\tmkdir -p $(DESTDIR)$(prefix)/bin $(DESTDIR)$(prefix)/libexec/git-core
\tfor name in git git-receive-pack git-upload-pack git-upload-archive git-shell scalar; do cp fake-git $(DESTDIR)$(prefix)/bin/$$name; done
\tcp fake-git $(DESTDIR)$(prefix)/libexec/git-core/git-remote-https
\tcp fake-git $(DESTDIR)$(prefix)/libexec/git-core/git-http-push
'''


class GitBuildTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.source = self.root / 'git-2.53.0.tar.xz'
        with tarfile.open(self.source, 'w:xz') as archive:
            for name, text, mode in (('Makefile', FAKE_GIT_MAKEFILE, 0o644), ('fake-git', FAKE_GIT, 0o755)):
                entry = tarfile.TarInfo('git-2.53.0/' + name)
                payload = text.encode()
                entry.size, entry.mode = len(payload), mode
                archive.addfile(entry, io.BytesIO(payload))
        self.manifest = json.loads(parity.MANIFEST.read_text())
        self.manifest['tools']['git']['source']['sha256'] = hashlib.sha256(self.source.read_bytes()).hexdigest()
        fake_bin = self.root / 'fake-bin'
        fake_bin.mkdir()
        curl = fake_bin / 'curl'
        curl.write_text('#!/bin/sh\nwhile [ "$1" != -o ]; do shift; done\ncp "$TEST_SOURCE" "$2"\n')
        curl.chmod(0o755)
        self.env = dict(os.environ, TEST_SOURCE=str(self.source), TEST_MAKE_LOG=str(self.root / 'make.log'),
                        GIT_INSTALL_ROOT=str(self.root / 'sysroot'), TMPDIR=str(self.root),
                        PATH=str(fake_bin) + os.pathsep + os.environ['PATH'])

    def build(self):
        scripts = self.root / 'runner'
        scripts.mkdir(exist_ok=True)
        (scripts / 'toolchain.json').write_text(json.dumps(self.manifest))
        (scripts / 'build-git.sh').write_text((parity.HERE / 'build-git.sh').read_text())
        return subprocess.run(['bash', str(scripts / 'build-git.sh')], env=self.env, capture_output=True, text=True)

    def test_pinned_source_is_built_once_and_linked_ahead_of_the_distribution_git(self):
        result = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        install_dir = self.manifest['tools']['git']['source']['install_dir']
        self.assertEqual(['all', f'install {install_dir} /etc 1'],
                         (self.root / 'make.log').read_text().splitlines())
        sysroot = self.root / 'sysroot'
        for name in ('git', 'git-receive-pack', 'git-upload-pack', 'git-upload-archive', 'git-shell', 'scalar'):
            self.assertEqual(install_dir + '/bin/' + name, os.readlink(sysroot / 'usr/local/bin' / name))
            self.assertTrue((sysroot / install_dir.lstrip('/') / 'bin' / name).is_file())
        # Reapplying the recipe with unchanged inputs reuses the build.
        again = self.build()
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertIn('already built from the pinned source', again.stdout)
        self.assertEqual(2, len((self.root / 'make.log').read_text().splitlines()))

    def test_source_with_another_digest_is_refused_before_building(self):
        self.manifest['tools']['git']['source']['sha256'] = '0' * 64
        result = self.build()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('source SHA-256 mismatch', result.stderr)
        self.assertFalse((self.root / 'make.log').exists())
        self.assertFalse((self.root / 'sysroot/usr/local/bin/git').exists())


PUSHURL_SPEC = importlib.util.spec_from_file_location('git_pushurl_probe', parity.HERE / 'git-pushurl-probe.py')
assert PUSHURL_SPEC is not None and PUSHURL_SPEC.loader is not None
pushurl_probe = importlib.util.module_from_spec(PUSHURL_SPEC)
PUSHURL_SPEC.loader.exec_module(pushurl_probe)


class GitPushurlProbeTests(unittest.TestCase):
    def test_only_the_single_worktree_url_passes(self):
        refused, inherited = pushurl_probe.REFUSED, pushurl_probe.INHERITED
        self.assertTrue(pushurl_probe.evaluate(refused + '\n')['passed'])
        # Git before 2.46 keeps the inherited URL and the empty reset value.
        old = pushurl_probe.evaluate('\n'.join((inherited, '', refused)) + '\n')
        self.assertFalse(old['passed'])
        self.assertEqual([inherited, '', refused], old['observed'])

    def test_probe_passes_with_a_git_that_resets_on_an_empty_value(self):
        version = subprocess.run(['git', '--version'], capture_output=True, text=True, check=True).stdout
        release = tuple(int(part) for part in version.split()[2].split('.')[:2])
        if release < (2, 46):
            self.skipTest('this host has git before 2.46, which keeps the inherited push URL: ' + version)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(0, pushurl_probe.run_probe())
        report = json.loads(out.getvalue())
        self.assertEqual([pushurl_probe.REFUSED], report['observed'])


if __name__ == "__main__":
    unittest.main()
