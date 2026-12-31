"""Local TLS origin and auxiliary-fetch trap for the relay transport test."""

import os
from pathlib import Path
import socket
import ssl
import subprocess
import sys
import threading


def listen():
    sock = socket.create_server(("127.0.0.1", 0))
    sock.settimeout(8)
    return sock


def openssl(*args):
    result = subprocess.run(["openssl", *args], capture_output=True, timeout=10)
    assert result.returncode == 0, result.stderr.decode(errors="replace")


def sign(name, issuer, serial, extensions):
    Path("extensions").write_text(extensions, encoding="ascii")
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={name}",
            "-keyout", name + ".key", "-out", name + ".csr")
    openssl("x509", "-req", "-in", name + ".csr", "-CA", issuer + ".pem", "-CAkey",
            issuer + ".key", "-set_serial", str(serial), "-days", "1", "-sha256",
            "-extfile", "extensions", "-out", name + ".pem")


os.chdir(sys.argv[1])
with (listen() as trap, listen() as complete, listen() as incomplete, listen() as wrong,
      listen() as missing, listen() as environment):
    Path("root.cnf").write_text("""[req]
distinguished_name = dn
x509_extensions = ca
[dn]
[ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
""", encoding="ascii")
    openssl("req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=root",
            "-config", "root.cnf", "-keyout", "root.key", "-out", "root.pem", "-days", "1")
    openssl("x509", "-in", "root.pem", "-outform", "DER", "-out", "root.der")
    sign("intermediate", "root", 2, "basicConstraints=critical,CA:TRUE,pathlen:0\n"
         "keyUsage=critical,keyCertSign,cRLSign\n")
    sign("leaf", "intermediate", 3, "basicConstraints=critical,CA:FALSE\n"
         "keyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n"
         "subjectAltName=DNS:checked-origin.invalid\n"
         f"authorityInfoAccess=caIssuers;URI:http://127.0.0.1:{trap.getsockname()[1]}/issuer.der\n")
    Path("chain.pem").write_bytes(Path("leaf.pem").read_bytes() + Path("intermediate.pem").read_bytes())
    full = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    full.load_cert_chain("chain.pem", "leaf.key")
    partial = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    partial.load_cert_chain("leaf.pem", "leaf.key")
    observed = {}

    def serve(name, listener, context):
        try:
            stream, _ = listener.accept()
            with stream:
                observed[name] = []
                stream.settimeout(5)
                with context.wrap_socket(stream, server_side=True) as tls:
                    first = tls.makefile("rb").readline()
                    if first:
                        observed[name].append(first)
                        tls.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
        except (ssl.SSLError, TimeoutError):
            pass

    threads = [threading.Thread(target=serve, args=args, daemon=True) for args in [
        ("complete", complete, full), ("incomplete", incomplete, partial), ("wrong", wrong, full),
        ("environment", environment, full),
    ]]
    for thread in threads:
        thread.start()
    print(*(f"127.0.0.1:{s.getsockname()[1]}" for s in (complete, incomplete, wrong, missing, environment)),
          flush=True)
    sys.stdin.read()
    for thread in threads:
        thread.join()
    for listener in (trap, missing):
        listener.setblocking(False)
        try:
            connection, _ = listener.accept()
        except BlockingIOError:
            continue
        connection.close()
        raise AssertionError("unexpected connection to auxiliary or missing-root listener")
    assert observed == {"complete": [b"GET / HTTP/1.1\r\n"], "incomplete": [], "wrong": [],
                        "environment": []}, observed
