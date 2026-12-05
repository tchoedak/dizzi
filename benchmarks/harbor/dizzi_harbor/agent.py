"""dizzi as a Harbor installed agent.

Install uploads the static Linux binary for the container's `uname -m`
from a GitHub release (`--ak version=0.0.3`, or the latest release): the
`dizzi` inside the release's musl archive (`.tar.gz`; 0.0.3's are
`.tar.xz`), or for releases before dist
(0.0.1, 0.0.2) the bare binary. The host downloads it once per job and
checks it against the release's sha256, so a container needs no curl,
package manager or internet access. To test
changes not yet released, `--ak binary_dir=target/linux` uploads a local
build from `benchmarks/build-linux.sh <arch>` instead.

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

import asyncio
import hashlib
import io
import json
import os
import re
import shlex
import tarfile
import tempfile
import urllib.error
import urllib.request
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
TRIPLES = {"amd64": "x86_64-unknown-linux-musl", "arm64": "aarch64-unknown-linux-musl"}
# Released before dist, as bare `dizzi-linux-<arch>` binaries.
BARE_RELEASES = {"0.0.1", "0.0.2"}
# The first dist release, archived with xz; later ones use gzip.
XZ_RELEASES = {"0.0.3"}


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
    if version is None:
        return f"{releases}/latest/download/dizzi-{TRIPLES[arch]}.tar.gz"
    version = version.removeprefix("v")
    if version in BARE_RELEASES:
        return f"{releases}/download/v{version}/dizzi-linux-{arch}"
    ext = ".tar.xz" if version in XZ_RELEASES else ".tar.gz"
    return f"{releases}/download/v{version}/dizzi-{TRIPLES[arch]}{ext}"


# One download per release asset per job: trials run in one process.
_FETCHED: dict[str, Path] = {}


def _get(url: str) -> tuple[str, bytes]:
    """The final URL (after redirects) and the body; an error names the URL."""
    try:
        with urllib.request.urlopen(url, timeout=120) as r:
            return r.geturl(), r.read()
    except urllib.error.HTTPError as e:
        raise RuntimeError(f"no dizzi release binary at {url} (HTTP {e.code})") from e
    except urllib.error.URLError as e:
        raise RuntimeError(f"cannot reach {url}: {e.reason}") from e


def fetch_release(url: str) -> Path:
    """Downloads a release asset and its `.sha256` once, checks them, and
    returns the local path. A mismatch is an error, never a retry."""
    if url in _FETCHED:
        return _FETCHED[url]
    # The checksum's URL comes from the release's, not from where it
    # redirected: GitHub serves assets from signed URLs with a query string.
    _, data = _get(url)
    _, sums = _get(url + ".sha256")
    try:
        expected = sums.decode("ascii").split()[0]
    except (UnicodeDecodeError, IndexError):
        raise RuntimeError(f"{url}.sha256 is not a checksum file") from None
    actual = hashlib.sha256(data).hexdigest()
    if actual != expected:
        raise RuntimeError(f"checksum mismatch for {url}: got {actual}, release says {expected}")
    if url.endswith((".tar.gz", ".tar.xz")):
        data = _dizzi_in(url, data)
    path = Path(tempfile.mkdtemp(prefix="dizzi-release-")) / "dizzi"
    path.write_bytes(data)
    _FETCHED[url] = path
    return path


def _dizzi_in(url: str, archive: bytes) -> bytes:
    """The `dizzi` binary in a dist archive (`dizzi-<triple>/dizzi`)."""
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:*") as tar:
        for member in tar.getmembers():
            if member.isfile() and Path(member.name).name == "dizzi":
                f = tar.extractfile(member)
                if f is not None:
                    return f.read()
    raise RuntimeError(f"no dizzi binary in {url}")


def dizzi_model(harbor_model: str) -> str:
    """Harbor's `provider/model` as dizzi's `provider:model`."""
    provider, sep, model = harbor_model.partition("/")
    if not sep or not provider or not model:
        raise ValueError(f"model must be provider/model, not {harbor_model!r}")
    return f"{provider}:{model}"


def is_ollama_model(harbor_model: str | None) -> bool:
    """A model served by the built-in ollama provider. Inside a container
    `localhost` is the container, so its providers.toml must name the host's
    daemon; a run on the host itself is unchanged."""
    return harbor_model is not None and harbor_model.startswith("ollama/")


def ollama_providers_toml() -> str:
    """The providers.toml a container's dizzi home gets: the host's daemon
    under Docker's name for it, not free (cloud models are billed through
    it, so an estimate of $0 would lie)."""
    base = os.environ.get("DIZZI_OLLAMA_BASE_URL") or "http://host.docker.internal:11434/v1"
    # JSON escaping is TOML basic-string escaping for everything a URL can
    # hold, so an override with TOML syntax in it stays a string. The host
    # takes effort above high (the daemon forwards `max` to the cloud).
    return (
        '[ollama]\nbase_url = "%s"\nfree = false\nreasoning_effort = true\n'
        "effort_above_high = true\n" % json.dumps(base, ensure_ascii=False)[1:-1]
    )


def providers_toml_name() -> str:
    """dizzi-loop's providers file name, spelled once (the adapter imports
    no Rust code; a drift here fails loudly in the run, not silently)."""
    return "providers.toml"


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

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        result = await self.exec_as_root(environment, command="uname -m")
        machine = result.stdout.strip()
        arch = ARCHES.get(machine)
        if arch is None:
            raise RuntimeError(f"no dizzi build for a {machine!r} container")
        if self.options.binary_dir:
            binary = self._local_binary(arch)
        else:
            url = release_url(self.options.releases, self._version, arch)
            binary = await asyncio.to_thread(fetch_release, url)
        await environment.upload_file(binary, f"{INSTALL_DIR}/dizzi")
        await self.exec_as_root(
            environment,
            command=(
                f"chmod 755 {INSTALL_DIR}/dizzi && mkdir -p {DIZZI_HOME} && "
                f"chmod 777 {DIZZI_HOME} && {INSTALL_DIR}/dizzi --version"
            ),
        )

    @override
    async def configure(self, environment: BaseEnvironment) -> None:
        if is_ollama_model(self.model_name):
            # The container's dizzi must not use its built-in localhost:11434,
            # which inside the container is the container. The host's daemon
            # holds the Ollama cloud sign-in and forwards `:cloud` models to
            # it, so the container only needs the network path to it.
            await self._upload_config_text(
                environment,
                content=ollama_providers_toml(),
                remote_path=f"{DIZZI_HOME}/{providers_toml_name()}",
                filename=providers_toml_name(),
            )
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
