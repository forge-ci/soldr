# Cache peer transfer pilot (Soldr #5907)

## Decision

Keep this an explicit command for isolated, trusted runs. Retain the normal
Actions, local NVMe, Soldrix and artifact spool paths as defaults. A successful
peer transfer alone does not justify enabling a fleet-wide upload service.

The unit of compatibility is the existing DAG block. A trusted supervisor
supplies its expected ID independently of discovery. Its ordered BLAKE3
piece hashes authenticate fixed byte ranges, so the HTTP origin can keep a
single immutable object per layer. No content-defined repacking or extra
compression is needed. A toolchain, registry, dependency snapshot or delta
can be an independent block. Existing OCI tags, SHA-256 identities and
parent selection remain with the cache owner. Converting an OCI layer
requires a trusted mapping to the corresponding DAG block, including
compression layout. Never substitute a SHA-256 string for a BLAKE3 ID.

Use the [Iroh](https://docs.rs/iroh/) connection and stream types already
wrapped in kernal-api. The cache ALPN is soldr-cache/1, distinct from the
remote-build protocol. One signed grant authenticates one connection, then
each bidirectional stream requests a single big-endian u32 manifest index.
The only payload is the corresponding piece. A clean FIN can still be a
short read. Check both length and digest before atomic installation.
Reuse the connection, verified local chunks and existing chunk GC ownership.

### Alternatives tried on loopback

| Library | Probe result | Decision |
|---|---|---|
| kernal-api with Iroh 1.5 | Sender drop yielded a normal 65536-byte EOF. A reader drop stopped the sender. Another stream recovered 4 MiB. | Reuse endpoint identities and transport. |
| [iroh-blobs 0.105](https://docs.rs/iroh-blobs/0.105.0/iroh_blobs/) | Dropping a transfer at 256 KiB and resuming verified the complete blob while reusing partial data. | Revisit for large pieces. Its store, Bao metadata and unwrapped connection API need adapters to preserve DAG authorization. |
| [Quinn 0.11](https://docs.rs/quinn/) | Reset and recovery worked. Server-only TLS did not identify a client. | Would duplicate endpoint identity and connectivity work. |
| [librqbit](https://docs.rs/librqbit/) | Documentation review only. Private torrent discovery differs from job-scoped leases. | Avoid a second metadata format, tracker and piece namespace. |

None of the debug probes establishes a throughput ranking. The pinned
workspace transport already builds with the project. Other libraries remain
outside the production dependency graph and would need license, maintenance
and native platform review before adoption.

## Running an isolated experiment

The new command is off unless explicitly invoked. Use a separate clean
store per trust domain. A privileged supervisor must own the plan and token
outside the checkout. Never execute a plan supplied by a pull request, or
pass a secret via arguments. Plans select files, outbound destinations and
an optional output that will be replaced. Do not give one to untrusted jobs.
The CLI assumes trusted local inputs. GitHub-hosted and fork seeding must
remain disabled. Retain the original job's fallback on any cache miss.

Export a previously sealed block using the JSON form of
`soldr cache dag inspect`. Set the plan's block field to that object.
For an origin-only trial, a plan has the following shape, with the example
block placeholder replaced by the complete object.

```json
{
  "block": {},
  "origin": "https://cache.example.invalid/immutable/layer",
  "output": "/private/staging/layer.tar.zst"
}
```

```sh
soldr cache peer --store "$STORE" swarm --plan "$PLAN" --block-id "$PIN"
```

Supply the pin through trusted control-plane metadata. The origin must
support Range GETs over HTTPS without redirects. It receives no Signal
credential. Local-only restores need neither URL nor tracker. The current
format accepts raw slices up to 4 MiB, 65536 pieces and a 16 MiB plan.
No file is published at output until every piece verifies. JSON reports
payload bytes by source, reused pieces, reassignments, corrupt responses,
first verified piece and restore time. Restore timing includes final materialization.

For an isolated Signal deployment with authenticated tracker routes, add
a token_file pointing to a fresh audience-bound OIDC token and an allowed
map from trusted host IPs to lan, zone, region or unknown. These are local
hints only. A signed short-lived lease must bind both Iroh identities to the
pinned block. A signed grant does not override the IP allowlist. The peer
protocol never sends the OIDC token. No public discovery or relay is enabled.
Do not infer location from IP similarity. [GitHub's runner context](https://docs.github.com/en/actions/reference/workflows-and-actions/contexts#runner-context)
has no documented datacenter identifier. Trusted inventory may supply a
shared zone or region. Otherwise use unknown and measure connections.

A trusted seeding supervisor may additionally supply a seed object containing
ip, bytes_per_second (262144 to 125000000), seconds (5 to 90), and signer_hex
(the pinned public key of a verified block attestation). Start with a low
rate and one seeder process per host. A bare DAG seal is unsigned. The
supervisor must supply an externally attested block to seed. An unsigned
block can only be restored with an independently trusted pin. A complete local hit without output
can serve for the specified interval. A downloading reader only serves
during its transfer. No foreground producer should wait for seeding.
Keep the existing persistent artifact daemon responsible for durable handoff.
Never count an ephemeral peer as the last durable copy. This command does
not replace the daemon or acknowledge durable remote publication.

## Resource limits and failure model

- Up to four outstanding pieces per download and four serving connections
  per endpoint. Pacing in 64 KiB frames is shared across that endpoint.
  Use host CPU, I/O and network controls for aggregate isolation. No
  automatic machine-wide pressure controller is enabled.
- Discovery runs alongside origin reads. Direct probes only target configured
  hosts. Initial connection elapsed time and a small locality preference
  seed the ordering. Completed requests update the moving average. Available
  lanes take the earliest missing piece in manifest order. Retries are sorted
  by index even when multiple connections drop out of order. At most four
  requests run within an eight-piece window from the first outstanding gap.
  An authoritative origin makes rarity a poor proxy for time to usable
  data. A fast measured origin shortens the budget for slow peers. Without
  that origin, peer recovery still follows the same sequential order.
  A stalled, corrupt or departed
  source loses its lane. Keep the verified prefix and retry elsewhere.
- A reader may leave without warning. Withdrawal and completion are best effort.
  Expiry handles killed jobs. Content failures stay separate from normal EOF.
  Outages with no remaining verified source are cache misses for the caller.
- Disable by removing the explicit command. Stop temporary seeders, let leases
  expire and retain local verified data under normal retention. Do not change
  the Signal reverse proxy or existing fleet store URL as a rollback step.

## Evidence and release gates

A three-reader Linux TCP model used the real archive sizes, tmpfs spools,
SHA-256 verification and rate limits. It is independent of the Rust QUIC
implementation. These numbers do not estimate time saved in live builds.

| Input | Independent GETs | Streaming single spool | Swarm |
|---|---:|---:|---:|
| OBS 185 MB | 5.62 s | 3.18 s | 2.06 s |
| Soldr 224 MB | 6.77 s | 3.85 s | 2.43 s |
| Soldrix 293 MB | 8.82 s | 4.97 s | 3.10 s |

Five trials per case with 4 MiB pieces and 100 MB/s aggregate origin.
A separate 20-run Soldr repeat gave transfer p50/p95 of 6.756/6.778 s
direct, 3.814/3.864 s spooled and 2.389/2.411 s shared. Origin traffic
fell from 673 to 224 MB with 449 MB on peers. A 200 MB/s independent
origin won 1.315 to 1.679 s. The full size sweep (1, 4, 8, 16, 32, 64 MiB)
favored 1 MiB in this model. Preserve existing 4 MiB IDs until measured
protocol costs justify changing producers.

Ten paired trials with six concurrent GCC compiles gave last-job p95
10.127 s direct, 11.857 s spooled and 13.952 s shared. Do not enable by
default. The independent transfer model had 20 quiet process/connection
departures including mid-piece exits. Rust tests cover Iroh streams, signed
grants, replay, local corruption and atomic output.

A separate randomized test ran 20 blocks of six modes with two pinned
GCC builds. Compilation p95 measured 8.146 s with only a download,
9.462 s forwarding, 9.769 s at low priority and 9.009 s at 20 MB/s
and low priority. Even paused forwarding measured 9.943 s. Variation
prevents attributing that entire change to seeding. None of the policies
demonstrated the required safety margin. Decline seeding on active hosts.

No provider or relay spend was incurred. Per 10000 identical three-reader
Soldr groups, the model displaces roughly 4485 GB of origin reads with LAN
traffic. At a marginal $0.01/GB that saves at most $44.85 before serving
costs. With free egress it saves zero bandwidth fees. Relaying all those
bytes at the same price consumes that entire saving.

Require an isolated authenticated route, controlled runner pool and
production-format authorized manifests before measuring two-Dell and
multi-Dell performance. Compare against live cache hits, direct origin and
streaming spool. Gate rollout on full CI p95, throughput and at most 5%
foreground compilation p95 regression. Monitor tracker availability,
authorization denials, peer/origin bytes, retries, corrupt responses,
memory, disk pressure and per-host load. No regional or hosted rollout
until cancellation, off-switches and trust isolation are verified there.

## Cooperative pair pilot (#5927)

A privileged supervisor can opt two managed hosts into complementary
origin reads for one pinned block. Supply `"pair_side": "even"` on the
first host and `"pair_side": "odd"` on the second in the existing plan.
Each needs an HTTPS origin, token file, a signed seeded block with the
supervisor-pinned key, and exactly one distinct partner IP in the allowed
map marked `lan` or `zone`. Only choose a pair when both have available
upload capacity and recent measurements predict a faster restore. Do not
enable on public, untrusted or ephemeral runners. The ordinary defaults
stay unchanged. Remove the optional field on both hosts before downgrading
to a reader with strict plan parsing.

John prioritizes A and C from the origin. Mary prioritizes B and D.
The assignment uses the original zero-based manifest index even if a
reader already has some pieces. Repeated content needs only one local
copy. The earliest outstanding hole bounds the eight-index window. Each
host can read from the origin and its partner concurrently. Both directions
still require separate authenticated tracker grants. There is no new
network message, shared secret, or tracker request per piece.

An empty reply from a partial seeder permits four more reads after
5, 15, 35 and 70 ms, within one deadline. A measured fast origin
shortens that deadline. A missing grant, failed connection or unavailable
piece allows direct recovery. The supervisor assignment is advisory.
A late join, duplicate assignment or early departure may cost extra
origin bytes. No reader waits for a pair to form or delays job exit just
to seed. A source with no valid bytes left is a normal restore miss.

Compare the sum of `origin_bytes` across both readers with the total
distinct payload size. `paired_origin_pieces` counts scheduled-side
origin completions and `paired_rescues` counts opposite-side origin
completions. Neither is a count of bytes discarded in transit. For exact
duplicate accounting use a test origin that logs ranges without credentials.
The paired Rust regression uses three loopback Iroh endpoints and a
separately signed grant on each connection. The third endpoint stands
in for origin bytes. It exercises the scheduler, verified storage and
peer exit, without accessing a deployed tracker or CDN.

### Isolated two-reader measurements

An independent TCP harness installed real archives in isolated Linux
network namespaces. It used a 100 MB/s shared origin and 90 MB/s peer
links. Median time until both verified files were installed was as follows.

| Input | Direct | Single spool | Pair |
|---|---:|---:|---:|
| OBS | 4.262 s | 2.773 s | 2.281 s |
| Soldr | 5.239 s | 3.229 s | 2.859 s |
| Soldrix | 6.822 s | 4.219 s | 3.598 s |

All 51 healthy pairs fetched disjoint origin ranges. Across 20 Soldr
trials per mode the p95 values were 6.711, 4.412 and 3.740 seconds.
Pairing cut origin traffic from 448.52 MB to 224.26 MB. The spool also
used 224.26 MB. The first usable prefix took 156 ms paired versus 96 ms
direct. With a 200 MB/s independent origin and a 25 MB/s peer, pairing
took 5.201 s versus 1.816 s direct. Six concurrent build rounds were too
noisy to establish a safe p95. These results support an isolated pilot
with fast partners. They do not predict live Iroh or CI performance.
