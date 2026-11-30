from uuid import UUID

from sqlalchemy import Boolean, CheckConstraint, ForeignKey, Integer, String, text
from sqlalchemy.orm import Mapped, mapped_column

from al1s.adapters.postgres.base import Base


class BotImageSearchBrowserCookiesRow(Base):
    __tablename__ = "bot_image_search_browser_cookies"
    service_id: Mapped[UUID] = mapped_column(ForeignKey("bot_services.id", ondelete="CASCADE"), primary_key=True)
    secret_id: Mapped[UUID | None] = mapped_column(ForeignKey("encrypted_secrets.id"), index=True)
    row_version: Mapped[int] = mapped_column(Integer, nullable=False, server_default="1")


class BotImageSearchModelRow(Base):
    __tablename__ = "bot_image_search_models"
    __table_args__ = (CheckConstraint("row_version > 0", name="ck_image_search_model_version"),)

    service_id: Mapped[UUID] = mapped_column(ForeignKey("bot_services.id", ondelete="CASCADE"), primary_key=True)
    enabled: Mapped[bool] = mapped_column(Boolean, nullable=False, server_default=text("false"))
    adapter_kind: Mapped[str] = mapped_column(String(40), nullable=False)
    model_id: Mapped[str] = mapped_column(String(200), nullable=False)
    base_url: Mapped[str] = mapped_column(String(1024), nullable=False, server_default="")
    network_mode: Mapped[str] = mapped_column(String(16), nullable=False, server_default="direct")
    secret_id: Mapped[UUID | None] = mapped_column(ForeignKey("encrypted_secrets.id"), index=True)
    row_version: Mapped[int] = mapped_column(Integer, nullable=False, server_default="1")


class BotImageSearchSettingsRow(Base):
    __tablename__ = "bot_image_search_settings"
    __table_args__ = (
        CheckConstraint("row_version > 0", name="ck_image_search_version"),
        CheckConstraint("max_results BETWEEN 1 AND 10", name="ck_image_search_max_results"),
        CheckConstraint("cooldown_seconds BETWEEN 0 AND 3600", name="ck_image_search_cooldown"),
    )

    service_id: Mapped[UUID] = mapped_column(
        ForeignKey("bot_services.id", ondelete="CASCADE"), primary_key=True
    )
    enabled: Mapped[bool] = mapped_column(Boolean, nullable=False, server_default=text("false"))
    allow_private: Mapped[bool] = mapped_column(
        Boolean, nullable=False, server_default=text("false")
    )
    event_ws_url: Mapped[str | None] = mapped_column(String(1024))
    lens_enabled: Mapped[bool] = mapped_column(Boolean, nullable=False, server_default=text("true"))
    saucenao_enabled: Mapped[bool] = mapped_column(
        Boolean, nullable=False, server_default=text("true")
    )
    tracemoe_enabled: Mapped[bool] = mapped_column(
        Boolean, nullable=False, server_default=text("true")
    )
    iqdb_enabled: Mapped[bool] = mapped_column(Boolean, nullable=False, server_default=text("false"))
    baidu_enabled: Mapped[bool] = mapped_column(Boolean, nullable=False, server_default=text("false"))
    bing_enabled: Mapped[bool] = mapped_column(Boolean, nullable=False, server_default=text("false"))
    yandex_enabled: Mapped[bool] = mapped_column(Boolean, nullable=False, server_default=text("false"))
    google_enabled: Mapped[bool] = mapped_column(Boolean, nullable=False, server_default=text("false"))
    strict_consensus: Mapped[bool] = mapped_column(
        Boolean, nullable=False, server_default=text("true")
    )
    max_results: Mapped[int] = mapped_column(Integer, nullable=False, server_default="3")
    cooldown_seconds: Mapped[int] = mapped_column(Integer, nullable=False, server_default="30")
    row_version: Mapped[int] = mapped_column(Integer, nullable=False, server_default="1")


class BotImageSearchScopeRow(Base):
    __tablename__ = "bot_image_search_scopes"
    service_id: Mapped[UUID] = mapped_column(
        ForeignKey("bot_image_search_settings.service_id", ondelete="CASCADE"), primary_key=True
    )
    group_id: Mapped[str] = mapped_column(String(20), primary_key=True)


class BotImageSearchCommandRow(Base):
    __tablename__ = "bot_image_search_commands"
    __table_args__ = (
        CheckConstraint("engine IN ('lens','saucenao','tracemoe','iqdb','baidu','bing','yandex','google')", name="ck_image_search_command_engine"),
        CheckConstraint("char_length(command) BETWEEN 2 AND 32 AND command LIKE '/%'", name="ck_image_search_command_length"),
    )
    service_id: Mapped[UUID] = mapped_column(
        ForeignKey("bot_image_search_settings.service_id", ondelete="CASCADE"), primary_key=True
    )
    engine: Mapped[str] = mapped_column(String(16), primary_key=True)
    command: Mapped[str] = mapped_column(String(32), primary_key=True)
