//! What the last session ran with (`~/.dizzi/last.json`): its model,
//! effort and theme, so a new session starts where the last one left off.
//! Flags, `DIZZI_THEME` and a resumed session's own settings still win.
//!
//! A file that does not read is said out loud and then set aside: it holds
//! preferences, not state, so it never stops a run.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use dizzi_loop::api::{parse_model, Effort, Settings};
use serde::{Deserialize, Serialize};

pub const FILE: &str = "last.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Last {
    /// `provider:model`, as `/model` takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
}

impl Last {
    /// Parses the file's text. Pure.
    pub fn parse(text: &str) -> Result<Last> {
        Ok(serde_json::from_str(text)?)
    }

    /// The settings a new session starts on: these over the defaults. A
    /// model or effort that no longer parses is an error naming the file.
    pub fn settings(&self) -> Result<Settings> {
        let mut s = Settings::default();
        if let Some(m) = &self.model {
            let (provider, model) = parse_model(m).context(FILE)?;
            s.provider = provider;
            s.model = model;
        }
        if let Some(e) = &self.effort {
            s.effort = e.parse::<Effort>().context(FILE)?;
        }
        Ok(s)
    }

    /// Records `s`'s model and effort, keeping the theme.
    pub fn with_settings(mut self, s: &Settings) -> Last {
        self.model = Some(s.model_label());
        self.effort = Some(s.effort.as_str().to_string());
        self
    }
}

pub fn path(home: &Path) -> PathBuf {
    home.join(FILE)
}

/// The file, or nothing where there is none. A file that does not read is
/// an error the caller reports.
pub fn load(home: &Path) -> Result<Last> {
    let p = path(home);
    match std::fs::read_to_string(&p) {
        Ok(t) => Last::parse(&t).with_context(|| format!("read {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Last::default()),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

/// Writes the file whole: to a temporary file, then renamed over it, so a
/// crash never leaves half of it.
pub fn save(home: &Path, last: &Last) -> Result<()> {
    let p = path(home);
    let tmp = home.join(format!("{FILE}.tmp"));
    std::fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
    std::fs::write(&tmp, serde_json::to_string_pretty(last)? + "\n")
        .with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &p).with_context(|| format!("write {}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dizzi_loop::api::Provider;

    #[test]
    fn a_missing_file_is_the_defaults_and_a_saved_one_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), Last::default());
        let s = Settings {
            provider: "openai".parse::<Provider>().unwrap(),
            model: "gpt-x".into(),
            effort: Effort::Low,
            ..Settings::default()
        };
        let last = Last {
            theme: Some("daybreak".into()),
            ..Last::default()
        }
        .with_settings(&s);
        save(dir.path(), &last).unwrap();
        let back = load(dir.path()).unwrap();
        assert_eq!(back, last);
        let got = back.settings().unwrap();
        assert_eq!(
            (got.provider, got.model, got.effort),
            (s.provider, s.model, s.effort)
        );
    }

    #[test]
    fn a_file_that_does_not_read_is_an_error_not_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(path(dir.path()), "{not json").unwrap();
        assert!(load(dir.path()).is_err());
        let bad = Last {
            effort: Some("loud".into()),
            ..Last::default()
        };
        assert!(bad.settings().is_err());
    }

    #[test]
    fn nothing_recorded_is_the_default_settings() {
        assert_eq!(Last::default().settings().unwrap(), Settings::default());
    }
}
