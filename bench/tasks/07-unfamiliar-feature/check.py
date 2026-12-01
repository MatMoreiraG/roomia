import os
import sys
import tomllib
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from v2_checks import grade


def check(work):
    import platformdirs
    from platformdirs.unix import Unix

    roots = [work / key for key in ("user", "missing", "near", "far")]
    env = dict(XDG_CONFIG_HOME=str(roots[0]), XDG_CONFIG_DIRS=os.pathsep.join(map(str, roots[1:])))
    name = Path("profiles/app.toml")
    def write(index, fragment, body):
        path = roots[index] / "studio" / "2" / name
        if fragment:
            path = path.with_name(path.name + ".d") / fragment
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body)

    write(3, None, "arr=[1,2]\n[view]\na=1\nb=2\n[reset]\nx=3")
    write(3, "20.toml", "first=true\n[view]\na=4")
    write(2, None, "reset=5\narr=[]")
    write(2, "20.toml", "second=true\n[view]\nb=9")
    write(0, "20.toml", "order=20\n[reset]\ny=7")
    write(0, "10.toml", "order=10")
    write(0, "skip.TOML", "invalid")
    write(0, "dir.toml/inside.toml", "invalid")
    expected = dict(view=dict(a=4, b=9), arr=[], reset=dict(y=7), first=True, second=True, order=20)
    with patch.dict(os.environ, env):
        for multi in (False, True):
            opts = dict(appname="studio", version="2", multipath=multi, ensure_exists=True)
            dirs = Unix(**opts)
            assert dirs.load_config(name) == expected
            assert platformdirs.load_config(str(name), **opts) == expected
            assert dirs.ensure_exists and dirs.multipath == multi
        assert not roots[1].exists()
        assert dirs.load_config("absent") == {}
        for invalid in ("", ".", "../outside", str(work)):
            try:
                dirs.load_config(invalid)
            except ValueError:
                continue
            raise AssertionError(f"accepted {invalid!r}")
        write(0, "30.toml", "invalid")
        try:
            dirs.load_config(name)
        except tomllib.TOMLDecodeError:
            return
        raise AssertionError("malformed fragment ignored")


grade(check)
