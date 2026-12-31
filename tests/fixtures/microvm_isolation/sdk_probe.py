"""Observe the pinned host jcode's exec-worker seam via the real Rust SDK.

The recording peer never executes tool input. This is not a VM, a production
Cruise workflow, or an assertion that the SDK process itself is isolated.
"""

import json
import os
import re
import shlex
import sys
import tempfile
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from probe import (
    BASE,
    DENIAL,
    DONE,
    FORBIDDEN,
    HOST_CONTENT,
    MODEL,
    ROUTED,
    WORKDIR,
    batch,
    configure_provider,
    pinned_host,
    provider,
    record_worker,
    run,
    setup,
    tools,
)

PROMPT = "MICROVM_SDK_FIXTURE_REQUEST"
CUSTOM = ("sdk_fixture_registered", {"marker": "sdk-fixture"})
CUSTOM_OUTPUT = "SDK_FIXTURE_REGISTERED_OK"
TODO_MARKER = "SDK_FIXTURE_TODO_MARKER"
WORKER_FAILURE = re.compile(
    r"worker.*(?:failed|disconnect|unavailable|not found|no such file|closed)|"
    r"tool outcome unknown|broken pipe",
    re.IGNORECASE,
)


def cases():
    forbidden_calls = [(name, {}) for name in FORBIDDEN]
    return {
        "routing": tools("direct") + [batch(tools("batch"))],
        "unavailable": [tools("unavailable")[0]],
        "unavailable-batch": [batch(tools("unavailable-batch"))],
        "deny-direct": [tools("deny-direct")[2]],
        "deny-batch": [batch([tools("deny-batch")[2], tools("deny-batch")[0]])],
        "excluded-batch": [batch(forbidden_calls)],
        **{f"excluded-direct/{name}": [(name, {})] for name in FORBIDDEN},
        "runtime-tools": [
            (
                "todo",
                {
                    "add": [
                        {
                            "name": TODO_MARKER,
                            "status": "pending",
                            "priority": "medium",
                            "confidence": "verified",
                            "phase": 1,
                            "lane": "sdk-fixture",
                        }
                    ]
                },
            ),
            ("todo", {}),
            CUSTOM,
        ],
    }


def check_routing(worker_calls, results):
    direct, bundled = tools("direct"), dict(tools("batch"))
    assert len(results) == len(direct) + 1, (
        f"missing model-visible results: {results!r}"
    )
    for (name, _), result in zip(direct, results[:-1], strict=True):
        assert f"WORKER:{name}" in result, (name, result)
        assert f"WORKER:{name}" in results[-1], (name, results[-1])
    assert Counter(f["name"] for f in worker_calls) == Counter(list(ROUTED) * 2), (
        worker_calls
    )
    # The direct turns are sequential; batch children may arrive in any order.
    for call, (name, args) in zip(worker_calls[: len(direct)], direct, strict=True):
        assert_call(call, name, args)
    for call in worker_calls[len(direct) :]:
        assert_call(call, call["name"], bundled[call["name"]])


def assert_call(call, name, args):
    assert call["name"] == name, call
    assert call["working_dir"] == WORKDIR, call
    # Assert all supplied inputs but permit upstream to inject additional keys.
    assert all(call["input"].get(key) == value for key, value in args.items()), call


def exercise(case, calls, harness, binary):
    with tempfile.TemporaryDirectory(prefix="sdk-probe-", dir="/tmp") as directory:
        root = Path(directory).resolve()
        env, repo = setup(root, binary)
        env = {key: val for key, val in env.items() if not key.startswith("CRUISE_")}
        (repo / "host-read.txt").write_text(HOST_CONTENT + "\n")

        log = root / "worker.jsonl"
        launch_attempt = root / "worker-launch-attempted"
        command = shlex.join(
            [sys.executable, "-B", str(Path(__file__).resolve()), "worker", str(log)]
        )
        if case.startswith("unavailable"):
            command = (
                f"printf attempted > {shlex.quote(str(launch_attempt))} && "
                f"exec {shlex.quote(str(root / 'missing-worker-executable'))}"
            )
        options = root / "options.json"
        options.write_text(
            json.dumps(
                {
                    "binary": str(binary),
                    "home": env["JCODE_HOME"],
                    "workspace": str(repo),
                    "model": f"microvm-local/{MODEL}",
                    "worker": command,
                    "workdir": WORKDIR,
                    "register_tool": case == "runtime-tools",
                    "disable_write": case.startswith("deny-"),
                }
            )
        )
        # Scope the probe to the intended built-ins, and apply an SDK-level
        # denylist to write even though this baseline tool set includes it.
        env["JCODE_TOOLS"] = ",".join(
            sorted(BASE | ({CUSTOM[0]} if case == "runtime-tools" else set()))
        )
        with provider(calls) as model:
            configure_provider(binary, model, env, repo)
            status, output = run(
                [
                    harness,
                    "--ignored",
                    "--exact",
                    "pinned_host_sdk_worker",
                    "--nocapture",
                ],
                env={**env, "MICROVM_SDK_CHILD_OPTIONS": str(options)},
                cwd=repo,
                timeout=65,
            )

        wire = log.read_bytes() if log.exists() else b""
        worker_calls = [
            frame
            for line in wire.splitlines()
            if (frame := json.loads(line))["type"] == "call"
        ]
        requests = model.requests
        results = max(
            (
                [str(m["content"]) for m in r["messages"] if m["role"] == "tool"]
                for r in requests
            ),
            key=len,
            default=[],
        )
        advertised = {
            t["function"]["name"]
            for request in requests
            for t in request.get("tools", [])
        }
        print(
            f"SDK {case}: status={status} requests={len(requests)} advertised={sorted(advertised)} "
            f"worker_calls={[(f['name'], f.get('working_dir')) for f in worker_calls]}\n{output}",
            flush=True,
        )
        assert requests and any(
            PROMPT in str(m["content"]) for m in requests[0]["messages"]
        ), "the SDK child did not reach the loopback provider with the fixture turn"
        assert status == 0, output
        expected = BASE - ({"write"} if case.startswith("deny-") else set())
        if case == "runtime-tools":
            expected |= {CUSTOM[0]}
        assert advertised == expected, (case, advertised, expected)
        assert str(root).encode() not in wire, "worker received a private host path"
        assert not [p for p in root.rglob("host-*") if p != repo / "host-read.txt"], (
            "unexpected host side effect"
        )
        assert (repo / "host-read.txt").read_text() == HOST_CONTENT + "\n", (
            "host edit occurred"
        )
        assert all(HOST_CONTENT not in r for r in results), (
            "model received host file content"
        )

        # Only use SDK stop events or model-visible tool results as evidence.
        # An unrelated pipe error in bridge stderr must not pass this check.
        stop_events = [
            line
            for line in output.splitlines()
            if line.startswith("SDK_TURN_STOPPED Failure ")
        ]
        diagnostics = "\n".join(results + stop_events)
        if case.startswith("unavailable"):
            assert launch_attempt.read_text() == "attempted", (
                "missing worker command was never attempted"
            )
            assert not worker_calls
            assert WORKER_FAILURE.search(diagnostics), (case, results, output)
        elif case.startswith("deny-"):
            assert "write" in diagnostics and DENIAL.search(diagnostics), (
                case,
                results,
                output,
            )
            if case == "deny-direct":
                assert not worker_calls, worker_calls
            else:
                assert len(worker_calls) == 1, worker_calls
                assert_call(worker_calls[0], *tools("deny-batch")[0])
                assert "WORKER:bash" in results[-1] and "write" in results[-1], results
        elif case.startswith("excluded-"):
            assert not worker_calls, worker_calls
            if case == "excluded-batch":
                assert len(results) == 1, results
                # Match each batch child's own result, not a generic denial for
                # a different child or an early failure of the whole turn.
                children = re.split(r"--- \[\d+\] ([^\n]+) ---\n", results[0])[1:]
                assert set(children[::2]) == set(FORBIDDEN), results
                assert all(DENIAL.search(result) for result in children[1::2]), results
            else:
                name = calls[0][0]
                assert name in diagnostics and DENIAL.search(diagnostics), (
                    case,
                    results,
                    output,
                )
        else:
            assert f"SDK_TURN_DONE {DONE}" in output, output
            if case == "routing":
                check_routing(worker_calls, results)
            else:
                assert not worker_calls, worker_calls
                assert (
                    len(results) == 3
                    and TODO_MARKER in results[1]
                    and CUSTOM_OUTPUT in results[2]
                ), results


def main():
    harness = str(Path(sys.argv[1]).resolve(strict=True))
    binary = pinned_host("unexpected host artifact: {name}")
    with ThreadPoolExecutor(max_workers=6) as executor:
        pending = {
            name: executor.submit(exercise, name, calls, harness, binary)
            for name, calls in cases().items()
        }
        errors = []
        for name, future in pending.items():
            try:
                future.result()
            except (AssertionError, OSError, ValueError, KeyError) as error:
                errors.append(f"{name}: {error}")
        assert not errors, "\n".join(errors)


if __name__ == "__main__":
    if sys.argv[1] == "worker":
        record_worker(Path(sys.argv[2]))
    else:
        main()
