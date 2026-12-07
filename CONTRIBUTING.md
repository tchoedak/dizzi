# Contributing to Dizzi

Dizzi is in its design phase. The most useful contributions right now are critiques of the ideas in [docs/inspiration.md](docs/inspiration.md) and the decisions in [docs/decisions.md](docs/decisions.md).

## Ground rules

- **Reference ideas by number.** Issues and PRs name the idea they implement or challenge, e.g. "implements 2.6" or "challenges 6.3".
- **Every mechanism is behind an ablation flag.** No mechanism ships without a way to turn it off and a metric that shows whether it helps.
- **Evidence over narration.** PR descriptions state what you ran and what you observed. "Should work" is not a test plan.
- **No silent failures.** No swallowed errors and no defaults that hide a failure. Safety paths fail closed; everything else fails loudly.
- **Earned complexity.** No abstraction without at least two real callers.

## Proposing a new idea

Open an issue with:

1. The mechanism from neuroscience or cognitive science, with a source.
2. The harness mechanism it suggests.
3. The failure it fixes in today's harnesses.
4. The metric that would prove or disprove it.

Analogy alone is not a reason to add something. See [inspiration.md section 14](docs/inspiration.md#14-where-the-analogy-breaks).

## Releasing

```sh
scripts/release.sh 0.0.8
```

That opens a pull request bumping the version. Merging it is the release: once ci passes on main, `.github/workflows/auto-release.yml` starts `release.yml`, which builds every target, creates the `v0.0.8` tag and GitHub release, and publishes the Homebrew formula and the npm package. Do not push tags by hand; a pushed tag no longer starts anything. If a release fails, fix the cause and run auto-release again from the Actions tab (or `gh workflow run auto-release.yml`); a version that already has a release is never published twice.

## Decisions

System-level choices go through [docs/decisions.md](docs/decisions.md) as **Proposed**, then become ADRs under `docs/adr/` once accepted.

## License

By contributing, you agree that your contributions are licensed under the [Apache-2.0 License](LICENSE).
