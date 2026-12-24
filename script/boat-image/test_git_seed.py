#!/usr/bin/env python3
"""git-seed.py against small local repositories and a fake `gh`; no network."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('git_seed', HERE / 'git-seed.py')
if spec is None or spec.loader is None:
    raise ImportError('cannot load the Git seed export')
seed = importlib.util.module_from_spec(spec)
spec.loader.exec_module(seed)

FAKE_GH = '''#!%s
import json, os, sys
assert sys.argv[1:3] == ['repo', 'view'] and sys.argv[4:] == ['--json', 'visibility'], sys.argv
assert os.environ['GH_HOST'] == 'github.com'
known = json.loads(open(os.path.join(os.path.dirname(__file__), 'visibility.json')).read())
if sys.argv[3] not in known:
    sys.exit('GraphQL: Could not resolve to a Repository')
print(json.dumps({'visibility': known[sys.argv[3]]}))
''' % sys.executable
VISIBILITY = {'example/app': 'PUBLIC', 'example/dep': 'PUBLIC', 'example/absent': 'PUBLIC',
              'example/secret': 'PRIVATE', 'example/internal': 'INTERNAL'}


def git(path, *arguments):
    environment = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
    environment.update(GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL='/dev/null', GIT_AUTHOR_NAME='Test',
                       GIT_AUTHOR_EMAIL='test@example.invalid', GIT_COMMITTER_NAME='Test',
                       GIT_COMMITTER_EMAIL='test@example.invalid')
    return subprocess.run(['git', '-C', str(path), *arguments], check=True, capture_output=True, text=True,
                          env=environment).stdout.strip()


def commit(path, name, text):
    (path / name).parent.mkdir(parents=True, exist_ok=True)
    (path / name).write_text(text)
    git(path, 'add', '--force', name)
    git(path, 'commit', '--quiet', '-m', name)
    return git(path, 'rev-parse', 'HEAD')


def lockfile(*sources):
    return 'version = 4\n' + ''.join(
        f'\n[[package]]\nname = "p{number}"\nversion = "0.1.0"\nsource = "{source}"\n'
        for number, source in enumerate(sources))


class GitSeedTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        # macOS's temporary directory lies behind a symlink.
        self.root = Path(os.path.realpath(temporary.name))
        tools = self.root / 'tools'
        tools.mkdir()
        (tools / 'gh').write_text(FAKE_GH)
        (tools / 'gh').chmod(0o755)
        (tools / 'visibility.json').write_text(json.dumps(VISIBILITY))
        environment = patch.dict(os.environ, {'PATH': f"{tools}:{os.environ['PATH']}",
                                              'CARGO_HOME': str(self.root / 'cargo')})
        environment.start()
        self.addCleanup(environment.stop)
        self.output = self.root / 'seed'

    def repository(self, name, origin):
        path = self.root / name
        path.mkdir()
        git(path, 'init', '--quiet', '--initial-branch=main')
        commit(path, 'source', 'first\n')
        git(path, 'remote', 'add', 'origin', origin)
        self.publish(path)
        return path

    def publish(self, path):
        """Record HEAD as the remote's default branch, as a fetch would."""
        git(path, 'update-ref', 'refs/remotes/origin/main', 'HEAD')
        git(path, 'symbolic-ref', 'refs/remotes/origin/HEAD', 'refs/remotes/origin/main')

    def dependency(self, directory='dep-0123456789abcdef'):
        """A Cargo Git database; returns its commit."""
        work = self.root / 'dependency'
        work.mkdir()
        git(work, 'init', '--quiet', '--initial-branch=main')
        commit(work, 'lib', 'first\n')
        head = commit(work, 'lib', 'second\n')
        store = self.root / 'cargo/git/db' / directory
        store.parent.mkdir(parents=True, exist_ok=True)
        git(self.root, 'clone', '--quiet', '--bare', str(work), str(store))
        return head

    def export(self, *paths):
        """The export's manifest and what it printed about skipped entries."""
        lines = io.StringIO()
        with contextlib.redirect_stderr(lines):
            summary = seed.export([str(path) for path in paths], self.output)
        data = Path(summary['manifest']).read_bytes()
        self.assertEqual(hashlib.sha256(data).hexdigest(), summary['manifest_sha256'])
        return json.loads(data), lines.getvalue()

    def refuses(self, message, *paths):
        with self.assertRaisesRegex(seed.Refused, message):
            self.export(*paths)
        self.assertFalse(self.output.exists())

    def contents(self, entry):
        """(refs, commits) a recipient with an empty repository gets."""
        bundle = self.output / 'bundles' / (entry['sha256'] + '.bundle')
        self.assertEqual(hashlib.sha256(bundle.read_bytes()).hexdigest(), entry['sha256'])
        self.assertEqual(bundle.stat().st_size, entry['bytes'])
        with tempfile.TemporaryDirectory(dir=self.root) as receiver:
            git(receiver, 'init', '--quiet', '--bare')
            git(receiver, 'fetch', '--quiet', str(bundle), 'refs/*:refs/*')
            refs = git(receiver, 'for-each-ref', '--format=%(objectname) %(refname)').splitlines()
            git(receiver, 'fsck', '--strict')
            return refs, set(git(receiver, 'rev-list', '--all').splitlines())

    def test_public_repository_and_its_public_dependency_are_exported_whole(self):
        dependency = self.dependency()
        app = self.repository('app', 'git@github.com:example/app.git')
        first = git(app, 'rev-parse', 'HEAD')
        url = 'https://github.com/example/dep.git'
        published = commit(app, 'Cargo.lock', lockfile(f'git+{url}?branch=main#{dependency}'))
        commit(app, 'nested/Cargo.lock', lockfile(f'git+{url}#{dependency}'))
        published = git(app, 'rev-parse', 'HEAD')
        middle = git(app, 'rev-parse', 'HEAD~1')
        self.publish(app)
        # None of this is published, so none of it may leave the machine.
        local = commit(app, 'unpublished', 'private work\n')
        git(app, 'tag', 'local-tag')
        before = git(app, 'for-each-ref')
        manifest, printed = self.export(app)
        self.assertEqual(printed, '')
        self.assertEqual([(e['kind'], e.get('path') or e.get('url'), e['commit']) for e in manifest['entries']],
                         [('repository', str(app), published), ('dependency', url, dependency)])
        self.assertEqual(manifest['schema'], 1)
        self.assertEqual(manifest['total_bytes'], sum(e['bytes'] for e in manifest['entries']))
        refs, commits = self.contents(manifest['entries'][0])
        self.assertEqual(refs, [published + ' refs/ck-motor/seed'])
        self.assertEqual(commits, {first, middle, published})
        self.assertNotIn(local, commits)
        refs, commits = self.contents(manifest['entries'][1])
        self.assertEqual(refs, [f'{dependency} refs/ck-motor/dep/{dependency}'])
        self.assertEqual(len(commits), 2)
        self.assertEqual(git(app, 'for-each-ref'), before)
        self.assertEqual(sorted(path.name for path in self.output.iterdir()), ['bundles', 'git-seed.json'])
        for path in self.output.rglob('*'):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700 if path.is_dir() else 0o600, path)

    def test_a_listed_repository_that_is_not_public_is_refused(self):
        public = self.repository('app', 'https://github.com/example/app')
        for name in ('secret', 'internal', 'unknown'):
            with self.subTest(name=name):
                path = self.repository(name, f'https://github.com/example/{name}.git')
                self.refuses('refusing .*visibility', public, path)
        self.refuses("isn't a github.com repository", self.repository('other', 'https://git.example.invalid/example/app'))
        self.refuses("isn't a github.com repository", self.repository('lure', 'https://example.invalid/github.com/example/app'))

    def test_dependencies_that_cannot_go_in_are_skipped_with_a_line(self):
        dependency = self.dependency()
        app = self.repository('app', 'ssh://git@github.com/example/app.git')
        commit(app, 'Cargo.lock', lockfile(
            f'git+https://github.com/example/secret#{dependency}',
            f'git+https://github.com/example/absent#{"a" * 40}',
            f'git+https://github.com/example/dep#{"b" * 40}',
            f'git+https://token@github.com/example/dep#{dependency}',
            f'git+https://git.example.invalid/example/dep#{dependency}'))
        commit(app, 'fixture/Cargo.lock', 'not a lockfile')
        self.publish(app)
        manifest, printed = self.export(app)
        self.assertEqual([entry['kind'] for entry in manifest['entries']], ['repository'])
        for line in (f'skipped dependency https://github.com/example/secret at {dependency}: its visibility is PRIVATE',
                     'https://github.com/example/absent at ' + 'a' * 40 + ': not in the local Cargo Git databases',
                     'https://github.com/example/dep at ' + 'b' * 40 + ': not in the local Cargo Git databases',
                     'outside https://github.com/: https://git.example.invalid/example/dep',
                     'skipped unreadable lockfile fixture/Cargo.lock'):
            self.assertIn(line, printed)
        self.assertNotIn('token', printed)

    def test_a_shallow_dependency_is_skipped_and_an_upper_case_name_is_found(self):
        dependency = self.dependency()
        store = self.root / 'cargo/git/db/dep-0123456789abcdef'
        app = self.repository('app', 'https://github.com/example/app')
        commit(app, 'Cargo.lock', lockfile(f'git+https://github.com/example/Dep#{dependency}'))
        self.publish(app)
        (self.root / 'tools/visibility.json').write_text(json.dumps({**VISIBILITY, 'example/Dep': 'PUBLIC'}))
        manifest, _ = self.export(app)
        self.assertEqual(manifest['entries'][1]['url'], 'https://github.com/example/Dep')
        (store / 'shallow').write_text(dependency + '\n')
        self.output = self.root / 'second'
        manifest, printed = self.export(app)
        self.assertEqual(len(manifest['entries']), 1)
        self.assertIn('not in the local Cargo Git databases', printed)

    def test_checkouts_that_would_name_the_wrong_mirror_or_lack_history_are_refused(self):
        app = self.repository('app', 'https://github.com/example/app')
        (app / 'folder').mkdir()
        self.refuses('is not the root of its checkout', app / 'folder')
        (self.root / 'link').symlink_to(app)
        self.refuses('symlink', self.root / 'link')
        self.refuses('not a Git checkout', self.root / 'tools')
        git(app, 'worktree', 'add', '--quiet', '--detach', str(self.root / 'linked'))
        self.refuses('linked worktree', self.root / 'linked')
        shallow = self.root / 'shallow'
        commit(app, 'source', 'second\n')
        git(self.root, 'clone', '--quiet', '--depth=1', 'file://' + str(app), str(shallow))
        git(shallow, 'remote', 'set-url', 'origin', 'https://github.com/example/app')
        self.refuses('shallow clone', shallow)
        # A cut in another branch's history takes nothing from the published one.
        git(app, 'checkout', '--quiet', '--orphan', 'other')
        cut = commit(app, 'other', 'other\n')
        git(app, 'checkout', '--quiet', 'main')
        (app / '.git/shallow').write_text(cut + '\n')
        self.output = self.root / 'whole'
        manifest, _ = self.export(app)
        self.assertEqual(len(self.contents(manifest['entries'][0])[1]), 1)
        self.output = self.root / 'seed'
        git(app, 'symbolic-ref', '--delete', 'refs/remotes/origin/HEAD')
        self.refuses('git remote set-head origin --auto', app)

    def test_nothing_is_overwritten_and_the_size_limit_removes_the_output(self):
        app = self.repository('app', 'https://github.com/example/app')
        self.output.mkdir()
        (self.output / 'keep').write_text('mine')
        with self.assertRaisesRegex(seed.Refused, 'refusing to overwrite'):
            self.export(app)
        self.assertEqual((self.output / 'keep').read_text(), 'mine')
        self.output = self.root / 'limited'
        with patch.object(seed, 'MAX_TOTAL_BYTES', 10):
            self.refuses('more than the 10 allowed', app)

    def test_the_command_needs_the_acknowledgement_and_reads_the_repositories_file(self):
        app = self.repository('app', 'https://github.com/example/app')
        listed = self.root / 'repositories'
        listed.write_text(f'# public ones\n\n{app}\n')
        command = [sys.executable, str(HERE / 'git-seed.py'), 'export', '--repositories', str(listed),
                   '--output', str(self.output)]
        refused = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual(refused.returncode, 2)
        self.assertIn('--acknowledge-public-repositories-only', refused.stderr)
        self.assertFalse(self.output.exists())
        done = subprocess.run([*command, '--acknowledge-public-repositories-only'], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(json.loads(done.stdout)['repositories'], 1)
        for text, message in (('relative\n', 'line 1 is not an absolute path'), (f'{app}\n{app}\n', 'listed twice'),
                              ('# none\n', 'lists no repository')):
            listed.write_text(text)
            with self.assertRaisesRegex(seed.Refused, message):
                seed.read_repositories(listed)

    def test_listed_dependencies_are_exported_under_the_same_visibility_rule(self):
        dependency = self.dependency()
        app = self.repository('app', 'https://github.com/example/app')
        url = 'https://github.com/example/dep'
        listed = self.root / 'dependencies'
        listed.write_text(f'# pinned by a private project\n{url} {dependency}\n'
                          f'https://github.com/example/secret {dependency}\n')
        lines = io.StringIO()
        with contextlib.redirect_stderr(lines):
            seed.export([str(app)], self.output, seed.read_dependencies(listed))
        entries = json.loads((self.output / 'git-seed.json').read_text())['entries']
        self.assertEqual([(e.get('url'), e['commit']) for e in entries if e['kind'] == 'dependency'],
                         [(url, dependency)])
        self.assertIn('its visibility is PRIVATE', lines.getvalue())
        for text in (url, f'{url} main', f'{url} {dependency[:12]}', f'{url} {dependency} more'):
            listed.write_text(text)
            with self.assertRaisesRegex(seed.Refused, 'line 1 is not a URL and a full commit'):
                seed.read_dependencies(listed)

    def test_lockfile_vectors_match_ck_motor_and_the_runner(self):
        vectors = json.loads((HERE / 'git-seed-vectors.json').read_text())
        self.assertEqual([{'url': url, 'commit': pinned} for url, pinned in
                          seed.lockfile_sources('\n'.join(vectors['lockfile']))], vectors['sources'])


if __name__ == '__main__':
    unittest.main()
