## Summary

<!-- One or two sentences: what breaks, where, and what this PR makes happen instead. Link the issue. -->

## Current state

<!-- What happens on the target branch today. A reviewer should be able to reproduce it from this text alone. -->

- Entry point: `...` (SQL statement / Thrift or REST handler / CLI command / SDK call), reached by `...`
- Observed now: `...`
- Expected instead: `...`
- Traced on `main` at `<sha>` (`file:line`); this PR is based on `<sha>`

## What this PR changes

<!-- The smallest complete change. Name the callers, config, migrations and tests it had to reach, plus any user-visible trade-off. -->

- `...`
- Behavior change for existing deployments: none | `...`
- Out of scope: `...` (a separate PR, not stacked on this one)

## Evidence this PR achieves its goal

<!-- Reviewers verify statically and do not run your change. For every result below, give the command and the state it ran on: the base commit or a locally reverted change for the failure, this PR head for the fix. Do not paste model transcripts, long logs or stack traces here - link a gist or wrap them in <details>. -->

**Before the change (failure reproduced)**
```
$ <command>
<output showing the current wrong behavior>
```

**After the change**
```
$ <command>
<output showing the intended behavior>
```

**Regression test**: `<test name>` in `path/to/test`; state how you confirmed it fails without the change and passes with it.

**Not verified**: what you did not run and why (no C++ toolchain, no GPU, needs a live server, ...). Delete this line only when everything above was executed.

## Checklist

- [ ] I described the current behavior, not only my change
- [ ] Every result in Evidence has the command and the state it ran on
- [ ] I ran the narrowest tests for the touched packages (`cargo test -p <crate> ...`, `./scripts/ymake.sh d test_main --gtest_filter=...`, `uv run pytest ...`, or the matching `sqllogictest` suite)
- [ ] This PR is not stacked on another PR
- [ ] I updated the docs where this change requires it
