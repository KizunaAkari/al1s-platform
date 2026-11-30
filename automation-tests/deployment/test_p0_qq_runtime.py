"""Exercise the shipped QQ business runtime with an isolated platform database."""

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
def test_qq_settings_survive_runtime_restart_through_authenticated_platform_proxy(tmp_path, monkeypatch):
    image = os.environ["AL1S_TEST_P0_QQ_IMAGE"]
    project = "al1s-p0-qq-" + uuid4().hex[:10]
    qq = project + "-runtime"
    credentials(tmp_path)
    manifest, environment, public, secret = isolated_manifest(tmp_path, project, free_port(), free_port())
    stack = json.loads(manifest.read_text(encoding="utf-8"))
    backend = stack["services"]["backend"]
    backend.pop("ports", None)
    backend["environment"].update({
        "AL1S_MEME_QQ_BACKEND_URL": "http://fixture-qq:3101", "AL1S_MEME_BACKEND_TOKEN": secret,
    })
    manifest.write_text(json.dumps(stack), encoding="utf-8")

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

    runtime_variables = {
        "AL1S_MEME_ROLE": "qq",
        "AL1S_MEME_DATABASE_URL": backend["environment"]["AL1S_DATABASE_URL"],
        "AL1S_MEME_S3_ENDPOINT_URL": "http://seaweed-s3:8333",
        "AL1S_MEME_BACKEND_TOKEN": secret,
        "AL1S_MEME_MASTER_KEY": secret,
        "AL1S_MEME_S3_ACCESS_KEY": "fixture-access",
        "AL1S_MEME_S3_SECRET_KEY": secret,
        "AL1S_QQ_IDENTITY_BLOCKED": "1",
        "AL1S_DRAWING_DATA_ROOT": "/tmp/drawing",
    }
    for key, value in runtime_variables.items():
        monkeypatch.setenv(key, value)

    def healthy():
        value = cli("inspect", "--format", "{{.State.Health.Status}}", qq)
        if value == "unhealthy":
            raise AssertionError(cli("logs", "--tail", "20", qq))
        return value == "healthy"

    runtime_started = False
    try:
        compose("up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "50", "postgres")
        compose("--profile", "tools", "run", "--rm", "--no-deps", "--pull", "never", "migrate")
        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never")
        wait_for(lambda: all(cli("inspect", "--format", "{{.State.Health.Status}}", f"{project}-{name}")
                             == "healthy" for name in REGULAR), timeout=85)

        receipt_probe = Path(__file__).with_name("p0_qq_receipt_probe.py").resolve()
        cli("run", "-d", "--name", qq, "--pull=never", "--read-only", "--tmpfs", "/tmp",
            "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--network",
            stack["networks"]["control"]["name"], "--network-alias", "fixture-qq", "--entrypoint", "python",
            "--health-cmd", "python -c 'import urllib.request as u; u.urlopen(\"http://127.0.0.1:3101/health/live\")'",
            "--health-interval", "2s", "--health-timeout", "1s", "--health-retries", "12",
            "--mount", f"type=bind,source={receipt_probe},target=/opt/p0-qq-receipt-probe.py,readonly",
            *(arg for key in runtime_variables for arg in ("--env", key)),
            image, "-m", "al1s.meme_workshop.runtime_main")
        runtime_started = True
        wait_for(healthy, timeout=28)

        csrf = {"Content-Type": "application/json", "Origin": public, "X-AL1S-CSRF": "1"}
        _, headers = request("/api/v1/auth/login", 200, payload={"password": secret}, headers=csrf)
        admin = {**csrf, "Cookie": headers["Set-Cookie"].split(";", 1)[0]}
        service, _ = request("/api/v1/bots/services", 201,
                             payload={"name": "P0 QQ", "kind": "onebot_gateway"},
                             headers={**admin, "Idempotency-Key": str(uuid4())})
        route = f"/api/v1/bots/ai/image-search/{service['service_id']}/settings"
        request(route, 401)
        initial, response_headers = request(route, 200, headers=admin)
        assert response_headers["Cache-Control"] == "no-store"
        assert initial["enabled"] is False and initial["row_version"] == 0
        operation = {**admin, "Idempotency-Key": str(uuid4()), "If-Match": "0"}
        settings = {"enabled": False, "allow_private": True, "lens_enabled": False,
                    "saucenao_enabled": False, "tracemoe_enabled": False, "strict_consensus": True,
                    "max_results": 4, "cooldown_seconds": 30, "groups": ["12345678"]}
        written, _ = request(route, 200, method="PUT", payload=settings, headers=operation)
        assert written["row_version"] == 1
        assert written["allow_private"] is True and written["groups"] == ["12345678"]
        assert written["max_results"] == 4

        service_id = service["service_id"]
        service_path = f"/api/v1/bots/services/{service_id}"
        config, _ = request(service_path + "/config-versions", 201, payload={
            "settings": {"ONEBOT_BASE_URL": "http://fixture-qq:3102"}, "secret": "p0-qq-fixture-bearer",
        }, headers={**admin, "If-Match": str(service["row_version"]), "Idempotency-Key": str(uuid4())})
        grant, _ = request(service_path + "/registration-grants", 201, payload={}, headers=admin)
        worker, _ = request("/api/v1/bots/workers/register", 201,
                            payload={"registration_code": grant["registration_code"]}, headers=csrf)
        application = config["application"]["application_id"]
        applied, _ = request(f"/api/v1/bots/worker/config-applications/{application}/result", 200,
                             payload={"receipt_event_id": str(uuid4()), "status": "applied",
                                      "worker_instance_id": "p0-qq-fixture"},
                             headers={**csrf, "Authorization": "Bearer " + worker["credential"]})
        assert applied["status"] == "applied"
        request(f"/api/v1/bots/memes/qq/settings/{service_id}", 200, method="PUT", payload={
            "enabled": True, "private_enabled": True, "qq_event_ws_url": "ws://127.0.0.1:1/events",
            "cooldown_seconds": 1, "scopes": [{"kind": "qq_group", "target_id": "12345678"}],
        }, headers={**admin, "If-Match": "0", "Idempotency-Key": str(uuid4())})
        cli("exec", qq, "python", "-B", "/opt/p0-qq-receipt-probe.py", service_id, "send", timeout=60)

        cli("restart", "--timeout", "12", qq)
        wait_for(healthy, timeout=28)
        stored, _ = request(route, 200, headers=admin)
        assert stored["row_version"] == 1 and stored["enabled"] is False
        assert stored["allow_private"] is True and stored["groups"] == ["12345678"]
        assert stored["max_results"] == 4
        cli("exec", qq, "python", "-B", "/opt/p0-qq-receipt-probe.py", service_id, "replay", timeout=40)

        cli("exec", "-d", qq, "python", "-B", "/opt/p0-qq-receipt-probe.py", "serve")
        recorded = "/tmp/p0-onebot-notifications.jsonl"
        wait_for(lambda: cli("exec", qq, "python", "-c",
                             f"from pathlib import Path; print(Path({recorded!r}).is_file())") == "True", timeout=12)
        channel, _ = request("/api/v1/notifications/channels", 201, payload={
            "kind": "qq", "name": "Isolated OneBot recipient", "settings": {}, "bot_service_id": service_id,
        }, headers={**admin, "Idempotency-Key": str(uuid4())})
        notice = {"channel_id": channel["channel_id"], "targets": ["group:12345678", "private:10003", "private:10004"],
                  "summary": "P0 OneBot notification"}
        retry = {**admin, "Idempotency-Key": str(uuid4())}
        first, _ = request("/api/v1/notifications/tests", 202, payload=notice, headers=retry)
        duplicate, _ = request("/api/v1/notifications/tests", 202, payload=notice, headers=retry)
        assert duplicate["delivery_id"] == first["delivery_id"] and duplicate["replayed"] is True
        intent = UUID(first["intent_id"])

        def deliveries():
            return compose("exec", "-T", "postgres", "psql", "-U", "fixture", "-d", "al1s_fixture", "-Atc",
                           "SELECT (targets->>0),status,attempt_count,provider_message_id,last_error_code "
                           f"FROM notification_deliveries WHERE intent_id='{intent}' ORDER BY targets->>0").splitlines()

        expected = ["group:12345678|sent|1|601|", "private:10003|sent|1|602|",
                    "private:10004|dead_letter|1||onebot_receipt_invalid"]
        try:
            wait_for(lambda: deliveries() == expected, timeout=28)
        except AssertionError as error:
            raise AssertionError(f"OneBot deliveries did not settle: {deliveries()}") from error
        events = [json.loads(line) for line in cli("exec", qq, "cat", recorded).splitlines()]
        assert len(events) == 3
        assert sorted((path, payload.get("group_id", payload.get("user_id"))) for path, payload in events) == [
            ("/send_group_msg", 12345678), ("/send_private_msg", 10003), ("/send_private_msg", 10004),
        ]
        assert all(payload["message"] == [{"type": "text", "data": {"text": notice["summary"]}}]
                   for _, payload in events)
    finally:
        try:
            if runtime_started:
                cli("rm", "-f", qq)
        finally:
            compose("down", "--timeout", "12", "--volumes", "--remove-orphans")
