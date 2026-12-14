// UEFN Ducky: loaded into every node inside the Windows sandbox walls (NODE_OPTIONS --require).
//
// Inside the walls, a folder that another thread is creating at this moment answers EPERM to
// a create inside it, for a few milliseconds. Windows itself answers ENOENT or EEXIST there,
// which `mkdir` with `recursive` handles; EPERM it gives up on, so `npm install` failed about
// one time in three on its first scoped package. A recursive mkdir that fails with EPERM is
// tried again a few times. A folder the walls really deny still fails, about 0.2 s later.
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

  // `import { mkdir } from 'node:fs'` reads the patched functions too.
  require('module').syncBuiltinESMExports();
}
