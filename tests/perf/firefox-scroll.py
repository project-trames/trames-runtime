#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run inside a graphical Linux guest. Reports page callbacks, not presentation.

Pass --wheel for an isolated WebDriver wheel action test without OS input.
Pass --reverse to return from the bottom instead of jumping to the top.
Pass --bilibili to measure the public homepage in a fresh Firefox profile.
The live run records counts and timings, never card titles or resource URLs.
"""
from contextlib import nullcontext
import http.server
import json
from pathlib import Path
import runpy
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib

PAGE = b"""<!doctype html><meta charset="utf-8"><title>Trames scroll probe</title>
<style>
body{margin:0;background:#142338}main{display:grid;grid-template-columns:repeat(4,1fr);gap:12px}
img{width:100%;height:180px;object-fit:cover;background:#31425a}
</style><main></main><script>
const decoded = [], failed = [], passes = [], view = () =>
  [innerWidth,innerHeight,devicePixelRatio,document.visibilityState];
let hidden = document.hidden;
document.onvisibilitychange = () => hidden ||= document.hidden;
const completed = () => decoded.length;
const cards = Array.from({length:112}, (_,n) => {
  const img = new Image();
  document.querySelector("main").append(img);
  return img;
});
function load(y) {
  const count = Math.min(cards.length,4*Math.ceil((y+innerHeight+192)/192));
  for (let i=0;i<count;i++) {
    if (cards[i].hasAttribute("src")) continue;
    cards[i].src = "/"+i+".png";
    cards[i].decode().then(()=>decoded.push([i,performance.now()]),()=>failed.push(i));
  }
}
"""

SCROLL = """
async function pass(reverse=false) {
  if (!reverse) scrollTo(0,0);
  await new Promise(requestAnimationFrame);
  const start = performance.now(), frames = [], before = completed(), from = scrollY;
  for (;;) {
    await new Promise(requestAnimationFrame);
    const elapsed = performance.now()-start;
    frames.push(elapsed);
    const distance = Math.min(3840,Math.round(elapsed*0.32));
    const y = reverse ? 3840-distance : distance;
    load(y);
    scrollTo(0,y);
    if (elapsed >= 12000) break;
  }
  const intervals = frames.map((t,i)=>t-(frames[i-1]||0)).sort((a,b)=>a-b);
  passes.push({start,frames,from,y:scrollY,view:view(),before,after:completed(),
    hz:frames.length*1000/frames.at(-1),p95_ms:intervals[Math.ceil(.95*frames.length)-1],
    max_ms:intervals.at(-1),over500:intervals.filter(t=>t>500).length});
}
"""

PAGE += SCROLL.encode() + b"""
async function run() {
  const viewport = view();
  await pass();
  await new Promise(r=>setTimeout(r,1200));
  await pass(location.hash === "#reverse");
  const requests = performance.getEntriesByType("resource")
    .filter(r=>r.initiatorType==="img").map(r=>[r.name.split("/").pop(),r.responseEnd]);
  document.body.dataset.result = JSON.stringify({ua:navigator.userAgent,
    origin:performance.timeOrigin,viewport,passes,requests,decoded,failed,hidden,
    requested:cards.filter(i=>i.hasAttribute("src")).length});
}
run().catch(e=>document.body.dataset.result=JSON.stringify({error:String(e)}));
</script>"""

# The live homepage owns its lazy loading. Don't force image decoding, change
# site preferences, or report completed loads as decoded frames.
HOMEPAGE = """
if (location.origin !== "https://www.bilibili.com" || location.pathname !== "/"
    || !document.querySelector(".bili-video-card")) return false;
const passes = [], view = () =>
  [innerWidth,innerHeight,devicePixelRatio,document.visibilityState];
const viewport = view();
let hidden = document.hidden;
document.addEventListener("visibilitychange", () => hidden ||= document.hidden);
const load = () => {};
const completed = () => Array.from(document.images).filter(i => i.complete && i.naturalWidth > 0).length;
function snapshot() {
  const cards = Array.from(document.querySelectorAll(".bili-video-card"));
  const loaded = i => i.complete && i.naturalWidth >= 150;
  const covers = cards.map(c => Array.from(c.querySelectorAll("img")).find(loaded)).filter(Boolean);
  const responses = performance.getEntriesByType("resource")
    .filter(e => e.initiatorType === "img" && e.responseEnd > 0);
  return {at_ms:performance.now(), images:completed(), cards:cards.length,
          covers:covers.length, image_responses:responses.length,
          first_response_ms:responses.length ? Math.min(...responses.map(e=>e.responseEnd)) : null};
}
""" + SCROLL + """
async function run() {
  const initial = snapshot();
  await new Promise(r => setTimeout(r, Math.max(0, 30000-performance.now())));
  const baseline = snapshot();
  await pass();
  const first = snapshot();
  await new Promise(r => setTimeout(r,1200));
  await pass();
  const repeat = snapshot();
  document.body.dataset.tramesScroll = JSON.stringify({origin:performance.timeOrigin,
    viewport,passes,initial,baseline,first,repeat,hidden,live:true});
}
run().catch(() => document.body.dataset.tramesScroll = JSON.stringify({error:"live scroll failed"}));
return true;
"""

WHEEL_PAGE = b"""<!doctype html><meta charset="utf-8"><title>Trames wheel latency probe</title>
<style>html{background:#1932ec}</style><body><script>
let hidden = document.hidden;
const wheels = [];
function save() {
  document.body.dataset.result = JSON.stringify({origin:performance.timeOrigin, hidden, wheels});
}
document.onvisibilitychange = () => { hidden ||= document.hidden; save(); };
addEventListener("wheel", event => {
  event.preventDefault();
  if (!event.isTrusted) return;
  const entry = [performance.now()];
  wheels.push(entry);
  document.documentElement.style.background = wheels.length % 2 ? "#ed3219" : "#1932ec";
  requestAnimationFrame(() => { entry.push(performance.now()); save(); });
}, {passive:false});
save();
</script>"""


def image(index):
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))

    # Distinct, deterministic 640x360 indexed PNGs prepared before Firefox starts.
    palette = bytes((index * 37 + i * 13) % 256 for i in range(768))
    row = bytes(range(256)) * 4
    pixels = b"".join(b"\0" + row[y:y+640] for y in range(360))
    header = struct.pack(">IIBBBBB", 640, 360, 8, 3, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"PLTE", palette)
            + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b""))


def measure(directory, helpers, wheel=False, reverse=False, bilibili=False):
    if sum((wheel, reverse, bilibili)) > 1:
        raise ValueError("choose one of --wheel, --reverse and --bilibili")
    files = {} if wheel or bilibili else {f"/{i}.png": image(i) for i in range(112)}
    files["/"] = WHEEL_PAGE if wheel else PAGE

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path not in files:
                self.send_error(404)
                return
            body = files[self.path]
            self.send_response(200)
            self.send_header("Content-Type", "text/html" if self.path == "/" else "image/png")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    prefs = {"marionette.port": port, "browser.shell.checkDefaultBrowser": False,
             "browser.startup.homepage_override.mstone": "ignore",
             "network.captive-portal-service.enabled": False, "network.connectivity-service.enabled": False}
    (directory / "user.js").write_text("".join(
        f"user_pref({json.dumps(k)}, {json.dumps(v)});\n" for k, v in prefs.items()))
    local = nullcontext() if bilibili else http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    with local as server:
        if server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
        start = time.monotonic()
        deadline = start + 150
        marks = {}

        def mark(stage):
            marks[stage] = round(time.monotonic() - start, 3)
            print(stage, marks[stage], file=sys.stderr, flush=True)

        process = subprocess.Popen(
            [shutil.which("firefox-esr") or "firefox", "--no-remote", "--profile", str(directory),
             "--marionette", "about:blank"], env=helpers["browser_environment"](directory),
            stdout=subprocess.DEVNULL, start_new_session=True)
        try:
            while process.poll() is None and time.monotonic() < deadline:
                try:
                    client = helpers["Marionette"](port, deadline)
                    break
                except (OSError, EOFError):
                    time.sleep(.25)
            else:
                raise RuntimeError("Firefox startup failed")
            with client.socket:
                mark("marionette_connected")
                capabilities = {"capabilities": {"alwaysMatch": {"pageLoadStrategy": "none"}}}
                client.command("WebDriver:NewSession", capabilities if bilibili else {})
                startup = time.monotonic() - start
                mark("session_ready")
                url = "https://www.bilibili.com/" if bilibili else f"http://127.0.0.1:{server.server_port}/"
                client.command("WebDriver:Navigate", {"url": url + ("#reverse" if reverse else "")})
                mark("navigated")
                def js(script):
                    data = client.command("WebDriver:ExecuteScript", {
                        "script": script, "args": [], "newSandbox": False, "sandbox": "default"})
                    return data.get("value", data) if isinstance(data, dict) else data

                if bilibili:
                    until = min(deadline - 30, time.monotonic() + 70)
                    while time.monotonic() < until:
                        time.sleep(2)
                        if js(HOMEPAGE) is True:
                            mark("homepage_cards")
                            break
                    else:
                        raise TimeoutError("Bilibili homepage cards unavailable")
                if wheel:
                    actions = []
                    time.sleep(2)
                    for _ in range(10):
                        sent = time.time_ns() // 1000
                        client.command("WebDriver:PerformActions", {"actions": [
                            {"type": "wheel", "id": "probe", "actions": [
                                {"type": "scroll", "duration": 0, "origin": "viewport",
                                 "x": 300, "y": 300, "deltaX": 0, "deltaY": 120}]}]})
                        actions.append([sent, time.time_ns() // 1000])
                        time.sleep(.75)
                else:
                    time.sleep(24)
                while time.monotonic() < deadline:
                    result = js("return document.body.dataset.tramesScroll || null" if bilibili
                                else "return document.body.dataset.result || null")
                    if result:
                        result = json.loads(result)
                        if "error" in result:
                            raise RuntimeError(result["error"])
                        break
                    time.sleep(1)
                else:
                    raise TimeoutError("scroll did not complete")
                mark("scroll_report")
                client.command("Marionette:Quit", {"flags": ["eAttemptQuit"]})
            if process.wait(timeout=20):
                raise RuntimeError("Firefox did not exit cleanly")
            mark("browser_exit")
            result["milestones_s"] = marks
            result["startup_s"] = startup
            if wheel:
                result["actions_us"] = actions
                result["valid"] = (not result["hidden"] and len(result["wheels"]) == len(actions)
                                   and all(len(pair) == 2 for pair in result["wheels"]))
                return result
            result["reverse"] = reverse
            expected = [(0, 3840), (3840, 0) if reverse else (0, 3840)]
            loaded = result["first"]["covers"] > 0 if bilibili else not result["failed"]
            result["valid"] = (not result["hidden"] and loaded
                               and [(p["from"], p["y"]) for p in result["passes"]] == expected
                               and all(p["view"] == result["viewport"] for p in result["passes"]))
            return result
        finally:
            if process.poll() is None:
                helpers["stop"](process)
            if server:
                server.shutdown()


if __name__ == "__main__":
    qa = runpy.run_path(str(Path(__file__).resolve().parents[1] / "acceptance/release/guest.py"))
    with tempfile.TemporaryDirectory() as tmp:
        print(json.dumps(measure(Path(tmp), qa, wheel="--wheel" in sys.argv,
                                 reverse="--reverse" in sys.argv, bilibili="--bilibili" in sys.argv)))
