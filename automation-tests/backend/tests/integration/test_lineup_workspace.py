from uuid import uuid4

import pytest
from alembic import command
from alembic.config import Config
from sqlalchemy import text

from al1s.app.config import get_settings
from tests.integration.execution_support import engine as engine

pytestmark = pytest.mark.integration


def test_migration_refuses_to_discard_new_batch_data(engine, monkeypatch):
    task_id = uuid4()
    # Seed the schema owned by this migration. Current runtime services use
    # tables introduced after this historical downgrade boundary.
    with engine.begin() as connection:
        assert connection.scalar(text("SELECT version_num FROM alembic_version")) == "20261001_0051"
        connection.execute(text("""
            INSERT INTO task_requests
                (id, idempotency_key, request_hash, name, task_type, lifecycle_status,
                 source_module, logical_content_id, parameters, timeout_seconds, max_retries,
                 record_video, row_version)
            VALUES (:id, :key, repeat('a', 64), 'Saved batch', 'batch', 'active',
                    'lineup_batch', :key, '{}', 30, 0, false, 1)
        """), {"id": task_id, "key": str(task_id)})
        connection.execute(text("""
            INSERT INTO lineup_batches (task_id, item_count, model_version, options)
            VALUES (:id, 1, 'fixture', '{}')
        """), {"id": task_id})

    monkeypatch.setenv("AL1S_DATABASE_URL", engine.url.render_as_string(hide_password=False))
    get_settings.cache_clear()
    try:
        with pytest.raises(RuntimeError, match="Cannot discard saved lineup batches"):
            command.downgrade(Config("alembic.ini"), "20260929_0050")
        with engine.begin() as connection:
            assert connection.scalar(text("SELECT version_num FROM alembic_version")) == "20261001_0051"
            assert connection.scalar(text("""
                SELECT b.item_count FROM lineup_batches b JOIN task_requests t ON t.id = b.task_id
                WHERE b.task_id = :id
            """), {"id": task_id}) == 1
            connection.execute(text("DELETE FROM lineup_batches WHERE task_id = :id"), {"id": task_id})
            connection.execute(text("DELETE FROM task_requests WHERE id = :id"), {"id": task_id})
    finally:
        get_settings.cache_clear()
