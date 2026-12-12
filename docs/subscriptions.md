# Running dizzi on a Claude or ChatGPT plan

Status: the ChatGPT plan provider is built (`crates/dizzi-loop/src/chatgpt.rs`; sign in from `dizzi providers`, then `--model chatgpt:<model>`). Verified live on 2026-12-12: the browser sign-in and the plan's model list. A session with a tool call is not yet confirmed: see "Open questions". Terms read 2026-12-12 (sources at the end).

The question: can `dizzi run` use a Claude subscription or a ChatGPT (Codex) plan instead of per-token API keys?

## Answer

| Plan | dizzi's own loop (`dizzi run`) | dizzi inside the vendor's harness |
| --- | --- | --- |
| Claude (Pro, Max, Team, Enterprise) | **No.** Anthropic does not allow it. | **Yes, already built:** dizzid's hooks in Claude Code (`docs/hooks.md`). |
| ChatGPT (Go, Plus, Pro, Business) | **Yes, sanctioned** (preview): "Sign in with ChatGPT" with plan usage for open-source clients. Built: `dizzi providers` → ChatGPT plan. | **Yes, already built:** dizzid's hooks in Codex. |

## Claude: use the hooks, do not build a provider

Anthropic's Claude Code legal page ("Authentication and credential use"):

- OAuth "is intended exclusively for purchasers of Claude ... subscription plans and is designed to support ordinary use of Claude Code and other native Anthropic applications."
- "Developers building products or services that interact with Claude's capabilities, including those using the Agent SDK, should use API key authentication."
- "Anthropic does not permit third-party developers to offer Claude.ai login into their own applications ... developers may not collect, store, or intermediate Claude.ai credentials or session tokens." Anthropic "may [enforce] without prior notice."
- Allowed: "an end user signing in to the unmodified Claude Code binary with their own Claude subscription."

So the options are:

1. **Read Claude Code's stored token and call the Messages API.** Rejected: this is exactly the "collect, store, or intermediate" case. On 2026-12-11 a spike showed the Messages API does accept such a token as `Authorization: Bearer`. The API accepting it does not make it permitted, and the account can be cut off without notice.
2. **Drive the unmodified `claude` binary** (`claude -p --output-format stream-json`) as a backend. Permitted for the human's own subscription. But then Claude Code runs the loop and the tools, not dizzi: no dizzi sandbox, no output gate, no header. That is option 3 with an extra layer.
3. **dizzid's hooks in Claude Code.** Already built. Memory, predictions, the evidence gate, review and intentions all run there today, on the subscription.

Recommendation: 3. `docs/agent-loop.md` already says `dizzi run` "cannot run on a Claude subscription the way Claude Code does"; that stays true.

## ChatGPT: a plan-usage provider

OpenAI publishes a flow for open-source, locally run clients to use the signed-in user's ChatGPT plan through the public Responses API (`developers.openai.com/siwc`, section "ChatGPT plan usage"). OpenCode, Pi, OpenClaw and T3 are listed as open-source integrations. It needs no commercial client ID: the client registers itself per user ("dynamic registration"). The commercial waitlist is only for paid or remotely hosted apps.

dizzi must **not** read `~/.codex/auth.json`. Those tokens belong to Codex's own OAuth client; the docs say "your app should read its own token file". dizzi signs in on its own and gets its own client.

### What changes

**A new provider `chatgpt`** (`--model chatgpt:<slug>`), separate from `openai`, because it differs in auth, request shape, model list and pricing. It reuses `responses.rs`'s translation and stream parsing.

- **Request** (the docs' "Preview limitations"). `responses::body` today sends `max_output_tokens`, which this route rejects, so the plan shape drops it. Already compatible: `store: false`, `stream: true`, `instructions`, the whole history in `input`. Tools: the page says function tools go "in namespaces or [through] `additional_tools` input items". Whether plain top-level `tools` is refused, and what a namespace looks like on the wire, is not in the pages read: check the Responses API reference, then one live request. `reasoning.encrypted_content` is not on the unsupported list; confirm it live too. No hosted tools (web search depends on the account), so `Caps` stay `web: false`.
- **Models**: `GET https://api.openai.com/v1/models` with the token returns `models[]` (`slug`, `display_name`, `visibility`), not `data[].id`. `setup::models` learns this shape, keeping `visibility == "list"` in the server's order.
- **Pricing**: no per-token price. A new `Pricing::Plan` shows "ChatGPT plan" where the cost line shows dollars, and never $0.00, which would read as free.
- **Errors** (the docs' "Errors and recovery"). Admission failures can come as `{"detail": ...}` before a stream opens. The `subscription_sharing_*` codes each get a sentence; for example, `usage_limit_exceeded` (429) says to check chatgpt.com/settings/usage and must not be retried as a rate limit. **Never fall back to an API key**: OpenAI does not, and a silent switch to per-token billing is the kind of silent failure AGENTS.md forbids.

**Sign-in** (`dizzi providers` → ChatGPT → "Continue with ChatGPT"), following the docs' "Registration and sign-in":

1. Host id: a `urn:uuid:<v4>` made once, kept in `~/.dizzi/chatgpt-host`.
2. Browser to `https://auth.openai.com/api/accounts/authorize` with `client_id=dynamic_agent_client` (first time; the issued `oaiapp_...` id afterward), `agent_name_hint=dizzi` (first time only), `ext_agent_host_id`, scopes `openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`, `resource=https://api.openai.com/v1`, `state`, `nonce` and PKCE S256. The loopback is `http://127.0.0.1:<port>/auth/callback`; only the port may vary.
3. Callback: check `state`, keep the issued `client_id`, exchange the code at `https://auth.openai.com/api/accounts/oauth/token` (no secret).
4. Validate the ID token (signature against OpenAI's JWKS, `iss`, `aud` = issued client id, `exp`, `nonce`). Check that the granted scopes include `chatgpt.tokens.use.direct`; without it, sign-in is kept but plan use is off and the run refuses to start.
5. Store one JSON record (identity, client id, host id, tokens, scopes, expiry) in `~/.dizzi/chatgpt-key`, 0600, written atomically. The `*-key` name keeps it out of the bash sandbox's reach.

Most of this exists in `crates/dizzi-loop/src/mcp/oauth.rs`: PKCE, `state`, the loopback listener, the browser, the token request, the 0600 store and refresh. Factor those out rather than copy them. New: dynamic registration's parameters, ID-token verification (RSA, with `ring`, already a dependency), and the scope check.

**Refresh**: access tokens last 1 hour, refresh tokens 30 days, and each refresh rotates the refresh token. Refresh shortly before expiry, under a file lock: a REPL session and dizzid's review and sleep sessions could otherwise race and get `refresh_token_reused`, which ends the grant. On an unusable refresh token, clear it and ask the human to sign in again.

**Sign-out** (`dizzi providers` → remove): revoke the refresh token at the `revocation_endpoint` from `https://auth.openai.com/.well-known/openid-configuration`, then clear the tokens and keep the client id and host id. If revocation is not confirmed, say so.

**Display** (the docs' "UI/UX guidelines"): "Using ChatGPT plan" next to the model in the prompt label; a one-time note on the first sign-in; the usage-limit message links chatgpt.com/settings/usage.

### Limits to know

- On Plus, the five-hour limit is shared across every app using the plan, Codex included. A long `dizzi run` and a Codex session draw from the same budget.
- A Business workspace admin must allow the app ("External access → Use ChatGPT plan").
- Preview: the request rules may change.

### Tests first

- Pure, in `dizzi-loop`: the authorize URL (first time and returning), the callback check, the plan body (no `max_output_tokens`, tools in their accepted shape), the `models[]` parse, error code to sentence, "refresh now?" from the expiry, and the scope check.
- IO against a local fake auth server and Responses server, as `providers.rs` tests already do: exchange, refresh rotation under the lock, revocation, a 429 `usage_limit_exceeded` that is not retried.
- Live, only with the human's go-ahead: one sign-in, one model list, one two-turn session with a tool call.

The provider is chosen by `--model`, not a mechanism, so it needs no ablation flag.

## Open questions

1. The wire format for tools in namespaces, and whether top-level `tools` is refused (Responses API reference, then one live request). Until then dizzi sends its tools top-level, as on the API key route; a refusal comes back as `subscription_sharing_unsupported_capability` naming the field, and is not retried.
2. Whether dizzid's own sessions (review, sleep) may use the plan, or stay on API keys. Plan usage is "ordinary, individual usage"; background review is a judgment call for the human.

## Sources

- Anthropic, Claude Code legal and compliance: https://code.claude.com/docs/en/legal-and-compliance
- Anthropic, Agent SDK overview (the claude.ai login note): https://code.claude.com/docs/en/agent-sdk/overview
- OpenAI, Sign in with ChatGPT (users, partners, admins): https://learn.chatgpt.com/docs/sign-in-with-chatgpt
- OpenAI, ChatGPT plan usage for open-source clients: https://developers.openai.com/siwc/token-sharing-open-source and its pages `sign-in`, `models-and-inference`, `profiles-and-sessions`, `token-reference`, `errors-and-recovery`, `preview-limitations`, `codex-app-server`
- OpenAI, UI/UX guidelines: https://developers.openai.com/siwc/ui-ux-guidelines
- OpenAI, Codex authentication (`auth.json`): https://learn.chatgpt.com/docs/auth
