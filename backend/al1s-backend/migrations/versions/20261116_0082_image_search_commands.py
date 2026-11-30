"""Add per-engine image-search trigger commands, preserving existing aliases."""

import sqlalchemy as sa
from alembic import op

revision = "20261116_0082"
down_revision = "20261116_0081"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table(
        "bot_image_search_commands",
        sa.Column("service_id", sa.Uuid(), sa.ForeignKey("bot_image_search_settings.service_id", ondelete="CASCADE"), primary_key=True),
        sa.Column("engine", sa.String(16), primary_key=True),
        sa.Column("command", sa.String(32), primary_key=True),
        sa.CheckConstraint("engine IN ('lens','saucenao','tracemoe')", name="ck_image_search_command_engine"),
        sa.CheckConstraint("char_length(command) BETWEEN 2 AND 32 AND command LIKE '/%'", name="ck_image_search_command_length"),
    )
    commands = sa.table("bot_image_search_commands", sa.column("service_id", sa.Uuid()),
                        sa.column("engine", sa.String()), sa.column("command", sa.String()))
    settings = sa.table("bot_image_search_settings", sa.column("service_id", sa.Uuid()))
    for engine in ("lens", "saucenao", "tracemoe"):
        for command in ("/搜图", "/鱼鱼找鸡"):
            op.get_bind().execute(sa.insert(commands).from_select(
                ["service_id", "engine", "command"],
                sa.select(settings.c.service_id, sa.literal(engine), sa.literal(command)),
            ))


def downgrade():
    if op.get_bind().execute(sa.text("SELECT 1 FROM bot_image_search_commands LIMIT 1")).first():
        raise RuntimeError("image_search_commands_require_forward_recovery")
    op.drop_table("bot_image_search_commands")
