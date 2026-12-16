//! Failover setup (docs/failover-setup.md): the wizard `/failover setup`
//! and the run-out stop open. Two doors: "Set up a chain for me" derives a
//! checked chain and asks one confirm; "Set up for a specific model" picks
//! the model the chain is for, then the fallback that follows it, one
//! entry per pass. Every refusal shown is `failover::refusal`'s own line,
//! consents (metered, the reviewer's family) default to No / Drop, and
//! nothing is written before the confirm. Entries are appended in place.
//!
//! Pure: `failover_term.rs` probes, writes and draws what `lines` returns.
//! Keys go in through `key`; what to do comes back as an `Effect`, and its
//! outcome comes back through `probed`, `resolved` and `wrote`.

use dizzi_loop::api::Settings;
use dizzi_loop::failover::{self, Appended, Billing, Candidate, Entry, Family, Now, Review};
use dizzi_loop::failover_setup::{self as rules, Proposal, Rank};

use crate::focus::{Line, Style};
use crate::guide::{heading, hint, input, menu, para, Key, WINDOW};

/// A model a provider listed, as a fallback would be taken.
#[derive(Debug, Clone)]
pub struct Offer {
    pub candidate: Candidate,
    /// Dollars per million output tokens, where known.
    pub out_price: Option<f64>,
}

impl Offer {
    pub fn label(&self) -> &str {
        &self.candidate.entry.model
    }
}

/// One provider's models, or why they could not be listed.
#[derive(Debug, Clone)]
pub struct Listed {
    pub provider: String,
    pub models: Result<Vec<Offer>, String>,
}

/// What the probe found (read-only): docs/failover-setup.md, step 1.
#[derive(Debug, Clone)]
pub struct Probe {
    pub providers: Vec<Listed>,
    pub review: Review,
    /// The chain already in the file.
    pub chain: Vec<Entry>,
    pub file_exists: bool,
    /// The model each recent session started on (30 days), or why the
    /// sessions could not be read.
    pub starts: Result<Vec<String>, String>,
    /// The last model used (`last.json`).
    pub last: Option<String>,
}

/// The session the wizard opened from.
#[derive(Debug, Clone)]
pub struct Session {
    pub settings: Settings,
    pub billing: Billing,
    pub context: u64,
    /// Models that ran out earlier this session.
    pub tried: Vec<String>,
    /// The model that just ran out, when the stop opened the wizard.
    pub ran_out: Option<String>,
    /// The chain's file as shown: `~/.dizzi/failover.toml`.
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    /// Build the offer for a typed `provider:model` and answer `resolved`.
    Resolve(String),
    /// Append these to the chain's file and answer `wrote`.
    Write(Vec<Appended>),
    /// The wizard is over.
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Door {
    Derive,
    Specific,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Door,
    /// A door was picked before the probe answered.
    Waiting(Door),
    /// The probe failed: its error, and the way out.
    Failed,
    // The specific-model wizard.
    Providers,
    Models,
    Followers,
    Type,
    Resolving,
    Metered,
    Family,
    Context,
    Confirm,
    Writing,
    After,
    // The derivation.
    Proposal,
    Consent(usize),
}

/// A proposed entry's metered consent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Consent {
    NotNeeded,
    Unanswered,
    Yes,
    /// Dropped: a derived chain never holds a metered target without its Yes.
    No,
}

/// A follower as its row shows it.
struct Row {
    offer: Offer,
    rank: Rank,
    /// A check no consent passes: the row cannot be picked.
    hard: Option<String>,
    family: Option<Family>,
    metered: bool,
    star: bool,
}

const DOOR: [(&str, &str); 3] = [
    (
        "Set up a chain for me",
        "dizzi derives it from what is set up; one confirm",
    ),
    (
        "Set up for a specific model",
        "pick the model, then what follows it",
    ),
    ("Not now", "add by hand later with /failover add"),
];

/// Rows of the dropped list shown before it is summed up.
const DROPPED_SHOWN: usize = 6;

pub struct Wizard {
    s: Session,
    probe: Option<Probe>,
    step: Step,
    at: usize,
    /// What is typed: a filter, a model or a context window.
    text: String,
    error: Option<String>,
    /// The source's provider, in the providers column.
    provider: usize,
    /// The model the chain is for: its label, settings and billing.
    source: Option<(String, Settings, Billing)>,
    follower: Option<Offer>,
    metered: bool,
    note: Option<String>,
    context: Option<u64>,
    /// The derivation's pool and its proposal.
    proposal: Option<(Vec<Candidate>, Proposal)>,
    /// Per proposed entry: the metered consent it needs, and the answer.
    consents: Vec<Consent>,
    /// What stays in the scrollback: one line per write.
    log: Vec<Line>,
    pub busy: Option<String>,
}

impl Wizard {
    pub fn new(s: Session) -> Wizard {
        Wizard {
            s,
            probe: None,
            step: Step::Door,
            at: 0,
            text: String::new(),
            error: None,
            provider: 0,
            source: None,
            follower: None,
            metered: false,
            note: None,
            context: None,
            proposal: None,
            consents: Vec::new(),
            log: Vec::new(),
            busy: None,
        }
    }

    fn go(&mut self, step: Step, at: usize) {
        self.step = step;
        self.at = at;
        self.error = None;
        self.text.clear();
    }

    /// The probe's answer: a door that waited on it opens now.
    pub fn probed(&mut self, p: Result<Probe, String>) {
        self.busy = None;
        match p {
            Ok(p) => {
                self.probe = Some(p);
                if let Step::Waiting(d) = self.step {
                    self.open(d);
                }
            }
            Err(e) => {
                self.go(Step::Failed, 0);
                self.error = Some(format!("could not look at what is set up: {e}"));
            }
        }
    }

    fn open(&mut self, d: Door) {
        match d {
            Door::Derive => self.derive(),
            Door::Specific => {
                let at = self.source_star().map_or(0, |(p, _)| p);
                self.provider = at;
                self.go(Step::Providers, at);
            }
        }
    }

    fn probe(&self) -> &Probe {
        self.probe
            .as_ref()
            .expect("a door opens only after the probe")
    }

    fn starts(&self) -> &[String] {
        self.probe().starts.as_deref().unwrap_or(&[])
    }

    /// Every listed model, by provider; the session's model is among them.
    fn offers(&self) -> impl Iterator<Item = &Offer> {
        self.probe()
            .providers
            .iter()
            .filter_map(|l| l.models.as_ref().ok())
            .flatten()
    }

    fn in_chain(&self, label: &str) -> bool {
        self.probe().chain.iter().any(|e| e.model == label)
    }

    // ---- the source ----

    fn labels(&self, p: usize) -> Vec<String> {
        match self.probe().providers.get(p).map(|l| &l.models) {
            Some(Ok(m)) => m.iter().map(|o| o.label().to_string()).collect(),
            _ => Vec::new(),
        }
    }

    /// The source ★ as (provider, model) over all listed models.
    fn source_star(&self) -> Option<(usize, usize)> {
        let all: Vec<String> = self.offers().map(|o| o.label().to_string()).collect();
        let i = rules::recommend_source(
            &all,
            self.s.ran_out.as_deref(),
            self.starts(),
            self.probe().last.as_deref(),
        )?;
        let mut seen = 0;
        for (p, l) in self.probe().providers.iter().enumerate() {
            let n = l.models.as_ref().map_or(0, |m| m.len());
            if i < seen + n {
                return Some((p, i - seen));
            }
            seen += n;
        }
        None
    }

    /// The models column of provider `p`, in the order shown, filtered by
    /// what is typed: indexes into its list.
    fn column(&self, p: usize) -> Vec<usize> {
        let labels = self.labels(p);
        let star = self
            .source_star()
            .filter(|(sp, _)| *sp == p)
            .map(|(_, m)| m);
        rules::usage_order(&labels, self.starts(), star)
            .into_iter()
            .filter(|&i| labels[i].contains(self.text.as_str()))
            .collect()
    }

    fn pick_source(&mut self, p: usize, m: usize) {
        let o = match &self.probe().providers[p].models {
            Ok(list) => list[m].clone(),
            Err(_) => return,
        };
        self.source = Some((
            o.label().to_string(),
            o.candidate.settings.clone(),
            o.candidate.billing,
        ));
        self.follower = None;
        let at = self.follower_star().unwrap_or(0);
        self.go(Step::Followers, at);
    }

    // ---- the follower ----

    fn now<'a>(&'a self, review: &'a Review) -> Now<'a> {
        let (current, billing) = match &self.source {
            Some((_, s, b)) => (s, *b),
            None => (&self.s.settings, self.s.billing),
        };
        Now {
            current,
            billing,
            context: self.s.context,
            tried: &self.s.tried,
            review,
        }
    }

    /// Every follower for the source, in the costs order: not the source,
    /// not what the chain already holds, nothing that is not for chat.
    fn rows(&self) -> Vec<Row> {
        let source = self.source.as_ref().map(|(l, _, _)| l.as_str());
        let pool: Vec<Offer> = self
            .offers()
            .filter(|o| Some(o.label()) != source && !self.in_chain(o.label()))
            .filter(|o| rules::for_chat(&o.candidate.settings.model))
            .cloned()
            .collect();
        let cands: Vec<Candidate> = pool.iter().map(|o| o.candidate.clone()).collect();
        let review = &self.probe().review;
        let now = self.now(review);
        let price = |c: &Candidate| {
            pool.iter()
                .find(|o| o.label() == c.entry.model)
                .and_then(|o| o.out_price)
        };
        let star = rules::recommend_fallback(&cands, &now, price);
        let off = Review::Off;
        let quiet = self.now(&off);
        rules::costs_order(&cands, &now, price)
            .into_iter()
            .map(|i| {
                let c = &cands[i];
                let family = match review {
                    Review::Family(f)
                        if failover::family(&c.settings.provider, &c.settings.model) == *f =>
                    {
                        Some(f.clone())
                    }
                    _ => None,
                };
                Row {
                    rank: rules::rank(c, &now),
                    hard: rules::refusal_with_consent(c, &quiet),
                    family,
                    metered: rules::needs_metered(c, &now),
                    star: star == Some(i),
                    offer: pool[i].clone(),
                }
            })
            .collect()
    }

    fn shown_rows(&self) -> Vec<Row> {
        self.rows()
            .into_iter()
            .filter(|r| r.offer.label().contains(self.text.as_str()))
            .collect()
    }

    fn follower_star(&self) -> Option<usize> {
        self.rows().iter().position(|r| r.star)
    }

    /// Takes `o` as the follower and asks what it needs.
    fn take(&mut self, o: Offer) {
        self.follower = Some(o);
        self.metered = false;
        self.note = None;
        self.context = None;
        self.next_question(Step::Followers);
    }

    /// The question after `done`, in the mockup's order: billing, the
    /// reviewer's family, the window, then the confirm.
    fn next_question(&mut self, done: Step) {
        let Some(o) = self.follower.clone() else {
            return;
        };
        let review = self.probe().review.clone();
        let now = self.now(&review);
        let order = [Step::Metered, Step::Family, Step::Context, Step::Confirm];
        let from = order.iter().position(|s| *s == done).map_or(0, |i| i + 1);
        for &step in &order[from..] {
            let ask = match step {
                Step::Metered => rules::needs_metered(&o.candidate, &now),
                Step::Family => matches!(&review, Review::Family(f)
                    if failover::family(&o.candidate.settings.provider, &o.candidate.settings.model) == *f),
                _ => true,
            };
            if ask {
                self.go(step, 0);
                return;
            }
        }
    }

    fn appended(&self) -> Option<Appended> {
        let o = self.follower.as_ref()?;
        Some(Appended {
            entry: Entry {
                model: o.label().to_string(),
                metered: self.metered,
                context: self.context,
            },
            note: self.note.clone(),
        })
    }

    /// The outcome of resolving a typed model.
    pub fn resolved(&mut self, r: Result<Offer, String>) {
        self.busy = None;
        match r {
            Ok(o) if self.in_chain(o.label()) => {
                self.go(Step::Type, 0);
                self.error = Some(format!("{} is already in the chain", o.label()));
            }
            Ok(o) if Some(o.label()) == self.source.as_ref().map(|s| s.0.as_str()) => {
                self.go(Step::Type, 0);
                self.error = Some(format!("{} is the model the chain is for", o.label()));
            }
            Ok(o) => {
                let review = Review::Off;
                match rules::refusal_with_consent(&o.candidate, &self.now(&review)) {
                    Some(why) => {
                        self.go(Step::Type, 0);
                        self.error = Some(format!("{} {why}", o.label()));
                    }
                    None => self.take(o),
                }
            }
            Err(e) => {
                self.go(Step::Type, 0);
                self.error = Some(e);
            }
        }
    }

    /// The outcome of a write.
    pub fn wrote(&mut self, r: Result<Vec<Entry>, String>) {
        self.busy = None;
        match r {
            Ok(chain) => {
                let n = chain.len();
                let what = match (&self.proposal, &self.source, &self.follower) {
                    // The first is what the next run-out takes; the rest
                    // are one /failover away, so the line fits a terminal.
                    (Some(_), _, _) => match chain.get(self.probe().chain.len()) {
                        Some(e) if n > 1 => format!("next {} · /failover lists all", e.model),
                        Some(e) => format!("next {}", e.model),
                        None => String::new(),
                    },
                    (None, Some((s, _, _)), Some(f)) => format!("{s} → {}", f.label()),
                    _ => String::new(),
                };
                self.log.push(
                    Line::new()
                        .push(Style::Green, "  ✓ ")
                        .push(Style::Dim, format!("{:<9}", "written"))
                        .push(
                            Style::Plain,
                            format!(
                                "{} · {n} fallback{} · {what}",
                                self.s.file,
                                if n == 1 { "" } else { "s" }
                            ),
                        ),
                );
                if let Some(p) = self.probe.as_mut() {
                    p.chain = chain;
                    p.file_exists = true;
                }
                if self.proposal.is_some() {
                    self.step = Step::Writing;
                    self.at = usize::MAX;
                } else {
                    self.follower = None;
                    self.go(Step::After, 0);
                }
            }
            Err(e) => {
                let back = if self.proposal.is_some() {
                    Step::Proposal
                } else {
                    Step::Confirm
                };
                self.go(back, 0);
                self.error = Some(format!("nothing was written: {e}"));
            }
        }
    }

    /// The write landed and the derivation is over.
    pub fn finished(&self) -> bool {
        self.step == Step::Writing && self.at == usize::MAX
    }

    // ---- the derivation ----

    fn derive(&mut self) {
        let ran_out = self.s.ran_out.is_some();
        let current = self.s.settings.model_label();
        let pool: Vec<Offer> = self
            .offers()
            .filter(|o| !self.in_chain(o.label()))
            // The session's model is the source; it is a refusal only when
            // it is what ran out.
            .filter(|o| ran_out || o.label() != current)
            .filter(|o| rules::for_chat(&o.candidate.settings.model))
            .cloned()
            .collect();
        let cands: Vec<Candidate> = pool.iter().map(|o| o.candidate.clone()).collect();
        let review = self.probe().review.clone();
        let now = self.now(&review);
        let p = rules::derive(&cands, &now, |c| {
            pool.iter()
                .find(|o| o.label() == c.entry.model)
                .and_then(|o| o.out_price)
        });
        self.consents = p
            .chain
            .iter()
            .map(|&i| {
                if rules::needs_metered(&cands[i], &now) {
                    Consent::Unanswered
                } else {
                    Consent::NotNeeded
                }
            })
            .collect();
        self.proposal = Some((cands, p));
        self.go(Step::Proposal, 0);
    }

    /// Proposed entries that wait on the metered consent, not yet given.
    fn unconsented(&self) -> Vec<usize> {
        (0..self.consents.len())
            .filter(|&k| self.consents[k] == Consent::Unanswered)
            .collect()
    }

    fn proposal_items(&self) -> Vec<(String, String)> {
        let Some((_, p)) = &self.proposal else {
            return Vec::new();
        };
        if p.chain.is_empty() {
            return vec![
                (
                    "Set up for a specific model".into(),
                    "pick the model, then what follows it".into(),
                ),
                ("Not now".into(), String::new()),
            ];
        }
        let waiting = self.unconsented();
        let writable = (0..p.chain.len())
            .filter(|&k| matches!(self.consents[k], Consent::NotNeeded | Consent::Yes))
            .count();
        let numbers = |ks: &[usize]| {
            ks.iter()
                .map(|k| (k + 1).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut items = Vec::new();
        if writable > 0 {
            let label = if waiting.is_empty() {
                "Write it".to_string()
            } else {
                format!("Write without entry {}", numbers(&waiting))
            };
            items.push((label, "nothing is written before this".into()));
        }
        if !waiting.is_empty() {
            items.push((
                format!("Answer for entry {}", numbers(&waiting)),
                "may it move you onto metered billing?".into(),
            ));
        }
        items.push(("Not now".into(), "writes nothing".into()));
        items
    }

    fn write_proposal(&mut self) -> Effect {
        let Some((cands, p)) = &self.proposal else {
            return Effect::None;
        };
        let added: Vec<Appended> = p
            .chain
            .iter()
            .zip(&self.consents)
            .filter(|(_, c)| matches!(c, Consent::NotNeeded | Consent::Yes))
            .map(|(&i, c)| Appended {
                entry: Entry {
                    model: cands[i].entry.model.clone(),
                    metered: *c == Consent::Yes,
                    context: None,
                },
                note: None,
            })
            .collect();
        if added.is_empty() {
            return Effect::None;
        }
        self.step = Step::Writing;
        self.busy = Some("writing ...".into());
        Effect::Write(added)
    }

    // ---- keys ----

    fn menu_len(&self) -> usize {
        match self.step {
            Step::Door => DOOR.len(),
            Step::Failed => 1,
            Step::Providers => self.probe().providers.len(),
            Step::Models => self.column(self.provider).len(),
            Step::Followers => self.shown_rows().len() + 1,
            Step::Metered | Step::Family => 2,
            Step::Confirm | Step::After => 3,
            Step::Proposal => self.proposal_items().len(),
            Step::Consent(_) => 2,
            _ => 0,
        }
    }

    fn edit(&mut self, k: &Key) -> bool {
        match k {
            Key::Char(c) if !c.is_control() => self.text.push(*c),
            Key::Paste(s) => self.text.extend(s.chars().filter(|c| !c.is_control())),
            Key::Backspace => {
                self.text.pop();
            }
            Key::Clear => self.text.clear(),
            _ => return false,
        }
        self.error = None;
        true
    }

    pub fn key(&mut self, k: Key) -> Effect {
        if k == Key::Interrupt {
            return Effect::Done;
        }
        if matches!(k, Key::Up | Key::Down) {
            let n = self.menu_len();
            if n > 0 {
                self.at = match k {
                    Key::Down => (self.at + 1) % n,
                    _ => (self.at + n - 1) % n,
                };
                self.error = None;
            }
            return Effect::None;
        }
        match self.step {
            Step::Door => match k {
                Key::Esc => Effect::Done,
                Key::Enter => {
                    let d = match self.at {
                        0 => Door::Derive,
                        1 => Door::Specific,
                        _ => return Effect::Done,
                    };
                    if self.probe.is_some() {
                        self.open(d);
                    } else {
                        self.step = Step::Waiting(d);
                        self.busy = Some("looking at what is set up ...".into());
                    }
                    Effect::None
                }
                _ => Effect::None,
            },
            Step::Waiting(_) => match k {
                Key::Esc => {
                    self.busy = None;
                    self.go(Step::Door, 0);
                    Effect::None
                }
                _ => Effect::None,
            },
            Step::Failed => match k {
                Key::Enter | Key::Esc => Effect::Done,
                _ => Effect::None,
            },
            Step::Providers => match k {
                Key::Esc => {
                    self.go(Step::Door, 1);
                    Effect::None
                }
                Key::Right => self.open_column(),
                Key::Enter => {
                    // Enter takes the ★ where this provider holds it, so the
                    // usual case is one key; otherwise it opens the column.
                    match self.source_star() {
                        Some((p, m)) if p == self.at => {
                            self.pick_source(p, m);
                            Effect::None
                        }
                        _ => self.open_column(),
                    }
                }
                _ => Effect::None,
            },
            Step::Models => match k {
                Key::Esc | Key::Left if self.text.is_empty() || k == Key::Left => {
                    let p = self.provider;
                    self.go(Step::Providers, p);
                    Effect::None
                }
                Key::Esc => {
                    self.text.clear();
                    self.at = 0;
                    Effect::None
                }
                Key::Enter => {
                    if let Some(&m) = self.column(self.provider).get(self.at) {
                        let p = self.provider;
                        self.pick_source(p, m);
                    }
                    Effect::None
                }
                k => {
                    if self.edit(&k) {
                        self.at = 0;
                    }
                    Effect::None
                }
            },
            Step::Followers => match k {
                Key::Esc if !self.text.is_empty() => {
                    self.text.clear();
                    self.at = self.follower_star().unwrap_or(0);
                    Effect::None
                }
                Key::Esc => {
                    self.source = None;
                    let p = self.provider;
                    self.go(Step::Providers, p);
                    Effect::None
                }
                Key::Enter => {
                    let rows = self.shown_rows();
                    match rows.into_iter().nth(self.at) {
                        None => {
                            self.go(Step::Type, 0);
                            Effect::None
                        }
                        Some(r) => match r.hard {
                            Some(why) => {
                                self.error =
                                    Some(format!("{} {why}: pick never takes it", r.offer.label()));
                                Effect::None
                            }
                            None => {
                                self.take(r.offer);
                                Effect::None
                            }
                        },
                    }
                }
                k => {
                    if self.edit(&k) {
                        self.at = 0;
                    }
                    Effect::None
                }
            },
            Step::Type => match k {
                Key::Esc => {
                    let at = self.follower_star().unwrap_or(0);
                    self.go(Step::Followers, at);
                    Effect::None
                }
                Key::Enter => match Entry::parse_args(self.text.trim()) {
                    Ok(e) if e.metered || e.context.is_some() => {
                        self.error = Some(
                            "name the model only; billing and the window are asked next".into(),
                        );
                        Effect::None
                    }
                    Ok(e) => {
                        self.step = Step::Resolving;
                        self.busy = Some(format!("checking {} ...", e.model));
                        Effect::Resolve(e.model)
                    }
                    Err(e) => {
                        self.error = Some(format!("{e:#}"));
                        Effect::None
                    }
                },
                k => {
                    self.edit(&k);
                    Effect::None
                }
            },
            Step::Resolving | Step::Writing => Effect::None,
            Step::Metered => match k {
                Key::Esc => self.back_to_followers(),
                Key::Enter => {
                    self.metered = self.at == 1;
                    self.next_question(Step::Metered);
                    Effect::None
                }
                _ => Effect::None,
            },
            Step::Family => match k {
                Key::Esc => self.back_to_followers(),
                Key::Enter if self.at == 0 => self.back_to_followers(),
                Key::Enter => {
                    let fam = match &self.probe().review {
                        Review::Family(f) => f.to_string(),
                        _ => String::new(),
                    };
                    self.note = Some(format!(
                        "Kept although it is the reviewer's family ({fam}): pick skips it\n\
                         while review is on, and takes it when review is off."
                    ));
                    self.next_question(Step::Family);
                    Effect::None
                }
                _ => Effect::None,
            },
            Step::Context => match k {
                Key::Esc => self.back_to_followers(),
                Key::Enter => {
                    let t = self.text.trim().replace(['_', ','], "");
                    if t.is_empty() {
                        self.context = None;
                    } else {
                        match t.parse::<u64>() {
                            Ok(n) if n > 0 => self.context = Some(n),
                            _ => {
                                self.error = Some(format!("{t:?} is not a token count"));
                                return Effect::None;
                            }
                        }
                    }
                    self.go(Step::Confirm, 0);
                    Effect::None
                }
                Key::Char(c) if !c.is_ascii_digit() && c != '_' && c != ',' => Effect::None,
                k => {
                    self.edit(&k);
                    Effect::None
                }
            },
            Step::Confirm => match k {
                Key::Esc => self.back_to_followers(),
                Key::Enter => match self.at {
                    0 => match self.appended() {
                        Some(a) => {
                            self.step = Step::Writing;
                            self.busy = Some("writing ...".into());
                            Effect::Write(vec![a])
                        }
                        None => Effect::None,
                    },
                    1 => self.back_to_followers(),
                    _ => Effect::Done,
                },
                _ => Effect::None,
            },
            Step::After => match k {
                Key::Esc => Effect::Done,
                Key::Enter => match self.at {
                    0 => {
                        let at = self.follower_star().unwrap_or(0);
                        self.go(Step::Followers, at);
                        Effect::None
                    }
                    1 => {
                        self.source = None;
                        let at = self.source_star().map_or(0, |(p, _)| p);
                        self.provider = at;
                        self.go(Step::Providers, at);
                        Effect::None
                    }
                    _ => Effect::Done,
                },
                _ => Effect::None,
            },
            Step::Proposal => match k {
                Key::Esc => {
                    self.proposal = None;
                    self.go(Step::Door, 0);
                    Effect::None
                }
                Key::Enter => {
                    let items = self.proposal_items();
                    let Some((label, _)) = items.get(self.at) else {
                        return Effect::None;
                    };
                    if label.starts_with("Write") {
                        self.write_proposal()
                    } else if label.starts_with("Answer") {
                        let k = self.unconsented()[0];
                        self.go(Step::Consent(k), 0);
                        Effect::None
                    } else if label.starts_with("Set up for") {
                        self.proposal = None;
                        self.open(Door::Specific);
                        Effect::None
                    } else {
                        Effect::Done
                    }
                }
                _ => Effect::None,
            },
            Step::Consent(e) => match k {
                Key::Esc => {
                    self.go(Step::Proposal, 0);
                    Effect::None
                }
                Key::Enter => {
                    self.consents[e] = if self.at == 1 {
                        Consent::Yes
                    } else {
                        Consent::No
                    };
                    match self.unconsented().into_iter().find(|&j| j > e) {
                        Some(j) => self.go(Step::Consent(j), 0),
                        None => self.go(Step::Proposal, 0),
                    }
                    Effect::None
                }
                _ => Effect::None,
            },
        }
    }

    fn back_to_followers(&mut self) -> Effect {
        self.follower = None;
        let at = self.follower_star().unwrap_or(0);
        self.go(Step::Followers, at);
        Effect::None
    }

    fn open_column(&mut self) -> Effect {
        let p = self.at;
        if let Some(Err(e)) = self.probe().providers.get(p).map(|l| &l.models) {
            self.error = Some(e.clone());
            return Effect::None;
        }
        self.provider = p;
        self.go(Step::Models, 0);
        Effect::None
    }
}

fn billing_label(b: Billing) -> &'static str {
    match b {
        Billing::Free => "free",
        Billing::Plan => "plan",
        Billing::Metered => "metered",
    }
}

/// The first row of a window of `WINDOW` rows that keeps `at` in view.
fn window_start(at: usize, len: usize) -> usize {
    if at < len {
        at.saturating_sub(WINDOW - 1)
    } else {
        len.saturating_sub(WINDOW)
    }
}

/// A settled answer: `✓ label  text`.
fn record(out: &mut Vec<Line>, label: &str, text: impl Into<String>) {
    out.push(
        Line::new()
            .push(Style::Green, "  ✓ ")
            .push(Style::Dim, format!("{label:<9}"))
            .push(Style::Plain, text),
    );
}

/// A row of a scrolled list.
fn row(out: &mut Vec<Line>, picked: bool, label: &str, pad: usize, desc: Line) {
    let label = format!("{label:<pad$}");
    let mut l = if picked {
        Line::new().push(Style::Accent, format!("  › {label} "))
    } else {
        Line::new().push(Style::Dim, format!("    {label} "))
    };
    for (style, text) in desc.spans() {
        let style = if picked || style != Style::Dim {
            style
        } else {
            Style::Faint
        };
        l = l.push(style, text);
    }
    out.push(l);
}

impl Wizard {
    fn error_line(&self, out: &mut Vec<Line>, width: usize) {
        if let Some(e) = &self.error {
            para(out, (Style::Red, "  ✗ "), Style::Red, e, width);
        }
    }

    fn filter_line(&self, out: &mut Vec<Line>, len: usize) {
        if !self.text.is_empty() || len > WINDOW {
            out.push(
                Line::new()
                    .push(Style::Faint, "  filter › ")
                    .push(Style::Plain, self.text.clone()),
            );
        }
    }

    /// Why the source ★ sits where it does, in the doc's terms.
    fn source_reason(&self) -> String {
        let Some((p, m)) = self.source_star() else {
            return match &self.probe().starts {
                Err(e) => format!(
                    "no ★: the sessions could not be read ({e}), so models are in the provider's order"
                ),
                Ok(_) => "no ★: no session here started in the last 30 days and no last model is recorded".into(),
            };
        };
        let label = self.labels(p)[m].clone();
        if self.s.ran_out.as_deref() == Some(label.as_str()) {
            return "★ = the model that ran out".into();
        }
        match &self.probe().starts {
            Err(e) => format!(
                "★ = the last model used; the sessions could not be read ({e}), so models are in the provider's order"
            ),
            Ok(s) if s.contains(&label) => {
                "★ = the model most sessions here start on (30 days); a tie goes to the last model used".into()
            }
            Ok(_) => "★ = the last model used; no session here started on a listed model in 30 days".into(),
        }
    }

    fn source_record(&self, out: &mut Vec<Line>) {
        if let Some((l, _, b)) = &self.source {
            record(out, "for", format!("{l} ({})", billing_label(*b)));
        }
    }

    fn follower_record(&self, out: &mut Vec<Line>) {
        if let Some(a) = self.appended() {
            record(out, "follower", a.entry.describe());
        }
    }

    /// The probe as the derivation shows it.
    fn probe_lines(&self, out: &mut Vec<Line>) {
        let p = self.probe();
        for l in &p.providers {
            out.push(match &l.models {
                Ok(m) => Line::new()
                    .push(Style::Green, "  ✓ ")
                    .push(Style::Dim, format!("{:<11}", l.provider))
                    .push(
                        Style::Faint,
                        format!("{} model{}", m.len(), if m.len() == 1 { "" } else { "s" }),
                    ),
                Err(e) => Line::new()
                    .push(Style::Red, "  ✗ ")
                    .push(Style::Dim, format!("{:<11}", l.provider))
                    .push(Style::Faint, e.clone()),
            });
        }
        let review = match &p.review {
            Review::Off => "review off: the family is no reason".to_string(),
            Review::Family(f) => {
                format!("family {f}: that family is not proposed while review is on")
            }
            Review::Unknown(why) => format!("unknown ({why})"),
        };
        out.push(
            Line::new()
                .push(Style::Faint, format!("    {:<11}", "reviewer"))
                .push(Style::Dim, review),
        );
        out.push(
            Line::new()
                .push(Style::Faint, format!("    {:<11}", "session"))
                .push(
                    Style::Dim,
                    format!(
                        "{} · {} · context {} tokens",
                        self.s.settings.model_label(),
                        billing_label(self.s.billing),
                        self.s.context
                    ),
                ),
        );
        out.push(Line::new());
    }

    fn file_line(&self, out: &mut Vec<Line>) {
        let p = self.probe();
        let text = if !p.file_exists {
            format!("Writes {} (does not exist yet)", self.s.file)
        } else if p.chain.is_empty() {
            format!("Appends to {} (it holds no fallback yet)", self.s.file)
        } else {
            format!(
                "Appends to {}, after the {} fallback{} there",
                self.s.file,
                p.chain.len(),
                if p.chain.len() == 1 { "" } else { "s" }
            )
        };
        out.push(Line::new().push(Style::Faint, format!("  {text}")));
    }

    /// The lines to draw and where the cursor goes in them (row, column),
    /// for a step that takes typing.
    pub fn lines(&self, width: usize) -> (Vec<Line>, Option<(usize, usize)>) {
        let mut out: Vec<Line> = vec![Line::new()];
        let mut cursor = None;
        out.extend(self.log.iter().cloned());
        if !self.log.is_empty() {
            out.push(Line::new());
        }
        match self.step {
            Step::Door | Step::Waiting(_) => {
                heading(&mut out, "Set up a fallback chain?");
                let items: Vec<(String, String)> = DOOR
                    .iter()
                    .map(|(l, d)| (l.to_string(), d.to_string()))
                    .collect();
                menu(&mut out, &items, self.at, 28);
                hint(&mut out, "↑↓ select · enter picks · esc quits");
            }
            Step::Failed => {
                self.error_line(&mut out, width);
                menu(&mut out, &[("Close".into(), String::new())], 0, 0);
            }
            Step::Providers => {
                heading(&mut out, "Set failover for which model?");
                let star = self.source_star();
                let pad = self
                    .probe()
                    .providers
                    .iter()
                    .map(|l| l.provider.chars().count())
                    .max()
                    .unwrap_or(0)
                    + 2;
                for (i, l) in self.probe().providers.iter().enumerate() {
                    let desc = match &l.models {
                        Ok(_) => {
                            let labels = self.labels(i);
                            let shown: Vec<String> = self
                                .column_unfiltered(i)
                                .into_iter()
                                .take(4)
                                .map(|m| {
                                    let bare = labels[m]
                                        .split_once(':')
                                        .filter(|_| l.provider != "anthropic")
                                        .map_or(labels[m].as_str(), |(_, b)| b);
                                    if star == Some((i, m)) {
                                        format!("{bare} ★")
                                    } else {
                                        bare.to_string()
                                    }
                                })
                                .collect();
                            let more = labels.len().saturating_sub(4);
                            let mut d = shown.join(" · ");
                            if more > 0 {
                                d.push_str(&format!(" · {more} more"));
                            }
                            Line::new().push(Style::Dim, d)
                        }
                        Err(e) => Line::new().push(Style::Red, format!("✗ {e}")),
                    };
                    row(&mut out, i == self.at, &l.provider, pad, desc);
                }
                self.error_line(&mut out, width);
                hint(
                    &mut out,
                    "↑↓ provider · → models · enter picks the ★ model · esc goes back",
                );
                out.push(Line::new().push(Style::Faint, format!("    {}", self.source_reason())));
            }
            Step::Models => {
                let p = self.provider;
                heading(
                    &mut out,
                    format!(
                        "Set failover for which model? · {}",
                        self.probe().providers[p].provider
                    ),
                );
                let labels = self.labels(p);
                let col = self.column(p);
                self.filter_line(&mut out, labels.len());
                let star = self
                    .source_star()
                    .filter(|(sp, _)| *sp == p)
                    .map(|(_, m)| m);
                let pad = col
                    .iter()
                    .map(|&m| labels[m].chars().count())
                    .max()
                    .unwrap_or(0)
                    + 2;
                if col.is_empty() {
                    out.push(Line::new().push(
                        Style::Faint,
                        format!("    no model has {:?} in its name", self.text),
                    ));
                }
                let start = window_start(self.at, col.len());
                for (k, &m) in col.iter().enumerate().skip(start).take(WINDOW) {
                    let n = self.starts().iter().filter(|s| **s == labels[m]).count();
                    let mut d = Line::new();
                    if star == Some(m) {
                        d = d.push(Style::Accent, "★ ");
                    }
                    if n > 0 {
                        d = d.push(
                            Style::Dim,
                            format!("{n} session{} in 30 days", if n == 1 { "" } else { "s" }),
                        );
                    }
                    row(&mut out, k == self.at, &labels[m], pad, d);
                }
                let more = col.len().saturating_sub(start + WINDOW);
                if more > 0 {
                    out.push(
                        Line::new()
                            .push(Style::Faint, format!("    … {more} more · type to filter")),
                    );
                }
                hint(
                    &mut out,
                    "↑↓ select · type to filter · enter picks · ← providers",
                );
                out.push(Line::new().push(Style::Faint, format!("    {}", self.source_reason())));
            }
            Step::Followers => {
                self.source_record(&mut out);
                out.push(Line::new());
                heading(&mut out, "When it runs out, fall back to?");
                if let Review::Unknown(why) = &self.probe().review {
                    para(
                        &mut out,
                        (Style::Yellow, "  ! "),
                        Style::Yellow,
                        &format!(
                            "review is on and the reviewer's family is unknown ({why}): pick takes no fallback until that is fixed"
                        ),
                        width,
                    );
                }
                let rows = self.shown_rows();
                self.filter_line(&mut out, rows.len());
                let pad = rows
                    .iter()
                    .map(|r| r.offer.label().chars().count())
                    .max()
                    .unwrap_or(0)
                    .max(12)
                    + 2;
                let start = window_start(self.at, rows.len() + 1);
                for (k, r) in rows.iter().enumerate().skip(start).take(WINDOW) {
                    let mut d = Line::new().push(
                        Style::Dim,
                        format!(
                            "{} · {}",
                            billing_label(r.offer.candidate.billing),
                            rules::reason(r.rank)
                        ),
                    );
                    if let Some(why) = &r.hard {
                        d = Line::new().push(Style::Red, format!("✗ {why}"));
                    } else if let Some(f) = &r.family {
                        d = d.push(Style::Yellow, format!(" · the reviewer's family ({f})"));
                    } else if r.metered {
                        d = d.push(Style::Dim, " · asks about billing next");
                    }
                    if r.star {
                        d = d.push(Style::Accent, " · ★ dizzi's pick");
                    }
                    row(&mut out, k == self.at, r.offer.label(), pad, d);
                }
                let more = rows.len().saturating_sub(start + WINDOW);
                if more > 0 {
                    out.push(
                        Line::new()
                            .push(Style::Faint, format!("    … {more} more · type to filter")),
                    );
                }
                row(
                    &mut out,
                    self.at == rows.len(),
                    "Type another",
                    pad,
                    Line::new().push(Style::Dim, "provider:model, as /failover add takes it"),
                );
                self.error_line(&mut out, width);
                hint(
                    &mut out,
                    "↑↓ select · type to filter · enter picks · esc goes back",
                );
                let why = if self.rows().iter().any(|r| r.star) {
                    "★ = the first in the costs order that no built check refuses · docs/failover-setup.md"
                } else {
                    "no ★: a built check refuses every follower for a session like this one"
                };
                out.push(Line::new().push(Style::Faint, format!("    {why}")));
            }
            Step::Type | Step::Resolving => {
                self.source_record(&mut out);
                out.push(Line::new());
                let source = self.source.as_ref().map_or("", |s| s.0.as_str());
                heading(&mut out, format!("Which model follows {source}?"));
                cursor = Some(input(&mut out, "model", &self.text));
                self.error_line(&mut out, width);
                hint(&mut out, "provider:model · enter checks it · esc goes back");
            }
            Step::Metered => {
                self.source_record(&mut out);
                self.follower_record(&mut out);
                if let Some(o) = &self.follower {
                    let off = Review::Off;
                    if let Some(why) = failover::refusal(&o.candidate, &self.now(&off)) {
                        out.push(
                            Line::new()
                                .push(Style::Yellow, "  ? ")
                                .push(Style::Yellow, format!("{:<9}", "cost"))
                                .push(Style::Yellow, why),
                        );
                    }
                }
                out.push(Line::new());
                heading(
                    &mut out,
                    "May this follower move you onto metered billing when it runs?",
                );
                let items = [
                    (
                        "No".to_string(),
                        "keeps metered off; pick skips it from a plan or free source".to_string(),
                    ),
                    ("Yes".to_string(), "writes metered = true".to_string()),
                ];
                menu(&mut out, &items, self.at, 4);
                hint(&mut out, "↑↓ select · enter picks · esc goes back");
            }
            Step::Family => {
                self.source_record(&mut out);
                self.follower_record(&mut out);
                if let Some(o) = &self.follower {
                    let review = self.probe().review.clone();
                    let mut c = o.candidate.clone();
                    c.entry.metered = true;
                    if let Some(why) = failover::refusal(&c, &self.now(&review)) {
                        para(
                            &mut out,
                            (Style::Yellow, "  ! "),
                            Style::Yellow,
                            &why,
                            width,
                        );
                    }
                }
                out.push(Line::new());
                heading(&mut out, "Keep a follower review cannot decorrelate from?");
                let items = [
                    (
                        "Drop it".to_string(),
                        "pick refuses it on every turn review is on".to_string(),
                    ),
                    (
                        "Keep it".to_string(),
                        "stays in the chain with a comment in the file saying why".to_string(),
                    ),
                ];
                menu(&mut out, &items, self.at, 8);
                hint(&mut out, "↑↓ select · enter picks · esc goes back");
            }
            Step::Context => {
                self.source_record(&mut out);
                self.follower_record(&mut out);
                out.push(
                    Line::new()
                        .push(Style::Yellow, "  ? ")
                        .push(Style::Yellow, format!("{:<9}", "context"))
                        .push(
                            Style::Yellow,
                            "no check without it: a request past the window is refused by its provider",
                        ),
                );
                out.push(Line::new());
                let name = self.follower.as_ref().map_or("", |o| o.label());
                heading(&mut out, format!("How many tokens does {name} hold?"));
                cursor = Some(input(&mut out, "tokens", &self.text));
                self.error_line(&mut out, width);
                hint(
                    &mut out,
                    "type a number · enter with none declares no window · esc goes back",
                );
            }
            Step::Confirm | Step::Writing if self.proposal.is_none() => {
                self.source_record(&mut out);
                self.follower_record(&mut out);
                out.push(Line::new());
                self.file_line(&mut out);
                if let Some(a) = self.appended() {
                    for l in failover::block(&a).lines() {
                        out.push(Line::new().push(Style::Dim, format!("  {l}")));
                    }
                }
                out.push(Line::new());
                heading(&mut out, "Write it?");
                let items = [
                    ("Write it".to_string(), String::new()),
                    ("Go back".to_string(), "to the followers".to_string()),
                    ("Discard".to_string(), "writes nothing".to_string()),
                ];
                menu(&mut out, &items, self.at, 9);
                self.error_line(&mut out, width);
                hint(&mut out, "↑↓ select · enter picks · esc goes back");
            }
            Step::After => {
                let source = self.source.as_ref().map_or("", |s| s.0.as_str());
                heading(&mut out, format!("Set up the next follower for {source}?"));
                let items = [
                    (
                        "Yes, pick the next one".to_string(),
                        "appended after this one".to_string(),
                    ),
                    (
                        "No, start from another model".to_string(),
                        "steers the ★ and the order; still one chain".to_string(),
                    ),
                    ("Done for now".to_string(), String::new()),
                ];
                menu(&mut out, &items, self.at, 30);
                hint(&mut out, "↑↓ select · enter picks · esc quits");
            }
            Step::Proposal | Step::Writing | Step::Confirm => self.proposal_lines(&mut out, width),
            Step::Consent(e) => {
                if let Some((cands, p)) = &self.proposal {
                    let c = &cands[p.chain[e]];
                    heading(&mut out, format!("entry {} · {}", e + 1, c.entry.model));
                    let off = Review::Off;
                    if let Some(why) = failover::refusal(c, &self.now(&off)) {
                        out.push(
                            Line::new()
                                .push(Style::Yellow, "  ? ")
                                .push(Style::Yellow, why),
                        );
                    }
                    out.push(Line::new());
                    heading(&mut out, "May it move you onto metered billing?");
                    let items = [
                        (
                            "No".to_string(),
                            "drops it: a derived chain holds no metered model without your Yes"
                                .to_string(),
                        ),
                        ("Yes".to_string(), "writes metered = true".to_string()),
                    ];
                    menu(&mut out, &items, self.at, 4);
                    hint(&mut out, "↑↓ select · enter picks · esc goes back");
                }
            }
        }
        if let Some(b) = &self.busy {
            out.push(
                Line::new()
                    .push(Style::Accent, "  [o_o] ")
                    .push(Style::Dim, b.clone()),
            );
        }
        (out, cursor)
    }

    /// The column's order without the filter, for the providers' preview.
    fn column_unfiltered(&self, p: usize) -> Vec<usize> {
        let labels = self.labels(p);
        let star = self
            .source_star()
            .filter(|(sp, _)| *sp == p)
            .map(|(_, m)| m);
        rules::usage_order(&labels, self.starts(), star)
    }

    fn proposal_lines(&self, out: &mut Vec<Line>, width: usize) {
        let Some((cands, p)) = &self.proposal else {
            return;
        };
        self.probe_lines(out);
        let review = self.probe().review.clone();
        let now = self.now(&review);
        if p.chain.is_empty() {
            heading(out, "Nothing to propose");
            let why = if self.offers().next().is_none() {
                "no provider listed a model, so there is nothing to propose; dizzi never guesses a name"
            } else {
                "a built check refuses every listed model for a session like this one"
            };
            para(out, (Style::Faint, "  "), Style::Dim, why, width);
        } else {
            heading(out, "dizzi proposes this chain");
            let pad = p
                .chain
                .iter()
                .map(|&i| cands[i].entry.model.chars().count())
                .max()
                .unwrap_or(0)
                + 2;
            for (k, &i) in p.chain.iter().enumerate() {
                let c = &cands[i];
                let mut d = Line::new().push(
                    Style::Dim,
                    format!(
                        "{} · {}",
                        billing_label(c.billing),
                        rules::reason(rules::rank(c, &now))
                    ),
                );
                d = match self.consents[k] {
                    Consent::NotNeeded => d,
                    Consent::Unanswered => d.push(Style::Yellow, " · metered = ?"),
                    Consent::Yes => d.push(Style::Dim, " · metered = true"),
                    Consent::No => d.push(Style::Red, " · dropped: no metered consent"),
                };
                if k == 0 {
                    d = d.push(Style::Accent, " ★");
                }
                let label = format!("{}  {:<pad$}", k + 1, c.entry.model);
                out.push(
                    Line::new()
                        .push(Style::Plain, format!("    {label} "))
                        .push_line(d),
                );
            }
        }
        if !p.dropped.is_empty() {
            out.push(Line::new());
            out.push(Line::new().push(Style::Faint, "  refused by the built checks"));
            for (i, why) in p.dropped.iter().take(DROPPED_SHOWN) {
                para(
                    out,
                    (Style::Red, "    ✗ "),
                    Style::Faint,
                    &format!("{} {why}", cands[*i].entry.model),
                    width,
                );
            }
            let more = p.dropped.len().saturating_sub(DROPPED_SHOWN);
            if more > 0 {
                out.push(Line::new().push(Style::Faint, format!("    … and {more} more")));
            }
        }
        out.push(Line::new());
        if !p.chain.is_empty() {
            self.file_line(out);
            out.push(Line::new().push(
                Style::Faint,
                "  No window is declared: a request past one is refused by its provider.",
            ));
            out.push(Line::new());
            heading(out, "Write this chain?");
        }
        menu(out, &self.proposal_items(), self.at, 28);
        self.error_line(out, width);
        hint(out, "↑↓ select · enter picks · esc goes back");
    }

    /// What stays in the scrollback when the wizard is over.
    pub fn closing(&self) -> Vec<Line> {
        let mut out = vec![Line::new()];
        out.extend(self.log.iter().cloned());
        if self.log.is_empty() {
            out.push(Line::new().push(Style::Faint, "  · ").push(
                Style::Dim,
                format!("no fallback written; {} unchanged", self.s.file),
            ));
        } else if self.s.ran_out.is_some() {
            out.push(Line::new().push(
                Style::Faint,
                "    the turn is not retried; the next prompt takes the first fallback that passes",
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dizzi_loop::api::parse_model;

    fn offer(m: &str, billing: Billing) -> Offer {
        let (provider, model) = parse_model(m).unwrap();
        let settings = Settings {
            provider,
            model,
            ..Settings::default()
        };
        Offer {
            candidate: Candidate {
                entry: Entry {
                    model: settings.model_label(),
                    metered: false,
                    context: None,
                },
                settings,
                billing,
                ready: Ok(()),
            },
            out_price: None,
        }
    }

    fn listed(provider: &str, offers: Vec<Offer>) -> Listed {
        Listed {
            provider: provider.into(),
            models: Ok(offers),
        }
    }

    fn probe(providers: Vec<Listed>, review: Review) -> Probe {
        Probe {
            providers,
            review,
            chain: Vec::new(),
            file_exists: false,
            starts: Ok(Vec::new()),
            last: None,
        }
    }

    fn session(m: &str, billing: Billing, ran_out: bool) -> Session {
        let (provider, model) = parse_model(m).unwrap();
        let settings = Settings {
            provider,
            model,
            ..Settings::default()
        };
        Session {
            ran_out: ran_out.then(|| settings.model_label()),
            settings,
            billing,
            context: 1000,
            tried: Vec::new(),
            file: "~/.dizzi/failover.toml".into(),
        }
    }

    fn text(w: &Wizard) -> String {
        w.lines(200)
            .0
            .iter()
            .map(|l| l.spans().map(|(_, s)| s).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn keys(w: &mut Wizard, ks: &[Key]) -> Effect {
        let mut last = Effect::None;
        for k in ks {
            last = w.key(k.clone());
        }
        last
    }

    fn anthropic_home(review: Review) -> Probe {
        probe(
            vec![
                listed(
                    "anthropic",
                    vec![
                        offer("claude-opus-5-5", Billing::Metered),
                        offer("claude-sonnet-5-5", Billing::Metered),
                    ],
                ),
                listed("ollama", vec![offer("ollama:qwen3:8b", Billing::Free)]),
                Listed {
                    provider: "openai".into(),
                    models: Err("no key".into()),
                },
            ],
            review,
        )
    }

    #[test]
    fn the_specific_door_takes_the_star_source_then_the_star_follower_in_a_few_keys() {
        let mut w = Wizard::new(session("claude-opus-5-5", Billing::Metered, true));
        // A door picked before the probe answers waits for it.
        assert_eq!(keys(&mut w, &[Key::Down, Key::Enter]), Effect::None);
        assert!(text(&w).contains("looking at what is set up"));
        w.probed(Ok(anthropic_home(Review::Off)));
        let t = text(&w);
        assert!(t.contains("Set failover for which model?"), "{t}");
        assert!(t.contains("claude-opus-5-5 ★"), "{t}");
        assert!(t.contains("★ = the model that ran out"), "{t}");
        // Enter on the provider holding the ★ takes it.
        w.key(Key::Enter);
        let t = text(&w);
        assert!(t.contains("✓ for      claude-opus-5-5 (metered)"), "{t}");
        assert!(
            t.contains("› claude-sonnet-5-5")
                && t.contains("same bill: may have run out with it · ★ dizzi's pick"),
            "{t}"
        );
        assert!(
            !t.contains("› claude-opus-5-5"),
            "the source is not its own follower"
        );
        // Metered to metered, review off: no consent; the window, then the confirm.
        w.key(Key::Enter);
        assert!(text(&w).contains("How many tokens does claude-sonnet-5-5 hold?"));
        keys(
            &mut w,
            &[
                Key::Char('x'),
                Key::Char('2'),
                Key::Char('0'),
                Key::Char('0'),
            ],
        );
        w.key(Key::Enter);
        let t = text(&w);
        assert!(
            t.contains("Writes ~/.dizzi/failover.toml (does not exist yet)"),
            "{t}"
        );
        assert!(
            t.contains("model = \"claude-sonnet-5-5\"") && t.contains("context = 200"),
            "{t}"
        );
        let e = w.key(Key::Enter);
        let Effect::Write(added) = e else {
            panic!("{e:?}")
        };
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].entry.describe(), "claude-sonnet-5-5 · context 200");
        w.wrote(Ok(vec![added[0].entry.clone()]));
        let t = text(&w);
        assert!(
            t.contains("written") && t.contains("claude-opus-5-5 → claude-sonnet-5-5"),
            "{t}"
        );
        assert!(
            t.contains("Set up the next follower for claude-opus-5-5?"),
            "{t}"
        );
        // The next pass leaves what the chain holds out of the list.
        w.key(Key::Enter);
        assert!(!text(&w).contains("› claude-sonnet-5-5"));
        assert_eq!(w.key(Key::Interrupt), Effect::Done);
        assert!(w
            .closing()
            .iter()
            .any(|l| l.spans().any(|(_, s)| s.contains("next prompt takes"))));
    }

    #[test]
    fn a_row_no_consent_can_pass_says_why_and_cannot_be_picked() {
        let mut p = anthropic_home(Review::Off);
        if let Ok(m) = &mut p.providers[1].models {
            m[0].candidate.ready = Err("cannot be sent to: no server".into());
        }
        let mut w = Wizard::new(session("claude-opus-5-5", Billing::Metered, true));
        w.probed(Ok(p));
        keys(&mut w, &[Key::Down, Key::Enter, Key::Enter]);
        let t = text(&w);
        assert!(t.contains("✗ cannot be sent to: no server"), "{t}");
        keys(&mut w, &[Key::Down]);
        assert_eq!(w.key(Key::Enter), Effect::None);
        assert!(text(&w).contains("pick never takes it"));
        // A provider whose list failed says so and opens nothing.
        w.key(Key::Esc);
        keys(&mut w, &[Key::Down, Key::Down, Key::Right]);
        assert!(text(&w).contains("✗ no key"));
    }

    #[test]
    fn consents_are_their_own_questions_and_default_to_no_and_drop() {
        let p = probe(
            vec![
                listed("chatgpt", vec![offer("chatgpt:gpt-5.5", Billing::Plan)]),
                listed(
                    "anthropic",
                    vec![offer("claude-sonnet-5-5", Billing::Metered)],
                ),
                listed("openai", vec![offer("openai:gpt-5.5", Billing::Metered)]),
            ],
            Review::Family(Family::Anthropic),
        );
        let mut w = Wizard::new(session("chatgpt:gpt-5.5", Billing::Plan, true));
        w.probed(Ok(p));
        keys(&mut w, &[Key::Down, Key::Enter, Key::Enter]);
        let t = text(&w);
        assert!(t.contains("the reviewer's family (Anthropic)"), "{t}");
        // openai:gpt-5.5 is another bill but not the reviewer's family: ★.
        assert!(t.contains("› openai:gpt-5.5"), "{t}");
        w.key(Key::Enter);
        let t = text(&w);
        assert!(
            t.contains("would move this plan session onto metered billing"),
            "refusal's own words: {t}"
        );
        assert!(t.contains("› No"), "{t}");
        // No keeps the entry, without metered.
        keys(&mut w, &[Key::Enter, Key::Enter]);
        let Effect::Write(a) = w.key(Key::Enter) else {
            panic!()
        };
        assert!(!a[0].entry.metered);
        w.wrote(Ok(vec![a[0].entry.clone()]));
        // The reviewer's family: Drop goes back, Keep writes a note.
        keys(&mut w, &[Key::Enter]);
        let t = text(&w);
        assert!(t.contains("› claude-sonnet-5-5"), "{t}");
        keys(&mut w, &[Key::Enter, Key::Down, Key::Enter]);
        assert!(text(&w).contains("review would check its own family's work"));
        w.key(Key::Enter);
        assert!(
            text(&w).contains("When it runs out, fall back to?"),
            "Drop goes back"
        );
        keys(
            &mut w,
            &[Key::Enter, Key::Enter, Key::Down, Key::Enter, Key::Enter],
        );
        let t = text(&w);
        assert!(
            t.contains("# Kept although it is the reviewer's family (Anthropic)"),
            "{t}"
        );
        let Effect::Write(a) = w.key(Key::Enter) else {
            panic!()
        };
        assert!(a[0].note.is_some() && !a[0].entry.metered);
    }

    #[test]
    fn a_typed_follower_of_the_reviewers_family_is_asked_about_and_dropped_by_default() {
        let p = probe(
            vec![listed(
                "openai",
                vec![offer("openai:gpt-5.5", Billing::Metered)],
            )],
            Review::Family(Family::Anthropic),
        );
        let mut w = Wizard::new(session("openai:gpt-5.5", Billing::Metered, true));
        w.probed(Ok(p));
        // The source, then "Type another" (the only row).
        keys(&mut w, &[Key::Down, Key::Enter, Key::Enter, Key::Enter]);
        for c in "claude-sonnet-5-5".chars() {
            w.key(Key::Char(c));
        }
        assert_eq!(
            w.key(Key::Enter),
            Effect::Resolve("claude-sonnet-5-5".into())
        );
        w.resolved(Ok(offer("claude-sonnet-5-5", Billing::Metered)));
        let t = text(&w);
        assert!(
            t.contains("Keep a follower review cannot decorrelate from?"),
            "{t}"
        );
        assert!(t.contains("› Drop it"), "{t}");
        // Drop, the default, writes nothing and goes back to the list.
        assert_eq!(w.key(Key::Enter), Effect::None);
        assert!(text(&w).contains("When it runs out, fall back to?"));
    }

    #[test]
    fn the_derivation_proposes_with_reasons_and_asks_only_the_consents() {
        let p = probe(
            vec![
                listed(
                    "chatgpt",
                    vec![
                        offer("chatgpt:gpt-5.5", Billing::Plan),
                        offer("chatgpt:gpt-5.5-mini", Billing::Plan),
                    ],
                ),
                listed(
                    "ollama",
                    vec![
                        offer("ollama:qwen3:8b", Billing::Free),
                        offer("ollama:nomic-embed-text", Billing::Free),
                    ],
                ),
                listed("openai", vec![offer("openai:gpt-5.5", Billing::Metered)]),
                listed(
                    "anthropic",
                    vec![offer("claude-sonnet-5-5", Billing::Metered)],
                ),
            ],
            Review::Family(Family::Anthropic),
        );
        let mut w = Wizard::new(session("chatgpt:gpt-5.5", Billing::Plan, true));
        w.probed(Ok(p));
        w.key(Key::Enter);
        let t = text(&w);
        // Cloud first, the local model last, whatever the bill.
        assert!(t.contains("1  chatgpt:gpt-5.5-mini"), "{t}");
        assert!(
            t.contains("2  openai:gpt-5.5") && t.contains("metered = ?"),
            "{t}"
        );
        assert!(
            t.contains("3  ollama:qwen3:8b") && t.contains("on this machine: the last resort"),
            "{t}"
        );
        assert!(!t.contains("nomic-embed"), "{t}");
        assert!(
            t.contains("claude-sonnet-5-5 is the reviewer's family (Anthropic)"),
            "{t}"
        );
        assert!(
            t.contains("chatgpt:gpt-5.5 is the model that ran out"),
            "{t}"
        );
        assert!(t.contains("› Write without entry 2"), "{t}");
        // The safe shape writes the two that need no consent.
        let mut safe = Wizard::new(session("chatgpt:gpt-5.5", Billing::Plan, true));
        safe.probe = w.probe.clone();
        safe.key(Key::Enter);
        let Effect::Write(a) = safe.key(Key::Enter) else {
            panic!()
        };
        let names: Vec<&str> = a.iter().map(|x| x.entry.model.as_str()).collect();
        assert_eq!(names, ["chatgpt:gpt-5.5-mini", "ollama:qwen3:8b"]);
        // Answering Yes writes entry 2 with metered.
        keys(&mut w, &[Key::Down, Key::Enter]);
        assert!(text(&w).contains("May it move you onto metered billing?"));
        keys(&mut w, &[Key::Down, Key::Enter]);
        let t = text(&w);
        assert!(
            t.contains("metered = true") && t.contains("› Write it"),
            "{t}"
        );
        let Effect::Write(a) = w.key(Key::Enter) else {
            panic!()
        };
        assert_eq!(a.len(), 3);
        assert!(a[1].entry.metered && !a[0].entry.metered && !a[2].entry.metered);
        assert_eq!(a[2].entry.model, "ollama:qwen3:8b");
        let written: Vec<Entry> = a.iter().map(|x| x.entry.clone()).collect();
        w.wrote(Ok(written));
        assert!(w.finished());
        let closing: String = w
            .closing()
            .iter()
            .flat_map(|l| l.spans().map(|(_, s)| s.to_string()).collect::<Vec<_>>())
            .collect();
        assert!(
            closing.contains("3 fallbacks · next chatgpt:gpt-5.5-mini · /failover lists all"),
            "{closing}"
        );
    }

    #[test]
    fn nothing_to_propose_says_so_and_points_at_the_specific_door() {
        let p = probe(
            vec![listed(
                "anthropic",
                vec![offer("claude-opus-5-5", Billing::Metered)],
            )],
            Review::Off,
        );
        let mut w = Wizard::new(session("claude-opus-5-5", Billing::Metered, true));
        w.probed(Ok(p));
        w.key(Key::Enter);
        let t = text(&w);
        assert!(t.contains("Nothing to propose"), "{t}");
        assert!(
            t.contains("claude-opus-5-5 is the model that ran out"),
            "{t}"
        );
        assert!(t.contains("› Set up for a specific model"), "{t}");
        w.key(Key::Enter);
        assert!(text(&w).contains("Set failover for which model?"));
        // A probe that failed is said, and closes.
        let mut w = Wizard::new(session("claude-opus-5-5", Billing::Metered, false));
        w.key(Key::Enter);
        w.probed(Err("read ~/.dizzi/failover.toml: bad".into()));
        assert!(text(&w).contains("could not look at what is set up: read"));
        assert_eq!(w.key(Key::Enter), Effect::Done);
        assert!(w
            .closing()
            .iter()
            .any(|l| l.spans().any(|(_, s)| s.contains("unchanged"))));
    }

    #[test]
    fn without_a_run_out_the_session_model_is_the_source_not_a_refusal() {
        let mut p = anthropic_home(Review::Off);
        p.starts = Ok(vec!["claude-sonnet-5-5".into(), "claude-sonnet-5-5".into()]);
        p.last = Some("claude-opus-5-5".into());
        let mut w = Wizard::new(session("claude-opus-5-5", Billing::Metered, false));
        w.probed(Ok(p.clone()));
        w.key(Key::Enter);
        let t = text(&w);
        assert!(!t.contains("is the model that ran out"), "{t}");
        // The source ★ follows what sessions start on.
        let mut w = Wizard::new(session("claude-opus-5-5", Billing::Metered, false));
        w.probed(Ok(p));
        keys(&mut w, &[Key::Down, Key::Enter, Key::Right]);
        let t = text(&w);
        assert!(
            t.contains("› claude-sonnet-5-5") && t.contains("★ 2 sessions in 30 days"),
            "{t}"
        );
        assert!(
            t.contains("★ = the model most sessions here start on (30 days)"),
            "{t}"
        );
    }
}
