//! Markdown in the model's answers, as the REPL shows it at a color
//! terminal. Pure; laying blocks out at a width is `focus::answer`'s job.
//!
//! Inline (`spans`): emphasis (`*italic*`, `_italic_`, `**bold**`,
//! `***both***`, `~~struck~~`) paired as CommonMark pairs delimiter runs,
//! `` `code` `` as a highlighted span, backslash escapes, footnote
//! references as `[n]`, and links (bare `http(s)://` URLs, `<url>` and
//! `[text](url)`) as hyperlinks.
//!
//! Only what a line says on its own is read: a marker without its partner
//! on the same line stays as it was typed, so nothing is ever hidden that
//! the model meant literally. Stricter than CommonMark for the same
//! reason: `*` and `_` next to a `/` (paths, globs) and a single `*`
//! inside a word (`a*b*c`) stay as typed.
//!
//! Blocks (`blocks`): code fences, ATX headings, rules, quotes, list items
//! (`item`, `lists`) with task boxes, GFM tables and footnote definitions.
//! Code fences' contents are never read.

use crate::focus::{Em, Style};

/// The footnotes an answer defines, numbered in the order they first show
/// (reference or definition), as a preview numbers them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Notes(Vec<String>);

impl Notes {
    pub fn number(&self, label: &str) -> Option<usize> {
        self.0.iter().position(|l| l == label).map(|p| p + 1)
    }
}

/// The styled spans `line` shows as, markers removed. A link's span holds
/// the URL itself, so the URL stays visible where the terminal cannot open
/// hyperlinks.
pub fn spans(line: &str) -> Vec<(Style, String)> {
    spans_in(line, &Notes::default())
}

/// `spans`, with references to `notes` shown as their numbers.
pub fn spans_in(line: &str, notes: &Notes) -> Vec<(Style, String)> {
    let mut toks = tokens(line, notes);
    let em = emphasize(&mut toks);
    let mut out: Vec<(Style, String)> = Vec::new();
    let mut push = |style: Style, s: &str| {
        if s.is_empty() {
            return;
        }
        match out.last_mut() {
            Some((st, t)) if *st == style => t.push_str(s),
            _ => out.push((style, s.to_string())),
        }
    };
    for (tok, e) in toks.iter().zip(em) {
        let text = Style::text(e);
        match tok {
            Tok::Text(s) => push(text, s),
            Tok::Code(s) => push(Style::Code, s),
            Tok::Url(u) => push(Style::Link, u),
            Tok::Link(label, url) if label == url => push(Style::Link, url),
            Tok::Link(label, url) => {
                push(text, label);
                push(text, " (");
                push(Style::Link, url);
                push(text, ")");
            }
            Tok::Note(n) => push(Style::Dim, &format!("[{n}]")),
            Tok::Delim { ch, n, .. } => push(text, &ch.to_string().repeat(*n)),
        }
    }
    out
}

/// The line as text with its markers removed (for the live box).
pub fn plain(line: &str) -> String {
    spans(line).into_iter().map(|(_, s)| s).collect()
}

enum Tok {
    Text(String),
    Code(String),
    Url(String),
    Link(String, String),
    Note(usize),
    /// A run of `*` or `_`, or exactly `~~`: how many of it are still
    /// unpaired, how many it had, and whether it can open or close.
    Delim {
        ch: char,
        n: usize,
        had: usize,
        open: bool,
        close: bool,
    },
}

fn tokens(line: &str, notes: &Notes) -> Vec<Tok> {
    let c: Vec<char> = line.chars().collect();
    let mut out: Vec<Tok> = Vec::new();
    let text = |out: &mut Vec<Tok>, s: &str| match out.last_mut() {
        Some(Tok::Text(t)) => t.push_str(s),
        _ => out.push(Tok::Text(s.to_string())),
    };
    let mut i = 0;
    while i < c.len() {
        let x = c[i];
        // An escaped punctuation character is itself, never a marker.
        if x == '\\' && c.get(i + 1).is_some_and(char::is_ascii_punctuation) {
            text(&mut out, &c[i + 1].to_string());
            i += 2;
            continue;
        }
        // A code span: a run of backticks closed by a run of the same length.
        if x == '`' {
            let n = run(&c, i, '`');
            if let Some(close) = find_run(&c, i + n, '`', n) {
                let inner: String = c[i + n..close].iter().collect();
                let inner = match inner.strip_prefix(' ').and_then(|s| s.strip_suffix(' ')) {
                    Some(s) if !s.trim().is_empty() => s.to_string(),
                    _ => inner,
                };
                out.push(Tok::Code(inner));
                i = close + n;
            } else {
                text(&mut out, &"`".repeat(n));
                i += n;
            }
            continue;
        }
        if matches!(x, '*' | '_' | '~') {
            let n = run(&c, i, x);
            let (open, close) = flanks(&c, i, n);
            if (x != '~' || n == 2) && (open || close) {
                out.push(Tok::Delim {
                    ch: x,
                    n,
                    had: n,
                    open,
                    close,
                });
            } else {
                text(&mut out, &x.to_string().repeat(n));
            }
            i += n;
            continue;
        }
        if x == '[' {
            if let Some((n, end)) = note_ref(&c, i, notes) {
                out.push(Tok::Note(n));
                i = end;
                continue;
            }
            if let Some((label, url, end)) = md_link(&c, i) {
                out.push(Tok::Link(label, url));
                i = end;
                continue;
            }
        }
        if x == '<' {
            if let Some(end) = c[i + 1..].iter().position(|&x| x == '>').map(|p| i + 1 + p) {
                let inner: String = c[i + 1..end].iter().collect();
                if is_url_start(&inner)
                    && url_len(&inner.chars().collect::<Vec<_>>(), 0) == inner.chars().count()
                {
                    out.push(Tok::Url(inner));
                    i = end + 1;
                    continue;
                }
            }
        }
        let boundary = i == 0 || !c[i - 1].is_alphanumeric();
        if let Some(scheme) = boundary.then(|| scheme_len(&c, i)).flatten() {
            let n = url_len(&c, i);
            if n > scheme {
                out.push(Tok::Url(c[i..i + n].iter().collect()));
                i += n;
                continue;
            }
        }
        text(&mut out, &x.to_string());
        i += 1;
    }
    out
}

/// Whether the run of `n` delimiters at `i` can open and close emphasis:
/// CommonMark's flanking rules, plus the literal cases the module names.
fn flanks(c: &[char], i: usize, n: usize) -> (bool, bool) {
    let ch = c[i];
    let prev = i.checked_sub(1).map(|j| c[j]);
    let next = c.get(i + n).copied();
    let space = |x: Option<char>| x.map_or(true, char::is_whitespace);
    let punct = |x: Option<char>| x.is_some_and(|x| !x.is_alphanumeric() && !x.is_whitespace());
    let word = |x: Option<char>| x.is_some_and(char::is_alphanumeric);
    if ch != '~' && (prev == Some('/') || next == Some('/')) {
        return (false, false);
    }
    if ch == '*' && n == 1 && word(prev) && word(next) {
        return (false, false);
    }
    let left = !space(next) && (!punct(next) || space(prev) || punct(prev));
    let right = !space(prev) && (!punct(prev) || space(next) || punct(next));
    match ch {
        '_' => (
            left && (!right || punct(prev)),
            right && (!left || punct(next)),
        ),
        _ => (left, right),
    }
}

/// Pairs delimiter runs into emphasis (CommonMark's "process emphasis"):
/// each closer takes the nearest opener of its kind, two characters from
/// each when both have them (bold, or `~~`), else one (italic). What the
/// pairing leaves stays in `Tok::Delim`'s count, shown as typed. Returns
/// the emphasis each token is inside.
fn emphasize(toks: &mut [Tok]) -> Vec<Em> {
    let mut em = vec![Em::default(); toks.len()];
    let mut openers: Vec<usize> = Vec::new();
    for k in 0..toks.len() {
        let Tok::Delim {
            ch, open, close, ..
        } = toks[k]
        else {
            continue;
        };
        if close {
            while let Some(p) = openers.iter().rposition(|&j| pairs(&toks[j], &toks[k])) {
                let j = openers[p];
                let used = if ch == '~' || (left(&toks[j]) >= 2 && left(&toks[k]) >= 2) {
                    2
                } else {
                    1
                };
                take(&mut toks[j], used);
                take(&mut toks[k], used);
                for e in &mut em[j + 1..k] {
                    match (ch, used) {
                        ('~', _) => e.strike = true,
                        (_, 2) => e.bold = true,
                        _ => e.italic = true,
                    }
                }
                // Openers between the pair can no longer pair.
                openers.truncate(p + 1);
                if left(&toks[j]) == 0 {
                    openers.pop();
                }
                if left(&toks[k]) == 0 {
                    break;
                }
            }
        }
        if open && left(&toks[k]) > 0 {
            openers.push(k);
        }
    }
    em
}

fn left(t: &Tok) -> usize {
    match t {
        Tok::Delim { n, .. } => *n,
        _ => 0,
    }
}

fn take(t: &mut Tok, used: usize) {
    if let Tok::Delim { n, .. } = t {
        *n -= used;
    }
}

/// Whether opener `o` and closer `c` pair: the same character, both with
/// some left, and for `*` and `_` CommonMark's rule of 3 (`*a**b*` is not
/// `*a*` then `*b*`).
fn pairs(o: &Tok, c: &Tok) -> bool {
    let (
        Tok::Delim {
            ch: a,
            n: on,
            had: oh,
            close: o_close,
            ..
        },
        Tok::Delim {
            ch: b,
            n: cn,
            had: ch,
            open: c_open,
            ..
        },
    ) = (o, c)
    else {
        return false;
    };
    if a != b || *on == 0 || *cn == 0 {
        return false;
    }
    let three = (*o_close || *c_open) && (oh + ch) % 3 == 0 && !(oh % 3 == 0 && ch % 3 == 0);
    *a == '~' || !three
}

/// `[^label]` at `i`, for a label the answer defines: its number and
/// where it ends.
fn note_ref(c: &[char], i: usize, notes: &Notes) -> Option<(usize, usize)> {
    if c.get(i + 1) != Some(&'^') {
        return None;
    }
    let close = i + 2 + c[i + 2..].iter().position(|&x| x == ']')?;
    let label: String = c[i + 2..close].iter().collect();
    notes.number(&label).map(|n| (n, close + 1))
}

fn run(c: &[char], at: usize, ch: char) -> usize {
    c[at..].iter().take_while(|&&x| x == ch).count()
}

/// Where a run of exactly `n` of `ch` starts, from `from`.
fn find_run(c: &[char], from: usize, ch: char, n: usize) -> Option<usize> {
    let mut j = from;
    while j < c.len() {
        if c[j] == ch {
            let m = run(c, j, ch);
            if m == n {
                return Some(j);
            }
            j += m;
        } else {
            j += 1;
        }
    }
    None
}

fn is_url_start(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

/// The length of the `http://` or `https://` at `i`, if one is there.
fn scheme_len(c: &[char], i: usize) -> Option<usize> {
    let rest: String = c[i..c.len().min(i + 8)].iter().collect();
    if rest.starts_with("https://") {
        Some(8)
    } else if rest.starts_with("http://") {
        Some(7)
    } else {
        None
    }
}

/// How many characters of `c` from `i` are the URL: up to whitespace, a
/// quote, an angle bracket, a backtick or `**`; then without trailing
/// punctuation or a closing bracket it did not open.
fn url_len(c: &[char], i: usize) -> usize {
    let mut j = i;
    while j < c.len() {
        let x = c[j];
        if x.is_whitespace() || x.is_control() || "<>\"'`".contains(x) {
            break;
        }
        if x == '*' && c.get(j + 1) == Some(&'*') {
            break;
        }
        j += 1;
    }
    while let Some(&last) = c[i..j].last() {
        let opened = |o: char, cl: char| {
            let s = &c[i..j];
            s.iter().filter(|&&x| x == o).count() >= s.iter().filter(|&&x| x == cl).count()
        };
        let cut = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => !opened('(', ')'),
            ']' => !opened('[', ']'),
            _ => false,
        };
        if !cut {
            break;
        }
        j -= 1;
    }
    j - i
}

/// `[label](url)` at `i`: the label, the URL and where it ends.
fn md_link(c: &[char], i: usize) -> Option<(String, String, usize)> {
    let close = i + 1 + c[i + 1..].iter().position(|&x| x == ']')?;
    if c.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = close + 2 + c[close + 2..].iter().position(|&x| x == ')')?;
    let url: String = c[close + 2..end].iter().collect();
    let label: String = c[i + 1..close].iter().collect();
    let whole = url.chars().count() == url_len(&url.chars().collect::<Vec<_>>(), 0);
    (is_url_start(&url) && whole && !label.trim().is_empty()).then_some((label, url, end + 1))
}

/// A column's alignment, from a table's delimiter row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// A GFM table: a header row, a delimiter row, then rows up to a blank
/// line or a line with no `|`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table<'a> {
    pub align: Vec<Align>,
    /// The header row first; each cell as typed, trimmed.
    pub rows: Vec<Vec<&'a str>>,
    /// The table's lines as typed, for a terminal too narrow for it.
    pub lines: Vec<&'a str>,
}

/// What a line (or, for a table, a run of lines) of an answer is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block<'a> {
    /// A code fence line, ` ``` ` and its info string.
    Fence(&'a str),
    /// A line inside a code fence, never read.
    Code(&'a str),
    Heading {
        level: usize,
        text: &'a str,
    },
    /// A thematic break: `---`, `***`, `___`, `* * *`.
    Rule,
    Quote {
        depth: usize,
        text: &'a str,
    },
    /// A list item; `task` is `Some(done)` for `[ ]` and `[x]`, whose box
    /// is then not in `item.text`.
    Item {
        item: Item<'a>,
        at: Placed,
        task: Option<bool>,
    },
    /// A footnote definition, `[^label]: text`.
    Note {
        n: usize,
        text: &'a str,
    },
    Table(Table<'a>),
    Text(&'a str),
}

/// What each of `lines` is, a table taking all its lines, and the
/// footnotes they define.
pub fn blocks<'a>(lines: &[&'a str]) -> (Vec<Block<'a>>, Notes) {
    let fenced = fences(lines);
    let notes = notes(lines, &fenced);
    let placed = lists(lines);
    let mut out: Vec<Block> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        match fenced[i] {
            Fenced::No => {}
            Fenced::Inside => {
                out.push(Block::Code(line));
                i += 1;
                continue;
            }
            Fenced::Open | Fenced::Close => {
                out.push(Block::Fence(line));
                i += 1;
                continue;
            }
        }
        // `===` or `---` under a paragraph makes the paragraph a heading.
        if let Some(level) = underline(line) {
            let para = out
                .iter()
                .rev()
                .take_while(|b| matches!(b, Block::Text(l) if paragraph(l)))
                .count();
            if para > 0 {
                let from = out.len() - para;
                for b in &mut out[from..] {
                    if let Block::Text(l) = *b {
                        *b = Block::Heading {
                            level,
                            text: l.trim(),
                        };
                    }
                }
                i += 1;
                continue;
            }
        }
        if let Some(t) = table(&lines[i..]) {
            i += t.lines.len();
            out.push(Block::Table(t));
            continue;
        }
        let note = note_def(line).and_then(|(label, text)| Some((notes.number(label)?, text)));
        out.push(if let Some((level, text)) = heading(line) {
            Block::Heading { level, text }
        } else if is_rule(line) {
            Block::Rule
        } else if let (Some(at), Some(it)) = (placed[i], item(line)) {
            let (task, text) = task(it.text);
            Block::Item {
                item: Item { text, ..it },
                at,
                task,
            }
        } else if let Some((n, text)) = note {
            Block::Note { n, text }
        } else if let Some((depth, text)) = quote(line) {
            Block::Quote { depth, text }
        } else {
            Block::Text(line)
        });
        i += 1;
    }
    (out, notes)
}

/// What a line is to the code fences around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fenced {
    No,
    /// A fence that opens a block: 3 or more `` ` `` or `~`, then an info
    /// string (with no `` ` `` after backticks).
    Open,
    Inside,
    /// The fence that closes the block: the opener's character, at least
    /// as many, and nothing else.
    Close,
}

/// The fence a line opens with: its character and how many.
fn fence_open(line: &str) -> Option<(char, usize)> {
    let t = line.trim_start();
    let ch = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let n = t.chars().take_while(|&c| c == ch).count();
    (n >= 3 && !(ch == '`' && t[n..].contains('`'))).then_some((ch, n))
}

/// For each line, what it is to the code fences. A fence with no closer
/// runs to the end, as in CommonMark.
pub fn fences(lines: &[&str]) -> Vec<Fenced> {
    let mut open: Option<(char, usize)> = None;
    lines
        .iter()
        .map(|l| match open {
            Some((ch, n)) => {
                let t = l.trim();
                if t.len() >= n && t.chars().all(|c| c == ch) {
                    open = None;
                    Fenced::Close
                } else {
                    Fenced::Inside
                }
            }
            None => match fence_open(l) {
                Some(f) => {
                    open = Some(f);
                    Fenced::Open
                }
                None => Fenced::No,
            },
        })
        .collect()
}

/// A setext underline: `=`s for level 1, `-`s for level 2.
fn underline(line: &str) -> Option<usize> {
    let t = indent3(line)?.trim_end();
    let ch = t.chars().next()?;
    let level = match ch {
        '=' => 1,
        '-' => 2,
        _ => return None,
    };
    t.chars().all(|c| c == ch).then_some(level)
}

/// Whether a text line can be part of a paragraph a setext underline
/// makes a heading: not blank, not indented as code.
fn paragraph(line: &str) -> bool {
    !line.trim().is_empty() && indent3(line).is_some()
}

fn notes(lines: &[&str], fenced: &[Fenced]) -> Notes {
    let outside = || {
        lines
            .iter()
            .zip(fenced)
            .filter(|(_, f)| **f == Fenced::No)
            .map(|(l, _)| *l)
    };
    let defined: Vec<&str> = outside()
        .filter_map(|l| note_def(l).map(|(label, _)| label))
        .collect();
    let mut order: Vec<String> = Vec::new();
    for line in outside() {
        let mut rest = line;
        while let Some(p) = rest.find("[^") {
            rest = &rest[p + 2..];
            if let Some((label, _)) = rest.split_once(']') {
                if defined.contains(&label) && !order.iter().any(|o| o == label) {
                    order.push(label.to_string());
                }
            }
        }
    }
    Notes(order)
}

/// `line` past up to 3 spaces of indent; `None` at 4 or more, which
/// CommonMark reads as code.
fn indent3(line: &str) -> Option<&str> {
    let rest = line.trim_start_matches(' ');
    (line.len() - rest.len() <= 3).then_some(rest)
}

/// `# text` to `###### text`: the level and the text, without a closing
/// run of `#`s.
fn heading(line: &str) -> Option<(usize, &str)> {
    let rest = indent3(line)?;
    let level = rest.bytes().take_while(|&b| b == b'#').count();
    let text = &rest[level..];
    if !(1..=6).contains(&level) || !(text.is_empty() || text.starts_with([' ', '\t'])) {
        return None;
    }
    let text = text.trim();
    let open = text.trim_end_matches('#');
    Some((
        level,
        if open.is_empty() || open.ends_with([' ', '\t']) {
            open.trim_end()
        } else {
            text
        },
    ))
}

/// A thematic break: 3 or more of one of `-`, `*`, `_`, spaces between.
pub fn is_rule(line: &str) -> bool {
    let Some(rest) = indent3(line) else {
        return false;
    };
    let mut marks = rest.chars().filter(|c| !matches!(c, ' ' | '\t'));
    let Some(first) = marks.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && marks.clone().all(|c| c == first) && marks.count() >= 2
}

/// `> text`, `> > text`: how deep and the text.
fn quote(line: &str) -> Option<(usize, &str)> {
    let mut rest = indent3(line)?;
    let mut depth = 0;
    while let Some(r) = rest.strip_prefix('>') {
        depth += 1;
        rest = r.strip_prefix(' ').unwrap_or(r);
        let deeper = rest.trim_start_matches(' ');
        if deeper.starts_with('>') {
            rest = deeper;
        }
    }
    (depth > 0).then_some((depth, rest))
}

/// `[^label]: text`: the label and the text.
fn note_def(line: &str) -> Option<(&str, &str)> {
    let rest = indent3(line)?.strip_prefix("[^")?;
    let (label, text) = rest.split_once("]:")?;
    let ok = !label.is_empty() && !label.contains(|c: char| c.is_whitespace() || c == '[');
    ok.then_some((label, text.trim()))
}

/// A list item's text past a task box: `[ ]` open, `[x]` done.
fn task(text: &str) -> (Option<bool>, &str) {
    let done = match text.get(..3) {
        Some("[ ]") => false,
        Some("[x]" | "[X]") => true,
        _ => return (None, text),
    };
    match &text[3..] {
        "" => (Some(done), ""),
        rest if rest.starts_with(' ') => (Some(done), &rest[1..]),
        _ => (None, text),
    }
}

/// The table starting at `lines[0]`, if there is one.
fn table<'a>(lines: &[&'a str]) -> Option<Table<'a>> {
    indent3(lines[0])?;
    let head = cells(lines[0])?;
    let align = delimiter_row(lines.get(1)?)?;
    if align.len() != head.len() {
        return None;
    }
    let mut rows = vec![head];
    let mut n = 2;
    while let Some(line) = lines.get(n) {
        if line.trim().is_empty() || fence_open(line).is_some() {
            break;
        }
        let Some(row) = cells(line) else { break };
        rows.push(row);
        n += 1;
    }
    Some(Table {
        align,
        rows,
        lines: lines[..n].to_vec(),
    })
}

/// A table row's cells, trimmed: split at each `|` that is not escaped and
/// not in a code span, without the outer pipes. `None` if it has no `|`.
fn cells(line: &str) -> Option<Vec<&str>> {
    let t = line.trim();
    let b = t.as_bytes();
    let mut cuts = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'`' => {
                let n = b[i..].iter().take_while(|&&x| x == b'`').count();
                let mut j = i + n;
                i += n;
                while j < b.len() {
                    let m = b[j..].iter().take_while(|&&x| x == b'`').count();
                    if m == n {
                        i = j + n;
                        break;
                    }
                    j += m.max(1);
                }
            }
            b'|' => {
                cuts.push(i);
                i += 1;
            }
            _ => i += 1,
        }
    }
    if cuts.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut start = 0;
    for &c in &cuts {
        out.push(t[start..c].trim());
        start = c + 1;
    }
    out.push(t[start..].trim());
    if cuts.last() == Some(&(t.len() - 1)) {
        out.pop();
    }
    if cuts[0] == 0 {
        out.remove(0);
    }
    (!out.is_empty()).then_some(out)
}

/// `| :-- | :-: | --: |`: each column's alignment.
fn delimiter_row(line: &str) -> Option<Vec<Align>> {
    cells(line)?
        .iter()
        .map(|c| {
            let dashes = c.trim_matches(':');
            let ok = !dashes.is_empty() && dashes.bytes().all(|b| b == b'-');
            ok.then_some(match (c.starts_with(':'), c.ends_with(':')) {
                (true, true) => Align::Center,
                (false, true) => Align::Right,
                _ => Align::Left,
            })
        })
        .collect()
}

/// A list item: `lead` spaces, a marker (`-`, `*`, `+`, `12.` or `12)`),
/// a space, then the item's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item<'a> {
    pub lead: usize,
    /// The marker as typed.
    pub marker: &'a str,
    pub text: &'a str,
}

impl Item<'_> {
    pub fn ordered(&self) -> bool {
        !matches!(self.marker, "-" | "*" | "+")
    }
}

/// `line` as a list item, if it is one. An ordered marker is 1 to 9 digits
/// then `.` or `)`, as in CommonMark, so `3.14` and `1.5x` are not items;
/// a rule (`* * *`) is not one either.
pub fn item(line: &str) -> Option<Item<'_>> {
    if is_rule(line) {
        return None;
    }
    let rest = line.trim_start_matches(' ');
    let lead = line.len() - rest.len();
    let (marker, text) = rest.split_once(' ').unwrap_or((rest, ""));
    let bullet = matches!(marker, "-" | "*" | "+");
    let ordered = (2..=10).contains(&marker.len())
        && marker.ends_with(['.', ')'])
        && marker[..marker.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit());
    (bullet || ordered).then_some(Item { lead, marker, text })
}

/// Where a list item sits among the lines around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    /// 0 for a top-level item, 1 for one nested under it, and so on.
    pub depth: usize,
    /// Columns before an ordered marker that right-align it with the
    /// widest number in its list (` 9.` over `10.`); 0 for bullets.
    pub pad: usize,
}

/// For each of `lines`, where it sits if it is a list item outside a code
/// fence. A list runs across blank lines and text indented under its
/// items; text at or left of an item's indent ends that item's list.
pub fn lists(lines: &[&str]) -> Vec<Option<Placed>> {
    let mut out = vec![None; lines.len()];
    // The indents of the items still open, outermost first.
    let mut open: Vec<usize> = Vec::new();
    // Ordered lists still open, by indent: their items' lines and widths.
    let mut runs: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
    let mut ended: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut end = |runs: &mut Vec<(usize, Vec<(usize, usize)>)>, gone: &dyn Fn(usize) -> bool| {
        let (g, keep): (Vec<_>, Vec<_>) = runs.drain(..).partition(|(l, _)| gone(*l));
        *runs = keep;
        ended.extend(g.into_iter().map(|(_, v)| v));
    };
    let fenced = fences(lines);
    for (i, line) in lines.iter().enumerate() {
        if matches!(fenced[i], Fenced::Inside | Fenced::Close) || line.trim().is_empty() {
            continue;
        }
        let lead = line.len() - line.trim_start_matches(' ').len();
        let Some(it) = item(line).filter(|_| fenced[i] == Fenced::No) else {
            open.retain(|&l| l < lead);
            end(&mut runs, &|l| l >= lead);
            continue;
        };
        open.retain(|&l| l <= lead);
        if open.last() != Some(&lead) {
            open.push(lead);
        }
        out[i] = Some(Placed {
            depth: open.len() - 1,
            pad: 0,
        });
        let ordered = it.ordered();
        end(&mut runs, &|l| l > lead || (l == lead && !ordered));
        if ordered {
            let w = (i, it.marker.len());
            match runs.iter_mut().find(|(l, _)| *l == lead) {
                Some((_, run)) => run.push(w),
                None => runs.push((lead, vec![w])),
            }
        }
    }
    ended.extend(runs.into_iter().map(|(_, v)| v));
    for run in ended {
        let widest = run.iter().map(|&(_, w)| w).max().unwrap_or(0);
        for (i, w) in run {
            if let Some(p) = &mut out[i] {
                p.pad = widest - w;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use Style::{Bold, Code, Dim, Link, Plain};

    fn em(bold: bool, italic: bool, strike: bool) -> Style {
        Style::text(Em {
            bold,
            italic,
            strike,
        })
    }

    fn s(v: &[(Style, &str)]) -> Vec<(Style, String)> {
        v.iter().map(|(st, t)| (*st, t.to_string())).collect()
    }

    #[test]
    fn bold_and_code_lose_their_markers() {
        assert_eq!(
            spans("a **bold** and `code` here"),
            s(&[
                (Plain, "a "),
                (Bold, "bold"),
                (Plain, " and "),
                (Code, "code"),
                (Plain, " here")
            ])
        );
        assert_eq!(spans("**`x`** y"), s(&[(Code, "x"), (Plain, " y")]));
        assert_eq!(
            spans("**see `a**b` too**"),
            s(&[(Bold, "see "), (Code, "a**b"), (Bold, " too")])
        );
        assert_eq!(spans("``a`b`` c"), s(&[(Code, "a`b"), (Plain, " c")]));
        assert_eq!(spans("`` `x` ``"), s(&[(Code, "`x`")]));
    }

    #[test]
    fn markers_without_a_partner_stay_as_typed() {
        for raw in [
            "2 ** 3 = 8",
            "**unclosed bold",
            "a `stray backtick",
            "x ** y **",
            "glob src/**/*.rs",
        ] {
            assert_eq!(plain(raw), raw, "{raw}");
        }
        assert_eq!(spans("**a**"), s(&[(Bold, "a")]));
    }

    #[test]
    fn urls_become_links_without_their_punctuation() {
        assert_eq!(
            spans("see https://example.com/a?b=1."),
            s(&[
                (Plain, "see "),
                (Link, "https://example.com/a?b=1"),
                (Plain, ".")
            ])
        );
        assert_eq!(
            spans("(docs: https://ex.com/x)"),
            s(&[(Plain, "(docs: "), (Link, "https://ex.com/x"), (Plain, ")")])
        );
        assert_eq!(
            spans("https://en.wikipedia.org/wiki/Foo_(bar)")[0],
            (Link, "https://en.wikipedia.org/wiki/Foo_(bar)".into())
        );
        assert_eq!(spans("**https://ex.com**"), s(&[(Link, "https://ex.com")]));
        assert_eq!(
            spans("<https://ex.com/a>"),
            s(&[(Link, "https://ex.com/a")])
        );
        assert_eq!(
            spans("[the docs](https://ex.com/d) now"),
            s(&[
                (Plain, "the docs ("),
                (Link, "https://ex.com/d"),
                (Plain, ") now")
            ])
        );
        assert_eq!(
            spans("[https://ex.com](https://ex.com)"),
            s(&[(Link, "https://ex.com")])
        );
        // Not links: inside code, mid-word, a bare scheme.
        assert_eq!(spans("`https://ex.com`"), s(&[(Code, "https://ex.com")]));
        assert_eq!(plain("xhttps://ex.com"), "xhttps://ex.com");
        assert!(spans("xhttps://ex.com").iter().all(|(st, _)| *st == Plain));
        assert!(spans("https:// alone").iter().all(|(st, _)| *st == Plain));
    }

    #[test]
    fn emphasis_pairs_like_commonmark() {
        let it = em(false, true, false);
        assert_eq!(
            spans("an *it* word"),
            s(&[(Plain, "an "), (it, "it"), (Plain, " word")])
        );
        assert_eq!(spans("_it_"), s(&[(it, "it")]));
        assert_eq!(spans("***both***"), s(&[(em(true, true, false), "both")]));
        assert_eq!(spans("~~gone~~"), s(&[(em(false, false, true), "gone")]));
        assert_eq!(
            spans("**b *i* b**"),
            s(&[(Bold, "b "), (em(true, true, false), "i"), (Bold, " b")])
        );
        assert_eq!(spans("~~**x**~~"), s(&[(em(true, false, true), "x")]));
        // A run left over after pairing shows as typed.
        assert_eq!(spans("***a*"), s(&[(Plain, "**"), (it, "a")]));
        assert_eq!(spans("**a*"), s(&[(Plain, "*"), (it, "a")]));
    }

    #[test]
    fn markers_meant_literally_stay_as_typed() {
        for raw in [
            "snake_case_name",
            "a*b*c and x*y",
            "src/*/foo/*.rs",
            "~/path and ~5 and ~~~",
            "2 * 3 * 4",
            "_ alone _",
            "a ~~ b ~~",
            "C:\\Users\\me",
            "[^undefined]",
        ] {
            assert_eq!(plain(raw), raw, "{raw}");
            assert!(spans(raw).iter().all(|(st, _)| *st == Plain), "{raw}");
        }
    }

    #[test]
    fn escapes_are_their_character_and_never_a_marker() {
        assert_eq!(spans("\\*not\\*"), s(&[(Plain, "*not*")]));
        assert_eq!(spans("\\`x\\`"), s(&[(Plain, "`x`")]));
        assert_eq!(
            spans("\\**b**"),
            s(&[(Plain, "*"), (em(false, true, false), "b"), (Plain, "*")])
        );
        // Not inside code.
        assert_eq!(spans("`a\\*b`"), s(&[(Code, "a\\*b")]));
    }

    #[test]
    fn blocks_read_headings_rules_quotes_tasks_notes_and_tables() {
        let lines = [
            "# One #",
            "####### seven",
            "#tag",
            "  ## Two ##",
            "- - -",
            "> > deep",
            "- [x] done",
            "- [y] not a task",
            "see[^n]",
            "[^n]: the note",
            "```",
            "# not a heading",
            "| not | a table |",
            "|---|---|",
            "```",
            "| a | b \\| c | `d|e` |",
            "|:-|-:|:-:|",
            "| 1 |",
            "no pipe ends it",
            "x | y",
            "--|--|--",
        ];
        let (b, notes) = blocks(&lines);
        assert_eq!(notes.number("n"), Some(1));
        let item = |text, task| {
            let it = item(lines[6]).unwrap();
            Block::Item {
                item: Item { text, ..it },
                at: Placed { depth: 0, pad: 0 },
                task,
            }
        };
        assert_eq!(
            b[0],
            Block::Heading {
                level: 1,
                text: "One"
            }
        );
        assert_eq!(b[1], Block::Text("####### seven"));
        assert_eq!(b[2], Block::Text("#tag"));
        assert_eq!(
            b[3],
            Block::Heading {
                level: 2,
                text: "Two"
            }
        );
        assert_eq!(b[4], Block::Rule);
        assert_eq!(
            b[5],
            Block::Quote {
                depth: 2,
                text: "deep"
            }
        );
        assert_eq!(b[6], item("done", Some(true)));
        assert_eq!(b[7], item("[y] not a task", None));
        assert_eq!(b[8], Block::Text("see[^n]"));
        assert_eq!(
            b[9],
            Block::Note {
                n: 1,
                text: "the note"
            }
        );
        assert_eq!(b[10], Block::Fence("```"));
        assert_eq!(b[11], Block::Code("# not a heading"));
        assert_eq!(b[12], Block::Code("| not | a table |"));
        assert_eq!(b[14], Block::Fence("```"));
        assert_eq!(
            b[15],
            Block::Table(Table {
                align: vec![Align::Left, Align::Right, Align::Center],
                rows: vec![vec!["a", "b \\| c", "`d|e`"], vec!["1"]],
                lines: lines[15..18].to_vec(),
            })
        );
        assert_eq!(b[16], Block::Text("no pipe ends it"));
        // The delimiter row must match the header's cells.
        assert_eq!(b[17], Block::Text("x | y"));
        assert_eq!(b.len(), 19);
        assert_eq!(
            spans_in("see[^n]", &notes),
            s(&[(Plain, "see"), (Dim, "[1]")])
        );
    }

    #[test]
    fn fences_close_on_their_own_kind_and_length() {
        use Fenced::{Close, Inside, Open};
        let lines = [
            "~~~ text", "```", "~~", "~~~~", "x", "````md", "```", "  ````  ", "``` a`b", "```",
        ];
        assert_eq!(
            fences(&lines),
            [
                Open,
                Inside,
                Inside,
                Close,
                Fenced::No,
                Open,
                Inside,
                Close,
                Fenced::No,
                Open
            ]
        );
        let (b, _) = blocks(&["~~~", "# not a heading", "| a | b |", "|---|---|"]);
        assert_eq!(
            b,
            [
                Block::Fence("~~~"),
                Block::Code("# not a heading"),
                Block::Code("| a | b |"),
                Block::Code("|---|---|")
            ]
        );
        // Items inside a `~~~` block are not a list's.
        assert_eq!(lists(&["~~~", "- raw", "~~~", "- item"])[1], None);
    }

    #[test]
    fn an_underline_makes_the_paragraph_above_a_heading() {
        let (b, _) = blocks(&[
            "Title",
            "=====",
            "two line",
            "  subtitle",
            "---",
            "",
            "---",
            "===",
            "- item",
            "---",
            "text",
            "- -",
            "    code-ish",
            "---",
        ]);
        let h = |level, text| Block::Heading { level, text };
        assert_eq!(
            b,
            [
                h(1, "Title"),
                h(2, "two line"),
                h(2, "subtitle"),
                Block::Text(""),
                Block::Rule,
                Block::Text("==="),
                b[6].clone(),
                Block::Rule,
                Block::Text("text"),
                b[9].clone(),
                Block::Text("    code-ish"),
                Block::Rule,
            ]
        );
        assert!(matches!(b[6], Block::Item { .. }), "{:?}", b[6]);
        assert!(matches!(b[9], Block::Item { .. }), "{:?}", b[9]);
    }

    #[test]
    fn lists_place_items_by_depth_and_align_numbers_per_list() {
        let at = |depth, pad| Some(Placed { depth, pad });
        let lines = [
            "1. a",
            "   ```",
            "   10. not an item",
            "   ```",
            "10. b",
            "- bullet ends it",
            "2. new list",
        ];
        assert_eq!(
            lists(&lines),
            [at(0, 1), None, None, None, at(0, 0), at(0, 0), at(0, 0)]
        );
        assert_eq!(item("12) x").map(|i| i.marker), Some("12)"));
        assert_eq!(item("  - x").map(|i| (i.lead, i.text)), Some((2, "x")));
        for not in [
            "**a** b",
            "--- ",
            "3.14",
            "1234567890. x",
            "-x",
            ".",
            "a. b",
        ] {
            assert_eq!(item(not), None, "{not}");
        }
    }
}
