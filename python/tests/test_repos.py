"""The pack repositories searched: the built-in one (the Autoware Foundation's public packs
on Hugging Face) is there from the start, and can be removed and added back."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Iterator

import pytest

from carla_pack_registry import Client
from carla_pack_registry.cli import main

AWF = "hf:AutowareFoundation/carla-packs"


class _MissingHub(BaseHTTPRequestHandler):
    """A Hub where no repository exists: it answers 401, like huggingface.co."""

    requests: list[str] = []

    def do_GET(self) -> None:  # noqa: N802
        _MissingHub.requests.append(self.path)
        body = b'{"error":"Invalid username or password."}'
        self.send_response(401)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args: Any) -> None:
        pass


@pytest.fixture
def env(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]) -> Iterator[Any]:
    server = ThreadingHTTPServer(("127.0.0.1", 0), _MissingHub)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    _MissingHub.requests = []
    for var in ("CARLA_PACK_TOKEN", "GH_TOKEN", "GITHUB_TOKEN", "CARLA_PACK_REPOS", "CARLA_PACK_DEFAULT_REPOS"):
        monkeypatch.delenv(var, raising=False)
    monkeypatch.setenv("CARLA_PACK_NO_GH", "1")
    monkeypatch.setenv("CARLA_PACK_CONFIG_DIR", str(tmp_path / "config"))
    monkeypatch.setenv("CARLA_PACK_CACHE_DIR", str(tmp_path / "cache"))
    monkeypatch.setenv("CARLA_PACK_HF_ENDPOINT", f"http://127.0.0.1:{server.server_address[1]}")

    def run(*argv: str) -> tuple[int, str, str]:
        code = main(list(argv))
        out = capsys.readouterr()
        return code, out.out, out.err

    yield run
    server.shutdown()
    server.server_close()


def test_the_autoware_foundation_packs_are_searched_from_the_start(env: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    run = env
    assert Client().repos == [AWF]
    code, out, _ = run("repo", "ls")
    assert code == 0 and out.strip() == f"{AWF}  (built in)"

    # Listed after the user's own, and found by map name without any GitHub token.
    monkeypatch.setenv("CARLA_PACK_REPOS", "tier4/carla-packs")
    assert Client().repos == ["tier4/carla-packs", AWF]
    monkeypatch.delenv("CARLA_PACK_REPOS")
    code, _, err = run("find", "Town01")
    assert code == 1 and f"{AWF} (storage_no_access)" in err, err
    assert _MissingHub.requests == ["/datasets/AutowareFoundation/carla-packs/resolve/main/carla-packs.toml"]

    # Not published (yet): `ls` lists nothing and does not warn about it.
    code, out, err = run("ls")
    assert (code, out.strip(), err) == (0, "(no packs)", "")

    code, out, _ = run("repo", "rm", AWF)
    assert code == 0 and out.strip() == f"removed {AWF}"
    assert Client().repos == []
    code, out, _ = run("repo", "add", "--no-check", AWF)
    assert code == 0 and out.strip() == f"added {AWF}"
    code, out, _ = run("--json", "repo", "ls")
    assert json.loads(out) == [AWF]

    monkeypatch.setenv("CARLA_PACK_DEFAULT_REPOS", "none")
    assert Client().repos == []
