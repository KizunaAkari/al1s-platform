import os
from concurrent.futures import ThreadPoolExecutor
from dataclasses import replace
from datetime import UTC, datetime
from pathlib import Path
from threading import Barrier
from uuid import uuid4

import pytest
from alembic import command
from alembic.config import Config
from sqlalchemy import MetaData, Table, create_engine, event, insert, select, text
from sqlalchemy.engine import make_url
from sqlalchemy.orm import sessionmaker


ROOT = Path(__file__).resolve().parents[4] / "backend" / "al1s-backend"


def isolated_database(monkeypatch, variable, name):
    url = os.environ.get(variable)
    if not url:
        pytest.skip("requires an isolated drawing PostgreSQL fixture")
    parsed = make_url(url)
    assert parsed.host == "127.0.0.1" and parsed.database == name
    assert os.environ.get("AL1S_DRAWING_TEST_ISOLATED") == "1"
    monkeypatch.setenv("AL1S_DATABASE_URL", url)
    from al1s.app.config import get_settings
    get_settings.cache_clear()
    engine = create_engine(url)
    with engine.connect() as connection:
        assert connection.scalar(text("SELECT count(*) FROM information_schema.tables WHERE table_schema='public'")) == 0
    config = Config(str(ROOT / "alembic.ini"))
    config.set_main_option("script_location", str(ROOT / "migrations"))
    return engine, config


def test_fresh_database_reaches_drawing_head(monkeypatch):
    engine, config = isolated_database(monkeypatch, "AL1S_DRAWING_FRESH_DATABASE_URL", "al1s_drawing_fresh_test")
    command.upgrade(config, "head")
    with engine.connect() as connection:
        assert connection.scalar(text("SELECT version_num FROM alembic_version")) == "20261201_0086"
        assert connection.scalar(text("SELECT count(*) FROM bot_drawing_presets")) == 0
    engine.dispose()


def test_upgrade_delete_and_preserve_accepted_tasks(monkeypatch):
    engine, config = isolated_database(monkeypatch, "AL1S_DRAWING_UPGRADE_DATABASE_URL", "al1s_drawing_upgrade_test")
    command.upgrade(config, "20261117_0085")

    from al1s.adapters.postgres.bot_drawing_models import (
        BotDrawingGroupModeRow, BotDrawingGroupPresetRow, BotDrawingPresetRow, BotDrawingRevisionRow,
        BotDrawingScopeRow, BotDrawingSelectionRow, BotDrawingSettingsRow, BotDrawingTaskRow,
    )
    from al1s.adapters.postgres.bot_drawing_repository import BotDrawingRepository, ONLINE_ENDPOINT
    from al1s.adapters.postgres.bot_models import BotServiceRow
    from al1s.adapters.postgres.meme_base import fingerprint
    from al1s.adapters.postgres.notification_models import EncryptedSecretRow
    from al1s.api.bot_drawing import OnlinePresetWrite
    from al1s.bot_drawing.contracts import InputBindings, OutputBinding, PortBinding, ValidatedWorkflow
    from al1s.bot_drawing.workflow import _hash, _snapshot
    from al1s.secrets.security import FernetSecretCipher

    service, peer, local, online, task_id = (uuid4() for _ in range(5))
    graph = {"1": {"class_type": "SaveImage", "inputs": {"filename_prefix": "fixture"}}}
    bindings = InputBindings(output=OutputBinding(node_id="1"))
    workflow = ValidatedWorkflow("txt2img", graph, graph, bindings, _hash(graph), _hash(graph), "fixture", (),
                                 PortBinding(node_id="1", input_name="filename_prefix"), "", bindings)
    workflow = replace(workflow, snapshot_hash=_hash(_snapshot(workflow), limit=3 * 256 * 1024))
    dependencies = {"adapter": "fixture", "boot_id": "fixture", "nodes": [], "assets": []}
    dependency_signature = fingerprint({key: dependencies[key] for key in ("adapter", "nodes", "assets")})
    metadata = MetaData()
    tables = {name: Table(name, metadata, autoload_with=engine) for name in (
        "bot_services", "bot_drawing_presets", "bot_drawing_preset_revisions", "bot_drawing_settings")}
    with engine.begin() as connection:
        connection.execute(insert(tables["bot_services"]), [
            {"id": service, "kind": "onebot_gateway", "name": "drawing-fixture", "enabled": True, "row_version": 1},
            {"id": peer, "kind": "onebot_gateway", "name": "drawing-peer", "enabled": True, "row_version": 1},
        ])
        connection.execute(insert(tables["bot_drawing_presets"]).values(id=local, service_id=service,
            number=1, name="本地预设", normalized_name="本地预设", kind="txt2img", engine="comfy",
            enabled=True, current_revision=1, row_version=1))
        connection.execute(insert(tables["bot_drawing_preset_revisions"]).values(preset_id=local,
            revision=1, service_id=service, source_graph=graph, execution_template=graph,
            source_bindings=bindings.model_dump(mode="json"), bindings=bindings.model_dump(mode="json"),
            manifest=[], graph_hash=workflow.graph_hash, execution_template_hash=workflow.execution_template_hash,
            snapshot_hash=workflow.snapshot_hash, adapter_version="fixture", validation_state="ready",
            dependency_manifest=dependencies, dependency_signature=dependency_signature))
        connection.execute(insert(tables["bot_drawing_settings"]).values(service_id=service, enabled=True,
            default_text_preset_id=local, row_version=1, applied_version=1, resource_applied_version=1))

    command.upgrade(config, "head")
    sessions = sessionmaker(engine, expire_on_commit=False)
    cipher = FernetSecretCipher(f"isolated-drawing-test-{uuid4().hex}")
    repo = BotDrawingRepository(sessions, cipher=cipher)
    with sessions.begin() as session:
        secret_id = uuid4()
        session.add(EncryptedSecretRow(id=secret_id, purpose="fixture", ciphertext=cipher.encrypt("fixture-token"),
                                       key_id=cipher.key_id, row_version=1))
        session.add(BotDrawingPresetRow(id=online, service_id=service, number=2, name="线上预设",
            normalized_name="线上预设", kind="both", engine="openai", enabled=True, current_revision=1, row_version=1))
        session.flush()
        session.add(BotDrawingRevisionRow(preset_id=online, revision=1, service_id=service, manifest=[],
            snapshot_hash="a" * 64, adapter_version="fixture", validation_state="ready",
            online_model_id="gpt-image-2.6-flare", online_base_url="", online_network_mode="direct",
            online_size="auto", online_quality="auto", online_prompt_model=False, online_secret_id=secret_id))
        settings = session.get(BotDrawingSettingsRow, service)
        settings.default_online_preset_id = online
        session.add(BotDrawingScopeRow(service_id=service, group_id="123"))
        session.add(BotDrawingGroupModeRow(service_id=service, group_id="123", mode="r18",
                                           restrict_workflows=True, row_version=1))
        session.flush()
        session.add_all([BotDrawingGroupPresetRow(service_id=service, group_id="123", preset_id=local),
                         BotDrawingGroupPresetRow(service_id=service, group_id="123", preset_id=online)])
        session.add(BotDrawingSelectionRow(service_id=service, scope_kind="qq_group", target_id="123",
                                           sender_id="456", preset_id=local))
        session.flush()
        session.add(BotDrawingTaskRow(id=task_id, service_id=service, operation="draw", origin="qq",
            scope_kind="qq_group", target_id="123", sender_id="456", source_message_id="1", bot_self_id="99",
            preset_id=online, preset_revision=1, dependency_signature="fixture", endpoint_key=ONLINE_ENDPOINT,
            prompt_id=uuid4(), generation_status="queued", audit_mode="r18"))

    assert {item["id"] for item in repo.list_presets(service)} == {str(local), str(online)}
    with pytest.raises(ValueError, match="drawing_preset_conflict"):
        repo.delete_preset(peer, local, expected_version=1, operation_id="wrong-owner")
    with pytest.raises(ValueError, match="drawing_preset_conflict"):
        repo.delete_preset(service, local, expected_version=2, operation_id="stale")
    local_result = repo.delete_preset(service, local, expected_version=1, operation_id="delete-local")
    assert local_result == {"deleted": True, "previous_settings_version": 1, "settings_version": 2}
    assert repo.delete_preset(service, local, expected_version=1, operation_id="delete-local") == local_result
    with pytest.raises(ValueError, match="idempotency_conflict"):
        repo.delete_preset(service, local, expected_version=2, operation_id="delete-local")
    assert repo.get_settings(service)["default_text_preset_id"] is None
    assert repo.get_workflow(service, local, 1).source_graph == graph
    assert repo.get_dependencies(service, local, 1) == dependencies
    with pytest.raises(ValueError, match="drawing_preset_not_found"):
        repo.get_workflow(service, local)
    with sessions() as session:
        assert session.get(BotDrawingSelectionRow, (service, "qq_group", "123", "456")) is None
    replacement = repo.save_preset(service, "本地预设", workflow, {}, enabled=True, preset_id=None,
                                   expected_version=0, operation_id="reimport-local", number=1)
    assert replacement.id != local and replacement.number == 1

    online_result = repo.delete_preset(service, online, expected_version=1, operation_id="delete-online")
    assert online_result == {"deleted": True, "previous_settings_version": 2, "settings_version": 3}
    assert repo.get_settings(service)["default_online_preset_id"] is None
    assert repo.list_group_modes(service)[0]["allowed_preset_ids"] == []
    assert repo.online_task_allowed(task_id)
    assert repo.online_credentials(service, online, 1)[1] == "fixture-token"
    repo.save_group_mode(service, "123", "r18", expected_version=1, operation_id="group-after-delete",
                         restrict_workflows=True, allowed_preset_ids=[])
    assert repo.online_task_allowed(task_id)
    with pytest.raises(ValueError, match="drawing_group_presets_invalid"):
        repo.save_group_mode(service, "123", "r18", expected_version=2, operation_id="restore-deleted",
                             restrict_workflows=True, allowed_preset_ids=[online])
    with pytest.raises(ValueError, match="drawing_online_preset_unavailable"):
        repo.admit_online(service, task_id=uuid4(), positive="test", preset_id=online,
                          expected_version=1, operation_id="new-preview", mode="r18")
    with sessions.begin() as session:
        task = session.get(BotDrawingTaskRow, task_id)
        task.generation_status, task.send_status, task.reply_kind = "succeeded", "ready", "image"
        task.output_sha256, task.output_reference = "b" * 64, "fixture/image.png"
    assert repo.next_delivery(ONLINE_ENDPOINT) == (task_id, "result")
    assert repo.start_send(task_id, "result")
    assert repo.mark_transport_started(task_id, "result", "b" * 64)
    with sessions() as session:
        task = session.get(BotDrawingTaskRow, task_id)
        assert task.output_reference == "fixture/image.png" and task.deletion_state == "visible"

    online_write = OnlinePresetWrite(name="线上预设", number=2, model_id="gpt-image-2.6-flare")
    reimported = repo.save_online_preset(service, online_write, preset_id=None, expected_version=0,
                                         operation_id="reimport-online")
    assert reimported["id"] != str(online) and reimported["number"] == 2

    race_id = uuid4()
    with sessions.begin() as session:
        session.add(BotDrawingPresetRow(id=race_id, service_id=service, number=3, name="race",
            normalized_name="race", kind="txt2img", engine="comfy", enabled=False, current_revision=1, row_version=1))
    gate = Barrier(2)
    def concurrent_delete(operation):
        gate.wait()
        try:
            repo.delete_preset(service, race_id, expected_version=1, operation_id=operation)
            return "deleted"
        except ValueError as error:
            return str(error)
    with ThreadPoolExecutor(max_workers=2) as executor:
        assert sorted(executor.map(concurrent_delete, ["race-a", "race-b"])) == ["deleted", "drawing_preset_conflict"]

    archived_ids = [uuid4() for _ in range(2000)]
    with sessions.begin() as session:
        session.execute(insert(BotDrawingPresetRow), [{"id": identity, "service_id": service, "number": index + 10,
            "name": f"archived-{index}", "normalized_name": f"archived-{index}", "kind": "txt2img",
            "engine": "comfy", "enabled": False, "current_revision": 1, "row_version": 1,
            "deleted_at": datetime.now(UTC)} for index, identity in enumerate(archived_ids)])
        session.execute(insert(BotDrawingGroupPresetRow), [{"service_id": service, "group_id": "123", "preset_id": identity}
                                                             for identity in archived_ids])
    statements = []
    listener = lambda _connection, _cursor, statement, *_args: statements.append(statement)
    event.listen(engine, "before_cursor_execute", listener)
    assert len(repo.list_presets(service)) == 2
    assert repo.list_group_modes(service)[0]["allowed_preset_ids"] == []
    event.remove(engine, "before_cursor_execute", listener)
    assert len(statements) == 5
    after_archives = OnlinePresetWrite(name="扩展预设", model_id="gpt-image-2.6-flare")
    assert repo.save_online_preset(service, after_archives, preset_id=None, expected_version=0,
                                   operation_id="create-after-archives")["number"] == 3
    with engine.begin() as connection:
        connection.execute(text("ANALYZE bot_drawing_presets"))
        plan = "\n".join(connection.execute(text("EXPLAIN SELECT id FROM bot_drawing_presets "
            "WHERE service_id = :service AND deleted_at IS NULL ORDER BY number"), {"service": service}).scalars())
    assert "uq_drawing_preset_number_active" in plan
    with pytest.raises(RuntimeError, match="drawing_deleted_presets_require_forward_recovery"):
        command.downgrade(config, "20261117_0085")
    engine.dispose()
