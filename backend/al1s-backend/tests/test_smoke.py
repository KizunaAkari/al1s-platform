from fastapi import FastAPI
from fastapi.testclient import TestClient

from al1s.app.frontend import mount_frontend


def test_platform_serves_the_management_page(tmp_path):
    (tmp_path / "index.html").write_text("<html>AL1S</html>", encoding="utf-8")
    app = FastAPI()
    mount_frontend(app, str(tmp_path))
    response = TestClient(app).get("/")
    assert response.status_code == 200
    assert response.headers["cache-control"] == "no-store"
    assert "AL1S" in response.text
