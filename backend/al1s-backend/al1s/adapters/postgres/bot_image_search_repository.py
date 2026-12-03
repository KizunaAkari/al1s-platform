import re
import unicodedata
from typing import Any
from urllib.parse import urlsplit
from uuid import UUID

from sqlalchemy import delete, select
from sqlalchemy.orm import Session

from al1s.adapters.postgres.bot_image_search_models import (
    BotImageSearchCommandRow,
    BotImageSearchScopeRow,
    BotImageSearchSettingsRow,
)
from al1s.adapters.postgres.bot_models import BotConfigVersionRow, BotServiceRow
from al1s.adapters.postgres.freqtrade_models import FreqtradeWordRow
from al1s.adapters.postgres.meme_base import MemeRepositoryBase, fingerprint
from al1s.adapters.postgres.meme_models import MemeAliasRow, MemeSettingsRow
from al1s.adapters.postgres.meme_settings import QqConnection
from al1s.adapters.postgres.notification_models import EncryptedSecretRow
from al1s.adapters.postgres.quant_models import QuantCommandRow
from al1s.meme_workshop.contracts import CommandSource

ENGINES = ("lens", "saucenao", "tracemoe", "iqdb", "baidu", "bing", "yandex", "google")
LEGACY_ENGINES = ENGINES[:3]
DEFAULT_COMMANDS = ("/搜图", "/鱼鱼找鸡")


def normalize_commands(value: object) -> dict[str, list[str]]:
    if not isinstance(value, dict) or set(value) not in (set(LEGACY_ENGINES), set(ENGINES)):
        raise ValueError("image_search_commands_invalid")
    result = {}
    for engine in ENGINES:
        if engine not in value:
            continue
        words = value[engine]
        if not isinstance(words, list) or len(words) > 10 or any(not isinstance(x, str) for x in words):
            raise ValueError("image_search_commands_invalid")
        normalized = [unicodedata.normalize("NFKC", word).strip().casefold() for word in words]
        if any(not re.fullmatch(r"/[^\s/\\\[\]\x00-\x1f]{1,31}", word) for word in normalized):
            raise ValueError("image_search_commands_invalid")
        if any(re.fullmatch(r"/(?:wf|gpt)\d*|/(?:pp|p2p)[0-9]{0,9}|/tag", word) for word in normalized):
            raise ValueError("image_search_command_conflict")
        result[engine] = sorted(set(normalized))
    return result


def _commands(session: Session, service_id: UUID) -> dict[str, list[str]]:
    rows = session.execute(select(BotImageSearchCommandRow.engine, BotImageSearchCommandRow.command)
                           .where(BotImageSearchCommandRow.service_id == service_id)
                           .order_by(BotImageSearchCommandRow.engine, BotImageSearchCommandRow.command)
                           .limit(81)).all()
    if len(rows) > 80:
        raise ValueError("image_search_commands_invalid")
    return {engine: [word for kind, word in rows if kind == engine] for engine in ENGINES}


def _record(row: BotImageSearchSettingsRow | None, groups: list[str],
            commands: dict[str, list[str]] | None = None) -> dict[str, Any]:
    return {
        "enabled": row.enabled if row else False,
        "allow_private": row.allow_private if row else False,
        "event_ws_url": row.event_ws_url if row else None,
        **{f"{engine}_enabled": getattr(row, f"{engine}_enabled") if row else False for engine in ENGINES},
        "strict_consensus": row.strict_consensus if row else True,
        "max_results": row.max_results if row else 3,
        "cooldown_seconds": row.cooldown_seconds if row else 30,
        "row_version": row.row_version if row else 0,
        "groups": groups,
        "commands": commands if commands is not None else {engine: [] for engine in ENGINES},
    }


class BotImageSearchRepository(MemeRepositoryBase):


    @staticmethod
    def _service(session: Session, service_id: UUID) -> BotServiceRow:
        service = session.get(BotServiceRow, service_id)
        if service is None or service.deleted_at is not None or service.kind != "onebot_gateway":
            raise ValueError("qq_bot_not_found")
        return service

    def get_settings(self, service_id: UUID) -> dict[str, Any]:
        with self.sessions() as session:
            self._service(session, service_id)
            row = session.get(BotImageSearchSettingsRow, service_id)
            groups = (
                list(
                    session.scalars(
                        select(BotImageSearchScopeRow.group_id)
                        .where(BotImageSearchScopeRow.service_id == service_id)
                        .order_by(BotImageSearchScopeRow.group_id)
                    ).all()
                )
                if row
                else []
            )
            return _record(row, groups, _commands(session, service_id) if row else None)

    def save_settings(
        self, service_id: UUID, values: dict[str, Any], *, expected_version: int, operation_id: str
    ) -> dict[str, Any]:
        groups = values["groups"]
        if (
            not isinstance(groups, list)
            or len(groups) > 100
            or any(
                not isinstance(x, str) or not re.fullmatch(r"[1-9][0-9]{0,19}", x) for x in groups
            )
            or len(set(groups)) != len(groups)
        ):
            raise ValueError("image_search_groups_invalid")
        event_url = values.get("event_ws_url") or None
        if event_url:
            try:
                parsed = urlsplit(event_url)
                port = parsed.port
            except ValueError as error:
                raise ValueError("image_search_event_url_invalid") from error
            if (
                len(event_url) > 1024
                or parsed.scheme not in {"ws", "wss"}
                or not parsed.hostname
                or parsed.username
                or parsed.password
                or parsed.query
                or parsed.fragment
                or port == 0
            ):
                raise ValueError("image_search_event_url_invalid")
        commands = normalize_commands(values["commands"]) if values.get("commands") is not None else None
        payload = {**values, "event_ws_url": event_url, "groups": sorted(groups)}
        if commands is not None:
            payload["commands"] = commands
        else:
            payload.pop("commands", None)
        digest = fingerprint({"settings": payload, "version": expected_version})
        key = self.mutation_key("image-search-settings", service_id, operation_id)
        with self.sessions.begin() as session:
            self.lock(session)
            self._service(session, service_id)
            previous_result = self.replay(session, key, digest)
            if previous_result is not None:
                return previous_result
            row = session.get(BotImageSearchSettingsRow, service_id, with_for_update=True)
            if expected_version != (row.row_version if row else 0):
                raise ValueError("image_search_settings_conflict")
            existing_commands = _commands(session, service_id) if row else {
                engine: list(DEFAULT_COMMANDS) if engine in LEGACY_ENGINES else [] for engine in ENGINES}
            desired_commands = {**existing_commands, **(commands or {})}
            flags = {engine: values.get(f"{engine}_enabled", getattr(row, f"{engine}_enabled") if row else False) for engine in ENGINES}
            if values["enabled"] and (not event_url or not any(flags.values())):
                raise ValueError("image_search_settings_incomplete")
            if values["enabled"] and any(flags[engine] and not desired_commands[engine] for engine in ENGINES):
                raise ValueError("image_search_commands_required")
            words = {word for items in desired_commands.values() for word in items}
            if words:
                conflict = session.execute(select(
                    select(MemeAliasRow.normalized_alias).where(MemeAliasRow.normalized_alias.in_(words)).exists(),
                    select(QuantCommandRow.action).where(QuantCommandRow.service_id == service_id,
                        QuantCommandRow.normalized_keyword.in_(words)).exists(),
                    select(FreqtradeWordRow.action).where(FreqtradeWordRow.service_id == service_id,
                        FreqtradeWordRow.normalized_keyword.in_(words)).exists(),
                )).one()
                if any(conflict):
                    raise ValueError("image_search_command_conflict")
            if row is None:
                row = BotImageSearchSettingsRow(service_id=service_id, row_version=1)
                session.add(row)
            else:
                row.row_version += 1
            for name in (
                "enabled",
                "allow_private",
                *(f"{engine}_enabled" for engine in ENGINES),
                "strict_consensus",
                "max_results",
                "cooldown_seconds",
            ):
                if name in values:
                    setattr(row, name, values[name])
            row.event_ws_url = event_url
            session.flush()
            previous = set(
                session.scalars(
                    select(BotImageSearchScopeRow.group_id).where(
                        BotImageSearchScopeRow.service_id == service_id
                    )
                ).all()
            )
            desired = set(groups)
            if previous - desired:
                session.execute(
                    delete(BotImageSearchScopeRow).where(
                        BotImageSearchScopeRow.service_id == service_id,
                        BotImageSearchScopeRow.group_id.in_(previous - desired),
                    )
                )
            session.add_all(
                BotImageSearchScopeRow(service_id=service_id, group_id=x)
                for x in sorted(desired - previous)
            )
            session.execute(delete(BotImageSearchCommandRow).where(BotImageSearchCommandRow.service_id == service_id))
            session.add_all(BotImageSearchCommandRow(service_id=service_id, engine=engine, command=word)
                            for engine, items in desired_commands.items() for word in items)
            session.flush()
            result = _record(row, sorted(desired), desired_commands)
            self.add_mutation(session, key, digest, result, bot_service_id=service_id)
            return result

    def command_snapshots(self) -> dict[UUID, frozenset[str]]:
        with self.sessions() as session:
            services = (select(BotImageSearchSettingsRow.service_id)
                        .join(BotServiceRow, BotServiceRow.id == BotImageSearchSettingsRow.service_id)
                        .where(BotServiceRow.enabled, BotServiceRow.deleted_at.is_(None),
                               BotServiceRow.kind == "onebot_gateway")
                        .order_by(BotImageSearchSettingsRow.service_id).limit(100).subquery())
            rows = session.execute(select(services.c.service_id, BotImageSearchCommandRow.command)
                                   .outerjoin(BotImageSearchCommandRow,
                                              BotImageSearchCommandRow.service_id == services.c.service_id)
                                   .limit(8001)).all()
            if len(rows) > 8000:
                raise ValueError("image_search_commands_invalid")
            result: dict[UUID, set[str]] = {}
            for service_id, word in rows:
                result.setdefault(service_id, set())
                if word is not None:
                    result[service_id].add(word)
            return {service_id: frozenset(words) for service_id, words in result.items()}

    def qq_connections(self) -> list[QqConnection]:
        with self.sessions() as session:
            rows = session.execute(
                select(
                    BotImageSearchSettingsRow,
                    BotConfigVersionRow,
                    MemeSettingsRow.cooldown_seconds,
                    EncryptedSecretRow.ciphertext,
                    EncryptedSecretRow.key_id,
                )
                .join(BotServiceRow, BotServiceRow.id == BotImageSearchSettingsRow.service_id)
                .join(
                    BotConfigVersionRow,
                    BotConfigVersionRow.id == BotServiceRow.applied_config_version_id,
                )
                .outerjoin(MemeSettingsRow, MemeSettingsRow.bot_service_id == BotServiceRow.id)
                .outerjoin(
                    EncryptedSecretRow, EncryptedSecretRow.id == BotConfigVersionRow.secret_id
                )
                .where(
                    BotImageSearchSettingsRow.enabled,
                    BotImageSearchSettingsRow.event_ws_url.is_not(None),
                    BotServiceRow.enabled,
                    BotServiceRow.deleted_at.is_(None),
                    BotServiceRow.kind == "onebot_gateway",
                    BotConfigVersionRow.service_id == BotServiceRow.id,
                )
                .order_by(BotServiceRow.id)
                .limit(100)
            ).all()
            result = []
            for settings, config, cooldown, ciphertext, key_id in rows:
                base = config.settings.get("ONEBOT_BASE_URL")
                if isinstance(base, str) and settings.event_ws_url:
                    result.append(
                        QqConnection(
                            settings.service_id,
                            config.id,
                            config.version_no,
                            settings.event_ws_url,
                            base,
                            cooldown or 5,
                            ciphertext,
                            key_id,
                        )
                    )
            return result

    def claim(self, service_id: UUID, source: CommandSource) -> bool:
        event = f"{source.scope_kind}:{source.target_id}:{source.sender_id}:{source.message_id}"
        key = self.mutation_key("image-search-event", service_id, event)
        digest = fingerprint({"event": event})
        with self.sessions.begin() as session:
            self.lock(session)
            if self.replay(session, key, digest) is not None:
                return False
            self.add_mutation(session, key, digest, {"accepted": True}, bot_service_id=service_id)
            return True

    def allowed(self, service_id: UUID, source: CommandSource) -> dict[str, Any] | None:
        with self.sessions() as session:
            service = self._service(session, service_id)
            row = session.get(BotImageSearchSettingsRow, service_id)
            if not service.enabled or row is None or not row.enabled:
                return None
            if source.scope_kind == "qq_group":
                if session.get(BotImageSearchScopeRow, (service_id, source.target_id)) is None:
                    return None
            elif (
                source.scope_kind != "qq_private"
                or not row.allow_private
                or source.sender_id != source.target_id
            ):
                return None
            return _record(row, [], _commands(session, service_id))
