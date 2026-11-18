# Security Policy

Noesis gates destructive actions and stores session logs that may contain secrets, so security reports are taken seriously.

## Reporting a vulnerability

Please **do not open a public issue**. Email **tchoedak@gmail.com** with:

- a description of the issue and its impact
- steps to reproduce, or a proof of concept
- affected version or commit

You should receive an acknowledgement within 72 hours. We will keep you informed through the fix and credit you in the release notes unless you prefer otherwise.

## Scope

Of particular interest:

- Bypasses of the threat appraisal layer or the caution ratchet (inspiration 6.1, 6.6).
- Ways for an agent to lower protections without human confirmation.
- Secret leakage through episode logs, memory, or exports.
- Access to the `noesisd` socket from another user.

## Supported versions

Noesis is pre-release. Only the latest `main` is supported.
