"""Unprivileged, network-none guest. Stdout is exclusively relay frames."""

import base64
import errno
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


def relay(**overrides):
    request = {
        "scheme": "http",
        "method": "GET",
        "hostname": "allowed.example",
        "port": 80,
        "path_and_query": "/read?proof=guest",
        **overrides,
    }
    print(json.dumps(request), flush=True)
    reply = sys.stdin.readline()
    check(bool(reply), f"relay closed before replying to {request!r}")
    return json.loads(reply)


def rejected(reason, expected_hostname, **overrides):
    result = relay(**overrides)
    expected = {"type": "rejected", "reason": reason, "hostname": expected_hostname}
    check(result == expected, f"expected {expected!r}, got {result!r}")


response = relay(headers=[["x-fixture-proof", "guest"], ["cookie", "session=synthetic-guest-secret"],
                          ["authorization", "Basic synthetic-guest-secret"]])
check(response.get("type") == "response" and response.get("status") == 200, response)
check(base64.b64decode(response["body_base64"], validate=True) == b"fake upstream\n", response)
check(["x-fixture", "local"] in response["headers"], response)
rejected("not_allowed", "unknown.example", hostname="unknown.example")
rejected("not_allowed", "github.com", hostname="github.com")
rejected("private_address", "private.example", hostname="private.example")
rejected("write_not_allowed", "allowed.example", method="POST")
rejected("port", "allowed.example", port=81)
rejected("relay_path", None, allow=["unknown.example"])
rejected("not_allowed", "unknown.example", hostname="unknown.example")
for bits in (96, 56):
    hostname = f"nat64-{bits}-public.example"
    response = relay(hostname=hostname, headers=[["x-fixture-proof", "guest"]])
    check(response.get("type") == "response" and response.get("status") == 200, response)
    check(base64.b64decode(response["body_base64"], validate=True) == b"fake upstream\n", response)
    for case in ("private", "mixed"):
        hostname = f"nat64-{bits}-{case}.example"
        rejected("private_address", hostname, hostname=hostname)
response = relay(path_and_query="/redirect")
check(response.get("type") == "response" and response.get("status") == 302, response)
check(["location", "http://unknown.example/trap"] in response["headers"], response)
