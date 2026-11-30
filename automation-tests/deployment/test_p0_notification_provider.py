"""Exercise the delivery queue and SMTP transport with a private fixture mailbox."""

import json
import os
import ssl
from urllib.error import HTTPError
from urllib.request import HTTPSHandler, ProxyHandler, Request, build_opener
from uuid import UUID, uuid4

import pytest

from test_p0_runtime_integration import REGULAR, cli, credentials, free_port, isolated_manifest, wait_for

SMTP_FIXTURE = r"""
import base64
import json
import os
import socketserver
from pathlib import Path

receipt = Path("/tmp/received.jsonl")
password = os.environ["FIXTURE_SMTP_PASSWORD"].encode()

class Handler(socketserver.StreamRequestHandler):
    def reply(self, text):
        self.wfile.write(text + b"\r\n")
        self.wfile.flush()

    def handle(self):
        self.connection.settimeout(10)
        self.reply(b"220 fixture ESMTP")
        authenticated = False
        sender = None
        recipients = []
        while (line := self.rfile.readline(8192)):
            command = line.rstrip(b"\r\n")
            if command.upper().startswith(b"EHLO "):
                self.reply(b"250-fixture")
                self.reply(b"250 AUTH PLAIN")
            elif command.upper().startswith(b"AUTH PLAIN"):
                parts = command.split()
                if len(parts) == 2:
                    self.reply(b"334 ")
                    parts.append(self.rfile.readline(8192).strip())
                authenticated = base64.b64decode(parts[2], validate=True).split(b"\0")[-2:] == [
                    b"fixture-sender", password,
                ]
                self.reply(b"235 2.7.0 authenticated" if authenticated else b"535 5.7.8 authentication failed")
            elif command.upper().startswith(b"MAIL FROM:") and authenticated:
                sender = command.decode()
                self.reply(b"250 sender accepted")
            elif command.upper().startswith(b"RCPT TO:") and authenticated:
                recipients.append(command.decode())
                self.reply(b"250 recipient accepted")
            elif command.upper() == b"DATA" and authenticated:
                self.reply(b"354 end with a single dot")
                parts = []
                while (row := self.rfile.readline(8192)) not in (b".\r\n", b""):
                    parts.append(row)
                assert row == b".\r\n"
                with receipt.open("a", encoding="utf-8") as output:
                    output.write(json.dumps({"sender": sender, "targets": recipients,
                                             "body": b"".join(parts).decode()}) + "\n")
                self.reply(b"250 message accepted")
            elif command.upper() == b"QUIT":
                self.reply(b"221 goodbye")
                return
            else:
                self.reply(b"503 unexpected command")

with socketserver.TCPServer(("0.0.0.0", 2525), Handler) as server:
    print("SMTP fixture ready", flush=True)
    server.serve_forever()
"""


@pytest.mark.skipif(os.environ.get("AL1S_TEST_P0_STACK") != "1", reason="requires isolated cached P0 images")
def test_smtp_test_notification_delivers_only_once_through_the_native_worker(tmp_path, monkeypatch):
    project = "al1s-p0-smtp-" + uuid4().hex[:10]
    gateway = free_port()
    credentials(tmp_path)
    manifest, environment, public, secret = isolated_manifest(tmp_path, project, free_port(), gateway)
    state = json.loads(manifest.read_text(encoding="utf-8"))
    state["services"]["backend"].pop("ports", None)
    manifest.write_text(json.dumps(state), encoding="utf-8")
    smtp = f"{project}-provider"
    monkeypatch.setenv("FIXTURE_SMTP_PASSWORD", secret)

    def compose(*args):
        return cli("compose", "-p", project, "-f", str(manifest), *args, environment=environment)

    def healthy():
        return all(cli("inspect", "--format", "{{.State.Health.Status}}", f"{project}-{name}") == "healthy"
                   for name in REGULAR)

    opener = build_opener(ProxyHandler({}), HTTPSHandler(
        context=ssl.create_default_context(cafile=str(tmp_path / "ca.crt")),
    ))

    def submit(route, status, data, headers):
        request = Request(public + route, data=json.dumps(data).encode(), headers=headers)
        try:
            with opener.open(request, timeout=12) as response:
                assert response.status == status
                return json.loads(response.read(1024 * 1024)), response.headers
        except HTTPError as error:
            raise AssertionError((route, error.code, error.read(2048))) from error

    provider_started = False
    try:
        compose("up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "50", "postgres")
        compose("--profile", "tools", "run", "--rm", "--no-deps", "--pull", "never", "migrate")
        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never")
        wait_for(healthy, timeout=85)

        cli("run", "-d", "--rm", "--name", smtp, "--pull=never", "--read-only", "--tmpfs", "/tmp",
            "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--network", state["networks"]["control"]["name"], "--network-alias", "fixture-smtp",
            "--env", "FIXTURE_SMTP_PASSWORD", "--entrypoint", "python",
            os.environ["AL1S_TEST_P0_MIGRATE_IMAGE"], "-u", "-c", SMTP_FIXTURE)
        provider_started = True
        wait_for(lambda: "SMTP fixture ready" in cli("logs", smtp), timeout=12)

        csrf = {"Content-Type": "application/json", "Origin": public, "X-AL1S-CSRF": "1"}
        _, headers = submit("/api/v1/auth/login", 200, {"password": secret}, csrf)
        admin = {**csrf, "Cookie": headers["Set-Cookie"].split(";", 1)[0]}
        channel, _ = submit("/api/v1/notifications/channels", 201, {
            "kind": "smtp", "name": "isolated P0 mailbox",
            "settings": {
                "host": "fixture-smtp", "port": 2525, "security": "plain",
                "from_address": "sender@example.test", "username": "fixture-sender", "timeout_seconds": 5,
            },
            "secret": secret,
        }, {**admin, "Idempotency-Key": str(uuid4())})
        assert channel["secret_configured"] is True and secret not in json.dumps(channel)
        command = {
            "channel_id": channel["channel_id"], "targets": ["receiver@example.test"],
            "summary": "P0 isolated native SMTP provider",
        }
        retry = {**admin, "Idempotency-Key": str(uuid4())}
        first, _ = submit("/api/v1/notifications/tests", 202, command, retry)
        second, _ = submit("/api/v1/notifications/tests", 202, command, retry)
        assert second["delivery_id"] == first["delivery_id"] and second["replayed"] is True
        identity = UUID(first["delivery_id"])

        def delivery():
            return compose("exec", "-T", "postgres", "psql", "-U", "fixture", "-d", "al1s_fixture",
                           "-tAc", f"SELECT status||'|'||attempt_count||'|'||COALESCE(last_error_code,'') "
                           f"FROM notification_deliveries WHERE id='{identity}'")

        try:
            wait_for(lambda: delivery() == "sent|1|", timeout=24)
        except AssertionError as error:
            raise AssertionError(f"isolated delivery did not settle: {delivery()}") from error
        receipts = cli("exec", smtp, "cat", "/tmp/received.jsonl").splitlines()
        record, = [json.loads(line) for line in receipts]
        assert record["sender"] == "MAIL FROM:<sender@example.test>"
        assert record["targets"] == ["RCPT TO:<receiver@example.test>"]
        assert command["summary"] in record["body"]
    finally:
        if provider_started:
            cli("rm", "-f", smtp)
        compose("down", "--timeout", "12", "--volumes", "--remove-orphans")
