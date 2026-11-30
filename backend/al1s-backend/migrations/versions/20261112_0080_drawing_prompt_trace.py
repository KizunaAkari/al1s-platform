"""Preserve drawing inputs and submitted prompt snapshots."""

import sqlalchemy as sa
from alembic import op
from sqlalchemy.dialects.postgresql import JSONB

revision = "20261112_0080"
down_revision = "20261110_0079"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("bot_drawing_tasks", sa.Column("prompt_input", JSONB(none_as_null=True)))
    op.add_column("bot_drawing_tasks", sa.Column("model_prompt_output", JSONB(none_as_null=True)))
    op.add_column("bot_drawing_tasks", sa.Column("submitted_prompt", JSONB(none_as_null=True)))


def downgrade():
    if op.get_bind().execute(sa.text(
            "SELECT 1 FROM bot_drawing_tasks WHERE prompt_input IS NOT NULL "
            "OR model_prompt_output IS NOT NULL OR submitted_prompt IS NOT NULL LIMIT 1")).first():
        raise RuntimeError("drawing_prompt_trace_requires_forward_recovery")
    op.drop_column("bot_drawing_tasks", "submitted_prompt")
    op.drop_column("bot_drawing_tasks", "model_prompt_output")
    op.drop_column("bot_drawing_tasks", "prompt_input")
