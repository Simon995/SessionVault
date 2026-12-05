"""Create a new synthetic transcript and Git fixture on the current OS."""

import json
import os
import stat
import subprocess
import tempfile
from pathlib import Path

PREFIX = "svault-host-exit-"
REMOTE = "https://example.invalid/fixture/host-exit.git"


def encode_zstd(data):
    if os.name == "nt":
        from compression import zstd

        return zstd.compress(data)

    # WSL may not have a zstd executable or Python 3.14. Use the native library.
    import ctypes as c

    zstd = c.CDLL("libzstd.so.1")
    zstd.ZSTD_compressBound.argtypes = [c.c_size_t]
    zstd.ZSTD_compressBound.restype = c.c_size_t
    zstd.ZSTD_compress.argtypes = [
        c.c_void_p,
        c.c_size_t,
        c.c_char_p,
        c.c_size_t,
        c.c_int,
    ]
    zstd.ZSTD_compress.restype = c.c_size_t
    zstd.ZSTD_isError.argtypes = [c.c_size_t]
    zstd.ZSTD_isError.restype = c.c_uint
    buffer = c.create_string_buffer(zstd.ZSTD_compressBound(len(data)))
    size = zstd.ZSTD_compress(buffer, len(buffer), data, len(data), 1)
    if zstd.ZSTD_isError(size):
        raise RuntimeError("could not compress synthetic fixture")
    return buffer.raw[:size]


def lines(*records):
    return b"".join(json.dumps(record).encode("utf-8") + b"\n" for record in records)


def prepare():
    if os.name == "nt":
        target = Path(__file__).resolve().parents[1] / "target"
        target.mkdir(exist_ok=True)
        if target.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT:
            raise RuntimeError("target must not be a reparse point")
    elif os.name == "posix":
        target = Path("/tmp")
        if target.resolve(strict=True) != target:
            raise RuntimeError("/tmp must not be a link")
    else:
        raise RuntimeError("unsupported fixture platform")
    home = Path(tempfile.mkdtemp(prefix=PREFIX, dir=target))
    repo = home / "project"
    repo.mkdir()
    cwd = repo / "nested"
    cwd.mkdir()
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("GIT_")
    }
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
    for args in (
        ["init", "--quiet", "--template="],
        ["remote", "add", "origin", REMOTE],
    ):
        subprocess.run(["git", "-C", str(repo), *args], env=env, check=True, timeout=30)

    active = home / ".claude/projects/fixture/active.jsonl"
    active.parent.mkdir(parents=True)
    active.write_bytes(
        lines(
            {
                "type": "assistant",
                "timestamp": "2026-01-01T00:00:01Z",
                "cwd": cwd.as_posix(),
                "sessionId": "fixture-claude",
                "uuid": "fixture-message",
                "requestId": "fixture-request",
                "message": {
                    "id": "fixture-assistant",
                    "role": "assistant",
                    "model": "claude-sonnet",
                    "content": [{"type": "text", "text": "synthetic"}],
                    "usage": {"input_tokens": 11, "output_tokens": 3},
                },
            }
        )
    )
    packed = home / ".codex/sessions/2026/01/01/rollout-fixture.jsonl.zst"
    packed.parent.mkdir(parents=True)
    packed.write_bytes(
        encode_zstd(
            lines(
                {
                    "type": "session_meta",
                    "timestamp": "2026-01-01T00:00:00Z",
                    "payload": {"id": "fixture-codex", "cwd": cwd.as_posix()},
                },
                {
                    "type": "event_msg",
                    "timestamp": "2026-01-01T00:00:01Z",
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": {
                                "input_tokens": 17,
                                "output_tokens": 3,
                                "cached_input_tokens": 0,
                            }
                        },
                    },
                },
            )
        )
    )
    (home / "fixture-ready").write_bytes(b"svault-host-exit-fixture-v1\n")
    print(home.as_posix())


if __name__ == "__main__":
    prepare()
