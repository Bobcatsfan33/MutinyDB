# Serverless MutinyDB: scale-to-zero tenants

MutinyDB was built to sleep. A slept tenant is bytes on the storage backend plus one registry row
(M7). Its wake costs O(checkpoint + suffix), not O(history), and the first request for it is what
wakes it. Serverless operation turns those mechanics into an operating mode:

- compute exists only while some tenant is being used;
- the platform's stop signal is a graceful sleep, not a crash;
- a cold start is a bounded wake, never a crash replay.

This document is the contract for that mode. It ships in three phases. Each phase has an exit
gate that runs in CI, in the same style as M1–M8. A phase is done when its gate is green, not
when its code is merged.

| Phase | What it gives you | Durability while awake | Where it runs |
|---|---|---|---|
| **S1: scale to zero** (this PR) | Idle tenants sleep. An idle process exits. SIGTERM drains. | Local durable disk, as today | Knative / KEDA / Cloud Run / systemd with a **persistent volume** |
| S2: stateless compute | Any node can wake any tenant. Tenant images live in object storage. Single writer is enforced by leases. | Local durable disk until sleep | Same, plus multi-node with no shared volume |
| S3: ephemeral compute | Every acknowledged commit is durable in object storage before the reply | Object storage | Lambda-style ephemeral disks, spot nodes |

Every phase is **optional**. Unset `serverless` and `mutinyd` behaves exactly as before: tenants
sleep only on operator request, and the process runs until `/shutdown`. Air-gapped and
classified enclaves run S1 on Kubernetes (Knative or KEDA) with no cloud dependency at all.

## S1: scale to zero (shipped)

### Configuration

```json
"serverless": { "idle_sleep_secs": 300, "exit_after_idle_secs": 600 }
```

| Field | Default | Meaning |
|---|---|---|
| `idle_sleep_secs` | `0` (off) | A resident tenant with no admitted request for this long is slept through the ordinary M7 path: drain, compact, checkpoint, close. |
| `exit_after_idle_secs` | `0` (off) | Once no tenant has been resident for this long, `mutinyd` exits **0**. Requires `idle_sleep_secs`; setting it alone is refused at startup. |

### Guarantees

1. **Exactly once across sleeps.** A request that races a sleep (idle reaper, operator
   `/fleet/sleep`, SIGTERM) is never dropped and never applied twice. When the worker closes, it
   returns every job still queued, or arriving on a stale sender, **unexecuted**
   (`Reply::Rerun`). The admission boundary then dispatches the job again, which wakes the
   tenant. A job that ran is never re-sent. Re-dispatch is bounded at 60 s and counted in
   `mutiny_redispatched_total`.
   - This also fixes a latent M7 bug. On `main`, a write that raced an operator `/fleet/sleep`
     failed with `Internal: the worker dropped the job`.
   - Gate: `writes_under_continuous_forced_sleeps_are_exactly_once` runs ~120 forced sleeps
     against 6 concurrent writers. It produces ~600 re-dispatches, and all 240 writes are counted
     exactly once.
2. **One open plane per tenant.** A per-tenant transition lock is held from a sleep's drain until
   `live` is cleared. Wakes take it before opening the plane, so a tenant directory is never
   opened twice. Serving a resident tenant never takes the lock. Lock order: transition, then
   fleet, then registry.
3. **The idle test is repeated under the lock.** A request that arrives between the reaper's
   scan and its sleep keeps the tenant awake.
4. **Stopping is draining.** `mutinyd` maps SIGTERM and SIGINT to a fleet-wide sleep, the same
   path as operator `/shutdown`. That covers `docker stop`, Kubernetes, Knative, Cloud Run and
   systemd. The registry records every tenant `asleep`, so the next process wakes each one
   through its checkpoint. Crash replay stays what it was: only for a process that actually died.
5. **Scale-to-zero exit is clean.** The process exits only after every tenant has been
   non-resident for `exit_after_idle_secs`, which means every touched tenant is asleep with a
   checkpoint. The exit status is 0.
6. **One process per data directory.** `mutinyd` holds an exclusive OS lock on
   `<data_dir>/.mutinyd.lock` for its whole life, so a second process on the same directory is
   refused at startup. That second process could be an overlapping rollout or a stray restart.
   The OS releases the lock if the process dies, so a crash never blocks the successor.
   - The lock is local-filesystem strength: on NFS or EFS, lock semantics depend on the mount.
     Cross-node single-writer is S2's lease.

### Exit gate (`crates/mutinyd/tests/serverless_gate.rs`, the real binary)

| Test | Asserts |
|---|---|
| `an_idle_tenant_sleeps_and_wakes_bounded_with_identical_answers` | The reaper sleeps the tenant. The next read is byte-identical to the live read and wakes through the checkpoint. |
| `traffic_racing_the_reaper_is_neither_dropped_nor_double_applied` | Bursts across idle sleeps: every write is acknowledged and counted once. |
| `writes_under_continuous_forced_sleeps_are_exactly_once` | The adversarial form: back-to-back sleeps under concurrent writers. |
| `an_idle_process_exits_by_itself_and_a_fresh_one_wakes_from_checkpoints` | Exit 0, the tenant is `asleep`, and the fresh process answers identically with zero replay wakes. |
| `sigterm_is_a_graceful_fleet_wide_sleep` | SIGTERM exits 0, every tenant is `asleep`, and the restart does no replay. |
| `exit_after_idle_without_idle_sleep_is_refused_at_startup` | A misconfiguration is refused loudly. |
| `a_second_mutinyd_on_the_same_data_directory_is_refused` | An overlapping process is refused. After the first exits, a successor starts. |

### Deploying S1

S1 keeps the current durability model: one writer per data directory, on durable disk. In
Kubernetes that means **one replica** with a persistent volume. Scale-to-zero comes from the
platform, not from extra replicas:

- **Knative Serving** ([`deploy/serverless/knative-service.yaml`](../deploy/serverless/knative-service.yaml)):
  `minScale: 0`, `maxScale: 1`, and a PVC.
  - This needs Knative's `kubernetes.podspec-persistent-volume-claim` and
    `kubernetes.podspec-persistent-volume-write` features enabled.
  - A revision rollout briefly overlaps pods. The data-directory lock (guarantee 6) makes the new
    pod fail fast and retry until the old one has drained, instead of becoming a second writer.
  - Knative's own idle window does the scale-down. Set `idle_sleep_secs` below it so the
    SIGTERM finds tenants already asleep.
  - Leave `exit_after_idle_secs` at 0 here. Knative owns the process lifetime.
- **KEDA HTTP add-on** with a Deployment and PVC: the same rule applies.
- **Cloud Run** with a mounted volume (Filestore/NFS), or **ECS/Fargate with EFS**:
  - Set `exit_after_idle_secs` when the platform starts tasks on demand and should see the
    process leave on its own.
  - Keep the instance limit at 1 per data volume.
- **systemd socket activation, or a plain container with `--restart on-failure`:**
  `exit_after_idle_secs` makes an idle host free its RAM.

Cold-start latency is process start plus the M7 bounded wake. The `m7_fleet_sim` published
p50/p99 is the wake half of that number.

**Not supported in S1:** more than one replica against the same volume, or ephemeral disks. Both
would break single-writer durability. S2 and S3 lift them.

## S2: stateless compute (next)

**Goal:** any compute node can wake any tenant, with no shared volume. Object storage (S3, GCS,
Azure Blob, MinIO on-prem) holds the slept tenant.

- **The tenant image.** At sleep, after compaction, the tenant directory is a bounded set of
  files: snapshot, retained-log suffix, plane checkpoint and taint ledger.
  - Upload each file content-addressed (BLAKE3, the hash substrate already uses), then write a
    `tenants/<name>/image-<generation>.json` manifest listing them.
  - Unchanged files are not re-uploaded, so a sleep costs the delta.
- **Wake.** If the local directory is absent or older than the newest image, hydrate it from the
  image, verify every file's hash, then take the existing M7 bounded-wake path unchanged.
  - A missing or mismatched object is refused by name, the same fail-closed rule as a missing
    checkpoint.
- **Single writer across nodes: a lease with fencing.**
  - `tenants/<name>/lease` is created with a conditional put (`If-None-Match: *`) and renewed
    with `If-Match: <etag>`.
  - The lease carries a monotonically increasing **generation**.
  - A sleep publishes its image only with a conditional put whose precondition is the lease
    generation it woke under. A zombie node whose lease was taken over cannot publish: its write
    fails, and it discards its local state.
  - Use `object_store`'s `PutMode::Create` and `PutMode::Update`, already a dependency of the
    admitted substrate component. Every major object store supports these conditional writes.
- **Routing.** A thin stateless front door (or the platform's own routing) sends a tenant's
  requests to the node holding its lease. A node that receives a request for a tenant leased
  elsewhere answers `307` to the holder, or takes the lease over if it has expired.
- **Durability boundary (explicit):** writes since the last sleep live only on the awake node's
  local disk until the next sleep. S2 therefore still requires durable local disk while awake,
  and S3 removes that requirement.
- **Exit gate:**
  - Two `mutinyd` processes, no shared directory, against MinIO.
  - Tenant A slept on node 1 wakes on node 2 with byte-identical answers.
  - A zombie node 1, its lease expired, cannot publish (the conditional put fails and it
    discards its state).
  - The kill matrix runs across nodes.
  - Hash corruption of any image object is refused by name.

## S3: ephemeral compute (then)

**Goal:** no durable local disk at all. An acknowledged write survives the node vanishing.

- Ship WAL segments to object storage on commit, using group commit to amortize round trips.
  `substrate-store`'s `RemoteTier` already names `segment_key`, and wiring it under the composed
  store is the open M8 item this builds on.
- A commit is acknowledged only after its segment's conditional put succeeds under the current
  lease generation, which fences zombie writers at commit time rather than at sleep.
- Wake becomes the image (S2) plus the shipped segments after it. Page-granular lazy hydration
  (substrate ≥ v1.5's warm set, one coalesced `get_batch`) brings wake to about 1 RTT to the
  object store, the property already measured on the component track.
- **Exit gate:**
  - Kill -9 a node mid-burst on an ephemeral disk.
  - Every write that was acknowledged before the kill is present after a wake on another node;
    every unacknowledged write is either absent or present whole, never partial.
  - Publish p50/p99 commit latency against the object store in the same region.

## Federal and air-gapped deployments

Serverless is a deployment option, never a requirement, matching the customer-hosted model:

- **S1** needs only Kubernetes with Knative or KEDA, plus a PVC. It works disconnected.
- **S2 and S3** need an S3-compatible object store. MinIO or the customer's on-prem object
  storage keeps both inside the enclave. AWS GovCloud and Azure Government provide the managed
  equivalents.
- Nothing in any phase phones home, and the lease and image protocols use only the customer's
  own bucket.
