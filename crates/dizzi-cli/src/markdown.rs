//! Inline markdown in the model's answers, as the REPL shows it at a color
//! terminal: `**bold**`, `` `code` `` as a highlighted span, and links
//! (bare `http(s)://` URLs, `<url>` and `[text](url)`) as hyperlinks. Pure.
//!
//! Only what a line says on its own is read: a marker without its partner
//! on the same line stays as it was typed, so nothing is ever hidden that
//! the model meant literally. Code fences are the wrapper's business and
//! never reach here.

use crate::focus::Style;

/// The styled spans `line` shows as, markers removed. A link's span holds
/// the URL itself, so the URL stays visible where the terminal cannot open
/// hyperlinks.
pub fn spans(line: &str) -> Vec<(Style, String)> {
    let c: Vec<char> = line.chars().collect();
    let mut out: Vec<(Style, String)> = Vec::new();
    let push = |out: &mut Vec<(Style, String)>, style: Style, s: &str| {
        if s.is_empty() {
            return;
        }
        match out.last_mut() {
            Some((st, t)) if *st == style => t.push_str(s),
            _ => out.push((style, s.to_string())),
        }
    };
    let mut bold = false;
    let mut i = 0;
    while i < c.len() {
        let text = if bold { Style::Bold } else { Style::Plain };
        // A code span: a run of backticks closed by a run of the same length.
        if c[i] == '`' {
            let n = run(&c, i, '`');
            if let Some(close) = find_run(&c, i + n, '`', n) {
                let inner: String = c[i + n..close].iter().collect();
                let inner = match inner.strip_prefix(' ').and_then(|s| s.strip_suffix(' ')) {
                    Some(s) if !s.trim().is_empty() => s.to_string(),
                    _ => inner,
                };
                push(&mut out, Style::Code, &inner);
                i = close + n;
                continue;
            }
            push(&mut out, text, &"`".repeat(n));
            i += n;
            continue;
        }
        if c[i] == '*' && c.get(i + 1) == Some(&'*') {
            let before = i.checked_sub(1).map(|j| c[j]);
            let after = c.get(i + 2).copied();
            if bold && before.is_some_and(|b| !b.is_whitespace()) {
                bold = false;
                i += 2;
                continue;
            }
            if !bold && after.is_some_and(|a| !a.is_whitespace()) && closes_bold(&c, i + 2) {
                bold = true;
                i += 2;
                continue;
            }
        }
        if c[i] == '[' {
            if let Some((label, url, end)) = md_link(&c, i) {
                if label == url {
                    push(&mut out, Style::Link, &url);
                } else {
                    push(&mut out, text, &label);
                    push(&mut out, text, " (");
                    push(&mut out, Style::Link, &url);
                    push(&mut out, text, ")");
                }
                i = end;
                continue;
            }
        }
        if c[i] == '<' {
            if let Some(end) = c[i + 1..].iter().position(|&x| x == '>').map(|p| i + 1 + p) {
                let inner: String = c[i + 1..end].iter().collect();
                if is_url_start(&inner)
                    && url_len(&inner.chars().collect::<Vec<_>>(), 0) == inner.chars().count()
                {
                    push(&mut out, Style::Link, &inner);
                    i = end + 1;
                    continue;
                }
            }
        }
        let boundary = i == 0 || !c[i - 1].is_alphanumeric();
        if let Some(scheme) = boundary.then(|| scheme_len(&c, i)).flatten() {
            let n = url_len(&c, i);
            if n > scheme {
                let url: String = c[i..i + n].iter().collect();
                push(&mut out, Style::Link, &url);
                i += n;
                continue;
            }
        }
        let mut buf = [0u8; 4];
        push(&mut out, text, c[i].encode_utf8(&mut buf));
        i += 1;
    }
    out
}

/// The line as text with its markers removed (for the live box).
pub fn plain(line: &str) -> String {
    spans(line).into_iter().map(|(_, s)| s).collect()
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

/// Whether a `**` after `from` closes a bold span: not after whitespace,
/// and not inside a code span.
fn closes_bold(c: &[char], from: usize) -> bool {
    let mut j = from;
    while j + 1 < c.len() {
        if c[j] == '`' {
            let n = run(c, j, '`');
            match find_run(c, j + n, '`', n) {
                Some(close) => j = close + n,
                None => j += n,
            }
            continue;
        }
        if c[j] == '*' && c[j + 1] == '*' && !c[j - 1].is_whitespace() {
            return true;
        }
        j += 1;
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;
    use Style::{Bold, Code, Link, Plain};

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
}
