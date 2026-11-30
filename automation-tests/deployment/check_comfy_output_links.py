"""Use real symlinks even when the Windows runner lacks creation privileges."""

import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
from uuid import uuid4


PYTHON_IMAGE = "python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b"


def check_symlink(resources):
    sys.path.insert(0, str(resources))
    try:
        from al1s_resources.safety import read_output
    finally:
        sys.path.pop(0)

    with TemporaryDirectory() as directory:
        root = Path(directory)
        prompt = str(uuid4())
        output = root / "al1s-drawing" / prompt / "output_00001_.png"
        output.parent.mkdir(parents=True)
        target = root / "outside.png"
        target.write_bytes(b"outside")
        output.symlink_to(target)
        assert output.is_symlink() and output.read_bytes() == b"outside"
        try:
            read_output(root, prompt, output.name, max_bytes=10)
        except ValueError as error:
            assert str(error) == "resource_output_invalid"
        else:
            raise AssertionError("output reader accepted a real symlink")


def check_symlink_with_linux_fallback(resources):
    try:
        check_symlink(resources)
    except OSError as error:
        if sys.platform != "win32" or getattr(error, "winerror", None) != 1314:
            raise
        safety = resources.resolve() / "al1s_resources/safety.py"
        subprocess.run([
            "docker", "run", "--rm", "--pull=never", "--network=none", "--read-only",
            "--tmpfs", "/tmp", "--cap-drop=ALL", "--security-opt=no-new-privileges:true",
            "--mount", f"type=bind,source={Path(__file__).resolve()},target=/fixture/check.py,readonly",
            "--mount", f"type=bind,source={safety},target=/fixture/resources/al1s_resources/safety.py,readonly",
            "--entrypoint", "python", PYTHON_IMAGE, "-I", "-B", "/fixture/check.py", "/fixture/resources",
        ], check=True, timeout=60)


if __name__ == "__main__":
    check_symlink(Path(sys.argv[1]))
    print("real Linux symlink rejected")
