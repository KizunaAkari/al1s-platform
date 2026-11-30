import importlib.util
import json
import subprocess
from pathlib import Path
from unittest.mock import patch

import pytest

ROOT = Path.cwd()
OLD = {'api', 'events', 'media', 'notifications', 'release-verifier',
       'scheduler', 'terminal-monitor'}
NEW = {'api', 'communications', 'scheduler', 'maintenance'}


@pytest.fixture(params=['rotate-mqtt-runtime'])
def rotation(request, monkeypatch):
    pytest.importorskip('psycopg')
    pytest.importorskip('paho.mqtt.client')
    monkeypatch.syspath_prepend(str(ROOT.parent / 'backend/al1s-backend'))
    spec = importlib.util.spec_from_file_location(request.param, ROOT / 'scripts' / f'{request.param}.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.mark.parametrize('programs', [OLD, NEW], ids=['previous', 'grouped'])
def test_rotation_accepts_either_complete_stopped_layout(rotation, programs):
    result = subprocess.CompletedProcess([], 3, stdout='\n'.join(f'{name} STOPPED' for name in programs))
    with patch.object(rotation.subprocess, 'run', return_value=result):
        rotation.require_quiesced()


@pytest.mark.parametrize('case', ['missing', 'mixed', 'running', 'error'])
def test_rotation_rejects_incomplete_or_active_layout(rotation, case):
    states = {name: 'STOPPED' for name in NEW}
    code = 3
    if case == 'missing':
        states.pop('maintenance')
    elif case == 'mixed':
        states.pop('communications')
        states['events'] = 'STOPPED'
    elif case == 'running':
        states['communications'] = 'RUNNING'
    else:
        code = 2
    result = subprocess.CompletedProcess(
        [], code, stdout='\n'.join(f'{name} {state}' for name, state in states.items())
    )
    with patch.object(rotation.subprocess, 'run', return_value=result), pytest.raises(RuntimeError):
        rotation.require_quiesced()


@pytest.fixture
def platform_rotation(monkeypatch):
    monkeypatch.syspath_prepend(str(ROOT.parent / "backend/al1s-backend"))
    from al1s.components.host import rotate_platform_key

    return rotate_platform_key


@pytest.mark.parametrize("override", ["running", "paused", "unknown", "policy"])
def test_platform_rotation_requires_positive_stopped_and_no_restart_proof(platform_rotation, override):
    row = {
        "State": {"Status": "exited", "Running": False, "Paused": False, "Restarting": False},
        "HostConfig": {"RestartPolicy": {"Name": "no"}},
    }
    platform_rotation.require_stopped(row)
    if override == "running":
        row["State"]["Running"] = True
    elif override == "paused":
        row["State"]["Paused"] = True
    elif override == "unknown":
        del row["State"]["Restarting"]
    else:
        row["HostConfig"]["RestartPolicy"]["Name"] = "unless-stopped"
    with pytest.raises(RuntimeError, match="disable"):
        platform_rotation.require_stopped(row)


def test_platform_rotation_requires_a_verified_postgresql_alias(platform_rotation):
    app = "postgresql://postgres/app_data"
    classify = platform_rotation.bot_database_is_shared
    aliases = {"postgres", "platform-db"}
    assert classify("postgresql://platform-db/app%5Fdata", app, aliases)
    assert not classify("postgresql://postgres/bot_data", app, aliases)
    with pytest.raises(RuntimeError, match="prove"):
        classify("postgresql://unverified-alias/app_data", app, aliases)
    with pytest.raises(RuntimeError, match="verify"):
        classify("unverified database", app, aliases)


@pytest.mark.parametrize("scope", ["platform", "shared", "merged-env", "active-bot", "unknown-network"])
def test_platform_key_uses_pinned_utility_and_preserves_other_settings(tmp_path, platform_rotation, scope):
    from types import SimpleNamespace

    from al1s.components.host.journal import HostJournal

    active, candidate = tmp_path / "platform.env", tmp_path / "next.env"
    old, new = "sandbox-old-key-" + "a" * 32, "sandbox-next-key-" + "b" * 32
    initial = f"# private\nAL1S_NOTIFICATION_MASTER_KEY={old}\nOTHER=keep\n".encode()
    if scope == "merged-env":
        initial += f"AL1S_MEME_MASTER_KEY={old}\n".encode()
    active.write_bytes(initial)
    candidate.write_text(f"AL1S_NOTIFICATION_MASTER_KEY={new}\n", encoding="utf-8")
    state = tmp_path / "state"
    image, network, app_id, db_id = ["a" * 64, "b" * 64, "c" * 64, "d" * 64]
    dsn = "postgresql://fixture@postgres:5432/app_data"
    bot_dsn = "postgresql://bot@platform-db:5432/app_data"
    bot_ids = {"qq": "e" * 64, "discord": "f" * 64}
    bot_files = {}
    if scope != "platform":
        for alias in bot_ids:
            path = active if scope == "merged-env" else tmp_path / f"{alias}.env"
            if path != active:
                path.write_text(f"AL1S_MEME_MASTER_KEY={old}\nKEEP={alias}\n", encoding="utf-8")
            bot_files[alias] = path
    before_bots = {path: path.read_bytes() for path in bot_files.values()}

    from al1s.components.host.config import HostSettings

    bot_settings = None
    if bot_files:
        bot_settings = {
            "deployment_root": tmp_path, "selectors_file": tmp_path / "bot-images.env",
            "registrations": {
                alias: {"compose_files": [tmp_path / f"{alias}.yaml"], "env_files": [path]}
                for alias, path in bot_files.items()
            },
        }
    settings = HostSettings(
        deployment_root=tmp_path, compose_files=[tmp_path / "compose.yaml"], env_files=[active],
        selectors_file=tmp_path / "images.env", state_dir=state,
        platform={"url": "https://app.test", "token": "fixture-token-" + "a" * 32},
        certificate_file=tmp_path / "unused.crt", private_key_file=tmp_path / "unused.key",
        allowed_origin="https://app.test", bots=bot_settings,
    )
    calls = []

    def run(args, timeout=30):
        calls.append(args)
        if args[1] == "compose" and "config" in args:
            path = Path(args[args.index("--env-file") + 1])
            if args[args.index("-p") + 1] == "al1s-bot":
                alias = Path(args[args.index("-f") + 1]).stem
                key = platform_rotation.key_line(path.read_bytes(), platform_rotation.BOT_KEY)[1]
                return json.dumps({"name": "al1s-bot", "services": {
                    platform_rotation.BOT_SERVICES[alias]: {
                        "container_name": platform_rotation.BOT_NAMES[alias],
                        "environment": {platform_rotation.BOT_KEY: key, platform_rotation.BOT_DATABASE: bot_dsn},
                    },
                }})
            key = platform_rotation.key_line(path.read_bytes())[1]
            return json.dumps({"name": settings.project, "services": {
                "backend": {"container_name": "al1s-platform-app",
                            "environment": {platform_rotation.KEY: key, platform_rotation.DATABASE: dsn}},
                "postgres": {"container_name": "al1s-platform-db"},
                "migrate": {"image": "al1s-platform-migrate:fixture"},
            }})
        if args[:3] == ["docker", "image", "inspect"]:
            return "sha256:" + image
        if args[:2] == ["docker", "ps"]:
            return "\n".join(bot_ids.values()) if args[-1].endswith("=al1s-bot") and bot_files else (
                "" if args[-1].endswith("=al1s-bot") else f"{app_id}\n{db_id}"
            )
        if args[:2] == ["docker", "inspect"] and args[2] == "al1s-platform-app":
            return json.dumps([{
                "Id": app_id, "Config": {"Cmd": platform_rotation.RUST_SERVE, "Labels": {
                    "com.docker.compose.project": settings.project, "com.docker.compose.service": "backend",
                }},
                "State": {"Status": "exited", "Running": False, "Paused": False, "Restarting": False},
                "HostConfig": {"RestartPolicy": {"Name": "no"}},
            }])
        if args[:2] == ["docker", "inspect"] and args[2] in bot_ids.values():
            alias = next(alias for alias, identity in bot_ids.items() if identity == args[2])
            return json.dumps([{
                "Id": args[2], "Name": "/" + platform_rotation.BOT_NAMES[alias],
                "Config": {"Env": [f"{platform_rotation.BOT_DATABASE}={bot_dsn}"],
                           "Labels": {"com.docker.compose.project": "al1s-bot",
                                      "com.docker.compose.service": platform_rotation.BOT_SERVICES[alias]}},
                "State": {"Status": "exited", "Running": scope == "active-bot", "Paused": False, "Restarting": False},
                "HostConfig": {"RestartPolicy": {"Name": "no"}},
                "NetworkSettings": {"Networks": {"control": {
                    "NetworkID": network if scope != "unknown-network" else app_id,
                }}},
            }])
        if args[:2] == ["docker", "inspect"]:
            return json.dumps([{
                "Id": db_id, "Config": {"Env": [], "Labels": {
                    "com.docker.compose.project": settings.project, "com.docker.compose.service": "postgres",
                }},
                "State": {"Running": True}, "NetworkSettings": {"Networks": {
                    "control": {"Aliases": ["postgres", "platform-db"], "NetworkID": network},
                }},
            }])
        assert args[:2] == ["docker", "run"]
        assert "--apply" in args and "sha256:" + image in args
        assert args[args.index("--pull") + 1] == "never"
        assert not any(old in item or new in item or dsn in item for item in args)
        with pytest.raises(OSError):
            with HostJournal(state / "operations").exclusive("platform"):
                raise AssertionError("rotation lost its operations lock")
        assert args.count("--bot-env") == len(before_bots)
        for path, payload in before_bots.items():
            path.write_bytes(platform_rotation.replace_key(payload, new, platform_rotation.BOT_KEY))
        active.write_bytes(platform_rotation.replace_key(active.read_bytes(), new))
        return "mode=applied\nencrypted_rows=1,1,1"

    deployment = platform_rotation.ComposeDeployment(settings, SimpleNamespace(run=run))
    if scope in {"active-bot", "unknown-network"}:
        with pytest.raises(RuntimeError):
            platform_rotation.run_rotation(deployment, active, candidate, True)
        assert not any(args[:2] == ["docker", "run"] for args in calls)
        assert active.read_bytes() == initial
        return
    assert platform_rotation.run_rotation(deployment, active, candidate, True).startswith("mode=applied")
    new_active = platform_rotation.replace_key(initial, new)
    if scope == "merged-env":
        new_active = platform_rotation.replace_key(new_active, new, platform_rotation.BOT_KEY)
    assert active.read_bytes() == new_active
    for path, payload in before_bots.items():
        if path != active:
            assert path.read_bytes() == platform_rotation.replace_key(payload, new, platform_rotation.BOT_KEY)
    recovery, = (state / "key-recovery").glob("*.env")
    assert platform_rotation.key_line(recovery.read_bytes())[1] == old
