"""Exercise the installed app's two stdio protocols before a sharing grant exists."""

import asyncio
from contextlib import asynccontextmanager, suppress
import json
from pathlib import Path
import sys


@asynccontextmanager
async def launch(*args):
    child = await asyncio.create_subprocess_exec(
        *args, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE
    )
    try:
        yield child
        child.stdin.close()
        code = await asyncio.wait_for(child.wait(), 10)
        assert code == 0, f"{args[0]} exited with status {code}"
    except BaseException:
        with suppress(ProcessLookupError):
            child.kill()
        # A failed readline can leave stdout paused at its buffer limit. Drain it
        # while reaping the child, retaining the original protocol error.
        with suppress(Exception):
            await asyncio.wait_for(child.communicate(), 5)
        raise


async def exchange(child, line):
    child.stdin.write((line + "\n").encode())
    await child.stdin.drain()
    reply = await asyncio.wait_for(child.stdout.readline(), 30)
    assert reply, "Process exited without replying"
    return json.loads(reply)


async def check_panel(panel):
    async with launch(panel) as child:
        status = await exchange(child, "status")
        assert set(status) == {"status", "local_descriptions_enabled"}
        assert status["status"] == "disconnected"
        assert isinstance(status["local_descriptions_enabled"], bool)
        assert await exchange(child, "model_guard") == status
        assert await exchange(child, "description_frame") == {"status": "disconnected"}


    async with launch(panel, "--window-inspection-v1") as child:
        sample = {"session_id": "4B4613CF-9931-4B5F-96EC-A29EA2F8C530"}
        assert await exchange(child, "inspect " + json.dumps(sample)) == {"status": "disconnected"}


async def check_client(server):
    async with launch(server, "--macos-mcp") as child:
        async def request(request_id, method, params):
            envelope = {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}
            response = await exchange(child, json.dumps(envelope))
            assert response["id"] == request_id
            return response["result"]

        await request(1, "initialize", {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "packaged-panel-test", "version": "1"},
        })
        child.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        result = await request(2, "tools/call", {"name": "desktop_status", "arguments": {}})
        assert result.get("isError", False) is False, "desktop_status returned an MCP tool error"
        status = result["structuredContent"]
        assert status["status"] == "disconnected"
        assert status["capture_available"] is False and status["control_enabled"] is False
        assert isinstance(status["local_descriptions_enabled"], bool)
        result = await request(3, "tools/call", {"name": "screenshot", "arguments": {}})
        assert result["isError"] is True
        assert [block["type"] for block in result["content"]] == ["text"]
        assert "Start sharing in the panel" in result["content"][0]["text"]
        result = await request(4, "tools/call", {"name": "inspect_window", "arguments": {}})
        assert result["isError"] is True
        assert result["structuredContent"]["screenshot_fallback"] is False
        assert "nodes" not in result["structuredContent"]


async def main(app):
    binaries = app / "Contents" / "MacOS"
    await check_panel(binaries / "DesktopMCPShare")
    await check_client(binaries / "linux-desktop-mcp")


if __name__ == "__main__":
    asyncio.run(main(Path(sys.argv[1]).resolve()))
