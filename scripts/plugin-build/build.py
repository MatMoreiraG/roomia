#!/usr/bin/env python3
"""Build a plugin from its source, the way the marketplace does, and print the module's SHA-256.

    build.py SOURCE COMMIT [--folder DIR] [--sha256 HEX] [--output FILE]

SOURCE is an https Git URL. DIR is the folder of `manifest.toml` in it. With --sha256 a module
that differs is refused. An author runs the same command to learn the `module_sha256` to publish.

The source is not trusted. The plugin's own command runs in a container without network or
privileges, and sees nothing of this machine but a copy of the source. It can still use up the
disk, so the service runs this on a machine that is thrown away afterwards.

Needs an x86-64 Linux machine with Python 3.11, Git and Docker.
"""

import argparse
import hashlib
import os
import re
import secrets
import stat
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
# The Dockerfile holds this one Rust version.
TOOLCHAIN = "1.93.0"
TARGET = "wasm32-unknown-unknown"
MAX_MODULE_BYTES = 8 * 1024 * 1024
MAX_MANIFEST_BYTES = 256 * 1024
GIT_SECONDS = 300
BUILD_SECONDS = 1800
# A command that prints without end must not fill the log of the service.
MAX_LOG_LINES = 20_000


class Refused(Exception):
    pass


def printable(text):
    return "".join(c if c.isprintable() or c == "\n" else "?" for c in text)


def git(folder, transport, *args):
    """Run Git without this machine's Git setup, hooks, links or any transport but one."""
    options = [
        "protocol.allow=never",
        f"protocol.{transport}.allow=always",
        "core.symlinks=false",
        f"core.hooksPath={os.devnull}",
        "fetch.fsckObjects=true",
    ]
    environment = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    environment |= {
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
    }
    command = ["git", *(word for option in options for word in ("-c", option)), *args]
    done = subprocess.run(
        command,
        cwd=folder,
        env=environment,
        timeout=GIT_SECONDS,
        stdin=subprocess.DEVNULL,
        capture_output=True,
    )
    if done.returncode != 0:
        raise Refused(f"git {args[0]} failed:\n{printable(done.stderr.decode(errors='replace'))}")
    return done.stdout.decode().strip()


def read_file(root, relative, limit):
    """Read a regular file in `root` that no link leads out of."""
    path = root / relative
    if ".." in Path(relative).parts or path.resolve() != path:
        raise Refused(f"{relative} is not a plain path in the source")
    try:
        file = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError as error:
        raise Refused(f"{relative} cannot be read: {error.strerror}") from None
    with open(file, "rb") as opened:
        if not stat.S_ISREG(os.fstat(file).st_mode):
            raise Refused(f"{relative} is not a file")
        data = opened.read(limit + 1)
    if len(data) > limit:
        raise Refused(f"{relative} is larger than {limit} bytes")
    return data


def build_settings(manifest):
    try:
        build = tomllib.loads(manifest.decode())["build"]
        command, output = build["command"], build["output"]
        toolchain, target = build["toolchain"], build["target"]
    except (UnicodeDecodeError, tomllib.TOMLDecodeError, KeyError, TypeError) as error:
        raise Refused(f"manifest.toml has no complete [build]: {error!r}") from None
    if not (isinstance(command, str) and isinstance(output, str)):
        raise Refused("command and output in [build] must be text")
    if (toolchain, target) != (TOOLCHAIN, TARGET):
        raise Refused(f"this service builds with Rust {TOOLCHAIN} for {TARGET} only")
    return command, output


def docker(image, work, *args, network, folder="/"):
    """Run a command in the container and print what it says, line by line after a bar."""
    name = f"roomia-plugin-build-{secrets.token_hex(8)}"
    environment = {
        "CARGO_HOME": "/cargo",
        "CARGO_TERM_COLOR": "never",
        "HOME": "/tmp",
        # The source must not choose another toolchain.
        "RUSTUP_TOOLCHAIN": TOOLCHAIN,
        "WASM_TOOLS": "/usr/local/bin/wasm-tools",
    }
    if network == "none":
        environment["CARGO_NET_OFFLINE"] = "true"
    command = [
        *("timeout", "--kill-after=10", str(BUILD_SECONDS)),
        *("docker", "run", "--rm", "--init", f"--name={name}", f"--network={network}"),
        *("--read-only", "--tmpfs=/tmp:exec,size=1g", "--cap-drop=ALL"),
        *("--security-opt=no-new-privileges", "--pids-limit=1024"),
        *("--memory=4g", "--memory-swap=4g", f"--user={os.getuid()}:{os.getgid()}"),
        # The same paths everywhere: they end up in the module.
        *(f"--mount=type=bind,src={work / part},dst=/{part}" for part in ("src", "cargo")),
        *(f"--env={key}={value}" for key, value in environment.items()),
        *(f"--workdir={folder}", image, *args),
    ]
    try:
        with subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        ) as running:
            lines = 0
            while line := running.stdout.readline(4096):
                lines += 1
                if lines <= MAX_LOG_LINES:
                    text = printable(line.decode(errors="replace")).rstrip("\n")
                    print(f"| {text}", file=sys.stderr)
        if running.returncode != 0:
            raise Refused(f"{args[0]} ended with code {running.returncode}")
    finally:
        # `timeout` ends the client, not always the container.
        subprocess.run(["docker", "kill", name], capture_output=True)


def build(source, commit, folder=".", transport="https"):
    if not source.startswith(f"{transport}://"):
        raise Refused(f"the source must be an {transport} URL")
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise Refused("the commit must be 40 hexadecimal digits")
    image = subprocess.run(
        ["docker", "build", "--quiet", str(HERE)], check=True, capture_output=True, text=True
    ).stdout.strip()
    with tempfile.TemporaryDirectory(prefix="roomia-plugin-build-") as work:
        work = Path(work).resolve()
        root = work / "src"
        (work / "cargo").mkdir()
        root.mkdir()
        git(root, transport, "init", "--quiet")
        git(root, transport, "fetch", "--quiet", "--depth=1", "--no-tags", source, commit)
        git(root, transport, "checkout", "--quiet", "--detach", commit)
        manifest = read_file(root, f"{folder}/manifest.toml", MAX_MANIFEST_BYTES)
        command, output = build_settings(manifest)
        inside = f"/src/{folder}"
        # From another folder, so that no Cargo setup of the source counts while there is network.
        fetch = ("cargo", "fetch", "--locked", f"--target={TARGET}")
        docker(image, work, *fetch, f"--manifest-path={inside}/Cargo.toml", network="bridge")
        docker(image, work, "sh", "-c", command, network="none", folder=inside)
        return read_file(root, f"{folder}/{output}", MAX_MODULE_BYTES)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("source", help="https Git URL")
    parser.add_argument("commit", help="full Git commit")
    parser.add_argument("--folder", default=".", help="folder of manifest.toml in the source")
    parser.add_argument("--sha256", help="refuse a module that differs")
    parser.add_argument("--output", type=Path, help="also write the module here")
    args = parser.parse_args()
    try:
        module = build(args.source, args.commit, args.folder)
    except (Refused, subprocess.TimeoutExpired) as error:
        sys.exit(f"refused: {error}")
    digest = hashlib.sha256(module).hexdigest()
    if args.output:
        args.output.write_bytes(module)
    print(digest)
    if args.sha256 and digest != args.sha256.lower():
        sys.exit(f"refused: the module is not the published one, {args.sha256}")


if __name__ == "__main__":
    main()
