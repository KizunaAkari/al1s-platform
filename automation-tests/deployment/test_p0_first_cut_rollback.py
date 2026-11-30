"""Rehearse both log-writer handoffs on the registered P0 topology in isolation."""

import copy
import json
import math
import os
import socket
import ssl
import statistics
import time
from datetime import UTC, datetime
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import HTTPSHandler, ProxyHandler, Request, build_opener
from uuid import uuid4

import pytest
import yaml

from test_p0_runtime_integration import REGULAR, ROOT, cli, credentials, free_port, isolated_manifest, wait_for

LEGACY = {"backend", "ops", "log-collector"}
LOG_VOLUME = "al1s-retained-logs"
LOGS = "/var/lib/al1s-logs"


def archive_manifest(tmp_path, native, project, udp):
    config = json.loads(native.read_text(encoding="utf-8"))
    services = config["services"]
    images = {}
    for service, key in (("backend", "APP"), ("ops", "OPS"), ("log-collector", "COLLECTOR")):
        tagged = os.environ[f"AL1S_TEST_P0_LEGACY_{key}_IMAGE"]
        images[service] = cli("image", "inspect", "--format", "{{.Id}}", tagged)

    backend = services["backend"]
    backend["image"] = images["backend"]
    backend["command"] = ["supervisord", "-c", "/etc/al1s/supervisord.conf"]
    backend["healthcheck"]["test"] = ["CMD", "python", "/app/healthcheck.py"]
    backend["ports"] = []
    backend["networks"].pop("log-ingest")
    backend["volumes"] = [mount for mount in backend["volumes"] if mount["target"] != LOGS]

    ops = services["ops"]
    ops["image"] = images["ops"]
    # Legacy ops ran the reader as the collector's root via docker exec.
    # This isolated shim allows only that exact read command, with no socket.
    ops["user"] = "0:0"
    ops["environment"]["PATH"] = "/fixture:/usr/local/bin:/usr/bin:/bin"
    ops["volumes"].append({"type": "volume", "source": LOG_VOLUME, "target": LOGS, "read_only": True})
    shim = tmp_path / "docker"
    shim.write_text("""#!/usr/local/bin/python
import os
import sys
from pathlib import Path
argv = sys.argv[1:]
source = Path("/app/al1s/bots/retained_logs.py").read_text(encoding="utf-8")
if (len(argv) != 8 or argv[:4] != ["exec", "al1s-platform-log-collector", "python", "-c"]
    or argv[4] != source or argv[5:7] != ["qq", "bot"] or argv[7] not in {"all", "important"}):
    sys.exit("fixture permits only the legacy QQ log read")
os.execv(sys.executable, [sys.executable, "-c", *argv[4:]])
""", encoding="utf-8", newline="\n")
    shim.chmod(0o755)

    old_logging = ROOT / "al1s-deployment/compose/compose.logging.yaml"
    original = yaml.safe_load(old_logging.read_text(encoding="utf-8"))["services"]["log-collector"]
    collector = copy.deepcopy(original)
    collector["image"] = images["log-collector"]
    collector["container_name"] = f"{project}-log-collector"
    collector["ports"] = [f"127.0.0.1:{udp}:15144/udp"]
    collector["restart"] = "no"
    collector["volumes"] = [
        {"type": "volume", "source": LOG_VOLUME, "target": LOGS},
        {"type": "bind", "source": (ROOT / "al1s-deployment/logging/retained_syslog.py").as_posix(),
         "target": "/opt/al1s/logging/retained_syslog.py", "read_only": True},
    ]
    services["log-collector"] = collector
    output = tmp_path / "pre-cut-compose.json"
    output.write_text(json.dumps(config), encoding="utf-8")
    return output, images, config["volumes"][LOG_VOLUME]["name"]


def publish_marker(port, marker):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
        now = datetime.now(UTC).isoformat()
        packet = f"<14>1 {now} - al1s/al1s-bot-qq - - - {marker}".encode()
        sender.sendto(packet, ("127.0.0.1", port))


SEED_LOGS = """
import base64, hashlib, json
from datetime import UTC, datetime, timedelta
from pathlib import Path
start = (datetime.now(UTC) - timedelta(hours=2)).replace(minute=0, second=0, microsecond=0)
path = Path('/var/lib/al1s-logs') / (start.strftime('%Y%m%d%H') + '.jsonl')
digest = hashlib.sha256()
with path.open('xb') as output:
    for index in range(16384):
        stamp = (start + timedelta(microseconds=index)).isoformat()
        priority = 12 if index % 1024 == 0 else 14
        raw = f'<{priority}>1 {stamp} - al1s/al1s-bot-qq - - - p0-perf-{index:05d} ' + 'x' * 384
        record = {'occurred_at': stamp, 'syslog_b64': base64.b64encode(raw.encode()).decode()}
        line = (json.dumps(record, separators=(',', ':')) + '\\n').encode()
        output.write(line)
        digest.update(line)
print(json.dumps({'name': path.name, 'bytes': path.stat().st_size, 'sha256': digest.hexdigest(), 'rows': 16384}))
"""


OLD_READER_USAGE = """
import contextlib, io, json, resource, runpy, sys, time
sys.argv = ['/app/al1s/bots/retained_logs.py', 'qq', 'bot', sys.argv[1]]
start = time.perf_counter_ns()
with contextlib.redirect_stdout(io.StringIO()) as output:
    runpy.run_path(sys.argv[0], run_name='__main__')
elapsed = time.perf_counter_ns() - start
print(json.dumps({'reader_ms': elapsed / 1e6,
                  'peak_rss_kib': resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
                  'items': len(json.loads(output.getvalue())['items'])}))
"""


@pytest.mark.skipif(os.environ.get("AL1S_TEST_P0_ROLLBACK") != "1", reason="requires cached P0 and pre-cut images")
def test_first_cut_restores_legacy_images_and_single_log_writer(tmp_path):
    import boto3
    from botocore.config import Config

    project = "al1s-p0-rollback-" + uuid4().hex[:10]
    gateway = free_port()
    udp = free_port(socket.SOCK_DGRAM)
    credentials(tmp_path)
    native, environment, public, secret = isolated_manifest(tmp_path, project, udp, gateway)
    archive, old_images, log_volume = archive_manifest(tmp_path, native, project, udp)
    assert log_volume.startswith(project + "-")
    log_path = "/api/v1/bots/containers/qq/logs?source=bot&level=all"
    old_marker, new_marker, restored_marker = [f"rollback-{stage}-{uuid4().hex}" for stage in ("old", "rust", "restored")]

    def compose(file, *args, timeout=120):
        return cli("compose", "-p", project, "-f", str(file), *args, environment=environment, timeout=timeout)

    opener = build_opener(ProxyHandler({}), HTTPSHandler(
        context=ssl.create_default_context(cafile=str(tmp_path / "ca.crt")),
    ))

    def request(route, auth=None, payload=None):
        headers = {"Content-Type": "application/json", "X-AL1S-CSRF": "1", "Origin": public}
        if auth:
            headers["Cookie"] = auth
        data = json.dumps(payload).encode() if payload is not None else None
        try:
            with opener.open(Request(public + route, headers=headers, data=data), timeout=6) as response:
                return response.status, response.headers, response.read(1024 * 1024)
        except (HTTPError, URLError) as error:
            return getattr(error, "code", 0), {}, str(error).encode()

    def login():
        status, headers, response = request("/api/v1/auth/login", payload={"password": secret})
        assert status == 200, (status, response)
        return headers["Set-Cookie"].split(";", 1)[0]

    def verify_marker(auth, *markers):
        status, _, body = request(log_path, auth)
        return status == 200 and all(marker.encode() in body for marker in markers)

    def measure_pages(auth):
        pages = {}
        samples = {}
        for level in ("all", "important"):
            route = log_path.rsplit("=", 1)[0] + "=" + level
            timings = []
            for iteration in range(23):
                start = time.perf_counter_ns()
                status, _, body = request(route, auth)
                elapsed = (time.perf_counter_ns() - start) / 1_000_000
                assert status == 200, (status, body[:240])
                page = json.loads(body)
                del page["observed_at"]
                for row in page["items"]:
                    row["occurred_at"] = datetime.fromisoformat(row["occurred_at"]).isoformat()
                assert page["scan_limited"] is True
                count = len(page["items"])
                assert count == 100 if level == "all" else 1 <= count < 100
                if level in pages:
                    assert page == pages[level]
                else:
                    pages[level] = page
                if iteration >= 3:
                    timings.append(elapsed)
            samples[level] = {"p50_ms": round(statistics.median(timings), 2),
                              "p95_ms": round(sorted(timings)[math.ceil(len(timings) * 0.95) - 1], 2),
                              "requests": len(timings), "items": len(pages[level]["items"])}
        return pages, samples

    def inspect(service):
        return json.loads(cli("inspect", f"{project}-{service}"))[0]

    def services():
        entries = cli("ps", "--filter", f"label=com.docker.compose.project={project}",
                      "--format", '{{.Label "com.docker.compose.service"}}')
        return set(entries.splitlines())

    def log_owner(file, service, uid):
        owner = compose(file, "exec", "-T", service, "stat", "-c", "%u", LOGS)
        assert owner == str(uid)

    def assert_only_writer(service, active):
        mounted = set()
        port_owners = set()
        for name in active:
            row = inspect(name)
            if any(mount.get("Name") == log_volume and mount["RW"] for mount in row["Mounts"]):
                mounted.add(name)
            bindings = row["NetworkSettings"]["Ports"] or {}
            if any(entry["HostPort"] == str(udp) for entry in bindings.get("15144/udp") or []):
                port_owners.add(name)
        assert mounted == port_owners == {service}

    def retire_writers(file, *names):
        compose(file, "stop", "-t", "28", *names)
        assert not services() & set(names)

    def handoff(target):
        assert not services() & LEGACY, "stop app, ops and collector before changing volume ownership"
        cli("run", "--rm", "--pull=never", "--network=none", "--read-only", "--user", "0:0",
            "--cap-drop", "ALL", "--cap-add", "CHOWN", "--cap-add", "DAC_OVERRIDE",
            "--security-opt", "no-new-privileges", "--mount",
            f"type=volume,source={log_volume},target={LOGS}",
            os.environ["AL1S_TEST_P0_MIGRATE_IMAGE"], "python", "-m",
            "al1s.components.host.retained_log_handoff", target)

    def phase_ready(file):
        def healthy_service(name):
            return inspect(name)["State"].get("Health", {}).get("Status") == "healthy"

        def healthy():
            return all(healthy_service(name) for name in ("backend", "ops", "tls-gateway"))
        try:
            wait_for(healthy, timeout=65)
        except AssertionError as error:
            logs = compose(file, "logs", "--no-color", "--tail", "16", "backend", "ops", "tls-gateway")
            readiness = request("/api/v1/system/health/ready")
            raise AssertionError(f"{readiness[0]} {readiness[2]!r}\n{logs}") from error

    def db(sql):
        return compose(native, "exec", "-T", "postgres", "psql", "-U", "fixture", "-d", "al1s_fixture", "-tAc", sql)

    s3 = boto3.client("s3", endpoint_url=public, aws_access_key_id="fixture-access",
                      aws_secret_access_key=secret, region_name="us-east-1",
                      verify=str(tmp_path / "ca.crt"),
                      config=Config(s3={"addressing_style": "path"}, proxies={}))

    try:
        compose(native, "up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "50", "postgres")
        compose(native, "--profile", "tools", "run", "--rm", "--no-deps", "--pull", "never", "migrate")
        revision = db("SELECT version_num FROM alembic_version")
        assert revision
        compose(archive, "up", "-d", "--no-build", "--pull", "never", "storage")
        wait_for(lambda: inspect("storage")["State"].get("Health", {}).get("Status") == "healthy")
        compose(archive, "run", "--rm", "--no-deps", "--pull", "never", "backend",
                "python", "-m", "al1s.infrastructure.s3_bootstrap")
        compose(archive, "up", "-d", "--no-build", "--pull", "never")
        phase_ready(archive)
        assert services() == REGULAR | {"log-collector"}
        assert_only_writer("log-collector", REGULAR | {"log-collector"})
        log_owner(archive, "log-collector", 0)
        old_auth = login()
        publish_marker(udp, old_marker)
        wait_for(lambda: verify_marker(old_auth, old_marker), timeout=12)
        sample = json.loads(compose(archive, "exec", "-T", "log-collector", "python", "-c", SEED_LOGS))
        assert sample["bytes"] > 8 * 1024 * 1024
        old_pages, old_samples = measure_pages(old_auth)
        old_usage = {level: [json.loads(compose(archive, "exec", "-T", "ops", "python", "-c", OLD_READER_USAGE, level))
                             for _ in range(3)] for level in ("all", "important")}
        old_version = compose(archive, "exec", "-T", "backend", "python", "-c",
            "from al1s.app.config import Settings; print(Settings.model_fields['service_version'].default)")

        retire_writers(archive, "backend", "ops", "log-collector")
        handoff("rust")
        compose(native, "up", "-d", "--no-build", "--no-deps", "--pull", "never", "backend", "ops")
        phase_ready(native)
        assert services() == REGULAR
        assert_only_writer("backend", REGULAR)
        log_owner(native, "backend", 10001)
        native_auth = login()
        assert compose(native, "exec", "-T", "backend", "sha256sum", f'{LOGS}/{sample["name"]}').split()[0] == sample["sha256"]
        memory_before = compose(native, "exec", "-T", "backend", "sh", "-c", "grep -E '^Vm(RSS|HWM):' /proc/1/status")
        native_pages, native_samples = measure_pages(native_auth)
        memory_after = compose(native, "exec", "-T", "backend", "sh", "-c", "grep -E '^Vm(RSS|HWM):' /proc/1/status")
        assert native_pages == old_pages
        print("P0 retained log comparison " + json.dumps({"sample": sample, "python_http": old_samples,
              "rust_http": native_samples, "python_reader": old_usage,
              "rust_pid1_before": memory_before.splitlines(), "rust_pid1_after": memory_after.splitlines()}))
        publish_marker(udp, new_marker)
        wait_for(lambda: verify_marker(native_auth, old_marker, new_marker), timeout=12)
        probe = compose(native, "exec", "-T", "backend", "/usr/local/bin/al1s", "version", "platform")
        assert json.loads(probe)["component"] == "platform"
        s3.put_object(Bucket="al1s-platform", Key="p0-rollback-proof", Body=b"written during Rust phase")

        retire_writers(native, "backend", "ops")
        handoff("collector")
        compose(archive, "up", "-d", "--no-build", "--no-deps", "--pull", "never",
                "backend", "ops", "log-collector")
        phase_ready(archive)
        assert services() == REGULAR | {"log-collector"}
        for service, image in old_images.items():
            assert inspect(service)["Image"] == image
        assert_only_writer("log-collector", REGULAR | {"log-collector"})
        log_owner(archive, "log-collector", 0)
        restore_auth = login()
        publish_marker(udp, restored_marker)
        wait_for(lambda: verify_marker(restore_auth, old_marker, new_marker, restored_marker), timeout=12)
        assert request("/maintenance/rollback", restore_auth)[0] == 200
        assert request("/api/v1/system/info", restore_auth)[0] == 200
        assert request("/component-maintenance/status/" + str(uuid4()))[0] == 401
        assert compose(archive, "exec", "-T", "backend", "python", "-c",
            "from al1s.app.config import Settings; print(Settings.model_fields['service_version'].default)") == old_version
        assert db("SELECT version_num FROM alembic_version") == revision
        with s3.get_object(Bucket="al1s-platform", Key="p0-rollback-proof")["Body"] as body:
            assert body.read() == b"written during Rust phase"
    finally:
        compose(archive, "down", "--timeout", "12", "--volumes", "--remove-orphans")
