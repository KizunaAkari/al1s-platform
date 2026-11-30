"""Run the shipped Discord client and encrypted queue against the Rust stack."""

import json
import os
import ssl
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import HTTPSHandler, ProxyHandler, Request, build_opener
from uuid import UUID, uuid4

import pytest

from test_p0_runtime_integration import REGULAR, cli, credentials, free_port, isolated_manifest, wait_for


@pytest.mark.skipif(os.environ.get("AL1S_TEST_P0_STACK") != "1", reason="requires isolated cached P0 images")
def test_shipped_discord_client_registers_and_drains_its_encrypted_queue(tmp_path, monkeypatch):
    image = os.environ["AL1S_TEST_P0_DISCORD_IMAGE"]
    cli("image", "inspect", "--format", "{{.Id}}", image)
    project = "al1s-p0-discord-" + uuid4().hex[:10]
    credentials(tmp_path)
    manifest, environment, public, secret = isolated_manifest(tmp_path, project, free_port(), free_port())
    state = json.loads(manifest.read_text(encoding="utf-8"))
    state["services"]["backend"].pop("ports", None)
    state["services"]["postgres"]["command"] = ["postgres", "-c", "log_error_verbosity=verbose"]
    manifest.write_text(json.dumps(state), encoding="utf-8")

    def compose(*args):
        return cli("compose", "-p", project, "-f", str(manifest), *args, environment=environment)

    opener = build_opener(ProxyHandler({}), HTTPSHandler(
        context=ssl.create_default_context(cafile=str(tmp_path / "ca.crt")),
    ))

    def request(route, expect, *, method=None, payload=None, headers=None):
        data = None if payload is None else json.dumps(payload).encode()
        call = Request(public + route, data=data, headers=headers or {}, method=method)
        try:
            with opener.open(call, timeout=12) as response:
                status, incoming, body = response.status, response.headers, response.read(1024 * 1024)
        except HTTPError as error:
            status, incoming, body = error.code, error.headers, error.read(2048)
        assert status == expect, (route, status, body[:2048])
        return json.loads(body), incoming

    try:
        compose("up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "50", "postgres")
        compose("--profile", "tools", "run", "--rm", "--no-deps", "--pull", "never", "migrate")
        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never")
        wait_for(lambda: all(cli("inspect", "--format", "{{.State.Health.Status}}", f"{project}-{name}")
                             == "healthy" for name in REGULAR), timeout=85)

        csrf = {"Content-Type": "application/json", "Origin": public, "X-AL1S-CSRF": "1"}
        _, headers = request("/api/v1/auth/login", 200, payload={"password": secret}, headers=csrf)
        admin = {**csrf, "Cookie": headers["Set-Cookie"].split(";", 1)[0]}
        services = "/api/v1/bots/services"
        service, _ = request(services, 201, payload={"name": "P0 Discord", "kind": "discord_bridge"},
                             headers={**admin, "Idempotency-Key": str(uuid4())})
        gateway, _ = request(services, 201, payload={"name": "P0 OneBot", "kind": "onebot_gateway"},
                             headers={**admin, "Idempotency-Key": str(uuid4())})
        service_id = UUID(service["service_id"])
        service_path = f"{services}/{service_id}"
        grant, _ = request(service_path + "/registration-grants", 201, payload={}, headers=admin)
        application_id = "12345678901234567"
        config, _ = request(service_path + "/config-versions", 201, payload={
            "settings": {"DISCORD_APPLICATION_ID": application_id},
            "secret": secret,
            "onebot_service_id": gateway["service_id"],
        }, headers={**admin, "Idempotency-Key": str(uuid4()), "If-Match": str(service["row_version"])})

        channel, _ = request("/api/v1/notifications/channels", 201, payload={
            "kind": "smtp", "name": "Local unreachable SMTP destination",
            "settings": {"host": "127.0.0.1", "port": 2525, "security": "plain",
                         "from_address": "sender@example.test", "timeout_seconds": 3},
        }, headers={**admin, "Idempotency-Key": str(uuid4())})
        rules_path = "/api/v1/notifications/discord-forward-rules"
        rule_payload = {
            "bot_service_id": str(service_id), "name": "Fixture rule", "guild_id": "12345678901234567",
            "channel_id": "12345678901234568", "trigger_kind": "contains", "trigger_text": "fixture",
            "actions": [{"channel_id": channel["channel_id"], "kind": "smtp",
                         "target": "receiver@example.test", "review_policy": "none"}],
        }
        rule, _ = request(rules_path, 201, payload=rule_payload, headers=admin)
        updated, _ = request(f"{rules_path}/{rule['id']}", 200, method="PUT",
                             payload={**rule_payload, "name": "Updated fixture rule"},
                             headers={**admin, "If-Match": str(rule["row_version"])})
        assert updated["row_version"] == 2

        monkeypatch.setenv("FIXTURE_DISCORD_INPUT", json.dumps({
            "registrationCode": grant["registration_code"], "applicationId": application_id,
            "serviceId": str(service_id), "ruleId": rule["id"],
        }))
        probe = Path(__file__).with_name("p0_discord_worker.mjs")
        try:
            cli("run", "--rm", "--pull=never", "--read-only", "--tmpfs", "/tmp",
                "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
                "--network", state["networks"]["control"]["name"], "--entrypoint", "node",
                "--env", "FIXTURE_DISCORD_INPUT", "--env", "NODE_EXTRA_CA_CERTS=/tmp/p0-ca.crt",
                "--mount", f"type=bind,source={tmp_path / 'ca.crt'},target=/tmp/p0-ca.crt,readonly",
                "--mount", f"type=bind,source={probe},target=/opt/p0-discord-worker.mjs,readonly",
                image, "/opt/p0-discord-worker.mjs", timeout=60)
        except AssertionError as error:
            database = compose("logs", "--no-color", "--tail", "60", "postgres")
            raise AssertionError(f"{error.args[0]}\nIsolated PostgreSQL log:\n{database}") from error

        applications, _ = request(service_path + "/config-applications", 200, headers=admin)
        applied, = applications["items"]
        assert applied["application_id"] == config["application"]["application_id"]
        assert applied["status"] == "applied"
        reports, _ = request(service_path + "/health-reports", 200, headers=admin)
        report, = reports["items"]
        assert report["status"] == "healthy"
        assert report["config_version_id"] == config["version"]["config_version_id"]
        assert report["diagnostics"]["p0_fixture"] is True
        rows = compose("exec", "-T", "postgres", "psql", "-U", "fixture", "-d", "al1s_fixture", "-tAc",
                       f"SELECT count(*) FROM information_message_reviews WHERE service_id='{service_id}'")
        assert rows == "1"
    finally:
        compose("down", "--timeout", "12", "--volumes", "--remove-orphans")
