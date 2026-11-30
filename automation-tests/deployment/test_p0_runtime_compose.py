"""Static contract for the registered Rust topology."""

from pathlib import Path

import yaml
import pytest

MANIFEST = Path(__file__).parents[2] / "al1s-deployment/compose/compose.runtime.yaml"
EXPECTED = {
    "backend": "al1s-platform-app",
    "tls-gateway": "al1s-platform-gateway",
    "ops": "al1s-platform-ops",
    "postgres": "al1s-platform-db",
    "mosquitto": "al1s-platform-mqtt",
    "storage": "al1s-platform-storage",
    "migrate": "al1s-platform-migrate",
}


def test_p0_has_six_regular_services_and_one_independent_migration_job():
    config = yaml.safe_load(MANIFEST.read_text(encoding="utf-8"))
    services = config["services"]
    assert config["name"] == "al1s-platform"
    assert {key: value["container_name"] for key, value in services.items()} == EXPECTED
    assert [name for name, value in services.items() if value.get("profiles")] == ["migrate"]
    app, migrate = services["backend"], services["migrate"]
    assert app["build"]["target"] == "rust-runtime"
    assert migrate["build"]["target"] == "migration"
    assert "AL1S_COMPONENT_PLATFORM_IMAGE" in app["image"]
    assert "AL1S_PLATFORM_MIGRATE_IMAGE" in migrate["image"]
    assert migrate["profiles"] == ["tools"]
    assert migrate["command"] == ["alembic", "upgrade", "head"]
    assert migrate["restart"] == "no"
    assert [
        key for key, value in services.items()
        if "/var/run/docker.sock:/var/run/docker.sock" in value.get("volumes", [])
    ] == ["ops"]


def test_p0_reuses_registered_mounts_and_binds_logs_before_dependency_readiness():
    config = yaml.safe_load(MANIFEST.read_text(encoding="utf-8"))
    app, storage = (config["services"][name] for name in ("backend", "storage"))
    assert app["healthcheck"]["test"] == ["CMD", "/usr/local/bin/al1s", "healthcheck"]
    assert "depends_on" not in app
    assert app["logging"]["driver"] == "local"
    assert "127.0.0.1:15144:15144/udp" in app["ports"]
    assert app["networks"]["log-ingest"]["aliases"] == ["log-collector"]
    assert [mount for mount in app["volumes"]
            if isinstance(mount, str) and "/var/lib/al1s-logs" in mount] == [
        "al1s-retained-logs:/var/lib/al1s-logs",
    ]
    assert "seaweed-s3" in storage["networks"]["control"]["aliases"]
    assert config["volumes"]["al1s-retained-logs"] == {
        "external": True, "name": "al1s-platform-retained-logs",
    }
    assert config["volumes"]["al1s-next-postgres"] == {
        "external": True, "name": "al1s-platform-smoke-postgres",
    }
    assert config["networks"]["control"] == {
        "external": True, "name": "al1s-platform-smoke-control",
    }


def test_p0_deployment_entrypoints_share_the_runtime_manifest():
    scripts = MANIFEST.parents[1] / "scripts"
    for launcher in ("Manage-Platform.ps1", "platform.sh"):
        source = (scripts / launcher).read_text(encoding="utf-8")
        assert "compose.runtime.yaml" in source
        assert "compose.unified.yaml" not in source and "compose.logging.yaml" not in source
        assert "--profile" in source and "--no-build" in source
    assert "Manage-Platform.ps1" in (scripts / "platform.ps1").read_text(encoding="utf-8")


@pytest.mark.parametrize("level,expected", [
    ("debug", "info"), ("info", "info"), ("notice", "info"), ("warn", "warning"),
    ("error", "error"), ("crit", "error"), ("alert", "error"), ("emerg", "error"),
])
def test_retained_nginx_level_precedes_stderr_in_rollback_reader(monkeypatch, level, expected):
    monkeypatch.syspath_prepend(str(MANIFEST.parents[2] / "backend/al1s-backend"))
    from al1s.bots.retained_logs import describe

    message = f"2026/11/16 10:10:12 [{level}] 1#1: worker process 26 exited with code 0"
    actual, _, important = describe(message, 27)
    assert actual == expected
    assert important == (expected in {"warning", "error"})


def test_retained_nginx_rollback_reader_preserves_failures(monkeypatch):
    monkeypatch.syspath_prepend(str(MANIFEST.parents[2] / "backend/al1s-backend"))
    from al1s.bots.retained_logs import describe

    assert describe('2026/11/16 10:10:12 [notice] 1#1: "GET /x HTTP/1.1" 502 157', 27)[0] == "error"
    assert describe('2026/11/16 10:10:12 [notice] 1#1: "GET /x HTTP/1.1" 401 64', 27)[0] == "warning"
    assert describe('untrusted body 2026/11/16 10:10:12 [notice] 1#1: failed', 27)[0] == "error"
    assert describe('{"level":"error","event":"body [notice]"}', 30)[0] == "error"
