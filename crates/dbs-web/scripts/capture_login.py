"""Open a visible browser so a person can sign in, then save the session.

Run by `dbs-web`'s capture job as
`python -u -c <this source> <kind> <login_url> <out> <timeout_secs>`:

- `browser_session`: `out` is the persistent profile directory. The
  connector reopens it later with Playwright's own Chromium, so the
  login uses that same browser.
- `browser_cookies` / `browser_storage_state`: the login runs in a
  throwaway profile, preferring the installed Chrome or Edge (Google
  refuses sign-in from browsers it flags as automated). Its Playwright
  storage state (cookies plus local storage) is written to `out` as
  JSON. The caller turns it into the file the connector reads.

The person finishes by closing the browser window. The state is read
every second while the window is open, because nothing can be read
once it has closed. If `timeout_secs` passes first, the browser is
closed and the session saved as it was.

A Chrome or Edge whose enterprise policy disallows developer tools is
skipped: it opens a window but never shows Playwright a tab, so the
launch would only return once the person closed it.

Remote mode (a fifth argument, `remote`): the browser runs headless and the
person drives it from the web UI. Each screencast frame is printed as a
`\x01F <base64 jpeg>` line, and the person's input arrives on stdin as one
JSON object per line (`down`/`up`/`wheel`/`key`/`text`, then `done` to save
or `cancel`, which also is what a closed stdin means).

An optional `login_cookie=NAME` argument names the cookie that proves the
person is signed in. Without a live copy in what was captured, nothing is
saved and the run fails, so a blocked or abandoned sign-in cannot replace
a working session.

Exit codes: 0 saved; 1 failed (reason on stderr); 3 no browser could be
started (the caller installs Playwright's Chromium and tries again).
"""

import json
import os
import queue
import shutil
import sys
import tempfile
import threading
import time
from pathlib import Path

LAUNCH_ARGS = ["--disable-blink-features=AutomationControlled"]
# Without this flag the browser shows the "controlled by automated
# software" bar and Google rejects the sign-in.
IGNORE_DEFAULT_ARGS = ["--enable-automation"]
NO_BROWSER_EXIT = 3


VIEWPORT = {"width": 1024, "height": 720}
FRAME_PREFIX = "\x01F "
# How often the remote loop pumps frames and applies input. Measured with
# real Chromium: a 40 ms loop capped an animating page at ~23 fps and added
# up to 40 ms to each input; 20 ms roughly doubles the frame ceiling.
LOOP_MS = 20
# How long an installed browser gets to show Playwright its first tab.
INSTALLED_LAUNCH_TIMEOUT_MS = 30_000
# How long closing the browser, or Playwright itself, may take.
CLOSE_TIMEOUT = 10.0
# Where each installed browser's enterprise policies live on Windows.
POLICY_KEYS = {
    "chrome": r"SOFTWARE\Policies\Google\Chrome",
    "msedge": r"SOFTWARE\Policies\Microsoft\Edge",
}


def devtools_blocked(channel: "str | None") -> bool:
    """Whether policy forbids developer tools (value 2) in `channel`."""
    if sys.platform != "win32" or channel not in POLICY_KEYS:
        return False
    import winreg

    for hive in (winreg.HKEY_LOCAL_MACHINE, winreg.HKEY_CURRENT_USER):
        try:
            with winreg.OpenKey(hive, POLICY_KEYS[channel]) as key:
                return winreg.QueryValueEx(key, "DeveloperToolsAvailability")[0] == 2
        except OSError:  # no policy in this hive
            pass
    return False


def bounded(call, on_hang) -> None:
    """Runs `call`, ignoring its errors. If it has not returned after
    `CLOSE_TIMEOUT` seconds, `on_hang` runs on another thread and must end
    the process: Playwright's sync API can't be interrupted or used from
    there."""
    timer = threading.Timer(CLOSE_TIMEOUT, on_hang)
    timer.daemon = True
    timer.start()
    try:
        call()
    except Exception:  # noqa: BLE001 - already closed
        pass
    finally:
        timer.cancel()


def sandbox_off_args(headless: bool, platform: str = sys.platform) -> list:
    """Default args to drop so a desktop browser keeps its sandbox.

    Playwright adds `--no-sandbox` by default, which makes Chrome show an
    "unsupported command-line flag" bar. A headed browser on Windows or macOS
    runs fine sandboxed; headless (the server) and Linux (often root or in a
    container) keep the default.
    """
    return [] if headless or platform.startswith("linux") else ["--no-sandbox"]


def open_login_page(page, login_url: str, headless: bool = False) -> None:
    """Navigates to the sign-in page.

    Only the navigation committing is awaited (a slow page keeps loading).
    On failure a headed window stays open so the person can type the
    address; a headless browser has no address bar, so the failure propagates.
    """
    try:
        page.goto(login_url, wait_until="commit", timeout=60_000)
    except Exception as e:  # noqa: BLE001 - reported or handled below
        if headless:
            raise
        print(
            f"Could not open {login_url} ({failure_line(e)}); "
            "type the address in the browser window yourself.",
            flush=True,
        )


_VERSION: dict = {}


def chromium_version(pw) -> str:
    """Playwright's Chromium version, e.g. "141.0.7390.37".

    Only a launched `Browser` knows it (`BrowserType` has no `version`), so a
    throwaway headless browser is started once and the answer kept.
    """
    if "v" not in _VERSION:
        browser = pw.chromium.launch(headless=True)
        try:
            _VERSION["v"] = browser.version
        finally:
            browser.close()
    return _VERSION["v"]


def browser_user_agent(version: str) -> str:
    """The user agent a normal desktop Chrome of `version` sends.

    Headless Chromium announces itself as "HeadlessChrome" in the user agent,
    which sites use to challenge or refuse a sign-in. This is the same
    browser with the marker removed; the platform stays the real one, so it
    still agrees with what the page can read elsewhere.
    """
    platform = {
        "win32": "Windows NT 10.0; Win64; x64",
        "darwin": "Macintosh; Intel Mac OS X 10_15_7",
    }.get(sys.platform, "X11; Linux x86_64")
    return (
        f"Mozilla/5.0 ({platform}) AppleWebKit/537.36 (KHTML, like Gecko) "
        f"Chrome/{version} Safari/537.36"
    )


def ensure_page(context, wait: float = 5.0) -> None:
    """Makes sure `context` has a page, giving the browser's own first tab a
    moment to appear before opening one (a real Chrome can report no pages
    yet, and opening one then fails if it is still starting or died)."""
    deadline = time.monotonic() + wait
    while not context.pages and time.monotonic() < deadline:
        time.sleep(0.1)
    if not context.pages:
        context.new_page()


def close_quietly(context) -> None:
    """Closes a browser that failed to start properly, ignoring errors."""
    try:
        if context is not None:
            context.close()
    except Exception:  # noqa: BLE001 - already gone
        pass


def launch(pw, profile: Path, channels: list, headless: bool = False):
    """The first browser in `channels` that starts (None = bundled)."""
    errors = []
    for channel in channels:
        if devtools_blocked(channel):
            print(
                f"Not using {channel}: its enterprise policy disallows developer tools.",
                flush=True,
            )
            continue
        kwargs = dict(
            user_data_dir=str(profile),
            headless=headless,
            args=LAUNCH_ARGS,
            ignore_default_args=IGNORE_DEFAULT_ARGS + sandbox_off_args(headless),
        )
        if headless:
            kwargs["viewport"] = VIEWPORT
            kwargs["user_agent"] = browser_user_agent(chromium_version(pw))
            kwargs["locale"] = "en-US"
        else:
            kwargs["no_viewport"] = True
        if channel:
            kwargs["channel"] = channel
        if channel in POLICY_KEYS:
            kwargs["timeout"] = INSTALLED_LAUNCH_TIMEOUT_MS
        context = None
        try:
            context = pw.chromium.launch_persistent_context(**kwargs)
            ensure_page(context)
            return context
        except Exception as e:  # noqa: BLE001 - try the next browser
            errors.append(f"{channel or 'Playwright Chromium'}: {failure_line(e)}")
            # Closing a browser that died during the launch never returns.
            if type(e).__name__ != "TargetClosedError":
                close_quietly(context)
    print("could not start a browser: " + "; ".join(errors), file=sys.stderr)
    sys.exit(NO_BROWSER_EXIT)


def local_storage(page) -> "dict | None":
    """`{"origin", "localStorage"}` for an open page, in storageState's shape."""
    try:
        return page.evaluate(
            "() => ({origin: location.origin, localStorage:"
            " Object.keys(localStorage).map(k => ({name: k, value: localStorage.getItem(k)}))})"
        )
    except Exception:  # noqa: BLE001 - navigating, closed, or an opaque origin
        return None


def snapshot(context) -> dict:
    """The session in Playwright's storageState shape, without opening tabs.

    `context.storage_state()` is not used: to read local storage it opens
    a page for every origin that has some, which flashes a tab on screen
    each time it is called, once a second, so the person can't sign in.
    Cookies come from the browser directly; local storage only from the
    tabs the person already has open.
    """
    origins = {}
    for page in context.pages:
        entry = local_storage(page)
        if entry and entry["origin"].startswith("http"):
            origins[entry["origin"]] = entry
    return {"cookies": context.cookies(), "origins": list(origins.values())}


def wait_for_close(context, timeout: float, on_hang):
    """The context's last session snapshot before the window closed.

    `on_hang(snapshot)` ends the process if closing the browser hangs."""
    state = None
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if not context.pages:
                break
            state = snapshot(context)
        except Exception:  # noqa: BLE001 - the browser was closed
            break
        time.sleep(1)
    else:
        print("Timed out waiting; saving the session as it is now.", flush=True)
    bounded(context.close, lambda: on_hang(state))
    return state


def read_stdin(commands: queue.Queue) -> None:
    """Queues each JSON line from stdin; `None` marks the end of input."""
    for line in sys.stdin:
        try:
            commands.put(json.loads(line))
        except ValueError:
            continue
    commands.put(None)


def apply_input(page, command: dict) -> None:
    """Replays one validated input command from the web UI on `page`."""
    kind = command.get("t")
    if kind in ("down", "up", "wheel"):
        page.mouse.move(command["x"], command["y"])
    if kind == "down":
        page.mouse.down()
    elif kind == "up":
        page.mouse.up()
    elif kind == "wheel":
        page.mouse.wheel(0, command["dy"])
    elif kind == "key":
        page.keyboard.press(command["key"])
    elif kind == "text":
        page.keyboard.type(command["text"])


def screencast(context, page, frames: queue.Queue):
    """Starts streaming `page`; returns the CDP session to stop it with."""
    cdp = context.new_cdp_session(page)
    cdp.on("Page.screencastFrame", lambda f: frames.put((cdp, f)))
    cdp.send(
        "Page.startScreencast",
        {"format": "jpeg", "quality": 60, "maxWidth": VIEWPORT["width"], "maxHeight": VIEWPORT["height"]},
    )
    return cdp


def pump_frames(frames: queue.Queue) -> None:
    """Prints queued frames (the newest wins) and acknowledges them all."""
    latest = None
    while True:
        try:
            cdp, frame = frames.get_nowait()
        except queue.Empty:
            break
        latest = frame
        try:
            cdp.send("Page.screencastFrameAck", {"sessionId": frame["sessionId"]})
        except Exception:  # noqa: BLE001 - the page went away
            pass
    if latest:
        print(FRAME_PREFIX + latest["data"], flush=True)


def wait_for_remote(context, timeout: float):
    """Like `wait_for_close`, but driven by the web UI over stdin/stdout.

    Returns the last session snapshot on `done`, `None` on `cancel`. Gives
    up with a failure when stdin closes.
    """
    commands, frames = queue.Queue(), queue.Queue()
    threading.Thread(target=read_stdin, args=(commands,), daemon=True).start()
    page = context.pages[0] if context.pages else context.new_page()
    screencast(context, page, frames)
    state, last_snapshot = None, 0.0
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        open_pages = [p for p in context.pages if not p.is_closed()]
        if not open_pages:  # the site closed its last tab
            return finish(context, state)
        if open_pages[-1] is not page:  # a popup opened or the tab closed
            page = open_pages[-1]
            screencast(context, page, frames)
        try:
            page.wait_for_timeout(LOOP_MS)
        except Exception:  # noqa: BLE001 - the page closed (a sign-in popup); pick another
            continue
        pump_frames(frames)
        if time.monotonic() - last_snapshot >= 1:
            state, last_snapshot = snapshot(context), time.monotonic()
        while not commands.empty():
            command = commands.get()
            if command is None or command.get("t") == "cancel":
                return finish(context, None)
            if command.get("t") == "done":
                return finish(context, snapshot(context))
            try:
                apply_input(page, command)
            except Exception:  # noqa: BLE001 - the page closed under the click
                break
    print("Timed out waiting; saving the session as it is now.", flush=True)
    return finish(context, state)


def finish(context, state):
    """Closes the browser and passes `state` through."""
    try:
        context.close()
    except Exception:  # noqa: BLE001 - already closed
        pass
    return state


# How long a cookie that had no expiry (a browser-session cookie) is kept
# when written into the saved profile. Chromium drops session cookies when
# it restarts, and the connector restarts it on every run.
SESSION_COOKIE_DAYS = 30


def persist_cookies(pw, profile: Path, cookies: list) -> list:
    """Write `cookies` into the profile and return the ones it keeps.

    Chromium saves cookies to disk only every ~30s and on a clean
    shutdown. When the person closes the window, the browser is gone
    before it saves, so a login made just before closing never reached
    the profile. The script reads the cookies every second while the
    window is open, so this reopens the profile in the background, adds
    them, shuts it down cleanly (which saves them), and reopens it once
    more to read back what was kept.
    """
    expires = time.time() + SESSION_COOKIE_DAYS * 86400
    fixed = []
    for cookie in cookies:
        cookie = dict(cookie)
        if cookie.get("expires", -1) <= 0:
            cookie["expires"] = expires
        fixed.append(cookie)
    context = launch(pw, profile, [None], headless=True)
    context.clear_cookies()
    context.add_cookies(fixed)
    context.close()
    context = launch(pw, profile, [None], headless=True)
    kept = context.cookies()
    context.close()
    return kept


def signed_in(cookies: list, name: str) -> bool:
    """Whether `cookies` hold an unexpired `name` (always true if unnamed)."""
    if not name:
        return True
    now = time.time()
    # Playwright reports a browser-session cookie's expiry as -1.
    return any(c["name"] == name and (c.get("expires", -1) <= 0 or c["expires"] > now)
               for c in cookies)


def main() -> None:
    kind, login_url, out, timeout, *rest = sys.argv[1:]
    remote = "remote" in rest
    login_cookie = next((r.split("=", 1)[1] for r in rest if r.startswith("login_cookie=")), "")
    # Chromium given a Windows `\\?\` verbatim profile path silently fails
    # to save cookies, so the login would be lost.
    out = Path(out.removeprefix("\\\\?\\"))
    from playwright.sync_api import sync_playwright

    session = kind == "browser_session"
    if session:
        out.mkdir(parents=True, exist_ok=True)
        profile, channels = out, [None]
    else:
        profile = Path(tempfile.mkdtemp(prefix="dbs-capture-"))
        channels = ["chrome", "msedge", None]
    if remote:  # headless: "chromium" is Playwright's full browser in new headless mode
        channels = ["chromium"]
    state, verified = None, False

    def abandon(last=None):
        """The browser or Playwright did not close: keep what was read and
        exit. The driver then loses its pipe and takes the browser with it."""
        code = 1
        try:
            kept = last or state
            if session and verified:
                code = 0
            elif not session and kept and signed_in(kept["cookies"], login_cookie):
                save(out, kept)
                code = 0
            else:
                print("capture failed: the browser did not close; nothing saved", file=sys.stderr)
            if not session:
                shutil.rmtree(profile, ignore_errors=True)
        except Exception as e:  # noqa: BLE001 - one clean line, then exit
            print(f"capture failed: {failure_line(e)}", file=sys.stderr)
        finally:
            sys.stdout.flush()
            sys.stderr.flush()
            os._exit(code)

    try:
        manager = sync_playwright()
        pw = manager.start()
        try:
            context = launch(pw, profile, channels, headless=remote)
            page = context.pages[0] if context.pages else context.new_page()
            open_login_page(page, login_url, remote)
            if remote:
                print("Browser ready. Sign in below, then press Save login.", flush=True)
                state = wait_for_remote(context, float(timeout))
                if state is None:
                    print("the capture was cancelled", file=sys.stderr)
                    sys.exit(1)
            else:
                print(
                    "A browser window is open. Sign in there, then close the "
                    "window to save the login.",
                    flush=True,
                )
                state = wait_for_close(context, float(timeout), abandon)
            if state and not signed_in(state["cookies"], login_cookie):
                print(
                    "not signed in: the browser has no login cookie yet. Finish signing in "
                    "(the site may be blocking this browser), then save again.",
                    file=sys.stderr,
                )
                sys.exit(1)
            if session and state and state["cookies"]:
                kept = persist_cookies(pw, profile, state["cookies"])
                if not kept:
                    print("the browser profile didn't keep any cookies", file=sys.stderr)
                    sys.exit(1)
                # The login must survive the reopen too: another cookie
                # persisting is not a session.
                if not signed_in(kept, login_cookie):
                    print(
                        "not signed in: the saved browser profile lost its login cookie",
                        file=sys.stderr,
                    )
                    sys.exit(1)
                verified = True
                print(f"Saved the browser profile with {len(kept)} cookies.", flush=True)
        finally:
            bounded(pw.stop, abandon)
    finally:
        if not session:
            shutil.rmtree(profile, ignore_errors=True)

    if session:
        if not (state and state["cookies"]):
            print("the browser closed before any cookies could be read", file=sys.stderr)
            sys.exit(1)
        return
    if state is None:
        print("the browser closed before the page could be read", file=sys.stderr)
        sys.exit(1)
    save(out, state)


def save(out: Path, state: dict) -> None:
    out.write_text(json.dumps(state), encoding="utf-8")
    print(f"Saved {len(state.get('cookies', []))} cookies.", flush=True)


def failure_line(e: BaseException) -> str:
    """One line naming `e`, free of the browser's own log lines.

    Playwright appends the browser's stderr ("Browser logs: [pid=..][err]
    ...") to its messages, which would otherwise be what the caller sees.
    """
    lines = [l.strip() for l in str(e).splitlines() if l.strip()]
    lines = [l for l in lines if not l.startswith(("[pid=", "Browser logs", "Call log"))]
    return f"{type(e).__name__}: {lines[0] if lines else 'no details'}"


if __name__ == "__main__":
    try:
        main()
    except Exception as e:  # noqa: BLE001 - report one clean line, not a traceback
        print(f"capture failed: {failure_line(e)}", file=sys.stderr)
        sys.exit(1)
