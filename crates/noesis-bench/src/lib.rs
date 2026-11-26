//! Pure rules for noesis's ablation runner (D9, `docs/bench.md`): which
//! commits make tasks, the prompt an arm gets, what a run's transcript says
//! it cost, and the report that compares arms. No IO; `noesis bench` in
//! noesis-cli does the git, the processes and the files.

pub mod record;
pub mod report;
pub mod task;
