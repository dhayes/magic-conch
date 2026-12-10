"""Run one goal-only client in the private live panel fixture."""
import http.server
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.parse

import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, GLib, Gtk
from Xlib import X, display, error
from fixtures import article, CODE, FORM, PASSAGE, seed, verify

HERE = Path(__file__).resolve().parent
CASES = json.loads((HERE / "cases.json").read_text())


def usage_counts(event):
    usage = event.get("usage")
    if not isinstance(usage, dict):
        return {}
    keys = ("input_tokens", "cached_input_tokens", "output_tokens",
            "reasoning_output_tokens", "reasoning_tokens")
    return {key: usage[key] for key in keys if type(usage.get(key)) is int and usage[key] >= 0}


def observe_windows(conn):
    root = conn.screen().root
    def prop(window, key):
        p = window.get_full_property(conn.intern_atom(key), X.AnyPropertyType)
        return p.value if p is not None else []
    windows = []
    for xid in prop(root, "_NET_CLIENT_LIST"):
        w = conn.create_resource_object("window", xid)
        try:
            name = bytes(prop(w, "_NET_WM_NAME")).decode(errors="replace")
            classes = ".".join(w.get_wm_class() or ()).lower()
            hidden = conn.intern_atom("_NET_WM_STATE_HIDDEN") in prop(w, "_NET_WM_STATE")
            windows.append((classes, name, hidden))
        except error.BadWindow:
            continue
    return windows


def run():
    case = next(c for c in CASES if c["id"] == os.environ["DESKTOP_MCP_WORKFLOW_CASE"])
    home = Path.home()
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    assert home.parent == runtime.parent and os.environ["DISPLAY"] == os.environ["DESKTOP_MCP_XVFB_DISPLAY"]
    out = Path(os.environ["DESKTOP_MCP_WORKFLOW_OUTPUT"]).resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=True)
    (out / "screens").mkdir(exist_ok=True)
    seed(home)
    submissions = []
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            path = urllib.parse.urlsplit(self.path)
            if path.path == "/registered":
                submissions.append(urllib.parse.parse_qs(path.query))
                body = "<h1>Registration received</h1>"
            elif path.path == "/form":
                body = FORM
            elif path.path == "/guide":
                body = article()
            else:
                self.send_error(404)
                return
            data = body.encode()
            self.send_response(200)
            self.send_header("Content-Type","text/html; charset=utf-8")
            self.send_header("Content-Length",str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        def log_message(self, *_):
            pass
    server = http.server.ThreadingHTTPServer(("127.0.0.1",0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}"
    profile = home / "firefox-profile"
    profile.mkdir()
    (profile / "user.js").write_text('''user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("browser.tabs.warnOnClose", false);
user_pref("network.proxy.type", 1);
user_pref("network.proxy.http", "127.0.0.1");
user_pref("network.proxy.http_port", 9);
user_pref("network.proxy.no_proxies_on", "127.0.0.1, localhost");
''')
    browser = ["firefox","--no-remote","--profile",str(profile)]
    tiles = {
        "Field Guide": browser + [url+"/guide"], "Workshop Registration": browser + [url+"/form"],
        "Notes": ["xed",str(home/"Notes.txt")], "Memo": ["xed",str(home/"Memo.txt")],
        "Checklist": ["xed",str(home/"Checklist.txt")], "Project Files": ["nemo",str(home/"Project Files")],
        "Calculator": ["gnome-calculator"], "Parcel Archive": ["file-roller",str(home/"Parcel.zip")],
        "Signal Card": ["xviewer",str(home/"Signal.png")], "Route Book": ["xreader",str(home/"Route Book.pdf")],
        "Orientation Card": ["drawing",str(home/"Orientation.png")],
    }
    app_log = (out / "apps.log").open("w")
    apps = []
    window = Gtk.Window(title="Applications")
    window.set_default_size(360, 240)
    window.set_border_width(24)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
    box.add(Gtk.Label(label="Open an application or document"))
    def launch(_, name):
        apps.append(subprocess.Popen(tiles[name], cwd=home, stdout=app_log, stderr=app_log,
                                     env=os.environ | {"NO_AT_BRIDGE":"0","GDK_BACKEND":"x11"}))
    for name in case["tiles"]:
        button = Gtk.Button(label=name)
        button.connect("clicked", launch, name)
        box.add(button)
    window.add(box)
    window.show_all()
    window.present()
    result = {"case":case["id"], "goal":case["goal"], "shell":case.get("shell","enabled")}
    result["accessibility_pre_enabled"] = os.environ.get("DESKTOP_MCP_WORKFLOW_ENABLE_ACCESSIBILITY") == "1"
    def agent():
        conn = display.Display()
        seen = set()
        work = runtime / "agent"
        work.mkdir()
        binpath = str(Path(os.environ["DESKTOP_MCP_TEST_BIN"]).resolve())
        args = [str(HERE/"relay.py"),binpath,str(out)]
        cmd = [shutil.which("codex"),"exec","--ephemeral","--ignore-user-config","--ignore-rules",
               "--skip-git-repo-check","--sandbox","read-only","--json","-C",str(work),
               "-c",f"log_dir={json.dumps(str(work))}", "-c",'mcp_servers.linux_desktop.command="/usr/bin/python3"',
               "-c",f"mcp_servers.linux_desktop.args={json.dumps(args)}","-c","mcp_servers.linux_desktop.required=true",
               "-c",'mcp_servers.linux_desktop.default_tools_approval_mode="approve"',
               "-c",f"mcp_servers.linux_desktop.env.XDG_RUNTIME_DIR={json.dumps(str(runtime))}",
               "-c",'web_search="disabled"',"-c","features.shell_tool=false",
               "Use only the shared desktop through its MCP server and ordinary application UI. "
               "The Applications window contains shortcuts for this task. "+case["goal"]]
        env = os.environ | {"HOME":os.environ["DESKTOP_MCP_CLIENT_HOME"], "CODEX_SQLITE_HOME":str(work)}
        start = time.monotonic()
        result["start_ns"] = time.time_ns()
        with (out/"agent.stderr").open("w") as err, (out/"events.jsonl").open("w",buffering=1) as events:
            proc = subprocess.Popen(cmd, cwd=work, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                    stderr=err, text=True, start_new_session=True)
            def consume():
                for line in proc.stdout:
                    event = json.loads(line)
                    item = event.get("item",{})
                    record = {"time_ns":time.time_ns(), "event":event["type"], "type":item.get("type"),
                              "id":item.get("id"), "tool":item.get("tool")}
                    if item.get("type")=="agent_message": record["message"]=item.get("text")
                    if event["type"]=="error": record["error"]=event.get("message")
                    if event["type"] == "turn.completed":
                        counts = usage_counts(event)
                        if counts:
                            record["usage"] = counts
                    print(json.dumps(record),file=events)
            reader=threading.Thread(target=consume,daemon=True)
            reader.start()
            while proc.poll() is None:
                seen.update(w[0] for w in observe_windows(conn))
                if time.monotonic()-start > 180:
                    result["timed_out"]=True
                    os.killpg(proc.pid,signal.SIGKILL)
                    break
                time.sleep(.15)
            result["exit"]=proc.wait()
            reader.join(3)
        result["wall_s"]=round(time.monotonic()-start,3)
        result["end_ns"]=time.time_ns()
        windows=observe_windows(conn)
        seen.update(w[0] for w in windows)
        aliases={"gnome-calculator":"calculator","file-roller":"roller"}
        checks={"opened_"+app:any(aliases.get(app,app) in cls for cls in seen) for app in case["apps"]}
        checks.update(verify(case["id"],home,[(n,h) for _,n,h in windows],submissions))
        result.update(checks=checks,window_classes=sorted(seen))
        conn.close()
        GLib.idle_add(finish)
    def finish():
        if case["id"] in ("01-article","04-calculate"):
            clip=Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).wait_for_text() or ""
            expected=PASSAGE if case["id"]=="01-article" else "1161"
            result["checks"]["clipboard_matches"]=clip.strip().replace(",","") == expected.replace(",","")
        result["passed"]=all(result["checks"].values()) and result["exit"]==0
        (out/"result.json").write_text(json.dumps(result,indent=2))
        Gtk.main_quit()
        return False
    def worker():
        try:
            agent()
        except Exception as exc:
            (out/"harness-error.txt").write_text(repr(exc))
            GLib.idle_add(Gtk.main_quit)
    threading.Thread(target=worker,daemon=True).start()
    Gtk.main()
    for app in apps:
        if app.poll() is None: app.terminate()
    server.shutdown()
    app_log.close()
    if "passed" not in result: raise RuntimeError("No oracle result; see harness-error.txt")


if __name__ == "__main__":
    run()
