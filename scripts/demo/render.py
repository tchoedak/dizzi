"""Renders a recorded terminal session (record.py) as a terminal window:
PNG stills and an animated GIF. pyte replays the bytes; each frame is drawn
as SVG and rasterized by rsvg-convert, which falls back to other fonts for
glyphs Menlo lacks (the mascot's z, the braille spinner)."""
import io, json, re, subprocess, sys
import pyte
from PIL import Image

BG, FG = "#1c1c1e", "#d4d4d4"
NAMED = {"black": "#000000", "red": "#e5534b", "green": "#6bc46d", "brown": "#d4a72c", "yellow": "#d4a72c",
         "blue": "#539bf5", "magenta": "#b083f0", "cyan": "#39c5cf", "white": "#d4d4d4"}
FONT, SIZE, CW, LH, PAD, BAR = "Menlo, 'SF Mono', monospace", 14, 8.43, 18, 18, 30

def color(c, default):
    if c in ("default", None): return default
    if c in NAMED: return NAMED[c]
    if re.fullmatch(r"[0-9a-fA-F]{6}", c): return "#" + c
    return default

def esc(s): return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")

def svg(scr, rows, title, cursor=True, scale=1.0):
    cols = scr.columns
    W, H = int(PAD * 2 + cols * CW), int(BAR + PAD + rows * LH + PAD * 0.6)
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W*scale:.0f}" height="{H*scale:.0f}" viewBox="0 0 {W} {H}">',
           f'<rect width="{W}" height="{H}" rx="10" fill="{BG}"/>',
           f'<rect width="{W}" height="{BAR}" rx="10" fill="#2a2a2d"/><rect y="{BAR-10}" width="{W}" height="10" fill="#2a2a2d"/>']
    for i, c in enumerate(["#ff5f57", "#febc2e", "#28c840"]):
        out.append(f'<circle cx="{18 + i*20}" cy="{BAR/2}" r="6" fill="{c}"/>')
    out.append(f'<text x="{W/2}" y="{BAR/2 + 4.5}" fill="#9a9a9e" font-family="{FONT}" font-size="12" text-anchor="middle">{esc(title)}</text>')
    for y in range(rows):
        line = scr.buffer[y]; x = 0; base = BAR + PAD + y * LH
        while x < cols:
            ch = line[x]
            fg, bg = color(ch.fg, FG), color(ch.bg, BG)
            if ch.reverse: fg, bg = bg, fg
            key = (fg, bg, ch.bold, ch.underscore)
            run = ""; x0 = x
            while x < cols and (lambda c: ((lambda f, b: (b, f) if c.reverse else (f, b))(color(c.fg, FG), color(c.bg, BG)) + (c.bold, c.underscore)))(line[x]) == key:
                run += line[x].data or " "; x += 1
            if bg != BG:
                out.append(f'<rect x="{PAD + x0*CW:.2f}" y="{base - 1}" width="{len(run)*CW:.2f}" height="{LH}" fill="{bg}"/>')
            if run.strip():
                attrs = f' font-weight="bold"' if ch.bold else ""
                attrs += ' text-decoration="underline"' if ch.underscore else ""
                for k, c in enumerate(run):  # one cell per glyph keeps columns exact
                    if c != " ":
                        out.append(f'<text x="{PAD + (x0+k)*CW:.2f}" y="{base + LH*0.76:.2f}" fill="{fg}" font-family="{FONT}" font-size="{SIZE}"{attrs}>{esc(c)}</text>')
    if cursor and not scr.cursor.hidden and scr.cursor.y < rows:
        cx, cy = PAD + scr.cursor.x * CW, BAR + PAD + scr.cursor.y * LH
        out.append(f'<rect x="{cx:.2f}" y="{cy - 1}" width="{CW:.2f}" height="{LH}" fill="{FG}" opacity="0.75"/>')
    out.append("</svg>")
    return "\n".join(out)

def png(svg_text):
    return subprocess.run(["rsvg-convert", "-f", "png"], input=svg_text.encode(), capture_output=True, check=True).stdout

def used_rows(scr):
    return max((i for i in range(scr.lines) if scr.display[i].strip()), default=0) + 1

def snapshot(scr):
    """What a frame shows: the text and the cursor."""
    return ("\n".join(scr.display), scr.cursor.x, scr.cursor.y, scr.cursor.hidden)

def main(session, outdir, title):
    s = json.load(open(session))
    scr = pyte.Screen(s["cols"], s["rows"]); st = pyte.Stream(scr)
    # First pass: how many rows the session ever uses, so every frame has
    # the same, cropped height.
    rows = 0
    for _, d in s["chunks"]:
        st.feed(d)
        rows = max(rows, used_rows(scr))
    rows = min(s["rows"], rows + 1)
    scr2 = pyte.Screen(s["cols"], s["rows"]); st2 = pyte.Stream(scr2)
    out, last_sig, best_box = [], None, None
    for t, d in s["chunks"]:
        st2.feed(d)
        sig = snapshot(scr2)
        if sig == last_sig: continue
        last_sig = sig
        # Mid-turn: the classic view's live box, or the gutter view's
        # status rule under the steps it has printed.
        box = "╭─" in sig[0] or "── [o_o]" in sig[0]
        steps = sig[0].count("│ ✓") + sig[0].count("│ ✗") + sum(
            1 for l in sig[0].split("\n") if l.startswith(("  ✓    ", "  ✗    ")))
        if box and (best_box is None or steps >= best_box[0]):
            best_box = (steps, svg(scr2, rows, title, scale=2.0))
        out.append((t, box, svg(scr2, rows, title)))
    final = svg(scr2, rows, title, scale=2.0)
    if best_box:  # a recording with no model turn (scripts/demo/ps.sh) has none
        open(f"{outdir}/dizzi-turn.png", "wb").write(png(best_box[1]))
    open(f"{outdir}/dizzi-done.png", "wb").write(png(final))
    # GIF: real time while typing, 8x while the turn runs; no delay under 40ms.
    timed, pending = [], 0.0
    for i, (t, box, sv) in enumerate(out):
        nxt = out[i + 1][0] if i + 1 < len(out) else t + 4.0
        dt = (nxt - t) / (8.0 if box else 1.0)
        dt = min(dt, 0.6 if box else 1.5) if i + 1 < len(out) else 4.0
        pending += dt
        if pending >= 0.04 or i + 1 == len(out):
            timed.append((sv, pending)); pending = 0.0
    imgs = [Image.open(io.BytesIO(png(sv))).convert("RGB") for sv, _ in timed]
    pal = imgs[-1].quantize(colors=128, method=Image.Quantize.MEDIANCUT)
    q = [im.quantize(palette=pal, dither=Image.Dither.NONE) for im in imgs]
    q[0].save(f"{outdir}/dizzi-demo.gif", save_all=True, append_images=q[1:], loop=0,
              duration=[max(40, int(round(d * 1000 / 10) * 10)) for _, d in timed], optimize=True, disposal=1)
    total = sum(d for _, d in timed)
    print(f"{len(out)} screens -> {len(timed)} GIF frames, {total:.1f}s; {rows} rows" + (f"; mid-turn still has {best_box[0]} steps" if best_box else ""))

if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2], sys.argv[3])
