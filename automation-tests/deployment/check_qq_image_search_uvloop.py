"""Run inside the QQ image to verify low-privilege image-search process startup."""

import asyncio
import os
import pathlib
import pwd
import tempfile

import uvloop
from al1s.bot_image_search import service

RUNNER = r"""
import fs from 'node:fs';
import {spawn} from 'node:child_process';
let data=''; for await (const part of process.stdin) data+=part;
const request=JSON.parse(data);
if (request.image === Buffer.from('fail').toString('base64')) {
  const diagnostic={exception:'TypeError',code:'invalid_input',frame:'runner.mjs:42:7'};
  process.stdout.write(JSON.stringify({error:'search_unavailable',diagnostic}),
    () => process.exit(1));
} else if (request.image === Buffer.from('hold').toString('base64')) {
  const child=spawn(process.execPath,['-e','setInterval(()=>{},1000)'],
    {stdio:'ignore'});
  fs.writeFileSync(process.env.TMPDIR+'/child.pid',String(child.pid));
  setInterval(()=>{},1000);
} else {
  const status=fs.readFileSync('/proc/self/status','utf8');
  const groups=(status.match(/^Groups:[ \t]*([^\r\n]*)/m)||[])[1];
  const noNewPrivileges=/^NoNewPrivs:[ \t]*1$/m.test(status);
  const output={uid:process.getuid(),gid:process.getgid(),groups,noNewPrivileges};
  process.stdout.write(JSON.stringify(output));
}
"""


async def verify() -> None:
    account = pwd.getpwnam("nobody")
    settings = {
        "lens_enabled": True,
        "saucenao_enabled": False,
        "tracemoe_enabled": False,
        "max_results": 3,
        "strict_consensus": True,
    }
    result = await service.run_search(b"synthetic", "image/png", settings)
    assert result == {
        "uid": account.pw_uid,
        "gid": account.pw_gid,
        "groups": "",
        "noNewPrivileges": True,
    }

    try:
        await service.run_search(b"fail", "image/png", settings)
    except ValueError as error:
        fields = service._error_fields(error)
        assert fields["错误码"] == "image_search_runner_failed"
        assert fields["退出码"] == 1 and fields["异常类型"] == "TypeError"
        assert fields["代码位置"] == "runner.mjs:42:7"
    else:
        raise AssertionError("runner failure was not reported")

    task = asyncio.create_task(service.run_search(b"hold", "image/png", settings))
    previous = len(temporary)
    for _ in range(100):
        marker_exists = (pathlib.Path(temporary[-1]) / "child.pid").is_file()
        if len(temporary) > previous and marker_exists:
            break
        await asyncio.sleep(0.05)
    marker = pathlib.Path(temporary[-1]) / "child.pid"
    assert marker.is_file(), "child process did not start"
    child_pid = int(marker.read_text())
    task.cancel()
    try:
        await task
    except asyncio.CancelledError:
        pass
    else:
        raise AssertionError("cancellation was lost")
    assert not pathlib.Path(temporary[-1]).exists(), "temporary files were not removed"
    for _ in range(50):
        stat = pathlib.Path(f"/proc/{child_pid}/stat")
        if not stat.exists() or stat.read_text().split()[2] == "Z":
            break
        await asyncio.sleep(0.1)
    else:
        raise AssertionError("child process survived cancellation")


temporary: list[str] = []
original_mkdtemp = tempfile.mkdtemp
original_runner = service.RUNNER
with tempfile.TemporaryDirectory(prefix="al1s-search-contract-") as directory:
    os.chmod(directory, 0o755)
    runner = pathlib.Path(directory) / "runner.mjs"
    runner.write_text(RUNNER, encoding="utf-8")
    service.RUNNER = runner

    def track_mkdtemp(*args, **kwargs):
        path = original_mkdtemp(*args, **kwargs)
        temporary.append(path)
        return path

    service.tempfile.mkdtemp = track_mkdtemp
    try:
        asyncio.run(verify(), loop_factory=asyncio.new_event_loop)
        asyncio.run(verify(), loop_factory=uvloop.new_event_loop)
        assert all(not pathlib.Path(path).exists() for path in temporary)
    finally:
        service.RUNNER = original_runner
        service.tempfile.mkdtemp = original_mkdtemp
print("QQ image-search event loops, low privileges and cancellation: PASS")
