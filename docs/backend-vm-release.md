# GPUI backend release on the production VM

The deployment job accepts the configured GPUI Workload Identity Federation provider and impersonates the GPUI deployment service account. The job pins the project, zone, VM instance ID and SSH host key. Production and private-data rehearsals require all four jobs in the push CI for the same main commit. The production unit files supply their own environment. The release script leaves those files in place.

## First rehearsal

Run the main workflow with `preflight_only=true`, `verify_live_routes=false` and the exact private rehearsal snapshot path. The root-owned snapshot contains `sqlite/` and `binaries/`. The two old server executables must match the running ones. The parent paths must protect the snapshot against replacement. Allow sufficient disk and tmpfs space for two disposable copies. The isolated environment runs on the VM with loopback networking and private copies of the data. The job checks the running units' PIDs, invocation IDs and activation times across the rehearsal.

The VM saves a private receipt for the commit and archives the exact Actions binaries by digest. The first cutover consumes those bytes. Each subsequent release must match the last recorded healthy baseline or have its own verified receipt. Every cutover rehearses the candidate and the previous version against separate copies of a newly frozen snapshot.

## Production host prerequisites

The service owner supplies `/etc/gpui-backend-deploy/ownership.json`, readable by root and protected from non-root modification throughout the parent path. It contains four fields.

- `writer_units` lists `gpui-telegram-server.service` and `fabushi-miniapp-server.service`, in that order. The host must establish that these are all writers to the owned state, including background jobs.
- `owned` lists each owned SQLite path relative to `/opt/fabushi/data`, including nested files.
- `foreign` lists the disjoint SQLite paths belonging to other services. The workflow enumerates names for the inventory check. Only owned databases enter the release snapshot.
- `miniapp_health_port` is the service owner's loopback port for the miniapp's HTTP health endpoint.

The service owner also supplies a root-owned, host-specific executable at `/etc/gpui-backend-deploy/fence`. Each operation must check its effect and exit with failure when it cannot prove the required state. The repository does not install this host integration.

| Operation | Required host behavior |
| --- | --- |
| `check` | Verify complete, exclusive writer ownership, service identity, routing and availability of durable admission controls before disruption. |
| `close` | Drain requests, close mutation ingress and block every GPUI writer from starting, including timers, retries and reboots. Keep unrelated services available. |
| `sealed` | Independently verify the writer-start barrier and closed ingress. The release additionally requires both writer units inactive, a matching inventory and no unexpected open database handles. |
| `enable-writers` | Permit the two writer units to start while mutation ingress stays closed. |
| `ingress-closed` | Verify that ingress still denies mutations. Public read-only status and CIMD probes must reach the candidate. |
| `open` | Admit production traffic after local and public health, version and CIMD checks succeed. |
| `close-ingress` | Close mutation ingress after a public verification failure, preserving service data. |

## Interrupted or unsuccessful releases

The host holds an exclusive deployment lock. Its private transaction journal and verified snapshots live in `/var/lib/gpui-backend-deploy`. A nonterminal journal blocks the next deployment. The operator must reconcile the journal, actual unit identities, admission state and current writes locally before resuming.

During the protected phase SQLite write locks cover every owned database simultaneously. A snapshot or rehearsal failure can return to the previous binaries only while the fence and their hashes still verify. A partial binary installation can be reversed under the same conditions. The job reports either outcome as failed. Any loss of fence evidence stops recovery in place.

The journal records `writers-may-resume` before releasing write locks. At this point the release can already have new writes. Recovery must preserve those writes. The deployment has no operation that copies a backup over a live database.
