import hashlib
import hmac
import json
import os
import stat
from pathlib import Path

from al1s.bots.qq_headed.profile import (
    prepare_client_profile,
    private_directory,
    validate_client_version,
)
from al1s.bots.qq_identity.repository import atomic_bytes, read_bytes

DISPLAY_LOCK = Path("/tmp/.X99-lock")
DISPLAY_SOCKET = Path("/tmp/.X11-unix/X99")
PROC_ROOT = Path("/proc")
XKEYSYM_COMPAT = """\
XF86AutopilotEngageToggle: 1008127d
XF86CameraAccessDisable: 1008124c
XF86CameraAccessEnable: 1008124b
XF86CameraAccessToggle: 1008124d
XF86ClearvuSonar: 10081286
XF86DualRangeRadar: 10081283
XF86FishingChart: 10081281
XF86MarkWaypoint: 1008127e
XF86NavChart: 10081280
XF86NavInfo: 10081288
XF86NextElement: 1008127b
XF86PreviousElement: 1008127c
XF86RadarOverlay: 10081284
XF86SidevuSonar: 10081287
XF86SingleRangeRadar: 10081282
XF86Sos: 1008127f
XF86TraditionalSonar: 10081285
"""


def prepare_keysym_compat(root: Path) -> None:
    if os.environ.get("XKEYSYMDB"):
        return
    path = private_directory(root) / "XKeysymDB"
    atomic_bytes(path, XKEYSYM_COMPAT.encode("ascii"))
    os.environ["XKEYSYMDB"] = str(path)


def clear_stale_display(lock: Path, display_socket: Path, proc: Path) -> bool:
    try:
        lock_stat = lock.lstat()
    except FileNotFoundError:
        return False
    if not stat.S_ISREG(lock_stat.st_mode) or lock_stat.st_size > 32:
        raise ValueError("display_lock_invalid")
    owner = lock.read_text(encoding="ascii").strip()
    if not owner.isascii() or not owner.isdecimal() or int(owner) < 1:
        raise ValueError("display_lock_invalid")
    if (proc / str(int(owner))).exists():
        return False
    addresses = {str(display_socket), "@" + str(display_socket)}
    for line in (proc / "net" / "unix").read_text(encoding="ascii").splitlines()[1:]:
        fields = line.split(maxsplit=7)
        if len(fields) == 8 and fields[7] in addresses:
            return False
    try:
        socket_stat = display_socket.lstat()
    except FileNotFoundError:
        socket_stat = None
    if socket_stat is not None and not stat.S_ISSOCK(socket_stat.st_mode):
        raise ValueError("display_socket_invalid")
    current_lock = lock.lstat()
    if (
        current_lock.st_dev, current_lock.st_ino, current_lock.st_mtime_ns, current_lock.st_size
    ) != (lock_stat.st_dev, lock_stat.st_ino, lock_stat.st_mtime_ns, lock_stat.st_size):
        raise ValueError("display_lock_changed")
    if socket_stat is not None:
        current_socket = display_socket.lstat()
        if (current_socket.st_dev, current_socket.st_ino) != (
            socket_stat.st_dev, socket_stat.st_ino
        ):
            raise ValueError("display_socket_changed")
        display_socket.unlink()
    lock.unlink()
    return True


def prepare_pmhq_config(root: Path, account: str, authorization: str) -> Path:
    if not authorization or len(authorization) > 4096:
        raise ValueError("qq_pmhq_authorization_missing")
    prepare_client_profile(root, account)
    directory = private_directory(root / "pmhq")
    config = directory / "pmhq_config.json"
    atomic_bytes(config, json.dumps(dict(
        qq_path="/opt/QQ/qq", quick_login_qq=account, default_host="127.0.0.1",
        default_port=13000, auth_token=authorization, pmhq_api_token="",
        headless=False, debug=False, debug_pb=False, qq_console=False,
        qq_args="--no-sandbox --disable-dev-shm-usage",
    )).encode())
    return config


def prepare_runtime(root: Path, client_link: Path) -> None:
    authorization = os.environ.get("PMHQ_AUTH_TOKEN") or read_bytes(
        root / "auth_token.txt", 4096).decode().strip()
    prepare_pmhq_config(root, os.environ.get("AUTO_LOGIN_QQ", ""), authorization)
    client_link.parent.mkdir(parents=True, exist_ok=True)
    expected = root / "qq-client"
    if client_link.is_symlink():
        if client_link.resolve() != expected.resolve():
            raise ValueError("qq_client_mount_invalid")
    elif client_link.exists():
        if not client_link.is_dir() or any(client_link.iterdir()):
            raise ValueError("qq_client_mount_invalid")
        client_link.rmdir()
        client_link.symlink_to(expected, target_is_directory=True)
    else:
        client_link.symlink_to(expected, target_is_directory=True)


def main() -> None:
    os.environ.pop("LLBOT_DEV_NAME", None)
    try:
        prepare_keysym_compat(Path("/tmp/al1s-qq-xkb"))
    except (OSError, ValueError):
        print("qq_xkb_compat_unavailable", flush=True)
    try:
        if clear_stale_display(DISPLAY_LOCK, DISPLAY_SOCKET, PROC_ROOT):
            print("qq_display_stale_lock_cleared", flush=True)
    except (OSError, ValueError):
        print("qq_display_stale_check_failed", flush=True)
    meme_token = os.environ.get("AL1S_MEME_BACKEND_TOKEN", "")
    if meme_token and os.environ.get("AL1S_QUANT_DATABASE_URL"):
        os.environ["AL1S_QUANT_CONTROL_TOKEN"] = hmac.new(
            meme_token.encode(), b"al1s-quant-control-v1", hashlib.sha256).hexdigest()
        master_key = os.environ.get("AL1S_MEME_MASTER_KEY", "")
        if len(master_key.encode()) >= 32:
            from al1s.quant.credential_key import derive_quant_credential_key
            os.environ["AL1S_QUANT_CREDENTIAL_KEY"] = derive_quant_credential_key(master_key)
    try:
        from al1s.meme_workshop.runtime_identity import read_runtime_identity
        identity = read_runtime_identity()
        if identity.qq_protocol_mode != "pmhq" or os.environ.get("PROTOCOL_MODE") != "pmhq":
            raise ValueError("qq_runtime_mode_mismatch")
        prepare_runtime(Path("/app/llbot/data"), Path("/root/.config/QQ"))
        validate_client_version(Path("/app/llbot/data"), identity.qq_client_version or "")
        os.environ["AL1S_QQ_IDENTITY_BLOCKED"] = "0"
    except (OSError, ValueError):
        os.environ["AL1S_QQ_IDENTITY_BLOCKED"] = "1"
        print("qq_headed_bootstrap_failed", flush=True)
    os.execvp("supervisord", ["supervisord", "-c", "/etc/al1s-qq-supervisord.conf"])


if __name__ == "__main__":
    main()
