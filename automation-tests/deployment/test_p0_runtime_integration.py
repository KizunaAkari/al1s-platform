"""Run the six P0 services with disposable identities, data, ports, and certificates."""

import base64
from concurrent.futures import ThreadPoolExecutor
import json
import os
import secrets
import socket
import ssl
import subprocess
import tarfile
import time
from datetime import UTC, datetime, timedelta
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import HTTPSHandler, ProxyHandler, Request, build_opener
from uuid import uuid4

import pytest
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = ROOT / "al1s-deployment/compose/compose.runtime.yaml"
REGULAR = {"backend", "postgres", "storage", "mosquitto", "tls-gateway", "ops"}
POSTGRES = "m.daocloud.io/docker.io/library/postgres:17.11-alpine3.24"
MQTT = "m.daocloud.io/docker.io/library/eclipse-mosquitto:2.1.2-alpine"
TOKEN = "local-p0-runtime-component-host-token"


def cli(*arguments, environment=None, timeout=120):
    process = subprocess.run(["docker", *arguments], capture_output=True, text=True,
                             encoding="utf-8", errors="replace", env=environment, timeout=timeout)
    assert process.returncode == 0, f"{arguments[:5]}: {process.stderr[-2500:]}"
    return process.stdout.strip()


def wait_for(check, timeout=50):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.25)
    raise AssertionError("P0 runtime condition did not become true")


def free_port(kind=socket.SOCK_STREAM):
    with socket.socket(socket.AF_INET, kind) as server:
        server.bind(("127.0.0.1", 0))
        return server.getsockname()[1]


def credentials(directory):
    import ipaddress

    now = datetime.now(UTC)
    authority = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "AL1S P0 fixture CA")])
    server = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "component-maintenance")])
    ca_key, tls_key = [rsa.generate_private_key(65537, 2048) for _ in range(2)]

    def cert(subject, public_key):
        return (x509.CertificateBuilder().subject_name(subject).issuer_name(authority)
                .public_key(public_key).serial_number(x509.random_serial_number())
                .not_valid_before(now - timedelta(minutes=5)).not_valid_after(now + timedelta(days=1)))

    ca_ski = x509.SubjectKeyIdentifier.from_public_key(ca_key.public_key())
    ca = (cert(authority, ca_key.public_key())
          .add_extension(x509.BasicConstraints(ca=True, path_length=0), True)
          .add_extension(ca_ski, False)
          .add_extension(x509.KeyUsage(True, False, False, False, False, True, True, None, None), True))
    tls = (cert(server, tls_key.public_key())
           .add_extension(x509.BasicConstraints(ca=False, path_length=None), True)
           .add_extension(x509.AuthorityKeyIdentifier.from_issuer_subject_key_identifier(ca_ski), False)
           .add_extension(x509.KeyUsage(True, False, True, False, False, False, False, None, None), True)
           .add_extension(x509.SubjectAlternativeName([
               x509.DNSName("component-maintenance"), x509.DNSName("tls-gateway"),
               x509.IPAddress(ipaddress.IPv4Address("127.0.0.1")),
           ]), False)
           .add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH]), False))
    for name, builder in (("ca.crt", ca), ("server.crt", tls)):
        (directory / name).write_bytes(builder.sign(ca_key, hashes.SHA256()).public_bytes(serialization.Encoding.PEM))
    (directory / "server.key").write_bytes(tls_key.private_bytes(
        serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption(),
    ))


def isolated_manifest(directory, project, udp, gateway_port):
    environment = {key: value for key, value in os.environ.items() if not key.startswith("AL1S_")}
    for setting in ("APP", "OPS", "MIGRATE", "STORAGE"):
        value = os.environ[f"AL1S_TEST_P0_{setting}_IMAGE"]
        cli("image", "inspect", "--format", "{{.Id}}", value)
    public = f"https://127.0.0.1:{gateway_port}"
    secret = secrets.token_hex(24)
    env = {
        "AL1S_COMPONENT_PLATFORM_IMAGE": os.environ["AL1S_TEST_P0_APP_IMAGE"],
        "AL1S_OPS_IMAGE": os.environ["AL1S_TEST_P0_OPS_IMAGE"],
        "AL1S_PLATFORM_MIGRATE_IMAGE": os.environ["AL1S_TEST_P0_MIGRATE_IMAGE"],
        "AL1S_COMPONENT_S3_IMAGE": os.environ["AL1S_TEST_P0_STORAGE_IMAGE"],
        "AL1S_COMPONENT_POSTGRES_IMAGE": POSTGRES,
        "AL1S_COMPONENT_MQTT_IMAGE": MQTT,
        "AL1S_COMPONENT_ROOT": "/fixture",
        "AL1S_COMPONENT_CONFIG": "/fixture/host.json",
        "AL1S_COMPONENT_DEPLOYMENT_SOURCE": str(directory),
        "AL1S_COMPONENT_PLATFORM_HOSTNAME": "tls-gateway",
        "AL1S_COMPONENT_HOST": json.dumps({"url": "https://component-maintenance:8012", "token": TOKEN,
                                         "ca_file": "/run/al1s/host-manager-ca/ca.crt"}),
        "AL1S_HOST_MANAGER_CA_DIR": str(directory),
        "AL1S_DOCKER_SOCKET_GID": "1",
        "AL1S_STORAGE_S3_DATA_VOLUME": project + "-s3",
        "AL1S_BOT_CONTROL_URL": "http://bot-control:8011",
        "AL1S_BOT_CONTROL_TOKEN": secret,
        "AL1S_POSTGRES_DATABASE": "al1s_fixture",
        "AL1S_POSTGRES_USER": "fixture",
        "AL1S_POSTGRES_PASSWORD": secret,
        "AL1S_ADMIN_PASSWORD": secret,
        "AL1S_FRONTEND_PORT": "8180",
        "AL1S_PLATFORM_PUBLIC_URL": public,
        "AL1S_BROWSER_ORIGINS": public,
        "AL1S_NOTIFICATION_MASTER_KEY": secret,
        "AL1S_OFFLINE_PERMIT_SIGNING_KEY": secret,
        "AL1S_MQTT_SESSION_SIGNING_KEY": secret,
        "AL1S_MQTT_USERNAME": "fixture",
        "AL1S_MQTT_PASSWORD": secret,
        "AL1S_MQTT_PUBLISHER_USERNAME": "fixture-publisher",
        "AL1S_MQTT_PUBLISHER_PASSWORD": secret,
        "AL1S_MQTT_PUBLIC_TLS_ENABLED": "false",
        "AL1S_S3_BUCKET": "al1s-platform",
        "AL1S_S3_ACCESS_KEY": "fixture-access",
        "AL1S_S3_SECRET_KEY": secret,
        "AL1S_S3_PUBLIC_ENDPOINT_URL": public,
    }
    env_file = directory / "fixture.env"
    env_file.write_text("\n".join(f"{key}={value}" for key, value in env.items()) + "\n", encoding="utf-8")
    stack = json.loads(cli("compose", "--env-file", str(env_file), "-f", str(MANIFEST),
                           "--profile", "tools", "config", "--format", "json", environment=environment))
    assert set(stack["services"]) == REGULAR | {"migrate"}
    stack["name"] = project
    for name, volume in stack["volumes"].items():
        volume.clear()
        volume["name"] = f"{project}-{name}"
    for name, network in stack["networks"].items():
        network.clear()
        network["name"] = f"{project}-{name}"
        network["driver"] = "bridge"
    for name, service in stack["services"].items():
        # This fixture never uses an existing container, data volume, TCP/UDP
        # publication, certificate, host path, or Docker socket.
        service["container_name"] = f"{project}-{name}"
        service.pop("build", None)
        service.pop("ports", None)
        service["logging"] = {"driver": "local"}
        service["restart"] = "no"
        for volume in service.get("volumes", []):
            if volume["type"] != "bind":
                assert volume["source"] in stack["volumes"]
                continue
            target = volume["target"]
            if name == "mosquitto" and target.endswith("mosquitto.conf"):
                source = ROOT / "al1s-deployment/compose/mosquitto/config/mosquitto.conf"
            elif name == "tls-gateway" and target.endswith("default.conf"):
                source = ROOT / "al1s-deployment/compose/tls/nginx.conf"
            elif target == "/run/al1s/host-manager-ca":
                source = directory
            elif target.endswith(("ca.crt", "server.crt", "server.key")):
                source = directory / ("ca.crt" if target.endswith("ca.crt") else Path(target).name)
            elif name == "ops" and target in {"/fixture", "/var/run/docker.sock"}:
                continue
            else:
                raise AssertionError(f"unregistered fixture mount: {name} {target}")
            volume["source"] = source.as_posix()
        if name == "ops":
            service["volumes"] = [
                {"type": "bind", "source": directory.as_posix(), "target": "/fixture", "read_only": True}
            ]
            service["environment"]["AL1S_BOT_MAINTENANCE_DIRECTORY"] = "/tmp/p0-ops-state/operations"
            service.pop("group_add", None)
    stack["services"]["backend"]["ports"] = [f"127.0.0.1:{udp}:15144/udp"]
    stack["services"]["tls-gateway"]["ports"] = [f"127.0.0.1:{gateway_port}:8443"]
    output = directory / "compose.json"
    output.write_text(json.dumps(stack), encoding="utf-8")
    (directory / "host.json").write_text(json.dumps({
        "project": project, "container_name_prefix": project + "-", "deployment_root": "/fixture",
        "compose_files": ["/fixture/compose.json"], "env_files": ["/fixture/fixture.env"],
        "selectors_file": "/fixture/images.env", "state_dir": "/tmp/p0-ops-state",
        "certificate_file": "/fixture/server.crt", "private_key_file": "/fixture/server.key",
        "platform": {"url": "https://tls-gateway:8443", "token": TOKEN, "ca_file": "/fixture/ca.crt"},
        "allowed_origin": public,
    }), encoding="utf-8")
    return output, environment, public, secret


@pytest.mark.skipif(os.environ.get("AL1S_TEST_P0_STACK") != "1", reason="requires isolated cached P0 images")
def test_p0_runs_six_services_and_retains_udp_during_cold_start(tmp_path, monkeypatch):
    import boto3
    from botocore.config import Config

    monkeypatch.syspath_prepend(str(ROOT / "backend/al1s-backend"))
    from al1s.components.host.backup import backup_data, checksum, migration_utility_image
    from al1s.components.host.commands import CommandRunner
    from al1s.components.host.compose_driver import ComposeDeployment
    from al1s.components.host.config import HostSettings
    from al1s.components.host.probes import inventory, probe_image

    project = "al1s-p0-gate-" + uuid4().hex[:10]
    gateway_port = free_port()
    udp = free_port(socket.SOCK_DGRAM)
    credentials(tmp_path)
    manifest, environment, public, secret = isolated_manifest(tmp_path, project, udp, gateway_port)
    stack = json.loads(manifest.read_text(encoding="utf-8"))
    stack["services"]["backend"]["environment"]["AL1S_BOT_CONTROL_URL"] = "http://bot-control:8013"
    manifest.write_text(json.dumps(stack), encoding="utf-8")

    def compose(*args, timeout=120):
        return cli("compose", "-p", project, "-f", str(manifest), *args, environment=environment, timeout=timeout)

    opener = build_opener(ProxyHandler({}), HTTPSHandler(
        context=ssl.create_default_context(cafile=str(tmp_path / "ca.crt")),
    ))

    def request(route, headers=None, data=None, method=None, timeout=6):
        try:
            with opener.open(Request(public + route, data=data, headers=headers or {}, method=method), timeout=timeout) as response:
                return response.status, response.headers, response.read(1024 * 1024)
        except HTTPError as error:
            return error.code, error.headers, error.read(4096)
        except URLError as error:
            return 0, {}, str(error.reason).encode()

    def running(name):
        return cli("inspect", "--format", "{{.State.Running}}", f"{project}-{name}") == "true"

    marker = "p0-before-dependencies-" + uuid4().hex
    s3_marker = "p0-waiting-for-s3-" + uuid4().hex
    try:
        compose("up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "50", "postgres")
        compose("--profile", "tools", "run", "--rm", "--no-deps", "--pull", "never", "migrate")
        compose("stop", "postgres")
        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never", "backend")
        assert running("backend")
        assert cli("inspect", "--format", "{{json .Config.Cmd}}", f"{project}-backend") == '["/usr/local/bin/al1s","serve"]'
        app_id = compose("ps", "-q", "backend")
        probe = """
import json
import sys
from time import monotonic, sleep
from urllib.error import HTTPError
from urllib.request import urlopen
root = "http://127.0.0.1:8000/api/v1/system/health/"
s3_only = len(sys.argv) > 1
with urlopen(root + "live", timeout=5) as response:
    assert response.status == 200
deadline = monotonic() + 20
while True:
    try:
        urlopen(root + "ready", timeout=5)
    except HTTPError as error:
        assert error.code == 503
        dependencies = json.load(error)["dependencies"]
    else:
        raise RuntimeError("app was ready while its dependencies were stopped")
    if not s3_only or (dependencies["postgresql"]["status"] == "ready" and
                       dependencies["mqtt"]["status"] == "ready"):
        assert dependencies["s3"]["status"] == "not_ready"
        break
    if monotonic() >= deadline:
        raise AssertionError(dependencies)
    sleep(0.2)
"""

        def probe_cold_start(*args):
            cli("run", "--rm", "--pull", "never", "--network", "container:" + app_id, "--read-only",
                "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--entrypoint", "python",
                os.environ["AL1S_TEST_P0_MIGRATE_IMAGE"], "-c", probe, *args)

        def send_marker(text):
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
                for _ in range(8):
                    stamp = datetime.now(UTC).isoformat()
                    sender.sendto(f"<14>1 {stamp} - al1s/al1s-platform-db - - - {text}".encode(),
                                  ("127.0.0.1", udp))
                    time.sleep(0.1)

        probe_cold_start()
        send_marker(marker)
        assert running("backend")
        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never", "postgres", "mosquitto")
        probe_cold_start("s3-only")
        send_marker(s3_marker)
        assert compose("ps", "-q", "backend") == app_id
        assert running("backend")

        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never", "storage", "tls-gateway", "ops")
        def health(name):
            return cli("inspect", "--format", "{{.State.Health.Status}}", f"{project}-{name}") == "healthy"

        try:
            wait_for(lambda: health("backend") and health("storage") and health("mosquitto") and health("ops"), timeout=60)
        except AssertionError as error:
            states = compose("ps", "-a")
            logs = compose("logs", "--no-color", "--tail", "12", "backend", "mosquitto", "ops", "storage")
            raise AssertionError(f"{states}\n{logs}") from error
        assert set(compose("ps", "--status", "running", "--services").splitlines()) == REGULAR
        compose("exec", "-T", "ops", "python", "-c", """
import os
from urllib.error import HTTPError
from urllib.request import Request, urlopen

token = os.environ['AL1S_BOT_CONTROL_TOKEN']
for alias in ('qq', 'discord'):
    request = Request('http://127.0.0.1:8011/logs/' + alias, headers={'Authorization': 'Bearer ' + token})
    try:
        urlopen(request, timeout=3)
    except HTTPError as error:
        assert error.code == 404, error.code
    else:
        raise AssertionError('packaged ops still serves the removed log route')
""")
        recorded_host = json.loads((tmp_path / "host.json").read_text(encoding="utf-8"))
        recorded_host.update({
            "deployment_root": tmp_path, "compose_files": [manifest], "env_files": [tmp_path / "fixture.env"],
            "selectors_file": tmp_path / "images.env", "state_dir": tmp_path / "ops-state",
        })
        deployment = ComposeDeployment(HostSettings.model_validate(recorded_host), CommandRunner())
        app_image = cli("image", "inspect", "--format", "{{.Id}}", os.environ["AL1S_TEST_P0_APP_IMAGE"])
        platform, = [item for item in inventory(deployment) if item["component"] == "platform"]
        assert platform["status"] == "healthy" and platform["image_id"] == app_image
        assert platform["version"] == probe_image(deployment, "platform", app_image)
        utility_image = migration_utility_image(deployment)
        assert utility_image == cli("image", "inspect", "--format", "{{.Id}}", os.environ["AL1S_TEST_P0_MIGRATE_IMAGE"])
        assert not compose("--profile", "tools", "ps", "-a", "-q", "migrate")

        login_status, login_headers, login_body = request("/api/v1/auth/login", {
            "Content-Type": "application/json", "X-AL1S-CSRF": "1", "Origin": public,
        }, json.dumps({"password": secret}).encode())
        assert login_status == 200, login_body
        cookie = login_headers["Set-Cookie"].split(";", 1)[0]
        auth = {"Cookie": cookie}
        status, headers, body = request("/maintenance/evidence", auth)
        assert status == 200 and headers["Cache-Control"] == "no-store" and b'id="app"' in body
        assert request("/api/v1/not-a-route", auth)[0] == 404
        assert request("/assets/nonexistent-fixture.js", auth)[0] == 404
        assert request("/component-maintenance/status/" + str(uuid4()))[0] == 401
        path = "/api/v1/system/maintenance/logs?source=postgres&level=all"
        status, _, retained = request(path, auth)
        assert status == 200 and marker.encode() in retained and s3_marker.encode() in retained

        s3 = boto3.client("s3", endpoint_url=public, aws_access_key_id="fixture-access",
                          aws_secret_access_key=secret, region_name="us-east-1",
                          verify=str(tmp_path / "ca.crt"),
                          config=Config(s3={"addressing_style": "path"}, proxies={}))
        s3.put_object(Bucket="al1s-platform", Key="p0-proof.bin", Body=b"p0-s3-contents")
        compose("exec", "-T", "backend", "/usr/local/bin/al1s", "s3-init")
        content = s3.generate_presigned_url("get_object", Params={"Bucket": "al1s-platform", "Key": "p0-proof.bin"})
        with opener.open(content, timeout=7) as response:
            assert response.read() == b"p0-s3-contents"

        # Reuse the private ops fixture for one deliberately slow Bot status read.
        # Its delay exceeds the old 25-second app deadline and fits the external grace period.
        compose("exec", "-d", "ops", "python", "-c", """
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
from time import sleep

class Status(BaseHTTPRequestHandler):
    def do_GET(self):
        assert self.path == '/containers/qq'
        assert self.headers['Authorization'] == 'Bearer ' + os.environ['AL1S_BOT_CONTROL_TOKEN']
        Path('/tmp/p0-bot-status-started').touch()
        sleep(30)
        body = json.dumps({'alias':'qq', 'instance_id':'a'*64, 'running':True, 'status':'running',
                           'started_at':'', 'finished_at':'', 'health':'healthy', 'revision':'b'*64}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

with HTTPServer(('0.0.0.0', 8013), Status) as server:
    Path('/tmp/p0-bot-status-ready').touch()
    server.handle_request()
""")

        def slow_status_marker(name):
            return compose("exec", "-T", "ops", "python", "-c",
                           f"from pathlib import Path; print(Path('/tmp/p0-bot-status-{name}').exists())") == "True"

        wait_for(lambda: slow_status_marker("ready"), timeout=10)
        with ThreadPoolExecutor(max_workers=1) as requests:
            pending = requests.submit(request, "/api/v1/bots/containers/qq", auth, timeout=48)
            wait_for(lambda: slow_status_marker("started"), timeout=10)
            compose("stop", "-t", "45", "backend", timeout=55)
            status, _, body = pending.result(timeout=5)
            assert status == 200, (status, body)
            assert json.loads(body)["revision"] == "b" * 64
        assert cli("inspect", "--format", "{{.State.ExitCode}}", f"{project}-backend") == "0"
        compose("stop", "mosquitto")
        archive_directory = tmp_path / "mqtt-backup"
        archive_directory.mkdir()
        archives = backup_data(deployment, "mqtt", archive_directory, utility_image)
        assert json.loads((archive_directory / "backups.json").read_text(encoding="utf-8")) == archives
        broker_configs = []
        for archive_key, expected_checksum in archives.items():
            backup = archive_directory / archive_key
            assert checksum(backup) == expected_checksum
            with tarfile.open(backup, "r:gz") as recorded_archive:
                broker_configs.extend(member for member in recorded_archive.getmembers()
                                      if member.name == "data/dynamic-security.json")
        broker_config, = broker_configs
        assert broker_config.size > 0
        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never", "mosquitto", "backend")
        wait_for(lambda: health("backend"))
        login_status, login_headers, _ = request("/api/v1/auth/login", {
            "Content-Type": "application/json", "X-AL1S-CSRF": "1", "Origin": public,
        }, json.dumps({"password": secret}).encode())
        assert login_status == 200
        status, _, retained = request(path, {"Cookie": login_headers["Set-Cookie"].split(";", 1)[0]})
        assert status == 200 and marker.encode() in retained and s3_marker.encode() in retained

        compose("stop", "-t", "28", "backend")
        compose("exec", "-T", "postgres", "psql", "-U", "fixture", "-d", "al1s_fixture",
                "-v", "ON_ERROR_STOP=1", "-c", "UPDATE alembic_version SET version_num='p0_schema_mismatch'")
        compose("up", "-d", "--no-build", "--no-deps", "--pull", "never", "backend")
        wait_for(lambda: not running("backend"), timeout=20)
        assert cli("inspect", "--format", "{{.State.ExitCode}}", f"{project}-backend") == "1"
        diagnostic = compose("logs", "--no-color", "--tail", "8", "backend")
        assert "database Alembic revision differs from the platform schema" in diagnostic
        assert secret not in diagnostic
    finally:
        # All resource names in this manifest are owned by this fixture.
        compose("down", "--timeout", "12", "--volumes", "--remove-orphans")
