# Where can the CLI compile independently?

Reproduce the report from the repository root with Python 3.13. Select
another library with `--package soldr-daemon` or omit `--sample` for an
unweighted graph. The command accepts plain or gzipped #4961 samples.

```sh
uv run --no-project --python 3.13 python ci/cli_graph.py \
  --sample perf/cli-partition/baseline/cold.json.gz > /tmp/cli-graph.json
jq '.weighted_chain.longest_chain, .modules.cycles' /tmp/cli-graph.json
jq '.module_edges[] | select(.target == null)' /tmp/cli-graph.json
```

## Workspace at 15c597c9c

The table gives the transitive reduction of the normal workspace graph.
Each row waits for metadata from the libraries on its right. The JSON
retains direct dependencies even where another path already exists.

| Package (omit `soldr-`) | Prerequisites |
|---|---|
| platform | — |
| core | platform |
| fetch, cache, nextest-wrapper | core |
| agent, cli-build | fetch |
| daemon | cache |
| cli-remote | fetch, cache |
| cli-diagnostics | daemon |
| cli | agent, cli-build, cli-remote, cli-diagnostics |

The three CLI libraries are independent. The longest internal chain
runs through diagnostics, daemon and cache. Summing normal library
durations along it gives 34.71 s in the cold sample. That sum omits
third-party waits and counts overlapping work twice. The trace shows why
it cannot predict elapsed time by itself. The daemon ran from 50.74 to
59.56 s, but diagnostics and the CLI started at 56.42 and 56.83 s.
The CLI library ran for 19.90 s before the final 1.01 s binary build.

Fetch finished at 43.55 s, before cache started at 49.19 s. In the
workspace test sample, the fetch and daemon test copies finished at
24.78 and 34.97 s, well ahead of the CLI test copy at 56.11 s.
These traces favor reducing the CLI first. Recheck the other crates
when the CLI shrinks, especially the daemon metadata that unblocks
diagnostics. The daemon's admission, progress, server and compile-limit
modules form a cycle. Splitting those requires changing the flow of
admission state. Fetch has one large top-level module, so profile its
submodules before choosing a boundary.

## CLI coupling

The scan reached 447 library source files. The remaining file is the
binary shim. One strongly connected component contains 115 top-level
groups. A cycle starts at `agent_cmd.rs:60`, reaches the front door,
uses a constant from the dispatch module in
`cargo_front_door/disk.rs:10`, then returns through
`soldr_main_dispatch.rs:224` and `host_agent_cmd.rs:50`.

These counts cover explicit normal references **within that component**.
A site counts once per source line and root symbol. Outgoing peers count
distinct target groups. Imports can supply many uses.

| Group | Outgoing sites | Outgoing peers | Incoming sites |
|---|---:|---:|---:|
| cargo_front_door | 118 | 30 | 43 |
| toolchain | 57 | 20 | 26 |
| gc | 37 | 7 | 3 |
| ci_test | 20 | 5 | 5 |
| cache | 17 | 6 | 16 |
| remote_build | 11 | 5 | 24 |
| broker_server | 9 | 4 | 12 |
| verdict | 5 | 4 | 7 |
| install | 3 | 3 | 3 |

### Experiments worth comparing

- **GC.** Leave `gc/auto.rs` in the facade to perform disk probes
  (line 17) and porcelain pruning (line 140). Pass observations to
  policy code. Moving the disk query to platform and the porcelain
  helper into cache could also remove those two edges but leaves 35
  other references, including 17 to CLI argument types and nine to
  cache commands. Discovery and inventory can use the existing cache
  library. Keep ownership checks in the caller or a daemon-dependent
  library. Moving `pressure.rs:478` or `stale_targets.rs:182` directly
  to cache would create a cycle through the daemon.
- **Broker.** Group lease, identity, policy, image watch, inventory,
  endpoint ownership, debug, idle and retry together. The two remaining
  explicit production references into the facade are the command shape
  and eligibility checks at `broker_inventory.rs:335-336`. Test moving
  those predicates with the group or passing the decision in.
- **Front door and CI.** Compare putting syntactic Cargo selection in
  cli-build with a dedicated planning library. This lets
  `ci_test/canonical_profile.rs` reuse the same representation. The
  other five front-door references from CI handle process lifetime and
  tool acquisition. Keep execution and dispatch together. Preserve
  sibling independence when extending existing libraries.
- **Toolchain.** Extract home selection and timeout policy before
  attempting installation. `binaries.rs` and `toolchain_readiness.rs`
  use both, and `toolchain_lower.rs` calls installation back through
  the toolchain module.
- **Remote.** Keep the porcelain decision in the caller
  (`remote_build/auto.rs:117`) and extend cli-remote for data processing
  where its current dependencies suffice. A whole-group move would also
  pull in trampoline, sign-in, binary resolution and Python detection.

## Reading the JSON

`workspace`, `workspace_with_build` and `workspace_with_tests` show
cumulative contexts. A dev-only back edge can appear in the last
view. The union includes all target conditions, which can be mutually
exclusive. Inspect `condition`, `kind`, `site` and `via` in
`manifest_edges` or `module_edges` before changing an interface.
`components` contracts cycles. `independent` lists pairs (`left` and `right`)
with no path either way. `dependents[name].transitive` lists the
consumers of a node. The weighted view uses
`library_seconds[name].seconds` for normal library units, assigning zero
to absent units.
Use a full build for comparisons.

The module report is advisory. It follows ordinary file modules,
literal paths and includes, root re-exports and explicit Rust paths.
It groups nested files under their first module, masks comments and
literals, and records unresolved symbols with a null target. At this
revision 34 test references were unresolved. Macro expansion, inline
module scope, conditional aliases and unqualified names can add or
remove edges. Verify proposed cuts with real builds. This analysis
leaves the shared gate graph in `ci/crate_graph.py` unchanged.
