"""Throwaway TLS material for the fake provider.

The suite never talks to a real provider. Instead the binary under test is
pointed at a local intercepting proxy (HTTPS_PROXY) whose certificate chains to
a CA generated here and trusted through SSL_CERT_FILE. That works for any neo
binary without a base-URL override in the binary itself.
"""

import atexit
import os
import shutil
import subprocess
import tempfile
import threading

# Every host a neo binary may contact. The leaf certificate lists them all.
HOSTS = [
    "api.anthropic.com",
    "api.openai.com",
    "chatgpt.com",
    "auth.openai.com",
    "openrouter.ai",
    "generativelanguage.googleapis.com",
]

_cached = None
_lock = threading.Lock()


class Certs:
    def __init__(self, directory):
        self.dir = directory
        self.ca_pem = os.path.join(directory, "ca.pem")
        self.ca_key = os.path.join(directory, "ca.key")
        self.leaf_pem = os.path.join(directory, "leaf.pem")
        self.leaf_key = os.path.join(directory, "leaf.key")
        # An empty directory for SSL_CERT_DIR so only our CA is trusted.
        self.empty_dir = os.path.join(directory, "empty")


def _run(args, cwd):
    subprocess.run(args, cwd=cwd, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def get():
    """Generate the CA and leaf once per process."""
    with _lock:
        return _get_locked()


def _get_locked():
    global _cached
    if _cached is not None:
        return _cached
    directory = tempfile.mkdtemp(prefix="neoconf-certs-")
    atexit.register(shutil.rmtree, directory, ignore_errors=True)
    c = Certs(directory)
    os.mkdir(c.empty_dir)
    ec = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    _run(
        ["openssl", "req", "-x509", *ec, "-keyout", c.ca_key, "-out", c.ca_pem, "-days", "3",
         "-subj", "/CN=neo-conformance-ca",
         "-addext", "basicConstraints=critical,CA:TRUE",
         "-addext", "keyUsage=critical,keyCertSign,cRLSign"],
        directory,
    )
    _run(
        ["openssl", "req", *ec, "-keyout", c.leaf_key, "-out", "leaf.csr",
         "-subj", "/CN=neo-conformance-fake-provider"],
        directory,
    )
    ext = os.path.join(directory, "ext.cnf")
    with open(ext, "w") as f:
        f.write("subjectAltName=" + ",".join("DNS:" + h for h in HOSTS) + "\n")
        f.write("extendedKeyUsage=serverAuth\n")
        f.write("basicConstraints=CA:FALSE\n")
    _run(
        ["openssl", "x509", "-req", "-in", "leaf.csr", "-CA", c.ca_pem, "-CAkey", c.ca_key,
         "-CAcreateserial", "-out", c.leaf_pem, "-days", "3", "-extfile", ext],
        directory,
    )
    _cached = c
    return c
