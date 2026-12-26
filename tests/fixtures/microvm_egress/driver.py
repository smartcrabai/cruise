"""Bridge only stdin/stdout of two disposable Docker containers."""

import os
from pathlib import Path
import selectors
import subprocess
import sys
from time import monotonic
from uuid import uuid4


class Lines:
    def __init__(self, pipe, label):
        self.pipe = pipe
        self.label = label
        self.pending = bytearray()

    def read(self):
        deadline = monotonic() + 45
        with selectors.DefaultSelector() as selector:
            selector.register(self.pipe, selectors.EVENT_READ)
            while True:
                end = self.pending.find(b"\n") + 1
                if end:
                    line = self.pending[:end]
                    del self.pending[:end]
                    return line
                if len(self.pending) > 65_536:
                    raise RuntimeError(f"oversize fixture frame from {self.label}")
                if not selector.select(max(0, deadline - monotonic())):
                    raise RuntimeError(f"timed out reading stdout from {self.label}")
                chunk = os.read(self.pipe.fileno(), 4096)
                if not chunk:
                    if self.pending:
                        raise RuntimeError(f"unterminated stdout frame from {self.label}")
                    return b""
                self.pending.extend(chunk)


def run():
    driver = Path(sys.argv[1]).resolve()
    if not driver.is_file() or not os.access(driver, os.X_OK):
        raise RuntimeError(f"Linux cruise library test executable required: {driver}")
    with driver.open("rb") as binary:
        if binary.read(4) != b"\x7fELF":
            raise RuntimeError(
                f"{driver} is not a Linux ELF executable; pass a Linux library test build with "
                "the microvm-experimental feature as the argument or CRUISE_MICROVM_DOCKER_DRIVER"
            )
    daemon = subprocess.check_output(
        ["docker", "info", "--format", "{{.OSType}}"], text=True, timeout=15
    ).strip()
    if daemon != "linux":
        raise RuntimeError(f"Linux Docker daemon required, got {daemon!r}")

    image = "python:3.14-slim-trixie@sha256:f184ac0582d6fbb935f7398493e0e2dc0a378afb0ee0ce9fe9cf42529e419f76"
    fixtures = Path(__file__).resolve().parent
    prefix = f"cruise-egress-{uuid4().hex}"
    containers = []
    children = []

    def container(role, options):
        name = f"{prefix}-{role}"
        containers.append(name)
        opts = ["docker", "create", "--rm", "-i", "--name", name, "--network", "none",
                "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--init",
                "--env", "HTTP_PROXY=", "--env", "http_proxy=",
                "--env", "HTTPS_PROXY=", "--env", "https_proxy=",
                "--env", "FTP_PROXY=", "--env", "ftp_proxy=",
                "--env", "ALL_PROXY=", "--env", "all_proxy=",
                "--env", "NO_PROXY=", "--env", "no_proxy="]
        program = (fixtures / f"{role}.py").read_text(encoding="utf-8")
        try:
            subprocess.run(opts + options + ["--entrypoint", "python3", image, "-u", "-c", program],
                           stdout=subprocess.DEVNULL, timeout=180, check=True)
        except subprocess.SubprocessError as error:
            raise RuntimeError(f"could not create Docker {role} container with image {image}") from error
        if role == "relay":
            # Copy only the executable. Docker Desktop/remote daemons do not
            # need access to the checkout, and the guest never receives it.
            subprocess.run(["docker", "cp", str(driver), f"{name}:/relay-test"],
                           timeout=120, check=True)
        proc = subprocess.Popen(["docker", "start", "-ai", name],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        children.append(proc)
        return proc, Lines(proc.stdout, name)

    verified = False
    try:
        relay, replies = container("relay", ["--cap-add", "NET_ADMIN"])
        guest, requests = container("guest", ["--user", "65534:65534", "--read-only"])
        expected_frames = 15
        for count in range(expected_frames + 1):
            request = requests.read()
            if not request:
                break
            if count == expected_frames:
                raise RuntimeError("guest emitted an unexpected extra frame")
            relay.stdin.write(request)
            relay.stdin.flush()
            reply = replies.read()
            if not reply:
                raise RuntimeError("relay container stdout closed before a reply was received")
            guest.stdin.write(reply)
            guest.stdin.flush()
        if guest.wait(timeout=10) != 0 or count != expected_frames:
            raise RuntimeError(f"guest checks failed (exit {guest.returncode}, frames {count})")
        relay.stdin.close()
        if replies.read():
            raise RuntimeError("test-only relay emitted an unsolicited reply")
        if relay.wait(timeout=10) != 0:
            raise RuntimeError(f"relay observations failed (exit {relay.returncode})")
        verified = True
    finally:
        if not verified:
            for name in containers:
                # Clean up our exact randomized name only, even if docker is still attached.
                subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL, timeout=10, check=False)
        for proc in children:
            if proc.poll() is None:
                proc.kill()
            proc.wait(timeout=10)
            proc.stdin.close()
            proc.stdout.close()
    print("PASS: Docker guest direct connection was blocked and the test-only relay enforced the fixed egress policy")


if __name__ == "__main__":
    try:
        run()
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"Docker egress fixture FAILED: {error}")
