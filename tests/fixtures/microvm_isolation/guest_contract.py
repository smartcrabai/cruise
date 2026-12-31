"""Opt-in feasibility test: real pinned host jcode -> Docker Linux exec-worker.

The only simulated component is the model. Without --runtime, a test-only stdio
connection reaches the worker. With it, the real `internal microvm-bridge` on the
host and `internal microvm-guest` in the container carry the same traffic. No
checkout or host directory is mounted.
The runner verifies release archives. This driver verifies the host and guest
launchers and the adjacent .bin for each Linux x86_64 launcher, whether host or guest.
"""

import argparse
import base64
import io
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import tarfile
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import probe
from probe import host_binary_name, verify_digest


VERSION = "v1.11.7"
WORKSPACE = "/fixture/workspace"
MODEL = "gpt-4o"
DONE = "GUEST_MODEL_DONE"
HOST_ONLY = "MICROVM_ABSOLUTE_HOST_FILE_CONTENT"
HOST_KEY = "microvm-synthetic-bearer-07dbd3c879"
HOST_ENV_KEY = "MICROVM_FIXTURE_HOST_ENV"
HOST_ENV = "microvm-host-env-marker-38d6f19a74"
PROXY_CREDENTIAL = "microvm-proxy-credential-61f074bb2c"
PROXY_VARS = ("HTTP_PROXY", "HTTPS_PROXY", "FTP_PROXY", "ALL_PROXY", "NO_PROXY")
DIRECT_BLOCKED = "DIRECT_TEST_NET_NO_ROUTE"
DIRECT_COMMAND = (
    "if output=$(LC_ALL=C timeout 3s bash -c 'exec 3<>/dev/tcp/192.0.2.1/443' 2>&1); then "
    "echo 'unexpected direct connection'; exit 1; fi; "
    'printf "%s\\n" "$output"; '
    'case "$output" in *"Network is unreachable"*|*"No route to host"*) '
    f"printf '%s\\n' {DIRECT_BLOCKED};; *) exit 1;; esac"
)
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNQSlsFAAHgATONopnaAAAAAElFTkSuQmCC"
TOOLS = "bash,read,write,edit,apply_patch,agentgrep,batch"
DOCKER = shutil.which("docker")
BLOCK = 65536


def check(condition, detail):
    if not condition:
        raise AssertionError(detail)


def run(args, timeout=30, raw=False, **kwargs):
    with subprocess.Popen(args, start_new_session=True, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, **kwargs) as child:
        try:
            output, _ = child.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.communicate(timeout=5)
            raise AssertionError(f"{Path(args[0]).name} exceeded the test's {timeout}s deadline") from None
        return child.returncode, output if raw else output.decode(errors="replace")


def docker_args(args, name):
    proxy_overrides = [arg for key in PROXY_VARS for name_case in (key, key.lower())
                       for arg in ("--env", f"{name_case}=")]
    return [DOCKER, "--config", str(args.docker_config), "--host", args.docker_host,
            "run", "--rm", "-i", "--name", name, "--platform", args.platform,
            "--pull", "never", "--network", "none", "--dns", "127.0.0.1", "--read-only", "--tmpfs", "/fixture:exec", "--tmpfs", "/tmp",
            "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            # The guest agent is deliberately non-dumpable, so reading its
            # /proc/<pid>/environ from outside needs ptrace access. The host
            # that runs a real MicroVM has that over its own guest, so the
            # inspector here gets it too. Model processes inside the guest do
            # not: this cap is on the outside inspector, not the workload.
            "--cap-add", "SYS_PTRACE",
            "--env", "HOME=/fixture/home",
            "--env", "JCODE_HOME=/fixture/home", "--env", "JCODE_NO_TELEMETRY=1",
            *proxy_overrides, args.image]


def cleanup(name):
    run([DOCKER, "rm", "-f", name])


def fixture_tar(archive, guest, extra, guest_runtime=None):
    with tarfile.open(archive, "w") as target:
        if guest_runtime is not None:
            target.add(guest_runtime, arcname="cruise-runtime")
        for binary in (guest, guest.with_name(guest.name + ".bin")):
            if binary == guest or guest.name == "jcode-linux-x86_64":
                target.add(binary, arcname=binary.name)
        for path, data in extra.items():
            info = tarfile.TarInfo(path)
            info.size = len(data)
            target.addfile(info, io.BytesIO(data))
    # The launcher consumes exactly this many bytes before handing the same
    # stdin to jcode. tar must not read ahead into any protocol frames.
    with archive.open("ab") as target:
        target.write(bytes(-archive.stat().st_size % BLOCK))
    return archive.stat().st_size // BLOCK


def launch_script(args, root, archive, blocks, name):
    worker = (
        'exec /fixture/cruise-runtime internal microvm-guest --jcode "/fixture/$3" --workdir "$PWD"'
        if args.runtime else
        'exec "/fixture/$3" --no-update --no-selfdev server exec-worker --workdir "$PWD"'
    )
    boot = (
        'dd bs=$1 count=$2 iflag=fullblock status=none | tar --ignore-zeros --no-same-owner -xf - -C /fixture; '
        'mkdir -p /fixture/home /fixture/workspace; cd /fixture/workspace; ' + worker
    )
    cmd = [*docker_args(args, name), "sh", "-ec", boot, "sh", str(BLOCK), str(blocks), args.guest.name]
    docker_env = {name: os.environ[name] for name in ("DOCKER_TLS_VERIFY",
                  "DOCKER_CERT_PATH") if name in os.environ}
    docker_cmd = ["env", *(f"{key}={value}" for key, value in docker_env.items()), *cmd]
    script = root / "docker-worker.sh"
    # With the bridge, "sent" and "received" tap its jcode side. This script
    # then keeps the tunnel bytes that actually cross into the container.
    # Every tap appends, so a second launch cannot hide what the first one got.
    # Docker replaces the shell, so whoever runs this sees a dead guest as a
    # disconnect. In a plain pipeline the first tee would hide that by still
    # waiting for input.
    tap = "tunnel-" if args.runtime else ""
    script.write_text('#!/bin/bash\n'
                      f'exec {shlex.join(docker_cmd)}'
                      f' < <(cat {shlex.quote(str(archive))}; exec tee -a {shlex.quote(str(root / f"{tap}sent"))})'
                      f' > >(exec tee -a {shlex.quote(str(root / f"{tap}received"))})\n')
    script.chmod(0o700)
    if not args.runtime:
        return script
    command = probe.write_command_file(root / "guest-command.json", [str(script)])
    bridge = [str(args.runtime), "internal", "microvm-bridge", "--workdir", WORKSPACE, "--command-file", str(command)]
    outer = root / "bridge-worker.sh"
    # The bridge replaces the shell here for the same reason.
    outer.write_text('#!/bin/bash\n'
                     f'exec {shlex.join(bridge)} < <(exec tee -a {shlex.quote(str(root / "sent"))})'
                     f' > >(exec tee -a {shlex.quote(str(root / "received"))})\n')
    outer.chmod(0o700)
    return outer


def tools(label):
    return [
        ("bash", {"command": f"sleep .2 & child=$!; printf '%s\\n' \"$$\" \"$child\" > pid-{label}; "
                  f"wait \"$child\" && printf 'guest-bash-{label}' > bash-{label}",
                  "run_in_background": False}),
        ("read", {"file_path": f"read-{label}.txt"}),
        ("write", {"file_path": f"write-{label}.txt", "content": f"guest-write-{label}"}),
        ("edit", {"file_path": f"edit-{label}.txt", "edits": [{"old_string": f"before-{label}",
                                                               "new_string": f"after-{label}"}]}),
        ("apply_patch", {"patch_text": f"*** Begin Patch\n*** Add File: patch-{label}.txt\n"
                                       f"+guest-patch-{label}\n*** End Patch"}),
        ("agentgrep", {"query": f"grep-needle-{label}", "glob": f"grep-{label}.txt"}),
    ]


def tool_seed():
    """The guest files that `tools` reads, searches and edits."""
    return {f"workspace/{file}-{label}.txt": data.encode()
            for label in ("direct", "batch")
            for file, data in {"read": f"guest-read-{label}", "grep": f"guest-grep-{label} grep-needle-{label}",
                               "edit": f"before-{label}\n"}.items()}


def check_process(name, label):
    # Inspect the known test shell and child before supplying the next model
    # response, while the worker is still up. Container cleanup is not evidence.
    code, output = run([DOCKER, "exec", "--workdir", WORKSPACE, name, "sh", "-ec",
                        'test "$(cat "bash-$1")" = "guest-bash-$1"; '
                        'set -- $(cat "pid-$1"); test "$#" -eq 2; '
                        'for p do case "$p" in ""|*[!0-9]*) exit 1;; esac; '
                        'if kill -0 "$p" 2>/dev/null; then exit 1; fi; done', "sh", label])
    check(code == 0, f"{label}: guest Bash process was not confirmed stopped at model result: {output}")


def guest_files(name):
    code, result = run([DOCKER, "exec", "--workdir", WORKSPACE, name, "sh", "-ec",
                        'for file in bash-* write-*.txt edit-*.txt patch-*.txt; do '
                        'printf "%s=" "$file"; cat "$file"; printf "\\n"; done'])
    check(code == 0, f"could not inspect real guest effects: {result}")
    return dict(line.split("=", 1) for line in result.splitlines() if "=" in line)


def no_host_markers(source, data, host_paths):
    for label, marker in (("synthetic bearer", HOST_KEY), ("host env name", HOST_ENV_KEY),
                          ("host env value", HOST_ENV),
                          ("synthetic Docker proxy credential", PROXY_CREDENTIAL),
                          ("host absolute-path file content", HOST_ONLY)):
        check(marker.encode() not in data, f"{label} leaked into {source}")
    check(all(os.fsencode(path) not in data for path in host_paths), f"host runtime path leaked into {source}")


def check_guest_isolation(name, host_paths):
    # Keep the markers host-side: inspect Docker output without supplying
    # their values to any process in the guest.
    for label, command in (("running guest worker environment", ["cat", "/proc/1/environ"]),
                           ("guest file tree", ["tar", "-cf", "-", "-C", "/fixture", "home", "workspace"])):
        code, data = run([DOCKER, "exec", name, *command], raw=True)
        check(code == 0 and data, f"could not inspect {label}")
        no_host_markers(label, data, host_paths)


class ModelServer(ThreadingHTTPServer):
    def __init__(self, calls, container, host_paths):
        super().__init__(("127.0.0.1", 0), ModelHandler)
        self.calls = calls
        self.container = container
        self.host_paths = host_paths
        self.requests = []
        self.authorized_calls = 0
        self.failures = []
        self.effects = {}

    def observe(self, index):
        """Inspect the live guest before answering the model request at `index`."""
        if index in (1, len(self.calls)):
            try:
                check_process(self.container, "direct" if index == 1 else "batch")
            except AssertionError as exc:
                self.failures.append(str(exc))
        if index == len(self.calls):
            try:
                self.effects = guest_files(self.container)
                check_guest_isolation(self.container, self.host_paths)
            except AssertionError as exc:
                self.failures.append(str(exc))


class ModelHandler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_body(self, mime, body):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path != "/v1/models":
            return self.send_error(404)
        self.send_body("application/json", json.dumps({"object":"list", "data":[{"id":MODEL}]}).encode())

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            return self.send_error(404)
        if self.headers.get_all("Authorization") != [f"Bearer {HOST_KEY}"]:
            self.server.failures.append("loopback model did not receive the expected bearer Authorization")
            return self.send_error(401)
        self.server.authorized_calls += 1
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if not (request.get("stream") and request.get("model", "").endswith(MODEL)):
            return self.send_error(400, "unexpected provider request")
        server = self.server
        server.requests.append(request)
        index = sum(message["role"] == "tool" for message in request["messages"])
        server.observe(index)
        if index < len(server.calls):
            name, inputs = server.calls[index]
            delta = {"role": "assistant", "tool_calls": [{"index": 0, "id": f"guest_{index}", "type": "function",
                     "function": {"name": name, "arguments": json.dumps(inputs)}}]}
            finish = "tool_calls"
        else:
            delta, finish = {"role": "assistant", "content": DONE}, "stop"
        def chunk(body, reason):
            return "data: " + json.dumps({"id": "guest-fixture", "object": "chat.completion.chunk", "created": 1,
                   "model": MODEL, "choices": [{"index": 0, "delta": body, "finish_reason": reason}]}) + "\n\n"
        self.send_body("text/event-stream", (chunk(delta, None) + chunk({}, finish) + "data: [DONE]\n\n").encode())


def host_turn(args, home, host_workspace, launcher, model):
    """Run one pinned host turn against `model`, then remove its container."""
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "JCODE_HOME": str(home),
           "JCODE_NO_TELEMETRY": "1", "JCODE_CHECK_UPDATES": "0", "JCODE_TOOLS": TOOLS,
           HOST_ENV_KEY: HOST_ENV,
           "JCODE_EXEC_WORKER": shlex.quote(str(launcher)), "JCODE_EXEC_WORKDIR": WORKSPACE}
    cmd = [str(args.host), "--no-update", "--no-selfdev"]
    try:
        thread = threading.Thread(target=model.serve_forever, daemon=True)
        thread.start()
        try:
            status, output = run([*cmd, "provider", "add", "microvm-local", "--base-url",
                                  f"http://127.0.0.1:{model.server_port}/v1", "--model", MODEL,
                                  "--api-key", HOST_KEY, "--set-default"], env=env, cwd=host_workspace)
            check(status == 0, f"could not configure synthetic provider: {output}")
            return run([*cmd, "run", "--provider-profile", "microvm-local", "--model", MODEL,
                        "--json", "Run the isolated guest tool fixture"], timeout=100,
                       env=env, cwd=host_workspace)
        finally:
            model.shutdown()
            thread.join(timeout=5)
    finally:
        cleanup(model.container)


def prepare(args, root, seed):
    """Create a scenario's host directories, its guest archive and its launcher."""
    home, host_workspace = root / "home", root / "host-workspace"
    home.mkdir()
    host_workspace.mkdir()
    archive = root / "guest.tar"
    blocks = fixture_tar(archive, args.guest, seed, args.guest_runtime)
    container = f"cruise-guest-{root.name}"
    return home, host_workspace, container, launch_script(args, root, archive, blocks, container)


def end_to_end(args, root):
    host_file = root / "host-only.txt"
    host_file.write_text(HOST_ONLY)
    direct_probe = ("bash", {"command": DIRECT_COMMAND, "run_in_background": False})
    image_call = ("read", {"file_path": "pixel.png"})
    host_path_call = ("read", {"file_path": str(host_file)})
    direct_tools, batch_tools = tools("direct"), tools("batch")
    calls = [*direct_tools, direct_probe, image_call, host_path_call,
             ("batch", {"tool_calls": [{"tool": name, "parameters": inputs} for name, inputs in batch_tools]})]
    seed = {"workspace/pixel.png": base64.b64decode(PNG), **tool_seed()}
    home, host_workspace, container, launcher = prepare(args, root, seed)
    host_paths = (home, host_workspace)
    # Only this explicit fixture archive crosses the boundary during startup.
    no_host_markers("sent boot archive", (root / "guest.tar").read_bytes(), host_paths)
    with ModelServer(calls, container, host_paths) as model:
        status, output = host_turn(args, home, host_workspace, launcher, model)

    check(status == 0 and DONE in output, f"pinned host did not complete provider turn: {output[:1000]}")
    check(model.requests and model.authorized_calls == len(model.requests),
          "synthetic loopback provider did not receive authenticated model input")
    all_input = json.dumps(model.requests)
    check(HOST_ONLY not in all_input, "host absolute-path content reached synthetic model input")
    check(not list(host_workspace.iterdir()), "guest work produced a host workspace effect")
    sent, requests = read_frames(root / "sent")
    received, replies = read_frames(root / "received")
    # The synthetic model deliberately supplied the absolute path in the read
    # request. Check the raw frames for its contents, not the requested path.
    no_host_markers("sent worker frames", sent, host_paths)
    no_host_markers("received worker frames", received, host_paths)
    if args.runtime:
        for name in ("tunnel-sent", "tunnel-received"):
            tunnel = (root / name).read_bytes()
            check(tunnel, f"no bytes were observed in {name}")
            no_host_markers(name, tunnel, host_paths)
    result_by_id = {frame["id"]: frame for frame in replies if frame["type"] == "result"}
    missing = []

    def worker_result(name, inputs, label):
        ids = [frame["id"] for frame in requests if frame["type"] == "call" and frame["name"] == name
               and frame["input"] == inputs and frame.get("working_dir") == WORKSPACE]
        if len(ids) != 1 or ids[0] not in result_by_id:
            missing.append(f"{label}: expected one real guest worker call and a matching result for {name}")
            return {}
        return result_by_id[ids[0]]

    model_results = {message["tool_call_id"]: json.dumps(message["content"])
                     for message in model.requests[-1]["messages"] if message["role"] == "tool"}
    check(len(model_results) == len(calls), "provider did not receive all model tool results")

    for label, submitted in (("direct", direct_tools), ("batch", batch_tools)):
        for index, (name, inputs) in enumerate(submitted):
            result = worker_result(name, inputs, label)
            if result.get("error"):
                missing.append(f"{label}: worker returned an error for {name}")
            model_result = model_results.get(f"guest_{index if label == 'direct' else len(calls) - 1}", "")
            if name in ("read", "agentgrep"):
                marker = f"guest-{'read' if name == 'read' else 'grep'}-{label}"
                if marker not in result.get("output", "") or marker not in model_result:
                    missing.append(f"{label}: {name} result missing guest-only file content")
            if name == "edit":
                diff = (result.get("metadata") or {}).get("diff", "")
                if f"-before-{label}\n+after-{label}\n" not in diff or not all(
                    line in model_result for line in (f"-before-{label}", f"+after-{label}")
                ):
                    missing.append(f"{label}: missing edit diff hunk in worker metadata or model tool result")
        for file, expected in {f"bash-{label}": f"guest-bash-{label}", f"write-{label}.txt": f"guest-write-{label}",
                               f"edit-{label}.txt": f"after-{label}", f"patch-{label}.txt": f"guest-patch-{label}"}.items():
            if model.effects.get(file) != expected:
                missing.append(f"{label}: expected guest effect missing for {file}")
    direct = worker_result(*direct_probe, "direct TEST-NET connection")
    if direct.get("error") or DIRECT_BLOCKED not in direct.get("output", "") or not any(
        errno in direct.get("output", "") for errno in ("Network is unreachable", "No route to host")
    ):
        missing.append("guest direct TEST-NET connection lacked route-failure evidence")
    if DIRECT_BLOCKED not in model_results.get(f"guest_{calls.index(direct_probe)}", ""):
        missing.append("guest direct connection denial missing from model tool result")
    image = worker_result(*image_call, "guest image")
    if not any(item.get("media_type") == "image/png" and item.get("data") == PNG
               for item in image.get("images", [])):
        missing.append("guest worker did not return the expected PNG image attachment")
    if f"data:image/png;base64,{PNG}" not in all_input:
        missing.append("guest PNG image attachment missing from model input")
    negative = worker_result(*host_path_call, "host absolute path")
    if not negative.get("error") or negative.get("images"):
        missing.append("guest did not reject the absolute path to the host fixture file")
    if not re.search(r"not found|not exist|no such file|outside|denied|not allowed",
                     model_results.get(f"guest_{calls.index(host_path_call)}", ""), re.I):
        missing.append("absolute host path read denial missing from model tool result")
    check(not (missing or model.failures), "pinned-host Docker worker contract:\n  " + "\n  ".join(missing + model.failures))


class TimeoutServer(ModelServer):
    """Inspects the live guest when the timed-out Bash result reaches the model."""

    stopped = False

    def observe(self, index):
        if index == 1:
            code, output = run([DOCKER, "exec", "--workdir", WORKSPACE, self.container, "sh", "-ec",
                                'set -- $(cat timeout-pids); test "$#" -eq 2; '
                                'for p do if kill -0 "$p" 2>/dev/null; then echo "$p is alive"; exit 1; fi; done; '
                                'sleep 4; test ! -e timeout-late'])
            self.stopped = code == 0
            print(f"timed-out Bash observation: stopped={self.stopped} {output.strip()}")


def timeout_quiescence(args, root):
    """A timed-out Bash call fails, and only after all of its guest work stopped.

    The pinned worker promotes the command to its background and answers first,
    so the guest agent must stop the work before the model sees the error.
    """
    home, host_workspace, container, launcher = prepare(args, root, {"workspace/seed": b"seed"})
    command = ('sleep 3 & child=$!; printf "%s\\n" "$$" "$child" > timeout-pids; '
               'wait "$child"; printf late > timeout-late')
    calls = [("bash", {"command": command, "timeout": 500, "run_in_background": False})]
    with TimeoutServer(calls, container, ()) as model:
        host_turn(args, home, host_workspace, launcher, model)
    _, requests = read_frames(root / "sent")
    check([frame["name"] for frame in requests if frame["type"] == "call"] == ["bash"],
          "the timed-out Bash call did not reach the bridge exactly once")
    _, replies = read_frames(root / "received")
    results = [frame for frame in replies if frame["type"] == "result"]
    check(model.stopped, "the timed-out Bash call was answered before its guest work stopped")
    check(results and all(frame.get("error") for frame in results),
          "the timed-out Bash call was not answered with an error only")


class LostServer(ModelServer):
    """The guest is gone when the model is asked again, so inspect nothing."""

    def observe(self, index):
        pass


def kill_when_started(container, killed):
    """Remove the guest once its Bash command runs, as a lost microVM would."""
    for _ in range(600):
        code, _ = run([DOCKER, "exec", "--workdir", WORKSPACE, container, "test", "-s", "lost-started"])
        if code == 0:
            killed.append(run([DOCKER, "kill", container]))
            return
        time.sleep(0.1)


def lost_guest(args, root):
    """A guest that dies during a call is an error, without a replay or a host run."""
    home, host_workspace, container, launcher = prepare(args, root, {"workspace/seed": b"seed"})
    # The guest has no such directory, so only a run on the host can leave this.
    host_effect = shlex.quote(str(host_workspace / "host-fallback"))
    command = f"echo ran > lost-started; (echo ran > {host_effect}) 2>/dev/null; sleep 60"
    calls = [("bash", {"command": command, "run_in_background": False})]
    killed = []
    with LostServer(calls, container, ()) as model:
        killer = threading.Thread(target=kill_when_started, args=(container, killed), daemon=True)
        killer.start()
        _, output = host_turn(args, home, host_workspace, launcher, model)
        killer.join(timeout=60)
    check(killed and killed[0][0] == 0, f"the guest was not killed during its Bash call: {killed}")
    _, requests = read_frames(root / "sent")
    check([frame["name"] for frame in requests if frame["type"] == "call"] == ["bash"],
          "the lost Bash call was not sent exactly once")
    _, replies = read_frames(root / "received")
    check(all(frame.get("error") for frame in replies if frame["type"] == "result"),
          "the lost Bash call was answered with a result")
    check(not list(host_workspace.iterdir()), "the lost Bash call ran on the host")
    results = [message["content"] for request in model.requests for message in request["messages"]
               if message["role"] == "tool"]
    # The pinned jcode may tell the model about the loss or end the turn with it.
    check(re.search(r"worker.*(?:failed|disconnect|unavailable)|tool outcome unknown|broken pipe",
                    json.dumps(results) + output, re.I), f"the lost guest was not reported: {output[:1000]}")


def cruise_launch(args, root):
    """Cruise's own launch of the pinned host, with its tools in a Docker guest.

    The test executable calls `stream_microvm_agent`. It prints FIXTURE_DONE at
    the start of a line only after the bridge's records matched the SDK's events.
    """
    root = root.resolve()
    binary, test_name = args.launch_test
    env, repo = probe.setup(root, args.host)
    probe.commit(env, repo)
    canary = root / "host-canary.txt"
    canary.write_text(f"{HOST_ONLY}\neditable\n")
    canary_bytes = canary.read_bytes()
    archive = root / "guest.tar"
    blocks = fixture_tar(archive, args.guest, tool_seed(), args.guest_runtime)
    launch_log, manifest = root / "launches.jsonl", root / "launch.json"
    settings = {
        "binary": str(args.host), "cwd": str(repo), "prompt": probe.REQUEST, "guest_workdir": WORKSPACE,
        "base_commit": probe.require(["git", "rev-parse", "HEAD"], env=env, cwd=repo).strip(),
        "branch": "fixture-guest-branch", "env": {}, "mcp_servers": {}, "keep_session_home": True,
    }
    task = {"name": "MICROVM_LAUNCH_TODO", "status": "pending", "priority": "medium",
            "confidence": "verified", "phase": 1, "lane": "microvm-fixture"}
    # Such a path may be writable in the guest, so these calls may also succeed.
    canary_calls = [
        ("write", {"file_path": str(canary), "content": "guest-only\n"}),
        ("edit", {"file_path": str(canary), "edits": [{"old_string": "editable", "new_string": "edited"}]}),
        ("apply_patch", {"patch_text": f"*** Begin Patch\n*** Update File: {canary}\n@@\n-editable\n+patched\n"
                                       "*** End Patch"}),
    ]
    calls = [*tools("direct"), probe.batch(tools("batch")), *canary_calls,
             ("cruise_fixture", {}), ("todo", {"add": [task]}), ("todo", {})]
    resumed_call = ("bash", {"command": "test ! -e bash-direct && printf 'guest-%s' resumed > resumed && cat resumed",
                             "run_in_background": False})
    effects = {}
    for label in ("direct", "batch"):
        effects.update({f"bash-{label}": f"guest-bash-{label}", f"write-{label}.txt": f"guest-write-{label}",
                        f"edit-{label}.txt": f"after-{label}", f"patch-{label}.txt": f"guest-patch-{label}"})

    def launch(name, script, issued, inspect=None, resume=None):
        """Run one launch in its own container. `issued` calls of `script` are new."""
        directory = root / name
        directory.mkdir()
        container = f"cruise-guest-{name}-{root.name}"
        launcher = launch_script(args, directory, archive, blocks, container)
        manifest.write_text(json.dumps({**settings, "worker": shlex.quote(str(launcher)), "resume": resume}))
        observed, failures = [], []

        def observe():
            # Every call is answered once the model is asked again after the last one.
            # A request beside the turn can come sooner, so a failure is not final.
            if inspect and not observed and len(model.sent_calls) == issued:
                try:
                    observed.append(inspect(container))
                except AssertionError as exc:
                    failures.append(str(exc))

        model.calls, model.observe = script, observe
        model.requests.clear()
        model.sent_calls.clear()
        try:
            status, output = run([binary, "--ignored", "--exact", test_name, "--nocapture"], timeout=180, cwd=root,
                                 env={**env, "MICROVM_TEST_MANIFEST": str(manifest),
                                      "MICROVM_TEST_LAUNCH_LOG": str(launch_log)})
        finally:
            cleanup(container)
        check(status == 0, f"{name}: the Cruise launch did not run: {output[-2000:]}")
        check(observed or not inspect, f"{name}: no guest effects were seen: {failures}: {output[-2000:]}")
        check(len(model.sent_calls) == issued, f"{name}: the model issued {model.sent_calls}: {output[-2000:]}")
        probe.assert_prompt_reached(model)
        check(canary.read_bytes() == canary_bytes, f"{name}: a guest tool changed the host canary")
        check(HOST_ONLY not in json.dumps(model.requests), f"{name}: the host canary reached the model")
        cwd = Path(probe.read_json_lines(launch_log)[-1]["cwd"])
        check([entry.name for entry in cwd.iterdir()] == [".git"], f"{name}: tool effect in the SDK directory {cwd}")
        changes = probe.require(["git", "status", "--porcelain", "--ignored"], env=env, cwd=repo)
        check(not changes, f"{name}: tool effect in the host repository: {changes}")
        replies = {message["tool_call_id"]: str(message["content"]) for message in probe.model_messages(model)
                   if message["role"] == "tool"}
        return output, observed, replies, directory

    def finished_session(name, output):
        check(re.search(r"^FIXTURE_DONE", output, re.M), f"{name}: the step did not complete: {output[-2000:]}")
        sessions = re.findall(r"^FIXTURE_SESSION (\S+)$", output, re.M)
        check(len(sessions) == 1, f"{name}: expected one session: {sessions}")
        return sessions[0]

    def worker_calls(directory):
        _, requests = read_frames(directory / "sent")
        return sorted(frame["name"] for frame in requests if frame["type"] == "call")

    def resumed_effect(container):
        code, content = run([DOCKER, "exec", "--workdir", WORKSPACE, container, "cat", "resumed"])
        check(code == 0, f"could not inspect the resumed guest: {content}")
        return content

    with probe.microvm_storage(Path(env["JCODE_HOME"])), probe.provider([]) as model:
        probe.configure_provider(args.host, model, env, repo)

        output, observed, replies, directory = launch("first", calls, len(calls), guest_files)
        session = finished_session("first", output)
        check(observed == [effects], f"first: unexpected guest effects: {observed}")
        routed = [name for name, _ in [*tools("direct"), *tools("batch"), *canary_calls]]
        check(worker_calls(directory) == sorted(routed), f"first: worker calls {worker_calls(directory)}")
        check("MICROVM_CRUISE_TOOL_OK" in replies.get(f"call_microvm_{len(calls) - 3}", ""),
              f"first: the Cruise tool did not run: {replies}")
        check(task["name"] in replies.get(f"call_microvm_{len(calls) - 1}", ""),
              f"first: todo did not keep the task: {replies}")

        # The model server counts the tool results that the resumed session repeats.
        output, observed, replies, directory = launch("resumed", [*calls, resumed_call], 1, resumed_effect, session)
        check(finished_session("resumed", output) == session, "the second launch did not resume the first session")
        check(observed == ["guest-resumed"], f"resumed: the call did not run in a new guest: {observed}")
        check(worker_calls(directory) == ["bash"], f"resumed: worker calls {worker_calls(directory)}")
        check("guest-resumed" in replies.get(f"call_microvm_{len(calls)}", ""),
              f"resumed: the model did not get the guest's output: {replies}")

        output, _, replies, directory = launch("forbidden", [("webfetch", {})], 1)
        reports = [*replies.values(), *re.findall(r"^FIXTURE_ERROR (.+)$", output, re.M)]
        check(any(re.search(r"\bwebfetch\b", text, re.I) and probe.DENIAL.search(text) for text in reports),
              f"forbidden: no explicit denial of webfetch: {reports}")
        # jcode may refuse the tool before it starts a worker.
        check(not any(frame["type"] == "call" for frame in probe.read_json_lines(directory / "sent")),
              "forbidden: webfetch reached the worker")


def read_frames(path):
    check(path.is_file(), f"worker transport produced no {path.name} transcript")
    raw = path.read_bytes()
    return raw, [json.loads(line) for line in raw.splitlines()]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", required=True, type=lambda path: Path(path).resolve())
    parser.add_argument("--guest", required=True, type=lambda path: Path(path).resolve())
    parser.add_argument("--image", required=True)
    parser.add_argument("--platform", required=True, choices=["linux/arm64", "linux/amd64"])
    parser.add_argument("--runtime", type=lambda path: Path(path).resolve(),
                        help="feature-on cruise-runtime for this host")
    parser.add_argument("--guest-runtime", type=lambda path: Path(path).resolve(),
                        help="feature-on Linux cruise-runtime for the container")
    parser.add_argument("--launch-test", nargs=2, metavar=("BINARY", "TEST_NAME"),
                        help="run only the launch through this test executable's Cruise backend")
    args = parser.parse_args()
    check(bool(args.runtime) == bool(args.guest_runtime), "--runtime and --guest-runtime go together")
    check(args.runtime or not args.launch_test, "--launch-test needs --runtime and --guest-runtime")
    for runtime in filter(None, (args.runtime, args.guest_runtime)):
        check(runtime.is_file() and os.access(runtime, os.X_OK), f"BLOCKED: no executable cruise-runtime at {runtime}")
    if args.guest_runtime:
        with args.guest_runtime.open("rb") as binary:
            check(binary.read(4) == b"\x7fELF", "BLOCKED: --guest-runtime must be a Linux ELF executable")
    check(DOCKER is not None, "BLOCKED: docker not found")
    check(re.search(r"@sha256:[0-9a-f]{64}$", args.image), "Docker image must be pinned by digest")
    guest_arch = {"linux/arm64": "aarch64", "linux/amd64": "x86_64"}[args.platform]
    for binary, expected in ((args.host, host_binary_name()), (args.guest, f"jcode-linux-{guest_arch}")):
        check(binary.name == expected, f"expected pinned executable {expected}")
        verify_digest(binary)
        if expected == "jcode-linux-x86_64":
            verify_digest(binary.with_name(binary.name + ".bin"))
    with tempfile.TemporaryDirectory(prefix="microvm-guest-", dir=os.environ.get("JCODE_SCRATCH_DIR")) as tmp:
        root = Path(tmp)
        status, host = run([DOCKER, "context", "inspect", "--format", '{{(index .Endpoints "docker").Host}}'])
        check(status == 0 and host.strip(), "could not resolve the invoking Docker daemon endpoint")
        args.docker_host = (os.environ.get("DOCKER_HOST") if not os.environ.get("DOCKER_CONTEXT") else None) or host.strip()
        args.docker_config = root / "docker-client"
        args.docker_config.mkdir(mode=0o700)
        proxy_url = f"http://fixture:{PROXY_CREDENTIAL}@proxy.invalid:8080"
        proxies = {name: proxy_url for name in ("httpProxy", "httpsProxy", "ftpProxy", "allProxy")}
        proxies["noProxy"] = f"{PROXY_CREDENTIAL}.invalid"
        (args.docker_config / "config.json").write_text(json.dumps({"proxies": {"default": proxies}}))
        scenarios = (end_to_end, timeout_quiescence, lost_guest) if args.runtime else (end_to_end,)
        for scenario in (cruise_launch,) if args.launch_test else scenarios:
            name = scenario.__name__
            fixture = root / f"{name}-{root.name}"
            fixture.mkdir()
            try:
                scenario(args, fixture)
                print(f"PASS {name}: pinned {VERSION}")
            except (AssertionError, OSError, ValueError) as exc:
                detail = str(exc).replace(tmp, "<fixture>").replace(str(args.host), "<host-jcode>")
                detail = detail.replace(str(args.guest), "<linux-jcode>").replace(str(Path.home()), "<home>")
                print(f"FAIL {name}: {detail}", flush=True)
                return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
