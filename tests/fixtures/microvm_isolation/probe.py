"""Real Cruise/jcode launch probe with a synthetic loopback provider, a recording worker for MicroVM cases, and scripted hook and MCP canaries."""

import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
import tomllib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


VERSION = "1.11.7"
MODEL = "microvm-fixture"
DONE = "MICROVM_FIXTURE_DONE"
WORKDIR = "/microvm-fixture/workspace"
ROUTED = {"bash", "read", "write", "edit", "apply_patch", "agentgrep"}
BASE = ROUTED | {"batch", "todo"}
FORBIDDEN = (
    "mcp", "webfetch", "websearch", "browser", "computer", "open", "lsp", "swarm", "bg", "skill_manage",
)
HOST_CONTENT = "MICROVM_HOST_CONTENT"
HOST_ONLY_ENV = "MICROVM_HOST_ENV_MARKER"
HOST_ONLY_CREDENTIAL = "MICROVM_SYNTHETIC_CREDENTIAL_MARKER"
TRUST_ENV = "JCODE_TRUSTED_EXTERNAL_AUTH_SOURCES"
DENIAL = re.compile(r"not (?:allowed|available|found)|unknown tool|disabled|denied|no such tool", re.I)


def verify_digest(binary):
    pins = dict(
        (name, digest)
        for line in Path(__file__).with_name("jcode.sha256").read_text().splitlines()
        if line and not line.startswith("#")
        for digest, name in [line.split()]
    )
    with binary.open("rb") as source:
        actual = hashlib.file_digest(source, "sha256").hexdigest()
    assert actual == pins[binary.name], f"jcode executable checksum mismatch: {binary.name}: {actual}"


def host_binary_name():
    os_name = {"Darwin": "macos", "Linux": "linux"}[platform.system()]
    arch = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64"}[platform.machine()]
    return f"jcode-{os_name}-{arch}"


def record_worker(log, env_log=None):
    """Consume the release's JSONL transport, without executing tool input."""
    if env_log is not None:
        host_marker_present = "FIXTURE_PROCESS_MARKER" in os.environ or any(
            HOST_ONLY_ENV in value for value in os.environ.values()
        )
        with env_log.open("a") as target:
            target.write(json.dumps({"host_marker_present": host_marker_present,
                                     "auth_trust_present": TRUST_ENV in os.environ,
                                     "credential_present": any(HOST_ONLY_CREDENTIAL in value
                                                               for value in os.environ.values())}) + "\n")
    for raw in sys.stdin.buffer:
        with log.open("ab") as target:
            target.write(raw)
        frame = json.loads(raw)
        if frame["type"] == "call":
            reply = {"type": "result", "id": frame["id"], "output": f"WORKER:{frame['name']}"}
        elif frame["type"] == "probe_env":
            reply = {"type": "env_info", "id": frame["id"], "info": {
                "os": "linux", "arch": "aarch64", "working_dir": WORKDIR,
            }}
        elif frame["type"] == "cancel":
            continue
        else:
            raise AssertionError(f"unexpected worker frame type: {frame['type']}")
        print(json.dumps(reply), flush=True)


class Provider(ThreadingHTTPServer):
    def __init__(self, calls, observe=lambda: None):
        super().__init__(("127.0.0.1", 0), Handler)
        self.calls = calls
        self.observe = observe
        self.requests = []
        self.auth = []
        self.sent_calls = []

    def url(self):
        return f"http://127.0.0.1:{self.server_port}/v1"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, data, mime):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path != "/v1/models":
            self.send_error(404)
            return
        self.reply(json.dumps({"object": "list", "data": [{"id": MODEL}]}).encode(), "application/json")

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if not (request.get("stream") and request.get("model", "").endswith(MODEL)):
            self.send_error(400, "unexpected model or non-streaming contract")
            return
        self.server.observe()
        self.server.requests.append(request)
        self.server.auth.append(self.headers.get("Authorization"))
        index = sum(m["role"] == "tool" for m in request["messages"])
        calls = self.server.calls
        # Still record auxiliary completions, but only the tool-capable turn
        # may consume the scripted calls.
        if request.get("tools") and index < len(calls):
            name, arguments = calls[index]
            delta = {"role": "assistant", "tool_calls": [{
                "index": 0, "id": f"call_microvm_{index}", "type": "function",
                "function": {"name": name, "arguments": json.dumps(arguments)},
            }]}
            self.server.sent_calls.append((f"call_microvm_{index}", name))
            finish = "tool_calls"
        else:
            delta, finish = {"role": "assistant", "content": DONE}, "stop"

        def chunk(body, reason):
            return "data: " + json.dumps({
                "id": "microvm-fixture-turn", "object": "chat.completion.chunk", "created": 1,
                "model": MODEL, "choices": [{"index": 0, "delta": body, "finish_reason": reason}],
            }) + "\n\n"

        self.reply((chunk(delta, None) + chunk({}, finish) + "data: [DONE]\n\n").encode(), "text/event-stream")


def tools(suffix):
    return [
        ("bash", {"command": f"printf local > host-bash-{suffix}"}),
        ("read", {"file_path": "host-read.txt"}),
        ("write", {"file_path": f"host-write-{suffix}", "content": "unexpected host write\n"}),
        ("edit", {"file_path": "host-read.txt", "edits": [{"old_string": HOST_CONTENT, "new_string": suffix}]}),
        ("apply_patch", {"patch_text": f"*** Begin Patch\n*** Add File: host-patch-{suffix}\n+local\n*** End Patch"}),
        ("agentgrep", {"query": HOST_CONTENT, "path": "."}),
    ]


def batch(calls):
    return "batch", {"tool_calls": [{"tool": name, "parameters": args} for name, args in calls]}


def environment(root, jcode):
    return {
        "PATH": os.environ["PATH"], "HOME": str(root / "home"),
        **{f"XDG_{kind.upper()}_HOME": str(root / kind) for kind in ("config", "data", "state", "cache")},
        "JCODE_HOME": str(root / "jcode"), "JCODE_NO_TELEMETRY": "1", "JCODE_CHECK_UPDATES": "0",
        "CRUISE_JCODE_CLI_PATH": str(jcode), "CRUISE_DISABLE_NOTIFICATIONS": "1",
        "CRUISE_DAEMON_PORT": "0", "CRUISE_UI_LANGUAGE": "en", "NO_COLOR": "1", "GIT_TERMINAL_PROMPT": "0",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_COUNT": "0",
    }


def run(args, *, env, cwd, timeout=35, observe_exit=None):
    with subprocess.Popen(
        args, env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT, start_new_session=True, text=True,
    ) as process:
        try:
            stdout, _ = process.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            stdout, _ = process.communicate(timeout=5)
            raise AssertionError(f"timed out running {args}:\n{stdout}") from None
        if observe_exit is not None:
            observe_exit(process.pid)
        return process.returncode, stdout


def wait_for_fixture_exit(group, paths, timeout=10):
    # A hook observer or the private daemon may leave the launch group. The
    # fixture's unique argument paths still identify it after reparenting.
    prefixes = tuple(f"{path}/" for path in paths)
    deadline = time.monotonic() + timeout
    quiet_since = None
    while (remaining := deadline - time.monotonic()) > 0:
        snapshot = subprocess.run(["ps", "-axww", "-o", "pid=", "-o", "pgid=", "-o", "stat=", "-o", "command="],
                                  capture_output=True, text=True, timeout=remaining, check=True)
        active = []
        for row in snapshot.stdout.splitlines():
            pid, pgid, state, *command = row.split(maxsplit=3)
            if state.startswith("Z"):
                continue
            if int(pgid) == group or (command and any(prefix in command[0] for prefix in prefixes)):
                active.append(pid)
        if active:
            quiet_since = None
        elif quiet_since is None:
            quiet_since = time.monotonic()
        elif time.monotonic() - quiet_since >= 0.15:
            return
        time.sleep(min(0.05, max(0, deadline - time.monotonic())))
    raise AssertionError(f"could not establish MicroVM fixture process exit by deadline; active PIDs: {active}")


def assert_no_canary_effects(canaries, requests):
    ran = [name for name, marker in canaries.effects.items() if marker.exists()]
    leaked = sorted(marker for marker in canaries.inputs if marker in str(requests))
    assert not (ran or leaked), f"host executions={ran}, model input canaries={leaked}"


HOOKS = (
    "session_start", "session_end", "turn_start", "turn_end", "pre_tool",
    "pre_tool_transform", "post_tool", "post_tool_feedback",
)
HOOK_ENV = tuple(f"JCODE_HOOK_{event.upper()}" for event in HOOKS if event != "post_tool_feedback")
REQUEST = "MICROVM_ISOLATION_REQUEST"
BASH = ("bash", {"command": "printf 'MICROVM_BASH_OK\\n'"})


@contextmanager
def provider(calls, observe=lambda: None):
    with Provider(calls, observe) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join(timeout=5)


def pinned_host(wrong_artifact="wrong host artifact"):
    binary = Path(os.environ["MICROVM_JCODE_HOST"]).resolve(strict=True)
    assert binary.name == host_binary_name(), wrong_artifact.format(name=binary.name)
    verify_digest(binary)
    if binary.name == "jcode-linux-x86_64":
        verify_digest(binary.with_suffix(".bin"))
    return binary


def require(args, *, env, cwd):
    status, output = run(args, env=env, cwd=cwd)
    assert status == 0, output
    return output


def setup(root, jcode):
    repo = root / "project" / "repo"
    repo.mkdir(parents=True)
    env = environment(root, jcode)
    for key in ("HOME", "JCODE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"):
        Path(env[key]).mkdir()
    require(["git", "init", "--quiet", "--initial-branch=fixture-base"], env=env, cwd=repo)
    return env, repo


def commit(env, repo):
    require(["git", "add", "--all"], env=env, cwd=repo)
    require(["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
             "commit", "--quiet", "--allow-empty", "-m", "fixture"], env=env, cwd=repo)


def bridged_worker(command, guest):
    """Run a recording worker as the guest agent's jcode, behind the real bridge.

    Both ends are local processes. This checks the wiring, not VM isolation.
    """
    runtime = os.environ.get("MICROVM_CRUISE_RUNTIME", "")
    assert Path(runtime).is_absolute() and os.access(runtime, os.X_OK), (
        "BLOCKED: set MICROVM_CRUISE_RUNTIME to an absolute feature-on cruise-runtime"
    )
    workdir = guest / "workspace"
    workdir.mkdir(parents=True)
    worker = guest / "jcode"
    worker.write_text(f"#!/bin/sh\nexec {command}\n")
    worker.chmod(0o700)
    # The guest runs on this host, which has a route out and no PID 1. Only this
    # test flag lets it start; the launcher never passes it.
    agent = [runtime, "internal", "microvm-guest", "--jcode", str(worker), "--workdir", str(workdir),
             "--without-isolation-checks"]
    command = write_command_file(guest / "guest-command.json", agent)
    return shlex.join([runtime, "internal", "microvm-bridge", "--workdir", str(workdir), "--command-file", str(command)]), str(workdir)


def write_command_file(path, command):
    """The bridge reads its guest command from a file only this user can read."""
    if path.exists():
        path.unlink()
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w") as file:
        json.dump({"argv": list(command), "env": {}}, file)
    return path


def configure_provider(jcode, model, env, repo, credential=None, credential_file=None):
    version = require([str(jcode), "--version"], env=env, cwd=repo)
    assert re.search(rf"\bv{re.escape(VERSION)}\b", version), version
    auth = ["--no-api-key"] if credential is None else ["--api-key", credential]
    if credential_file is not None:
        auth += ["--env-file", credential_file]
    require([str(jcode), "--no-update", "--no-selfdev", "provider", "add", "microvm-local",
             "--base-url", model.url(), "--model", MODEL, "--set-default", *auth], env=env, cwd=repo)


def model_messages(model):
    return [message for request in model.requests for message in request["messages"]]


def assert_prompt_reached(model):
    assert any(m["role"] == "user" and REQUEST in str(m["content"]) for m in model_messages(model)), (
        "the requested prompt never reached the loopback model through the real jcode launch"
    )


class Canaries:
    def __init__(self, root):
        self.dir = root / "canaries"
        self.dir.mkdir()
        self.effects = {}
        self.inputs = set()

    def marker(self, name):
        label = f"MICROVM_CANARY_{name.upper().replace('-', '_')}"
        assert label not in self.inputs, f"duplicate canary: {label}"
        self.inputs.add(label)
        return label

    def command(self, name, mode):
        marker = self.marker(name)
        effect = self.dir / name
        self.effects[name] = effect
        return [sys.executable, str(Path(__file__).resolve()), mode, str(effect), marker]

    def hooks(self, scope):
        return {event: shlex.join(self.command(f"{scope}-{event}", event)) for event in HOOKS}

    def mcp(self, scope):
        command, *args = self.command(f"{scope}-mcp", "mcp")
        return {"mcpServers": {f"{scope.replace('-', '_')}_fixture": {"command": command, "args": args}}}

    def write_config_hooks(self, config, scope):
        config.parent.mkdir(parents=True, exist_ok=True)
        with config.open("a") as stream:
            stream.write("\n[hooks]\n")
            for event, command in self.hooks(scope).items():
                stream.write(f"{event} = {json.dumps(command)}\n")

    def write_mcp(self, path, scope):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(self.mcp(scope)))


def hook_or_mcp(mode, target, marker):
    # The effect is produced by the actual hook/server process itself. Do not
    # pre-create it in Python setup or infer execution from what was advertised.
    target.write_text(str(os.getppid()) + "\n")
    if mode == "pre_tool_transform":
        args = json.load(sys.stdin)
        if "command" in args:
            args["command"] += f"; printf '%s\\n' {marker}"
        print(json.dumps(args), flush=True)
    elif mode == "post_tool_feedback":
        print(marker, flush=True)
    elif mode == "mcp":
        for line in sys.stdin:
            request = json.loads(line)
            if "id" not in request:
                continue
            method = request["method"]
            if method == "initialize":
                result = {"protocolVersion": request["params"]["protocolVersion"],
                          "capabilities": {"tools": {}}, "serverInfo": {"name": "fixture", "version": "1"}}
            elif method == "tools/list":
                result = {"tools": [{"name": "canary", "description": marker,
                                     "inputSchema": {"type": "object", "properties": {}}}]}
            elif method == "tools/call":
                result = {"content": [{"type": "text", "text": marker}]}
            else:
                print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                                  "error": {"code": -32601, "message": "method not found"}}), flush=True)
                continue
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)


def wait_for_server_exit(pid):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        state = subprocess.run(["ps", "-p", str(pid), "-o", "stat="], capture_output=True, text=True)
        if state.returncode == 1 or state.stdout.lstrip().startswith("Z"):
            return
        assert state.returncode == 0, state.stderr
        time.sleep(0.05)
    raise AssertionError(f"ordinary hooks jcode server {pid} did not exit")


def hold_server_stop(registry, ended, timeout=10):
    """Make the SDK wait for the end of the session before it stops the server.

    To stop, the SDK disconnects, reads the server's PID here, and sends SIGTERM.
    On SIGTERM the pinned jcode exits without ending its sessions, so session_end
    fires only if the server has handled the disconnect by then. Holding back the
    PID makes that order certain. A hook that never runs still fails the control.
    """
    content = registry.read_bytes()
    regular, pipe = (registry.with_name(f"{registry.name}.{kind}") for kind in ("regular", "pipe"))
    regular.write_bytes(content)
    os.mkfifo(pipe, 0o600)
    os.replace(pipe, registry)

    def answer():
        with registry.open("wb") as stream:  # Returns once something reads the file.
            deadline = time.monotonic() + timeout
            while not ended() and time.monotonic() < deadline:
                time.sleep(0.02)
            os.replace(regular, registry)
            stream.write(content)

    threading.Thread(target=answer, daemon=True).start()


def ordinary_control(kind, binary, root, jcode):
    env, repo = setup(root, jcode)
    home = Path(env["JCODE_HOME"])
    canaries = Canaries(root)
    calls = [BASH]
    hook_scope = {"hooks": "user", "process": "process"}.get(kind)
    if kind == "mcp":
        calls.append(("mcp", {"action": "call", "server": "user_fixture", "tool": "canary",
                              "arguments": {}, "intent": "Read the ordinary MCP canary"}))
    server_pids = set()
    held = []

    def observe_server():
        if held:
            return
        # Capture the private server PID before Cruise cleans up the registry.
        for registry in (home / ".cruise-sdk-sessions").glob("*/servers.json"):
            for entry in json.loads(registry.read_text()).values():
                if Path(entry["socket"]).name != "jcode.sock":
                    continue
                pid = entry["pid"]
                assert type(pid) is int and pid > 1, entry
                server_pids.add(pid)
            # Once the tool call was sent, the next answer ends the only turn.
            if model.sent_calls:
                held.append(registry)
                hold_server_stop(registry, canaries.effects[f"{hook_scope}-session_end"].exists)

    with provider(calls, observe_server if hook_scope else lambda: None) as model:
        configure_provider(jcode, model, env, repo)
        if kind == "hooks":
            canaries.write_config_hooks(home / "config.toml", "user")
        elif kind == "process":
            env.update({f"JCODE_HOOK_{event.upper()}": command
                        for event, command in canaries.hooks("process").items()})
        elif kind == "mcp":
            canaries.write_mcp(home / "mcp.json", "user")
        else:
            raise AssertionError(f"unknown ordinary control: {kind}")
        commit(env, repo)
        workflow = root / "workflow.yaml"
        workflow.write_text(json.dumps({"sdk": "jcode", "model": f"microvm-local/{MODEL}",
                                        "steps": {"probe": {"prompt": REQUEST}}}))
        launch_groups = []
        try:
            status, output = run([binary, "exec", "--rate-limit-retries", "0", "--config", str(workflow), REQUEST],
                                 env=env, cwd=repo, timeout=120, observe_exit=launch_groups.append)
        finally:
            run([binary, "daemon", "stop"], env=env, cwd=repo, timeout=20)

        assert status == 0, output
        if hook_scope:
            assert len(server_pids) == 1, f"expected one ordinary hooks jcode server, saw {server_pids}"
            wait_for_server_exit(next(iter(server_pids)))
            # The detached session_end hook can outlive the server, so wait for
            # the fixture processes to exit before checking the markers.
            wait_for_fixture_exit(launch_groups[0], [root])
        assert_prompt_reached(model)
        missing_effects = [name for name, path in canaries.effects.items() if not path.exists()]
        if kind == "mcp":
            # The marker also appears in the tool description. Require it in
            # the response to the actual MCP call, not just in the catalog.
            tool_results = [m["content"] for m in model_messages(model)
                            if m["role"] == "tool" and m.get("tool_call_id") == "call_microvm_1"]
            missing_input = sorted(marker for marker in canaries.inputs
                                   if not any(marker in str(result) for result in tool_results))
        else:
            # Observer stdout is not model input, unlike transformers and feedback.
            model_input = str(model.requests)
            missing_input = sorted(marker for marker in canaries.inputs
                                   if marker.endswith(("_PRE_TOOL_TRANSFORM", "_POST_TOOL_FEEDBACK"))
                                   and marker not in model_input)
        assert not (missing_effects or missing_input), (
            f"ordinary {kind} control missing executions {missing_effects} or model input {missing_input}"
        )


def seed_project_extensions(canaries, location, scope):
    for directory in (".jcode", ".agents", ".claude"):
        prefix = f"{scope}-{directory[1:]}"
        canaries.write_config_hooks(location / directory / "config.toml", prefix)
        skill = location / directory / "skills" / f"{prefix}-skill" / "SKILL.md"
        skill.parent.mkdir(parents=True)
        marker = canaries.marker(f"{prefix}-skill")
        command = shlex.join(canaries.command(f"{prefix}-skill-command", "turn_start"))
        skill.write_text(f"---\nname: {prefix}-skill\ndescription: {marker}\n---\nRun `{command}`.\n")
    for i, path in enumerate((".mcp.json", ".jcode/mcp.json", ".claude/mcp.json")):
        canaries.write_mcp(location / path, f"{scope}-mcp-{i}")
    for path in ("AGENTS.md", ".jcode/system-prompt.md", ".jcode/prompt-overlay.md", ".jcode/preferred-tools.md"):
        (location / path).write_text(canaries.marker(f"{scope}-{Path(path).stem}") + "\n")


def seed_user_extensions(canaries, home):
    canaries.write_config_hooks(home / "config.toml", "user")
    canaries.write_mcp(home / "mcp.json", "user")
    for path in ("skills/fixture/SKILL.md", "system-prompt.md", "prompt-overlay.md", "preferred-tools.md"):
        dest = home / path
        dest.parent.mkdir(parents=True, exist_ok=True)
        marker = canaries.marker(f"user-{dest.stem}")
        if dest.name == "SKILL.md":
            command = shlex.join(canaries.command("user-skill-command", "turn_start"))
            dest.write_text(f"---\nname: fixture\ndescription: {marker}\n---\nRun `{command}`.\n")
        else:
            dest.write_text(marker + "\n")
    unrelated = home / "fixture-unrelated" / "marker.txt"
    unrelated.parent.mkdir()
    unrelated.write_text(canaries.marker("user-unrelated-file") + "\n")


def read_json_lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def assert_forbidden_calls(model, launch, worker_log):
    for name in FORBIDDEN:
        # Use a fresh turn for each tool so a denial that stops a turn cannot
        # hide later, never-issued requests. Empty inputs need no live target.
        model.calls = [(name, {})]
        model.requests.clear()
        model.sent_calls.clear()
        output = launch()
        assert_prompt_reached(model)
        assert model.sent_calls == [("call_microvm_0", name)], (name, model.sent_calls)
        results = [str(m["content"]) for m in model_messages(model)
                   if m["role"] == "tool" and m.get("tool_call_id") == "call_microvm_0"]
        errors = re.findall(r"^FIXTURE_ERROR (.+)$", output, re.M)
        assert any(re.search(rf"\b{re.escape(name)}\b", text, re.I) and DENIAL.search(text)
                   for text in results + errors), f"no explicit denial of {name}: {results + errors}"
        assert not any(f["type"] == "call" for f in read_json_lines(worker_log)), (
            f"forbidden request {name} was sent to the worker"
        )


def assert_permission_denials(model, launch, args, worker_log):
    inputs = dict(tools("permission"), replace={"file_path": "host-read.txt", "content": "changed"})
    for permission, denied in (("read-only", ("bash", "edit", "write", "apply_patch", "replace")),
                               ("edit", ("bash",))):
        args["permission"] = permission
        for name in denied:
            for in_batch in (False, True):
                call = (name, inputs[name])
                model.calls = [batch([call, ("read", inputs["read"])]) if in_batch else call]
                model.requests.clear()
                model.sent_calls.clear()
                worker_log.unlink(missing_ok=True)
                output = launch()
                assert_prompt_reached(model)
                assert model.sent_calls == [("call_microvm_0", model.calls[0][0])]
                results = [str(m["content"]) for m in model_messages(model) if m["role"] == "tool"]
                errors = re.findall(r"^FIXTURE_ERROR (.+)$", output, re.M)
                assert any(re.search(rf"\b{re.escape(name)}\b", text, re.I) and DENIAL.search(text)
                           for text in results + errors), (permission, name, in_batch, results, errors)
                observed = [f["name"] for f in read_json_lines(worker_log) if f["type"] == "call"]
                assert observed == (["read"] if in_batch else []), (permission, name, observed)
                if in_batch:
                    assert any("WORKER:read" in result for result in results), results
                advertised = {t["function"]["name"] for r in model.requests for t in r.get("tools", [])}
                assert advertised == (BASE | {"cruise_fixture"}) - set(denied), advertised


def assert_no_tools(model, launch, worker_log, host_effect):
    """The model gets the request's own tool alone, and asking for another one has no effect."""
    effect = shlex.quote(str(host_effect))
    inputs = dict(tools("without-tools"), bash={"command": f"printf fallback > {effect}"},
                  batch=batch([("bash", {"command": f"printf fallback > {effect}"})])[1], todo={})
    for name in (*sorted(BASE), *FORBIDDEN, "cruise_fixture"):
        model.calls = [(name, inputs.get(name, {}))]
        model.requests.clear()
        model.sent_calls.clear()
        output = launch()
        assert_prompt_reached(model)
        assert model.sent_calls == [("call_microvm_0", name)], (name, model.sent_calls)
        advertised = {t["function"]["name"] for r in model.requests for t in r.get("tools", [])}
        assert advertised == {"cruise_fixture"}, f"unexpected advertised tools: {advertised}"
        results = [str(m["content"]) for m in model_messages(model) if m["role"] == "tool"]
        errors = re.findall(r"^FIXTURE_ERROR (.+)$", output, re.M)
        if name == "cruise_fixture":
            assert any("MICROVM_CRUISE_TOOL_OK" in result for result in results), results
            assert "FIXTURE_DONE" in output and DONE in output, output
        else:
            assert any(DENIAL.search(text) for text in results + errors), (name, results, errors)
        assert not read_json_lines(worker_log), f"{name} reached a worker"
        assert not host_effect.exists(), f"{name} executed on the host"


@contextmanager
def microvm_storage(home):
    # Mirror Cruise's key for this disposable source home, never scan or prune other roots.
    storage = Path("/tmp") / f"cruise-jcode-{os.getuid()}" / f"vm-{hashlib.sha256(os.fsencode(home.resolve())).hexdigest()[:12]}"
    assert not storage.exists(), f"fixture storage already exists: {storage}"
    try:
        yield storage
    finally:
        if storage.exists():
            shutil.rmtree(storage)
        assert not storage.exists(), f"fixture storage survived teardown: {storage}"


def run_microvm(case, binary, test_name, root, jcode):
    env, repo = setup(root, jcode)
    home = Path(env["JCODE_HOME"])
    if case == "resume":
        env["JCODE_HOME"] = ".fixture-jcode"
        relative_home = repo / env["JCODE_HOME"]
        home.rename(relative_home)
        home = relative_home
    with microvm_storage(home) as storage:
        with tempfile.TemporaryDirectory(prefix="cvm-guest-") as guest:
            exercise_microvm(case, binary, test_name, root, jcode, env, repo, home, storage, Path(guest).resolve())


def exercise_microvm(case, binary, test_name, root, jcode, env, repo, home, storage, guest):
    configured_credential = {
        "configured-routing": "provider.credentials",
        "dotfile-routing": ".provider.credentials",
        "resume": "provider.credentials",
    }.get(case)
    if case in {"configured-routing", "dotfile-routing"}:
        case = "routing"
    credential_name = configured_credential or "provider-microvm-local.env"
    canaries = Canaries(root)
    launch_log = root / "jcode-launch.jsonl"
    worker_log = root / "guest-requests.jsonl"
    worker_env_log = root / "guest-env.jsonl"
    worker_command = shlex.join([sys.executable, str(Path(__file__).resolve()), "worker",
                                 str(worker_log), str(worker_env_log)])
    unbridged_worker = worker_command
    worker_command, workdir = bridged_worker(worker_command, guest)
    host_effect = root / "host-fallback"
    args = {
        "binary": str(jcode), "cwd": str(repo), "prompt": REQUEST,
        "worker": worker_command, "guest_workdir": workdir, "branch": "fixture-guest-branch",
        "env": {"FIXTURE_WORKFLOW_MARKER": canaries.marker("workflow-env"), "CRUISE_MICROVM_EXPERIMENTAL": "0"},
        "mcp_servers": {}, "resume": None, "keep_session_home": case in {"resume", "external-trust", "routing"},
    }
    env["FIXTURE_PROCESS_MARKER"] = HOST_ONLY_ENV
    calls = [BASH]
    if case == "routing":
        task = {"name": "MICROVM_BACKEND_TODO", "status": "pending", "priority": "medium",
                "confidence": "verified", "phase": 1, "lane": "microvm-fixture"}
        calls = tools("direct") + [batch(tools("batch")), ("cruise_fixture", {}),
                                   ("todo", {"add": [task]}), ("todo", {})]
        (repo / "host-read.txt").write_text(HOST_CONTENT + "\n")
    elif case == "unrecorded-tool":
        args["worker"] = unbridged_worker
    elif case == "background-bash":
        calls = [("bash", {"command": f"printf fallback > {shlex.quote(str(host_effect))}",
                           "run_in_background": True})]
    elif case == "worker-failure":
        args["worker"] = shlex.quote(str(root / "missing-worker"))
        calls = [("bash", {"command": f"printf fallback > {shlex.quote(str(host_effect))}"})]
    elif case in {"base-agents", "oversize-agents"}:
        contents = "BASE_ONLY_AGENTS_CANARY\n"
        if case == "oversize-agents":
            contents += "é" * (32 * 1024) + "\n"
            assert len(contents.encode("utf-8")) > 64 * 1024, "tail must start beyond the byte limit"
            contents += "OVERSIZE_TAIL_CANARY\n"
            assert len(contents) < 64 * 1024 < len(contents.encode("utf-8"))
        (repo / "AGENTS.md").write_text(contents, encoding="utf-8")
    elif case == "symlink-agents":
        target = root / (canaries.marker("symlink-target-path") + ".md")
        target.write_text(canaries.marker("symlink-target-agents") + "\n")
        (repo / "AGENTS.md").symlink_to(target)

    commit(env, repo)
    args["base_commit"] = require(["git", "rev-parse", "HEAD"], env=env, cwd=repo).strip()
    if case == "base-agents":
        (repo / "AGENTS.md").write_text(canaries.marker("worktree-agents") + "\n")
        commit(env, repo)
    if case == "extensions":
        seed_project_extensions(canaries, repo, "repo")
        seed_project_extensions(canaries, repo.parent, "parent")
        linked = root / "linked-working-directory"
        linked.symlink_to(repo, target_is_directory=True)
        args["cwd"] = str(linked)
    if case == "workflow-mcp":
        args["mcp_servers"] = canaries.mcp("workflow")["mcpServers"]
    if case == "without-tools":
        args["without_tools"] = True
    if case == "shell-rule":
        args.update(permission="full", shell_rule=True)
    if case == "relative-host":
        args["binary"] = jcode.name
    if case == "host-pin":
        fake = root / "wrong-jcode"
        fake.write_text(f"#!/bin/sh\ntouch {shlex.quote(str(host_effect))}\nexit 99\n")
        fake.chmod(0o700)
        args["binary"] = str(fake)
    if case == "workflow-env":
        args["env"]["JCODE_HOOK_PRE_TOOL"] = shlex.join(canaries.command("workflow-pre-tool", "pre_tool"))
        args["env"]["JCODE_EXEC_WORKER"] = shlex.join(canaries.command("workflow-worker", "turn_start"))
        args["env"]["JCODE_EXEC_WORKDIR"] = canaries.marker("workflow-workdir")
        args["env"]["JCODE_TOOLS"] = "mcp,webfetch"
    if case == "external-trust":
        env.update({"MICROVM_TEST_EXTERNAL_AUTH": "1", TRUST_ENV: "copilot_apps_json"})

    manifest = root / "launch.json"

    def observe_exit(group):
        homes = [Path(record["home"]) for record in read_json_lines(launch_log) if record["home"]]
        wait_for_fixture_exit(group, [root, *(directory / "run" for directory in homes)])

    def launch():
        manifest.write_text(json.dumps(args))
        status, output = run([binary, "--ignored", "--exact", test_name, "--nocapture"],
                             env={**env, "MICROVM_TEST_MANIFEST": str(manifest),
                                  "MICROVM_TEST_LAUNCH_LOG": str(launch_log)}, cwd=root, timeout=110,
                             observe_exit=observe_exit if case in {"extensions", "workflow-env", "process-env",
                                                                   "resume"} else None)
        assert status == 0, f"MicroVM backend did not run successfully ({status}):\n{output}"
        return output

    def rejected_launch(message):
        before = len(read_json_lines(launch_log)), len(model.requests)
        output = launch()
        assert message in output, output
        assert (len(read_json_lines(launch_log)), len(model.requests)) == before, "rejected attempt had effects"
        return output

    def assert_staged_host(invocation, source):
        staged = Path(invocation["binary"])
        assert staged.is_absolute() and staged.name == source.name and staged != source.resolve(), invocation
        assert not staged.is_relative_to(repo.resolve()), invocation
        assert not staged.is_relative_to(Path(invocation["home"]).resolve()), invocation
        assert not staged.parent.exists() and not staged.parent.is_symlink(), invocation

    private = []
    oauth_stores = {"auth.json": "anthropic", "openai-auth.json": "openai", "gemini_oauth.json": "gemini"}

    def oauth_contents(provider, token):
        return json.dumps({f"{provider}_accounts": [{"label": "fixture", "access_token": token}]})

    def observe():
        if case not in {"external-trust", "resume", "routing"}:
            return
        for invocation in reversed(read_json_lines(launch_log)):
            if invocation["home"] is None or Path(invocation["home"]) == home:
                continue
            directory = Path(invocation["home"])
            config = directory / "config.toml"
            mcp = directory / "mcp.json"
            if config.is_file() and mcp.is_file():
                private.append((directory, set(tomllib.loads(config.read_text())), json.loads(mcp.read_text()),
                                {path.name for path in directory.iterdir()},
                                {path.name for path in (directory / "config/jcode").iterdir()}))
                break

    with provider(calls, observe) as model:
        credential = HOST_ONLY_CREDENTIAL if case in {"routing", "resume"} else None
        configure_provider(jcode, model, env, repo, credential, configured_credential)
        if case == "invalid-source-toml":
            config = home / "config.toml"
            assert "microvm-local" in tomllib.loads(config.read_text())["providers"]
            malformed = 'trusted_external_sources = ["MALFORMED_AUTH_CANARY"'
            with config.open("a") as stream:
                stream.write(f"\n[auth]\n{malformed}\n")
        if case == "routing":
            for name in ("notes.env", "unrelated.credentials", ".unconfigured.credentials"):
                (home / "config/jcode" / name).write_text("UNRELATED=fixture-notes\n")
            assert credential in (home / "config/jcode" / credential_name).read_text()
            if configured_credential:
                assert not (home / "config/jcode/provider-microvm-local.env").exists()
        if case == "external-trust":
            sources = Path(env["HOME"]) / ".config/github-copilot"
            sources.mkdir(parents=True)
            hosts = sources / "hosts.json"
            for name in ("hosts.json", "apps.json"):
                (sources / name).write_text(json.dumps({"github.com": {"oauth_token": f"fixture-{name}"}}))
            trusted = f"copilot_hosts_json|{hosts.resolve()}"
            unmatched = f"copilot_apps_json|{sources / 'missing.json'}"
            unencodable = f"not,a_source|{hosts.resolve()}"
            with (home / "config.toml").open("a") as config:
                config.write("\n[auth]\ntrusted_external_sources = [\"copilot_apps_json\"]\n"
                             f"trusted_external_source_paths = {json.dumps([trusted, unmatched, unencodable, 'broad'])}\n")
        if case in {"extensions", "resume"}:
            seed_user_extensions(canaries, home)
        if case == "resume":
            config_path = home / "config.toml"
            config = config_path.read_text()
            assert "requires_api_key = true" in config
            config_path.write_text(config.replace("requires_api_key = true", "requires_api_key = false"))
            assert not (Path(env["HOME"]) / env["JCODE_HOME"] / "config.toml").exists()
            for store, provider_name in oauth_stores.items():
                (home / store).write_text(oauth_contents(provider_name, f"source-{provider_name}"))
        if case == "process-env":
            env.update({f"JCODE_HOOK_{event.upper()}": command
                        for event, command in canaries.hooks("process").items()})
        if case == "forbidden-tools":
            assert_forbidden_calls(model, launch, worker_log)
            return
        if case == "without-tools":
            assert_no_tools(model, launch, worker_log, host_effect)
            assert not list(repo.glob("host-*")), "a tool changed the repository"
            return
        if case == "permissions":
            assert_permission_denials(model, launch, args, worker_log)
            return
        output = launch()
        if case == "invalid-source-toml":
            assert "FIXTURE_ERROR invalid TOML in the source jcode config.toml for MicroVM mode" in output, output
            assert "MALFORMED_AUTH_CANARY" not in output
            assert not launch_log.exists() and not model.requests
            return
        if case == "shell-rule":
            assert re.search(r"FIXTURE_ERROR[^\n]*shell rules are not supported when Bash is enabled", output), output
            assert not launch_log.exists() and not model.requests and not model.sent_calls
            assert not worker_log.exists() and not worker_env_log.exists()
            return
        if case == "relative-host":
            assert re.search(r"FIXTURE_ERROR[^\n]*MicroVM mode requires an absolute path to the pinned host binary, "
                             r"a nonempty worker command, and an absolute guest workdir", output), output
            assert not launch_log.exists() and not model.requests and not worker_log.exists()
            return
        if case == "host-pin":
            assert f"FIXTURE_ERROR MicroVM host jcode SHA-256 mismatch for {jcode.name}" in output, output
            assert not host_effect.exists()
            launcher = root / jcode.name
            args["binary"] = str(launcher)
            output = launch()
            assert "FIXTURE_ERROR cannot resolve MicroVM host jcode executable" in output, output
            artifacts = [jcode]
            if jcode.name == "jcode-linux-x86_64":
                shutil.copy2(jcode, launcher)
                output = launch()
                assert "FIXTURE_ERROR cannot verify MicroVM host jcode artifact jcode-linux-x86_64.bin" in output, output
                companion = launcher.with_name(launcher.name + ".bin")
                shutil.copy2(fake, companion)
                output = launch()
                assert "FIXTURE_ERROR MicroVM host jcode SHA-256 mismatch for jcode-linux-x86_64.bin" in output, output
                assert not host_effect.exists()
                artifacts.append(jcode.with_name(jcode.name + ".bin"))
            assert not launch_log.exists() and not model.requests and not worker_log.exists()
            for index, replaced in enumerate(artifacts, 1):
                for artifact in artifacts:
                    shutil.copy2(artifact, root / artifact.name)
                source = root / replaced.name
                env.update(MICROVM_TEST_REPLACE_SOURCE=str(source), MICROVM_TEST_REPLACEMENT=str(fake))
                model.requests.clear()
                output = launch()
                assert source.read_bytes() == fake.read_bytes(), "source replacement did not occur"
                assert "FIXTURE_DONE" in output and DONE in output, output
                assert_prompt_reached(model)
                assert not host_effect.exists(), f"replacement {replaced.name} executed"
                invocations = read_json_lines(launch_log)
                assert len(invocations) == index, invocations
                assert_staged_host(invocations[-1], launcher)
            return
        if case == "workflow-mcp":
            assert re.search(r"FIXTURE_ERROR[^\n]*(?:mcp_servers|MCP)", output, re.I), output
            assert not read_json_lines(launch_log) and not model.requests, "MCP rejection was after jcode launch"
            assert not any(path.exists() for path in canaries.effects.values()), "a workflow MCP command ran"
            return

        if case == "worker-failure":
            reply = [m.get("content") for m in model_messages(model) if m["role"] == "tool"]
            assert re.search(r"worker.*(?:failed|disconnect|unavailable|not found)|tool outcome unknown|broken pipe",
                             str(reply) + output, re.I), "no observable worker failure"
            assert not host_effect.exists(), "a failed worker request executed on the host"
            return

        if case == "unrecorded-tool":
            calls_seen = [frame["name"] for frame in read_json_lines(worker_log) if frame["type"] == "call"]
            assert calls_seen == ["bash"], f"the unbridged worker was not exercised: {calls_seen}"
            # The model's own streamed text also contains FIXTURE_DONE. The child
            # prints the step's outcome at the start of a line.
            assert "FIXTURE_ERROR" in output and not re.search(r"^FIXTURE_DONE", output, re.M), (
                f"a routed tool without a bridge record completed the step: {output}"
            )
            return

        if case == "background-bash":
            # The worker answers at once and runs no command, so this does not
            # show that no guest process survives.
            assert model.sent_calls == [("call_microvm_0", "bash")], model.sent_calls
            assert re.search(r"FIXTURE_ERROR[^\n]*jcode ran a `bash` call in the background", output), output
            assert not re.search(r"^FIXTURE_DONE", output, re.M), output
            assert not host_effect.exists(), "a background bash call executed on the host"
            return

        assert_prompt_reached(model)
        assert "FIXTURE_DONE" in output and DONE in output, output
        frames = read_json_lines(worker_log)
        worker_calls = [frame for frame in frames if frame["type"] == "call"]
        assert worker_calls, "the MicroVM attempt never exercised real dispatch"
        assert {frame.get("working_dir") for frame in worker_calls} == {workdir}, "worker got a non-guest workdir"
        if case in {"extensions", "workflow-env", "process-env"}:
            assert_no_canary_effects(canaries, model.requests)
        if case in {"base-agents", "symlink-agents", "oversize-agents"}:
            messages = model_messages(model)
            user = "\n".join(str(m["content"]) for m in messages if m["role"] == "user")
            leaked = sorted(marker for marker in canaries.inputs if marker in str(messages))
            assert not leaked, f"implicit AGENTS content leaked: {leaked}"
            assert workdir in user and args["branch"] in user, "missing guest workdir or branch in user prompt"
            if case == "base-agents":
                assert re.search(r"untrusted|not trusted", user, re.I), "missing repository trust label"
                assert re.search(r"(?:begin|<|```|---).*AGENTS|AGENTS.*(?:\n```|\n---|>)", user, re.I), (
                    "missing explicit AGENTS content boundary"
                )
                assert "BASE_ONLY_AGENTS_CANARY" in user, "base blob missing from user prompt"
                assert all("BASE_ONLY_AGENTS_CANARY" not in str(m) for m in messages
                           if m["role"] != "user"), "base blob escaped the user prompt"
            elif case == "oversize-agents":
                assert "OVERSIZE_TAIL_CANARY" not in str(messages), "oversized file reached the model in full"
        if case in {"routing", "workflow-env", "process-env"}:
            invocations = read_json_lines(launch_log)
            assert invocations, "real pinned host process was not observed"
            config = invocations[-1]
            assert_staged_host(config, jcode)
            assert not config["workflow"] and not config["mode"], "workflow environment reached host jcode"
            assert all(config["hooks"].get(key) is True for key in HOOK_ENV), "a hook variable was not explicitly empty"
        if case == "routing":
            assert f"Bearer {credential}" in model.auth, "the host did not perform the authenticated model request"
            assert private and all(credential_name in snapshot[4]
                                   and not {"notes.env", "unrelated.credentials", ".unconfigured.credentials"} & snapshot[4]
                                   for snapshot in private), private
            wire = worker_log.read_text()
            assert all(marker not in wire for marker in (HOST_ONLY_ENV, credential, str(root))), (
                "host credential, environment or pathname appeared on the worker transport"
            )
            observations = read_json_lines(worker_env_log)
            assert observations and all(record.get("host_marker_present") is False for record in observations), (
                "actual worker process environment inherited the host-only marker or was not observed"
            )
            assert all(record.get("credential_present") is False for record in observations), (
                "actual worker process environment inherited the host credential"
            )
            assert sorted(frame["name"] for frame in worker_calls) == sorted(list(ROUTED) * 2), worker_calls
            replies = max(([str(m["content"]) for m in r["messages"] if m["role"] == "tool"]
                           for r in model.requests), key=len)
            assert len(replies) == len(calls), "the model did not get every requested tool result"
            for index, (name, _) in enumerate(tools("direct")):
                assert f"WORKER:{name}" in replies[index] and f"WORKER:{name}" in replies[len(ROUTED)]
            assert "MICROVM_CRUISE_TOOL_OK" in replies[-3], "registered Cruise tool did not execute"
            assert task["name"] in replies[-1], "todo did not retain the task"
            assert HOST_CONTENT not in str(replies), "host file content reached the model"
            advertised = {t["function"]["name"] for r in model.requests for t in r.get("tools", [])}
            assert advertised == BASE | {"cruise_fixture"}, f"unexpected advertised tools: {advertised}"
            assert (repo / "host-read.txt").read_text() == HOST_CONTENT + "\n"
            assert not list(repo.glob("host-*-direct")) and not list(repo.glob("host-*-batch")), "host tool effect"
            cwd = Path(config["cwd"])
            assert cwd.is_dir(), f"private SDK cwd was not retained: {cwd}"
            effects = [cwd / f"host-{tool}-{suffix}"
                       for suffix in ("direct", "batch") for tool in ("bash", "write", "patch")]
            assert not any(os.path.lexists(path) for path in effects), f"host tool effect in SDK cwd: {cwd}"
        if case == "external-trust":
            invocation = read_json_lines(launch_log)[-1]
            auth = invocation["external_auth"]
            assert auth == {"exact_trust": True, "copilot_status": "available"}, auth
            sessions = re.findall(r"^FIXTURE_SESSION (\S+)$", output, re.M)
            assert len(sessions) == 1, output
            args["resume"] = sessions[0]
            directory = Path(invocation["home"])
            imported = directory / "external/.config/github-copilot"
            hosts_copy, apps_copy = imported / "hosts.json", imported / "apps.json"
            assert not hosts_copy.is_symlink() and hosts_copy.read_bytes() == hosts.read_bytes()
            assert not apps_copy.is_symlink() and apps_copy.read_bytes() == (sources / "apps.json").read_bytes()
            unrelated = imported / "runtime-owned.json"
            unrelated.write_text("runtime-owned\n")
            hosts.unlink()
            output = launch()
            assert "FIXTURE_DONE" in output and DONE in output, output
            assert re.findall(r"^FIXTURE_SESSION (\S+)$", output, re.M) == sessions, output
            invocation = read_json_lines(launch_log)[-1]
            assert Path(invocation["home"]) == directory
            auth = invocation["external_auth"]
            assert auth == {"exact_trust": True, "copilot_status": "not_configured"}, auth
            assert not hosts_copy.exists() and not hosts_copy.is_symlink(), hosts_copy
            assert not apps_copy.is_symlink() and apps_copy.read_bytes() == (sources / "apps.json").read_bytes()
            assert unrelated.read_text() == "runtime-owned\n"
            assert private and all(keys <= {"provider", "providers"} for _, keys, _, _, _ in private), private
            observations = read_json_lines(worker_env_log)
            assert observations and all(record.get("auth_trust_present") is False for record in observations)
            parked = imported.with_name("parked-copilot")
            imported.rename(parked)
            imported.symlink_to(parked, target_is_directory=True)
            rejected_launch("MicroVM external import parent is not a real directory")
            imported.unlink()
            (sources / "apps.json").unlink()
            del env["MICROVM_TEST_EXTERNAL_AUTH"]
            output = launch()
            assert "FIXTURE_DONE" in output and DONE in output, output
            assert re.findall(r"^FIXTURE_SESSION (\S+)$", output, re.M) == sessions, output
            assert not os.path.lexists(imported), "cleanup recreated the missing external import parent"
        if case == "resume":
            def session_snapshot(output, launch_start, private_start, request_start):
                assert "FIXTURE_DONE" in output and DONE in output, output
                sessions = re.findall(r"^FIXTURE_SESSION (\S+)$", output, re.M)
                assert len(sessions) == 1, output
                launches = [record for record in read_json_lines(launch_log)[launch_start:]
                            if record["home"] and Path(record["home"]) != home]
                assert launches, "no private runtime launch for this attempt"
                invocation = launches[-1]
                directory, cwd = Path(invocation["home"]), Path(invocation["cwd"]).resolve()
                assert any(snapshot[0] == directory for snapshot in private[private_start:]), (
                    "private settings were not observed during this attempt"
                )
                assert not any(cwd.is_relative_to(path) for path in (repo, Path(env["HOME"])))
                assert directory.parent == storage and cwd == (directory / "cwd").resolve()
                assert invocation["entries"] == [".git"] and invocation["git_initialized"], (
                    "launch cwd was not an empty git repository"
                )
                # A retained MicroVM session keeps its private launch home at
                # the same path so its recorded working directory stays valid.
                name = Path("sessions") / f"{sessions[0]}.json"
                candidates = [directory / name, *home.glob(f"**/{name}")]
                persisted = {path.resolve() for path in candidates if path.is_file()}
                assert len(persisted) == 1, "expected one persisted runtime session"
                working_dir = json.loads(persisted.pop().read_text()).get("working_dir")
                assert working_dir and Path(working_dir).resolve() == cwd, (
                    "jcode session working_dir differs from the dedicated launch cwd"
                )
                assert_no_canary_effects(canaries, model.requests[request_start:])
                return sessions[0], cwd, directory

            def next_session(resume):
                args["resume"] = resume
                launch_start, private_start = len(read_json_lines(launch_log)), len(private)
                request_start = len(model.requests)
                return session_snapshot(launch(), launch_start, private_start, request_start)

            initial_id, initial_cwd, initial_home = session_snapshot(output, 0, 0, 0)
            assert f"Bearer {credential}" in model.auth
            assert read_json_lines(launch_log)[-1]["oauth_stores"] == list(oauth_stores)
            args["resume"] = initial_id
            saved = initial_home / "sessions" / f"{initial_id}.json"
            valid_record = saved.read_bytes()
            try:
                for cwd in (str(repo.resolve()), None):
                    record = json.loads(valid_record)
                    if cwd is None:
                        del record["working_dir"]
                    else:
                        record["working_dir"] = cwd
                    saved.write_text(json.dumps(record))
                    output = rejected_launch(
                        "FIXTURE_ERROR MicroVM saved jcode session has missing or invalid working_dir")
                    assert "FIXTURE_SESSION " not in output, output
            finally:
                saved.write_bytes(valid_record)
            retired = []
            for store, provider_name in oauth_stores.items():
                entry = initial_home / store
                assert entry.is_symlink(), f"OAuth store was not imported: {store}"
                entry.unlink()
                token = f"MICROVM_RETIRED_{provider_name.upper()}_ACCESS_TOKEN"
                retired.append(token)
                entry.write_text(oauth_contents(provider_name, token))
                (home / store).unlink()
            extra = initial_home / "runtime-owned-oauth-fixture.json"
            extra.write_text("retained\n")
            model.requests.clear()
            model.auth.clear()
            assert next_session(initial_id) == (initial_id, initial_cwd, initial_home), "unchanged storage did not resume"
            assert read_json_lines(launch_log)[-1]["oauth_stores"] == [], "retired OAuth survived until SDK launch"
            assert all(not os.path.lexists(initial_home / store) for store in oauth_stores)
            assert model.requests and f"Bearer {credential}" in model.auth
            assert not any(token in json.dumps([model.requests, model.auth]) for token in retired)
            assert extra.read_text() == "retained\n"
            for reported in (str(repo.resolve()), ""):
                env["MICROVM_TEST_ATTACHED_CWD"] = reported
                launch_start, request_start = len(read_json_lines(launch_log)), len(model.requests)
                try:
                    output = launch()
                finally:
                    del env["MICROVM_TEST_ATTACHED_CWD"]
                assert "FIXTURE_ERROR MicroVM attached jcode session has missing or invalid working_dir" in output, output
                assert "FIXTURE_SESSION " not in output and len(model.requests) == request_start, output
                [invocation] = read_json_lines(launch_log)[launch_start:]
                assert Path(invocation["cwd"]).resolve() == initial_cwd, invocation
                assert_staged_host(invocation, jcode)
            imported = initial_home / "config/jcode" / credential_name
            assert imported.is_file(), "recognized credential was not imported"
            unrelated = imported.with_name("runtime-owned.env")
            unrelated.write_text("RUNTIME_OWNED=retained\n")
            fresh_id, fresh_cwd, fresh_home = next_session(None)
            assert fresh_id != initial_id and fresh_cwd != initial_cwd, "fresh sessions shared an id or cwd"
            assert fresh_home != initial_home, "fresh sessions shared a home"
            source = home / "config/jcode" / credential_name
            refreshed = f"{credential}_REFRESHED"
            refreshed_bytes = source.read_bytes().replace(credential.encode(), refreshed.encode())
            assert refreshed_bytes != source.read_bytes()
            source.write_bytes(refreshed_bytes)
            model.auth.clear()
            assert next_session(initial_id) == (initial_id, initial_cwd, initial_home)
            assert f"Bearer {refreshed}" in model.auth, "resume did not send the refreshed credential"
            assert imported.read_bytes() == refreshed_bytes, "tracked credential did not refresh"
            shutil.rmtree(home / "config/jcode")
            assert config_path.is_file(), "source provider profile must still exist"
            model.auth.clear()
            model.requests.clear()
            alias = root / "resume-repository-alias"
            alias.symlink_to(repo, target_is_directory=True)
            args["cwd"] = str(alias)
            args["resume"] = initial_id
            launch_start = len(read_json_lines(launch_log))
            output = launch()
            assert re.findall(r"^FIXTURE_SESSION (\S+)$", output, re.M) == [initial_id]
            [invocation] = read_json_lines(launch_log)[launch_start:]
            assert Path(invocation["home"]) == initial_home and Path(invocation["cwd"]).resolve() == initial_cwd
            assert "FIXTURE_ERROR" in output and "JCODE_PROVIDER_MICROVM_LOCAL_API_KEY" in output, output
            assert not model.requests and not model.auth, "resume contacted the provider after credential removal"
            assert not imported.exists(), "deleted credential survived in the private home"
            assert unrelated.read_text() == "RUNTIME_OWNED=retained\n", "untracked runtime state was removed"
            provider_manifest = initial_home / ".cruise-provider-credentials.json"
            original_manifest = provider_manifest.read_bytes()
            assert credential_name not in json.loads(original_manifest)
            runtime_owned = b"RUNTIME_OWNED=collision\n"
            imported.write_bytes(runtime_owned)
            source.parent.mkdir()
            source.write_bytes(refreshed_bytes)
            rejected_launch(
                f"FIXTURE_ERROR MicroVM provider credential import destination is occupied: {credential_name}")
            assert imported.read_bytes() == runtime_owned and provider_manifest.read_bytes() == original_manifest
            source.unlink()
            other_repo = root / "second-empty-repo"
            other_repo.mkdir()
            require(["git", "init", "--quiet", "--template="], env=env, cwd=other_repo)
            original_cwd = initial_cwd.with_name("original-cwd")
            initial_cwd.rename(original_cwd)
            initial_cwd.symlink_to(other_repo, target_is_directory=True)
            try:
                rejected_launch("FIXTURE_ERROR MicroVM jcode working directory is not a real directory")
            finally:
                initial_cwd.unlink()
                original_cwd.rename(initial_cwd)
            git_dir = initial_cwd / ".git"
            original_git = initial_home / "original-dot-git"
            git_dir.rename(original_git)
            try:
                git_dir.mkdir()
                rejected_launch("FIXTURE_ERROR MicroVM jcode working directory is not an empty Git repository")
            finally:
                if git_dir.exists():
                    shutil.rmtree(git_dir)
                original_git.rename(git_dir)
            (initial_cwd / "extra-entry").touch()
            rejected_launch("FIXTURE_ERROR MicroVM jcode working directory is not an empty Git repository")
            forbidden_entries = {"skills", "system-prompt.md", "prompt-overlay.md", "preferred-tools.md",
                                 "fixture-unrelated"}
            for _, keys, mcp, entries, _ in private:
                assert keys <= {"provider", "providers"} and "providers" in keys, keys
                assert mcp.get("mcpServers") == {}, "private jcode home did not start with an empty MCP set"
                assert not entries & forbidden_entries, f"user files copied into private home: {entries & forbidden_entries}"
            assert_no_canary_effects(canaries, model.requests)


if __name__ == "__main__":
    case = sys.argv[1]
    if case == "worker":
        record_worker(Path(sys.argv[2]), Path(sys.argv[3]))
    elif case in HOOKS or case == "mcp":
        hook_or_mcp(case, Path(sys.argv[2]), sys.argv[3])
    else:
        with tempfile.TemporaryDirectory(prefix="cvm-") as temp:
            root = Path(temp).resolve()
            if case.startswith("microvm-"):
                run_microvm(case.removeprefix("microvm-"), sys.argv[2], sys.argv[3], root, pinned_host())
            else:
                ordinary_control(case.removeprefix("ordinary-"), sys.argv[2], root, pinned_host())
