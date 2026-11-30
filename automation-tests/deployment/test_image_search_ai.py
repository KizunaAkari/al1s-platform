"""Retired extensions must not expose management routes or execute model code."""
from pathlib import Path
import sys

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

ROOT = Path.cwd().parent
sys.path.insert(0, str(ROOT / "backend/al1s-backend"))
from al1s.api.bot_image_search import router
from al1s.bot_image_search.service import format_result

@pytest.mark.parametrize("suffix,method", [
    ("ai-model", "get"), ("ai-model", "put"), ("ai-model/test", "post"),
    ("supplement", "post"), ("browser-cookies", "delete"),
    ("google-login", "post"), ("google-login/00000000-0000-0000-0000-000000000001/frame", "get"),
])
def test_retired_extension_routes_are_absent(suffix, method):
    app=FastAPI();app.include_router(router)
    with TestClient(app) as client:
        result=getattr(client,method)("/bots/ai/image-search/00000000-0000-0000-0000-000000000001/"+suffix)
        assert result.status_code == 404

def test_python_forwards_plugin_reply_verbatim():
    text="🎯 **鱼鱼找鸡结果**\n\n🌐 平台：Twitter\n👤 名字：白糖\n🆔 账号：@example · https://x.com/example"
    assert format_result({"text":text,"sources":[{"url":"https://example.test/ignored"}]}) == text
    with pytest.raises(ValueError,match="image_search_output_invalid"):
        format_result({"accounts":[]})

def test_removed_execution_code_and_retained_schema():
    base=ROOT/"backend/al1s-backend/al1s/bot_image_search"
    assert not (base/"ai.py").exists()
    assert not (base/"google_login.py").exists()
    assert not (base/"vendor/google-login.mjs").exists()
    from al1s.adapters.postgres.bot_image_search_models import BotImageSearchModelRow,BotImageSearchBrowserCookiesRow
    assert BotImageSearchModelRow.__tablename__ == "bot_image_search_models"
    assert BotImageSearchBrowserCookiesRow.__tablename__ == "bot_image_search_browser_cookies"
