"""Drive the interactive chat through a pseudo-terminal.

The interactive tier does not assert on how the screen is painted. It types
into the chat, then asserts on the same observable surface as the headless
tier: requests sent to the fake provider, session files, exit codes. The only
screen content it waits for is the text of a prompt it must answer.
"""

import fcntl
import os
import pty
import re
import struct
import subprocess
import termios
import threading
import time

from .sandbox import neo_bin

_ANSI = re.compile(rb"\x1b\[[0-9;?<>=$ ]*[a-zA-Z~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][0-9A-B]|\x1b[=>]")


class Terminal:
    def __init__(self, sb, *args, rows=40, cols=120, cwd=None, env=None):
        self.sb = sb
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        full_env = sb.env()
        full_env["TERM"] = "xterm-256color"
        full_env.update(env or {})
        self.proc = subprocess.Popen([neo_bin(), *args], stdin=slave, stdout=slave, stderr=slave,
                                     cwd=cwd or sb.work, env=full_env, start_new_session=True)
        os.close(slave)
        self.master = master
        self._buf = bytearray()
        self._lock = threading.Lock()
        self._reader = threading.Thread(target=self._read, daemon=True)
        self._reader.start()

    def _read(self):
        while True:
            try:
                data = os.read(self.master, 65536)
            except OSError:
                return
            if not data:
                return
            with self._lock:
                self._buf.extend(data)
            # Answer the capability queries a terminal UI waits on at startup.
            try:
                if b"\x1b]11;?" in data:
                    os.write(self.master, b"\x1b]11;rgb:0000/0000/0000\x07")
                if b"\x1b[c" in data:
                    os.write(self.master, b"\x1b[?62;22c")
                if b"\x1b[6n" in data:
                    os.write(self.master, b"\x1b[1;1R")
            except OSError:
                return

    # -- output -------------------------------------------------------------

    def text(self):
        """Everything written so far, with escape sequences removed."""
        with self._lock:
            raw = bytes(self._buf)
        return _ANSI.sub(b"", raw).decode("utf-8", "replace")

    def wait_for(self, predicate, timeout=20, what="condition"):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if predicate():
                return
            if self.proc.poll() is not None and not predicate():
                raise AssertionError("neo exited (code %s) while waiting for %s\nscreen: %s"
                                     % (self.proc.returncode, what, self.text()[-2000:]))
            time.sleep(0.02)
        raise AssertionError("timed out waiting for %s\nscreen: %s" % (what, self.text()[-2000:]))

    def wait_text(self, needle, timeout=20):
        self.wait_for(lambda: needle in self.text(), timeout, "screen text %r" % needle)

    def wait_requests(self, n, timeout=20):
        self.wait_for(lambda: len(self.sb.fake.requests) >= n, timeout, "%d provider request(s)" % n)

    # -- input --------------------------------------------------------------

    def send(self, data):
        os.write(self.master, data if isinstance(data, bytes) else data.encode())

    def submit(self, text):
        """Type a line into the composer and press enter."""
        self.send(text)
        time.sleep(0.15)
        self.send(b"\r")

    def key(self, name):
        self.send({"enter": b"\r", "esc": b"\x1b", "ctrl+c": b"\x03", "tab": b"\t"}[name])

    # -- lifecycle ----------------------------------------------------------

    def ready(self, timeout=20):
        """Wait until the chat has drawn its composer."""
        self.wait_text("ready", timeout)
        time.sleep(0.1)
        return self

    def quit(self, timeout=20):
        """Leave with /quit and return the exit code."""
        self.submit("/quit")
        try:
            return self.proc.wait(timeout)
        except subprocess.TimeoutExpired:
            raise AssertionError("neo did not exit after /quit\nscreen: %s" % self.text()[-2000:])

    def close(self):
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait()
        try:
            os.close(self.master)
        except OSError:
            pass
