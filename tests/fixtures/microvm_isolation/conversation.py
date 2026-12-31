"""A step's host conversation, offered to MicroVM mode through the pinned jcode.

A real host attempt saves a conversation. MicroVM attempts must then neither
start jcode or the worker nor change the saved home, and the host must still be
able to continue the conversation afterwards.
"""

import json
import os
from pathlib import Path
import re
import shlex
import sys
import tempfile

from probe import (BASH, DONE, REQUEST, WORKDIR, assert_prompt_reached, commit, configure_provider,
                   microvm_storage, pinned_host, provider, read_json_lines, require, run, setup)

CONTINUATION = "Continue the task from where you left off."


def snapshot(directory):
    return {
        str(path.relative_to(directory)): os.readlink(path) if path.is_symlink()
        else path.read_bytes() if path.is_file() else None
        for path in sorted(directory.rglob("*"))
    }


def exercise(binary, test_name, root, jcode, env, repo):
    session_dir = root / "cruise-session"
    session_dir.mkdir()
    record_file = session_dir / "jcode-conversations.json"
    launch_log, worker_log, manifest = (root / name for name in ("launches", "worker", "manifest"))
    commit(env, repo)
    worker = shlex.join([sys.executable, str(Path(__file__).with_name("probe.py")), "worker",
                         str(worker_log), str(root / "worker-env")])
    base = {"binary": str(jcode), "cwd": str(repo), "prompt": REQUEST, "worker": worker,
            "guest_workdir": WORKDIR,
            "base_commit": require(["git", "rev-parse", "HEAD"], env=env, cwd=repo).strip()}

    def attempt(microvm, session_dir=None, resume=None):
        manifest.write_text(json.dumps({**base, "microvm": microvm, "resume": resume,
                                        "session_dir": session_dir and str(session_dir)}))
        status, output = run([binary, "--ignored", "--exact", test_name, "--nocapture"], cwd=root, timeout=110,
                             env={**env, "MICROVM_TEST_MANIFEST": str(manifest),
                                  "MICROVM_TEST_LAUNCH_LOG": str(launch_log)})
        assert status == 0, output
        return output

    def record():
        saved = json.loads(record_file.read_text())["implement"]
        return {key: saved[key] for key in ("session_id", "source_home", "prompt", "used_effects")}

    with provider([BASH]) as model:
        configure_provider(jcode, model, env, repo)
        output = attempt(microvm=False, session_dir=session_dir)
        assert "FIXTURE_DONE" in output and DONE in output, output
        assert_prompt_reached(model)
        [host_session] = re.findall(r"^FIXTURE_SESSION (\S+)$", output, re.M)
        saved = record()
        assert saved["session_id"] == host_session and saved["used_effects"], saved
        homes = Path(env["JCODE_HOME"]) / ".cruise-sdk-sessions"
        before = snapshot(homes)
        assert any(name.endswith(f"sessions/{host_session}.json") for name in before), sorted(before)

        # As the step's pending conversation, then as a plain resume.
        for offered, reason in (({"session_dir": session_dir}, r"conversation"),
                                ({"resume": host_session}, r"no saved MicroVM jcode session")):
            requests = len(model.requests)
            output = attempt(microvm=True, **offered)
            assert re.search(rf"^FIXTURE_ERROR .*{reason}", output, re.M | re.I), output
            assert "FIXTURE_SESSION" not in output and "FIXTURE_DONE" not in output, output
            assert not read_json_lines(launch_log), f"MicroVM mode started jcode for {offered}"
            assert not worker_log.exists(), f"MicroVM mode started the worker for {offered}"
            assert len(model.requests) == requests, f"MicroVM mode sent a model request for {offered}"
            assert snapshot(homes) == before, f"MicroVM mode changed the host homes for {offered}"
            assert record() == saved, f"MicroVM mode changed the saved conversation for {offered}"

        # Not a broken fixture: the host can continue that same conversation.
        requests = len(model.requests)
        output = attempt(microvm=False, session_dir=session_dir)
        assert "FIXTURE_DONE" in output, output
        assert re.findall(r"^FIXTURE_SESSION (\S+)$", output, re.M) == [host_session], output
        continued = [str(request["messages"]) for request in model.requests[requests:]]
        assert any(REQUEST in messages and CONTINUATION in messages for messages in continued), continued


def main():
    binary, test_name = sys.argv[1:]
    jcode = pinned_host()
    with tempfile.TemporaryDirectory(prefix="cvm-") as temp:
        root = Path(temp).resolve()
        env, repo = setup(root, jcode)
        with microvm_storage(Path(env["JCODE_HOME"])):
            exercise(binary, test_name, root, jcode, env, repo)


if __name__ == "__main__":
    main()
