"""Retain deleted drawing presets for existing tasks."""

import sqlalchemy as sa
from alembic import op

revision = "20261201_0086"
down_revision = "20261117_0085"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("bot_drawing_presets", sa.Column("deleted_at", sa.DateTime(timezone=True)))
    op.drop_constraint("uq_drawing_preset_number", "bot_drawing_presets", type_="unique")
    op.drop_constraint("uq_drawing_preset_name", "bot_drawing_presets", type_="unique")
    op.create_index("uq_drawing_preset_number_active", "bot_drawing_presets", ["service_id", "number"],
                    unique=True, postgresql_where=sa.text("deleted_at IS NULL"))
    op.create_index("uq_drawing_preset_name_active", "bot_drawing_presets", ["service_id", "normalized_name"],
                    unique=True, postgresql_where=sa.text("deleted_at IS NULL"))


def downgrade():
    connection = op.get_bind()
    connection.execute(sa.text("LOCK TABLE bot_drawing_presets IN ACCESS EXCLUSIVE MODE"))
    if connection.execute(sa.text("SELECT 1 FROM bot_drawing_presets WHERE deleted_at IS NOT NULL LIMIT 1")).first():
        raise RuntimeError("drawing_deleted_presets_require_forward_recovery")
    op.drop_index("uq_drawing_preset_name_active", table_name="bot_drawing_presets")
    op.drop_index("uq_drawing_preset_number_active", table_name="bot_drawing_presets")
    op.create_unique_constraint("uq_drawing_preset_name", "bot_drawing_presets", ["service_id", "normalized_name"])
    op.create_unique_constraint("uq_drawing_preset_number", "bot_drawing_presets", ["service_id", "number"])
    op.drop_column("bot_drawing_presets", "deleted_at")
