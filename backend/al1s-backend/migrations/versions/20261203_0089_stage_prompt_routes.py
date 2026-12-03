"""Configure prompt processing independently for both drawing stages."""
from alembic import op
import sqlalchemy as sa
from sqlalchemy.dialects.postgresql import JSONB

revision = "20261203_0089"
down_revision = "20261202_0088"
branch_labels = None
depends_on = None

PRESETS = "bot_drawing_preset_revisions"
TASKS = "bot_drawing_tasks"


def upgrade():
    op.execute("UPDATE bot_drawing_preset_revisions SET validation_state = 'ready' "
               "WHERE validation_state = 'needs_preview' AND dependency_manifest IS NOT NULL "
               "AND dependency_signature IS NOT NULL")
    for stage in ("edit", "refine"):
        profile = stage + "_prompt_profile_id"
        op.add_column(PRESETS, sa.Column(stage + "_prompt_enabled", sa.Boolean(), nullable=False,
                                         server_default=sa.false()))
        op.add_column(PRESETS, sa.Column(profile, sa.Uuid()))
        op.create_foreign_key("fk_drawing_revision_" + stage + "_profile", PRESETS,
                              "bot_drawing_prompt_profiles", ["service_id", profile], ["service_id", "id"])
        op.create_index("ix_drawing_revision_" + stage + "_profile", PRESETS, [profile],
                        postgresql_where=sa.text(profile + " IS NOT NULL"))
    op.add_column(TASKS, sa.Column("stage_prompts", JSONB(none_as_null=True)))
    op.add_column(TASKS, sa.Column("edit_prompt_profile_id", sa.Uuid()))
    op.add_column(TASKS, sa.Column("edit_prompt_profile_revision", sa.Integer()))
    op.create_foreign_key("fk_drawing_task_edit_prompt_revision", TASKS, "bot_drawing_prompt_profile_revisions",
                          ["service_id", "edit_prompt_profile_id", "edit_prompt_profile_revision"],
                          ["service_id", "profile_id", "revision"])
    op.create_check_constraint("ck_drawing_task_edit_prompt_revision", TASKS,
                               "(edit_prompt_profile_id IS NULL) = (edit_prompt_profile_revision IS NULL)")
    op.create_index("ix_drawing_task_refine_prompt", TASKS, ["prompt_profile_id", "prompt_profile_revision"],
                    postgresql_where=sa.text("prompt_profile_id IS NOT NULL"))
    op.create_index("ix_drawing_task_edit_prompt", TASKS, ["edit_prompt_profile_id", "edit_prompt_profile_revision"],
                    postgresql_where=sa.text("edit_prompt_profile_id IS NOT NULL"))


def downgrade():
    conn = op.get_bind()
    conn.execute(sa.text("LOCK TABLE bot_drawing_preset_revisions, bot_drawing_tasks IN ACCESS EXCLUSIVE MODE"))
    if conn.scalar(sa.text("SELECT EXISTS(SELECT FROM bot_drawing_tasks WHERE stage_prompts IS NOT NULL) OR "
                           "EXISTS(SELECT FROM bot_drawing_preset_revisions WHERE edit_prompt_enabled OR refine_prompt_enabled)")):
        raise RuntimeError("drawing_stage_routes_present")
    op.execute("UPDATE bot_drawing_preset_revisions SET validation_state = 'needs_preview' "
               "WHERE execution_template IS NOT NULL AND validation_state = 'ready' AND validated_at IS NOT NULL "
               "AND measured_peak_bytes IS NULL AND dependency_signature IS NOT NULL")
    op.drop_index("ix_drawing_task_refine_prompt", table_name=TASKS)
    for name in ("stage_prompts", "edit_prompt_profile_revision", "edit_prompt_profile_id"):
        op.drop_column(TASKS, name)
    for stage in ("edit", "refine"):
        op.drop_column(PRESETS, stage + "_prompt_profile_id")
        op.drop_column(PRESETS, stage + "_prompt_enabled")
