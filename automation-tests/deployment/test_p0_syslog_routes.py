"""Verify the UDP publication and the container alias using a disposable Rust app."""

import json
import os
import socket
import threading
import time
from datetime import UTC, datetime
from uuid import uuid4

import pytest

from test_p0_runtime_integration import cli, free_port, wait_for

LOGS = "/var/lib/al1s-logs"


def packet(marker):
    stamp = datetime.now(UTC).isoformat()
    return f"<14>1 {stamp} - al1s/al1s-platform-db - - - {marker}".encode()


@pytest.mark.skipif(os.environ.get("AL1S_TEST_P0_STACK") != "1", reason="requires cached P0 images and Docker UDP")
def test_engine_syslog_and_network_alias_deliver_to_the_same_writer():
    application = os.environ["AL1S_TEST_P0_APP_IMAGE"]
    utility = os.environ["AL1S_TEST_P0_MIGRATE_IMAGE"]
    suffix = "al1s-p0-udp-" + uuid4().hex[:10]
    container, network, volume = [suffix + role for role in ("-app", "-network", "-logs")]
    port = free_port(socket.SOCK_DGRAM)
    marker_alias, marker_driver = [suffix + role for role in ("-alias", "-driver")]
    sent = {}
    sending = threading.Event()
    sender = None

    def driver(marker):
        cli("run", "--rm", "--pull=never", "--network=none", "--read-only", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges", "--log-driver", "syslog",
            "--log-opt", f"syslog-address=udp://host.docker.internal:{port}",
            "--log-opt", "syslog-format=rfc5424micro", "--log-opt", "tag=al1s/al1s-platform-db",
            "--log-opt", "cache-disabled=true", "--entrypoint", "/bin/sh", utility,
            "-c", 'printf "%s\\n" "$1"', "fixture", marker)

    def emit():
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            while not sending.is_set():
                index = len(sent)
                sock.sendto(packet(f"{suffix}-restart-{index}"), ("127.0.0.1", port))
                sent[index] = time.monotonic()
                sending.wait(0.04)

    def read_records():
        script = """
import base64,json
from pathlib import Path
rows=[]
for file in Path("/var/lib/al1s-logs").glob("*.jsonl"):
    for line in file.read_bytes().splitlines():
        rows.append(base64.b64decode(json.loads(line)["syslog_b64"]).decode(errors="replace"))
print(json.dumps(rows))
"""
        return json.loads(cli("run", "--rm", "--pull=never", "--network=none", "--read-only",
             "--user", "10001", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
             "--mount", f"type=volume,source={volume},target={LOGS},readonly",
             "--entrypoint", "python", utility, "-c", script))

    cli("network", "create", "--driver", "bridge", network)
    cli("volume", "create", volume)
    try:
        cli("run", "-d", "--name", container, "--pull=never", "--network", network,
            "--network-alias", "log-collector", "--read-only", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges", "--publish", f"127.0.0.1:{port}:15144/udp",
            "--env", "AL1S_DATABASE_URL=postgresql://fixture@127.0.0.1:1/fixture",
            "--env", "AL1S_MQTT_HOST=127.0.0.1", "--env", "AL1S_MQTT_PORT=1",
            "--mount", f"type=volume,source={volume},target={LOGS}", application)
        wait_for(lambda: any("platform_starting" in line for line in read_records()), timeout=12)
        cli("run", "--rm", "--pull=never", "--network", network, "--read-only", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges", "--entrypoint", "python", utility, "-c",
            'import socket,sys; socket.socket(socket.AF_INET,socket.SOCK_DGRAM).sendto(sys.argv[1].encode(),("log-collector",15144))',
            packet(marker_alias).decode())
        driver(marker_driver)
        wait_for(lambda: any(marker_alias in line for line in read_records()), timeout=12)
        wait_for(lambda: any(marker_driver in line for line in read_records()), timeout=12)

        sender = threading.Thread(target=emit)
        sender.start()
        time.sleep(0.22)
        cli("restart", "--time", "28", container, timeout=55)
        time.sleep(0.40)
        sending.set()
        sender.join(timeout=2)
        assert not sender.is_alive()
        cli("stop", "--time", "28", container, timeout=50)
        prefix = suffix + "-restart-"
        captured = {
            int(line.split(prefix, 1)[1]) for line in read_records() if prefix in line
        }
        assert captured and min(captured) < 4 and max(captured) >= max(sent) - 3
        gaps = [sent[b] - sent[a] for a, b in zip(sorted(captured), sorted(captured)[1:])]
        print(f"restart UDP sent={len(sent)} retained={len(captured)} max_receive_gap={max(gaps, default=0):.3f}s")
    finally:
        sending.set()
        if sender is not None:
            sender.join(timeout=2)
        if cli("ps", "-aq", "--filter", "name=^/" + container + "$"):
            cli("rm", "-f", container)
        cli("network", "rm", network)
        cli("volume", "rm", volume)
