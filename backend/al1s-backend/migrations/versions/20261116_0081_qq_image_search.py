"""Add independent QQ image-search settings and group scopes."""

import sqlalchemy as sa
from alembic import op

revision = "20261116_0081"
down_revision = "20261112_0080"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table(
        "bot_image_search_settings",
        sa.Column(
            "service_id",
            sa.Uuid(),
            sa.ForeignKey("bot_services.id", ondelete="CASCADE"),
            primary_key=True,
        ),
        sa.Column("enabled", sa.Boolean(), nullable=False, server_default=sa.false()),
        sa.Column("allow_private", sa.Boolean(), nullable=False, server_default=sa.false()),
        sa.Column("event_ws_url", sa.String(1024)),
        sa.Column("lens_enabled", sa.Boolean(), nullable=False, server_default=sa.true()),
        sa.Column("saucenao_enabled", sa.Boolean(), nullable=False, server_default=sa.true()),
        sa.Column("tracemoe_enabled", sa.Boolean(), nullable=False, server_default=sa.true()),
        sa.Column("strict_consensus", sa.Boolean(), nullable=False, server_default=sa.true()),
        sa.Column("max_results", sa.Integer(), nullable=False, server_default="3"),
        sa.Column("cooldown_seconds", sa.Integer(), nullable=False, server_default="30"),
        sa.Column("row_version", sa.Integer(), nullable=False, server_default="1"),
        sa.CheckConstraint("row_version > 0", name="ck_image_search_version"),
        sa.CheckConstraint("max_results BETWEEN 1 AND 10", name="ck_image_search_max_results"),
        sa.CheckConstraint("cooldown_seconds BETWEEN 0 AND 3600", name="ck_image_search_cooldown"),
    )
    op.create_table(
        "bot_image_search_scopes",
        sa.Column(
            "service_id",
            sa.Uuid(),
            sa.ForeignKey("bot_image_search_settings.service_id", ondelete="CASCADE"),
            primary_key=True,
        ),
        sa.Column("group_id", sa.String(20), primary_key=True),
    )


def downgrade():
    if op.get_bind().execute(sa.text("SELECT 1 FROM bot_image_search_settings LIMIT 1")).first():
        raise RuntimeError("image_search_settings_require_forward_recovery")
    op.drop_table("bot_image_search_scopes")
    op.drop_table("bot_image_search_settings")
