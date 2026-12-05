import asyncio
import os
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import replace
from datetime import UTC, datetime
from pathlib import Path
from threading import Barrier
from types import SimpleNamespace
from unittest.mock import Mock
from uuid import UUID, uuid4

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
        assert connection.scalar(text("SELECT version_num FROM alembic_version")) == "20261204_0090"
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
            snapshot_hash=workflow.snapshot_hash, adapter_version="fixture", validation_state="needs_preview",
            dependency_manifest=dependencies, dependency_signature=dependency_signature))
        connection.execute(insert(tables["bot_drawing_settings"]).values(service_id=service, enabled=True,
            default_text_preset_id=local, row_version=1, applied_version=1, resource_applied_version=1))

    command.upgrade(config, "head")
    sessions = sessionmaker(engine, expire_on_commit=False)
    cipher = FernetSecretCipher(f"isolated-drawing-test-{uuid4().hex}")
    repo = BotDrawingRepository(sessions, cipher=cipher)
    assert repo.get_preset(service, local)["validation_state"] == "ready"
    with sessions.begin() as session:
        secret_id = uuid4()
        session.add(EncryptedSecretRow(id=secret_id, purpose="fixture", ciphertext=cipher.encrypt("fixture-token"),
                                       key_id=cipher.key_id, row_version=1))
        session.add(BotDrawingPresetRow(id=online, service_id=service, number=2, name="线上预设",
            normalized_name="线上预设", kind="both", engine="openai", enabled=True, current_revision=1, row_version=1))
        session.flush()
        session.add(BotDrawingRevisionRow(preset_id=online, revision=1, service_id=service, manifest=[],
            snapshot_hash="a" * 64, adapter_version="fixture", validation_state="ready",
            dependency_manifest=dependencies, dependency_signature=dependency_signature,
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

    with engine.connect() as connection:
        transaction = connection.begin()
        isolated_sessions = sessionmaker(connection, join_transaction_mode="create_savepoint")
        stage_test = connection.begin_nested()
        verify_intermediate_media(isolated_sessions, cipher, service, peer, task_id)
        stage_test.rollback()
        route_test = connection.begin_nested()
        verify_stage_prompt_routes(isolated_sessions, cipher, service, workflow, dependencies)
        route_test.rollback()
        trigger_test = connection.begin_nested()
        verify_file_triggers(isolated_sessions, cipher, service, peer, workflow, dependencies)
        trigger_test.rollback()
        verify_numbered_commands(isolated_sessions, cipher, service, local, online)
        transaction.rollback()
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
                                   operation_id="create-after-archives")["number"] == 1
    with engine.begin() as connection:
        connection.execute(text("ANALYZE bot_drawing_presets"))
        plan = "\n".join(connection.execute(text("EXPLAIN SELECT id FROM bot_drawing_presets "
            "WHERE service_id = :service AND engine = 'openai' AND deleted_at IS NULL ORDER BY number"),
            {"service": service}).scalars())
    assert "uq_drawing_preset_number_active" in plan
    with pytest.raises(RuntimeError, match="drawing_engine_numbers_overlap"):
        command.downgrade(config, "20261201_0086")
    repo.delete_preset(service, replacement.id, expected_version=1, operation_id="clear-overlap")
    with pytest.raises(RuntimeError, match="drawing_deleted_presets_require_forward_recovery"):
        command.downgrade(config, "20261117_0085")
    engine.dispose()


def verify_file_triggers(sessions, cipher, service, peer, original, dependencies):
    from al1s.adapters.postgres.bot_drawing_repository import BotDrawingRepository
    from al1s.bot_drawing.contracts import LoraTriggerEdit, PortBinding
    from al1s.bot_drawing.workflow import _hash, _snapshot, workflow_prompts
    repo = BotDrawingRepository(sessions, cipher=cipher)
    slot, file = "al1s_refine_lora", "fixture.safetensors"
    pos = PortBinding(node_id="pos", input_name="text")
    neg = PortBinding(node_id="neg", input_name="text")
    bindings = original.bindings.model_copy(update=dict(positive=pos, negative=neg, secondary_positive=pos,
        secondary_negative=neg, secondary_positive_prefix="quality"))
    graph = {slot: {"class_type": "LoraLoader", "inputs": {"lora_name": file, "strength_model": 0.7, "strength_clip": 0.7}},
        **{n: {"class_type": "CLIPTextEncode", "inputs": {"clip": [slot, 1]}} for n in ("pos", "neg")},
        "sample": {"class_type": "KSampler", "inputs": {"model": [slot, 0], "positive": ["pos", 0], "negative": ["neg", 0]}}}
    wf = replace(original, kind="image_edit", graph=graph, source_graph=graph, graph_hash=_hash(graph),
        execution_template_hash=_hash(graph), bindings=bindings, source_bindings=bindings)
    wf = replace(wf, snapshot_hash=_hash(_snapshot(wf), limit=3 * 256 * 1024))
    write = dict(enabled=True, preset_id=None, expected_version=0, operation_id="triggers-new", number=14,
        lora_trigger_edits=[LoraTriggerEdit(file=file, words="soft_light， ribbon", expected_version=0)])
    preset = repo.save_preset(service, "fixture chain", wf, {}, **write)
    assert repo.save_preset(service, "fixture chain", wf, {}, **write) == preset
    assert repo.lora_trigger_words(peer, [file]) == {}
    assert repo.lora_trigger_words(service, [file])[file] == {"words": "soft_light, ribbon", "version": 1}
    checked = {**dependencies, "nodes": [{"name": k, "sha256": "b"*64} for k in sorted({n["class_type"] for n in graph.values()})]}
    assert repo.record_check(service, preset.id, preset.revision, preset.row_version, checked) == "ready"
    def admit(version):
        tid = uuid4()
        repo.admit_preview(service, preset.id, "fixture", task_id=tid, positive="保持背景/2Soft Light",
            negative="blur", seed=1, mode="r18", expected_version=version, operation_id=str(tid),
            input_reference=f"al1s-drawing/{tid}/input.png", input_bytes=50, input_sha256="a"*64)
        return tid
    first = admit(preset.row_version)
    update = dict(enabled=True, preset_id=preset.id, expected_version=preset.row_version, operation_id="triggers-edit")
    with pytest.raises(ValueError, match="drawing_lora_trigger_conflict"):
        repo.save_preset(service, "fixture chain", wf, {}, **update,
            lora_trigger_edits=[LoraTriggerEdit(file=file, words="wrong", expected_version=0)])
    saved = repo.save_preset(service, "fixture chain", wf, {}, **update,
        lora_trigger_edits=[LoraTriggerEdit(file=file, words="", expected_version=1)])
    assert saved.revision == preset.revision
    second = admit(saved.row_version)
    for tid, expected in [(first, "quality\nSoft Light\nribbon"), (second, "quality\nSoft Light")]:
        task = repo.task_for_worker(tid)
        assert task["stage_prompts"]["refine"]["positive"] == "Soft Light"
        stages = workflow_prompts(bindings, task["positive"], task["negative"], stage_prompts=task["stage_prompts"])["stages"]
        assert stages == [{"positive": "保持背景", "negative": "blur"}, {"positive": expected, "negative": "blur"}]


def verify_stage_prompt_routes(sessions, cipher, service, original, dependencies):
    from contextlib import nullcontext
    from unittest.mock import AsyncMock
    from al1s.adapters.postgres.bot_drawing_models import (
        BotDrawingRevisionRow, BotDrawingSettingsRow,
        BotDrawingPromptProfileRow, BotDrawingPromptRevisionRow, BotDrawingGroupModeRow)
    from al1s.adapters.postgres.bot_drawing_repository import BotDrawingRepository
    from al1s.adapters.postgres.notification_models import EncryptedSecretRow
    from al1s.bot_drawing.contracts import StagePromptRoutes, PortBinding, DrawingCommand
    from al1s.bot_drawing.service import DrawingService
    from al1s.bot_drawing.runner import DrawingTaskRunner
    from al1s.bot_drawing.workflow import workflow_prompts, _snapshot, _hash
    from al1s.meme_workshop.contracts import CommandSource

    repo = BotDrawingRepository(sessions, cipher=cipher)
    port = PortBinding(node_id="1", input_name="text")
    bindings = original.bindings.model_copy(update=dict(positive=port, negative=port, secondary_positive=port,
        secondary_negative=port, secondary_positive_prefix="quality"))
    workflow = replace(original, kind="image_edit", bindings=bindings, source_bindings=bindings)
    workflow = replace(workflow, snapshot_hash=_hash(_snapshot(workflow), limit=3 * 256 * 1024))
    ids = [uuid4(), uuid4()]
    with sessions.begin() as session:
        secret = session.scalar(select(EncryptedSecretRow.id).limit(1))
        for i, ident in enumerate(ids):
            session.add(BotDrawingPromptProfileRow(id=ident, service_id=service, name=str(i),
                normalized_name=str(i), current_revision=1, row_version=1))
        session.flush()
        for i, ident in enumerate(ids):
            session.add(BotDrawingPromptRevisionRow(service_id=service, profile_id=ident, revision=1,
                adapter_kind="fixture", model_id=f"model{i}", secret_id=secret))
        session.get(BotDrawingSettingsRow, service).active_prompt_profile_id = ids[0]
        session.get(BotDrawingGroupModeRow, (service, "123")).restrict_workflows = False

    def ready(preset):
        checked = {**dependencies, "nodes": [{"name": name, "sha256": "b" * 64}
                   for name in sorted({n["class_type"] for n in workflow.graph.values()})]}
        assert repo.get_preset(service, preset.id)["validation_state"] == "unchecked"
        assert repo.record_check(service, preset.id, preset.revision, preset.row_version, checked) == "ready"
        with sessions.begin() as session:
            rev = session.get(BotDrawingRevisionRow, (preset.id, preset.revision))
            assert rev.measured_peak_bytes is None
            session.get(BotDrawingSettingsRow, service).default_edit_preset_id = preset.id

    preset = repo.save_preset(service, "chain", workflow, {}, enabled=True, preset_id=None,
                              expected_version=0, operation_id="chain-direct", number=12)
    ready(preset)
    assert repo.get_preset(service, preset.id)["prompt_routes"] == {"edit": "direct", "refine": "direct"}
    media = Mock()
    media.staging = nullcontext
    media.put.side_effect = lambda tid, kind, _body: (f"al1s-drawing/{tid}/{kind}.png", "a" * 64)
    runtime = SimpleNamespace(wake=lambda: None)
    bot = DrawingService(repo, None, media, None, runtime)
    def send(msg, text, number):
        source = CommandSource(scope_kind="qq_group", target_id="123", sender_id="456", message_id=msg)
        cmd = DrawingCommand(source, "99", "p2p", text, number, None, "900", 1, True, False)
        assert asyncio.run(bot._drawing(SimpleNamespace(service_id=service), None, cmd,
                                        repo.get_settings(service), b"fixture"))
        return bot._task_id(service, cmd)
    def actual(tid):
        task = repo.task_for_worker(tid)
        return workflow_prompts(bindings, task["positive"], task["negative"], stage_prompts=task["stage_prompts"])["stages"]
    tid = send("9001", "保留瞳色，不要改变动作", None)
    assert actual(tid) == [{"positive": "保留瞳色，不要改变动作", "negative": ""},
                           {"positive": "quality", "negative": ""}]
    tid = send("9002", "保留瞳色【补全】blue scarf【负面】水印", 12)
    assert actual(tid) == [{"positive": "保留瞳色", "negative": "水印"},
                           {"positive": "quality\nblue scarf", "negative": "水印"}]
    routes = StagePromptRoutes(edit="active", refine=ids[1])
    preset = repo.save_preset(service, "chain", workflow, {}, enabled=True, preset_id=preset.id,
                              expected_version=preset.row_version, operation_id="chain-models", prompt_routes=routes)
    ready(preset)
    assert repo.get_preset(service, preset.id)["prompt_routes"] == {"edit": "active", "refine": str(ids[1])}
    async def preview(text, key):
        return await bot.submit_preview(service, preset.id, positive=text, negative="水印", mode="r18",
                                        image=b"fixture", expected_version=preset.row_version, operation_id=key)
    tid = asyncio.run(preview("【编辑】保持眼睛【补全】蓝围巾", "preview-both"))
    edit_only = send("9003", "【编辑】保持眼睛", 12)
    initial = repo.task_for_worker(edit_only)
    assert initial["prompt_status"] == "waiting" and initial["prompt_profile_id"] is None
    with sessions.begin() as session:
        session.get(BotDrawingSettingsRow, service).active_prompt_profile_id = ids[1]
    calls = []
    async def generate(_, profile, revision, text, intent, **kwargs):
        calls.append((profile, revision, text, kwargs["refinement"]))
        outputs = {"positive": text + "!", "negative": text + "-"}
        return outputs["positive"], outputs["negative"], outputs
    runner = SimpleNamespace(repository=repo, prompt_model=SimpleNamespace(expand_drawing=generate),
                             _fail_unsubmitted=AsyncMock())
    asyncio.run(DrawingTaskRunner._expand_prompt(runner, tid))
    assert calls == [(ids[0], 1, "保持眼睛", False), (ids[1], 1, "蓝围巾", True)]
    assert actual(tid) == [{"positive": "保持眼睛!", "negative": "水印\n保持眼睛-"},
                           {"positive": "quality\n蓝围巾!", "negative": "水印\n蓝围巾-"}]
    assert repo.get_task(service, tid)["stage_prompts"]["refine"]["model"] == "1 · model1"
    asyncio.run(DrawingTaskRunner._expand_prompt(runner, edit_only))
    runner._fail_unsubmitted.assert_not_awaited()
    assert calls[2:] == [(ids[0], 1, "保持眼睛", False)]
    assert actual(edit_only)[1] == {"positive": "quality", "negative": ""}
    repo.finish_stage_prompt(tid, "edit", ids[0], 1, {"positive": "stale retry", "negative": ""})
    assert actual(tid)[0]["positive"] == "保持眼睛!"
    # A resumed worker has to finish only the stage still missing its result.
    partial = asyncio.run(preview("保持眼睛【补全】蓝围巾", "preview-resume"))
    repo.begin_prompt_expansion(partial)
    repo.finish_stage_prompt(partial, "edit", ids[1], 1, {"positive": "已整理", "negative": ""})
    calls.clear()
    asyncio.run(DrawingTaskRunner._expand_prompt(runner, partial))
    assert calls == [(ids[1], 1, "蓝围巾", True)]
    assert actual(partial)[0]["positive"] == "已整理"
    refine_only = asyncio.run(preview("【补全】蓝围巾", "preview-refine-only"))
    assert repo.task_for_worker(refine_only)["edit_prompt_profile_id"] is None
    calls.clear()
    asyncio.run(DrawingTaskRunner._expand_prompt(runner, refine_only))
    assert calls == [(ids[1], 1, "蓝围巾", True)]
    assert actual(refine_only)[0]["positive"] == ""


def verify_intermediate_media(sessions, cipher, service, peer, task_id):
    from hashlib import sha256
    from io import BytesIO
    from tempfile import TemporaryDirectory
    from PIL import Image
    from al1s.adapters.postgres.bot_drawing_models import BotDrawingTaskRow, BotDrawingGroupModeRow
    from al1s.adapters.postgres.bot_drawing_repository import BotDrawingRepository
    from al1s.bot_drawing.media import DrawingMediaStore
    from al1s.bot_drawing.moderation import MODEL_REVISION, POLICY_VERSION
    from al1s.bot_drawing.runner import DrawingTaskRunner

    repo = BotDrawingRepository(sessions, cipher=cipher)
    assert not repo.get_task(service, task_id)["capture_intermediate"]
    with sessions.begin() as session:
        row = session.get(BotDrawingTaskRow, task_id)
        row.capture_intermediate, row.generation_status = True, "running"
        session.get(BotDrawingGroupModeRow, (service, row.target_id)).mode = "green"
        version = row.row_version
    with TemporaryDirectory() as folder:
        store = DrawingMediaStore(Path(folder))
        outputs = {}
        for kind, color in (("output", "red"), ("intermediate", "green")):
            buf = BytesIO()
            Image.new("RGB", (3, 5), color).save(buf, format="PNG")
            body = buf.getvalue()
            reservation = dict(size=len(body), checksum=sha256(body).hexdigest(), intermediate=kind == "intermediate")
            version = repo.reserve_output(task_id, expected_version=version, **reservation)
            assert repo.reserve_output(task_id, expected_version=version, **reservation) == version
            outputs[kind] = store.put(task_id, kind, body)
        final, stage = outputs["output"], outputs["intermediate"]
        repo.transition(task_id, "running", "succeeded", expected_version=version,
            output_reference=final[0], intermediate_reference=stage[0], intermediate_audit_status="block",
            intermediate_audit_sha256=stage[1], intermediate_audit_model_revision=MODEL_REVISION,
            intermediate_audit_policy_version=POLICY_VERSION)
        with sessions.begin() as session:
            row = session.get(BotDrawingTaskRow, task_id)
            row.audit_status, row.audit_sha256 = "allow", final[1]
            row.audit_model_revision, row.audit_policy_version = MODEL_REVISION, POLICY_VERSION
        detail = repo.get_task(service, task_id)
        assert detail["has_image"] and not detail["has_intermediate_image"]
        assert repo.preview_media(service, task_id) == final
        with pytest.raises(ValueError, match="drawing_media_unavailable"):
            repo.preview_media(service, task_id, intermediate=True)
        with pytest.raises(ValueError, match="drawing_task_not_found"):
            repo.preview_media(peer, task_id, intermediate=True)
        with sessions.begin() as session:
            session.get(BotDrawingGroupModeRow, (service, "123")).mode = "r18"
        assert repo.preview_media(service, task_id, intermediate=True) == stage
        assert repo.media_usage(service)["media_used_bytes"] > 0
        with sessions.begin() as session:
            session.get(BotDrawingTaskRow, task_id).deletion_state = "deleting"
        DrawingTaskRunner._delete_history_media(SimpleNamespace(repository=repo, media=store), task_id)
        assert repo.media_usage(service)["media_used_bytes"] == 0
        assert not any(Path(folder).rglob("*.png"))


def verify_numbered_commands(sessions, cipher, service, local, online):
    """Exercise QQ admission on disposable data without starting workers or sending messages."""
    from al1s.adapters.postgres.bot_drawing_models import (
        BotDrawingGroupModeRow, BotDrawingPresetRow, BotDrawingSettingsRow, BotDrawingTaskRow,
    )
    from al1s.adapters.postgres.bot_drawing_repository import BotDrawingRepository
    from al1s.api.bot_drawing import OnlinePresetWrite
    from al1s.bot_drawing.service import DrawingService

    repo = BotDrawingRepository(sessions, cipher=cipher)
    with sessions.begin() as session:
        session.get(BotDrawingPresetRow, online).number = 1
        session.get(BotDrawingGroupModeRow, (service, "123")).restrict_workflows = False
    write = OnlinePresetWrite(name="seven", number=7, model_id="gpt-image-2.6-flare",
                              enabled=True, secret_input="isolated-fixture")
    seven = UUID(repo.save_online_preset(service, write, preset_id=None, expected_version=0,
                                        operation_id="online-seven")["id"])
    with pytest.raises(ValueError, match="drawing_preset_number_duplicate"):
        repo.save_online_preset(service, write.model_copy(update={"name": "duplicate"}),
                                preset_id=None, expected_version=0, operation_id="duplicate")
    bot = DrawingService(repo, None, None, None, SimpleNamespace(wake=lambda: None))
    row = SimpleNamespace(service_id=service, event_url=None)
    client = Mock()
    client.post.return_value = {"user_id": 99}

    def send(message_id, cmd, expected):
        event = {"post_type": "message", "message_type": "group", "self_id": 99, "user_id": 456,
                 "group_id": 123, "time": int(time.time()), "message_id": message_id,
                 "message": [{"type": "text", "data": {"text": cmd + " blue sky"}}]}
        assert asyncio.run(bot.accept(row, client, event))
        with sessions.begin() as session:
            task = session.execute(select(BotDrawingTaskRow).where(
                BotDrawingTaskRow.source_message_id == str(message_id))).scalar_one()
            assert task.preset_id == expected
            task.generation_status = "succeeded"

    for i, (cmd, expected) in enumerate([("/wf", local), ("/wf1", local),
                                          ("/gpt", online), ("/gpt1", online)], start=10):
        send(i, cmd, expected)
    with sessions.begin() as session:
        session.get(BotDrawingSettingsRow, service).default_online_preset_id = seven
    for i, (cmd, expected) in enumerate([("/gpt", seven), ("/gpt7", seven),
                                          ("/gpt1", online), ("/wf1", local)], start=20):
        send(i, cmd, expected)

def test_stage_result_survives_row_lock_without_recalling_provider(monkeypatch):
    from threading import Event
    from unittest.mock import AsyncMock
    from al1s.adapters.postgres.bot_models import BotServiceRow
    from al1s.adapters.postgres.bot_drawing_models import (
        BotDrawingTaskRow, BotDrawingPresetRow, BotDrawingRevisionRow, BotDrawingSettingsRow,
        BotDrawingPromptProfileRow, BotDrawingPromptRevisionRow, BotDrawingScopeRow)
    from al1s.adapters.postgres.bot_drawing_repository import BotDrawingRepository
    from al1s.bot_drawing.runner import DrawingTaskRunner

    fixture, config = isolated_database(monkeypatch, "AL1S_DRAWING_LOCK_DATABASE_URL", "al1s_drawing_lock_test")
    command.upgrade(config, "head")
    engine = create_engine(fixture.url, connect_args={"options": "-c lock_timeout=100ms"})
    sessions = sessionmaker(engine, expire_on_commit=False)
    repo = BotDrawingRepository(sessions)
    service, preset, profile = uuid4(), uuid4(), uuid4()
    with sessions.begin() as s:
        s.add(BotServiceRow(id=service, kind="onebot_gateway", name="lock-fixture", enabled=True, row_version=1))
        s.flush()
        s.add(BotDrawingSettingsRow(service_id=service, enabled=True, row_version=1, applied_version=1))
        s.add(BotDrawingPresetRow(id=preset, service_id=service, number=12, name="test", normalized_name="test",
                                  kind="image_edit", engine="comfy", enabled=True, current_revision=1, row_version=1))
        s.flush()
        s.add(BotDrawingScopeRow(service_id=service, group_id="123"))
        s.add(BotDrawingPromptProfileRow(id=profile, service_id=service, name="test", normalized_name="test",
                                         current_revision=1, row_version=1))
        s.add(BotDrawingRevisionRow(service_id=service, preset_id=preset, revision=1, manifest=[],
                                    snapshot_hash="a" * 64, adapter_version="fixture", validation_state="ready"))
        s.flush()
        s.add(BotDrawingPromptRevisionRow(service_id=service, profile_id=profile, revision=1, model_id="mock",
                                          adapter_kind="fixture"))

    async def exercise(release_after):
        tid = uuid4()
        with sessions.begin() as s:
            s.add(BotDrawingTaskRow(id=tid, service_id=service, operation="draw", origin="qq", scope_kind="qq_group",
                target_id="123", sender_id="456", bot_self_id="99", source_message_id=str(release_after),
                preset_id=preset, preset_revision=1, prompt_profile_id=profile, prompt_profile_revision=1,
                dependency_signature="fixture", endpoint_key="fixture", prompt_id=uuid4(), wish_text="fixture",
                prompt_status="waiting", prompt_workflow_name="fixture", generation_status="queued",
                stage_prompts={"edit": {"positive": "already saved"}, "refine": {"input": "blue", "model": "mock",
                    "positive": None, "negative": ""}}))
        release = Event()
        conflicts = []
        def on_error(ctx):
            if getattr(ctx.original_exception, "sqlstate", None) == "55P03":
                conflicts.append(True)
                if len(conflicts) >= release_after:
                    release.set()
        event.listen(engine, "handle_error", on_error)
        with engine.connect() as holder:
            async def generate(*args, **kwargs):
                holder.execute(select(BotDrawingTaskRow.id).where(BotDrawingTaskRow.id == tid).with_for_update())
                return "blue coat", "", {"positive": "blue coat", "negative": ""}
            model = SimpleNamespace(expand_drawing=AsyncMock(side_effect=generate))
            runner = SimpleNamespace(repository=repo, prompt_model=model, _fail_unsubmitted=AsyncMock())
            work = asyncio.create_task(DrawingTaskRunner._expand_prompt(runner, tid))
            try:
                observed = await asyncio.to_thread(release.wait, 7)
                holder.rollback()
                await asyncio.wait_for(work, timeout=6)
                assert observed
            finally:
                holder.rollback()
                event.remove(engine, "handle_error", on_error)
            assert model.expand_drawing.await_count == 1
            runner._fail_unsubmitted.assert_not_awaited()
        row = repo.task_for_worker(tid)
        assert row["stage_prompts"]["edit"]["positive"] == "already saved"
        assert not row["prompt_transport_started"]
        if release_after == 1:
            assert row["prompt_status"] == "ready" and row["stage_prompts"]["refine"]["positive"] == "blue coat"
        else:
            assert row["error_code"] == "drawing_prompt_save_busy"
            assert (row["generation_status"], row["cleanup_status"], row["send_status"], row["reply_kind"]) == (
                "failed", "done", "ready", "failure_notice")
    try:
        asyncio.run(exercise(1))
        asyncio.run(exercise(4))
    finally:
        engine.dispose()
        fixture.dispose()
