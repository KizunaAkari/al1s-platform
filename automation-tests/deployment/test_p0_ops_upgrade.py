"""Exercise the shipped ops executor through a real socket on disposable state."""

from copy import deepcopy
import json
import os
from pathlib import Path, PurePosixPath
import shutil
from uuid import uuid4

import pytest

from test_p0_runtime_integration import ROOT, cli, credentials, free_port, isolated_manifest, wait_for


@pytest.mark.skipif(os.environ.get("AL1S_TEST_P0_STACK") != "1", reason="requires isolated cached P0 images")
def test_ops_recovers_an_interrupted_rust_image_switch_and_keeps_a_restorable_backup(tmp_path, monkeypatch):
    monkeypatch.syspath_prepend(str(ROOT / "backend/al1s-backend"))
    from al1s.components.host.compose_driver import SELECTORS

    suffix = uuid4().hex[:10]
    project = f"al1s-p0-ops-{suffix}"
    candidate_tag = f"al1s-platform:p0-ops-fixture-{suffix}"
    original = os.environ["AL1S_TEST_P0_APP_IMAGE"]
    candidate = os.environ["AL1S_TEST_P0_SWITCH_IMAGE"]
    ops_image = os.environ["AL1S_TEST_P0_OPS_IMAGE"]
    original_id = cli("image", "inspect", "--format", "{{.Id}}", original)
    candidate_id = cli("image", "inspect", "--format", "{{.Id}}", candidate)
    assert candidate_id != original_id
    native = json.loads(cli("run", "--rm", "--network=none", "--pull=never", "--read-only", "--entrypoint",
                            "/usr/local/bin/al1s", candidate, "version", "platform"))["version"]

    credentials(tmp_path)
    manifest, environment, _, _ = isolated_manifest(tmp_path, project, free_port(), free_port())
    state = json.loads(manifest.read_text(encoding="utf-8"))
    services = state["services"]
    services["backend"].pop("ports", None)
    for component, service in (("platform", "backend"), ("postgresql", "postgres"),
                               ("s3", "storage"), ("mqtt", "mosquitto")):
        services[service]["image"] = "${" + SELECTORS[component] + ":?fixture selector required}"
    manifest.write_text(json.dumps(state), encoding="utf-8")
    fixture_env = tmp_path / "fixture.env"
    selectors_file = tmp_path / "images.env"
    values = dict(line.split("=", 1) for line in fixture_env.read_text(encoding="utf-8").splitlines())
    selectors_file.write_text("".join(f"{key}={values[key]}\n" for key in SELECTORS.values()), encoding="utf-8")

    # Docker Desktop exposes the same disposable directory to its Linux engine.
    # The Linux Docker CLI in ops uses that path for its own mounts and backups.
    physical_root = tmp_path.resolve()
    if os.name == "nt":
        drive, *parts = physical_root.parts
        engine_root = PurePosixPath("/run/desktop/mnt/host", drive[0].lower(), *parts)
    else:
        engine_root = PurePosixPath(physical_root.as_posix())
    allowed_configs = {
        (ROOT / "al1s-deployment/compose/tls/nginx.conf").resolve(),
        (ROOT / "al1s-deployment/compose/mosquitto/config/mosquitto.conf").resolve(),
    }
    linux_state = deepcopy(state)
    for service in linux_state["services"].values():
        for mount in service.get("volumes", []):
            if mount["type"] != "bind":
                continue
            path = Path(mount["source"]).resolve()
            if not path.is_relative_to(physical_root):
                assert path in allowed_configs
                path = Path(shutil.copyfile(path, physical_root / path.name))
            mount["source"] = str(engine_root / path.relative_to(physical_root).as_posix())
    (tmp_path / "compose-engine.json").write_text(json.dumps(linux_state), encoding="utf-8")
    host = json.loads((tmp_path / "host.json").read_text(encoding="utf-8"))
    host.update(deployment_root=str(engine_root), compose_files=[str(engine_root / "compose-engine.json")],
                env_files=[str(engine_root / fixture_env.name), str(engine_root / selectors_file.name)],
                selectors_file=str(engine_root / selectors_file.name), state_dir=str(engine_root / "ops-state"))
    plan = {"host": host, "original_id": original_id, "candidate_id": candidate_id,
            "candidate_tag": candidate_tag, "native": native}
    (tmp_path / "socket-test.json").write_text(json.dumps(plan), encoding="utf-8")
    probe = Path(__file__).with_name("p0_ops_socket_probe.py")
    shutil.copyfile(probe, tmp_path / probe.name)

    def compose(*args):
        return cli("compose", "-p", project, "--env-file", str(fixture_env), "--env-file", str(selectors_file),
                   "-f", str(manifest), *args, environment=environment)

    def healthy():
        return cli("inspect", "--format", "{{.State.Health.Status}}", f"{project}-backend") == "healthy"

    def db_exec(*args):
        return compose("exec", "-T", "postgres", *args)

    archive = tmp_path / "release.tar"
    runner_name = project + "-socket-probe"
    owns_tag = False
    try:
        compose("up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "50", "postgres")
        compose("--profile", "tools", "run", "--rm", "--no-deps", "--pull", "never", "migrate")
        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never")
        wait_for(healthy, timeout=85)
        db_exec("psql", "-U", "fixture", "-d", "al1s_fixture", "-v", "ON_ERROR_STOP=1", "-c",
                "CREATE TABLE p0_restore_probe (id integer primary key); INSERT INTO p0_restore_probe VALUES (42)")

        cli("image", "tag", candidate_id, candidate_tag)
        owns_tag = True
        cli("image", "save", "-o", str(archive), candidate_tag)
        group = cli("inspect", "--format", "{{if .HostConfig.GroupAdd}}{{index .HostConfig.GroupAdd 0}}{{end}}",
                    "al1s-platform-ops")
        assert group.isdecimal(), "registered ops socket group is required"
        proof = json.loads(cli(
            "run", "--rm", "--name", runner_name, "--pull=never", "--network=none", "--read-only", "--tmpfs", "/tmp",
            "--cap-drop=ALL", "--security-opt=no-new-privileges:true", "--group-add", group,
            "--env", "DOCKER_CONFIG=/tmp/p0-ops-docker", "--env", "PYTHONPATH=/app",
            "--mount", "type=bind,source=/var/run/docker.sock,target=/var/run/docker.sock,readonly",
            "--mount", f"type=bind,source={physical_root},target={engine_root}",
            "--entrypoint", "python", ops_image, "-B", str(engine_root / probe.name), str(engine_root),
            timeout=320,
        ))
        dump = (physical_root / proof["dump"]).resolve()
        assert dump.is_relative_to(physical_root)
        cli("cp", str(dump), f"{project}-postgres:/tmp/ops-fixture.dump")
        db_exec("createdb", "-U", "fixture", "al1s_fixture_restore")
        db_exec("pg_restore", "--exit-on-error", "-U", "fixture", "-d", "al1s_fixture_restore", "/tmp/ops-fixture.dump")
        assert db_exec("psql", "-U", "fixture", "-d", "al1s_fixture_restore", "-Atc",
                       "SELECT id FROM p0_restore_probe") == "42"
        assert db_exec("psql", "-U", "fixture", "-d", "al1s_fixture_restore", "-Atc",
                       "SELECT version_num FROM alembic_version") == proof["schema"]
    finally:
        try:
            if runner_name in cli("container", "ls", "-a", "--format", "{{.Names}}",
                                  "--filter", "name=" + runner_name).splitlines():
                cli("rm", "-f", runner_name)
        finally:
            try:
                compose("down", "--timeout", "12", "--volumes", "--remove-orphans")
            finally:
                if owns_tag:
                    cli("image", "rm", candidate_tag)
                archive.unlink(missing_ok=True)
