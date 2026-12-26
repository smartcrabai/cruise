"""Validate host-side observations from the worker quiescence gate."""

import json
import sys


def validate(lines):
    matches = []
    canaries = []
    for line in lines:
        if line.startswith("CANARY "):
            canaries.append(line.strip())
            continue
        prefix, parent, child, payload = line.rstrip("\n").split(" ", 3)
        frame = json.loads(payload)
        if prefix != "FRAME" or not isinstance(frame, dict) or not isinstance(frame.get("type"), str):
            raise ValueError("malformed worker frame")
        if frame["type"] == "result" and type(frame.get("id")) is int and frame["id"] == 1:
            matches.append((parent, child, frame))
    if len(matches) != 1 or canaries not in (["CANARY late"], ["CANARY absent"]):
        raise ValueError("missing or ambiguous Bash result or late-canary observation")
    parent, child, result = matches[0]
    metadata = result.get("metadata")
    promoted = (isinstance(metadata, dict) and metadata.get("timeout_promoted") is True
                and metadata.get("foreground_timeout_ms") == 500)
    stopped = any(isinstance(result.get(field), str) and "Command timed out after 500ms" in result[field]
                  for field in ("output", "error"))
    if not (promoted or stopped):
        raise ValueError("matching Bash result did not report the submitted 500 ms timeout")
    if any(state not in ("alive", "exited") for state in (parent, child)):
        raise ValueError("missing or malformed test process IDs at Bash result")
    failures = [f"Bash {role} still alive at the timeout result"
                for role, state in (("shell", parent), ("child", child)) if state == "alive"]
    if canaries == ["CANARY late"]:
        failures.append("Bash wrote its late canary after a 500 ms timeout")
    return failures


if __name__ == "__main__":
    lines = sys.stdin.readlines()
    sys.stdout.writelines(lines)
    sys.stdout.flush()
    try:
        failures = validate(lines)
    except ValueError as error:
        print(f"BLOCKED: invalid worker quiescence observation: {error}", file=sys.stderr)
        sys.exit(2)
    if failures:
        print("FAIL [worker_quiescence_unverified]: " + "; ".join(failures), file=sys.stderr)
        sys.exit(1)
    print("PASS: Bash reported a timeout with no surviving test processes or late canary")
