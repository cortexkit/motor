#!/usr/bin/env python3
"""Export the published Git history of public repositories for a Boat image.

Runs on the operator's machine and only reads the listed checkouts. The image
build hands the result to `motor-runner seed-git` (see README.md here)."""
from __future__ import annotations

import sys

if sys.version_info < (3, 11):
    print('Python 3.11 or newer is required; run: python3.11 script/boat-image/git-seed.py', file=sys.stderr)
    raise SystemExit(1)

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib

MAX_TOTAL_BYTES = 3 << 30
# The refs `motor-runner seed-git` expects, one per bundle.
REPOSITORY_REF = 'refs/ck-motor/seed'
DEPENDENCY_REF = 'refs/ck-motor/dep/'
GITHUB_NAME = r'([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git)?/?'
GITHUB_REMOTE = re.compile(r'(?:https://(?:[^/@]+@)?github\.com/|(?:ssh://)?git@github\.com[:/])' + GITHUB_NAME, re.I)
# No user name in a dependency URL: it would put someone's token in the manifest.
GITHUB_DEPENDENCY = re.compile(r'https://github\.com/' + GITHUB_NAME)


class Refused(ValueError):
    pass


def report(message):
    print(message, file=sys.stderr, flush=True)


def clean_environment(**extra):
    """The caller's environment without anything that redirects Git, such as
    the GIT_DIR a hook sets."""
    environment = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
    # Replacement objects are local edits of history, and a partial clone must
    # fail on a missing object rather than download it.
    environment.update(GIT_NO_REPLACE_OBJECTS='1', GIT_NO_LAZY_FETCH='1', GIT_OPTIONAL_LOCKS='0',
                       GIT_TERMINAL_PROMPT='0', LC_ALL='C', **extra)
    return environment


def git_bytes(directory, *arguments):
    return subprocess.run(['git', '-C', str(directory), *arguments], check=True, capture_output=True,
                          env=clean_environment()).stdout


def git(directory, *arguments):
    return git_bytes(directory, *arguments).decode().rstrip('\n')


def private_create(path):
    return os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'wb')


def digest(path):
    with Path(path).open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def read_repositories(path):
    repositories = []
    for number, line in enumerate(Path(path).read_text().splitlines(), 1):
        line = line.strip()
        if not line or line.startswith('#'):
            continue
        if not line.startswith('/'):
            raise Refused(f'repositories file line {number} is not an absolute path: {line}')
        if line in repositories:
            raise Refused(f'repository listed twice: {line}')
        repositories.append(line)
    if not repositories:
        raise Refused('the repositories file lists no repository')
    return repositories


def read_dependencies(path):
    """(URL, commit) pairs, one `URL COMMIT` per line."""
    dependencies = set()
    for number, line in enumerate(Path(path).read_text().splitlines(), 1):
        fields = line.split()
        if not fields or fields[0].startswith('#'):
            continue
        if len(fields) != 2 or not re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}', fields[1]):
            raise Refused(f'dependencies file line {number} is not a URL and a full commit')
        dependencies.add((fields[0], fields[1]))
    return dependencies


def git_store(path):
    """The Git folder of the checkout at `path`, whose spelling must be the one
    ck-motor sends: a mirror is found by the hash of that exact text."""
    if os.path.realpath(path) != path:
        raise Refused(f'{path} is or lies behind a symlink, or is not in its shortest form; list {os.path.realpath(path)}')
    try:
        top = git(path, 'rev-parse', '--show-toplevel')
        store = Path(git(path, 'rev-parse', '--path-format=absolute', '--git-common-dir'))
    except (OSError, subprocess.CalledProcessError) as error:
        raise Refused(f'{path} is not a Git checkout') from error
    if top != path:
        raise Refused(f'{path} is not the root of its checkout; list {top}')
    if store != Path(path) / '.git':
        raise Refused(f'{path} is a linked worktree; list its main checkout')
    if store.is_symlink() or (store / 'objects').is_symlink():
        raise Refused(f'the Git folder of {path} is a symlink')
    return store


def full_history(store, commit):
    """Whether `store` holds every ancestor of `commit`. A clone can be shallow
    only for some fetched branch that the exported commit doesn't contain."""
    if git(store, 'rev-parse', '--is-shallow-repository') == 'false':
        return True
    cut = set((store / 'shallow').read_text().split())
    return cut.isdisjoint(git(store, 'rev-list', commit).split())


class Visibility:
    """GitHub's answer for each owner/name, asked once."""

    def __init__(self):
        self.known = {}

    def refusal(self, name):
        """None for a public repository, otherwise why it can't go in."""
        key = name.lower()
        if key not in self.known:
            self.known[key] = self.ask(name)
        return self.known[key]

    @staticmethod
    def ask(name):
        result = subprocess.run(['gh', 'repo', 'view', name, '--json', 'visibility'], capture_output=True, text=True,
                                timeout=60, env=clean_environment(GH_HOST='github.com', GH_PROMPT_DISABLED='1'))
        if result.returncode:
            return 'GitHub did not report its visibility: ' + ' '.join(result.stderr.split())[:300]
        try:
            visibility = json.loads(result.stdout)['visibility']
        except (ValueError, KeyError, TypeError):
            return 'GitHub did not report its visibility'
        return None if visibility == 'PUBLIC' else f'its visibility is {visibility}, not PUBLIC'


def published_commit(path):
    try:
        return git(path, 'rev-parse', '--verify', '--quiet', 'refs/remotes/origin/HEAD^{commit}')
    except subprocess.CalledProcessError as error:
        raise Refused(f"{path} doesn't know its remote's default branch; "
                      'run: git remote set-head origin --auto') from error


def lockfile_sources(text):
    """The (URL, commit) pairs a Cargo.lock pins from Git, with the URL exactly
    as ck-motor asks for it: the text between `git+` and the query, unchanged.
    git-seed-vectors.json holds the same answers for ck-motor and the runner."""
    sources = set()
    for package in tomllib.loads(text).get('package', []):
        source = package.get('source', '')
        if not source.startswith('git+'):
            continue
        url, separator, commit = source.removeprefix('git+').rpartition('#')
        if separator and re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}', commit):
            sources.add((url.split('?', 1)[0], commit))
    return sorted(sources)


def locked_dependencies(path, commit):
    """Every Git source pinned by any Cargo.lock in `commit`."""
    sources = set()
    for row in git_bytes(path, 'ls-tree', '-rz', commit).split(b'\0'):
        header, _, name = row.partition(b'\t')
        if name.rpartition(b'/')[2] != b'Cargo.lock' or not header.startswith((b'100644 blob ', b'100755 blob ')):
            continue
        try:
            sources.update(lockfile_sources(git_bytes(path, 'cat-file', 'blob', header.split()[2].decode()).decode()))
        except (ValueError, AttributeError, TypeError):
            report(f'skipped unreadable lockfile {os.fsdecode(name)} in {path}')
    return sorted(sources)


def cargo_store(url, commit):
    """The local Cargo Git database that holds `commit`, or None."""
    home = Path(os.environ.get('CARGO_HOME') or Path.home() / '.cargo') / 'git/db'
    # Cargo names a GitHub database after the lower-cased repository name.
    prefix = url.rstrip('/').rpartition('/')[2].removesuffix('.git').lower() + '-'
    if not home.is_dir():
        return None
    for store in sorted(home.iterdir()):
        if not store.name.lower().startswith(prefix) or store.is_symlink() or (store / 'objects').is_symlink():
            continue
        try:
            if git(store, 'cat-file', '-t', commit) == 'commit' and full_history(store, commit):
                return store
        except subprocess.CalledProcessError:
            continue
    return None


class Bundles:
    def __init__(self, output):
        self.output = output
        self.sizes = {}

    def add(self, store, reference, commit):
        """Bundle `commit` and its whole history under one ref; return the
        manifest's facts about the file."""
        with tempfile.TemporaryDirectory(dir=self.output) as scratch:
            # The ref is made in an empty repository that borrows the objects,
            # so nothing is written to the operator's checkout.
            view = Path(scratch) / 'view.git'
            subprocess.run(['git', 'init', '--quiet', '--bare', '--template=',
                            '--object-format=' + git(store, 'rev-parse', '--show-object-format'), str(view)],
                           check=True, capture_output=True, env=clean_environment())
            (view / 'objects/info').mkdir(parents=True, exist_ok=True)
            (view / 'objects/info/alternates').write_text(str(store / 'objects') + '\n')
            git(view, 'update-ref', reference, commit)
            bundle = Path(scratch) / 'bundle'
            with private_create(bundle) as stream:
                subprocess.run(['git', '-C', str(view), 'bundle', 'create', '--quiet', '-', reference], check=True,
                               stdout=stream, stderr=subprocess.PIPE, env=clean_environment())
            sha256, size = digest(bundle), bundle.stat().st_size
            if sha256 not in self.sizes:
                self.sizes[sha256] = size
                os.rename(bundle, self.output / (sha256 + '.bundle'))
        if self.total() > MAX_TOTAL_BYTES:
            raise Refused(f'the seed would hold {self.total()} bytes, more than the {MAX_TOTAL_BYTES} allowed; '
                          'list fewer repositories')
        return {'commit': commit, 'bytes': size, 'sha256': sha256}

    def total(self):
        return sum(self.sizes.values())


def collect(repositories, output, extra=()):
    visibility = Visibility()
    checkouts = []
    # Refuse a listed repository before the first bundle is written.
    for path in repositories:
        store = git_store(path)
        try:
            remote = git(path, 'remote', 'get-url', 'origin')
        except subprocess.CalledProcessError as error:
            raise Refused(f'{path} has no origin remote') from error
        name = GITHUB_REMOTE.fullmatch(remote)
        if not name:
            raise Refused(f"the origin of {path} isn't a github.com repository")
        refusal = visibility.refusal(name[1])
        if refusal:
            raise Refused(f'refusing {path} ({name[1]}): {refusal}')
        commit = published_commit(path)
        if not full_history(store, commit):
            raise Refused(f'{path} is a shallow clone and lacks the full history of its published commit')
        checkouts.append((path, store, commit))
    bundles = Bundles(output)
    entries, dependencies = [], set(extra)
    for path, store, commit in checkouts:
        entries.append({'kind': 'repository', 'path': path, **bundles.add(store, REPOSITORY_REF, commit)})
        dependencies.update(locked_dependencies(path, commit))
    for url, commit in sorted(dependencies):
        name = GITHUB_DEPENDENCY.fullmatch(url)
        if not name:
            report('skipped dependency outside https://github.com/: ' + re.sub(r'//[^/@]*@', '//', url))
            continue
        refusal = visibility.refusal(name[1])
        if refusal:
            report(f'skipped dependency {url} at {commit}: {refusal}')
            continue
        store = cargo_store(url, commit)
        if store is None:
            report(f'skipped dependency {url} at {commit}: not in the local Cargo Git databases')
            continue
        try:
            facts = bundles.add(store, DEPENDENCY_REF + commit, commit)
        except subprocess.CalledProcessError:
            report(f'skipped dependency {url} at {commit}: the local Cargo Git database lacks part of its history')
            continue
        entries.append({'kind': 'dependency', 'url': url, **facts})
    return {'schema': 1, 'captured_at': datetime.now(timezone.utc).isoformat(timespec='seconds'),
            'entries': entries, 'total_bytes': bundles.total()}


def export(repositories, output, dependencies=()):
    """Write git-seed.json and bundles/ into the new folder `output`."""
    output = Path(output)
    try:
        output.mkdir(mode=0o700)
    except FileExistsError as error:
        raise Refused(f'refusing to overwrite {output}; name a new folder') from error
    try:
        (output / 'bundles').mkdir(mode=0o700)
        manifest = collect(repositories, output / 'bundles', dependencies)
        path = output / 'git-seed.json'
        with private_create(path) as stream:
            stream.write((json.dumps(manifest, indent=2, sort_keys=True) + '\n').encode())
    except BaseException:
        shutil.rmtree(output)
        raise
    kinds = [entry['kind'] for entry in manifest['entries']]
    return {'manifest': str(path), 'manifest_sha256': digest(path), 'repositories': kinds.count('repository'),
            'dependencies': kinds.count('dependency'), 'total_bytes': manifest['total_bytes']}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='mode', required=True)
    arguments = commands.add_parser('export', help='bundle the listed repositories and their public Git dependencies')
    arguments.add_argument('--repositories', type=Path, required=True,
                           help='file with one absolute checkout path per line; # starts a comment line')
    arguments.add_argument('--dependencies', type=Path,
                           help='file with further public Git dependencies, one `URL COMMIT` per line, such as those '
                                'only a private project pins')
    arguments.add_argument('--output', type=Path, required=True, help='folder to create for the manifest and bundles')
    arguments.add_argument('--acknowledge-public-repositories-only', action='store_true',
                           help='required: the seed is stored in an image outside your control for weeks')
    args = parser.parse_args()
    if not args.acknowledge_public_repositories_only:
        parser.error('export requires --acknowledge-public-repositories-only')
    try:
        print(json.dumps(export(read_repositories(args.repositories), args.output,
                                read_dependencies(args.dependencies) if args.dependencies else ()), indent=2))
    except Refused as error:
        report(f'git-seed: {error}')
        return 1
    except subprocess.CalledProcessError as error:
        report(f'git-seed: {error}: ' + (error.stderr or b'').decode(errors='replace').strip())
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
