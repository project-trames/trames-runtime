#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Inside a graphical guest, play a short local H.264 MP4 with Firefox.

Usage: python3 firefox-video.py clip.mp4 [path/to/acceptance/release/guest.py]
Capture TRAMES_VIDEO_TRACE=1 on the host separately to check plane imports.
The clip must be a small self-contained MP4 with its moov atom at the front.
"""
import http.server
import json
from pathlib import Path
import runpy
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

PAGE = b"""<!doctype html><meta charset="utf-8"><title>Trames video test</title>
<video muted autoplay playsinline src="/clip.mp4"></video><script>
const v = document.querySelector("video");
let frames = 0;
function frame() { frames++; v.requestVideoFrameCallback(frame); }
v.requestVideoFrameCallback(frame);
v.onerror = () => document.title = JSON.stringify({error:v.error.message});
v.onended = () => {
  const q = v.getVideoPlaybackQuality();
  document.title = JSON.stringify({callbacks:frames, width:v.videoWidth,
    height:v.videoHeight, total:q.totalVideoFrames, dropped:q.droppedVideoFrames});
};
</script>"""


def measure(directory, clip, helpers):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path == "/":
                body, mime = PAGE, "text/html"
            elif self.path == "/clip.mp4":
                body, mime = clip, "video/mp4"
            else:
                self.send_error(404)
                return
            # For this small fast-start fixture a full HTTP 200 response suffices.
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    prefs = {"marionette.port": port, "browser.shell.checkDefaultBrowser": False,
             "browser.startup.homepage_override.mstone": "ignore",
             "network.captive-portal-service.enabled": False, "network.connectivity-service.enabled": False,
             "media.ffmpeg.vaapi.enabled": True, "media.ffmpeg.disable-software-fallback": True,
             "media.autoplay.default": 0}
    (directory / "user.js").write_text("".join(
        f"user_pref({json.dumps(k)}, {json.dumps(v)});\n" for k, v in prefs.items()))
    env = helpers["browser_environment"](directory)
    env.pop("MOZ_LOG_FILE", None)
    env.update(MOZ_DRM_DEVICE="/dev/dri/renderD128", MOZ_LOG="PlatformDecoderModule:5,FFmpegVideo:5")
    log = directory / "firefox.log"
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server, log.open("wb") as output:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        firefox = shutil.which("firefox-esr") or "firefox"
        process = subprocess.Popen([firefox, "--no-remote", "--profile", str(directory),
                                    "--marionette", "about:blank"], env=env, start_new_session=True,
                                   stdout=output, stderr=output)
        deadline = time.monotonic() + 100
        try:
            while process.poll() is None and time.monotonic() < deadline:
                try:
                    client = helpers["Marionette"](port, deadline)
                    break
                except (OSError, EOFError):
                    time.sleep(0.25)
            else:
                raise RuntimeError("Firefox startup failed")
            with client.socket:
                client.command("WebDriver:NewSession", {})
                client.command("WebDriver:Navigate", {"url": f"http://127.0.0.1:{server.server_port}/"})
                while time.monotonic() < deadline:
                    title = client.command("WebDriver:GetTitle", {})["value"]
                    if title.startswith("{"):
                        result = json.loads(title)
                        break
                    time.sleep(0.25)
                else:
                    raise TimeoutError("No ended event")
                client.command("Marionette:Quit", {"flags": ["eAttemptQuit"]})
            if process.wait(timeout=15):
                raise RuntimeError("Firefox did not exit cleanly")
        finally:
            server.shutdown()
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
    messages = log.read_text(errors="replace")
    result["vaapi"] = "VA-API FFmpeg init successful" in messages
    result["shmem"] = "Create a video data from a shmem image" in messages
    print(json.dumps(result), flush=True)
    if ("error" in result or not result["vaapi"] or result["shmem"] or
            not result["callbacks"] or result["total"] <= result["dropped"]):
        raise RuntimeError("Missing hardware playback or visible frames")


if __name__ == "__main__":
    helper = Path(__file__).resolve().parents[1] / "acceptance/release/guest.py"
    with tempfile.TemporaryDirectory(prefix="trames-video-") as profile:
        measure(Path(profile), Path(sys.argv[1]).read_bytes(),
                runpy.run_path(sys.argv[2] if len(sys.argv) > 2 else str(helper)))
