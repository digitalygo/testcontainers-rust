# Native Podman session model

`lifecycle.rs` explores the finite transition graph with a depth-first search. Assertions check every edge, terminal state, dead end and cycle. No repository DRC, EXP or earlier model covers this boundary. The checker uses only the Rust standard library, edition 2021, with the workspace MSRV (1.89) as its language baseline. The verification toolchain is rustc 1.100.1 (20ddd0171).

## Reproduce from the workspace root

Use the pinned compiler above, Linux and an existing rootless Podman 5.4.2 socket. The public tests need the stock fixtures listed in `testcontainers/tests/podman_rootless.rs`. Only run them on a host authorized for those fixtures.

```bash
set -eu
rustc -V | grep '^rustc 1\.100\.1 (20ddd0171 '
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
rustc --edition=2021 testcontainers/formal/lifecycle.rs -o "$out/model"
"$out/model"
rustc --edition=2021 --test testcontainers/podman-helper/main.rs -o "$out/helper-tests"
"$out/helper-tests"
cargo test -p testcontainers --lib podman_cleanup
cargo test -p testcontainers --test podman_rootless -- --ignored --nocapture
```

The model run alone is not conformance. The helper tests use native HTTP over a controlled Unix socket. The library tests launch the actual embedded executable through `Session`. The public test `cleanup_on_crash_and_lost_create_reply` exercises the ordinary consumer path with a live sibling, external resources and an owned probe killed between server commit and delivery of its create reply.

## Mapping and properties

| State or action | Implementation | Observable check |
| --- | --- | --- |
| `Boot`, `Idle` | `src/core/client/podman_cleanup.rs`: `Session::spawn`, `launch`, readiness frame; `podman-helper/main.rs`: `main` | No `Session` before the random token arrives. `cancelled_create_is_registered_before_eof` rejects an unlabelled request without a POST. |
| `Posting`, `Registered`, `cancelled` | `Session::create`, `protocol::receive`, `Ledger::create` | One helper serializes complete frames. It reserves discovery before POST and records success or ambiguity before replying. Dropping the receiver cannot undo either step. The cancellation test delays a reply past cancellation and checks the exact delete and retry. |
| `eof`, `Discover`, `late` | The sole close-on-exec parent socket closes. The helper finishes any accepted frame before `Ledger::cleanup` and `discover`. | No new submission after EOF. `lost_create_discovers_late_candidates_but_inspects_each_exact_id` drops a POST response, returns an empty first scan, then mixes a foreign ID into a late filtered list. |
| `Inspect`, `Delete`, `cursor` | `Ledger::sweep`, `owned`, `Kind` ordering in `protocol.rs` | Every deletion requires fresh exact identity and session metadata, including `Config.Labels` for containers. `inspect_is_the_authority` checks ID, name and label mismatch. `ownership_is_checked_before_non_forcing_delete` preserves a replacement network and retries a busy volume without force. |
| `Done`, `deleted` | The helper finishes when no obligations remain or its retry window expires. | Within the recovery assumptions, each owned, unshared object is removed at most once and none remain. The public crash test checks final native readback and isolation from the sibling and external owner. |

## Bounds and assumptions

- Initial state: no parent loss, registration, objects or cleanup. At most one allocation per kind, in volume, network, container order. This represents one dependency chain. The helper processes any number of callers sequentially; queue scheduling and repeated same-kind submissions are outside the bound. EOF can interleave with any pre-cleanup phase. A partial frame is equivalent to no submission.
- `Mine` means matching exact identity and token. `Foreign` represents an external, reuse, sibling, or substituted object. A foreign candidate may enter the ledger but never authorizes deletion. `InUse` represents an owned network or volume with an external holder. Model deletion denotes a successful removal, not an attempted DELETE or its response. A lost response after removal is equivalent to absence on the next readback.
- Three sweeps model first-pass list, inspect or delete failure, late commit before the second sweep and eventual recovery. A holder can stay attached or release before the final sweep. Every later sweep restarts with containers. Non-forcing daemon refusal protects dependencies if an earlier container attempt fails. No unbounded scheduler stutter: the peer eventually closes and the helper and daemon get CPU time. The implementation uses bounded requests (60 seconds for create, 5 seconds otherwise) and a 60-second cleanup retry window with backoff. A permanent outage, work exceeding that window, an indefinitely busy resource, or loss of the helper itself can leave objects behind.
- The socket is the trusted local rootless daemon validated by the client. Podman returns canonical JSON, reports committed objects on readback, honors non-forcing deletion and does not permit a different actor to forge this session's reserved label. The token is random, not protection against another process controlling the same user account or API. A cooperating process must not retain the parent endpoint across a raw fork without exec. Normal exec closes it.
- Podman 5.4.2 has no compare-and-delete by session label. The model allows replacement before inspection, not a concurrent delete and same-name recreation between final inspection and DELETE. `NetworkRm` checks container membership by network name, so the helper verifies ID and name, then deletes by name. Volumes have only a name and `RemoveVolume` uses `LookupVolume`, which may resolve a prefix if the exact volume vanishes. The model assumes stable names within this interval. No daemon restart, privileged access or global pruning is part of recovery.
