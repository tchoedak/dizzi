//! Nap (inspiration 13.3): when the context passes a limit, the model
//! writes a checkpoint and the conversation starts over from it and the
//! workspace header, instead of running into the context window. Pure: the
//! texts the loop sends, and nothing else.
//!
//! The checkpoint request goes where the header goes (a turn-scoped system
//! message), so the history it extends stays byte for byte what was sent
//! and the request reads all of it from the cache.

use crate::header::Ledger;

/// Context, in tokens, at which a session naps by default: 80% of the
/// 1M-token window of the current models, leaving room for a request's
/// tool results and its 64k of output.
pub const DEFAULT_NAP_AT: u64 = 800_000;

/// Whether the next request should be a nap's checkpoint instead.
pub fn due(ledger: &Ledger, nap_at: Option<u64>) -> bool {
    nap_at.is_some_and(|limit| ledger.context_tokens >= limit)
}

/// What the model is asked for before the nap. It follows the header, if
/// there is one, in the same message.
pub fn checkpoint_request(context_tokens: u64) -> String {
    format!(
        "noesis nap: this conversation has reached {context_tokens} tokens of context. After this response it is cleared, and you continue in a fresh one that starts from what you write now and the workspace header. Do not call any tools in this response; calls made in it are not run.

Write a checkpoint for yourself, in at most about 800 words:
- the task and what done looks like
- what is finished, and how you checked it
- what you learned that the code does not say (causes found, approaches that failed and why, the human's preferences)
- the exact next steps, with the files, functions and commands involved

Anything you leave out you will have to find again by reading the workspace."
    )
}

/// The first message of the conversation after a nap.
pub fn wake(ledger: &Ledger, context_tokens: u64, checkpoint: &str) -> String {
    let mut s = format!(
        "[noesis napped: the conversation reached {context_tokens} tokens of context, so it was cleared and this one started fresh. The workspace was not touched: the files you edited, the last check and the git state are in the workspace header. Files you read before are no longer in view; read them again if you need them.]\n\n"
    );
    if checkpoint.trim().is_empty() {
        s.push_str("[You wrote no checkpoint before the nap.]\n\n");
    } else {
        s.push_str("Your checkpoint, written just before the nap:\n\n");
        s.push_str(checkpoint.trim());
        s.push_str("\n\n");
    }
    if let Some(goal) = &ledger.goal {
        s.push_str("The human's request this turn:\n\n");
        s.push_str(goal.trim());
        s.push_str("\n\n");
    }
    if ledger.reviewing {
        s.push_str("[You were answering a second model's review of your last turn.]\n\n");
    }
    s.push_str("Continue from the checkpoint.");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nap_is_due_at_the_limit_and_never_when_off() {
        let mut l = Ledger::default();
        l.context(799_999);
        assert!(!due(&l, Some(DEFAULT_NAP_AT)));
        l.context(800_000);
        assert!(due(&l, Some(DEFAULT_NAP_AT)));
        assert!(!due(&l, None));
    }

    #[test]
    fn the_wake_carries_the_checkpoint_and_the_humans_request() {
        let mut l = Ledger::default();
        l.human_turn("fix the flaky test");
        let w = wake(&l, 812_000, "  done: found the race\nnext: lock it  ");
        assert!(w.contains("812000 tokens"), "{w}");
        assert!(w.contains("done: found the race\nnext: lock it\n"), "{w}");
        assert!(
            w.contains("request this turn:\n\nfix the flaky test"),
            "{w}"
        );
        assert!(!w.contains("second model"), "{w}");
        l.review_turn();
        let w = wake(&l, 1, "");
        assert!(w.contains("You wrote no checkpoint"), "{w}");
        assert!(w.contains("second model's review"), "{w}");
    }
}
