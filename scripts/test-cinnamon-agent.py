#!/usr/bin/env python3
"""Optional live Codex client for the isolated Cinnamon restore test."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def main():
    codex = shutil.which("codex")
    if not codex:
        sys.exit("Install the Codex CLI to run the optional agent test.")
    binary = str(Path(os.environ["DESKTOP_MCP_TEST_BIN"]).resolve(strict=True))
    runtime = os.environ["XDG_RUNTIME_DIR"]
    goal = sys.argv[1]
    with tempfile.TemporaryDirectory(dir=runtime) as work:
        result = subprocess.run(
            [
                codex, "exec", "--ephemeral", "--ignore-user-config", "--ignore-rules",
                "--skip-git-repo-check", "--sandbox", "read-only", "--json", "-C", work,
                "-c", f"log_dir={json.dumps(work)}",
                "-c", f"mcp_servers.linux_desktop.command={json.dumps(binary)}",
                "-c", 'mcp_servers.linux_desktop.args=["--desktop-mcp"]',
                "-c", "mcp_servers.linux_desktop.required=true",
                "-c", 'mcp_servers.linux_desktop.default_tools_approval_mode="approve"',
                "-c", f"mcp_servers.linux_desktop.env.XDG_RUNTIME_DIR={json.dumps(runtime)}",
                "-c", 'web_search="disabled"', "-c", "features.shell_tool=false",
                f"Use the shared desktop through its MCP server. {goal}",
            ],
            env=os.environ | {"CODEX_SQLITE_HOME": work},
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True, timeout=135,
        )
    calls = []
    observed = set()
    restore_clicks = 0
    for line in result.stdout.splitlines():
        event = json.loads(line)
        if event["type"] == "error":
            print(event.get("message", "Codex client error"), file=sys.stderr)
        item = event.get("item", {})
        if event["type"] != "item.completed" or item.get("type") != "mcp_tool_call":
            continue
        name = item["tool"]
        calls.append(name)
        data = (item.get("result") or {}).get("structured_content") or {}
        if name == "inspect_desktop":
            observed.update((data.get("session_id"), w["taskbar_ref"])
                            for w in data.get("minimized_windows", []))
        elif name == "click_accessible":
            args = item["arguments"]
            if ((args.get("session_id"), args.get("target_ref")) in observed
                    and data.get("input_dispatch") == "dispatched"):
                restore_clicks += 1
    print("Agent MCP calls:", ", ".join(calls), flush=True)
    if result.returncode or restore_clicks != 1 or calls.count("click_accessible") != 1:
        sys.exit("The client did not restore the window once using its discovered reference.")


if __name__ == "__main__":
    main()
