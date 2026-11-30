import configparser
import json
import re
import signal
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

import pytest
import yaml


def test_headed_image_and_supervisor_preserve_container_boundary():
    root = Path.cwd() / "bots"
    recipe = (root / "Dockerfile.qq-headed").read_text()
    supervisor = (root / "qq-headed-supervisord.conf").read_text()
    assert "apk" not in recipe
    assert "PROTOCOL_MODE=pmhq" in recipe
    assert "qq_headed.startup" in recipe
    assert "config['webui']['host']=''" in recipe
    for name in ("xvfb", "pmhq", "llbot", "meme-backend"):
        assert f"[program:{name}]" in supervisor
    assert "-nolisten tcp" in supervisor
    assert "PROTOCOL_MODE: ${AL1S_QQ_PROTOCOL_MODE:-direct}" in (root / "compose.yaml").read_text()


def test_qq_image_search_browser_and_assets_are_in_release_builds():
    deployment = Path.cwd()
    workspace = deployment.parent
    for name in ("Dockerfile.qq-headed", "Dockerfile.qq-unified"):
        recipe = (deployment / "bots" / name).read_text()
        assert "chrome-headless-shell-linux64.zip" in recipe
        assert "--checksum=sha256:f90329720fb61e5a76da9b6b509b6ad12a484c9c5df0359403e935177c6d153a" in recipe
        assert "from=image-search-browser-archive" in recipe
        assert "command -v setpriv" in recipe
    package = (workspace / "backend/al1s-backend/pyproject.toml").read_text()
    assert '"al1s.bot_image_search" = ["vendor/*.mjs", "vendor/LICENSE"]' in package


def test_headed_shutdown_waits_for_qq_before_stopping_bus(monkeypatch):
    monkeypatch.setattr(signal, "SIGKILL", 9, raising=False)
    monkeypatch.syspath_prepend(str(Path.cwd().parent / "backend/al1s-backend"))
    from al1s.bots.qq_headed import pmhq_process

    events = []
    clock = [0.0]
    members = {41: 19, 42: 41}

    def snapshot(_group):
        return dict(members)

    def kill(pid, sig):
        events.append(("process", pid, sig))
        if pid == 41 and sig == signal.SIGTERM:
            members.clear()

    def sleep(duration):
        clock[0] += duration

    monkeypatch.setattr(pmhq_process, "_qq_processes", snapshot, raising=False)
    monkeypatch.setattr(pmhq_process.os, "getpgid", lambda _pid: 17, raising=False)
    monkeypatch.setattr(pmhq_process.os, "kill", kill)
    monkeypatch.setattr(pmhq_process.os, "killpg", lambda group, sig: events.append(("group", group, sig)), raising=False)
    monkeypatch.setattr(pmhq_process.time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(pmhq_process.time, "sleep", sleep)
    pmhq_process.stop_group(17)
    assert events[0] == ("process", 41, signal.SIGTERM)
    assert ("process", 42, signal.SIGTERM) not in events
    assert events.index(("process", 41, signal.SIGTERM)) < events.index(("group", 17, signal.SIGTERM))


def test_headed_shutdown_bounds_stuck_qq_before_stopping_bus(monkeypatch):
    monkeypatch.setattr(signal, "SIGKILL", 9, raising=False)
    monkeypatch.syspath_prepend(str(Path.cwd().parent / "backend/al1s-backend"))
    from al1s.bots.qq_headed import pmhq_process

    events = []
    clock = [0.0]
    members = {41: 19, 42: 41}

    def kill(pid, sig):
        events.append(("process", pid, sig))
        if sig == signal.SIGKILL:
            members.pop(pid, None)

    def sleep(duration):
        clock[0] += duration

    monkeypatch.setattr(pmhq_process, "_qq_processes", lambda _group: dict(members), raising=False)
    monkeypatch.setattr(pmhq_process.os, "getpgid", lambda _pid: 17, raising=False)
    monkeypatch.setattr(pmhq_process.os, "kill", kill)
    monkeypatch.setattr(pmhq_process.os, "killpg", lambda group, sig: events.append(("group", group, sig)), raising=False)
    monkeypatch.setattr(pmhq_process.time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(pmhq_process.time, "sleep", sleep)
    pmhq_process.stop_group(17)
    bus_stop = events.index(("group", 17, signal.SIGTERM))
    assert events.index(("process", 41, signal.SIGKILL)) < bus_stop
    assert events.index(("process", 42, signal.SIGKILL)) < bus_stop
    assert clock[0] <= 15


def test_headed_display_order_and_keysym_override(monkeypatch, tmp_path):
    monkeypatch.syspath_prepend(str(Path.cwd().parent / "backend/al1s-backend"))
    from al1s.bots.qq_headed import startup

    supervisor = configparser.ConfigParser(interpolation=None)
    supervisor.read(Path.cwd() / "bots/qq-headed-supervisord.conf")
    assert supervisor.getint("program:xvfb", "priority") < supervisor.getint("program:pmhq", "priority")
    assert not supervisor.has_section("program:dbus-system")
    monkeypatch.setenv("XKEYSYMDB", "user-specified")
    startup.prepare_keysym_compat(tmp_path / "runtime")
    assert not (tmp_path / "runtime").exists()
    monkeypatch.delenv("XKEYSYMDB")
    startup.prepare_keysym_compat(tmp_path / "runtime")
    content = Path(startup.os.environ["XKEYSYMDB"]).read_text()
    assert "XF86CameraAccessEnable: 1008124b" in content
    assert "XF86NavInfo: 10081288" in content


def test_qq_management_stop_allows_time_for_graceful_shutdown(monkeypatch):
    monkeypatch.syspath_prepend(str(Path.cwd().parent / "backend/al1s-backend"))
    from al1s.bots.container_control import (
        ContainerCommand,
        ContainerState,
        DockerControl,
    )

    revision = "a" * 64
    for alias, seconds in (("qq", 160), ("discord", 10)):
        control = DockerControl({alias: "al1s-bot-" + alias}, "/not-used")
        base = {"alias": alias, "instance_id": "b" * 64, "status": "running", "started_at": "1",
                "finished_at": "", "health": "healthy", "revision": revision}
        before = ContainerState(**base, running=True)
        after = ContainerState(**base, running=False)
        states = iter((before, after))
        calls = []
        monkeypatch.setattr(control, "state", lambda _alias, current=states: next(current))
        monkeypatch.setattr(control, "_request", lambda _method, _target, suffix, current=calls, **_kwargs: current.append(suffix))
        control.command(alias, ContainerCommand(action="stop", revision=revision))
        assert calls == [f"stop?t={seconds}"]


@pytest.mark.parametrize("seconds", [28, 140])
@pytest.mark.parametrize("action", ["stop", "restart"])
def test_qq_slow_shutdown_finishes_before_docker_and_transport_deadlines(monkeypatch, seconds, action):
    monkeypatch.syspath_prepend(str(Path.cwd().parent / "backend/al1s-backend"))
    from al1s.bots import container_control as module

    observed = {"Running": True, "Status": "running", "StartedAt": "before", "FinishedAt": ""}
    requests = []
    forced = []

    class Connection:
        def __init__(self, _path, timeout=25):
            self.timeout = timeout

        def request(self, method, path):
            requests.append((method, path, self.timeout))
            if method == "POST":
                grace = int(parse_qs(urlsplit(path).query)["t"][0])
                forced.append(seconds > grace)
                if seconds > self.timeout:
                    raise TimeoutError("synthetic slow exit exceeded transport deadline")
                observed.update(Running=action == "restart", Status="running" if action == "restart" else "exited",
                                StartedAt="after" if action == "restart" else "before", FinishedAt="finished")
            self.method = method

        def getresponse(self):
            body = json.dumps({"Id": "b" * 64, "State": observed}).encode() if self.method == "GET" else b""
            return type("Response", (), {"status": 200 if self.method == "GET" else 204,
                                         "read": lambda _self, _limit: body})()

        def close(self):
            pass

    monkeypatch.setattr(module, "UnixConnection", Connection)
    control = module.DockerControl({"qq": "al1s-bot-qq"}, "/not-a-real-socket")
    revision = control.state("qq").revision
    result = control.command("qq", module.ContainerCommand(action=action, revision=revision))
    assert forced == [False]
    assert result.running == (action == "restart")
    posts = [row for row in requests if row[0] == "POST"]
    assert len(posts) == 1 and posts[0][2] > seconds
    assert all(row[2] == 25 for row in requests if row[0] == "GET")


def test_qq_shutdown_budgets_cover_supervisor_and_outer_layers(monkeypatch):
    root = Path.cwd()
    monkeypatch.syspath_prepend(str(root.parent / "backend/al1s-backend"))
    from al1s.components.bot_contracts import (
        QQ_CONTROL_TIMEOUT_SECONDS,
        QQ_DOCKER_COMMAND_TIMEOUT_SECONDS,
        QQ_STOP_GRACE_SECONDS,
    )

    supervisor = configparser.ConfigParser(interpolation=None)
    supervisor.read(root / "bots/qq-headed-supervisord.conf")
    groups = [s for s in supervisor.sections() if s.startswith("program:")]
    assert groups
    serial = sum(supervisor.getint(s, "stopwaitsecs", fallback=10) for s in groups)
    assert QQ_STOP_GRACE_SECONDS >= serial + 2 * len(groups)
    assert QQ_DOCKER_COMMAND_TIMEOUT_SECONDS >= QQ_STOP_GRACE_SECONDS + 10
    assert QQ_CONTROL_TIMEOUT_SECONDS >= QQ_DOCKER_COMMAND_TIMEOUT_SECONDS + 2 * 25 + 10
    services = yaml.safe_load((root / "bots/compose.yaml").read_text())["services"]
    assert services["llbot"]["stop_grace_period"] == f"{QQ_STOP_GRACE_SECONDS}s"
    assert services["discord-worker"]["stop_grace_period"] == "35s"
    nginx = (root / "compose/tls/nginx.conf").read_text()
    route = re.search(r"location = /api/v1/bots/containers/qq\s*\{([^}]+)\}", nginx)
    assert route
    gateway = int(re.search(r"proxy_read_timeout (\d+)s", route[1])[1])
    assert gateway >= QQ_CONTROL_TIMEOUT_SECONDS + 10
    normal = re.search(r"location /\s*\{([^}]+)\}", nginx)
    assert re.search(r"proxy_read_timeout 30s", normal[1])
    frontend = (root.parent / "al1s-frontend/src/modules/bots/BotContainers.vue").read_text(encoding="utf8")
    write_timeout = re.search(r"alias === 'qq' && action !== 'start' \? ([\d_]+) : 85_000", frontend)
    assert write_timeout and int(write_timeout[1].replace("_", "")) >= (gateway + 10) * 1000


def test_upgrade_and_control_client_share_qq_shutdown_budget(monkeypatch):
    monkeypatch.syspath_prepend(str(Path.cwd().parent / "backend/al1s-backend"))
    from al1s.bots import control_client
    from al1s.bots.container_control import ContainerCommand
    from al1s.components.bot_contracts import (
        QQ_CONTROL_TIMEOUT_SECONDS,
        QQ_STOP_GRACE_SECONDS,
    )
    from al1s.components.host.bot_deployment import BotDeployment

    calls = []
    deployment = BotDeployment(None, type("Runner", (), {"run": lambda _self, args, timeout: calls.append((args, timeout))})())
    monkeypatch.setattr(deployment, "args", lambda _alias: ["docker", "compose"])
    deployment.stop("qq")
    assert calls.pop() == (["docker", "compose", "stop", "-t", str(QQ_STOP_GRACE_SECONDS), "llbot"], QQ_STOP_GRACE_SECONDS + 20)
    deployment.stop("discord")
    assert calls.pop() == (["docker", "compose", "stop", "-t", "30", "discord-worker"], 60)

    class Response:
        def __enter__(self):
            return self

        def __exit__(self, *_args):
            pass

        def read(self, _limit):
            return json.dumps({"alias": "qq", "instance_id": "b" * 64, "running": True, "status": "running",
                               "started_at": "after", "finished_at": "", "health": "healthy", "revision": "a" * 64}).encode()

    seen = []
    opener = type("Opener", (), {"open": lambda _self, _request, timeout: (seen.append(timeout), Response())[1]})()
    monkeypatch.setattr(control_client, "build_opener", lambda *_args: opener)
    client = control_client.ControlClient("http://control.test", "x" * 32)
    client.call("qq", ContainerCommand(action="restart", revision="a" * 64))
    client.call("qq")
    client.call("discord", ContainerCommand(action="stop", revision="a" * 64))
    client.call("qq", ContainerCommand(action="start", revision="a" * 64))
    assert seen == [QQ_CONTROL_TIMEOUT_SECONDS, 80, 80, 80]


def test_qq_timeout_is_unknown_without_automatic_replay(monkeypatch):
    monkeypatch.syspath_prepend(str(Path.cwd().parent / "backend/al1s-backend"))
    from al1s.bots import container_control as module

    posts = []

    class Connection:
        def __init__(self, _path, timeout=25):
            self.timeout = timeout

        def request(self, method, path):
            if method == "POST":
                posts.append(path)
                raise TimeoutError("response unknown")

        def close(self):
            pass

    monkeypatch.setattr(module, "UnixConnection", Connection)
    control = module.DockerControl({"qq": "al1s-bot-qq"}, "/not-a-real-socket")
    state = module.ContainerState(alias="qq", instance_id="b" * 64, running=True, status="running",
                                  started_at="before", finished_at="", health="healthy", revision="a" * 64)
    monkeypatch.setattr(control, "state", lambda _alias: state)
    with pytest.raises(module.ControlError, match="docker_unavailable_or_result_unknown"):
        control.command("qq", module.ContainerCommand(action="stop", revision=state.revision))
    assert len(posts) == 1
