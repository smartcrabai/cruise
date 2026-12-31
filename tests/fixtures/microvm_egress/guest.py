"""Unprivileged, network-none guest. Stdout is exclusively relay frames."""

import errno
from http.client import HTTPResponse
import io
import json
import socket
import sys


def check(ok, message):
    if not ok:
        raise AssertionError(message)


check(socket.if_nameindex() == [(1, "lo")], "guest must have only loopback")
try:
    with socket.create_connection(("11.254.249.10", 80), timeout=2):
        raise AssertionError("guest was able to reach fixture directly")
except OSError as error:
    check(error.errno == errno.ENETUNREACH, f"expected no guest route, got {error!r}")


class Reply:
    """Just enough of a socket for HTTPResponse to parse one reply."""

    def __init__(self, data):
        self.data = data

    def makefile(self, *_):
        return io.BytesIO(self.data)


def relay(host="allowed.example", path="/read?proof=guest", method="GET", headers=()):
    """One proxy connection with one absolute-form request."""
    head = [f"{method} http://{host}{path} HTTP/1.1", f"Host: {host}", *headers]
    if method == "POST":
        head.append("Content-Length: 0")
    request = "\r\n".join(head) + "\r\n\r\n"
    print(json.dumps(request), flush=True)
    line = sys.stdin.readline()
    check(bool(line), f"relay closed before replying to {request!r}")
    response = HTTPResponse(Reply(json.loads(line).encode()), method=method)
    response.begin()
    return response, response.read()


def rejected(reason, **request):
    response, _ = relay(**request)
    observed = (response.status, response.getheader("x-deny-reason"))
    check(observed == (403, reason), f"expected a {reason} refusal, got {observed!r}")


def served(**request):
    response, body = relay(**request)
    check(response.status == 200 and body == b"fake upstream\n", (response.status, body))
    return response


response = served(headers=["x-fixture-proof: guest", "Cookie: session=synthetic-guest-secret",
                           "Authorization: Basic synthetic-guest-secret",
                           "Proxy-Authorization: Basic synthetic-guest-secret"])
check(response.getheader("x-fixture") == "local", response.getheaders())
rejected("not_allowed", host="unknown.example")
rejected("not_allowed", host="github.com")
rejected("private_address", host="private.example")
rejected("write_not_allowed", method="POST")
rejected("port", host="allowed.example:81")
rejected("relay_path", headers=["Connection: upgrade", "Upgrade: h2c"])
rejected("not_allowed", host="unknown.example")
for bits in (96, 56):
    served(host=f"nat64-{bits}-public.example", headers=["x-fixture-proof: guest"])
    for case in ("private", "mixed"):
        rejected("private_address", host=f"nat64-{bits}-{case}.example")
response, _ = relay(path="/redirect")
check(response.status == 302, response.status)
check(response.getheader("location") == "http://unknown.example/trap", response.getheaders())
