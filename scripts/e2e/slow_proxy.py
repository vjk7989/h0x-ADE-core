#!/usr/bin/env python3
"""A slow connection for lifecycle.sh: a CONNECT proxy to GitHub only, downloads at RATE bytes/s.

Usage: slow_proxy.py PORT-FILE RATE. Listens on a free port and writes it to PORT-FILE.
"""
import socket
import sys
import threading
import time

ALLOWED = (".github.com", ".githubusercontent.com")


def pump(src, dst, rate):
    try:
        while data := src.recv(8192):
            dst.sendall(data)
            if rate:
                time.sleep(len(data) / rate)
    except OSError:
        pass
    finally:
        for end in (src, dst):
            try:
                end.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


def serve(client, rate):
    with client:
        head = b""
        while b"\r\n\r\n" not in head:
            part = client.recv(4096)
            if not part:
                return
            head += part
        words = head.split(None, 2)
        if len(words) < 3 or words[0] != b"CONNECT":
            return
        host, _, port = words[1].decode().rpartition(":")
        if not ("." + host).endswith(ALLOWED):
            client.sendall(b"HTTP/1.1 403 Forbidden\r\n\r\n")
            return
        with socket.create_connection((host, int(port)), timeout=30) as up:
            up.settimeout(None)
            client.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
            sending = threading.Thread(target=pump, args=(client, up, 0), daemon=True)
            sending.start()
            pump(up, client, rate)
            sending.join()


def main():
    rate = int(sys.argv[2])
    with socket.create_server(("127.0.0.1", 0)) as server:
        with open(sys.argv[1], "w", encoding="ascii") as out:
            out.write(str(server.getsockname()[1]))
        while True:
            client, _ = server.accept()
            threading.Thread(target=serve, args=(client, rate), daemon=True).start()


if __name__ == "__main__":
    main()
