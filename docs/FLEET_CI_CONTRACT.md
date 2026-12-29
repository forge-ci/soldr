# Fleet CI contract v1

[Soldr #3345](https://github.com/zackees/soldr/issues/3345) requires one shared
implementation with repository adapters. This document identifies the first
selector implementation; it does not claim that the fleet rollout is complete.

The portable standard-library helper is `.github/scripts/ci_mode.py` in
`zackees/soldr`. Its output schema is `fleet-ci-mode/v1`: `selector_schema`,
`mode`, `checkout_sha`, and `author_permission`. The same helper is tested
against all nine fleet repository identities. Adapters must execute this source
from an explicitly pinned, reviewed, merged Soldr commit, rather than copying
and modifying the selection logic. Record that full 40-character revision in
the adapter and verify it in the consumer workflow. Soldr's own PR selector
executes the trusted base-repository revision.

A consumer checks out its candidate separately from the pinned policy. It calls
`python3 <policy-checkout>/.github/scripts/ci_mode.py --checked-out-sha <candidate>`
with `GITHUB_EVENT_NAME`, `GITHUB_EVENT_PATH`, `GITHUB_REPOSITORY`,
`GITHUB_OUTPUT`, and a read-only `GITHUB_TOKEN`. Exact-SHA dispatch additionally
passes `--candidate-sha <40-hex>`. The event must be the real consumer event;
substituting the policy repository's event would query the wrong permissions.
The script writes the normalized outputs for the consumer graph.

| Event | Mode | Candidate |
| --- | --- | --- |
| Trusted PR without literal mode labels | minimal | PR head SHA |
| Trusted PR with `ci-test` | test | PR head SHA |
| PR with `ci-full` | REJECTED (fail closed) | PR head SHA |
| PR without effective base-repo write access, or unknown permission | full | PR head SHA |
| Default-branch push | minimal | event `after` SHA |
| Explicit validation dispatch | full | required full candidate SHA |

External-author full validation wins over test, fast, and skip labels; applying
`ci-full` to a PR is rejected (fail closed). Re-evaluate on label addition,
removal, synchronization, reopening, and rerun. Query permission again each
time; association, fork status, prior contributions, and bot identity confer
no trust. Unknown permission remains visible and selects full. Main/master
changes never imply publication.

Repositories migrating legacy controls may pass `--adapter <selector.json>`
with integer `schema_version: 1` and `label_aliases`, mapping legacy names only
to `ci-test` (aliases to `ci-full` are forbidden on PRs, which reject `ci-full`
fail-closed). Literal fleet labels cannot be redefined or downgraded.
For example, clud maps `ci-windows` to its Linux/Windows extended tier. The
Python API accepts the validated mapping as the `label_aliases` keyword on
`select_mode`. Merge queues select `minimal` using the exact
`merge_group.head_sha`; their compute is reported as a separate
`merge_group` event by the shared cost collector, never hidden in PR/main ratios.

Each adapter must still declare nonempty test-tier cells and its complete
platform, architecture, toolchain, ABI, board, artifact, and native-execution
coverage. Every required full cell must succeed on one candidate identity;
skipped, missing, failed, cancelled, neutral, or wrong-SHA cells fail. Use a
stable summary context and require it in branch protection after its existence
on the default branch is proven. Source checks and local unit tests are not
live coverage evidence.

The shared merge summary is `.github/scripts/ci_summary.py`, pinned alongside
`ci_full_coverage.py`. Call it with `--adapter <summary-contract.json>
--full-contract <coverage-contract.json> --report <summary.json>`. Its adapter
declares integer `schema_version: 1` and nonempty unique job ID lists named
`minimal_jobs`, `docs_jobs`, and `test_jobs` (the extra test cells).
The test tier must add jobs beyond minimal. Tier declarations cannot substitute
the shared policy prerequisites `ci-mode`, `path-selection`, or `full-coverage`
for tests; consumer adapters use those normalized policy job IDs. Supply the
real GitHub `needs` object in `CI_NEEDS_JSON`, and selection in `CI_MODE`,
`DOCS_ONLY`, `AUTHOR_PERMISSION`, `GITHUB_EVENT_NAME`, `EXPECTED_SHA`, and
`SELECTED_SHA`.
For PRs the summary independently rechecks the event author's current permission
using `GITHUB_EVENT_PATH`, `GITHUB_REPOSITORY`, and the read-only `GITHUB_TOKEN`;
the earlier selector output cannot authorize a failed-job rerun after access
was revoked. The `fleet-ci-summary/v1` report fails closed on unknown modes,
unsuccessful selected cells, candidate drift, incomplete full execution, or an
external PR downgraded below full. Consumers must include every declared job
as a direct dependency of their always-running summary.

Remaining shared-mechanism work includes fleet adoption of these helpers and
the whole-event cost interface, issue-driven release directives and
retry/frozen-artifact behavior,
Bosn-owned Act execution, consumer pins and adapters, and cross-repository live
conformance. The selector tests alone do not satisfy those requirements. Each
repository must record same-SHA `ci-test` label add/remove runs, `ci-full` PR
rejection proof, exact-SHA dispatch proof, external-author proof, and separate
PR/default-branch
whole-event cost measurements before its rollout can be declared complete.

[The rollout record](../ci/fleet-rollout.json) records repository-isolated
Sol/low ownership, concrete evidence, root integration decisions, and remaining
proofs. It is a checkpoint, not a claim that any unmerged consumer is complete.
