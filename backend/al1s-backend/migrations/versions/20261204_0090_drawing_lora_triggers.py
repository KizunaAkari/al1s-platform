"""Remember administrator-selected trigger words per drawing service and LoRA file."""
from alembic import op
import sqlalchemy as sa

revision = "20261204_0090"
down_revision = "20261203_0089"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("bot_drawing_lora_triggers",
        sa.Column("service_id", sa.Uuid(), sa.ForeignKey("bot_drawing_settings.service_id", ondelete="CASCADE"), primary_key=True),
        sa.Column("lora_name", sa.String(512), primary_key=True),
        sa.Column("words", sa.String(512), nullable=False),
        sa.Column("row_version", sa.Integer(), nullable=False),
        sa.CheckConstraint("row_version > 0", name="ck_drawing_lora_trigger_version"))


def downgrade():
    conn = op.get_bind()
    conn.execute(sa.text("LOCK TABLE bot_drawing_lora_triggers IN ACCESS EXCLUSIVE MODE"))
    if conn.scalar(sa.text("SELECT EXISTS (SELECT FROM bot_drawing_lora_triggers)")):
        raise RuntimeError("drawing_lora_trigger_settings_present")
    op.drop_table("bot_drawing_lora_triggers")
