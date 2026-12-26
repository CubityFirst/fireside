#!/usr/bin/env python3
"""Opens a build of the browser app in real browsers, unseen, and fails if it doesn't start in one.

    python3 tools/check-web.py target/web firefox google-chrome     # after tools/build-web.sh

Browsers are commands or paths: Firefox, or anything made from Chromium. Each gets an empty profile of its
own. The app counts as started once its loading page is gone, it has drawn something, and two seconds pass
without an error.
"""

import functools
import http.server
import os
import pathlib
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time

PATIENCE = 90  # seconds, for a busy computer that draws without a graphics card

# Goes at the end of the page, and says how it went. Rune announces its first picture, and marks what goes
# wrong after the loading page.
REPORT = rb"""
<script>{
const browser = navigator.userAgent.match(/(Firefox|Chrome|Edg)\/[\d.]+/g)?.pop();
const tell = (what) => { clearInterval(looking); fetch('/report', { method: 'POST', body: `${what} (${browser})` }); };
const find = (what) => document.querySelector(what);
let drawn = false, good = 0;
addEventListener('runepresent', () => { drawn = true; });
const looking = setInterval(() => {
    if (find('#status.failed')) tell(find('#status-note')?.textContent || 'it failed');
    else if (find('[data-rune-error]')) tell(find('[data-rune-error]').textContent);
    else if (find('[data-rune-panicked]')) tell('it crashed');
    else if (drawn && !find('#status') && ++good === 20) tell('started');
}, 100);
}</script>
"""


class Site(http.server.SimpleHTTPRequestHandler):
    extensions_map = {**http.server.SimpleHTTPRequestHandler.extensions_map, ".js": "text/javascript", ".wasm": "application/wasm"}

    def __init__(self, *args, reports, **more):
        self.reports = reports
        super().__init__(*args, **more)

    def do_GET(self):
        if self.path != "/":
            return super().do_GET()
        page = (pathlib.Path(self.directory) / "index.html").read_bytes() + REPORT
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(page)))
        self.end_headers()
        self.wfile.write(page)

    def do_POST(self):
        self.reports.put(self.rfile.read(int(self.headers["Content-Length"])).decode())
        self.send_response(204)
        self.end_headers()

    def log_message(self, *_):
        pass


class Server(http.server.ThreadingHTTPServer):
    request_queue_size = 128  # Windows refuses what's over it, and a page asks for a dozen scripts at once

    def handle_error(self, request, client_address):
        if not isinstance(sys.exception(), ConnectionError):  # a browser that's closed stops reading
            super().handle_error(request, client_address)


def check(site: str, browser: str) -> str | None:
    """What became of the app in `browser`: "started" and its version if all is well, None if it never said."""
    reports = queue.Queue()
    server = Server(("127.0.0.1", 0), functools.partial(Site, directory=site, reports=reports))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://localhost:{server.server_port}/"
    profile = tempfile.mkdtemp(prefix="check-web-")
    if "firefox" in pathlib.Path(browser).name.lower():
        options = ["--headless", "--no-remote", "--wait-for-browser", "--profile", profile]
    else:
        options = ["--headless=new", f"--user-data-dir={profile}", "--no-first-run", "--no-default-browser-check"]
    running = subprocess.Popen([browser, *options, url], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        return reports.get(timeout=PATIENCE)
    except queue.Empty:
        return None
    finally:
        running.terminate()
        try:
            running.wait(timeout=20)
        except subprocess.TimeoutExpired:
            running.kill()
        server.shutdown()
        # The browser's last processes can hold on to its files for a moment.
        until = time.monotonic() + 5
        shutil.rmtree(profile, ignore_errors=True)
        while os.path.exists(profile) and time.monotonic() < until:
            time.sleep(0.2)
            shutil.rmtree(profile, ignore_errors=True)


def main() -> int:
    if len(sys.argv) < 3:
        print(__doc__, file=sys.stderr)
        return 2
    site, *browsers = sys.argv[1:]
    failed = False
    for browser in browsers:
        # A browser that says nothing gets another go: now and then one hangs before it opens anything.
        result = check(site, browser)
        if not result:
            print(f"{browser}: nothing after {PATIENCE} seconds, trying again", flush=True)
            result = check(site, browser) or f"nothing after {PATIENCE} seconds"
        print(f"{browser}: {result}", flush=True)
        failed |= not result.startswith("started")
    return failed


if __name__ == "__main__":
    sys.exit(main())
