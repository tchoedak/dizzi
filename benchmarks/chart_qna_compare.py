"""The README's SWE-Atlas QnA comparison chart, drawn as an SVG.

Data points are dizzi's own runs (from `summarize_qna_run.py`'s numbers,
hard-coded here with the date and score in the labels) and Artificial
Analysis's published per-agent means for the same benchmark, scraped from
their coding-agents page (the `mean.reward` / `mean.inputTokens` /
`mean.outputTokens` of each agent pair's swe-atlas-qna eval).

AA's figures average 3 attempts per task on their AA-variant dataset
(some rubric items reworded, GPT-6 Luna judge); ours is one attempt on
Scale's dataset scored by Scale's published judge (Claude Opus 4.5).
The two are near but not identical benchmarks; the chart compares the
same model family across harnesses, not a head-to-head.

    python3 benchmarks/chart_qna_compare.py   # writes docs/assets/qna-compare.svg
"""

import os

# (label, percent, input tokens per task in millions, source, color)
# AA numbers are from their coding-agents page 2026-12-06 (swe-atlas-qna mean).
POINTS = [
    ("dizzi + GLM-5.3-Flash (this run, max)", 58.9, 10.40, "ours", "#1c7ff8"),
    ("Claude Code + GLM-5.3-Flash (AA, max)", 55.6, 8.33, "AA", "#9aa4b2"),
    ("Codex + GLM-5.3-Flash (AA, max)", 46.5, 6.22, "AA", "#9aa4b2"),
    ("Codex + GPT-6.1 Sol (AA, max)", 59.9, 3.17, "AA", "#e2b93b"),
    ("Claude Code + Opus 5.5 (AA, max)", 65.9, 14.84, "AA", "#cc785c"),
    ("dizzi + Opus 5.5 (this run, max)", 66.9, 6.06, "ours", "#1c7ff8"),
]

W, H = 860, 96 + 44 * len(POINTS)
BAR_TOP = 60
BAR_MAX = 800


def bar_row(y, label, pct, min_tok, src, color):
    bar_w = BAR_MAX * pct / 100.0
    parts = [
        f'<rect x="230" y="{y}" width="{bar_w:.0f}" height="24" fill="{color}" rx="3"/>',
        f'<text x="236" y="{y + 17}" font-family="Helvetica,Arial" font-size="13" fill="#fff">{pct:.1f}%</text>',
        f'<text x="224" y="{y + 17}" text-anchor="end" font-family="Helvetica,Arial" font-size="12.5" fill="#333">{label}</text>',
        f'<text x="{230 + bar_w + 8:.0f}" y="{y + 17}" font-family="Helvetica,Arial" font-size="11.5" fill="#666">{min_tok:.1f}M in/task</text>',
    ]
    return "\n".join(parts)


def svg():
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}">',
        '<rect width="100%" height="100%" fill="white"/>',
        '<text x="20" y="30" font-family="Helvetica,Arial" font-size="17" font-weight="bold" fill="#111">'
        'SWE-Atlas Codebase QnA - dizzi runs against Artificial Analysis pairs</text>',
        '<text x="20" y="50" font-family="Helvetica,Arial" font-size="11.5" fill="#777">'
        'AA numbers: 3 attempts, AA-variant dataset/judge. Ours: 1 attempt, Scale dataset/judge. Bar = score, right label = input tokens/task.</text>',
    ]
    y = BAR_TOP
    for label, pct, tok, src, color in POINTS:
        suffix = "" if src == "AA" else "  [ours]"
        out.append(bar_row(y, label + suffix, pct, tok, src, color))
        y += 44
    out.append("</svg>")
    return "\n".join(out)


if __name__ == "__main__":
    dest = os.path.join(os.path.dirname(__file__), "..", "docs", "assets", "qna-compare.svg")
    with open(dest, "w") as f:
        f.write(svg() + "\n")
    print("wrote", os.path.normpath(dest))
