"""Add independently configured AI supplemental search."""

import sqlalchemy as sa
from alembic import op

revision = "20261117_0084"
down_revision = "20261117_0083"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table(
        "bot_image_search_models",
        sa.Column("service_id", sa.Uuid(), sa.ForeignKey("bot_services.id", ondelete="CASCADE"), primary_key=True),
        sa.Column("enabled", sa.Boolean(), nullable=False, server_default=sa.false()),
        sa.Column("adapter_kind", sa.String(40), nullable=False),
        sa.Column("model_id", sa.String(200), nullable=False),
        sa.Column("base_url", sa.String(1024), nullable=False, server_default=""),
        sa.Column("network_mode", sa.String(16), nullable=False, server_default="direct"),
        sa.Column("secret_id", sa.Uuid(), sa.ForeignKey("encrypted_secrets.id")),
        sa.Column("row_version", sa.Integer(), nullable=False, server_default="1"),
        sa.CheckConstraint("row_version > 0", name="ck_image_search_model_version"),
    )
    op.create_index("ix_bot_image_search_models_secret_id", "bot_image_search_models", ["secret_id"])


def downgrade():
    connection = op.get_bind()
    connection.execute(sa.text("LOCK TABLE bot_image_search_models IN ACCESS EXCLUSIVE MODE"))
    if connection.execute(sa.text("SELECT 1 FROM bot_image_search_models LIMIT 1")).first():
        raise RuntimeError("image_search_ai_requires_forward_recovery")
    op.drop_table("bot_image_search_models")
