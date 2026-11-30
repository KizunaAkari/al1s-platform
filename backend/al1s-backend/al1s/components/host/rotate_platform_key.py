"""Run the platform key utility from the existing ops container."""

import argparse
import copy
import hashlib
import json
import os
import re
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import unquote, urlsplit
from uuid import uuid4

from al1s.components.host.backup import migration_utility_image
from al1s.components.host.bot_deployment import (
    BotDeployment, NAMES as BOT_NAMES, SERVICES as BOT_SERVICES,
)
from al1s.components.host.commands import CommandRunner
from al1s.components.host.compose_driver import ComposeDeployment
from al1s.components.host.config import HostSettings
from al1s.components.host.journal import HostJournal
from al1s.components.host.rotation_keys import BOT_KEY, KEY, key_line, replace_key

DATABASE = "AL1S_DATABASE_URL"
BOT_DATABASE = "AL1S_MEME_DATABASE_URL"
RUST_SERVE = ["/usr/local/bin/al1s", "serve"]
HEX_ID = re.compile("[0-9a-f]{64}")


def registered(path: Path, root: Path) -> Path:
    resolved = path.resolve()
    if not resolved.is_relative_to(root) or any(char in str(resolved) for char in ",\r\n"):
        raise ValueError("rotation path is outside the registered deployment mount")
    return resolved


def protected_write(path: Path, content: bytes) -> None:
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as output:
        output.write(content)
        output.flush()
        os.fsync(output.fileno())


def preserve_recovery_key(directory: Path, key: str) -> None:
    directory.mkdir(mode=0o700, exist_ok=True)
    name = hashlib.sha256(key.encode()).hexdigest()[:16] + ".env"
    path = directory / name
    payload = f"{KEY}={key}\n".encode()
    try:
        protected_write(path, payload)
    except FileExistsError:
        if path.is_symlink() or path.read_bytes() != payload:
            raise RuntimeError("stored platform recovery key does not match") from None


def require_stopped(row: dict[str, object]) -> None:
    state = row.get("State") or {}
    policy = (row.get("HostConfig") or {}).get("RestartPolicy") or {}
    if (
        state.get("Status") not in {"created", "exited"}
        or any(state.get(flag) is not False for flag in ("Running", "Paused", "Restarting"))
        or policy.get("Name") != "no"
    ):
        raise RuntimeError("stop the platform writer and disable its Docker restart policy")


def require_writers_quiesced(deployment: ComposeDeployment, database: str) -> None:
    backend = deployment.inspect("backend")
    if backend.get("Config", {}).get("Cmd") != RUST_SERVE:
        raise RuntimeError("cannot prove the deployed platform writer uses the Rust fence")
    require_stopped(backend)
    ids = deployment.runner.run([
        "docker", "ps", "-aq", "--no-trunc",
        "--filter", "label=com.docker.compose.project=" + deployment.settings.project,
    ]).splitlines()
    identity = backend.get("Id")
    if identity not in ids or len(ids) > 32 or any(not HEX_ID.fullmatch(value) for value in ids):
        raise RuntimeError("cannot prove platform writer inventory")
    for other in ids:
        if other == identity:
            continue
        rows = json.loads(deployment.runner.run(["docker", "inspect", other]))
        if len(rows) != 1 or rows[0].get("Id") != other:
            raise RuntimeError("cannot verify a registered platform container")
        row = rows[0]
        env = row.get("Config", {}).get("Env")
        if not isinstance(env, list):
            raise RuntimeError("cannot verify a registered platform container environment")
        if f"{DATABASE}={database}" in env or any(item.startswith(KEY + "=") for item in env):
            require_stopped(row)


def bot_database_is_shared(value: str, database: str, aliases: set[str]) -> bool:
    if not value:
        return False
    candidate = urlsplit(value)
    name = unquote(candidate.path.removeprefix("/"))
    if (
        candidate.scheme not in {"postgresql", "postgresql+psycopg"}
        or not candidate.hostname or not name or candidate.query or candidate.fragment or "/" in name
    ):
        raise RuntimeError("cannot verify the registered Bot database")
    if name != unquote(urlsplit(database).path.removeprefix("/")):
        return False
    if candidate.hostname not in aliases or candidate.port not in (None, 5432):
        raise RuntimeError("cannot prove that the Bot points to the registered PostgreSQL")
    return True


def bot_environment_files(
    deployment: ComposeDeployment, database: str, network: str, aliases: set[str],
    old_key: str, new_key: str,
) -> tuple[set[Path], dict[str, dict], set[str]]:
    # Verify both future Compose environments and the actual stopped containers.
    ids = deployment.runner.run([
        "docker", "ps", "-aq", "--no-trunc", "--filter", "label=com.docker.compose.project=al1s-bot",
    ]).splitlines()
    if len(ids) > 16 or any(not HEX_ID.fullmatch(value) for value in ids):
        raise RuntimeError("cannot prove Bot writer inventory")
    observed = {}
    for identity in ids:
        rows = json.loads(deployment.runner.run(["docker", "inspect", identity]))
        if len(rows) != 1 or rows[0].get("Id") != identity:
            raise RuntimeError("cannot verify a Bot container")
        row = rows[0]
        env = row.get("Config", {}).get("Env")
        if not isinstance(env, list):
            raise RuntimeError("cannot verify a Bot container environment")
        sources = [value.partition("=")[2] for value in env if value.startswith(BOT_DATABASE + "=")]
        if len(sources) > 1:
            raise RuntimeError("cannot verify a Bot container database")
        if sources and bot_database_is_shared(sources[0], database, aliases):
            name = row.get("Name", "").removeprefix("/")
            labels = row.get("Config", {}).get("Labels") or {}
            alias = next((alias for alias, expected in BOT_NAMES.items() if name == expected), None)
            networks = row.get("NetworkSettings", {}).get("Networks") or {}
            if (
                alias is None or alias in observed
                or labels.get("com.docker.compose.project") != "al1s-bot"
                or labels.get("com.docker.compose.service") != BOT_SERVICES[alias]
                or not any(item.get("NetworkID") == network for item in networks.values())
            ):
                raise RuntimeError("cannot prove registered shared Bot writer identity")
            require_stopped(row)
            observed[alias] = row

    settings = deployment.settings.bots
    configs = {}
    files = set()
    participants = set()
    if settings is not None:
        bots = BotDeployment(settings, deployment.runner)
        for alias, service in BOT_SERVICES.items():
            config = configs[alias] = bots.config(alias)
            environment = config["services"][service].get("environment", {})
            value = environment.get(BOT_DATABASE) or ""
            if not isinstance(value, str):
                raise RuntimeError("cannot verify the registered Bot database")
            if not bot_database_is_shared(value, database, aliases):
                continue
            old_bot_key = environment.get(BOT_KEY)
            if old_bot_key not in {old_key, new_key}:
                raise RuntimeError("Bot key differs from the registered rotation")
            active = next(
                (path for path in reversed(settings.registrations[alias].env_files)
                 if any(line.startswith(BOT_KEY + "=")
                        for line in path.read_text(encoding="utf-8").splitlines())),
                None,
            )
            if active is None or key_line(active.read_bytes(), BOT_KEY)[1] != old_bot_key:
                raise RuntimeError("no registered Bot environment file supplies its effective key")
            files.add(registered(active, deployment.settings.deployment_root.resolve()))
            participants.add(alias)
    if participants != set(observed):
        raise RuntimeError("shared Bot writers are not all registered and stopped")
    return files, configs, participants


def database_network(deployment: ComposeDeployment, database: str) -> tuple[str, set[str]]:
    parsed = urlsplit(database)
    if (
        parsed.scheme not in {"postgresql", "postgresql+psycopg"}
        or parsed.hostname != "postgres" or parsed.port not in (None, 5432)
        or parsed.query or parsed.fragment
    ):
        raise ValueError("rotation requires the registered Compose PostgreSQL endpoint")
    postgres = deployment.inspect("postgres")
    if postgres.get("State", {}).get("Running") is not True:
        raise RuntimeError("registered PostgreSQL is unavailable")
    networks = postgres.get("NetworkSettings", {}).get("Networks") or {}
    matches = [
        network for network in networks.values()
        if "postgres" in (network.get("Aliases") or [])
    ]
    if len(matches) != 1:
        raise RuntimeError("cannot verify the registered PostgreSQL network")
    network = matches[0].get("NetworkID")
    if not isinstance(network, str) or not HEX_ID.fullmatch(network):
        raise RuntimeError("cannot verify the registered PostgreSQL network")
    return network, set(matches[0]["Aliases"])


def require_activation_config(
    deployment: ComposeDeployment, original: dict, staged: dict[Path, Path],
    old_key: str, new_key: str,
) -> None:
    settings = deployment.settings
    preview_settings = settings.model_copy(update={
        "env_files": [staged.get(value.resolve(), value) for value in settings.env_files],
    })
    preview = ComposeDeployment(preview_settings, deployment.runner).config()
    expected = copy.deepcopy(original)
    for name in ("backend", "migrate"):
        environment = expected["services"].get(name, {}).get("environment", {})
        if environment.get(KEY) == old_key:
            environment[KEY] = new_key
    if preview != expected:
        raise RuntimeError("candidate changes unrelated Compose settings or fails key activation")


def require_bot_activation_configs(
    deployment: ComposeDeployment, originals: dict[str, dict], participants: set[str],
    staged: dict[Path, Path], new_key: str,
) -> None:
    settings = deployment.settings.bots
    if settings is None:
        return
    overridden = {
        alias: item.model_copy(update={
            "env_files": [staged.get(path.resolve(), path) for path in item.env_files],
        })
        for alias, item in settings.registrations.items()
    }
    preview = BotDeployment(settings.model_copy(update={"registrations": overridden}), deployment.runner)
    for alias, original in originals.items():
        expected = copy.deepcopy(original)
        for participant in participants:
            environment = expected["services"].get(BOT_SERVICES[participant], {}).get("environment", {})
            if BOT_KEY in environment:
                environment[BOT_KEY] = new_key
        if preview.config(alias) != expected:
            raise RuntimeError("candidate changes unrelated Bot settings or fails key activation")


def run_rotation(
    deployment: ComposeDeployment, active: Path, candidate_key_file: Path, apply: bool,
) -> str:
    settings = deployment.settings
    root = settings.deployment_root.resolve()
    active = registered(active, root)
    candidate_key_file = registered(candidate_key_file, root)
    operations = registered(settings.state_dir / "operations", root)
    if active not in [path.resolve() for path in settings.env_files] or active == candidate_key_file:
        raise ValueError("activation requires a registered environment file and separate candidate")
    journal = HostJournal(operations)
    identity = uuid4()
    with journal.exclusive("platform"):
        journal.assert_available("platform", identity)
        original = deployment.config()
        environment = original.get("services", {}).get("backend", {}).get("environment", {})
        old_key = key_line(active.read_bytes())[1]
        if environment.get(KEY) != old_key:
            raise RuntimeError("activation file does not supply the effective platform key")
        database = environment.get(DATABASE)
        if not isinstance(database, str) or any(char in database for char in "\r\n"):
            raise RuntimeError("cannot verify platform database configuration")
        network, aliases = database_network(deployment, database)
        image = migration_utility_image(deployment)
        new_key = key_line(candidate_key_file.read_bytes())[1]
        bot_files, bot_configs, participants = set(), {}, set()
        if apply:
            require_writers_quiesced(deployment, database)
            bot_files, bot_configs, participants = bot_environment_files(
                deployment, database, network, aliases, old_key, new_key,
            )
            if candidate_key_file in bot_files:
                raise ValueError("the candidate must be separate from live environment files")
        with TemporaryDirectory(prefix=".rotation-", dir=operations) as directory:
            scratch = Path(directory)
            targets = [active, *sorted(bot_files - {active})]
            staged = {}
            for index, path in enumerate(targets):
                new_data = path.read_bytes()
                if path == active:
                    new_data = replace_key(new_data, new_key)
                if path in bot_files:
                    new_data = replace_key(new_data, new_key, BOT_KEY)
                staged[path] = scratch / ("candidate.env" if path == active else f"bot-{index}.env")
                protected_write(staged[path], new_data)
            protected_write(scratch / "database.env", f"{DATABASE}={database}\n".encode())
            name = settings.container_name_prefix + "keyrotate-" + identity.hex
            arguments = [
                "docker", "run", "--rm", "--pull", "never", "--name", name,
                "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
                "--network", network,
                "--env-file", str(scratch / "database.env"),
                "--mount", f"type=bind,source={scratch},target=/rotation/input,readonly",
            ]
            mounts = {}
            for parent in dict.fromkeys(path.parent for path in targets):
                mounts[parent] = "/rotation/live" if not mounts else f"/rotation/live-{len(mounts)}"
                arguments += [
                    "--mount",
                    f"type=bind,source={parent},target={mounts[parent]}" + ("" if apply else ",readonly"),
                ]
            if apply:
                require_activation_config(deployment, original, staged, old_key, new_key)
                require_bot_activation_configs(deployment, bot_configs, participants, staged, new_key)
                if old_key != new_key:
                    preserve_recovery_key(registered(settings.state_dir / "key-recovery", root), old_key)
                arguments += [
                    "--mount",
                    f"type=bind,source={operations / 'maintenance.lock'},target=/rotation/maintenance.lock,readonly",
                ]
            arguments += [
                "--entrypoint", "python", image, "/app/maintenance/rotate-platform-master-key.py",
                "/rotation/input/candidate.env", "--active-env", f"{mounts[active.parent]}/{active.name}",
            ]
            if apply:
                arguments += ["--apply", "--maintenance-lock", "/rotation/maintenance.lock"]
                for path in sorted(bot_files):
                    arguments += ["--bot-env", f"{mounts[path.parent]}/{path.name}",
                                  f"/rotation/input/{staged[path].name}"]
            try:
                result = deployment.runner.run(arguments, 600)
            except Exception:
                try:
                    deployment.runner.run(["docker", "rm", "--force", name])
                except Exception:
                    pass
                raise RuntimeError("platform key rotation utility did not complete") from None
            if apply:
                require_activation_config(deployment, original, {}, old_key, new_key)
                require_bot_activation_configs(deployment, bot_configs, participants, {}, new_key)
            if not re.fullmatch(
                r"mode=(?:applied|already_active|recovered_activation|rolled_back_check)\nencrypted_rows=(?:[0-9]+,){2}[0-9]+",
                result.replace("\r\n", "\n"),
            ):
                raise RuntimeError("rotation utility returned invalid evidence")
            return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("active_env", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    settings = HostSettings.model_validate_json(
        Path(os.environ["AL1S_COMPONENT_CONFIG"]).read_text(encoding="utf-8")
    )
    print(run_rotation(
        ComposeDeployment(settings, CommandRunner()), args.active_env, args.candidate, args.apply,
    ))


if __name__ == "__main__":
    main()
