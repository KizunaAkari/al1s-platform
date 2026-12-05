import os
import sys
from datetime import UTC, datetime, timedelta
from pathlib import Path
from uuid import uuid4

import pytest
from alembic import command
from alembic.config import Config
from sqlalchemy import MetaData, Table, create_engine, event, func, insert, select, text
from sqlalchemy.engine import make_url
from sqlalchemy.orm import sessionmaker


def test_image_search_commands_migration_and_persistence():
    url = os.environ.get("AL1S_IMAGE_SEARCH_TEST_DATABASE_URL")
    if not url:
        pytest.skip("requires the isolated image-search PostgreSQL deployment fixture")
    parsed = make_url(url)
    assert parsed.host == "127.0.0.1" and parsed.database == "al1s_image_search_test"
    assert os.environ.get("AL1S_IMAGE_SEARCH_ISOLATED") == "1"
    root = Path(os.environ.get("AL1S_IMAGE_SEARCH_TEST_ROOT", "/app"))
    sys.path.insert(0, str(root))
    os.environ["AL1S_DATABASE_URL"] = url
    from al1s.app.config import get_settings
    get_settings.cache_clear()
    engine = create_engine(url)
    with engine.connect() as connection:
        assert connection.scalar(text("SELECT count(*) FROM information_schema.tables WHERE table_schema='public'")) == 0
    config = Config(str(root / "alembic.ini"))
    config.set_main_option("script_location", str(root / "migrations"))
    command.upgrade(config, "head")
    with engine.connect() as connection:
        assert connection.scalar(text("SELECT version_num FROM alembic_version")) == "20261204_0090"
        assert connection.scalar(text("SELECT count(*) FROM bot_image_search_commands")) == 0
    command.downgrade(config, "20261116_0081")
    legacy_settings = Table("bot_image_search_settings", MetaData(), autoload_with=engine)

    from al1s.adapters.postgres.bot_image_search_models import (
        BotImageSearchBrowserCookiesRow,
        BotImageSearchCommandRow,
        BotImageSearchModelRow,
        BotImageSearchScopeRow,
        BotImageSearchSettingsRow,
    )
    from al1s.adapters.postgres.bot_image_search_repository import (
        ENGINES,
        BotImageSearchRepository,
    )
    from al1s.adapters.postgres.bot_models import BotServiceRow
    from al1s.adapters.postgres.freqtrade_models import (
        FreqtradeSettingsRow,
        FreqtradeWordRow,
    )
    from al1s.adapters.postgres.meme_base import fingerprint
    from al1s.adapters.postgres.meme_models import (
        MemeAliasRow,
        MemeMutationRow,
        MemeTemplateRow,
    )
    from al1s.adapters.postgres.quant_models import QuantCommandRow, QuantSettingsRow
    from al1s.meme_workshop.contracts import CommandSource

    sessions = sessionmaker(engine, expire_on_commit=False)
    new_flags = {f"{name}_enabled": False for name in ENGINES[3:]}
    new_commands = {name: [] for name in ENGINES[3:]}
    service, peer = uuid4(), uuid4()
    original = {"enabled": True, "allow_private": False, "event_ws_url": "ws://bot.test:3001",
                "lens_enabled": False, "saucenao_enabled": True, "tracemoe_enabled": True,
                "strict_consensus": True, "max_results": 3, "cooldown_seconds": 30, "groups": ["333333"]}
    repository = BotImageSearchRepository(sessions)
    old_operation = "before-migration-pending"
    with sessions.begin() as session:
        session.add_all([BotServiceRow(id=service, kind="onebot_gateway", name="search-fixture"),
                         BotServiceRow(id=peer, kind="onebot_gateway", name="other-fixture")])
        session.flush()
        session.execute(insert(legacy_settings).values(service_id=service, row_version=4,
                        **{k: v for k, v in original.items() if k != "groups"}))
        session.execute(insert(legacy_settings).values(service_id=peer, row_version=1))
        session.flush()
        session.add(BotImageSearchScopeRow(service_id=service, group_id="333333"))
        session.add(MemeMutationRow(key=repository.mutation_key("image-search-settings", service, old_operation),
                    request_sha256=fingerprint({"settings": original, "version": 3}),
                    bot_service_id=service, result={**original, "row_version": 4},
                    expires_at=datetime.now(UTC) + timedelta(days=1)))
    command.upgrade(config, "head")
    command.upgrade(config, "head")
    statements = []
    listener = lambda _c, _cursor, statement, *_args: statements.append(statement)
    event.listen(engine, "before_cursor_execute", listener)
    migrated = repository.get_settings(service)
    event.remove(engine, "before_cursor_execute", listener)
    assert len(statements) == 4
    assert migrated == {**original, **new_flags, "row_version": 4,
                        "commands": {**new_commands, **{name: ["/搜图", "/鱼鱼找鸡"] for name in ("lens", "saucenao", "tracemoe")}}}
    with sessions() as session:
        assert session.scalar(select(func.count()).select_from(BotImageSearchCommandRow)) == 12
    replay = repository.save_settings(service, original, expected_version=3, operation_id=old_operation)
    assert replay == {**original, "row_version": 4}
    assert repository.get_settings(service)["commands"] == migrated["commands"]

    # Legacy model/Cookie rows remain mapped for supported database upgrades.
    assert BotImageSearchModelRow.__tablename__ == "bot_image_search_models"
    assert BotImageSearchBrowserCookiesRow.__tablename__ == "bot_image_search_browser_cookies"

    value = {**original, "commands": {"lens": [], "saucenao": ["／ＦＩＮＤ"], "tracemoe": ["/find"]}}
    saved = repository.save_settings(service, value, expected_version=4, operation_id="configure-shared")
    assert saved["commands"] == {**new_commands, "lens": [], "saucenao": ["/find"], "tracemoe": ["/find"]}
    assert saved["row_version"] == 5 and saved["lens_enabled"] is False
    assert repository.save_settings(service, value, expected_version=4, operation_id="configure-shared") == saved
    with pytest.raises(ValueError, match="idempotency_conflict"):
        repository.save_settings(service, {**value, "max_results": 4}, expected_version=4, operation_id="configure-shared")
    with pytest.raises(ValueError, match="image_search_settings_conflict"):
        repository.save_settings(service, value, expected_version=4, operation_id="stale-edit")
    legacy = repository.save_settings(service, {**original, "cooldown_seconds": 31}, expected_version=5, operation_id="legacy-client")
    assert legacy["commands"] == saved["commands"] and legacy["row_version"] == 6
    assert repository.get_settings(peer)["commands"] == migrated["commands"]
    source = CommandSource(message_id="1", scope_kind="qq_group", target_id="333333", sender_id="222222")
    assert repository.allowed(service, source)["commands"] == saved["commands"]
    assert repository.allowed(peer, source) is None
    assert repository.allowed(service, CommandSource(message_id="2", scope_kind="qq_group", target_id="999999", sender_id="222222")) is None
    statements.clear()
    event.listen(engine, "before_cursor_execute", listener)
    snapshots = repository.command_snapshots()
    event.remove(engine, "before_cursor_execute", listener)
    assert len(statements) == 1 and snapshots[service] == frozenset({"/find"})
    template = uuid4()
    now = datetime.now(UTC)
    with sessions.begin() as session:
        session.add(MemeTemplateRow(id=template, name="conflict-fixture", engine_kind="petpet", enabled=True,
                                   random_enabled=False, row_version=1, created_at=now, updated_at=now))
        session.flush()
        session.add(MemeAliasRow(normalized_alias="/reserved", template_id=template, is_primary=True))
    with pytest.raises(ValueError, match="image_search_command_conflict"):
        repository.save_settings(service, {**value, "commands": {"lens": [], "saucenao": ["/reserved"], "tracemoe": ["/find"]}}, expected_version=6, operation_id="conflict")
    with sessions.begin() as session:
        session.add(QuantSettingsRow(service_id=service))
        session.add(FreqtradeSettingsRow(service_id=service, initial_cash=1000, fee=0,
                    reply_interval_seconds=10, max_active_accounts=5, idle_seconds=300, row_version=1))
        session.flush()
        session.add(QuantCommandRow(service_id=service, action="balance", keyword="/stocks", normalized_keyword="/stocks"))
        session.add(FreqtradeWordRow(service_id=service, action="balance", keyword="/coins", normalized_keyword="/coins"))
    for word in ("/stocks", "/coins"):
        with pytest.raises(ValueError, match="image_search_command_conflict"):
            repository.save_settings(service, {**value, "commands": {"lens": [], "saucenao": [word], "tracemoe": ["/find"]}}, expected_version=6, operation_id=word)
    assert repository.get_settings(service)["row_version"] == 6
    disabled = repository.save_settings(service, {**value, "enabled": False}, expected_version=6, operation_id="disable")
    assert disabled["row_version"] == 7
    assert repository.command_snapshots()[service] == frozenset({"/find"})
    assert repository.allowed(service, source) is None
    expanded = {**original, "enabled": False, **{f"{name}_enabled": True for name in ENGINES[3:]},
                "commands": {**disabled["commands"], **{name: [f"/{name}"] for name in ENGINES[3:]}}}
    all_saved = repository.save_settings(service, expanded, expected_version=7, operation_id="add-five-engines")
    assert all_saved["row_version"] == 8
    legacy_commands = {"lens": [], "saucenao": ["/legacy"], "tracemoe": ["/find"]}
    legacy_edit = repository.save_settings(service, {**original, "commands": legacy_commands}, expected_version=8, operation_id="old-client-edit")
    for name in ENGINES[3:]:
        assert legacy_edit[f"{name}_enabled"] and legacy_edit["commands"][name] == [f"/{name}"]
    legacy_no_commands = repository.save_settings(service, original, expected_version=9, operation_id="old-client-settings")
    assert legacy_no_commands["commands"] == legacy_edit["commands"]
    with pytest.raises(RuntimeError, match="image_search_engines_require_forward_recovery"):
        command.downgrade(config, "20261116_0082")
    with pytest.raises(RuntimeError, match="forward_recovery"):
        command.downgrade(config, "20261116_0081")
    with sessions.begin() as session:
        row = session.get(BotImageSearchSettingsRow, service)
        session.delete(row)
    with sessions() as session:
        assert session.scalar(select(func.count()).select_from(BotImageSearchCommandRow)
                              .where(BotImageSearchCommandRow.service_id == service)) == 0
        assert session.scalar(select(func.count()).select_from(BotImageSearchCommandRow)
                              .where(BotImageSearchCommandRow.service_id == peer)) == 6
    empty = repository.get_settings(service)
    assert empty["commands"] == {name: [] for name in ENGINES}
    assert not any(empty[f"{name}_enabled"] for name in ENGINES)
    empty.pop("row_version")
    added = repository.save_settings(service, {**empty, "saucenao_enabled": True,
        "commands": {"lens": [], "saucenao": ["/new"], "tracemoe": []}}, expected_version=0, operation_id="add-engine")
    assert added["commands"]["saucenao"] == ["/new"] and not added["enabled"]
    removed = repository.save_settings(service, empty, expected_version=1, operation_id="remove-engine")
    assert not any(removed["commands"].values())
    assert repository.get_settings(peer)["commands"] == migrated["commands"]
    with sessions.begin() as session:
        session.delete(session.get(BotImageSearchSettingsRow, service))
    identities = [uuid4() for _ in range(99)]
    with sessions.begin() as session:
        session.add_all(BotServiceRow(id=identity, kind="onebot_gateway", name=f"scale-{index}") for index, identity in enumerate(identities))
        session.flush()
        session.add_all(BotImageSearchSettingsRow(service_id=identity) for identity in identities)
        session.flush()
        session.add_all(BotImageSearchCommandRow(service_id=identity, engine=name, command=f"/scale-{index}")
                        for identity in identities for name in ENGINES for index in range(10))
    statements.clear()
    event.listen(engine, "before_cursor_execute", listener)
    snapshots = repository.command_snapshots()
    event.remove(engine, "before_cursor_execute", listener)
    assert len(statements) == 1 and len(snapshots) == 100
    assert all(len(snapshots[identity]) == 10 for identity in identities)
    engine.dispose()
