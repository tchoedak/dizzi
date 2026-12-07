//! What a turn shows the human, as events. How they look is the view's:
//! `Plain` writes them as lines (a pipe, a test, `-p` into a file); the CLI's
//! terminal view draws them in a live box.

use std::io::Write;

use serde_json::Value;

use crate::tools::Outcome;

/// Characters of a call's input or error echoed in one line.
pub const ECHO_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A piece of a text block, as it streams.
    Text(String),
    /// The model started thinking (the thinking itself is not shown).
    Thinking,
    /// The model started writing a tool call.
    Calling(String),
    /// A call the API ran itself (a web search or fetch): its name and what
    /// it searched or fetched.
    ServerCall { name: String, what: String },
    /// The stream broke and the request is being sent again.
    Retry(String),
    /// A model response ended.
    ResponseEnd,
    /// dizzi runs a call: the tool's name and its command or path.
    ToolStart { name: String, label: String },
    /// The call ended. `summary` is one short line of what it did
    /// (`+4 -2`, `38 passed`); `error` the first line of a failure.
    ToolEnd {
        ok: bool,
        summary: String,
        error: Option<String>,
    },
    /// A line from dizzi itself (the gate, a nap, an interrupt).
    Note(String),
}

pub trait View: Send {
    fn show(&mut self, e: Event);
}

/// Each event as text: streamed text as it arrives, everything else as a
/// line of its own.
pub struct Plain {
    out: Box<dyn Write + Send>,
    /// Text left the cursor mid-line.
    open_line: bool,
}

impl Plain {
    pub fn new(out: Box<dyn Write + Send>) -> Self {
        Self {
            out,
            open_line: false,
        }
    }

    fn line(&mut self, l: &str) {
        if self.open_line {
            let _ = writeln!(self.out);
            self.open_line = false;
        }
        let _ = writeln!(self.out, "{l}");
    }
}

impl View for Plain {
    fn show(&mut self, e: Event) {
        match e {
            Event::Text(t) => {
                let _ = write!(self.out, "{t}");
                self.open_line = !t.is_empty() || self.open_line;
            }
            // Text blocks in a row (an answer with citations is several) run
            // on as one; whatever comes next starts its own line.
            Event::ServerCall { name, what } => self.line(&format!(
                "  · {name} {}",
                what.chars().take(ECHO_CHARS).collect::<String>()
            )),
            Event::Thinking => self.line("[thinking]"),
            Event::Calling(name) => self.line(&format!("[tool: {name}]")),
            Event::Retry(why) => self.line(&format!(
                "[dizzi: the response stream broke ({why}); sending the request again]"
            )),
            Event::ResponseEnd => {
                if self.open_line {
                    let _ = writeln!(self.out);
                    self.open_line = false;
                }
            }
            Event::ToolStart { name, label } => self.line(&format!("  · {name} {label}")),
            Event::ToolEnd { error, .. } => {
                if let Some(e) = error {
                    self.line(&format!("    [error] {e}"));
                }
            }
            Event::Note(n) => self.line(&n),
        }
        let _ = self.out.flush();
    }
}

fn lines(s: &str) -> usize {
    s.lines().count()
}

/// The last line of output with something on it, cut to `max` characters.
/// The loop's own trailer (`[exit 0]`, `[killed ...]`) is not output.
fn last_line(s: &str, max: usize) -> Option<String> {
    let s = match s.rfind("[exit ") {
        Some(i) if !s[i..].contains('\n') && s.ends_with(']') => &s[..i],
        _ => s,
    };
    s.lines()
        .rev()
        // A progress bar redraws its line with `\r`; the last draw counts.
        .map(|l| l.rsplit('\r').next().unwrap_or(l).trim())
        .find(|l| !l.is_empty() && !l.starts_with("[killed"))
        .map(|l| l.chars().take(max).collect())
}

/// One short line of what a finished call did.
pub fn summary(name: &str, input: &Value, o: &Outcome) -> String {
    let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("");
    if o.is_error && name != "bash" {
        return String::new();
    }
    match name {
        "edit_file" => format!("+{} -{}", lines(s("new_string")), lines(s("old_string"))),
        "write_file" => format!("+{}", lines(s("content"))),
        "read_file" => match lines(&o.content) {
            1 => "1 line".into(),
            n => format!("{n} lines"),
        },
        "bash" => {
            let last = last_line(&o.content, 60);
            match (o.is_error, o.exit_code) {
                (false, _) => last.unwrap_or_else(|| "exit 0".into()),
                (true, Some(c)) => match last {
                    Some(l) => format!("exit {c} · {l}"),
                    None => format!("exit {c}"),
                },
                (true, None) => last.unwrap_or_else(|| "failed".into()),
            }
        }
        _ => String::new(),
    }
}

/// The first line of a failed call's output, for the human.
pub fn first_error(o: &Outcome) -> Option<String> {
    o.is_error.then(|| {
        o.content
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or_default()
            .chars()
            .take(ECHO_CHARS)
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;

    fn outcome(content: &str, is_error: bool, exit_code: Option<i32>) -> Outcome {
        Outcome {
            content: content.into(),
            is_error,
            exit_code,
            timed_out: false,
            interrupted: false,
            background: Vec::new(),
            host_tool: String::new(),
            host_input: json!({}),
        }
    }

    #[test]
    fn a_call_is_summed_up_in_a_few_characters() {
        let ok = outcome("", false, Some(0));
        let edit = json!({"old_string": "a\nb", "new_string": "a\nb\nc\nd"});
        assert_eq!(summary("edit_file", &edit, &ok), "+4 -2");
        let write = json!({"content": "x\ny\n"});
        assert_eq!(summary("write_file", &write, &ok), "+2");
        let read = outcome("1\tfn a()\n2\t}\n", false, None);
        assert_eq!(summary("read_file", &json!({}), &read), "2 lines");
        let run = outcome(
            ".....\r[50%]\r[100%]\n\n38 passed in 2.4s\n[exit 0]",
            false,
            Some(0),
        );
        assert_eq!(summary("bash", &json!({}), &run), "38 passed in 2.4s");
        let failed = outcome(
            "E assert 1 == 2\n1 failed, 37 passed[exit 1]",
            true,
            Some(1),
        );
        assert_eq!(
            summary("bash", &json!({}), &failed),
            "exit 1 · 1 failed, 37 passed"
        );
        assert_eq!(
            summary("bash", &json!({}), &outcome("[exit 0]", false, Some(0))),
            "exit 0"
        );
        let killed = outcome("partial\n[killed after 5s]", true, None);
        assert_eq!(summary("bash", &json!({}), &killed), "partial");
        let missing = outcome("no such file: a.rs", true, None);
        assert_eq!(summary("read_file", &json!({}), &missing), "");
        assert_eq!(first_error(&missing).as_deref(), Some("no such file: a.rs"));
        assert_eq!(first_error(&ok), None);
    }

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_plain_view_runs_text_on_and_puts_the_rest_on_lines() {
        let buf = Buf::default();
        let mut v = Plain::new(Box::new(buf.clone()));
        for e in [
            Event::Thinking,
            Event::Text("Reading".into()),
            Event::Text(" it.".into()),
            Event::Calling("bash".into()),
            Event::ResponseEnd,
            Event::ToolStart {
                name: "bash".into(),
                label: "make test".into(),
            },
            Event::ToolEnd {
                ok: false,
                summary: "exit 2".into(),
                error: Some("make: no rule".into()),
            },
            Event::Text("Done.".into()),
            Event::ResponseEnd,
            Event::Note("dizzi: interrupted".into()),
        ] {
            v.show(e);
        }
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            out,
            "[thinking]\nReading it.\n[tool: bash]\n  · bash make test\n    [error] make: no rule\nDone.\ndizzi: interrupted\n"
        );
    }
}
