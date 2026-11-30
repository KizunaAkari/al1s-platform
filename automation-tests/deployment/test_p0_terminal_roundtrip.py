"""Drive the terminal delivery contract through real TLS, MQTT, S3 and PostgreSQL."""

import hashlib
import io
import json
import os
import queue
import socket
import ssl
import threading
from datetime import UTC, datetime
from urllib.error import HTTPError, URLError
from urllib.request import HTTPSHandler, ProxyHandler, Request, build_opener
from uuid import uuid4

import pytest
from PIL import Image

from test_p0_runtime_integration import REGULAR, cli, credentials, free_port, isolated_manifest, wait_for


@pytest.mark.skipif(os.environ.get("AL1S_TEST_P0_STACK") != "1", reason="requires isolated cached P0 images")
def test_linux_terminal_protocol_through_nginx_and_mosquitto(tmp_path, monkeypatch):
    from paho.mqtt.client import CallbackAPIVersion, Client, MQTTv311

    project = "al1s-p0-terminal-" + uuid4().hex[:10]
    credentials(tmp_path)
    gateway = free_port()
    broker = free_port()
    manifest, environment, public, secret = isolated_manifest(tmp_path, project, free_port(), gateway)
    config = json.loads(manifest.read_text(encoding="utf-8"))
    services = config["services"]
    services["backend"].pop("ports", None)
    services["backend"]["environment"].update({
        "AL1S_MQTT_PUBLIC_HOST": "127.0.0.1",
        "AL1S_MQTT_PUBLIC_PORT": str(broker),
        "AL1S_MQTT_PUBLIC_TLS_ENABLED": "false",
    })
    services["mosquitto"]["ports"] = [f"127.0.0.1:{broker}:1883"]
    manifest.write_text(json.dumps(config), encoding="utf-8")

    def compose(*args, timeout=120):
        return cli("compose", "-p", project, "-f", str(manifest), *args, environment=environment, timeout=timeout)

    tls = ssl.create_default_context(cafile=str(tmp_path / "ca.crt"))
    opener = build_opener(ProxyHandler({}), HTTPSHandler(context=tls))

    def request(route, expect, *, method=None, payload=None, headers=None):
        values = {"Content-Type": "application/json"}
        values.update(headers or {})
        if isinstance(payload, dict):
            payload = json.dumps(payload).encode()
        try:
            with opener.open(Request(public + route, data=payload, headers=values, method=method), timeout=12) as response:
                status, incoming, content = response.status, response.headers, response.read(1024 * 1024)
        except HTTPError as error:
            status, incoming, content = error.code, error.headers, error.read(4096)
        except URLError as error:
            raise AssertionError(f"fixture request failed for {route}: {error.reason}") from error
        assert status == expect, (route, status, content[:2048])
        return content, incoming

    def json_request(route, status, **kwargs):
        return json.loads(request(route, status, **kwargs)[0])

    def health(name):
        return cli("inspect", "--format", "{{.State.Health.Status}}", f"{project}-{name}") == "healthy"

    subscriber = None
    try:
        compose("up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "50", "postgres")
        compose("--profile", "tools", "run", "--rm", "--no-deps", "--pull", "never", "migrate")
        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never")
        wait_for(lambda: all(health(name) for name in REGULAR), timeout=90)

        _, cookies = request("/api/v1/auth/login", 200, payload={"password": secret},
                             headers={"Origin": public, "X-AL1S-CSRF": "1"})
        admin = {"Cookie": cookies["Set-Cookie"].split(";", 1)[0], "Origin": public, "X-AL1S-CSRF": "1"}
        grant = json_request("/api/v1/terminals/registration-grants", 201, headers=admin,
                             payload={"allowed_terminal_type": "linux", "ttl_seconds": 900})
        terminal = json_request("/api/v1/terminals/register", 201, payload={
            "registration_code": grant["registration_code"],
            "installation_id": str(uuid4()),
            "terminal_type": "linux",
            "display_name": "isolated Linux protocol fixture",
            "agent_version": "0.1.0",
        })
        identity = terminal["terminal"]["terminal_id"]
        terminal_auth = {"Authorization": "Bearer " + terminal["credential"]}

        def denied_upgrade(extra):
            values = {
                "Host": f"127.0.0.1:{gateway}", "Upgrade": "websocket", "Connection": "Upgrade",
                "Sec-WebSocket-Version": "13", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==",
                **extra,
            }
            fields = "".join(f"{key}: {value}\r\n" for key, value in values.items())
            try:
                with socket.create_connection(("127.0.0.1", gateway), timeout=7) as raw:
                    with tls.wrap_socket(raw, server_hostname="127.0.0.1") as peer:
                        peer.sendall(("GET /api/v1/terminal/reachability HTTP/1.1\r\n" + fields + "\r\n").encode())
                        with peer.makefile("rb") as response:
                            line = response.readline(512)
                assert line.startswith(b"HTTP/1.1 403 "), line
            except TimeoutError as error:
                logs = compose("logs", "--no-color", "--tail", "10", "backend", "tls-gateway")
                raise AssertionError(f"denied upgrade did not return a status\n{logs}") from error

        denied_upgrade({})
        denied_upgrade({"Origin": public, **terminal_auth})
        monkeypatch.setenv("FIXTURE_TERMINAL_AUTHORIZATION", terminal_auth["Authorization"])
        probe = """
import asyncio, os, ssl
from websockets.asyncio.client import connect
from websockets.exceptions import ConnectionClosed

async def check():
    tls = ssl.create_default_context(cafile="/tmp/api-ca.crt")
    async with connect("wss://tls-gateway:8443/api/v1/terminal/reachability", ssl=tls, proxy=None,
                       additional_headers={"Authorization": os.environ["FIXTURE_TERMINAL_AUTHORIZATION"]},
                       open_timeout=8) as ws:
        assert await asyncio.wait_for(ws.recv(), timeout=6) == "al1s-reachability-v1"
        await ws.send("fixture tries to write a receive-only channel")
        try:
            await asyncio.wait_for(ws.recv(), timeout=6)
        except ConnectionClosed as closed:
            assert closed.rcvd is not None and closed.rcvd.code == 1008
        else:
            raise AssertionError("unexpected frame on a closed receive-only channel")

asyncio.run(check())
"""
        cli("run", "--rm", "--pull=never", "--network", config["networks"]["control"]["name"],
            "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--env", "FIXTURE_TERMINAL_AUTHORIZATION", "--entrypoint", "python",
            "--mount", f"type=bind,source={tmp_path / 'ca.crt'},target=/tmp/api-ca.crt,readonly",
            os.environ["AL1S_TEST_P0_MIGRATE_IMAGE"], "-c", probe)

        json_request(f"/api/v1/terminals/{identity}/capability-profiles", 201, headers=terminal_auth, payload={
            "revision": 1, "schema_version": 1, "protocol_version": 1,
            "agent_version": "0.1.0", "os_name": "linux", "os_version": "fixture",
            "architecture": "x86_64", "cpu_cores": 4, "memory_bytes": 4 * 1024**3,
            "storage_available_bytes": 8 * 1024**3,
            "provider_keys": ["lineup-recognition-v1"],
        })
        current = json_request("/api/v1/terminal/identity", 200, headers=terminal_auth)
        assert current["terminal_id"] == identity
        json_request(f"/api/v1/terminals/{identity}/heartbeat", 200, headers=terminal_auth, payload={
            "expected_version": current["row_version"], "agent_version": "0.1.0",
            "service_status": "online", "acceptance_status": "accepting",
        })

        session = json_request("/api/v1/terminal/mqtt-sessions", 200, method="POST", headers=terminal_auth)
        assert session["broker_host"] == "127.0.0.1" and session["broker_port"] == broker
        assert session["tls_enabled"] is False
        assert session["topic"] == f"al1s/v1/terminals/{identity}/hints"
        notifications = queue.Queue()
        ready = threading.Event()
        acknowledgements = []
        subscriber = Client(CallbackAPIVersion.VERSION2, client_id=session["client_id"], protocol=MQTTv311)
        subscriber.username_pw_set(session["username"], session["password"])

        def on_connect(client, userdata, flags, reason_code, properties):
            if reason_code.is_failure:
                acknowledgements.append(str(reason_code))
                ready.set()
                return
            client.subscribe(session["topic"], qos=session["qos"])

        def on_subscribe(client, userdata, mid, reason_codes, properties):
            acknowledgements.extend(code.is_failure for code in reason_codes)
            ready.set()

        def on_message(client, userdata, message):
            value = json.loads(message.payload)
            if value["event_type"] == "task_package.available.v1":
                notifications.put(value)

        subscriber.on_connect = on_connect
        subscriber.on_subscribe = on_subscribe
        subscriber.on_message = on_message
        subscriber.connect(session["broker_host"], broker, keepalive=20)
        subscriber.loop_start()
        assert ready.wait(10) and acknowledgements == [False], acknowledgements

        png = io.BytesIO()
        Image.new("RGB", (32, 16), color=(10, 30, 90)).save(png, "PNG")
        record = json_request("/api/v1/lineup/records?name=p0-terminal-fixture", 201,
                              headers={**admin, "Content-Type": "image/png"}, payload=png.getvalue())
        task = json_request("/api/v1/tasks", 201, headers=admin, payload={
            "idempotency_key": str(uuid4()), "name": "terminal roundtrip",
            "task_type": "single", "source_module": "lineup", "logical_content_id": record["id"],
            "requested_terminal_id": identity, "timeout_seconds": 120, "max_retries": 0,
        })
        try:
            notice = notifications.get(timeout=28)
        except queue.Empty as error:
            state = compose("exec", "-T", "postgres", "psql", "-U", "fixture", "-d", "al1s_fixture", "-tAc",
                            "SELECT event_type,status,coalesce(last_error_type,'') FROM outbox_events ORDER BY created_at")
            raise AssertionError(f"no task hint received; fixture outbox: {state}") from error
        message = notice["payload"]
        assert message["terminal_id"] == identity
        commands = json_request("/api/v1/terminal/commands", 200, headers=terminal_auth)["items"]
        command = next(row for row in commands if row["command_id"] == message["command_id"])
        package_id, attempt = command["package_id"], command["attempt_id"]
        assert (package_id, attempt) == (message["package_id"], message["attempt_id"])
        package = json_request(f"/api/v1/terminal/task-packages/{package_id}", 200, headers=terminal_auth)
        assert hashlib.sha256(package["canonical_body"].encode()).hexdigest() == package["package_hash"]
        resource, = package["body"]["resources"]
        assert resource["resource_key"] == "input.png" and resource["media_type"] == "image/png"
        blob, meta = request(f"/api/v1/terminal/blobs/{resource['blob_id']}", 206, headers={
            **terminal_auth, "Range": f"bytes=0-{resource['size'] - 1}",
        })
        assert hashlib.sha256(blob).hexdigest() == meta["X-Content-Sha256"] == resource["sha256"]

        stamp = datetime.now(UTC).isoformat()
        receipt = json_request(f"/api/v1/terminal/task-packages/{package_id}/receipt", 200,
                               headers=terminal_auth, payload={
                                   "protocol_version": 1, "report_id": str(uuid4()),
                                   "command_id": command["command_id"], "attempt_id": attempt,
                                   "disposition": "accepted", "occurred_at": stamp,
                               })
        permit = receipt["offline_start_permit"]
        start = json_request(f"/api/v1/terminal/attempts/{attempt}/start", 200,
                             headers=terminal_auth, payload={
                                 "protocol_version": 1, "report_id": str(uuid4()), "package_id": package_id,
                                 "offline_permit_id": permit["permit_id"], "offline_permit_token": permit["token"],
                                 "occurred_at": stamp,
                             })
        assert start["execution_status"] == "running"
        result = {
            "protocol_version": 1, "report_id": str(uuid4()), "package_id": package_id,
            "lease_id": start["lease_id"], "lease_version": start["lease_version"],
            "result": "success", "occurred_at": stamp,
        }
        route = f"/api/v1/terminal/attempts/{attempt}/result"
        first = json_request(route, 200, headers=terminal_auth, payload=result)
        assert first["execution_status"] == "ended" and first["disposition"] == "accepted"
        assert json_request(route, 200, headers=terminal_auth, payload=result) == first
        settled = json_request(f"/api/v1/tasks/{task['task_id']}", 200, headers=admin)
        assert settled["lifecycle_status"] == "completed"
    finally:
        if subscriber is not None:
            subscriber.disconnect()
            subscriber.loop_stop()
        compose("down", "--timeout", "12", "--volumes", "--remove-orphans")
