from datetime import UTC, datetime
from uuid import uuid4

import pytest
from sqlalchemy import MetaData, Table, create_engine, text
from sqlalchemy.orm import Session, sessionmaker
from tests.integration.maa_support import clean_maa_tables as clean_maa_tables
from tests.integration.maa_support import engine as engine

from al1s.adapters.postgres.maa_unit_of_work import MaaSqlAlchemyUnitOfWork
from al1s.app.config import get_settings
from al1s.execution.definitions import canonical_manifest_hash
from al1s.infrastructure.readiness import ReadinessResult
from al1s.maa.script_command_service import MaaScriptCommandService

pytestmark = pytest.mark.integration


class Ready:
    def check(self) -> ReadinessResult:
        return ReadinessResult(ready=True, dependencies={})

    def close(self) -> None:
        pass


def seed(engine):
    now = datetime.now(UTC)
    app, target, source, version = [uuid4() for _ in range(4)]
    with engine.begin() as connection:
        metadata = MetaData()
        applications = Table("maa_applications", metadata, autoload_with=connection)
        scripts = Table("maa_scripts", metadata, autoload_with=connection)
        versions = Table("maa_script_versions", metadata, autoload_with=connection)
        connection.execute(
            applications.insert(),
            dict(
                id=app,
                package_name="com.test.refs",
                display_name="refs",
                created_at=now,
                updated_at=now,
                row_version=1,
            ),
        )
        connection.execute(
            scripts.insert(),
            [
                dict(
                    id=script_id,
                    application_id=app,
                    name=str(script_id),
                    normalized_name=str(script_id),
                    script_type="module_process",
                    status="active",
                    created_at=now,
                    updated_at=now,
                    row_version=1,
                )
                for script_id in (target, source)
            ],
        )
        seed_versions(connection, scripts, versions, source, target, version, now)
    return target, source, version


def seed_versions(connection, scripts, versions, source, target, version, now):
    base = {
        "version": 2,
        "script_type": "module_process",
        "cleanup_on_finish": False,
        "target": {"application_package": "com.test.refs"},
    }
    target_version = uuid4()
    for script_id, version_id, step in (
        (target, target_version, {"action": "wait", "seconds": 1}),
        (
            source,
            version,
            {
                "action": "wait",
                "seconds": 1,
                "failure_retry": {
                    "enabled": True,
                    "process_script_id": str(target),
                    "max_retries": 1,
                },
            },
        ),
    ):
        manifest = {**base, "steps": [step]}
        connection.execute(
            versions.insert(),
            dict(
                id=version_id,
                script_id=script_id,
                revision=1,
                schema_version=2,
                created_at=now,
                manifest=manifest,
                manifest_hash=canonical_manifest_hash(manifest),
            )
        )
    connection.execute(
        scripts.update()
        .where(scripts.c.id == target)
        .values(
            current_version_id=target_version,
        )
    )
    connection.execute(
        scripts.update()
        .where(scripts.c.id == source)
        .values(
            candidate_version_id=version,
            current_version_id=version,
        )
    )


def commands(engine):
    factory = sessionmaker(engine)
    return MaaScriptCommandService(lambda: MaaSqlAlchemyUnitOfWork(factory))


def remove(service, script_id, key="delete-ref-test"):
    return service.delete_script(
        script_id=script_id, expected_row_version=1, idempotency_key=key, correlation_id=uuid4()
    )


def test_upgrade_backfills_existing_versions(engine, monkeypatch):
    from alembic import command
    from alembic.config import Config

    from al1s.adapters.postgres.maa_reference_queries import script_referrers

    name = f"al1s_maa_backfill_{uuid4().hex}"
    admin = engine.execution_options(isolation_level="AUTOCOMMIT")
    with admin.connect() as connection:
        connection.execute(text(f'CREATE DATABASE "{name}"'))
    historical = create_engine(engine.url.set(database=name))
    try:
        with monkeypatch.context() as environment:
            environment.setenv(
                "AL1S_DATABASE_URL", historical.url.render_as_string(hide_password=False)
            )
            get_settings.cache_clear()
            config = Config("alembic.ini")
            command.upgrade(config, "20260909_0024")
            target, source, _ = seed(historical)
            expected = [{"script_id": str(source), "name": str(source), "step_indices": [1]}]
            for revision in ("20260910_0025", "head"):
                command.upgrade(config, revision)
                with Session(historical) as session:
                    assert script_referrers(session, target, after_id=None, limit=50) == expected
    finally:
        historical.dispose()
        get_settings.cache_clear()
        with admin.connect() as connection:
            connection.execute(text(f'DROP DATABASE "{name}"'))
