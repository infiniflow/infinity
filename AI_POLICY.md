# Infinity AI Policy

Infinity welcomes AI-assisted development. This file is about **how humans and
AI collaborate on contributions**, so that maintainers can keep the engine
correct, reviewable, and safe. It becomes machine-checked by the `pr-assistant`
workflow (`.github/workflows/pr-assistant.yml`).

## Principles

1. **AI is a normal engineering tool.** Models, agents, and IDE assistants are
   allowed and encouraged when they improve quality or speed.
2. **A human remains accountable.** Whoever opens a PR owns the change:
   correctness, security, cross-engine compatibility, tests, and follow-up
   fixes.
3. **Understanding is mandatory.** If you cannot explain the change in your own
   words, it is not ready to submit.
4. **Reviewer time is scarce.** Low-effort AI output that shifts the real work
   onto maintainers will usually be closed.
5. **A database needs evidence.** Planner, executor, storage, transaction, and
   on-disk-format changes need tests that can falsify the implementation.

## What is allowed

You may use AI to explore the codebase, draft implementations, generate
alternative designs, help with formatting and mechanical edits, and to review
your own diff locally. Agent-opened PRs are welcome, provided a responsible
human is named.

## What is not allowed

1. **An ownerless PR.** Every PR must name a human who has read the final diff,
   can explain it, and will answer review questions.
2. **AI replies as a substitute for thinking.** Do not paste a model transcript
   as your answer to a maintainer question.
3. **Slop.** Code that does not compile or pass lint, tests that mirror the
   implementation, unrelated diffs, unexplained dependency changes.
4. **Silent divergences from the reference engine.** This port is judged against
   the C++ engine byte-for-byte where the format is shared. A change that
   quietly diverges, without a note and a gate result, is a defect even if it
   passes CI.

## Self-review before requesting review

Generated code fails in patterns hand-written code rarely does. Check for:

- **Hallucinated interfaces.** Calls to functions, settings, or SQL behaviour
  that do not exist, or behave differently than the model assumed.
- **Plausible-but-wrong edge cases.** NULL, overflow, empty input,
  non-UTF-8, negative zero, timezone/precision — verify against the C++ engine,
  not the model's memory of "how databases work".
- **Tests that mirror the implementation.** A test that re-derives the expected
  output from the same logic proves nothing; expected values must come from an
  independent source (the reference engine, a spec, or hand computation).
- **Swallowed errors.** `unwrap_or_default`, broad `match _ =>`, dropped
  `Result`s inserted to make the code compile.
- **Dead abstraction.** Traits, generics, helpers, and config knobs no second
  caller needs.
- **Comments that describe intent rather than behaviour.**
- **Divergence from neighbouring code.** If the surrounding module solves the
  same problem differently, follow it or explain why not.

## AI declaration (required)

Every PR must fill in the `## AI assistance` section of the template:

- `AI usage:` — describe the assistance and scope. Write `None` if no AI was
  involved beyond ordinary autocomplete, spell check, or linter suggestions.
  Describe the work, not the vendor: do not include product, model, or provider
  names.
- `Responsible human:` — `@your-github-id`, a real human account. For a
  bot-authored PR it must be the human who owns it.
- Tick the attestation checkbox exactly as written.

## Quality bar

- Prefer small, reviewable PRs over agent-produced megadiffs.
- Bug fixes include a regression test where practical.
- Planner / executor / storage behaviour adds or updates logic tests with
  deterministic expected output.
- Performance claims include before/after measurements, not anecdotes.
- "No Test" requires a real reason, not convenience.

## Reviewing

Review the change, not the tool. At least one human must have read the diff
before merge; approvals from AI review bots do not count. One probing question
("why is this safe when the snapshot is stale?") reveals more than ten style
nits CI already handles. Read the tests first: verify they can fail, and that
their expected values come from an independent source.

## Relationship to other docs

| Doc | Role |
| --- | --- |
| `AI_POLICY.md` (this file) | Community rules for AI-assisted contribution and review |
| `AGENTS.md` + `rust_engine/docs/*` | How coding agents should work inside this repository |
| `.github/pull_request_template.md` | PR checklist (summary, tests, type, AI declaration) |
| `.github/workflows/pr-assistant.yml` | The automated gate that enforces this policy |
