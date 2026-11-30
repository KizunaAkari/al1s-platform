"""Change only the registered platform and Bot key assignments."""

import os
from pathlib import Path
from tempfile import NamedTemporaryFile

KEY = "AL1S_NOTIFICATION_MASTER_KEY"
BOT_KEY = "AL1S_MEME_MASTER_KEY"


def key_line(payload: bytes, variable: str = KEY) -> tuple[int, str, list[str]]:
    lines = payload.decode("utf-8").splitlines(keepends=True)
    indexes = [index for index, line in enumerate(lines) if line.startswith(variable + "=")]
    if len(indexes) != 1:
        raise ValueError("exactly one plain master key assignment is required")
    index = indexes[0]
    value = lines[index].rstrip("\r\n").partition("=")[2]
    if len(value.encode("utf-8")) < 32 or any(ord(char) < 32 for char in value):
        raise ValueError("platform key is missing, invalid or too short")
    return index, value, lines


def replace_key(payload: bytes, new_key: str, variable: str = KEY) -> bytes:
    index, _, lines = key_line(payload, variable)
    newline = lines[index][len(lines[index].rstrip("\r\n")) :]
    lines[index] = variable + "=" + new_key + newline
    return "".join(lines).encode("utf-8")


def activate_key(path: Path, expected: bytes, candidate: bytes) -> None:
    if path.read_bytes() != expected:
        raise RuntimeError("activation target changed")
    temporary: Path | None = None
    try:
        with NamedTemporaryFile(dir=path.parent, prefix=".al1s-key-", delete=False) as file:
            temporary = Path(file.name)
            file.write(candidate)
            file.flush()
            os.fsync(file.fileno())
        os.replace(temporary, path)
        if os.name != "nt":
            directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
