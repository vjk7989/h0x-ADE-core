#!/usr/bin/env python3
"""Stands in for github.com in update.sh: the app's releases, served whole or tampered with.

Usage: update_server.py ROOT. ROOT holds cert.pem, key.pem, ca.crl, serve/ (the real
signed files, serve/older/ an older latest.json) and `mode` (the case number, read on
every request). Every request is appended to ROOT/requests.log.
"""
import http.server
import os
import ssl
import sys
import threading
from pathlib import Path

# Both names the app knows its releases repository by; core and runtime feeds get a 404.
APP_REPOS = {"h0x-ADE-Releases", "h0x-ADE-app"}


def answer(root, mode, path):
    """(status, body, cut) for one request path in one mode."""
    parts = path.split("?")[0].strip("/").split("/")
    # <owner>/<repo>/releases/latest/download/<name> or .../releases/download/<tag>/<name>
    if len(parts) != 6 or parts[1] not in APP_REPOS or parts[2] != "releases":
        return 404, b"", False
    name = parts[5]
    feed = name.startswith("latest.json")
    archive = name.startswith("h0x-ade-") and name.split(".minisig")[0].endswith(".tar.gz")
    if mode == 7:
        return 500, b"", False
    if not (feed or archive):
        return 404, b"", False
    if (mode == 2 and name == "latest.json.minisig") or (mode == 4 and archive and name.endswith(".minisig")):
        return 404, b"", False
    file = root / "serve" / ("older" if mode == 6 and feed else "") / name
    if not file.is_file():
        return 404, b"", False
    body = file.read_bytes()
    if mode == 1 and name == "latest.json":
        # One byte, inside a string, so it stays valid JSON and only the signature can tell.
        changed = body.replace(b"https://github.com/", b"https://github.con/", 1)
        if changed == body:
            return 599, b"", False
        body = changed
    if mode == 3 and name.endswith(".tar.gz"):
        half = len(body) // 2
        body = body[:half] + bytes([body[half] ^ 1]) + body[half + 1:]
    return 200, body, mode == 5 and name.endswith(".tar.gz")


def handler(root):
    lock = threading.Lock()

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            mode = int((root / "mode").read_text().strip())
            status, body, cut = answer(root, mode, self.path)
            with lock, open(root / "requests.log", "a", encoding="utf-8", newline="") as log:
                log.write(f"mode={mode} status={status} cut={int(cut)} {self.path}\n")
            self.send_response(status)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            # Cut: the full length was promised, half is sent, then the connection closes.
            self.wfile.write(body[: len(body) // 2] if cut else body)
            self.close_connection = True

        def log_message(self, *args):
            pass

    return Handler


class CrlHandler(http.server.BaseHTTPRequestHandler):
    """Windows' curl asks whether the certificate is revoked before it trusts it."""

    crl = b""

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/pkix-crl")
        self.send_header("Content-Length", str(len(self.crl)))
        self.end_headers()
        self.wfile.write(self.crl)

    def log_message(self, *args):
        pass


def servers(root, https_port=443, crl_port=8089):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / "cert.pem", root / "key.pem")
    site = http.server.ThreadingHTTPServer(("127.0.0.1", https_port), handler(root))
    # The handshake happens in the request's own thread, not in the accept loop.
    site.socket = context.wrap_socket(site.socket, server_side=True, do_handshake_on_connect=False)
    CrlHandler.crl = (root / "ca.crl").read_bytes()
    return site, http.server.ThreadingHTTPServer(("127.0.0.1", crl_port), CrlHandler)


def main():
    root = Path(sys.argv[1])
    site, crl = servers(root)
    threading.Thread(target=crl.serve_forever, daemon=True).start()
    (root / "server.pid").write_text(str(os.getpid()))
    site.serve_forever()


if __name__ == "__main__":
    main()
