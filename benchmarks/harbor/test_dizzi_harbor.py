"""Tests for the adapter's pure parts. Run with Harbor's Python:

    ~/.local/share/uv/tools/harbor/bin/python -m unittest discover -s benchmarks/harbor -t benchmarks/harbor
"""

import json
import tempfile
import unittest
from pathlib import Path

import hashlib
import http.server
import io
import tarfile
import threading

from dizzi_harbor import agent
from dizzi_harbor.agent import (
    RELEASES,
    cost_of,
    dizzi_model,
    fetch_release,
    is_ollama_model,
    ollama_providers_toml,
    release_url,
    usage_of,
)


class OllamaProvider(unittest.TestCase):
    """A containerized dizzi reaches the host's Ollama daemon through
    Docker's name for it, so `ollama/<model>` works there as it does on the
    host (the daemon holds the cloud sign-in; the container needs no key)."""

    def test_ollama_models_are_the_only_ones_with_a_toml(self):
        self.assertTrue(is_ollama_model("ollama/glm-5.3-flash:cloud"))
        self.assertTrue(is_ollama_model("ollama/qwen3:4b"))
        self.assertFalse(is_ollama_model("anthropic/claude-opus-5-5"))
        self.assertFalse(is_ollama_model("openai/gpt-6"))
        self.assertFalse(is_ollama_model(None))

    def test_the_toml_points_at_the_host_daemon_and_is_not_free(self):
        self.assertEqual(
            ollama_providers_toml(),
            '[ollama]\nbase_url = "http://host.docker.internal:11434/v1"\n'
            "free = false\nreasoning_effort = true\neffort_above_high = true\n",
        )

    def test_the_base_url_can_be_overridden(self):
        import os
        from unittest import mock

        with mock.patch.dict(os.environ, {"DIZZI_OLLAMA_BASE_URL": "http://h:9944/v1"}):
            self.assertIn('base_url = "http://h:9944/v1"', ollama_providers_toml())

    def test_an_override_with_toml_syntax_stays_a_string(self):
        import os
        from unittest import mock
        import tomllib

        for hostile in (
            'http://h"bad', "http://h\\bad", "http://h\nbad", "http://h\tbad",
        ):
            with mock.patch.dict(os.environ, {"DIZZI_OLLAMA_BASE_URL": hostile}):
                toml_text = ollama_providers_toml()
                parsed = tomllib.loads(toml_text)
                self.assertEqual(parsed["ollama"]["base_url"], hostile, toml_text)


class ModelNames(unittest.TestCase):
    def test_harbor_names_become_dizzi_names(self):
        self.assertEqual(dizzi_model("anthropic/claude-opus-5-5"), "anthropic:claude-opus-5-5")
        self.assertEqual(dizzi_model("ollama/qwen3:4b"), "ollama:qwen3:4b")
        # Only the first slash separates the provider.
        self.assertEqual(dizzi_model("openrouter/qwen/qwen3-coder"), "openrouter:qwen/qwen3-coder")
        for bad in ("claude-opus-5-5", "/m", "anthropic/"):
            with self.assertRaises(ValueError):
                dizzi_model(bad)


class Releases(unittest.TestCase):
    def test_a_version_or_the_latest_release(self):
        self.assertEqual(
            release_url(RELEASES, None, "amd64"),
            f"{RELEASES}/latest/download/dizzi-x86_64-unknown-linux-musl.tar.gz",
        )
        for v in ("0.0.4", "v0.0.4"):
            self.assertEqual(
                release_url(RELEASES, v, "arm64"),
                f"{RELEASES}/download/v0.0.4/dizzi-aarch64-unknown-linux-musl.tar.gz",
            )

    def test_the_first_dist_release_keeps_its_xz_archives(self):
        self.assertEqual(
            release_url(RELEASES, "0.0.3", "arm64"),
            f"{RELEASES}/download/v0.0.3/dizzi-aarch64-unknown-linux-musl.tar.xz",
        )

    def test_releases_before_dist_keep_their_bare_binaries(self):
        for v in ("0.0.1", "v0.0.2"):
            self.assertEqual(
                release_url(RELEASES, v, "arm64"),
                f"{RELEASES}/download/v{v.removeprefix('v')}/dizzi-linux-arm64",
            )


class Fetch(unittest.TestCase):
    """A local server stands in for GitHub releases."""

    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        root = Path(self.dir.name)
        (root / "dizzi-linux-amd64").write_bytes(b"binary")
        digest = hashlib.sha256(b"binary").hexdigest()
        (root / "dizzi-linux-amd64.sha256").write_text(f"{digest}  dizzi-linux-amd64\n")
        (root / "bad").write_bytes(b"binary")
        (root / "bad.sha256").write_text("0" * 64 + "  bad\n")
        # A dist archive: a top directory with dizzi and docs;
        # dist writes `<sha256> *<name>` checksums.
        triple = "x86_64-unknown-linux-musl"
        for ext, mode in ((".tar.gz", "w:gz"), (".tar.xz", "w:xz")):
            archive = root / f"dizzi-{triple}{ext}"
            with tarfile.open(archive, mode) as tar:
                for name, data in (("LICENSE", b"l"), ("dizzi", b"archived"), ("README.md", b"r")):
                    info = tarfile.TarInfo(f"dizzi-{triple}/{name}")
                    info.size = len(data)
                    tar.addfile(info, io.BytesIO(data))
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            (root / f"{archive.name}.sha256").write_text(f"{digest} *{archive.name}\n")
        with tarfile.open(root / "empty.tar.xz", "w:xz"):
            pass
        digest = hashlib.sha256((root / "empty.tar.xz").read_bytes()).hexdigest()
        (root / "empty.tar.xz.sha256").write_text(f"{digest} *empty.tar.xz\n")
        class Handler(http.server.SimpleHTTPRequestHandler):
            # Like GitHub: /redirect/<asset> answers 302 to a signed URL.
            def do_GET(self):
                if self.path.startswith("/redirect/"):
                    self.send_response(302)
                    self.send_header("Location", self.path.removeprefix("/redirect") + "?sig=abc")
                    self.end_headers()
                    return
                super().do_GET()

        def handler(*a, **k):
            return Handler(*a, directory=self.dir.name, **k)

        http.server.SimpleHTTPRequestHandler.log_message = lambda *a: None
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        agent._FETCHED.clear()

    def tearDown(self):
        self.server.shutdown()
        self.dir.cleanup()

    def test_a_checked_binary_is_downloaded_once(self):
        path = fetch_release(f"{self.base}/dizzi-linux-amd64")
        self.assertEqual(path.read_bytes(), b"binary")
        self.assertIs(fetch_release(f"{self.base}/dizzi-linux-amd64"), path)

    def test_an_archive_yields_its_dizzi_binary(self):
        for ext in (".tar.gz", ".tar.xz"):
            path = fetch_release(f"{self.base}/dizzi-x86_64-unknown-linux-musl{ext}")
            self.assertEqual(path.name, "dizzi")
            self.assertEqual(path.read_bytes(), b"archived")

    def test_an_archive_without_dizzi_is_refused(self):
        with self.assertRaisesRegex(RuntimeError, "no dizzi binary in"):
            fetch_release(f"{self.base}/empty.tar.xz")

    def test_a_redirect_to_a_signed_url_still_finds_the_checksum(self):
        path = fetch_release(f"{self.base}/redirect/dizzi-linux-amd64")
        self.assertEqual(path.read_bytes(), b"binary")

    def test_a_missing_release_or_wrong_checksum_is_refused(self):
        with self.assertRaisesRegex(RuntimeError, r"no dizzi release binary at .*\(HTTP 404\)"):
            fetch_release(f"{self.base}/missing")
        with self.assertRaisesRegex(RuntimeError, "checksum mismatch"):
            fetch_release(f"{self.base}/bad")


class Usage(unittest.TestCase):
    def test_tokens_are_summed_over_every_response_in_every_session(self):
        with tempfile.TemporaryDirectory() as d:
            def entry(u):
                return json.dumps({"type": "assistant", "message": {"usage": u}})

            Path(d, "a.jsonl").write_text(
                "\n".join(
                    [
                        json.dumps({"type": "user", "message": {"content": "hi"}}),
                        entry({"input_tokens": 10, "output_tokens": 5,
                               "cache_read_input_tokens": 100, "cache_creation_input_tokens": 20}),
                        entry({"input_tokens": 1, "output_tokens": 2}),
                    ]
                )
            )
            Path(d, "b.jsonl").write_text(entry({"input_tokens": 3, "output_tokens": 4}))
            self.assertEqual(
                usage_of(Path(d)),
                {"input": 14, "cache_read": 100, "cache_write": 20, "output": 11},
            )
            self.assertEqual(usage_of(Path(d, "missing"))["input"], 0)


class Cost(unittest.TestCase):
    def test_the_last_session_cost_counts_and_an_unpriced_part_gives_none(self):
        out = "[turn: ... · ~$0.02 | session ~$0.02]\n[turn: ... · ~$0.03 | session ~$0.05]\n"
        self.assertEqual(cost_of(out), 0.05)
        self.assertIsNone(cost_of("[turn: ... | session ~$0.03+?]"))
        self.assertIsNone(cost_of("[turn: ... | session price unknown]"))
        self.assertIsNone(cost_of("[turn: ... | session tokens unreported]"))
        self.assertIsNone(cost_of("dizzi: the turn failed"))


if __name__ == "__main__":
    unittest.main()
