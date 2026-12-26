#!/usr/bin/env python3
"""Create a role's sandbox accounts without changing existing numeric identities."""

import grp
import os
import pwd

# Installs a project's JavaScript packages before the project's job starts.
SETUP = 'motor-setup'
NOLOGIN = '/usr/sbin/nologin'


def ensure(identity, run):
    if identity == 'system-assigned':
        ensure_system(run)
        return
    uid, gid = identity['uid'], identity['gid']
    for lookup, key, wanted in ((pwd.getpwuid, uid, 'motor-job'), (grp.getgrgid, gid, 'motor-job')):
        try:
            owner = lookup(key)[0]
        except KeyError:
            continue
        if owner != wanted:
            raise ValueError(f'motor-job numeric identity {key} already owned by {owner}')
    user, group = None, None
    try:
        user = pwd.getpwnam('motor-job')
    except KeyError:
        pass
    try:
        group = grp.getgrnam('motor-job')
    except KeyError:
        pass
    if user is not None and (user.pw_uid != uid or user.pw_gid != gid):
        raise ValueError(f'motor-job already has uid/gid {user.pw_uid}/{user.pw_gid}, expected {uid}/{gid}')
    if group is not None and group.gr_gid != gid:
        raise ValueError(f'motor-job group already has gid {group.gr_gid}, expected {gid}')
    if group is None:
        run('groupadd', '--system', '--gid', str(gid), 'motor-job')
    if user is None:
        run('useradd', '--system', '--uid', str(uid), '--gid', str(gid),
            '--home-dir', '/nonexistent', '--shell', '/usr/sbin/nologin', 'motor-job')


def ensure_system(run):
    try:
        group = grp.getgrnam('motor-job')
    except KeyError:
        group = None
    try:
        user = pwd.getpwnam('motor-job')
    except KeyError:
        user = None
    if user is not None and (group is None or user.pw_gid != group.gr_gid):
        raise ValueError('motor-job must have its own primary group')
    if group is None:
        run('groupadd', '--system', 'motor-job')
    if user is None:
        # Boat base images own their system IDs; let shadow choose unused ones.
        run('useradd', '--system', '--gid', 'motor-job', '--home-dir', '/nonexistent',
            '--shell', '/usr/sbin/nologin', 'motor-job')


def ensure_setup(run):
    """Create the package installer's account. An existing one is only checked."""
    try:
        pwd.getpwnam(SETUP)
    except KeyError:
        run('useradd', '--system', '--user-group', '--home-dir', '/nonexistent', '--shell', NOLOGIN, SETUP)
    verify_setup()


def verify_setup():
    """Refuse an account that can log in or shares a user or group with anyone.

    A package manager runs as this account on files that a stranger may have
    written. A group in common with the runner or the job would let it reach
    their files.
    """
    user = pwd.getpwnam(SETUP)
    group = grp.getgrgid(user.pw_gid)
    if user.pw_uid == 0 or pwd.getpwuid(user.pw_uid).pw_name != SETUP:
        raise ValueError(f'{SETUP} must have a user id of its own, not {user.pw_uid}')
    if user.pw_shell != NOLOGIN:
        raise ValueError(f'{SETUP} must not have a login shell: {user.pw_shell}')
    if user.pw_gid == 0 or group.gr_name != SETUP or [name for name in group.gr_mem if name != SETUP]:
        raise ValueError(f'{SETUP} must have a primary group of its own, not {group.gr_name}')
    groups = set(os.getgrouplist(SETUP, user.pw_gid))
    if groups != {user.pw_gid}:
        raise ValueError(f'{SETUP} must be in no other group: {sorted(groups - {user.pw_gid})}')
