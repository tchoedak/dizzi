# Noesis - Inspiration

> *noesis* (Greek νόησις): the act of understanding; thought directed at an object.

This document captures the neuroscience and cognitive-psychology ideas that inspire Noesis, and translates each one into a candidate harness mechanism.
It is a source of **hypotheses**, not a spec.
Every mechanism here ships behind a flag and earns its place through ablation on real tasks (see [Section 15](#15-evaluation-every-idea-must-earn-its-place)).

Ideas are numbered `N.M` so planning docs, issues and ADRs can reference them (e.g. "implements 2.3").

## 0. Thesis

The brain's main trick is not raw intelligence.
It is a **tiny, capacity-limited conscious workspace** surrounded by many specialized, mostly unconscious systems that **predict, filter, gate, interrupt, consolidate and delegate**.

Today's coding agent harnesses are almost all workspace: one large context window plus a flat memory file injected at session start.
Noesis moves most cognition out of the context window and into those surrounding systems, so the model's limited attention is spent only on what genuinely needs deliberation.

### Design principles derived from the thesis

- **P1. The context window is a workspace, not storage.** Keep it small and rebuild it every turn.
- **P2. Predict, then observe.** Mismatch between the two is the main control signal.
- **P3. Learning happens offline.** Consolidation, pruning and pattern-finding run in a "sleep" phase, not mid-task.
- **P4. Memory is verified, located and decaying.** A memory that cannot be checked or was not used fades.
- **P5. The harness remembers, not the model.** Intentions, budgets and open loops are harness state with triggers.
- **P6. Fast reflexes guard slow thought.** Deterministic checks run before, and can veto, deliberate actions.
- **P7. Routine work is compiled.** Repeated, reliable sequences stop costing tokens.
- **P8. Trust behavior over narration.** Reports are built from evidence logs, never from model self-explanation.
- **P9. One deliberative thread per goal.** Parallelism comes from delegation and automation, never juggling.

---

## 1. Working memory is small on purpose

**Science.** Human working memory holds roughly 4 chunks [Cowan 2001].
Prefrontal cortex is organized as a rostro-caudal hierarchy: anterior regions hold abstract goals and context, posterior regions hold concrete actions [Koechlin 2003].
Overloading working memory degrades performance sharply [Sweller 1988].

1.1 **Workspace header.** Every turn, the harness re-renders a structured, hard-capped header: current goal, parent intent, active hypotheses, open predictions, body state (see 12.3). It is regenerated from harness state, not accumulated.

1.2 **Retrieve, don't carry.** Anything outside the header (file contents, old tool output, memories) is fetched on demand and evicted after use.

1.3 **Goal stack with levels.** Goals are hierarchical: mission -> task -> step. A thread sees its own level plus its parent's intent, never the full tree.

1.4 **Hard capacity budget.** The header has a fixed chunk budget. Exceeding it forces chunking (4.4) or delegation (10.2), never silent growth.

**Fixes:** context rot; lossy compaction triggered only at overflow.
**Metric:** task success vs. context size; tokens per turn.

---

## 2. Prediction error drives the core loop

**Science.** Dopamine neurons encode reward prediction error: the difference between expected and received outcome [Schultz 1997].
Predictive-processing accounts treat perception and action as minimizing prediction error [Friston 2010].
The anterior cingulate monitors conflict and errors and recruits more control when they rise [Botvinick 2001].
Surprise strengthens memory encoding.

2.1 **Forced predictions.** Before each consequential tool call the agent emits a cheap, structured prediction, e.g. `expect: exit 1; same 3 failures in test_orders.py`.

2.2 **Structured diffing.** The harness compares prediction to observation on structured fields where possible (exit code, failing test IDs, files changed, HTTP status), falling back to a judged match.

2.3 **Surprise -> attention.** Prediction error raises reasoning effort for the next step.

2.4 **Surprise -> encoding.** Surprising episodes are tagged high-priority for consolidation (3.2).

2.5 **Repeated surprise -> stop.** N consecutive mismatches on the same target means "you do not understand this system": editing is blocked and the agent is forced into investigation mode (12.1).

2.6 **Evidence-gated done.** "Done" requires matched predictions of the form `tests X pass` / `command Y succeeds` actually observed this session.

2.7 **Calibration tracking.** Prediction accuracy is tracked per model, per repo, per task shape, and feeds routing (11.2) and caution (6.5).

**Fixes:** fix-run-fix thrash loops; unverified "should work" claims.
**Metric:** false-done rate; median loop length before success; calibration curve.

---

## 3. Sleep: offline consolidation

**Science.** Complementary Learning Systems: the hippocampus learns episodes fast, the neocortex extracts structure slowly [McClelland 1995].
During NREM sleep, sharp-wave ripples replay recent episodes; replay is prioritized by expected utility [Mattar & Daw 2018].
The synaptic homeostasis hypothesis holds that sleep globally downscales synapses, so only strengthened connections persist [Tononi & Cirelli 2014].
Retrieved memories become labile and must be re-stored (reconsolidation) [Nader 2000].

3.1 **Episodic log.** While awake, every session appends to a cheap, raw, append-only episode log (actions, predictions, observations, outcomes).

3.2 **Prioritized replay.** A sleep job (nightly or every N sessions, fresh context, no user) replays episodes ordered by surprise x likely reuse, extracting facts, procedures and pitfalls into semantic memory.

3.3 **Synaptic downscaling.** Every memory's weight decays each sleep cycle. Memories that were used, or whose verifiers passed (4.3), are strengthened. Contradictory memories are resolved or deleted.

3.4 **Recombination (REM-like).** Cross-episode pattern search: "three bugs this month were timezone handling in `pricing/`" -> proposes a guard test, refactor or new intention (5.1).

3.5 **Reviewable output.** Sleep produces a memory diff the human can inspect, not silent writes.

3.6 **Reconsolidation on recall.** When a memory surfaces during work, it is re-checked against current code. Failure triggers rewrite or deletion, so memory never goes silently stale.

**Fixes:** write-only memory that is never pruned; stale facts and bloated context.
**Metric:** stale-memory rate; memory store size over time; fraction of sleep proposals accepted.

---

## 4. Memory that is cheap to carry

**Science.** The method of loci exploits spatial memory; hippocampal place cells encode location [O'Keefe & Dostrovsky 1971].
Retrieval works best when the retrieval cue matches the encoding context (encoding specificity) [Tulving & Thomson 1973].
Retrieval practice beats re-study (testing effect) [Roediger & Karpicke 2006], and spaced repetition counters the forgetting curve [Ebbinghaus 1885].
Chunking lets a bounded working memory hold more [Miller 1956].

4.1 **Place-indexed memory.** Memories are attached to locations: paths, symbols, commands, services. They surface only when the agent "walks into" that location (opens the file, runs the command). Replaces global injection at session start.

4.2 **Cue-matched retrieval.** Each memory stores the cue it was formed under (error signature, stack frame, command + exit code). Retrieval matches on cues first, semantics second.

4.3 **Verifiers.** Where possible, a memory carries an executable check (grep, test, command) that confirms it still holds.

4.4 **Spaced verification.** The sleep job runs verifiers on an expanding schedule. Pass -> strengthen and lengthen the interval. Fail -> reconsolidate (3.6).

4.5 **Hierarchical chunks.** Summaries exist at repo -> module -> file granularity, so a whole subsystem can occupy one workspace chunk.

**Fixes:** token cost of irrelevant memory; vague semantic recall.
**Metric:** memory precision (fraction of surfaced memories actually used); recall on seeded facts.

---

## 5. Prospective memory: remembering to do things later

**Science.** Intentions are forgotten unless bound to cues.
Implementation intentions ("when X, then Y") substantially improve follow-through, d ≈ 0.65 in meta-analysis [Gollwitzer & Sheeran 2006].
Unfinished tasks stay cognitively active (Zeigarnik effect) [Zeigarnik 1927].
Resumption after interruption depends on goal cues left behind [Altmann & Trafton 2002].

5.1 **Intentions as triggers.** Intentions are `when <cue> -> then <action>` records evaluated by the harness on events, not a todo list the model must remember.
Examples: `when payments/*.py edited -> run reconciliation suite`; `when PR #123 merged -> remove flag`; `next session in repo X -> recheck flaky test`.

5.2 **Time- and event-based cues.** Cues can be file events, git events, CI events, session starts, or wall-clock times.

5.3 **Open-loop ledger.** Loops opened during a session (started investigations, temporary hacks, skipped tests) are tracked. "Done" is blocked while any remain unresolved or not explicitly deferred with a reason.

5.4 **Resumption cues.** Every interruption or goal switch writes three lines: where I was, next action, why.

**Fixes:** TODOs that evaporate across sessions; done-claims with dangling work.
**Metric:** intention fire-and-complete rate; resumption time after interruption.

---

## 6. Fear and anxiety as calibrated foresight

**Science.** The amygdala supports a fast, coarse threat pathway alongside slower cortical appraisal [LeDoux 1996].
Somatic markers tag options with learned affective value from past outcomes and bias choice before deliberation [Damasio 1994; Bechara 1997].
Performance follows an inverted-U with arousal (Yerkes-Dodson) [Yerkes & Dodson 1908].
Conditioned fear can be extinguished by repeated safe exposure.
Prospective hindsight ("premortem") surfaces risks planners otherwise miss [Klein 2007].

6.1 **Fast threat path.** A deterministic classifier runs on every proposed action with no LLM call: destructive commands, production credentials, money-moving paths, migrations, force-push. It can veto.

6.2 **Slow threat path (premortem).** Only for plans above a risk threshold: "It is a week later and this broke production. Why?" Output: guard tests and a rollback plan, produced before execution.

6.3 **Somatic markers.** Each location accumulates a learned caution score from incidents, reverts and red CI. High caution automatically raises verification requirements: more tests, second-model review (11.1), or a human question.

6.4 **Extinction.** Caution scores decay after repeated safe outcomes, so caution does not ossify into permanent friction.

6.5 **Arousal dial.** Caution level = stakes x uncertainty. Question rate and veto rate are tracked per context; high caution on low-stakes work is treated as a bug, like low caution on high-stakes work.

6.6 **Ratchet.** The agent can never lower a fear setting for capital or production. Only a human can.

**Fixes:** static permission allowlists; permission-prompt fatigue; prompts not concentrated where risk is.
**Metric:** permission prompts per task; near-miss and incident count; veto precision.

---

## 7. Habits vs. deliberation

**Science.** The basal ganglia support action selection and the transition from goal-directed to habitual control, with action sequences chunked into units [Graybiel 2008].
Control is arbitrated between model-based (deliberative) and model-free (habitual) systems based on their relative uncertainty [Daw, Niv & Dayan 2005].
Response inhibition (stop-signal) relies on a dedicated fronto-basal circuit [Aron 2004].

7.1 **Habit compilation.** Action sequences that repeatedly succeed are compiled into deterministic scripts that run with zero tokens: lint + typecheck + affected tests; branch + push + PR from template.

7.2 **Uncertainty arbitration.** Use the habit while its predictions keep matching; drop to deliberation when prediction error spikes (2.3).

7.3 **Outcome devaluation.** A habit whose postconditions start failing is downgraded and eventually decompiled back to deliberation.

7.4 **Go/NoGo gating with a stop signal.** An explicit inhibition channel can cancel in-flight tool calls when salience changes (user message, threat, budget breach).

**Fixes:** tokens and latency spent re-reasoning routine work; flaky rituals.
**Metric:** tokens and wall time per task; habit success rate.

---

## 8. Attention and salience

**Science.** The salience network (anterior insula, dorsal ACC) detects relevant events and switches between the default-mode network (internal, self-generated thought) and the central-executive network (task focus) [Menon & Uddin 2010; Raichle 2001].
The thalamus gates sensory input, and repeated unchanged stimuli are habituated away.

8.1 **Salience router.** Rules plus a small fast model classify every event: continue, interrupt current thread, escalate effort, ping human.

8.2 **Sensory gating.** Tool output is filtered before entering the workspace.

8.3 **Habituation.** Unchanged output is suppressed; test runs are shown as diffs against the previous run; stack traces are collapsed to novel frames. Novelty passes, repetition fades.

8.4 **Default mode when idle.** While the user is away, background work pre-reads likely next files, runs slow analyses, and rehearses open intentions. Output is suggestions only, never actions.

**Fixes:** log floods consuming context; idle compute.
**Metric:** tokens of tool output admitted per task; suggestion acceptance rate.

---

## 9. Multitasking is a myth; delegation is not

**Science.** Humans have a central serial bottleneck for deliberate response selection (psychological refractory period) [Pashler 1994].
Task switching carries measurable costs [Monsell 2003].
Apparent parallelism comes from automatized processes and from other people.

9.1 **One goal per deliberative thread.** A thread never juggles goals.

9.2 **Parallelism through isolation.** Concurrency comes from multiple isolated threads (one worktree each), habits (7.1) and background processes (8.4).

9.3 **Explicit switch cost.** Changing a thread's goal requires a resumption cue (5.4) and a workspace reset (1.1).

**Fixes:** orchestrator contexts that bloat while juggling subagents.
**Metric:** orchestrator context size; throughput of parallel tasks.

---

## 10. Managing others

**Science.** Groups develop transactive memory: a shared map of who knows what [Wegner 1987].
Military "commander's intent" (Auftragstaktik) delegates purpose and constraints rather than steps.
Theory of mind lets us predict what others want and when they can be interrupted.

10.1 **Transactive directory.** A registry of who knows what: which thread holds which context, which model is strong at which task shape, which human owns which area. Questions are routed to the holder rather than copying context.

10.2 **Delegation by intent.** A brief contains goal, why, constraints, done criteria and risk tier. Not steps.

10.3 **Return contract.** A delegate returns: claim + evidence log + which predictions matched (2.6).

10.4 **Layered topology.** Tiers with span of control around 5-7, plus a shared blackboard for same-tier communication.

10.5 **User model (theory of mind).** Predicts what the human would approve, their attention budget, and interruption cost. Interruptions are batched unless salience is high. Scored by approval-prediction accuracy.

**Fixes:** context copying between subagents; unstructured delegation; interrupt-driven humans.
**Metric:** human interruptions per task; approval-prediction accuracy.

---

## 11. Ambidexterity

**Science.** In skilled bimanual action, the non-dominant hand sets the frame of reference and the dominant hand works within it [Guiard 1987].
Training one limb transfers partially to the other (cross-education) [Carroll 2006].
Split-brain studies show a left-hemisphere "interpreter" that confidently fabricates explanations for behavior it did not cause [Gazzaniga 2000].

11.1 **Asymmetric model pair.** A **frame model** holds the spec, invariants and tests and reviews diffs continuously; a **fine model** writes code. Different model families, so errors decorrelate.

11.2 **Cross-training and routing.** Periodically run both models on the same task; keep a per-task-shape scoreboard; route by data, not preference.

11.3 **Role swaps.** Occasionally swap roles so neither hand's routing data goes stale.

11.4 **Distrust the interpreter.** Model self-explanations are plausible, not causal. Reports are assembled from the evidence log (P8).

**Fixes:** single-model blind spots; confabulated summaries.
**Metric:** defects escaping to human review; per-shape win rates.

---

## 12. Interacting with the world

**Science.** People take epistemic actions that change the world to make thinking easier, not to progress the goal directly [Kirsh & Maglio 1994].
Cognition extends into tools and environment (extended mind) [Clark & Chalmers 1998].
Active inference frames action as reducing uncertainty [Friston 2010].
Proprioception gives a continuous, cheap sense of body state.

12.1 **Priced epistemic actions.** The harness weighs information gain against cost. When uncertainty is high and a probe is cheap (run the failing test, print the type, `git blame`), probe before editing.

12.2 **Extended mind.** The repo, tests and scratch files are part of cognition. State goes into the environment, not the context window.

12.3 **Proprioception.** Always-on, cheap body state in the workspace header: git status, branch, running processes, CI state, sandbox mode.

**Fixes:** editing on assumptions; agents losing track of where they are.
**Metric:** edits made before any probe on failing tasks; wrong-branch / wrong-dir incidents.

---

## 13. Fatigue and homeostasis

**Science.** Allostasis is predictive regulation: the brain budgets resources ahead of need rather than reacting to deficits [Sterling 2012].

13.1 **Body budget.** Tokens, wall time, money and human attention are allocated per goal up front. Overspend forces a re-plan, never silent continuation.

13.2 **Fatigue detection.** Degradation signals (rising prediction error, repetition, contradiction of earlier established facts) are measured continuously.

13.3 **Forced nap.** On fatigue: checkpoint, consolidate the episode (3.1), restart with a fresh context rebuilt from the workspace header. Replaces compaction at 95% full.

**Fixes:** runaway cost; quality decay deep into long sessions.
**Metric:** cost per task; success rate vs. session length.

---

## 14. Where the analogy breaks

- **Ego depletion** largely failed large-scale replication [Hagger 2016]. Do not model "willpower".
- **Left-brain / right-brain personality** is a myth. Only the specific bimanual (Guiard) and interpreter (Gazzaniga) findings are used.
- **Brains learn in weights; Noesis cannot.** All "learning" here is external memory, routing and compiled scripts, which is weaker and must be verified.
- **Analogy is not evidence.** A mechanism being brain-like is not a reason to keep it. Measurement is.

---

## 15. Evaluation: every idea must earn its place

- **Replay corpus.** Real past coding sessions with known outcomes, replayed against Noesis.
- **Ablation flags.** Every numbered mechanism can be turned off independently.
- **Per-idea metric.** Each section above names the metric that decides whether it stays.
- **Bar for keeping a mechanism:** a measurable win on success rate, cost, or human attention, with no regression on safety metrics.

## 16. Comparison with today's harnesses

| Dimension | Typical today | Noesis |
|---|---|---|
| Memory | Flat files injected at start, rarely pruned | Place-indexed, verified, decaying, consolidated offline (3, 4) |
| Context | Compaction on overflow | Capped workspace re-rendered each turn; naps on fatigue (1, 13) |
| Correctness | Model self-assessment | Predictions vs. observations; evidence-gated done (2) |
| Safety | Static rules or a single classifier | Fast veto + premortem + learned caution with extinction (6) |
| Future tasks | Session todo list | Cue-triggered intentions across sessions (5) |
| Routine work | Re-reasoned every time | Compiled habits with devaluation (7) |
| Models | One per session | Asymmetric pair routed by scoreboard (11) |
| Tool output | Raw, appended | Gated, habituated, diffed (8) |

## 17. Initial build order

Ordered by expected value / effort, each with its deciding metric:

0. **Feedback loop** (18.1-18.3) - time from note to pushed branch, fraction resolved without a human rewrite.
1. **Prediction-error loop + evidence-gated done** (2.1-2.6) - false-done rate, loop length.
2. **Place-indexed memory + sleep consolidation with verifiers** (3, 4) - memory precision, stale rate.
3. **Habit compilation** (7.1-7.3) - tokens and latency per task.
4. **Threat appraisal + somatic markers** (6) - prompts per task, near-misses.
5. **Asymmetric model pair** (11.1-11.2) - defects escaping review.

Item 5 was built next after item 2, on 2026-11-22, ahead of 3 and 4. Measured on 295 past sessions, repeated check and ship commands were 8% of tool calls and about 3% of output tokens (a low ceiling for 3, which mostly needs Phase 2 anyway), and denied tool calls were about 1.2% of calls, nearly all already caught by the host's classifier (4). Turns that edit code are corrected about three times as often as turns that don't, and review targets exactly those. See [review.md section 0](review.md#0-what-the-baseline-says).

6. **Intentions** (5.1-5.2), added 2026-11-23 - fire-and-complete rate. 16% of turns end by deferring work, and the next session almost never opens by resuming it ([intentions.md section 0](intentions.md#0-what-the-baseline-says)).

---

## 18. Teaching signal: human feedback

**Science.** Besides self-generated prediction error (Section 2), the brain learns from instructive error signals. In the cerebellum, climbing fibers deliver an error signal that tells the circuit what it got wrong, and that drives correction [Marr 1969; Ito 2001].
Self-monitoring can only catch errors the system can already recognize. An outside teacher catches the rest.

18.1 **Annotate episodes.** The human attaches a comment to any episode (an event, action or output) from inside the session, a visual trace viewer, or the CLI.

18.2 **Route to a fixer.** Each note becomes a brief for a headless coding agent working on Noesis itself, in an isolated worktree and branch.

18.3 **Close the loop on the note.** The fixer's status and reply land back on the note, so the human sees the outcome where the comment was made.

18.4 **Consolidate feedback.** Sleep clusters notes into themes, so repeated small complaints become mechanism changes (3.4).

**Fixes:** feedback that dies in chat history; harness improvements that depend on the human remembering to file them.
**Metric:** time from note to pushed branch; fraction of notes resolved without a human rewrite.
Design: [feedback-loop.md](feedback-loop.md).

---

## References

Starting points for further reading. Verify details before citing externally.

- Altmann, E. M., & Trafton, J. G. (2002). Memory for goals: An activation-based model. *Cognitive Science*.
- Aron, A. R., Robbins, T. W., & Poldrack, R. A. (2004). Inhibition and the right inferior frontal cortex. *Trends in Cognitive Sciences*.
- Bechara, A., Damasio, H., Tranel, D., & Damasio, A. R. (1997). Deciding advantageously before knowing the advantageous strategy. *Science*.
- Botvinick, M. M., Braver, T. S., Barch, D. M., Carter, C. S., & Cohen, J. D. (2001). Conflict monitoring and cognitive control. *Psychological Review*.
- Carroll, T. J., Herbert, R. D., Munn, J., Lee, M., & Gandevia, S. C. (2006). Contralateral effects of unilateral strength training. *Journal of Applied Physiology*.
- Clark, A., & Chalmers, D. (1998). The extended mind. *Analysis*.
- Cowan, N. (2001). The magical number 4 in short-term memory. *Behavioral and Brain Sciences*.
- Damasio, A. R. (1994). *Descartes' Error*.
- Daw, N. D., Niv, Y., & Dayan, P. (2005). Uncertainty-based competition between prefrontal and dorsolateral striatal systems for behavioral control. *Nature Neuroscience*.
- Ebbinghaus, H. (1885). *Über das Gedächtnis*.
- Friston, K. (2010). The free-energy principle: a unified brain theory? *Nature Reviews Neuroscience*.
- Gazzaniga, M. S. (2000). Cerebral specialization and interhemispheric communication. *Brain*.
- Gollwitzer, P. M., & Sheeran, P. (2006). Implementation intentions and goal achievement: A meta-analysis. *Advances in Experimental Social Psychology*.
- Graybiel, A. M. (2008). Habits, rituals, and the evaluative brain. *Annual Review of Neuroscience*.
- Guiard, Y. (1987). Asymmetric division of labor in human skilled bimanual action. *Journal of Motor Behavior*.
- Hagger, M. S., et al. (2016). A multilab preregistered replication of the ego-depletion effect. *Perspectives on Psychological Science*.
- Kirsh, D., & Maglio, P. (1994). On distinguishing epistemic from pragmatic action. *Cognitive Science*.
- Ito, M. (2001). Cerebellar long-term depression: characterization, signal transduction, and functional roles. *Physiological Reviews*.
- Klein, G. (2007). Performing a project premortem. *Harvard Business Review*.
- Koechlin, E., Ody, C., & Kouneiher, F. (2003). The architecture of cognitive control in the human prefrontal cortex. *Science*.
- LeDoux, J. (1996). *The Emotional Brain*.
- Marr, D. (1969). A theory of cerebellar cortex. *Journal of Physiology*.
- Mattar, M. G., & Daw, N. D. (2018). Prioritized memory access explains planning and hippocampal replay. *Nature Neuroscience*.
- McClelland, J. L., McNaughton, B. L., & O'Reilly, R. C. (1995). Why there are complementary learning systems in the hippocampus and neocortex. *Psychological Review*.
- Menon, V., & Uddin, L. Q. (2010). Saliency, switching, attention and control: a network model of insula function. *Brain Structure and Function*.
- Miller, G. A. (1956). The magical number seven, plus or minus two. *Psychological Review*.
- Monsell, S. (2003). Task switching. *Trends in Cognitive Sciences*.
- Nader, K., Schafe, G. E., & LeDoux, J. E. (2000). Fear memories require protein synthesis in the amygdala for reconsolidation after retrieval. *Nature*.
- O'Keefe, J., & Dostrovsky, J. (1971). The hippocampus as a spatial map. *Brain Research*.
- Pashler, H. (1994). Dual-task interference in simple tasks. *Psychological Bulletin*.
- Raichle, M. E., et al. (2001). A default mode of brain function. *PNAS*.
- Roediger, H. L., & Karpicke, J. D. (2006). Test-enhanced learning. *Psychological Science*.
- Schultz, W., Dayan, P., & Montague, P. R. (1997). A neural substrate of prediction and reward. *Science*.
- Sterling, P. (2012). Allostasis: a model of predictive regulation. *Physiology & Behavior*.
- Sweller, J. (1988). Cognitive load during problem solving. *Cognitive Science*.
- Tononi, G., & Cirelli, C. (2014). Sleep and the price of plasticity. *Neuron*.
- Tulving, E., & Thomson, D. M. (1973). Encoding specificity and retrieval processes in episodic memory. *Psychological Review*.
- Wegner, D. M. (1987). Transactive memory. In *Theories of Group Behavior*.
- Yerkes, R. M., & Dodson, J. D. (1908). The relation of strength of stimulus to rapidity of habit-formation. *Journal of Comparative Neurology and Psychology*.
- Zeigarnik, B. (1927). Das Behalten erledigter und unerledigter Handlungen. *Psychologische Forschung*.
