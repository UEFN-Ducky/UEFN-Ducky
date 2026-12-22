// UEFN Ducky: loaded into every node inside the Windows sandbox walls (NODE_OPTIONS --require).
//
// Inside the walls, a folder that another thread is creating at this moment answers EPERM to
// a create inside it, for a few milliseconds. Windows itself answers ENOENT or EEXIST there,
// which `mkdir` with `recursive` handles; EPERM it gives up on, so `npm install` failed about
// one time in three on its first scoped package. A recursive mkdir that fails with EPERM is
// tried again a few times. A folder the walls really deny still fails, about 0.2 s later.
//
// The sandbox and Ducky's tools are drive letters in here, and every rule is on those. Node's
// own realpath asks Windows, which answers the folder behind the letter: a path the walls
// deny. Vite resolves its files that way, so its first build ended with `Cannot read
// directory "C:/"`. Such an answer is put back on its letter; any other stays as it is.
'use strict';
if (process.platform === 'win32') {
  const fs = require('fs');
  const TRIES = 8;
  const pause = (n) => 5 * n;
  const again = (error, options) =>
    !!error && error.code === 'EPERM' && error.syscall === 'mkdir' && !!options && (options === true || options.recursive === true);

  const sync = fs.mkdirSync;
  fs.mkdirSync = function mkdirSync(path, options) {
    for (let n = 1; ; n++) {
      try {
        return sync.call(fs, path, options);
      } catch (error) {
        if (n > TRIES || !again(error, options)) throw error;
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, pause(n));
      }
    }
  };

  const callback = fs.mkdir;
  fs.mkdir = function mkdir(path, options, done) {
    if (typeof options === 'function') {
      done = options;
      options = undefined;
    }
    if (typeof done !== 'function') return callback.call(fs, path, options, done);
    let n = 0;
    const run = () =>
      callback.call(fs, path, options, (error, made) => {
        if (++n <= TRIES && again(error, options)) return setTimeout(run, pause(n));
        done(error, made);
      });
    run();
  };

  const promised = fs.promises.mkdir;
  fs.promises.mkdir = async function mkdir(path, options) {
    for (let n = 1; ; n++) {
      try {
        return await promised.call(fs.promises, path, options);
      } catch (error) {
        if (n > TRIES || !again(error, options)) throw error;
        await new Promise((resolve) => setTimeout(resolve, pause(n)));
      }
    }
  };

  const native = fs.realpathSync.native;
  const nativeLater = fs.realpath.native;
  const promisedReal = fs.promises.realpath;
  // The letters this node can know: the sandbox's (its home), the tools' (this file) and the
  // build folder's, each with the folder behind it.
  const letters = [];
  for (const named of [process.env.HOMEDRIVE, __filename, process.env.CARGO_TARGET_DIR]) {
    const letter = /^[a-z]:/i.exec(named || '');
    if (!letter || letters.some((known) => known.drive === letter[0])) continue;
    try {
      const behind = native.call(fs, letter[0] + '\\').replace(/\\+$/, '');
      // A real drive answers itself: nothing to put back.
      if (behind.length > 2) letters.push({ drive: letter[0], behind: behind.toLowerCase() });
    } catch {
      // A letter that can't be read has nothing to put back.
    }
  }
  const back = (real) => {
    if (typeof real !== 'string') return real;
    const low = real.toLowerCase();
    for (const { drive, behind } of letters) {
      if (low === behind) return drive + '\\';
      if (low.startsWith(behind + '\\')) return drive + real.slice(behind.length);
    }
    return real;
  };
  if (letters.length) {
    fs.realpathSync.native = function native_(path, options) {
      return back(native.call(fs, path, options));
    };
    fs.realpath.native = function native_(path, options, done) {
      if (typeof options === 'function') {
        done = options;
        options = undefined;
      }
      if (typeof done !== 'function') return nativeLater.call(fs, path, options, done);
      nativeLater.call(fs, path, options, (error, real) => done(error, back(real)));
    };
    fs.promises.realpath = async function realpath(path, options) {
      return back(await promisedReal.call(fs.promises, path, options));
    };
  }

  // `import { mkdir } from 'node:fs'` reads the patched functions too.
  require('module').syncBuiltinESMExports();
}
