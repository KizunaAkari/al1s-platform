import shutil
import subprocess
from pathlib import Path

import pytest


@pytest.fixture(scope="module")
def rewrite():
    awk = shutil.which("awk")
    if awk is None:
        git = shutil.which("git")
        if git:
            bundled = Path(git).resolve().parents[1] / "usr/bin/awk.exe"
            if bundled.is_file():
                awk = str(bundled)
    assert awk, "awk is required to test the LAN hosts updater"

    def run(original, hostname, address):
        return subprocess.run(
            [awk, "-v", f"hostname={hostname}", "-v", f"address={address}",
             "-f", str(Path("tools/container_lan_hosts.awk").resolve())],
            input=original, capture_output=True, text=True, check=True,
        ).stdout

    return run


def test_refresh_and_removal_preserve_other_entries(rewrite):
    original = "127.0.0.1 localhost\n172.17.0.2 platform\n# operator comment\n"
    first = rewrite(original, "board.local", "192.168.5.21")
    assert rewrite(first, "board.local", "192.168.5.21") == first
    changed = rewrite(first, "board.local", "192.168.5.33")
    assert "192.168.5.21" not in changed
    assert rewrite(changed, "board.local", "remove") == original


@pytest.mark.parametrize("address", ["198.18.0.28", "127.0.0.1", "8.8.8.8", "::1", "bad", "192.168.1.256"])
def test_invalid_addresses_rejected(rewrite, address):
    with pytest.raises(subprocess.CalledProcessError) as error:
        rewrite("", "board.local", address)
    assert "non_private_address" in error.value.stderr


def test_unmanaged_entry_not_overwritten(rewrite):
    with pytest.raises(subprocess.CalledProcessError) as error:
        rewrite("192.168.1.4 BOARD.local alias # operator entry\n", "board.local", "192.168.5.21")
    assert "unmanaged_hostname_conflict" in error.value.stderr


def test_hostname_injection_rejected(rewrite):
    with pytest.raises(subprocess.CalledProcessError) as error:
        rewrite("", r"board.local\nevil", "192.168.5.21")
    assert "invalid_local_hostname" in error.value.stderr


def test_other_managed_host_preserved(rewrite):
    first = rewrite("", "first.local", "10.0.0.1")
    both = rewrite(first, "second.local", "10.0.0.2")
    assert rewrite(both, "SECOND.local", "remove") == first
