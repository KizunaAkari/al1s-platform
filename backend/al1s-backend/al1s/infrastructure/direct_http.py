"""Shared network policy for requests that carry platform or Bot credentials."""

import json
import socket
import ssl
from dataclasses import dataclass
from typing import Any
from urllib.error import HTTPError, URLError
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(
        self,
        req: Any,
        fp: Any,
        code: int,
        msg: str,
        headers: Any,
        newurl: str,
    ) -> None:
        return None


@dataclass(frozen=True)
class DirectHttpError(Exception):
    code: str
    retryable: bool
    http_status: int | None = None
    network_reason: str | None = None


def post_json_direct(
    url: str,
    token: str | None,
    payload: dict[str, object],
    *,
    auth_scheme: str = "Bearer",
    timeout_seconds: float = 20,
    max_response_bytes: int = 65_536,
) -> object:
    """Post once without ambient proxies or redirects; never expose response text."""
    if not 1 <= max_response_bytes <= 8 * 1024 * 1024:
        raise ValueError("invalid_response_limit")
    headers = {"Content-Type": "application/json", "User-Agent": "AL1S/0.1"}
    if token:
        headers["Authorization"] = f"{auth_scheme} {token}"
    request = Request(url, data=json.dumps(payload).encode(), headers=headers, method="POST")
    try:
        with build_opener(ProxyHandler({}), NoRedirect()).open(
            request, timeout=timeout_seconds
        ) as response:
            raw = response.read(max_response_bytes + 1)
        if len(raw) > max_response_bytes:
            raise DirectHttpError("response_too_large", False)
        return json.loads(raw)
    except HTTPError as exc:
        raise DirectHttpError("http_error", exc.code == 429 or exc.code >= 500, http_status=exc.code) from None
    except (URLError, TimeoutError, OSError) as exc:
        cause = exc.reason if isinstance(exc, URLError) else exc
        reason = ("timeout" if isinstance(cause, TimeoutError) else
                  "dns" if isinstance(cause, socket.gaierror) else
                  "tls" if isinstance(cause, ssl.SSLError) else
                  "connection_refused" if isinstance(cause, ConnectionRefusedError) else "network")
        raise DirectHttpError("transport_unknown", True, network_reason=reason) from None
    except (ValueError, UnicodeError):
        raise DirectHttpError("invalid_response", False) from None
