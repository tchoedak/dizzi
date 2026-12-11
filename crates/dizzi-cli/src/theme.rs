//! The REPL's color themes: one color for each role a line can take
//! (`focus::Style`), chosen by `--theme` or `DIZZI_THEME`. Pure.
//!
//! A theme sets roles, not the terminal: text in no role keeps the
//! terminal's own foreground, and the background is the terminal's, so a
//! theme is picked to suit it (Daybreak for a light terminal). Colors are
//! sent as 24-bit where the terminal says it takes them (`COLORTERM`), and
//! as the nearest of the xterm 256 colors elsewhere.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

#[derive(Debug, PartialEq, Eq)]
pub struct Theme {
    pub name: &'static str,
    /// The mascot's face, the spinner, the picked menu entry.
    pub accent: Rgb,
    /// Secondary text: the summary line, the model's notes.
    pub dim: Rgb,
    /// Quiet text: borders, hints, paths. Still readable (at least 3:1).
    pub faint: Rgb,
    /// A check that passed, an added line.
    pub ok: Rgb,
    /// A failed call, a removed line.
    pub err: Rgb,
    /// A note the human should see.
    pub warn: Rgb,
    pub heading: Rgb,
    pub code_fg: Rgb,
    pub code_bg: Rgb,
    /// Behind a prompt the human sent, out to the terminal's edge (the
    /// gutter view's "you" band).
    pub you_bg: Rgb,
    /// Behind an added and a removed line of a diff in an answer.
    pub add_bg: Rgb,
    pub del_bg: Rgb,
}

/// A warm lamp in a dark room: amber on navy.
pub const NIGHTLIGHT: Theme = Theme {
    name: "nightlight",
    accent: Rgb(0xf2, 0xb6, 0x5a),
    dim: Rgb(0x8f, 0x97, 0xab),
    faint: Rgb(0x5d, 0x65, 0x80),
    ok: Rgb(0x7c, 0xc7, 0x9a),
    err: Rgb(0xf0, 0x7a, 0x7a),
    warn: Rgb(0xe8, 0xd0, 0x6a),
    heading: Rgb(0xa9, 0xb8, 0xff),
    code_fg: Rgb(0xf6, 0xd9, 0xa8),
    code_bg: Rgb(0x1d, 0x24, 0x36),
    you_bg: Rgb(0x24, 0x2b, 0x40),
    add_bg: Rgb(0x1b, 0x3a, 0x2e),
    del_bg: Rgb(0x45, 0x22, 0x2c),
};

/// For a light terminal: ink on paper, a forest-green accent.
pub const DAYBREAK: Theme = Theme {
    name: "daybreak",
    accent: Rgb(0x2f, 0x7d, 0x5b),
    dim: Rgb(0x63, 0x5e, 0x56),
    faint: Rgb(0x8a, 0x84, 0x78),
    ok: Rgb(0x2f, 0x7d, 0x3a),
    err: Rgb(0xb3, 0x36, 0x2c),
    warn: Rgb(0x8a, 0x5d, 0x00),
    heading: Rgb(0x2c, 0x5a, 0xa0),
    code_fg: Rgb(0x8a, 0x3b, 0x12),
    code_bg: Rgb(0xec, 0xe5, 0xd6),
    you_bg: Rgb(0xf8, 0xf4, 0xe8),
    add_bg: Rgb(0xea, 0xf6, 0xea),
    del_bg: Rgb(0xf7, 0xdd, 0xd8),
};

/// High contrast on a dark terminal: grays and one yellow accent; even
/// faint text clears 4.5:1 on black.
pub const INK: Theme = Theme {
    name: "ink",
    accent: Rgb(0xff, 0xd4, 0x00),
    dim: Rgb(0xcf, 0xcf, 0xcf),
    faint: Rgb(0x9a, 0x9a, 0x9a),
    ok: Rgb(0x4c, 0xe0, 0x7a),
    err: Rgb(0xff, 0x70, 0x70),
    warn: Rgb(0xff, 0xa9, 0x4d),
    heading: Rgb(0x6c, 0xc7, 0xff),
    code_fg: Rgb(0xff, 0xff, 0xff),
    code_bg: Rgb(0x2a, 0x2a, 0x2a),
    you_bg: Rgb(0x1d, 0x1d, 0x12),
    add_bg: Rgb(0x0e, 0x2a, 0x17),
    del_bg: Rgb(0x30, 0x13, 0x13),
};

/// The themes a human can pick, the default first.
pub const THEMES: [&Theme; 3] = [&INK, &NIGHTLIGHT, &DAYBREAK];

/// The theme called `name`; an unknown name is an error that lists them.
pub fn named(name: &str) -> Result<&'static Theme, String> {
    let name = name.trim().to_ascii_lowercase();
    THEMES
        .iter()
        .copied()
        .find(|t| t.name == name)
        .ok_or_else(|| {
            let names: Vec<&str> = THEMES.iter().map(|t| t.name).collect();
            format!("no theme {name:?}; the themes are {}", names.join(", "))
        })
}

/// How many colors the terminal takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    TrueColor,
    Ansi256,
}

/// From `COLORTERM`, the variable terminals set when they take 24-bit
/// color. Without it, the 256 colors every color terminal has.
pub fn depth(colorterm: Option<&str>) -> Depth {
    match colorterm {
        Some(v) if v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit") => {
            Depth::TrueColor
        }
        _ => Depth::Ansi256,
    }
}

/// The levels of the xterm 256-color cube (colors 16-231).
const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

fn dist(a: Rgb, b: Rgb) -> u32 {
    let d = |x: u8, y: u8| (i32::from(x) - i32::from(y)).pow(2) as u32;
    d(a.0, b.0) + d(a.1, b.1) + d(a.2, b.2)
}

/// The xterm 256 color nearest `c`: from the 6x6x6 cube or the gray ramp
/// (232-255). The 16 system colors are skipped, since each terminal
/// redefines them.
pub fn ansi256(c: Rgb) -> u8 {
    let level = |v: u8| {
        (0..CUBE.len())
            .min_by_key(|&i| (i32::from(CUBE[i]) - i32::from(v)).abs())
            .unwrap_or(0)
    };
    let (r, g, b) = (level(c.0), level(c.1), level(c.2));
    let cube = Rgb(CUBE[r], CUBE[g], CUBE[b]);
    let cube_index = 16 + 36 * r + 6 * g + b;
    let avg = (u32::from(c.0) + u32::from(c.1) + u32::from(c.2)) / 3;
    let step = (avg.saturating_sub(8) + 5) / 10;
    let gray_step = step.min(23) as u8;
    let v = 8 + 10 * gray_step;
    if dist(c, Rgb(v, v, v)) < dist(c, cube) {
        232 + gray_step
    } else {
        cube_index as u8
    }
}

/// A theme at a terminal's depth: what styled text is drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub theme: &'static Theme,
    pub depth: Depth,
}

impl Palette {
    /// The SGR parameters for `c` as the foreground (`38`) or background
    /// (`48`), without the `ESC [` and `m`.
    fn color(&self, layer: u8, c: Rgb) -> String {
        match self.depth {
            Depth::TrueColor => format!("{layer};2;{};{};{}", c.0, c.1, c.2),
            Depth::Ansi256 => format!("{layer};5;{}", ansi256(c)),
        }
    }

    pub fn fg(&self, c: Rgb) -> String {
        self.color(38, c)
    }

    pub fn bg(&self, c: Rgb) -> String {
        self.color(48, c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Rgb {
        let v = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).expect("hex");
        Rgb(v(1), v(3), v(5))
    }

    #[test]
    fn the_nearest_256_color_matches_the_codes_the_repl_used() {
        // The palette before themes, in 256 colors and their hex.
        for (code, h) in [
            (149, "#afd75f"),
            (245, "#8a8a8a"),
            (240, "#585858"),
            (117, "#87d7ff"),
            (236, "#303030"),
            (223, "#ffd7af"),
        ] {
            assert_eq!(ansi256(hex(h)), code, "{h}");
        }
        assert_eq!(ansi256(Rgb(0, 0, 0)), 16);
        assert_eq!(ansi256(Rgb(255, 255, 255)), 231);
        // A gray between cube levels goes to the ramp.
        assert_eq!(ansi256(Rgb(0x9a, 0x9a, 0x9a)), 247);
        assert_eq!(ansi256(INK.accent), 220);
    }

    #[test]
    fn colors_are_24_bit_only_where_the_terminal_says_so() {
        assert_eq!(depth(Some("truecolor")), Depth::TrueColor);
        assert_eq!(depth(Some("24bit")), Depth::TrueColor);
        assert_eq!(depth(Some("")), Depth::Ansi256);
        assert_eq!(depth(None), Depth::Ansi256);
        let p = Palette {
            theme: &INK,
            depth: Depth::TrueColor,
        };
        assert_eq!(p.fg(INK.accent), "38;2;255;212;0");
        assert_eq!(p.bg(INK.code_bg), "48;2;42;42;42");
        let p = Palette {
            depth: Depth::Ansi256,
            ..p
        };
        assert_eq!(p.fg(INK.accent), "38;5;220");
    }

    #[test]
    fn a_theme_is_found_by_name_and_an_unknown_one_is_an_error() {
        assert_eq!(named("ink"), Ok(&INK));
        assert_eq!(named(" Daybreak "), Ok(&DAYBREAK));
        assert_eq!(named("nightlight").map(|t| t.name), Ok("nightlight"));
        assert_eq!(THEMES[0].name, "ink");
        let e = named("dusk").unwrap_err();
        assert!(e.contains("ink, nightlight, daybreak"), "{e}");
    }

    /// WCAG relative luminance contrast.
    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let lum = |c: Rgb| {
            let ch = |v: u8| {
                let v = f64::from(v) / 255.0;
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * ch(c.0) + 0.7152 * ch(c.1) + 0.0722 * ch(c.2)
        };
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn text_stays_readable_on_the_bands_the_gutter_view_paints() {
        for t in THEMES {
            for (what, fg, bg, floor) in [
                ("accent on you", t.accent, t.you_bg, 4.5),
                ("ok on add", t.ok, t.add_bg, 4.5),
                ("err on del", t.err, t.del_bg, 4.5),
                ("dim on code", t.dim, t.code_bg, 4.5),
            ] {
                let r = contrast(fg, bg);
                assert!(r >= floor, "{} {what}: {r:.2}", t.name);
            }
        }
    }

    #[test]
    fn every_role_is_readable_on_the_background_its_theme_is_for() {
        let backgrounds = [
            (&INK, Rgb(0, 0, 0)),
            (&NIGHTLIGHT, hex("#10141f")),
            (&DAYBREAK, hex("#faf7f0")),
        ];
        for (t, bg) in backgrounds {
            for (role, c, floor) in [
                ("accent", t.accent, 4.5),
                ("dim", t.dim, 4.5),
                ("faint", t.faint, 3.0),
                ("ok", t.ok, 4.5),
                ("err", t.err, 4.5),
                ("warn", t.warn, 4.5),
                ("heading", t.heading, 4.5),
            ] {
                let r = contrast(c, bg);
                assert!(r >= floor, "{} {role}: {r:.2}", t.name);
            }
            let r = contrast(t.code_fg, t.code_bg);
            assert!(r >= 4.5, "{} code: {r:.2}", t.name);
        }
    }
}
