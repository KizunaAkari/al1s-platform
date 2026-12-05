import unicodedata
from datetime import UTC, datetime
from types import SimpleNamespace
from uuid import UUID, uuid4

from sqlalchemy import and_, delete, exists, func, or_, select

from al1s.adapters.postgres.bot_drawing_models import (
    BotDrawingLoraTriggerRow,
    BotDrawingPromptProfileRow, BotDrawingPromptRevisionRow, BotDrawingRevisionRow, BotDrawingSettingsRow, BotDrawingTaskRow,
)
from al1s.adapters.postgres.meme_base import fingerprint
from al1s.adapters.postgres.notification_models import EncryptedSecretRow
from al1s.bot_ai.drawing_inference import split_stage_prompt
from al1s.bot_drawing.workflow import active_refinement_lora
from al1s.bot_ai.settings import ADAPTERS
from al1s.meme_workshop.contracts import CommandSource


class DrawingPromptRepository:
    @staticmethod
    def _prompt_view(profile, revision):
        return {"id": str(profile.id), "name": profile.name, "row_version": profile.row_version,
                "revision": revision.revision, "adapter_kind": revision.adapter_kind,
                "model_id": revision.model_id, "base_url": revision.base_url,
                "network_mode": revision.network_mode, "secret_configured": revision.secret_id is not None}

    def list_prompt_models(self, service_id):
        with self.sessions() as session:
            self._service(session, service_id)
            settings = session.get(BotDrawingSettingsRow, service_id)
            if settings is None:
                return {"items": [], "active_id": None, "selection_version": 0}
            rows = session.execute(select(BotDrawingPromptProfileRow, BotDrawingPromptRevisionRow)
                .join(BotDrawingPromptRevisionRow,
                    (BotDrawingPromptRevisionRow.profile_id == BotDrawingPromptProfileRow.id)
                    & (BotDrawingPromptRevisionRow.revision == BotDrawingPromptProfileRow.current_revision))
                .where(BotDrawingPromptProfileRow.service_id == service_id,
                       BotDrawingPromptProfileRow.deleted_at.is_(None))
                .order_by(BotDrawingPromptProfileRow.created_at, BotDrawingPromptProfileRow.id).limit(21)).all()
            if len(rows) > 20:
                raise ValueError("drawing_prompt_catalog_invalid")
            return {"items": [self._prompt_view(profile, revision) for profile, revision in rows],
                    "active_id": str(settings.active_prompt_profile_id) if settings.active_prompt_profile_id else None,
                    "selection_version": settings.prompt_selection_version}

    @staticmethod
    def check_stage_profiles(session, service_id, routes):
        ids = {value for value in (routes.edit, routes.refine) if isinstance(value, UUID)}
        if ids and ids != set(session.scalars(select(BotDrawingPromptProfileRow.id).where(
                BotDrawingPromptProfileRow.service_id == service_id, BotDrawingPromptProfileRow.id.in_(ids),
                BotDrawingPromptProfileRow.deleted_at.is_(None)))):
            raise ValueError("drawing_prompt_model_unconfigured")

    @staticmethod
    def configure_stage_prompts(session, settings, revision, task, text, workflow_name):
        edit, refine = split_stage_prompt(text, allow_partial=True) or (text.strip(), "")
        routes = revision.prompt_routes()
        selections = {}
        for stage, value in (("edit", edit), ("refine", refine)):
            route = routes[stage]
            if value and route != "direct":
                selections[stage] = settings.active_prompt_profile_id if route == "active" else UUID(route)
        profiles = {}
        if selections:
            rows = session.execute(select(BotDrawingPromptProfileRow, BotDrawingPromptRevisionRow)
                .join(BotDrawingPromptRevisionRow, and_(
                    BotDrawingPromptProfileRow.id == BotDrawingPromptRevisionRow.profile_id,
                    BotDrawingPromptProfileRow.current_revision == BotDrawingPromptRevisionRow.revision))
                .where(BotDrawingPromptProfileRow.service_id == task.service_id,
                       BotDrawingPromptProfileRow.deleted_at.is_(None),
                       BotDrawingPromptProfileRow.id.in_(set(selections.values())),
                       BotDrawingPromptRevisionRow.secret_id.is_not(None))).all()
            profiles = {profile.id: (profile, version) for profile, version in rows}
            if profiles.keys() != set(selections.values()):
                raise ValueError("drawing_prompt_model_unconfigured")
        task.stage_prompts = {}
        for stage, value in (("edit", edit), ("refine", refine)):
            model = None
            if stage in selections:
                profile, version = profiles[selections[stage]]
                if stage == "edit":
                    task.edit_prompt_profile_id, task.edit_prompt_profile_revision = profile.id, version.revision
                else:
                    task.prompt_profile_id, task.prompt_profile_revision = profile.id, version.revision
                model = f"{profile.name} · {version.model_id}"
            task.stage_prompts[stage] = {"input": value, "model": model,
                                         "positive": None if model else value, "negative": ""}
        filename = active_refinement_lora(revision.execution_template, revision.bindings)
        if filename:
            pref = session.get(BotDrawingLoraTriggerRow, (task.service_id, filename))
            if pref and pref.words:
                task.stage_prompts["refine"]["trigger_words"] = pref.words
        task.wish_text = text if selections else None
        task.positive, task.prompt_workflow_name = text, workflow_name
        task.intent_mode = "wish" if selections else "direct"
        task.prompt_status = "waiting" if selections else "ready"

    def _prune_prompt_revisions(self, session, profile):
        revision = BotDrawingPromptRevisionRow
        used = exists(select(BotDrawingTaskRow.id).where(or_(
            and_(BotDrawingTaskRow.prompt_profile_id == revision.profile_id,
                 BotDrawingTaskRow.prompt_profile_revision == revision.revision),
            and_(BotDrawingTaskRow.edit_prompt_profile_id == revision.profile_id,
                 BotDrawingTaskRow.edit_prompt_profile_revision == revision.revision))))
        query = select(BotDrawingPromptRevisionRow.revision, BotDrawingPromptRevisionRow.secret_id).where(
            BotDrawingPromptRevisionRow.profile_id == profile.id, ~used)
        if profile.deleted_at is None:
            query = query.where(BotDrawingPromptRevisionRow.revision != profile.current_revision)
        rows = session.execute(query.limit(100)).all()
        if rows:
            session.execute(delete(BotDrawingPromptRevisionRow).where(
                BotDrawingPromptRevisionRow.profile_id == profile.id,
                BotDrawingPromptRevisionRow.revision.in_([row.revision for row in rows])))
            session.flush()
            secret_ids = list({row.secret_id for row in rows if row.secret_id is not None})
            if secret_ids:
                from al1s.adapters.postgres.secret_repository import PostgresSecretRepository
                PostgresSecretRepository(session).delete_many_if_unreferenced(secret_ids)
        if profile.deleted_at is not None and not session.scalar(select(exists(
                select(BotDrawingPromptRevisionRow.profile_id).where(BotDrawingPromptRevisionRow.profile_id == profile.id)))):
            referenced = session.scalar(select(exists(select(BotDrawingRevisionRow.preset_id).where(or_(
                BotDrawingRevisionRow.edit_prompt_profile_id == profile.id,
                BotDrawingRevisionRow.refine_prompt_profile_id == profile.id)))))
            if not referenced:
                session.delete(profile)

    def save_prompt_model(self, service_id, data, *, profile_id, expected_version, operation_id):
        if self.cipher is None:
            raise ValueError("drawing_prompt_model_unconfigured")
        name = unicodedata.normalize("NFKC", data.name).strip()
        if not name or len(name) > 32 or any(not char.isprintable() for char in name):
            raise ValueError("drawing_prompt_name_invalid")
        if data.adapter_kind not in ADAPTERS["chat"]:
            raise ValueError("drawing_prompt_adapter_invalid")
        serialized = data.model_dump(mode="json")
        serialized["secret_input"] = (self.cipher.fingerprint(data.secret_input.get_secret_value())
                                      if data.secret_input else None)
        digest = fingerprint({"profile": str(profile_id) if profile_id else None,
                              "provider": serialized, "expected": expected_version})
        key = self.mutation_key("drawing_prompt_model", service_id, operation_id)
        with self.sessions.begin() as session:
            self.lock(session)
            replay = self.replay(session, key, digest)
            if replay is not None:
                return replay
            self._service(session, service_id)
            settings = session.get(BotDrawingSettingsRow, service_id, with_for_update=True)
            if settings is None:
                raise ValueError("drawing_settings_unavailable")
            duplicate = session.scalar(select(BotDrawingPromptProfileRow.id).where(
                BotDrawingPromptProfileRow.service_id == service_id,
                BotDrawingPromptProfileRow.normalized_name == name.casefold(),
                BotDrawingPromptProfileRow.deleted_at.is_(None),
                BotDrawingPromptProfileRow.id != profile_id if profile_id is not None else True))
            if duplicate is not None:
                raise ValueError("drawing_prompt_name_duplicate")
            if profile_id is None:
                if expected_version != 0:
                    raise ValueError("drawing_prompt_conflict")
                count = session.scalar(select(func.count()).select_from(BotDrawingPromptProfileRow).where(
                    BotDrawingPromptProfileRow.service_id == service_id,
                    BotDrawingPromptProfileRow.deleted_at.is_(None))) or 0
                if count >= 20:
                    raise ValueError("drawing_prompt_limit")
                profile = BotDrawingPromptProfileRow(id=uuid4(), service_id=service_id, name=name,
                    normalized_name=name.casefold(), current_revision=1, row_version=1)
                session.add(profile)
                session.flush([profile])
                old = None
            else:
                profile = session.get(BotDrawingPromptProfileRow, profile_id, with_for_update=True)
                if (profile is None or profile.service_id != service_id or profile.deleted_at is not None
                        or profile.row_version != expected_version):
                    raise ValueError("drawing_prompt_conflict")
                old = session.get(BotDrawingPromptRevisionRow, (profile.id, profile.current_revision))
                if old is None:
                    raise ValueError("drawing_prompt_catalog_invalid")
                profile.name, profile.normalized_name = name, name.casefold()
                profile.row_version += 1
                profile.updated_at = datetime.now(UTC)
            secret_id = old.secret_id if old is not None else None
            if data.clear_secret:
                secret_id = None
            elif data.secret_input:
                secret = EncryptedSecretRow(id=uuid4(), purpose=f"bot-drawing:{service_id}:prompt",
                    ciphertext=self.cipher.encrypt(data.secret_input.get_secret_value()),
                    key_id=self.cipher.key_id, row_version=1)
                session.add(secret)
                session.flush([secret])
                secret_id = secret.id
            values = (data.adapter_kind, data.model_id.strip(), data.base_url.strip(),
                      data.network_mode or "direct", secret_id)
            previous = ((old.adapter_kind, old.model_id, old.base_url, old.network_mode, old.secret_id)
                        if old is not None else None)
            if old is None or values != previous:
                if old is not None:
                    profile.current_revision += 1
                revision = BotDrawingPromptRevisionRow(profile_id=profile.id, revision=profile.current_revision,
                    service_id=service_id, adapter_kind=values[0], model_id=values[1], base_url=values[2],
                    network_mode=values[3], secret_id=values[4])
                session.add(revision)
            else:
                revision = old
            session.flush()
            self._prune_prompt_revisions(session, profile)
            result = self._prompt_view(profile, revision)
            self.add_mutation(session, key, digest, result, bot_service_id=service_id)
            return result

    def activate_prompt_model(self, service_id, profile_id, *, expected_version, operation_id):
        key = self.mutation_key("drawing_prompt_select", service_id, operation_id)
        digest = fingerprint({"profile": str(profile_id) if profile_id else None, "expected": expected_version})
        with self.sessions.begin() as session:
            self.lock(session)
            replay = self.replay(session, key, digest)
            if replay is not None:
                return replay
            self._service(session, service_id)
            settings = session.get(BotDrawingSettingsRow, service_id, with_for_update=True)
            if settings is None or settings.prompt_selection_version != expected_version:
                raise ValueError("drawing_prompt_conflict")
            if profile_id is not None:
                profile = session.get(BotDrawingPromptProfileRow, profile_id)
                if profile is None or profile.service_id != service_id or profile.deleted_at is not None:
                    raise ValueError("drawing_prompt_not_found")
            settings.active_prompt_profile_id = profile_id
            settings.prompt_selection_version += 1
            result = {"active_id": str(profile_id) if profile_id else None,
                      "selection_version": settings.prompt_selection_version}
            self.add_mutation(session, key, digest, result, bot_service_id=service_id)
            return result

    def delete_prompt_model(self, service_id, profile_id, *, expected_version, operation_id):
        key = self.mutation_key("drawing_prompt_delete", service_id, operation_id)
        digest = fingerprint({"profile": str(profile_id), "expected": expected_version})
        with self.sessions.begin() as session:
            self.lock(session)
            replay = self.replay(session, key, digest)
            if replay is not None:
                return replay
            self._service(session, service_id)
            settings = session.get(BotDrawingSettingsRow, service_id, with_for_update=True)
            profile = session.get(BotDrawingPromptProfileRow, profile_id, with_for_update=True)
            if (settings is None or profile is None or profile.service_id != service_id
                    or profile.deleted_at is not None or profile.row_version != expected_version):
                raise ValueError("drawing_prompt_conflict")
            if settings.active_prompt_profile_id == profile_id:
                settings.active_prompt_profile_id = None
                settings.prompt_selection_version += 1
            profile.deleted_at = datetime.now(UTC)
            profile.row_version += 1
            session.flush()
            self._prune_prompt_revisions(session, profile)
            result = {"deleted": True, "active_id": str(settings.active_prompt_profile_id)
                      if settings.active_prompt_profile_id else None,
                      "selection_version": settings.prompt_selection_version}
            self.add_mutation(session, key, digest, result, bot_service_id=service_id)
            return result

    def prompt_credentials(self, service_id, profile_id, revision):
        with self.sessions() as session:
            row = session.execute(select(BotDrawingPromptRevisionRow, EncryptedSecretRow)
                .outerjoin(EncryptedSecretRow, EncryptedSecretRow.id == BotDrawingPromptRevisionRow.secret_id)
                .where(BotDrawingPromptRevisionRow.service_id == service_id,
                       BotDrawingPromptRevisionRow.profile_id == profile_id,
                       BotDrawingPromptRevisionRow.revision == revision)).one_or_none()
            if row is None or row[1] is None or self.cipher is None:
                raise ValueError("drawing_prompt_model_unconfigured")
            provider, secret = row
            details = SimpleNamespace(adapter_kind=provider.adapter_kind, model_id=provider.model_id,
                base_url=provider.base_url, network_mode=provider.network_mode)
            return details, self.cipher.decrypt(secret.ciphertext, secret.key_id)

    def begin_prompt_expansion(self, task_id):
        with self.sessions.begin() as session:
            self.lock(session)
            task = session.get(BotDrawingTaskRow, task_id, with_for_update=True)
            if (task is None or (task.generation_status != "queued" and not
                    (task.endpoint_key == "openai-images" and task.generation_status == "submitting"))
                    or task.cancel_requested):
                raise ValueError("drawing_task_conflict")
            if task.origin != "admin_preview":
                source = CommandSource(message_id=task.source_message_id, scope_kind=task.scope_kind,
                                       target_id=task.target_id, sender_id=task.sender_id)
                self._allowed(session, task.service_id, source, require_applied=False)
            if task.stage_prompts is not None:
                if task.prompt_status not in {"waiting", "working"}:
                    raise ValueError("drawing_task_conflict")
                if task.prompt_status == "waiting":
                    task.prompt_status, task.processing_stage = "working", "prompting"
                    task.row_version += 1
                return task.stage_prompts
            if split_stage_prompt(task.positive or "", stored=True):
                workflow = session.get(BotDrawingRevisionRow, (task.preset_id, task.preset_revision))
                if not workflow or not (workflow.bindings or {}).get("secondary_positive"):
                    raise ValueError("drawing_stage_unsupported")
            if task.prompt_status == "working" and task.prompt_profile_id is not None:
                return task.prompt_profile_id, task.prompt_profile_revision
            if task.prompt_status != "waiting" or not task.wish_text:
                raise ValueError("drawing_task_conflict")
            settings = session.get(BotDrawingSettingsRow, task.service_id, with_for_update=True)
            profile = (session.get(BotDrawingPromptProfileRow, settings.active_prompt_profile_id)
                       if settings and settings.active_prompt_profile_id is not None else None)
            if profile is None or profile.deleted_at is not None or profile.service_id != task.service_id:
                raise ValueError("drawing_prompt_model_unconfigured")
            revision = session.get(BotDrawingPromptRevisionRow, (profile.id, profile.current_revision))
            if revision is None or revision.secret_id is None:
                raise ValueError("drawing_prompt_model_unconfigured")
            task.prompt_profile_id, task.prompt_profile_revision = profile.id, revision.revision
            task.prompt_status, task.processing_stage = "working", "prompting"
            task.row_version += 1
            return profile.id, revision.revision

    def finish_stage_prompt(self, task_id, stage, profile_id, revision, result):
        with self.sessions.begin() as session:
            task = session.get(BotDrawingTaskRow, task_id, with_for_update=True)
            if (task is None or task.cancel_requested or task.generation_status != "queued"
                    or task.prompt_status not in {"working", "ready"} or not task.stage_prompts):
                raise ValueError("drawing_task_conflict")
            pinned = ((task.edit_prompt_profile_id, task.edit_prompt_profile_revision) if stage == "edit"
                      else (task.prompt_profile_id, task.prompt_profile_revision))
            if pinned != (profile_id, revision) or stage not in task.stage_prompts:
                raise ValueError("drawing_task_conflict")
            current = task.stage_prompts[stage]
            if not current["model"]:
                raise ValueError("drawing_task_conflict")
            if current["positive"] is not None:
                return
            task.stage_prompts = {**task.stage_prompts, stage: {
                **current, "positive": result["positive"], "negative": result["negative"]}}
            if all(item["positive"] is not None for item in task.stage_prompts.values()):
                task.prompt_status, task.processing_stage = "ready", "preparing_resources"
            task.row_version += 1

    def finish_prompt_expansion(self, task_id, profile_id, revision, positive, negative,
                                model_prompt_output=None):
        if (not isinstance(positive, str) or not positive.strip() or not isinstance(negative, str)
                or len(positive) + len(negative) > 2000):
            raise ValueError("drawing_wish_invalid")
        if (model_prompt_output is not None and (not isinstance(model_prompt_output, dict)
                or set(model_prompt_output) != {"positive", "negative"}
                or not isinstance(model_prompt_output["positive"], str)
                or not isinstance(model_prompt_output["negative"], str)
                or model_prompt_output["positive"] != positive
                or model_prompt_output["negative"] not in negative)):
            raise ValueError("drawing_wish_invalid")
        with self.sessions.begin() as session:
            task = session.get(BotDrawingTaskRow, task_id, with_for_update=True)
            if (task is None or (task.generation_status != "queued" and not
                    (task.endpoint_key == "openai-images" and task.generation_status == "submitting")) or task.cancel_requested
                    or task.prompt_status != "working" or task.prompt_profile_id != profile_id
                    or task.prompt_profile_revision != revision):
                raise ValueError("drawing_task_conflict")
            stages = split_stage_prompt(task.positive or "", stored=True)
            if stages:
                positive = f"【编辑】{stages[0]}\n【补全】{positive}"
                if model_prompt_output is None or len(positive) + len(negative) > 2000:
                    raise ValueError("drawing_wish_invalid")
                try:
                    split_stage_prompt(positive, stored=True)
                except ValueError as error:
                    raise ValueError("drawing_wish_invalid") from error
                negative = task.negative or ""
            task.positive, task.negative = positive, negative
            task.model_prompt_output = model_prompt_output
            task.prompt_status = "ready"
            task.processing_stage = "preparing_online" if task.endpoint_key == "openai-images" else "preparing_resources"
            task.row_version += 1
