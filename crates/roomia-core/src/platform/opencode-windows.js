// OpenCode loads this first in the Windows sandbox (see `os::OPENCODE_PRELOAD` in roomwrap.rs). An
// app container can't do three things OpenCode needs, and each one stops it. roomia writes a line
// above this one: `given`, the real paths the run was given, and `packages`, the real folder where
// Windows makes one for each run, with its TEMP.
const fs = require("fs");
const path = require("path");
const child = require("child_process");
const { callbackify, promisify } = require("util");

// The folders above the given paths and TEMP. The container can't look at them, but they are there,
// and they are no links, since a real path goes through them. Nothing is known about any other
// refused path, so its error stays.
const plain = (name) => path.resolve(String(name)).replace(/[A-Z]/g, (c) => c.toLowerCase());
const above = new Set();
const temp = path.relative(packages, process.env.TEMP || packages);
if (!/^(\.\.|[a-z]:)/i.test(temp)) given.push(path.join(packages, temp));
for (let dir of given) while (dir !== (dir = path.dirname(dir))) above.add(plain(dir));
const known = (error, name) =>
  (error.code === "EPERM" || error.code === "EACCES") && above.has(plain(name));

// 1. Windows looks up the drive letter for `realpath` in a service closed to the container. The
// links are followed one by one here instead. It guards nothing, the sandbox does: a junction that
// names its volume by ID looks like a folder here, as it does to `lstat`.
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
      if (!known(error, next)) throw error;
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
    if (error.code !== "EPERM" && error.code !== "EACCES") throw error;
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
    if (mode || !known(error, name)) throw error;
  });
fs.access = callbackify(fs.promises.access);

// 3. OpenCode waits for `taskkill` to end its server, which fails here. This ends only the program
// named, not what it started (`/T`): that ends with the sandbox.
function end(pid) {
  try {
    process.kill(Number(pid));
  } catch (error) {
    return error;
  }
  return null;
}
for (const [name, target] of [
  ["exec", (command) => /^taskkill \/pid (\d+) /i.exec(command)?.[1]],
  ["execFile", (file, args) => file === "taskkill" && args?.[0] === "/pid" && args[1]],
]) {
  const real = child[name];
  child[name] = (...args) => {
    const pid = target(...args);
    if (!pid) return real(...args);
    const [failed, done] = [end(pid), args.at(-1)];
    if (typeof done === "function") setImmediate(done, failed, "", "");
  };
  child[name][promisify.custom] = async (...args) => {
    const pid = target(...args);
    if (!pid) return real[promisify.custom](...args);
    const failed = end(pid);
    if (failed) throw failed;
    return { stdout: "", stderr: "" };
  };
}
