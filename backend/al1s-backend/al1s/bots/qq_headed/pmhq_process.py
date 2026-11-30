"""Bounded native startup; launcher exit is not QQ exit. Own process group only."""
import os
import signal
import subprocess
import sys
import time
from collections.abc import Callable
from pathlib import Path

from al1s.bots.qq_headed.health import read_pmhq_health


def wait_ready(check: Callable[[], bool], *, attempts: int,
               sleep: Callable[[float], None] = time.sleep,
               cancelled: Callable[[], bool] = lambda: False) -> bool:
    for _ in range(attempts):
        if cancelled():
            return False
        if check():
            return True
        sleep(1)
    return False


def display_ready() -> bool:
    return subprocess.run(["xdpyinfo", "-display", ":99"], stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL, timeout=3, check=False).returncode == 0


def _qq_processes(group: int) -> dict[int, int]:
    processes = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            pid = int(entry.name)
            if os.getpgid(pid) != group or (entry / "comm").read_text().strip() != "qq":
                continue
            fields = (entry / "stat").read_text().rpartition(") ")[2].split()
            if fields[0] not in {"Z", "X"}:
                processes[pid] = int(fields[1])
        except (OSError, IndexError, ValueError):
            continue
    return processes


def owned_qq(group: int) -> bool:
    return bool(_qq_processes(group))


def stop_group(group: int) -> None:
    processes = _qq_processes(group)
    for pid, parent in processes.items():
        if parent not in processes:
            try:
                if os.getpgid(pid) == group:
                    os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
    deadline = time.monotonic() + 8
    while _qq_processes(group) and time.monotonic() < deadline:
        time.sleep(.2)
    processes = _qq_processes(group)
    for pid in processes:
        try:
            if os.getpgid(pid) == group:
                os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    if processes:
        deadline = time.monotonic() + 1
        while _qq_processes(group) and time.monotonic() < deadline:
            time.sleep(.1)
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(group, sig)
        except ProcessLookupError:
            return
        time.sleep(1)


def run_pmhq(config: Path) -> int:
    if not wait_ready(display_ready, attempts=20):
        return 78
    process = subprocess.Popen(["dbus-run-session", "/opt/pmhq", "--config=" + str(config)],
                               start_new_session=True)
    stopping = False

    def terminate(_signum: int, _frame: object) -> None:
        nonlocal stopping
        stopping = True

    previous = {sig: signal.signal(sig, terminate) for sig in (signal.SIGTERM, signal.SIGINT)}
    try:
        if not wait_ready(lambda: not stopping and owned_qq(process.pid)
                          and read_pmhq_health().ready, attempts=90, cancelled=lambda: stopping):
            print("qq_pmhq_start_failed", flush=True)
            return 78
        while not stopping:
            if not owned_qq(process.pid) or not display_ready():
                print("qq_client_stopped", flush=True)
                return 78
            time.sleep(2)
        return 0
    finally:
        stop_group(process.pid)
        process.wait(timeout=5)
        for sig, handler in previous.items():
            signal.signal(sig, handler)


def main() -> int:
    if os.environ.get("AL1S_QQ_IDENTITY_BLOCKED") == "1":
        return 78
    if len(sys.argv) > 1 and sys.argv[1] == "llbot":
        if not wait_ready(lambda: read_pmhq_health().ready, attempts=100):
            return 78
        os.execvp("node", ["node", "--enable-source-maps", "/app/llbot/llbot.js",
                          "--pmhq-host=127.0.0.1", "--pmhq-port=13000"])
    return run_pmhq(Path("/app/llbot/data/pmhq/pmhq_config.json"))


if __name__ == "__main__":
    raise SystemExit(main())
