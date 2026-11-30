"""Persist encrypted browser cookies for image search."""

import sqlalchemy as sa
from alembic import op

revision = "20261117_0085"
down_revision = "20261117_0084"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table(
        "bot_image_search_browser_cookies",
        sa.Column("service_id", sa.Uuid(), sa.ForeignKey("bot_services.id", ondelete="CASCADE"), primary_key=True),
        sa.Column("secret_id", sa.Uuid(), sa.ForeignKey("encrypted_secrets.id")),
        sa.Column("row_version", sa.Integer(), nullable=False, server_default="1"),
    )
    op.create_index("ix_bot_image_search_browser_cookies_secret_id", "bot_image_search_browser_cookies", ["secret_id"])


def downgrade():
    connection = op.get_bind()
    connection.execute(sa.text("LOCK TABLE bot_image_search_browser_cookies IN ACCESS EXCLUSIVE MODE"))
    if connection.execute(sa.text("SELECT 1 FROM bot_image_search_browser_cookies WHERE secret_id IS NOT NULL LIMIT 1")).first():
        raise RuntimeError("image_search_cookies_require_forward_recovery")
    op.drop_table("bot_image_search_browser_cookies")
