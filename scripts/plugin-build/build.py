#!/usr/bin/env python3
"""Build a plugin from its source, the way the marketplace does, and print the module's SHA-256.

    build.py SOURCE COMMIT [--folder DIR] [--sha256 HEX] [--output FILE]

SOURCE is an https Git URL. DIR is the folder of `manifest.toml` in it. With --sha256 a module
that differs is refused. An author runs the same command to learn the `module_sha256` to publish.

Ends with 0 for a module, 1 when it refuses the source or the module, and 2 when it could not tell,
for example because a download failed. A build that runs out of disk or memory is a refusal.

The source is not trusted. The plugin's own command runs in a container without network or
privileges, and gets no file of this machine but a copy of the source. It can still use up the
disk, so the service runs this on a machine that is thrown away afterwards.

The hash proves that this command on this commit gives this module. It does not prove that the
module holds nothing but the source beside it: a command can copy a file that was built elsewhere.

Needs x86-64 Linux with Python 3.11, Git, and Docker that is not rootless.
"""

import argparse
import functools
import hashlib
import os
import re
import secrets
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path, PurePosixPath

HERE = Path(__file__).resolve().parent
# The Dockerfile holds this one Rust version.
TOOLCHAIN = "1.93.0"
TARGET = "wasm32-unknown-unknown"
PLATFORM = "--platform=linux/amd64"
MAX_MODULE_BYTES = 8 * 1024 * 1024
MAX_MANIFEST_BYTES = 64 * 1024
MAX_LOG_BYTES = 1024 * 1024
GIT_SECONDS = 300
BUILD_SECONDS = 1800


class Refused(Exception):
    """Something is wrong with the source or its module."""


class Failed(Exception):
    """This run says nothing about the source."""


def one_line(text):
    """Untrusted text that neither drives a terminal nor gives GitHub Actions a command."""
    text = "".join(c if c.isprintable() else " " for c in text)
    return text.replace("##[", "## [")


def run(command, seconds, fault=Refused, **options):
    """Run a command and print what it says, each line after a bar, up to a limit."""
    left = MAX_LOG_BYTES
    # `timeout` ends the command with every process it started.
    with subprocess.Popen(
        ["timeout", "--kill-after=10", str(seconds), *command],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        **options,
    ) as running:
        try:
            while line := running.stdout.readline(4096):
                if left > 0:
                    print("|", one_line(line.decode(errors="replace").rstrip()), file=sys.stderr)
                    left -= len(line)
                    if left <= 0:
                        print("| (the rest is left out)", file=sys.stderr)
        except BaseException:
            running.terminate()
            raise
    if running.returncode == 124:
        raise fault(f"it took longer than {seconds} seconds")
    if running.returncode == 125:
        raise Failed("the command above could not be started")
    if running.returncode != 0:
        raise fault(f"the command above ended with code {running.returncode}")


def git(folder, transport, *args):
    """Run Git without this machine's setup, questions, or any transport but one."""
    environment = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    environment |= {
        "GIT_ALLOW_PROTOCOL": transport,
        "GIT_ASKPASS": "false",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
    }
    options = ("-c", f"core.hooksPath={os.devnull}", "-c", "fetch.fsckObjects=true")
    run(["git", *options, *args], GIT_SECONDS, Failed, cwd=folder, env=environment)


def read_file(root, relative, limit):
    """Read a regular file in `root` that no link leads out of."""
    parts = PurePosixPath(relative)
    try:
        if parts.is_absolute() or ".." in parts.parts or (root / parts).resolve() != root / parts:
            raise Refused(f"{relative} is not a plain path in the source")
        file = os.open(root / parts, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except (OSError, RuntimeError, ValueError) as error:
        raise Refused(f"{relative} cannot be read: {error}") from None
    try:
        if not stat.S_ISREG(os.fstat(file).st_mode):
            raise Refused(f"{relative} is not a file")
        with open(file, "rb", closefd=False) as opened:
            data = opened.read(limit + 1)
    finally:
        os.close(file)
    if len(data) > limit:
        raise Refused(f"{relative} is larger than {limit} bytes")
    return data


def build_settings(manifest):
    try:
        build = tomllib.loads(manifest.decode())["build"]
        command, output = build["command"], build["output"]
        toolchain, target = build["toolchain"], build["target"]
    except (ValueError, KeyError, TypeError, RecursionError) as error:
        raise Refused(f"manifest.toml has no complete [build]: {error!r}") from None
    if not (isinstance(command, str) and isinstance(output, str)):
        raise Refused("command and output in [build] must be text")
    if (toolchain, target) != (TOOLCHAIN, TARGET):
        raise Refused(f"this service builds with Rust {TOOLCHAIN} for {TARGET} only")
    return command, output


@functools.cache
def image():
    """The container's image. Its downloads can fail for a moment."""
    command = ["docker", "build", "--quiet", PLATFORM, str(HERE)]
    for _ in range(3):
        done = subprocess.run(command, stdout=subprocess.PIPE, text=True)
        if done.returncode == 0:
            return done.stdout.strip()
    raise Failed("the container image did not build")


def docker(work, *args, network, folder="/"):
    name = f"roomia-plugin-build-{secrets.token_hex(8)}"
    environment = {
        "CARGO_HOME": "/cargo",
        "CARGO_NET_OFFLINE": str(network == "none").lower(),
        "CARGO_TERM_COLOR": "never",
        "HOME": "/tmp",
        # The source must not choose another toolchain.
        "RUSTUP_TOOLCHAIN": TOOLCHAIN,
        "WASM_TOOLS": "/usr/local/bin/wasm-tools",
    }
    command = [
        *("docker", "run", "--rm", "--init", f"--name={name}", f"--network={network}", PLATFORM),
        *("--read-only", "--tmpfs=/tmp:exec,size=1g", "--cap-drop=ALL", "--log-driver=none"),
        *("--security-opt=no-new-privileges", "--pids-limit=1024"),
        *("--memory=4g", "--memory-swap=4g", f"--user={os.getuid()}:{os.getgid()}"),
        # The same paths everywhere: they end up in the module.
        *(f"--mount=type=bind,src={work / part},dst=/{part}" for part in ("src", "cargo")),
        *(f"--env={key}={value}" for key, value in environment.items()),
        *(f"--workdir={folder}", image(), *args),
    ]
    try:
        # A download can fail for reasons of its own.
        run(command, BUILD_SECONDS, Refused if network == "none" else Failed)
    finally:
        # Ending the client does not always end the container.
        subprocess.run(["docker", "kill", name], capture_output=True)


def build(source, commit, folder=".", transport="https"):
    if not source.startswith(f"{transport}://"):
        raise Refused(f"the source must be an {transport} URL")
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise Refused("the commit must be 40 hexadecimal digits, in lower case")
    work = Path(tempfile.mkdtemp(prefix="roomia-plugin-build-")).resolve()
    try:
        root = work / "src"
        root.mkdir()
        (work / "cargo").mkdir()
        git(root, transport, "init", "--quiet")
        git(root, transport, "fetch", "--quiet", "--depth=1", "--no-tags", source, commit)
        git(root, transport, "checkout", "--quiet", "--detach", commit)
        # It names the URL, which can differ between two builds.
        shutil.rmtree(root / ".git")
        manifest = read_file(root, f"{folder}/manifest.toml", MAX_MANIFEST_BYTES)
        command, output = build_settings(manifest)
        inside = f"/src/{folder}"
        # From another folder, so that no Cargo setup of the source counts while there is network.
        fetch = ("cargo", "fetch", "--locked", f"--target={TARGET}")
        docker(work, *fetch, f"--manifest-path={inside}/Cargo.toml", network="bridge")
        # 125 is Docker's own code for a container that did not start.
        script = 'sh -c "$0"; code=$?; [ $code != 125 ] || code=1; exit $code'
        docker(work, "sh", "-c", script, command, network="none", folder=inside)
        return read_file(root, f"{folder}/{output}", MAX_MODULE_BYTES)
    finally:
        # Python 3.11 cannot delete folders as deep as a source can make them.
        subprocess.run(["chmod", "-R", "u+rwX", work], stderr=subprocess.DEVNULL)
        subprocess.run(["rm", "-rf", work])


def write_file(path, data):
    """Write the whole file or leave the old one."""
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=f".{path.name}.", delete=False) as new:
        try:
            new.write(data)
            new.flush()
            os.fsync(new.fileno())
            os.chmod(new.name, 0o644)
            os.replace(new.name, path)
        except BaseException:
            os.unlink(new.name)
            raise


def stop(*_):
    raise Failed("stopped")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("source", help="https Git URL")
    parser.add_argument("commit", help="full Git commit")
    parser.add_argument("--folder", default=".", help="folder of manifest.toml in the source")
    parser.add_argument("--sha256", help="refuse a module that differs")
    parser.add_argument("--output", type=Path, help="also write the module here")
    args = parser.parse_args()
    # Clean up when the service is stopped too.
    signal.signal(signal.SIGTERM, stop)
    try:
        if args.sha256 is not None and not re.fullmatch(r"[0-9a-f]{64}", args.sha256):
            raise Failed("--sha256 must be 64 hexadecimal digits, in lower case")
        module = build(args.source, args.commit, args.folder)
        digest = hashlib.sha256(module).hexdigest()
        if args.sha256 not in (None, digest):
            raise Refused(f"the module is {digest}, not the published {args.sha256}")
        if args.output:
            write_file(args.output, module)
        print(digest, flush=True)
    except Refused as error:
        print(f"refused: {one_line(str(error))}", file=sys.stderr)
        return 1
    except (Failed, OSError) as error:
        print(f"failed: {one_line(str(error))}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
