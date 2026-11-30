import os
import signal
import sys
import time
from collections.abc import Callable, Sequence
from contextlib import suppress
from threading import Event, Thread

import structlog

from al1s.app.logging import configure_logging


def load_group(name: str) -> list[tuple[str, Callable[[Event], None]]]:
    if name == "communications":
        from al1s.infrastructure import notification_worker, terminal_monitor_worker, worker

        return [
            ("events", worker.run),
            ("notifications", notification_worker.run),
            ("terminal-monitor", terminal_monitor_worker.run),
        ]
    if name == "maintenance":
        from al1s.infrastructure import media_worker, release_worker

        return [("media", media_worker.run), ("release-verifier", release_worker.run)]
    raise ValueError("background_group_invalid")


def run_group(
    runners: Sequence[tuple[str, Callable[[Event], None]]],
    requested_stop: Event,
    *,
    shutdown_timeout: float = 55,
    worker_stop: Event | None = None,
) -> int:
    if requested_stop.is_set():
        return 0
    stop, failed = worker_stop or Event(), Event()
    logger = structlog.get_logger()
    threads: list[Thread] = []

    def report(event: str, **values: object) -> None:
        with suppress(Exception):
            logger.error(event, **values)

    def run_one(name: str, runner: Callable[[Event], None]) -> None:
        try:
            runner(stop)
        except BaseException as error:
            failed.set()
            stop.set()
            report("background_worker_failed", worker=name, error=type(error).__name__)
        else:
            if not requested_stop.is_set() and not failed.is_set():
                failed.set()
                stop.set()
                report("background_worker_exited", worker=name)
        finally:
            if failed.is_set():
                stop.set()

    try:
        for name, runner in runners:
            if requested_stop.is_set() or failed.is_set():
                break
            thread = Thread(target=run_one, args=(name, runner), name=name)
            thread.start()
            threads.append(thread)
    except Exception as error:
        failed.set()
        report("background_worker_start_failed", error=type(error).__name__)

    while not requested_stop.wait(0.1) and not failed.is_set() and not stop.is_set():
        pass
    if not requested_stop.is_set() and not failed.is_set():
        failed.set()
    stop.set()
    deadline = time.monotonic() + shutdown_timeout
    for thread in threads:
        thread.join(max(0, deadline - time.monotonic()))
    if any(thread.is_alive() for thread in threads):
        report("background_worker_shutdown_timeout")
        os._exit(1)
    return 1 if failed.is_set() else 0


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("background_group_invalid")
    configure_logging()
    runners = load_group(sys.argv[1])
    requested_stop, worker_stop = Event(), Event()

    def request_shutdown(_signum: int, _frame: object) -> None:
        requested_stop.set()
        worker_stop.set()

    for signum in (signal.SIGINT, signal.SIGTERM):
        signal.signal(signum, request_shutdown)
    raise SystemExit(run_group(runners, requested_stop, worker_stop=worker_stop))


if __name__ == "__main__":
    main()
