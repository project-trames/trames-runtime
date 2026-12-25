#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run inside a graphical Linux guest. Reports page callbacks, not presentation.

Pass --wheel for an isolated WebDriver wheel action test without OS input.
Pass --reverse to return from the bottom instead of jumping to the top.
Pass --bilibili to measure the public homepage in a fresh Firefox profile.
Pass --batch to load the fixed PNG set without scrolling or frame pacing.
Pass --repeat-batch [N] for N warm replays with fresh URLs (default 2).
Pass --request-sweep to follow the repeated PNG batches with constant-byte HTTP requests.
Pass --transport-sweep to isolate response framing and TCP_NODELAY on 112 requests.
Pass --observe-exit to retain a failed report and observe a late shutdown.
Pass --viewport WIDTH HEIGHT DPR to match a reference run before navigation.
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
  const urls = new Set(covers.map(i => i.currentSrc || i.src));
  const times = responses.filter(e => urls.has(e.name)).map(e => e.responseEnd).sort((a,b)=>a-b);
  return {at_ms:performance.now(), images:completed(), cards:cards.length,
          covers:covers.length, image_responses:responses.length,
          first_cover_response_ms:times[0] ?? null, twelfth_cover_response_ms:times[11] ?? null,
          fcp_ms:performance.getEntriesByName("first-contentful-paint")[0]?.startTime ?? null,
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
  const viewport = [innerWidth, innerHeight, devicePixelRatio, document.visibilityState];
  document.body.dataset.result = JSON.stringify({origin:performance.timeOrigin, hidden, wheels, viewport});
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


PNG_BATCH = b"""<!doctype html><meta charset="utf-8"><title>Trames PNG batch</title>
<body>Loading images<script>
let hidden = document.hidden;
document.onvisibilitychange = () => hidden ||= document.hidden;
const viewport = [innerWidth, innerHeight, devicePixelRatio, document.visibilityState];
async function phase(inputs, run) {
  const start = performance.now(), completed = [];
  await Promise.all(inputs.map(async (input, i) => {
    await run(input, i);
    completed.push([i, performance.now() - start]);
  }));
  return {start, completed};
}
async function decode(url) {
  const img = new Image();
  img.src = url;
  await img.decode();
  if (img.naturalWidth !== 640 || img.naturalHeight !== 360) throw Error("PNG geometry");
}
async function batch(round) {
  const urls = Array.from({length:112}, (_, i) => "/" + i + ".png" + (round ? "?"+round : ""));
  // First a fresh end-to-end batch. Then time fetching and decoding separately
  // on the same bytes. Blob URLs are unique and created outside the timer.
  const direct = await phase(urls, decode);
  const blobs = [];
  const fetch_batch = await phase(urls, async (url, i) => {
    const response = await fetch(url, {cache:"no-store"});
    if (!response.ok) throw Error("HTTP " + response.status);
    blobs[i] = await response.blob();
  });
  const local = blobs.map(blob => URL.createObjectURL(blob));
  try {
    const blob_decode = await phase(local, decode);
    return {origin:performance.timeOrigin, viewport, hidden, direct, fetch_batch,
            blob_decode, sizes:blobs.map(blob => blob.size)};
  } finally {
    local.forEach(url => URL.revokeObjectURL(url));
  }
}
async function run() {
  const transport = location.hash === "#transport";
  const first = await batch(0);
  if (location.hash === "#repeat" || transport || location.hash === "#sweep") {
    first.replays = [];
    for (const [round, delay] of REPLAY_SCHEDULE) {
      await new Promise(resolve => setTimeout(resolve, delay));
      first.replays.push(await batch(round));
    }
  }
  if (transport || location.hash === "#sweep") {
    // Same compressed bytes, no image decoding. Record actual connection
    // counts at the server rather than inferring reuse from HTTP version.
    first.fan = [];
    const total = first.sizes.reduce((a, b) => a + b, 0);
    const modes = ["close", "keep", "joined", "nodelay", "shortone"];
    const order = transport ? modes.concat(modes.slice().reverse()) : ["close", "keep"];
    for (const kind of order) {
      for (const n of (transport ? [112] : [1, 7, 28, 112, 112, 28, 7, 1])) {
        await new Promise(resolve => setTimeout(resolve, 300));
        const seq = first.fan.length;
        if (transport) performance.clearResourceTimings();
        const js = [];
        const start = performance.now();
        const pieces = await Promise.all(Array.from({length:n}, async (_, i) => {
          const r = await fetch("/fan/" + n + "/" + i + "?" + kind + "-" + seq,
                                {cache:"no-store"});
          if (!r.ok) throw Error("request sweep failed");
          if (!transport) return await r.blob();
          const header = performance.now();
          const blob = await r.blob();
          js.push(performance.now() - header);
          return blob;
        }));
        const dt = performance.now() - start;
        const bytes = pieces.reduce((a, b) => a + b.size, 0);
        if (bytes !== total) throw Error("wrong response length");
        const sample = {kind, n, dt, bytes};
        if (transport) {
          const entries = performance.getEntriesByType("resource")
            .filter(e => e.name.includes("/fan/") && e.name.endsWith("?" + kind + "-" + seq));
          if (entries.length !== n) throw Error("incomplete Resource Timing data");
          // min, p50, p90, max per request, milliseconds. Spans overlap across requests.
          const stats = values => {
            values.sort((a, b) => a - b);
            return [values[0], values[55], values[100], values[111]];
          };
          sample.net = entries.length;
          sample.queue = stats(entries.map(e => e.requestStart - e.startTime));
          sample.ttfb = stats(entries.map(e => e.responseStart - e.requestStart));
          sample.drain = stats(entries.map(e => e.responseEnd - e.responseStart));
          sample.js = stats(js);
        }
        first.fan.push(sample);
      }
    }
  }
  document.body.dataset.result = JSON.stringify(first);
}
run().catch(e=>document.body.dataset.result=JSON.stringify({error:String(e)}));
</script>"""


def batch_rates(result, sizes):
    """Require one completion per input. Includes Firefox scheduling and callbacks."""
    if result["sizes"] != sizes:
        raise ValueError("different PNG inputs")
    rates = {}
    last = 0
    for name in ("direct", "fetch_batch", "blob_decode"):
        phase = result[name]
        indices, times = zip(*phase["completed"])
        if (sorted(indices) != list(range(len(sizes))) or phase["start"] < last
                or list(times) != sorted(times) or times[0] < 0 or not times[-1] > 0):
            raise ValueError(f"incomplete or unordered PNG batch {name}")
        last = phase["start"] + times[-1]
        rates[name] = len(sizes) * 1000 / times[-1]
    return rates


def shutdown_sample(pid):
    """Only the test browser's own threads, without paths or command lines."""
    threads = []
    for path in sorted(Path("/proc", str(pid), "task").glob("*/stat")):
        try:
            name, fields = path.read_text(errors="replace").rsplit(")", 1)
            fields = fields.split()
            row = [int(path.parent.name), name.partition("(")[2], fields[0],
                   int(fields[11]), int(fields[12])]
        except (OSError, ValueError, IndexError):
            continue  # A thread may have finished during enumeration.
        if fields[0] == "R":
            try:
                counters = path.with_name("io").read_text().splitlines()
                row.append({k: int(v) for k, _, v in (line.partition(":") for line in counters)
                            if k in ("rchar", "wchar", "syscr", "syscw")})
            except (OSError, ValueError):
                pass
        threads.append(row)
    return threads


def wait_for_exit(process, observe_exit, report, marks):
    """The first 20 seconds are identical in timing and diagnostic runs."""
    try:
        return process.wait(timeout=20)
    except subprocess.TimeoutExpired:
        if not observe_exit:
            raise
        partial = dict(report, valid=False, partial=True, milestones_s=marks,
                       shutdown_timeout_s=20, pid=process.pid)
        print(json.dumps(partial), flush=True)
        start = time.monotonic()
        for until in (5, 20, 60):
            elapsed = time.monotonic() - start
            print("shutdown_wait", round(elapsed, 3), json.dumps(shutdown_sample(process.pid)),
                  file=sys.stderr, flush=True)
            try:
                code = process.wait(timeout=max(0, until - (time.monotonic() - start)))
            except subprocess.TimeoutExpired:
                continue
            print("late_exit", code, round(time.monotonic() - start, 3), file=sys.stderr, flush=True)
            break
        raise


def match_viewport(client, width, height, scale):
    # WebDriver sizes the outside of the window. Measure the actual decoration
    # and toolbar area, which varies with the Wayland compositor and profile.
    for attempt in range(4):
        dims = client.command("WebDriver:ExecuteScript", {
            "script": "return [outerWidth,outerHeight,innerWidth,innerHeight,devicePixelRatio]",
            "args": [], "newSandbox": False, "sandbox": "default"})["value"]
        if dims[2:] == [width, height, scale]:
            return
        if attempt == 3 or dims[4] != scale:
            raise RuntimeError(f"requested viewport {(width, height, scale)}, got {dims[2:]}")
        client.command("WebDriver:SetWindowRect", {"width": width + dims[0] - dims[2],
                                                   "height": height + dims[1] - dims[3]})
        time.sleep(.55)


def measure(directory, helpers, wheel=False, reverse=False, bilibili=False, batch=False,
            observe_exit=False, viewport=None, repeat_batch=False, request_sweep=False,
            transport_sweep=False):
    if request_sweep and transport_sweep:
        raise ValueError("choose one HTTP sweep")
    request_sweep = request_sweep or transport_sweep
    # Preserve the original two-replay flag and callers of measure(..., True).
    if repeat_batch is True or (request_sweep and not repeat_batch):
        repeat_batch = 2
    if repeat_batch < 0:
        raise ValueError("negative PNG replay count")
    batch = batch or bool(repeat_batch)
    if sum((wheel, reverse, bilibili, batch)) > 1:
        raise ValueError("choose one of --wheel, --reverse, --bilibili and --batch")
    files = {} if wheel or bilibili else {f"/{i}.png": image(i) for i in range(112)}
    if batch:
        schedule = [[i, 10000 if i == 1 else 2000] for i in range(1, repeat_batch + 1)]
        plan = json.dumps(schedule, separators=(",", ":")).encode("ascii")
        files["/"] = PNG_BATCH.replace(b"REPLAY_SCHEDULE", plan)
    else:
        files["/"] = WHEEL_PAGE if wheel else PAGE

    modes = ("close", "keep")
    if transport_sweep:
        modes += ("joined", "nodelay", "shortone")
    connections = []
    if request_sweep:
        stream = b"".join(files[f"/{i}.png"] for i in range(112))
        for n in (1, 7, 28, 112):
            for i in range(n):
                start = len(stream) * i // n
                files[f"/fan/{n}/{i}"] = stream[start:len(stream) * (i + 1) // n]

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            path = self.path.partition("?")[0] if repeat_batch else self.path
            if path not in files:
                self.send_error(404)
                return
            kind = None
            if request_sweep and path.startswith("/fan/"):
                kind, _, seq = self.path.partition("?")[2].partition("-")
                if kind not in modes or not seq.isdecimal():
                    self.send_error(400)
                    return
                self.close_connection = kind in ("close", "shortone")
                if transport_sweep:
                    self.connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY,
                                               int(kind == "nodelay"))
                if not self.close_connection:
                    self.protocol_version = "HTTP/1.1"
                connections.append((int(seq), not hasattr(self, "started_sweep")))
                self.started_sweep = True
            body = files[path]
            self.send_response(200)
            self.send_header("Content-Type", "text/html" if self.path == "/" else "image/png")
            self.send_header("Content-Length", str(len(body)))
            if batch:
                self.send_header("Cache-Control", "no-store")
            if kind in ("joined", "shortone"):
                self._headers_buffer.extend([b"\r\n", body])
                self.flush_headers()
                return
            self.end_headers()
            self.wfile.write(body)

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    prefs = {"marionette.port": port, "browser.shell.checkDefaultBrowser": False,
             "browser.startup.homepage_override.mstone": "ignore",
             "network.captive-portal-service.enabled": False, "network.connectivity-service.enabled": False}
    if viewport:
        prefs["layout.css.devPixelsPerPx"] = str(float(viewport[2]))
    (directory / "user.js").write_text("".join(
        f"user_pref({json.dumps(k)}, {json.dumps(v)});\n" for k, v in prefs.items()))
    local = nullcontext() if bilibili else http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    with local as server:
        if server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
        start = time.monotonic()
        deadline = start + 150 + 3 * max(0, repeat_batch - 2)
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
                if viewport:
                    match_viewport(client, *viewport)
                    mark("viewport_ready")
                url = "https://www.bilibili.com/" if bilibili else f"http://127.0.0.1:{server.server_port}/"
                fragment = "#reverse" if reverse else "#repeat" if repeat_batch else ""
                if request_sweep:
                    fragment = "#transport" if transport_sweep else "#sweep"
                client.command("WebDriver:Navigate", {"url": url + fragment})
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
                elif not batch:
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
            if wait_for_exit(process, observe_exit, result, marks):
                raise RuntimeError("Firefox did not exit cleanly")
            mark("browser_exit")
            result["milestones_s"] = marks
            result["startup_s"] = startup
            if viewport and result["viewport"][:3] != list(viewport):
                raise RuntimeError(f"viewport changed after navigation: {result['viewport']}")
            if batch:
                if request_sweep:
                    order = modes + modes[::-1] if transport_sweep else modes
                    counts = (112,) if transport_sweep else (1, 7, 28, 112, 112, 28, 7, 1)
                    expected = [(kind, n) for kind in order for n in counts]
                    if [(e["kind"], e["n"]) for e in result["fan"]] != expected:
                        raise ValueError("incomplete HTTP request sweep")
                    for i, entry in enumerate(result["fan"]):
                        requests = [first for seq, first in connections if seq == i]
                        if len(requests) != entry["n"] or entry["bytes"] != len(stream):
                            raise ValueError("incorrect HTTP request count or size")
                        entry["new_connections"] = sum(requests)
                sizes = [len(files[f"/{i}.png"]) for i in range(112)]
                replays = result.get("replays", [])
                if len(replays) != repeat_batch:
                    raise ValueError("unexpected PNG replay count")
                for item in [result, *replays]:
                    item["images_per_s"] = batch_rates(item, sizes)
                    item["valid"] = (not item["hidden"] and item["viewport"][-1] == "visible"
                                     and item["viewport"] == result["viewport"]
                                     and item["origin"] == result["origin"])
                result["valid"] &= all(item["valid"] for item in replays)
                return result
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
            # A crashed browser can leave its reporter holding the test pipes.
            # The probe owns the whole process group via start_new_session.
            if process.poll() != 0:
                helpers["stop"](process)
            if server:
                server.shutdown()


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repeat-batch", nargs="?", type=int, const=2, default=False, metavar="N")
    for option in ("wheel", "batch", "request-sweep", "transport-sweep",
                   "observe-exit", "reverse", "bilibili"):
        parser.add_argument("--" + option, action="store_true")
    parser.add_argument("--viewport", nargs=3, metavar=("WIDTH", "HEIGHT", "DPR"))
    args = parser.parse_args()
    if args.repeat_batch is not False and args.repeat_batch < 1:
        parser.error("--repeat-batch needs a positive count (use --batch for one pass)")
    if args.viewport:
        w, h, scale = args.viewport
        args.viewport = int(w), int(h), float(scale)
    qa = runpy.run_path(str(Path(__file__).resolve().parents[1] / "acceptance/release/guest.py"))
    with tempfile.TemporaryDirectory() as tmp:
        print(json.dumps(measure(Path(tmp), qa, **vars(args))))
