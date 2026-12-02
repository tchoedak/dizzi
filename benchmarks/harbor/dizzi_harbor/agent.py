"""dizzi as a Harbor installed agent.

Install downloads the static Linux binary for the container's `uname -m`
from a GitHub release (`--ak version=0.0.1`, or the latest release), and
checks it against the release's sha256. To test changes not yet released,
`--ak binary_dir=target/linux` uploads a local build from
`benchmarks/build-linux.sh <arch>` instead.

Each trial runs one `dizzi run -p <instruction>`. The container is the
sandbox, so dizzi runs with `--no-sandbox` (its own sandbox is macOS
Seatbelt), `--no-daemon` (no dizzid in the container) and `--no-review`.
dizzi's transcript is copied to `/logs/agent/sessions/`, which Harbor keeps,
and its token counts and cost estimate are reported to Harbor.

Model names are Harbor's `provider/model` (`anthropic/claude-opus-5-5`,
`openai/gpt-6`); dizzi takes `provider:model`. `--effort` is dizzi's effort.
Keys come from the host: `ANTHROPIC_API_KEY` (and `ANTHROPIC_BASE_URL` if
set) for Anthropic, `OPENAI_API_KEY` for OpenAI, which is written to the
container's dizzi home with mode 600 and never to the logs.
"""

from __future__ import annotations

import json
import os
import re
import shlex
from pathlib import Path
from typing import override

from pydantic import Field

from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.agents.options import InstalledAgentOptions
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

REPO = Path(__file__).resolve().parents[3]
RELEASES = "https://github.com/tchoedak/dizzi/releases"
INSTALL_DIR = "/installed-agent"
# Outside /logs, so a key written here never reaches the results.
DIZZI_HOME = "/installed-agent/dizzi-home"
ARCHES = {"x86_64": "amd64", "amd64": "amd64", "aarch64": "arm64", "arm64": "arm64"}


class DizziOptions(InstalledAgentOptions):
    binary_dir: str | None = Field(
        default=None,
        description="Upload <binary_dir>/<arch>/dizzi, a local build, instead of a release.",
    )
    releases: str = Field(
        default=RELEASES,
        description="Where release binaries are downloaded from.",
    )


def release_url(releases: str, version: str | None, arch: str) -> str:
    """The release asset for `arch`: `version`'s, or the latest release's."""
    asset = f"dizzi-linux-{arch}"
    if version is None:
        return f"{releases}/latest/download/{asset}"
    return f"{releases}/download/v{version.removeprefix('v')}/{asset}"


def dizzi_model(harbor_model: str) -> str:
    """Harbor's `provider/model` as dizzi's `provider:model`."""
    provider, sep, model = harbor_model.partition("/")
    if not sep or not provider or not model:
        raise ValueError(f"model must be provider/model, not {harbor_model!r}")
    return f"{provider}:{model}"


def usage_of(sessions: Path) -> dict[str, int]:
    """Token totals from dizzi's transcripts (Messages API usage fields)."""
    totals = {"input": 0, "cache_read": 0, "cache_write": 0, "output": 0}
    for path in sorted(sessions.glob("*.jsonl")):
        for line in path.read_text().splitlines():
            entry = json.loads(line)
            if entry.get("type") != "assistant":
                continue
            u = entry.get("message", {}).get("usage") or {}
            totals["input"] += u.get("input_tokens", 0)
            totals["cache_read"] += u.get("cache_read_input_tokens", 0)
            totals["cache_write"] += u.get("cache_creation_input_tokens", 0)
            totals["output"] += u.get("output_tokens", 0)
    return totals


def cost_of(output: str) -> float | None:
    """dizzi's own estimate from its last cost line; None when any part of
    the session is unpriced (`+?`, `price unknown`, `tokens unreported`)."""
    found = re.findall(r"session (~\$([0-9.]+)(\+\?)?|price unknown|tokens unreported)", output)
    if not found:
        return None
    _, dollars, partial = found[-1]
    if not dollars or partial:
        return None
    return float(dollars)


class DizziAgent(BaseInstalledAgent):
    capabilities = AgentCapabilities(reasoning_effort=True)
    options_model = DizziOptions

    @staticmethod
    @override
    def name() -> str:
        return "dizzi"

    @override
    def get_version_command(self) -> str | None:
        return f"{INSTALL_DIR}/dizzi --version"

    @override
    def parse_version(self, stdout: str) -> str:
        return stdout.strip().removeprefix("dizzi").strip()

    def _local_binary(self, arch: str) -> Path:
        base = Path(self.options.binary_dir)
        if not base.is_absolute():
            base = REPO / base
        path = base / arch / "dizzi"
        if not path.is_file():
            raise FileNotFoundError(
                f"no Linux dizzi at {path}: run benchmarks/build-linux.sh {arch}"
            )
        return path

    async def _download(self, environment: BaseEnvironment, arch: str) -> None:
        url = release_url(self.options.releases, self._version, arch)
        # curl's own message is kept out, since Harbor reads "curl: (22)" as
        # a network error and retries, but a missing release is not one; its
        # exit code is kept (22: not found, 6 or 7: no connection).
        await self.ensure_system_dependencies(environment, ("curl", "coreutils"))
        await self.exec_as_root(
            environment,
            command=(
                f"set -euo pipefail; cd {INSTALL_DIR}; "
                f"curl -fsSL -o dizzi.download {shlex.quote(url)} 2>/dev/null "
                f"|| {{ rc=$?; echo 'no dizzi release binary at {url} (curl exit '$rc')' >&2; exit 1; }}; "
                f"curl -fsSL -o dizzi.sha256 {shlex.quote(url + '.sha256')} 2>/dev/null "
                f"|| {{ rc=$?; echo 'no checksum at {url}.sha256 (curl exit '$rc')' >&2; exit 1; }}; "
                '[ "$(cut -d" " -f1 dizzi.sha256)" = "$(sha256sum dizzi.download | cut -d" " -f1)" ] '
                f"|| {{ echo 'checksum mismatch for {url}' >&2; exit 1; }}; "
                "mv dizzi.download dizzi; rm dizzi.sha256"
            ),
        )

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        result = await self.exec_as_root(environment, command="uname -m")
        machine = result.stdout.strip()
        arch = ARCHES.get(machine)
        if arch is None:
            raise RuntimeError(f"no dizzi build for a {machine!r} container")
        if self.options.binary_dir:
            await environment.upload_file(self._local_binary(arch), f"{INSTALL_DIR}/dizzi")
        else:
            await self._download(environment, arch)
        await self.exec_as_root(
            environment,
            command=(
                f"chmod 755 {INSTALL_DIR}/dizzi && mkdir -p {DIZZI_HOME} && "
                f"chmod 777 {DIZZI_HOME} && {INSTALL_DIR}/dizzi --version"
            ),
        )

    @override
    async def configure(self, environment: BaseEnvironment) -> None:
        key = os.environ.get("OPENAI_API_KEY")
        if self.model_name and self.model_name.startswith("openai/") and key:
            await self._upload_config_text(
                environment,
                content=key,
                remote_path=f"{DIZZI_HOME}/openai-key",
                filename="openai-key",
            )

    def _env(self) -> dict[str, str]:
        env = {"DIZZI_HOME": DIZZI_HOME, "NO_COLOR": "1"}
        for name in ("ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL"):
            if os.environ.get(name):
                env[name] = os.environ[name]
        return env

    @override
    @with_prompt_template
    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        if not self.model_name:
            raise ValueError("pass -m provider/model, e.g. anthropic/claude-opus-5-5")
        args = [
            f"{INSTALL_DIR}/dizzi",
            "run",
            "--no-daemon",
            "--no-sandbox",
            "--no-review",
            "--model",
            dizzi_model(self.model_name),
            "-p",
            instruction,
        ]
        if self.options.reasoning_effort:
            args[2:2] = ["--effort", self.options.reasoning_effort]
        cmd = " ".join(shlex.quote(a) for a in args)
        # The transcript is copied out whether or not the run succeeded, and
        # the run's exit status is kept.
        await self.exec_as_agent(
            environment,
            command=(
                'export HOME="${HOME:-/root}"; mkdir -p /logs/agent; '
                f"{cmd} 2>&1 | tee /logs/agent/dizzi.txt; status=$?; "
                f"cp -r {DIZZI_HOME}/sessions /logs/agent/ 2>/dev/null; exit $status"
            ),
            env=self._env(),
        )

    @override
    def populate_context_post_run(self, context: AgentContext) -> None:
        u = usage_of(self.logs_dir / "sessions")
        context.n_input_tokens = u["input"] + u["cache_read"] + u["cache_write"]
        context.n_cache_tokens = u["cache_read"]
        context.n_output_tokens = u["output"]
        output = self.logs_dir / "dizzi.txt"
        context.cost_usd = cost_of(output.read_text()) if output.is_file() else None
