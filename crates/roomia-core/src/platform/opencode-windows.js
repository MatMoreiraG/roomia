// OpenCode loads this first in the Windows sandbox (see `os::OPENCODE_PRELOAD` in roomwrap.rs). An
// app container can't do three things OpenCode needs, and each one stops it. roomia writes a line
// above this one: `const given = [...]`, the real paths the run was given.
const fs = require("fs");
const path = require("path");
const child = require("child_process");
const { callbackify, promisify } = require("util");

const denied = (error) => error.code === "EPERM" || error.code === "EACCES";

// The folders above the given ones and above the run's own TEMP. The container can't look at them,
// but they are there, and they are no links, since a real path goes through them. About any other
// refused path nothing is known, so its error stays.
const above = new Set();
for (let dir of [...given, process.env.TEMP].filter(Boolean)) {
  while (dir !== (dir = path.dirname(dir))) above.add(dir.toLowerCase());
}
const refused = (error, name) =>
  denied(error) && above.has(path.resolve(String(name)).toLowerCase());

// 1. Windows looks up the drive letter for `realpath` in a service closed to the container. The
// links are followed one by one here instead.
const split = (full) => {
  const { root } = path.parse(full);
  return [root, full.slice(root.length).split(path.sep).filter(Boolean)];
};
function follow(name) {
  let [done, rest] = split(path.resolve(String(name)));
  for (let links = 0; rest.length; ) {
    const next = path.join(done, rest.shift());
    let target;
    try {
      if (fs.lstatSync(next).isSymbolicLink()) target = path.resolve(done, fs.readlinkSync(next));
    } catch (error) {
      if (!refused(error, next)) throw error;
    }
    if (target === undefined) {
      done = next;
      continue;
    }
    if (++links > 40) throw Object.assign(new Error(`ELOOP: ${name}`), { code: "ELOOP" });
    const [root, parts] = split(target);
    [done, rest] = [root, [...parts, ...rest]];
  }
  return done;
}
const { realpathSync } = fs;
const realpath = (name, ...options) => {
  try {
    return realpathSync(name, ...options);
  } catch (error) {
    if (!denied(error)) throw error;
    return follow(name);
  }
};
fs.realpathSync = Object.assign((...args) => realpath(...args), { native: realpath });
fs.promises.realpath = async (...args) => realpath(...args);
fs.realpath = Object.assign(callbackify(fs.promises.realpath), {
  native: callbackify(fs.promises.realpath),
});

// 2. OpenCode asks whether each folder above its own exists.
const { access } = fs.promises;
fs.promises.access = (name, mode) =>
  access(name, mode).catch((error) => {
    if (mode || !refused(error, name)) throw error;
  });
fs.access = callbackify(fs.promises.access);

// 3. OpenCode waits for `taskkill` to end its server, which fails here. This ends only the program
// named, not what it started (`/T`): that ends with the sandbox.
const { exec, execFile } = child;
const end = (pid, args) => {
  const done = args.at(-1);
  let failed = null;
  try {
    process.kill(Number(pid));
  } catch (error) {
    failed = error;
  }
  if (typeof done === "function") setImmediate(done, failed, "", "");
};
child.exec = (command, ...args) => {
  const pid = /^taskkill \/pid (\d+) /i.exec(command)?.[1];
  return pid ? end(pid, args) : exec(command, ...args);
};
child.execFile = (file, ...args) => {
  const pid = file === "taskkill" && args[0]?.[0] === "/pid" && args[0][1];
  return pid ? end(pid, args) : execFile(file, ...args);
};
child.exec[promisify.custom] = exec[promisify.custom];
child.execFile[promisify.custom] = execFile[promisify.custom];
