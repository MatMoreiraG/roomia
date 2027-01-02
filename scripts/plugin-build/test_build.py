"""What a hostile plugin source cannot do to the build service. Needs Docker, like build.py."""

import contextlib
import io
import socket
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import build

MANIFEST = f"""
[build]
toolchain = "{build.TOOLCHAIN}"
target = "{build.TARGET}"
command = "sh build.sh"
output = "out/plugin.wasm"
"""
CRATE = {
    "Cargo.toml": '[package]\nname = "x"\nversion = "0.1.0"\n[lib]\npath = "x.rs"\n',
    "Cargo.lock": 'version = 4\n[[package]]\nname = "x"\nversion = "0.1.0"\n',
    "x.rs": "",
}


class Build(unittest.TestCase):
    def build(self, script, folder=".", links=(), **files):
        """Commit a small source and build it."""
        with tempfile.TemporaryDirectory() as repository:
            root = Path(repository)
            named = {name.replace("__", "."): text for name, text in files.items()}
            content = {"manifest.toml": MANIFEST, **CRATE, "build.sh": f"mkdir out\n{script}\n"}
            for name, text in (content | named).items():
                if text is not None:
                    (root / name).write_text(text)
            for name, target in links:
                (root / name).unlink(missing_ok=True)
                (root / name).symlink_to(target)
            for command in (
                ["init", "--quiet"],
                ["add", "--all"],
                ["-c", "user.name=x", "-c", "user.email=x", "commit", "--quiet", "--no-gpg-sign", "-m", "x"],
            ):
                subprocess.run(["git", *command], cwd=root, check=True)
            commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True)
            return build.build(f"file://{root}", commit.strip(), folder, transport="file")

    def refused(self, reason, *args, **kwargs):
        with self.assertRaisesRegex(build.Refused, reason):
            self.build(*args, **kwargs)

    def test_the_command_has_no_network_no_privileges_and_nothing_of_the_machine(self):
        script = (
            "ls /sys/class/net > out/plugin.wasm\n"
            "grep CapEff /proc/self/status >> out/plugin.wasm\n"
            "grep NoNewPrivs /proc/self/status >> out/plugin.wasm\n"
            "test ! -e /var/run/docker.sock\n"
            "if touch /usr/x; then exit 1; fi\n"
        )
        words = self.build(script).decode().split()
        self.assertEqual(words, ["lo", "CapEff:", "0" * 16, "NoNewPrivs:", "1"])

    def test_the_module_must_be_a_file_of_the_source(self):
        self.refused("not a plain path", "ln -s /etc/passwd out/plugin.wasm")
        self.refused("not a plain path", "rmdir out; ln -s /etc out; true")
        self.refused("is not a file", "mkfifo out/plugin.wasm")
        self.refused("is not a file", "mkdir out/plugin.wasm")
        self.refused("cannot be read", "true")
        self.refused("cannot be read|plain path", "ln -s plugin.wasm out/plugin.wasm")
        self.refused("cannot be read", "", manifest__toml=MANIFEST.replace("out/", r"\u0000"))
        self.refused("is larger than", "truncate -s 8388609 out/plugin.wasm")
        outside = MANIFEST.replace("out/plugin.wasm", "../cargo/plugin.wasm")
        self.refused("not a plain path", "touch /cargo/plugin.wasm", manifest__toml=outside)

    def test_a_link_in_the_source_leads_nowhere(self):
        self.refused("not a plain path", "", links=[("manifest.toml", "/etc/hostname")])
        for folder in ("..", "/etc", ""):
            self.refused("not a plain path", "", folder=folder)

    def test_the_source_chooses_neither_toolchain_nor_unlocked_dependencies(self):
        other = '[toolchain]\nchannel = "1.80.0"\n'
        built = self.build("rustc --version > out/plugin.wasm", **{"rust-toolchain.toml": other})
        self.assertIn(build.TOOLCHAIN, built.decode())
        newer = MANIFEST.replace(build.TOOLCHAIN, "1.94.0")
        self.refused("builds with Rust", "", manifest__toml=newer)
        with self.assertRaisesRegex(build.Failed, "ended with code 101"):
            self.build("", Cargo__lock=None)

    def test_a_dependency_cannot_lead_into_the_network_of_the_machine(self):
        with socket.create_server(("0.0.0.0", 0)) as inside:
            port = inside.getsockname()[1]
            own = subprocess.getoutput("hostname -I").split()[0]
            for address in ("127.0.0.1", "172.17.0.1", own):
                for scheme in ("http", "https", "git", "ssh"):
                    where = f'{scheme}://{address}:{port}/x'
                    toml = CRATE["Cargo.toml"] + f'[dependencies]\ny = {{ git = "{where}" }}\n'
                    with self.assertRaisesRegex(build.Failed, "ended with code 101"):
                        self.build("", Cargo__toml=toml)
            inside.setblocking(False)
            with self.assertRaises(BlockingIOError):
                inside.accept()

    def test_a_failed_command_is_no_module(self):
        self.refused("ended with code 3", "touch out/plugin.wasm\nexit 3")
        self.refused("ended with code 1$", "exit 125")

    def test_a_command_cannot_flood_hang_or_leave_anything(self):
        script = (
            "i=0; while [ $i -lt 3000 ]; do mkdir d; cd d; i=$((i+1)); done\n"
            "chmod 0 /src/out/../d/d\n"
            "cat /dev/zero | tr '\\0' x"
        )
        before = set(Path(tempfile.gettempdir()).glob("roomia-plugin-build-*"))
        errors = io.StringIO()
        with (
            mock.patch.object(build, "BUILD_SECONDS", 5),
            contextlib.redirect_stderr(errors),
        ):
            self.refused("longer than 5 seconds", script)
        self.assertLess(len(errors.getvalue()), 2 * build.MAX_LOG_BYTES)
        self.assertEqual(before, set(Path(tempfile.gettempdir()).glob("roomia-plugin-build-*")))
        names = ["docker", "ps", "--quiet", "--filter=name=roomia-plugin-build-"]
        self.assertEqual(subprocess.check_output(names), b"")

    def test_text_of_the_source_gives_no_command(self):
        text = build.one_line("x\n::error::y\x1b[31m ##[add-mask]z\u202e")
        self.assertEqual(text, "x ::error::y [31m ## [add-mask]z ")

    def test_only_https_and_full_commits(self):
        for source in ("http://example.org/x", "/etc", "ext::sh -c id", "--upload-pack=id"):
            with self.assertRaisesRegex(build.Refused, "https URL"):
                build.build(source, "0" * 40)
        with self.assertRaisesRegex(build.Refused, "40 hexadecimal"):
            build.build("https://example.org/x", "main")


class Proxy(unittest.TestCase):
    """What Git and Cargo can reach."""

    def ask(self, request):
        with (
            build.serving(build.TcpProxy(("127.0.0.1", 0), build.Proxy)) as proxy,
            socket.create_connection(proxy.server_address, timeout=10) as client,
        ):
            client.sendall(request)
            return client.recv(100)

    def test_only_https_to_public_addresses(self):
        for address in (
            *("127.0.0.1", "10.0.0.1", "172.17.0.1", "192.168.0.1", "169.254.169.254"),
            *("100.64.0.1", "224.0.0.1", "0.0.0.0", "localhost", "2130706433", "127.1"),
        ):
            with mock.patch("socket.create_connection", wraps=socket.create_connection) as made:
                answer = self.ask(f"CONNECT {address}:443 HTTP/1.1\r\n\r\n".encode())
            self.assertTrue(answer.startswith(b"HTTP/1.1 403"), address)
            self.assertEqual(made.call_count, 1, address)
        for request in (
            b"CONNECT example.org:22 HTTP/1.1\r\n\r\n",
            b"CONNECT [::1]:443 HTTP/1.1\r\n\r\n",
            b"GET http://example.org/ HTTP/1.1\r\n\r\n",
        ):
            self.assertTrue(self.ask(request).startswith(b"HTTP/1.1 403"), request)

    def test_the_bytes_of_an_allowed_host_pass_both_ways(self):
        ours, theirs = socket.socketpair()
        with theirs, mock.patch.object(build, "public_connection", return_value=ours) as made:
            with (
                build.serving(build.TcpProxy(("127.0.0.1", 0), build.Proxy)) as proxy,
                socket.create_connection(proxy.server_address, timeout=10) as client,
            ):
                client.sendall(b"CONNECT example.org:443 HTTP/1.1\r\nHost: x\r\n\r\n")
                self.assertEqual(client.recv(100), b"HTTP/1.1 200 OK\r\n\r\n")
                client.sendall(b"question")
                self.assertEqual(theirs.recv(100), b"question")
                theirs.sendall(b"answer")
                self.assertEqual(client.recv(100), b"answer")
                theirs.close()
                self.assertEqual(client.recv(100), b"")
        made.assert_called_once_with("example.org")


class Command(unittest.TestCase):
    """What `build.py` prints, writes and returns."""

    HELLO = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"

    def main(self, *args, built=b"hello"):
        built = {"side_effect": built} if isinstance(built, Exception) else {"return_value": built}
        out = io.StringIO()
        with (
            mock.patch.object(build, "build", **built),
            mock.patch("sys.argv", ["build.py", "https://example.org/x", "0" * 40, *args]),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(out),
        ):
            return build.main(), out.getvalue()

    def test_a_module_other_than_the_published_one_is_refused(self):
        self.assertEqual(self.main("--sha256", self.HELLO), (0, self.HELLO + "\n"))
        code, text = self.main("--sha256", "0" * 64)
        self.assertEqual(code, 1)
        self.assertIn("refused: the module is " + self.HELLO, text)

    def test_a_published_hash_that_is_none_never_passes(self):
        for sha256 in ("", "0" * 63, self.HELLO.upper()):
            code, text = self.main("--sha256", sha256)
            self.assertEqual((code, self.HELLO in text), (2, False))

    def test_a_refusal_and_a_fault_of_the_machine_differ(self):
        self.assertEqual(self.main(built=build.Refused("x\ny")), (1, "refused: x y\n"))
        self.assertEqual(self.main(built=build.Failed("x")), (2, "failed: x\n"))
        self.assertEqual(self.main(built=OSError(28, "No space left"))[0], 2)

    def test_a_failed_write_leaves_the_module_that_was_there(self):
        with tempfile.TemporaryDirectory() as folder:
            output = Path(folder, "plugin.wasm")
            output.write_bytes(b"before")
            with mock.patch("os.fsync", side_effect=OSError(28, "No space left")):
                code, text = self.main("--output", str(output))
            self.assertEqual((code, self.HELLO in text), (2, False))
            self.assertEqual([p.read_bytes() for p in Path(folder).iterdir()], [b"before"])
            self.assertEqual(self.main("--output", str(output))[0], 0)
            self.assertEqual([p.read_bytes() for p in Path(folder).iterdir()], [b"hello"])

    def test_a_source_that_cannot_be_fetched_and_a_missing_docker_say_nothing_about_it(self):
        with self.assertRaises(build.Failed):
            build.build("file:///nonexistent", "0" * 40, transport="file")
        build.image.cache_clear()
        with mock.patch("subprocess.run", return_value=mock.Mock(returncode=1)):
            with self.assertRaises(build.Failed):
                build.image()


if __name__ == "__main__":
    unittest.main()
