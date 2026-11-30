import ast
import json
import os
import re
import subprocess
import time
from pathlib import Path
from uuid import uuid4

import pytest

ROOT = Path.cwd().parent
CONFIG = Path(
    os.environ.get("AL1S_GATEWAY_TEST_CONFIG") or ROOT / "al1s-deployment/compose/tls/nginx.conf"
)
ENGINES = ("lens", "saucenao", "tracemoe", "iqdb", "baidu", "bing", "yandex", "google")
SERVICE = "00000000-0000-0000-0000-000000000001"


def locations():
    return re.findall(
        r"^\s*location (.*?)\s*\{\s*\n(.*?)^\s*\}",
        CONFIG.read_text(encoding="utf-8"),
        re.MULTILINE | re.DOTALL,
    )


def matched_block(uri):
    for selector, body in locations():
        if selector.startswith('~ "') and re.search(selector[3:-1], uri):
            return selector, body
    return next((selector, body) for selector, body in locations() if selector == "/")


def read_seconds(body):
    return int(re.search(r"proxy_read_timeout\s+(\d+)s;", body).group(1))


@pytest.mark.parametrize("engine", ENGINES)
def test_search_gateway_budget_covers_backend_without_exceeding_client(engine):
    uri = f"/api/v1/bots/ai/image-search/{SERVICE}/test/{engine}"
    _selector, body = matched_block(uri)
    tree = ast.parse(
        (ROOT / "backend/al1s-backend/al1s/api/meme_proxy.py").read_text(
            encoding="utf-8"
        )
    )
    route = next(
        node
        for node in tree.body
        if isinstance(node, ast.AsyncFunctionDef)
        and node.name == "image_search_test_forward"
    )
    proxy_timeout = next(
        keyword.value.value
        for node in ast.walk(route)
        if isinstance(node, ast.Call)
        for keyword in node.keywords
        if keyword.arg == "timeout"
    )
    frontend = (ROOT / "al1s-frontend/src/shared/api/bot-image-search.ts").read_text(
        encoding="utf-8"
    )
    client_timeout = int(re.search(r"timeout:\s*(\d+)", frontend).group(1)) / 1000
    assert proxy_timeout < read_seconds(body) < client_timeout


def test_search_timeout_does_not_extend_settings_or_unrelated_routes():
    for uri in (
        f"/api/v1/bots/ai/image-search/{SERVICE}/settings",
        "/api/v1/tasks",
        f"/api/v1/bots/ai/image-search/{SERVICE}/test/unknown",
    ):
        assert read_seconds(matched_block(uri)[1]) == 30




@pytest.mark.skipif(
    os.environ.get("AL1S_GATEWAY_RUNTIME_TEST") != "1",
    reason="requires isolated Docker proxy fixture",
)
def test_nginx_forwards_all_eight_slow_tests_and_keeps_generic_timeout(tmp_path):
    backend_id = gateway_id = None
    suffix = uuid4().hex[:10]
    script = """import json,time
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
class Handler(BaseHTTPRequestHandler):
 def do_POST(self):
  self.rfile.read(int(self.headers.get('Content-Length','0')))
  time.sleep(2)
  body=json.dumps({'path':self.path,'method':self.command,'authorization':self.headers.get('Authorization'),
      'request_id':self.headers.get('X-Request-ID'),'scheme':self.headers.get('X-Forwarded-Proto')}).encode()
  try:
   self.send_response(200);self.send_header('Content-Type','application/json');self.send_header('Content-Length',str(len(body)));self.end_headers();self.wfile.write(body)
  except OSError:pass
 def log_message(self,*args):pass
ThreadingHTTPServer(('127.0.0.1',8000),Handler).serve_forever()
"""
    (tmp_path / "backend.py").write_text(script, encoding="utf-8")
    selected = [
        (selector, body)
        for selector, body in locations()
        if "/image-search/" in selector
    ]
    assert len(selected) == 1
    fallback = next(body for selector, body in locations() if selector == "/")
    # Only the generic timeout is scaled down; the exact production search block is exercised.
    fallback = fallback.replace("proxy_read_timeout 30s;", "proxy_read_timeout 1s;")
    blocks = "\n".join(
        "location " + selector + " {\n" + body + "\n}"
        for selector, body in [*selected, ("/", fallback)]
    )
    config = (
        """pid /tmp/nginx.pid;
error_log stderr error;
events { worker_connections 128; }
http {
 access_log off;
 client_body_temp_path /tmp/client;
 proxy_temp_path /tmp/proxy;
 fastcgi_temp_path /tmp/fastcgi;
 uwsgi_temp_path /tmp/uwsgi;
 scgi_temp_path /tmp/scgi;
 server {
  listen 127.0.0.1:8080;
  set $frontend_upstream 127.0.0.1:8000;
"""
        + blocks
        + "\n}\n}\n"
    )
    (tmp_path / "nginx.conf").write_text(config, encoding="utf-8")
    image = "m.daocloud.io/docker.io/library/nginx:1.29.1-alpine@sha256:42a516af16b852e33b7682d5ef8acbd5d13fe08fecadc7ed98605ba5e3b26ab8"
    try:
        backend_id = subprocess.check_output(
            [
                "docker",
                "run",
                "-d",
                "--rm",
                "--name",
                "al1s-search-proxy-backend-" + suffix,
                "--network",
                "none",
                "--read-only",
                "--memory",
                "128m",
                "--pids-limit",
                "32",
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges:true",
                "--entrypoint",
                "python",
                "--mount",
                f"type=bind,source={tmp_path / 'backend.py'},target=/fixture/backend.py,readonly",
                "al1s-platform:image-search-all-engines-20261117",
                "-B",
                "-u",
                "/fixture/backend.py",
            ],
            text=True,
            timeout=30,
        ).strip()
        gateway_id = subprocess.check_output(
            [
                "docker",
                "run",
                "-d",
                "--rm",
                "--name",
                "al1s-search-proxy-gateway-" + suffix,
                "--network",
                "container:" + backend_id,
                "--read-only",
                "--tmpfs",
                "/tmp",
                "--user",
                "nginx",
                "--memory",
                "64m",
                "--pids-limit",
                "32",
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges:true",
                "--entrypoint",
                "nginx",
                "--mount",
                f"type=bind,source={tmp_path / 'nginx.conf'},target=/fixture/nginx.conf,readonly",
                image,
                "-c",
                "/fixture/nginx.conf",
                "-g",
                "daemon off;",
            ],
            text=True,
            timeout=30,
        ).strip()
        for _ in range(30):
            probe = subprocess.run(
                [
                    "docker",
                    "exec",
                    backend_id,
                    "python",
                    "-c",
                    "import socket; socket.create_connection(('127.0.0.1',8080),.2).close()",
                ],
                capture_output=True,
                check=False,
                timeout=5,
            )
            if probe.returncode == 0:
                break
            time.sleep(0.2)
        else:
            pytest.fail("isolated Nginx fixture did not start")
        client = """import json
from concurrent.futures import ThreadPoolExecutor
from urllib.request import Request,urlopen
from urllib.error import HTTPError
def call(path):
 request=Request('http://127.0.0.1:8080'+path,data=b'fixture',headers={'Authorization':'Bearer fixture-only','X-Request-ID':'proxy-test'})
 try:
  with urlopen(request,timeout=8) as response:return {'status':response.status,'data':json.load(response)}
 except HTTPError as error:return {'status':error.code}
paths=__PATHS__
with ThreadPoolExecutor(max_workers=8) as pool:results=list(pool.map(call,paths))
results.append(call(__SETTINGS__))
print(json.dumps(results))
"""
        paths = [
            f"/api/v1/bots/ai/image-search/{SERVICE}/test/{engine}"
            for engine in ENGINES
        ]
        paths += [f"/api/v1/bots/ai/image-search/{SERVICE}/{suffix}"
                  for suffix in ("ai-model/test", "supplement")]
        client = client.replace("__PATHS__", repr(paths)).replace(
            "__SETTINGS__", repr(f"/api/v1/bots/ai/image-search/{SERVICE}/settings")
        )
        result = subprocess.run(
            ["docker", "exec", "-i", backend_id, "python", "-B", "-"],
            input=client,
            text=True,
            capture_output=True,
            check=True,
            timeout=20,
        )
        responses = json.loads(result.stdout)
        for uri, response in zip(paths, responses[:-1]):
            assert response == {
                "status": 200,
                "data": {
                    "path": uri,
                    "method": "POST",
                    "authorization": "Bearer fixture-only",
                    "request_id": "proxy-test",
                    "scheme": "https",
                },
            }
        assert responses[-1]["status"] == 504
    finally:
        for identity in (gateway_id, backend_id):
            if identity:
                subprocess.run(
                    ["docker", "rm", "-f", identity],
                    check=False,
                    capture_output=True,
                    timeout=15,
                )
