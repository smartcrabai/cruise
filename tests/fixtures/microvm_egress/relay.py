"""Network-none relay namespace: local route, fake DNS and HTTP, real relay loop."""

from collections import Counter
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler
import json
import os
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading

PUBLIC_IP = "11.254.249.10"
# Embed 11.254.249.10 and 10.254.249.11, respectively. The /56 answers
# put the first IPv4 octet before the reserved u octet and the rest after it.
NAT64 = {
    96: ("2001:4860:abcd::/96", "2001:4860:abcd::bfe:f90a", "2001:4860:abcd::afe:f90b"),
    56: ("2606:4700:abcd:1200::/56", "2606:4700:abcd:120b:fe:f90a::", "2606:4700:abcd:120a:fe:f90b::"),
}
nat64_answers = {
    f"nat64-{bits}-{case}.example.": addresses
    for bits, (_, public, private) in NAT64.items()
    for case, addresses in (("public", [public]), ("private", [private]), ("mixed", [public, private]))
}
dns_queries = Counter()
connections = Counter()
http_requests = []


def check(ok, message):
    if not ok:
        raise AssertionError(message)


def local_route(family, ip):
    # Equivalent to `ip route add local ADDRESS dev lo`. Installing a
    # namespace-local route (not assigning an IP to lo) keeps the actual
    # interface subnet check in force. rtnetlink avoids a separate image/tool.
    lo = socket.if_nametoindex("lo")
    address = socket.inet_pton(family, ip)
    table = 255 if family == socket.AF_INET6 else 254
    route = struct.pack("=8BI", family, len(address) * 8, 0, 0, table, 3, 254, 2, 0)
    route += struct.pack("=HH", 4 + len(address), 1) + address  # RTA_DST
    route += struct.pack("=HHI", 8, 4, lo)  # RTA_OIF
    if family == socket.AF_INET6:
        route += struct.pack("=HH16s", 20, 7, socket.inet_pton(family, "::1"))  # RTA_PREFSRC
    message = struct.pack("=IHHII", 16 + len(route), 24, 0x605, 1, 0) + route
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE) as netlink:
        netlink.settimeout(5)
        netlink.sendto(message, (0, 0))
        _, kind, _, sequence, _, error = struct.unpack_from("=IHHIIi", netlink.recv(4096))
    check((kind, sequence, error) == (2, 1, 0), f"cannot add local route for {ip}: errno {-error}")


class DNS(socketserver.BaseRequestHandler):
    def handle(self):
        query, sock = self.request
        pos = 12
        labels = []
        while query[pos]:
            length = query[pos]
            pos += 1
            labels.append(query[pos : pos + length].decode("ascii"))
            pos += length
        kind, klass = struct.unpack_from("!HH", query, pos + 1)
        name = ".".join(labels).lower() + "."
        dns_queries[name, kind] += 1
        addresses = []
        if (kind, klass) == (1, 1) and name not in nat64_answers:
            # DNS would answer unknown names if the relay leaked a lookup.
            # A mixed answer ensures the relay validates all resolved addresses.
            addresses = [PUBLIC_IP]
            if name == "private.example.":
                addresses.append("10.254.249.11")
            if name == "allowed.example." and dns_queries[name, kind] > 2:
                addresses = ["127.0.0.1"]
        elif (kind, klass) == (28, 1):
            addresses = nat64_answers.get(name, [])
        family = socket.AF_INET6 if kind == 28 else socket.AF_INET
        packed = [socket.inet_pton(family, ip) for ip in addresses]
        answers = b"".join(
            struct.pack("!HHHIH", 0xC00C, kind, 1, 0, len(ip)) + ip for ip in packed
        )
        reply = query[:2] + struct.pack("!5H", 0x8580, 1, len(addresses), 0, 0)
        sock.sendto(reply + query[12 : pos + 5] + answers, self.client_address)


class Upstream(BaseHTTPRequestHandler):
    def do_GET(self):
        check(all(name not in self.headers for name in ("Authorization", "Proxy-Authorization", "Cookie")),
              "relay attached upstream credentials")
        http_requests.append((self.connection.getsockname()[0], self.headers["Host"],
                              self.path, self.headers["x-fixture-proof"]))
        if self.path == "/redirect":
            self.send_response(302)
            self.send_header("Location", "http://unknown.example/trap")
            self.end_headers()
        elif self.path == "/read?proof=guest":
            self.send_response(200)
            self.send_header("X-Fixture", "local")
            self.end_headers()
            self.wfile.write(b"fake upstream\n")
        else:
            self.send_error(404)


class IPv6Upstream(socketserver.TCPServer):
    address_family = socket.AF_INET6

    def server_bind(self):
        # Linux IPV6_FREEBIND: the local route alone does not assign this address.
        self.socket.setsockopt(socket.IPPROTO_IPV6, 78, 1)
        super().server_bind()

    def get_request(self):
        conn, peer = super().get_request()
        connections[conn.getsockname()[0]] += 1
        return conn, peer


def run_driver(args, output, *, env=None, **kwargs):
    # libtest prints status even with --nocapture. Only the relay loop can
    # write frames to the separate inherited descriptor.
    fd = os.dup(output.fileno())
    try:
        return subprocess.run([
            "/relay-test", "microvm::relay::tests::docker_egress_driver",
            "--exact", "--ignored", "--nocapture",
        ], env={**(os.environ if env is None else env),
                "CRUISE_MICROVM_DOCKER_RELAY_ARGS": json.dumps(args),
                "CRUISE_MICROVM_DOCKER_RELAY_FD": str(fd)},
            stdout=sys.stderr, pass_fds=(fd,), **kwargs)
    finally:
        os.close(fd)


check(socket.if_nameindex() == [(1, "lo")], "relay fixture must have only loopback")
local_route(socket.AF_INET, PUBLIC_IP)
ipv6_addresses = [ip for _, public, private in NAT64.values() for ip in (public, private)]
for ip in ipv6_addresses:
    local_route(socket.AF_INET6, ip)
with open("/etc/resolv.conf", "w", encoding="ascii") as resolv:
    resolv.write("nameserver 127.0.0.1\nsearch never-query.example\noptions ndots:5 timeout:1 attempts:1\n")
with (
    socketserver.UDPServer(("127.0.0.1", 53), DNS) as dns,
    socketserver.TCPServer((PUBLIC_IP, 80), Upstream) as http,
    ExitStack() as stack,
):
    servers = [dns, http] + [stack.enter_context(IPv6Upstream((ip, 80), Upstream)) for ip in ipv6_addresses]
    for server in servers:
        threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        proxy = "http://fixture-user:synthetic-host-secret@127.0.0.1:80"
        result = run_driver([
            "--no-default-domains",
            "--allow", "allowed.example", "--allow", "private.example",
            *(arg for name in nat64_answers for arg in ("--allow", name[:-1])),
            *(arg for prefix, _, _ in NAT64.values() for arg in ("--nat64-prefix", prefix)),
        ], sys.stdout, env={**os.environ, "HTTP_PROXY": proxy, "ALL_PROXY": proxy, "NO_PROXY": ""},
            check=True)
        with tempfile.TemporaryFile(mode="w+t", encoding="utf-8") as output:
            run_driver([
                "--no-default-domains", "--allow", "nat64-96-public.example",
            ], output, input=json.dumps({"scheme": "http", "method": "GET",
                                         "hostname": "nat64-96-public.example",
                                         "port": 80, "path_and_query": "/read?proof=guest"}) + "\n",
                text=True, check=True, timeout=10)
            output.seek(0)
            unknown = output.read()
        check(json.loads(unknown) == {"type": "rejected", "reason": "private_address",
                                      "hostname": "nat64-96-public.example"}, unknown)
    finally:
        for server in servers:
            server.shutdown()
    print(f"relay fixture observed DNS {dict(dns_queries)!r}, IPv6 TCP {dict(connections)!r}, "
          f"HTTP {http_requests!r}", file=sys.stderr)
    check(set(dns_queries) <= {
        ("allowed.example.", 1), ("allowed.example.", 28),
        ("private.example.", 1), ("private.example.", 28),
    } | {(name, kind) for name in nat64_answers for kind in (1, 28)},
          f"unexpected DNS queries: {dns_queries!r}")
    check(dns_queries["allowed.example.", 1] == 2 and dns_queries["private.example.", 1] == 1,
          f"expected two A queries for allowed.example and one for private.example: {dns_queries!r}")
    check(all(dns_queries[name, 28] == (2 if name == "nat64-96-public.example." else 1)
              for name in nat64_answers),
          f"expected one AAAA query per NAT64 request, including the separate unknown-policy request: {dns_queries!r}")
    check(connections == Counter(public for _, public, _ in NAT64.values()),
          f"expected one TCP accept per public IPv6 address and none for rejected answers: {connections!r}")
    check(http_requests == [
        (PUBLIC_IP, "allowed.example", "/read?proof=guest", "guest"),
        *((public, f"nat64-{bits}-public.example", "/read?proof=guest", "guest")
          for bits, (_, public, _) in NAT64.items()),
        (PUBLIC_IP, "allowed.example", "/redirect", None),
    ], f"unexpected upstream HTTP requests: {http_requests!r}")
