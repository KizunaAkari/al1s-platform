"""Retain the first decoded image for new two-stage local edits."""

from alembic import op
import sqlalchemy as sa

revision = "20261202_0088"
down_revision = "20261202_0087"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("bot_drawing_tasks", sa.Column("capture_intermediate", sa.Boolean(),
                  nullable=False, server_default=sa.false()))
    for key, kind in (
        ("reference", sa.String(512)), ("sha256", sa.String(64)), ("bytes", sa.BigInteger()),
        ("audit_status", sa.String(16)), ("audit_sha256", sa.String(64)),
        ("audit_model_revision", sa.String(64)), ("audit_policy_version", sa.String(64)),
    ):
        op.add_column("bot_drawing_tasks", sa.Column("intermediate_" + key, kind))


def downgrade():
    bind = op.get_bind()
    bind.execute(sa.text("LOCK TABLE bot_drawing_tasks IN ACCESS EXCLUSIVE MODE"))
    if bind.execute(sa.text("SELECT 1 FROM bot_drawing_tasks WHERE intermediate_bytes IS NOT NULL LIMIT 1")).first():
        raise RuntimeError("drawing_intermediate_media_present")
    for key in ("reference", "sha256", "bytes", "audit_status", "audit_sha256",
                "audit_model_revision", "audit_policy_version"):
        op.drop_column("bot_drawing_tasks", "intermediate_" + key)
    op.drop_column("bot_drawing_tasks", "capture_intermediate")
