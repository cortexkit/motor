// Loaded with `node --require` before npm and pnpm when Motor installs a
// project's packages from a read-only checkout.
//
// npm and pnpm make the target of each `bin` entry executable, whatever its mode
// is, and give up if that fails. For a workspace member the target is a file of
// the checkout, where every change of a mode fails with EROFS. Here such a
// failure counts as success if the target is an existing regular file. All other
// errors, and all other ways to change a file, stay as they are.
//
// This protects nothing. The checkout is read-only because of how it's mounted,
// with or without this file. Without it, or if Node changes so that it no longer
// takes effect, these installs fail.
'use strict';

const fs = require('node:fs');
const promises = require('node:fs/promises');
const { syncBuiltinESMExports } = require('node:module');

const readOnly = (error) => error != null && error.code === 'EROFS';

function regular(stat, target) {
  try {
    return stat(target).isFile();
  } catch {
    return false;
  }
}

for (const [name, statName] of [['chmod', 'stat'], ['fchmod', 'fstat'], ['lchmod', 'lstat']]) {
  const statSync = fs[statName + 'Sync'];

  const sync = fs[name + 'Sync'];
  if (typeof sync === 'function') {
    fs[name + 'Sync'] = function (target, mode) {
      try {
        return sync(target, mode);
      } catch (error) {
        if (readOnly(error) && regular(statSync, target)) return undefined;
        throw error;
      }
    };
  }

  const callback = fs[name];
  if (typeof callback === 'function') {
    fs[name] = function (target, mode, done) {
      if (typeof done !== 'function') return callback(target, mode, done);
      return callback(target, mode, (error) => {
        done(readOnly(error) && regular(statSync, target) ? null : error);
      });
    };
  }

  // There is no promises.fchmod; a FileHandle has a chmod of its own instead.
  const promised = promises[name];
  if (typeof promised === 'function') {
    promises[name] = async function (target, mode) {
      try {
        return await promised(target, mode);
      } catch (error) {
        if (readOnly(error) && regular(statSync, target)) return undefined;
        throw error;
      }
    };
  }
}

// Node doesn't export the class FileHandle, but every handle comes from open.
const open = promises.open;
let handles = false;
promises.open = async function (...args) {
  const handle = await open(...args);
  if (!handles) {
    handles = true;
    const prototype = Object.getPrototypeOf(handle);
    const chmod = prototype.chmod;
    prototype.chmod = async function (mode) {
      try {
        return await chmod.call(this, mode);
      } catch (error) {
        if (readOnly(error) && regular(fs.fstatSync, this.fd)) return undefined;
        throw error;
      }
    };
  }
  return handle;
};

// `import { chmod } from 'node:fs/promises'` gets the functions above, too.
syncBuiltinESMExports();
