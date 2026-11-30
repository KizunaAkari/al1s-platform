"""Execute the registered ops driver from inside the shipped ops image."""

import json
import shutil
import sys
from datetime import UTC, datetime
from pathlib import Path
from uuid import uuid4

from al1s.components.host.backup import checksum, schema_revision
from al1s.components.host.commands import CommandRunner
from al1s.components.host.compose_driver import ComposeDeployment, SELECTORS
from al1s.components.host.config import HostSettings
from al1s.components.host.deployment_driver import DeploymentDriver
from al1s.components.host.executor import HostComponentExecutor
from al1s.components.host.journal import HostJournal


def rehearse(root):
    plan = json.loads((root / "socket-test.json").read_text(encoding="utf-8"))
    settings = HostSettings.model_validate(plan["host"])
    assert settings.deployment_root == root and settings.project.startswith("al1s-p0-ops-")
    assert settings.container_name_prefix == settings.project + "-"
    runner = CommandRunner()
    deployment = ComposeDeployment(settings, runner)
    state = deployment.config()
    for service in state["services"].values():
        assert service["container_name"].startswith(settings.container_name_prefix)
        for mount in service.get("volumes", []):
            if mount["type"] == "bind":
                assert Path(mount["source"]).is_relative_to(root)
    for collection in ("networks", "volumes"):
        assert all(item["name"].startswith(settings.container_name_prefix)
                   for item in state[collection].values())

    original_selectors = deployment.selectors()
    assert deployment.inspect("backend")["Image"] == plan["original_id"]
    before = schema_revision(deployment)
    archive = root / "release.tar"
    candidate_tag = plan["candidate_tag"]
    identity = uuid4()
    now = datetime.now(UTC).isoformat()
    release = {
        "release_id": str(uuid4()), "component": "platform", "version": settings.project,
        "architecture": "amd64", "native_version": plan["native"], "compatible_from": plan["native"],
        "state": "published", "row_version": 1, "created_at": now,
        "candidate_image": candidate_tag, "expected_image_id": plan["candidate_id"],
        "size_bytes": archive.stat().st_size, "sha256": checksum(archive),
    }
    operation = {
        "operation_id": str(identity), "component": "platform", "target": {"kind": "platform"},
        "release_id": release["release_id"], "expected_source": deployment.source_identity("platform"),
        "state": "accepted", "stage": "accepted", "created_at": now, "updated_at": now, "row_version": 1,
    }
    payload = {"operation": operation, "release": release}

    class FixtureReleaseSource:
        def download(self, release, path):
            assert release.candidate_image == candidate_tag
            shutil.copyfile(archive, path)

    class InterruptedDeployment(DeploymentDriver):
        def verify(self, identity, payload, point):
            assert super().verify(identity, payload, point)
            assert deployment.inspect("backend")["Image"] == plan["candidate_id"]
            raise KeyboardInterrupt("fixture interruption after candidate verification")

    journal = HostJournal(settings.state_dir / "operations")
    interrupted = InterruptedDeployment(deployment, FixtureReleaseSource())
    executor = HostComponentExecutor(journal, interrupted)
    try:
        try:
            result = executor.execute(identity, payload)
        except KeyboardInterrupt as error:
            assert str(error) == "fixture interruption after candidate verification"
        else:
            raise AssertionError(f"did not reach the verified candidate: {result}")
        assert journal.load(identity)["state"] == "verifying"
        assert deployment.selectors()[SELECTORS["platform"]] == candidate_tag

        resumed = HostComponentExecutor(journal, DeploymentDriver(deployment, FixtureReleaseSource()))
        assert resumed.status(identity)["stage"] == "executor_interrupted"
        recovered = resumed.reconcile(identity)
        assert recovered["state"] == "failed_safe" and recovered["proof"] is True
        assert resumed.execute(identity, payload) == recovered
        assert deployment.inspect("backend")["Image"] == plan["original_id"]
        assert deployment.selectors() == original_selectors
        assert schema_revision(deployment) == before

        backup_dir = interrupted.directory(identity)
        dump = backup_dir / "database.dump"
        assert json.loads((backup_dir / "backups.json").read_text(encoding="utf-8")) == {"database.dump": checksum(dump)}
        print(json.dumps({"dump": str(dump.relative_to(root)), "schema": before}))
    finally:
        (interrupted.directory(identity) / "candidate.tar").unlink(missing_ok=True)


if __name__ == "__main__":
    rehearse(Path(sys.argv[1]).resolve())
