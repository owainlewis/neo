"""Drive the interactive terminal UI through a pseudo-terminal.

The interactive tier never inspects how the screen is painted. It types into
the terminal and then asserts on the same observable effects as the headless
tier: the requests the binary sent to the fake provider and the files it left
on disk. That keeps the tests independent of the UI toolkit.
"""

from __future__ import annotations

import fcntl
import os
import pty
import re
import select
import signal
import struct
import termios
import threading
import time

from harness import NEO_BIN, Sandbox

ANSI = re.compile(rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-9;?<>=$ ]*[A-Za-z~]|\x1b[()][A-Z0-9]|\x1b[=>]")


class Tui:
    def __init__(self, sb: Sandbox, *args, rows=40, cols=120, cwd=None):
        self.sb = sb
        self.output = b""
        self._lock = threading.Lock()
        env = dict(sb.env, TERM="xterm-256color", COLUMNS=str(cols), LINES=str(rows))
        self.pid, self.fd = pty.fork()
        if self.pid == 0:  # child
            try:
                os.chdir(cwd or sb.cwd)
                os.execve(NEO_BIN, [NEO_BIN, *args], env)
            finally:
                os._exit(127)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        self.exit_status = None
        self._reader = threading.Thread(target=self._read, daemon=True)
        self._reader.start()

    def _read(self):
        while True:
            try:
                ready, _, _ = select.select([self.fd], [], [], 0.2)
                if not ready:
                    continue
                data = os.read(self.fd, 65536)
            except (OSError, ValueError):
                return
            if not data:
                return
            with self._lock:
                self.output += data
            # Answer the capability queries a terminal would answer, so the UI
            # does not sit waiting for them: background colour and device attributes.
            try:
                for _ in range(data.count(b"\x1b]11;?")):
                    os.write(self.fd, b"\x1b]11;rgb:0000/0000/0000\x07")
                for _ in range(data.count(b"\x1b[c")):
                    os.write(self.fd, b"\x1b[?62;c")
            except OSError:
                return

    # -- input ----------------------------------------------------------------

    def send(self, data):
        os.write(self.fd, data.encode() if isinstance(data, str) else data)

    def submit(self, text: str):
        """Type a line and press Enter."""
        self.send(text)
        time.sleep(0.3)
        self.send("\r")

    # -- observation ----------------------------------------------------------

    def text(self) -> str:
        with self._lock:
            raw = self.output
        return ANSI.sub(b"", raw).decode("utf-8", "replace")

    def wait(self, predicate, timeout=20, what="condition"):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if predicate():
                return
            time.sleep(0.05)
        raise AssertionError("timed out waiting for %s; screen tail: %r" % (what, self.text()[-600:]))

    def wait_ready(self):
        """Wait until the UI has started and is accepting input."""
        self.wait(lambda: b"\x1b[?1049h" in self.output or len(self.output) > 200, what="UI start")
        time.sleep(0.8)

    def wait_requests(self, n, timeout=20):
        self.wait(lambda: len(self.sb.requests) >= n, timeout, "%d provider requests" % n)

    def wait_text(self, needle, timeout=20):
        self.wait(lambda: needle in self.text(), timeout, "%r on screen" % needle)

    # -- teardown -------------------------------------------------------------

    def close(self):
        if self.exit_status is not None:
            return
        try:
            os.kill(self.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.exit_status = status
                break
            time.sleep(0.05)
        else:
            os.kill(self.pid, signal.SIGKILL)
            _, self.exit_status = os.waitpid(self.pid, 0)
        try:
            os.close(self.fd)
        except OSError:
            pass
