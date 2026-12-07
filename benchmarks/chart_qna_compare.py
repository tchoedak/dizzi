"""The README's SWE-Atlas QnA comparison charts, drawn as SVGs: one per
model family, so each shows dizzi against the published pairs for that
same model.

Data points are dizzi's own runs (from `summarize_qna_run.py`'s numbers,
hard-coded here with the score) and Artificial Analysis's published
per-agent means for the same benchmark, scraped from their coding-agents
page (the `mean.reward` / `mean.inputTokens` / `mean.outputTokens` of
each agent pair's swe-atlas-qna eval).

AA's figures average 3 attempts per task on their AA-variant dataset
(some rubric items reworded, GPT-6 Luna judge); ours is one attempt on
Scale's dataset scored by Scale's published judge (Claude Opus 4.5).
The two are near but not identical benchmarks; each chart compares the
same model family across harnesses, not a head-to-head.

    python3 benchmarks/chart_qna_compare.py
    # writes docs/assets/qna-compare-glm.svg and docs/assets/qna-compare-opus.svg
"""

import os

# (label, percent, input tokens per task in millions, color)
# AA numbers are from their coding-agents page 2026-12-06 (swe-atlas-qna mean).
OURS = "#1c7ff8"
AA_DIM = "#c9d1d9"
CHARTS = [
    ("qna-compare-glm", "GLM-5.3-Flash - dizzi against published pairs (SWE-Atlas Codebase QnA)", [
        ("dizzi + GLM-5.3-Flash", 58.9, 10.40, OURS),
        ("Claude Code + GLM-5.3-Flash", 55.6, 8.33, AA_DIM),
        ("Codex + GLM-5.3-Flash", 46.5, 6.22, AA_DIM),
        ("Grok Build + GLM-5.3-Flash", 56.5, 5.5, AA_DIM),
        ("Kimi Code CLI + GLM-5.3-Flash", 55.9, 7.6, AA_DIM),
    ]),
    ("qna-compare-opus", "Claude Opus 5.5 - dizzi against published pairs (SWE-Atlas Codebase QnA)", [
        ("dizzi + Claude Opus 5.5", 66.9, 6.06, OURS),
        ("Claude Code + Claude Opus 5.5", 65.9, 14.84, AA_DIM),
        ("Devin Fusion CLI + Opus 5.5 Max / GPT-6 Luna High", 63.4, 8.2, AA_DIM),
    ]),
]

W = 860
BAR_TOP = 60
BAR_MAX = 800


def bar_row(y, label, pct, min_tok, color):
    bar_w = BAR_MAX * pct / 100.0
    parts = [
        f'<rect x="230" y="{y}" width="{bar_w:.0f}" height="26" fill="{color}" rx="3"/>',
        f'<text x="236" y="{y + 18}" font-family="Helvetica,Arial" font-size="13.5" font-weight="600" fill="#fff">{pct:.1f}%</text>',
        f'<text x="224" y="{y + 18}" text-anchor="end" font-family="Helvetica,Arial" font-size="12.5" fill="#333">{label}</text>',
        f'<text x="{230 + bar_w + 8:.0f}" y="{y + 18}" font-family="Helvetica,Arial" font-size="11.5" fill="#666">{min_tok:.1f}M in/task</text>',
    ]
    return "\n".join(parts)


def svg(name, title, points):
    h = 96 + 44 * len(points)
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{h}" viewBox="0 0 {W} {h}">',
        '<rect width="100%" height="100%" fill="white"/>',
        f'<text x="20" y="30" font-family="Helvetica,Arial" font-size="17" font-weight="bold" fill="#111">{title}</text>',
        '<text x="20" y="50" font-family="Helvetica,Arial" font-size="11.5" fill="#777">'
        'AA numbers: 3 attempts, AA-variant dataset/judge. Ours: 1 attempt, Scale dataset/judge. Bar = score, right label = input tokens/task.</text>',
    ]
    y = BAR_TOP
    for label, pct, tok, color in points:
        out.append(bar_row(y, label, pct, tok, color))
        y += 44
    out.append("</svg>")
    return "\n".join(out)


if __name__ == "__main__":
    here = os.path.dirname(__file__)
    for name, title, points in CHARTS:
        dest = os.path.normpath(os.path.join(here, "..", "docs", "assets", f"{name}.svg"))
        with open(dest, "w") as f:
            f.write(svg(name, title, points) + "\n")
        print("wrote", dest)
