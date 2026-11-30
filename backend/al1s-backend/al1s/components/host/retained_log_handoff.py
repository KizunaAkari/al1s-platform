"""Transfer the retained-log volume after the current writer has stopped."""

import argparse
import os
import re
import stat

DIRECTORY = "/var/lib/al1s-logs"
SEGMENT = re.compile(r"[0-9]{10}\.(?:jsonl|tmp)\Z")
WRITERS = {"collector": 0, "rust": 10001}


def handoff(writer: str) -> int:
    uid = WRITERS[writer]
    flags = os.O_RDONLY | os.O_NOFOLLOW
    directory = os.open(DIRECTORY, flags | os.O_DIRECTORY)
    files: list[int] = []
    try:
        if os.fstat(directory).st_uid not in WRITERS.values():
            raise ValueError("unregistered retained-log volume owner")
        for name in os.listdir(directory):
            if not SEGMENT.fullmatch(name):
                continue
            if len(files) >= 1024:
                raise ValueError("too many retained-log segments for handoff")
            entry = os.open(name, flags | os.O_NONBLOCK, dir_fd=directory)
            files.append(entry)
            info = os.fstat(entry)
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid not in WRITERS.values():
                raise ValueError("unsafe retained-log segment")
        for entry in files:
            os.fchown(entry, uid, -1)
        os.fchown(directory, uid, -1)
        os.fsync(directory)
        return len(files)
    finally:
        for entry in files:
            os.close(entry)
        os.close(directory)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("writer", choices=WRITERS)
    args = parser.parse_args()
    print(f"writer={args.writer} segments={handoff(args.writer)}")


if __name__ == "__main__":
    main()
