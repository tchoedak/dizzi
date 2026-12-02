"""Tests for the adapter's pure parts. Run with Harbor's Python:

    ~/.local/share/uv/tools/harbor/bin/python -m unittest discover -s benchmarks/harbor -t benchmarks/harbor
"""

import json
import tempfile
import unittest
from pathlib import Path

from dizzi_harbor.agent import RELEASES, cost_of, dizzi_model, release_url, usage_of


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
            f"{RELEASES}/latest/download/dizzi-linux-amd64",
        )
        for v in ("0.0.1", "v0.0.1"):
            self.assertEqual(
                release_url(RELEASES, v, "arm64"),
                f"{RELEASES}/download/v0.0.1/dizzi-linux-arm64",
            )


class Usage(unittest.TestCase):
    def test_tokens_are_summed_over_every_response_in_every_session(self):
        with tempfile.TemporaryDirectory() as d:
            entry = lambda u: json.dumps({"type": "assistant", "message": {"usage": u}})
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
