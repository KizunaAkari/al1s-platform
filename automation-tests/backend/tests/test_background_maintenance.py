import threading
import time

import pytest

from al1s.infrastructure import background_worker, media_worker, release_worker


@pytest.mark.parametrize(
    'blocked_phase', ['linux-release', 'component-release', 'component-timeout']
)
def test_maintenance_group_keeps_media_and_upgrade_monitor_running_during_verification(
    monkeypatch, blocked_phase,
):
    verifying = threading.Event()
    release_verifier = threading.Event()
    media_running = threading.Event()
    requested = threading.Event()
    monitor_checks = []
    media_cycles = []
    component_calls = []
    disposed = []

    class Engine:
        def dispose(self): disposed.append('engine')

    class Store:
        def __init__(self, *_args): pass
        def close(self): disposed.append('store')

    class Release:
        def __init__(self, *_args): pass
        def verify_once(self):
            if blocked_phase == 'linux-release':
                verifying.set()
                release_verifier.wait(10)
        def cleanup_once(self): pass

    class Components:
        def verify_once(self):
            component_calls.append(time.monotonic())
            if blocked_phase == 'component-release':
                verifying.set()
                release_verifier.wait(10)
            elif blocked_phase == 'component-timeout' and len(component_calls) == 1:
                verifying.set()
                raise TimeoutError('synthetic remote host timeout')

    class Operations:
        def active_operations(self):
            monitor_checks.append(time.monotonic())
            return []

    class Upgrades:
        store = Operations()

    class Settings:
        def __init__(self): self.host_managers = {}
        def model_copy(self, **_kwargs): return self

    monkeypatch.setattr(release_worker, 'get_settings', lambda: Settings())
    monkeypatch.setattr(release_worker, 'create_database_engine', lambda _settings: Engine())
    monkeypatch.setattr(release_worker, 'create_session_factory', lambda _engine: object())
    monkeypatch.setattr(release_worker, 'S3BlobStore', Store)
    monkeypatch.setattr(release_worker, 'ReleaseRepository', lambda _sessions: object())
    monkeypatch.setattr(release_worker, 'ReleaseService', Release)
    monkeypatch.setattr(release_worker, 'MaintenanceRepository', lambda _sessions: object())
    monkeypatch.setattr(release_worker, 'MaintenanceService', lambda *_args: object())
    monkeypatch.setattr(
        release_worker, 'component_services', lambda *_args: (None, Components(), Upgrades())
    )

    def media(stop):
        media_running.set()
        while not stop.wait(0.05):
            media_cycles.append(time.monotonic())

    monkeypatch.setattr(media_worker, 'run', media)
    result = []
    parent = threading.Thread(target=lambda: result.append(background_worker.run_group(
        background_worker.load_group('maintenance'), requested, shutdown_timeout=5)))
    parent.start()
    try:
        assert verifying.wait(2) and media_running.wait(2)
        deadline = time.monotonic() + (7 if blocked_phase == 'component-timeout' else 4)
        while time.monotonic() < deadline:
            if (len(monitor_checks) >= 2 and len(media_cycles) >= 2
                    and (blocked_phase != 'component-timeout' or len(component_calls) >= 2)):
                break
            time.sleep(0.05)
        assert len(monitor_checks) >= 2 and len(media_cycles) >= 2
        if blocked_phase == 'component-timeout':
            assert len(component_calls) >= 2
    finally:
        requested.set()
        release_verifier.set()
        parent.join(7)
    assert not parent.is_alive() and result == [0]
    assert sorted(disposed) == ['engine', 'store']
