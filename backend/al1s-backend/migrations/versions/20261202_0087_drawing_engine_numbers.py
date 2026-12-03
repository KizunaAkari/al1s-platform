"""Number active drawing presets independently for each engine."""

import sqlalchemy as sa
from alembic import op

revision = "20261202_0087"
down_revision = "20261201_0086"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("bot_drawing_settings", sa.Column("next_online_number", sa.Integer(),
                  nullable=False, server_default="1"))
    op.create_check_constraint("ck_drawing_next_online_number", "bot_drawing_settings", "next_online_number > 0")
    op.drop_index("uq_drawing_preset_number_active", table_name="bot_drawing_presets")
    op.create_index("uq_drawing_preset_number_active", "bot_drawing_presets", ["service_id", "engine", "number"],
                    unique=True, postgresql_where=sa.text("deleted_at IS NULL"))


def downgrade():
    connection = op.get_bind()
    connection.execute(sa.text("LOCK TABLE bot_drawing_presets IN ACCESS EXCLUSIVE MODE"))
    if connection.execute(sa.text("SELECT 1 FROM bot_drawing_presets WHERE deleted_at IS NULL "
                                  "GROUP BY service_id, number HAVING count(*) > 1 LIMIT 1")).first():
        raise RuntimeError("drawing_engine_numbers_overlap")
    op.drop_index("uq_drawing_preset_number_active", table_name="bot_drawing_presets")
    op.create_index("uq_drawing_preset_number_active", "bot_drawing_presets", ["service_id", "number"],
                    unique=True, postgresql_where=sa.text("deleted_at IS NULL"))
    op.drop_column("bot_drawing_settings", "next_online_number")
