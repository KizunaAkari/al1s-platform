"""Add the remaining image-search engines without enabling existing connections."""

import sqlalchemy as sa
from alembic import op

revision = "20261117_0083"
down_revision = "20261116_0082"
branch_labels = None
depends_on = None

NEW_ENGINES = ("iqdb", "baidu", "bing", "yandex", "google")


def upgrade():
    for engine in NEW_ENGINES:
        op.add_column("bot_image_search_settings", sa.Column(f"{engine}_enabled", sa.Boolean(), nullable=False, server_default=sa.false()))
    op.drop_constraint("ck_image_search_command_engine", "bot_image_search_commands", type_="check")
    op.create_check_constraint("ck_image_search_command_engine", "bot_image_search_commands",
                               "engine IN ('lens','saucenao','tracemoe','iqdb','baidu','bing','yandex','google')")


def downgrade():
    connection = op.get_bind()
    connection.execute(sa.text("LOCK TABLE bot_image_search_settings, bot_image_search_commands IN ACCESS EXCLUSIVE MODE"))
    if connection.execute(sa.text("SELECT 1 FROM bot_image_search_commands WHERE engine IN ('iqdb','baidu','bing','yandex','google') LIMIT 1")).first():
        raise RuntimeError("image_search_engines_require_forward_recovery")
    if connection.execute(sa.text("SELECT 1 FROM bot_image_search_settings WHERE iqdb_enabled OR baidu_enabled OR bing_enabled OR yandex_enabled OR google_enabled LIMIT 1")).first():
        raise RuntimeError("image_search_engines_require_forward_recovery")
    op.drop_constraint("ck_image_search_command_engine", "bot_image_search_commands", type_="check")
    op.create_check_constraint("ck_image_search_command_engine", "bot_image_search_commands", "engine IN ('lens','saucenao','tracemoe')")
    for engine in reversed(NEW_ENGINES):
        op.drop_column("bot_image_search_settings", f"{engine}_enabled")
