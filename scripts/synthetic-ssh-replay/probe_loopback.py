"""Read one endpoint of the isolated SSH lab and emit a single JSON receipt."""

import argparse
import hashlib
import json
import os
import re
import subprocess
from pathlib import Path

# The authenticated command emits a header before any transcript bytes. A
# successful enumeration of the fixture directory is required to return 3.
REMOTE = """
set -eu
cd /home/dev/work
[ "$(pwd -P)" = /home/dev/work ]
dir=/home/dev/.claude/projects/work
cd "$dir"
[ "$(pwd -P)" = "$dir" ]
sentinel=$(sha256sum </home/dev/sentinel.txt)
git_config=$(sha256sum </home/dev/work/.git/config)
entry=$(find . -mindepth 1 -maxdepth 1 -name active.jsonl -print)
printf 'READY\\n%s\\n%s\\n' "${sentinel%% *}" "${git_config%% *}"
if [ -z "$entry" ]; then
    exit 3
fi
[ "$entry" = ./active.jsonl ] && [ -f "$entry" ] && [ ! -L "$entry" ] || exit 4
cat "$entry"
"""


def probe(lab, endpoint):
    if (lab["user"], lab["home"], lab["cwd"]) != ("dev", "/home/dev", "/home/dev/work"):
        raise ValueError("unexpected fixture account or layout")
    fixtures = lab["endpoints"][endpoint]
    port = fixtures["port"]
    if type(port) is not int or not 1024 <= port <= 65535:
        raise ValueError("expected an unprivileged loopback port")
    expected = {
        label: fixtures["files"][label]["sha256"]
        for label in ("sentinel", "git_config", "transcript")
    }
    if not all(re.fullmatch(r"[0-9a-f]{64}", value) for value in expected.values()):
        raise ValueError("invalid fixture checksum")
    result = subprocess.run(
        [
            "ssh",
            "-F",
            "/dev/null",
            "-T",
            "-n",
            "-p",
            str(port),
            "-i",
            lab["client_key"],
            "-o",
            "BatchMode=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "IdentityAgent=none",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            f"UserKnownHostsFile={lab['known_hosts']}",
            "-o",
            "GlobalKnownHostsFile=/dev/null",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            "-o",
            "ConnectTimeout=5",
            "dev@127.0.0.1",
            REMOTE,
        ],
        env={**os.environ, "LC_ALL": "C"},
        capture_output=True,
        timeout=15,
        check=False,
    )
    if (
        result.returncode == 255
        and not result.stdout
        and re.fullmatch(
            rb"ssh: connect to host 127\.0\.0\.1 port \d+: Connection refused\r?\n",
            result.stderr,
        )
    ):
        return {"rc": 255, "verdict": "unreachable"}
    header = f"READY\n{expected['sentinel']}\n{expected['git_config']}\n".encode()
    if not result.stdout.startswith(header):
        raise RuntimeError(
            f"fixture checks did not complete (ssh rc={result.returncode})"
        )
    body = result.stdout[len(header) :]
    facts = {"sentinel": expected["sentinel"], "git_config": expected["git_config"]}
    if result.returncode == 3 and not body:
        return {"rc": 3, "verdict": "confirmed_absent", **facts}
    digest = hashlib.sha256(body).hexdigest()
    if result.returncode == 0 and body and digest == expected["transcript"]:
        return {"rc": 0, "verdict": "present", "sha256": digest, **facts}
    raise RuntimeError(f"unexpected transcript response (ssh rc={result.returncode})")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lab", type=Path, required=True)
    parser.add_argument("--endpoint", choices=("a", "b"), required=True)
    parser.add_argument(
        "--phase",
        choices=("online", "stopped", "restarted", "absent", "restored"),
        required=True,
    )
    args = parser.parse_args()
    receipt = probe(json.loads(args.lab.read_text(encoding="utf-8")), args.endpoint)
    print(json.dumps({"phase": args.phase, "endpoint": args.endpoint, **receipt}))


if __name__ == "__main__":
    main()
