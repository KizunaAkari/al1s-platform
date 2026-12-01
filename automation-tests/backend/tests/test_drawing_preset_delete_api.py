from types import SimpleNamespace
from unittest.mock import Mock
from uuid import uuid4

from fastapi import FastAPI
from fastapi.testclient import TestClient

from al1s.api.bot_drawing import router


def test_delete_requires_version_and_operation_and_applies_changed_settings():
    service, preset = uuid4(), uuid4()
    repository = SimpleNamespace(delete_preset=Mock(return_value={"deleted": True,
        "previous_settings_version": 2, "settings_version": 3}))
    configuration = SimpleNamespace(request_apply=Mock())
    app = FastAPI()
    app.state.drawing_repository = repository
    app.state.drawing_configuration = configuration
    app.include_router(router)
    client = TestClient(app)
    route = f"/bots/ai/drawing/{service}/presets/{preset}"

    assert client.delete(route).status_code == 422
    response = client.delete(route, headers={"If-Match": '"4"', "Idempotency-Key": "fixture-delete"})
    assert response.status_code == 200 and response.json()["deleted"] is True
    repository.delete_preset.assert_called_once_with(service, preset, expected_version=4, operation_id="fixture-delete")
    configuration.request_apply.assert_called_once_with(service)

    repository.delete_preset.side_effect = ValueError("drawing_preset_conflict")
    assert client.delete(route, headers={"If-Match": "4", "Idempotency-Key": "other"}).status_code == 409
