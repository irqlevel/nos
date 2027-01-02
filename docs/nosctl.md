# nosctl

Manage one NOS host or a registry of hosts from Linux or macOS. The
client speaks [the host API](api.md) directly. Each machine runs
`api.ko` on its management network. No central service is required.
Run `nosctl --help` for the command list.

## Install

Choose a tag that includes the client and download its `SHA256SUMS`
and one binary from [Releases](https://github.com/irqlevel/nos/releases).

| Workstation | File |
|---|---|
| Linux x86-64 | `nosctl-linux-x86_64` |
| Linux ARM64 | `nosctl-linux-arm64` |
| macOS 11 or later, Apple silicon or Intel | `nosctl-macos-universal` |

For example, on x86-64 Linux, from an empty directory with `TAG` set
to the chosen release tag, run

```sh
asset=nosctl-linux-x86_64
url="https://github.com/irqlevel/nos/releases/download/${TAG:?choose a tag}"
curl -fLO "$url/$asset"
curl -fLO "$url/SHA256SUMS"
awk -v file="$asset" '$2 == file' SHA256SUMS | shasum -a 256 -c - &&
    install -m 755 "$asset" /usr/local/bin/nosctl
nosctl version --client
```

Use a writable directory on your PATH. Linux binaries are static musl
executables. The Universal 2 build links the Rust runtime and third-party
libraries into the binary and uses Apple's system libraries. It has an
ad hoc signature and no notarization. The CLI has no dependency on
Python, OpenSSL, curl or SSH. The [build guide](build.md#release-packaging)
covers source builds and release checks.

## First host and additional nodes

Start with the [nosctl installer options](install.md#a-host-for-nosctl).
Use the same operator fingerprint, a unique IPC hostname and an
independent API identity per host. Retrieve each host's pin with
`api cert` on its trusted console. On the workstation set `PIN_1`
and `PIN_2` to the respective host fingerprints.

```sh
nosctl config create-context lab --cert ~/.config/nos/operator.crt --key ~/.config/nos/operator.key
nosctl config use-context lab
nosctl config add-host node1 --endpoint https://10.0.0.11:39234 --pin "$PIN_1" --seed
nosctl cluster bootstrap lab --node node1 --dry-run
nosctl cluster bootstrap lab --node node1
nosctl nodes
nosctl db status control
```

`bootstrap` checks the control slot and the host's identity, initializes
the registry and `control` database, then saves both verified IDs in
the context and marks the first host as a seed. These are separate
commits. A lost response can be recovered by repeating the same command
on this first node before adding other members. The command refuses a
different name or binding, a cluster with multiple members, a retired
host history or an active invitation. For an existing cluster follow
[manual enrollment](#register-endpoints-and-join).

On every additional host install the same profile with its own hostname,
then use the existing context.

```sh
nosctl config add-host node2 --endpoint https://10.0.0.12:39234 --pin "$PIN_2" --seed
nosctl node join node2 --timeout 120
nosctl nodes
```

After joining a third host in the same way, expand the existing control
database with `nosctl db create control --nodes node1,node2,node3 --timeout 120`.
Keep the original control member first. A single control replica cannot
survive losing its host. NBS and VNet have their own membership.

## Set up the management interface

Generate a workstation identity once. The command refuses to overwrite an
existing file and prints the client SPKI fingerprint and both file paths.

```sh
nosctl keygen operator ~/.config/nos
nosctl fingerprint ~/.config/nos/operator.crt
```

Keep the private key on the workstation. On each host configure
[/etc/api/api.toml](api.md#apitoml) with the actual management interface
and a source allowlist. Preserve existing panel access. For example, with
a panel on hv0 and an operator on a dedicated management subnet, use

```toml
listen = ["hv0", "eth0"]
port = 39234
allow_eth0 = ["192.0.2.0/24"]
```

At the trusted NOS console, load the module if necessary, register the
client fingerprint, and start the listener. Restart the listener for an
interface or port change. Include the module and start command in
`/etc/rc` for subsequent boots. Use `read` for a monitoring client.

```text
insmod /lib/modules/api.ko
api client add operator admin <client-spki>
api start
api cert
```

Record **each host's** SPKI fingerprint from that console. TLS 1.3
checks the pinned public key and signature before sending HTTP.
The key used by ipcnet is separate. A changed API UUID or key requires
review and explicit re-enrollment. Keep console access while changing
network settings.

## One host

The flags `--host`, `--port`, `--cert`, `--key`, `--pin` and the
corresponding environment variables select direct mode. The server pin is
mandatory. Existing P-256 PKCS#8 keys work with mode 0600. A leading
`--port` selects the API port. In a forward or VM creation command a
trailing `--port` belongs to the resource.

```sh
export NOSCTL_HOST=192.0.2.11 NOSCTL_PORT=39234 NOSCTL_PIN="$PIN_A"
export NOSCTL_CERT="$HOME/.config/nos/operator.crt"
export NOSCTL_KEY="$HOME/.config/nos/operator.key"
nosctl host
nosctl providers
nosctl describe vm
nosctl call system info
nosctl vm list
nosctl vm create build "$IMAGE_URL" '{"cpus":2,"memory_mib":1024}'
nosctl stream metrics,log 10
unset NOSCTL_HOST NOSCTL_PORT NOSCTL_PIN NOSCTL_CERT NOSCTL_KEY
```

Direct mode retains numeric job IDs and the original positional VM
commands, including `vm delete NAME`. Use the context interface below
for multiple hosts. Never mix direct credentials with a selected
`--context`. Raw `call` and `start` submit provider JSON directly and
bypass the typed command checks. In a context they require `--node`.

## Register endpoints and join

Prepare [ipcnet and cluster.ko](cluster.md#using-it) on each host. The
names below must match ipcnet names. A seed is an endpoint from which
the client may read confirmed membership. It can be a follower.
When there are alternative seeds, the client spends at most two
seconds establishing TCP and TLS with each before the last. A single
seed or an explicit `--via` keeps the supplied connection budget.
After a connection is established, the operation deadline still applies.

```sh
nosctl config create-context lab --cert ~/.config/nos/operator.crt --key ~/.config/nos/operator.key
nosctl config use-context lab
nosctl config add-host a --endpoint https://192.0.2.11:39234 --pin "$PIN_A" --seed
nosctl config add-host b --endpoint https://192.0.2.12:39234 --pin "$PIN_B" --seed
nosctl config add-host c --endpoint https://192.0.2.13:39234 --pin "$PIN_C"
nosctl config view
```

For an existing cluster the first enrolled member binds its registry
ID. Skip initialization and join only new machines. On fresh hosts
initialize once and bind the result after the first election.

```sh
nosctl cluster init lab --node a
nosctl config bind a
nosctl node join b --via a --timeout 120
nosctl node join c --via b --timeout 120
nosctl cluster hosts
nosctl nodes -o wide
```

The client chooses a confirmed registry seed other than the candidate.
Use `--via MEMBER` to choose the inviter explicitly. The client reads
the candidate's IPC details, obtains an invitation from the inviter
and delivers its token once, in memory.
It prints an operation ID and stores the join in the context's local
journal, or in RDB when bound to `control`. The journal includes the
invitation ID, candidate API identity, IPC public key and boot-scoped
job ID when known. It excludes the token.

A completed job can precede a change in Raft membership. The client
waits for the candidate to catch up with a confirmed registry read.
Both endpoints must agree on the key, node number and voting role.
A learner is a valid member. A repeat verifies an existing member.

After a lost reply, use the operation ID printed by `node join`.
Use another confirmed member as `--via` if the original inviter is down.

```sh
nosctl operation get ID
nosctl operation resume ID --via a --wait --timeout 120
nosctl cluster hosts
nosctl cluster status --node b
nosctl jobs --node b
```

Resume only observes admission. The controller can finish a shared
operation after submission, including a lost job reply. Neither path
issues another invitation or replays the token. If the registry admitted
the node but its local log cannot confirm membership, inspect the node
before attempting repair. If the invite reply itself was lost, verify
the outstanding invitation separately. An outstanding invitation blocks
another. To retire a verified unused invitation use
`nosctl cluster revoke b ID --via a` with its exact ID. Join touches
only the registry. Storage and network membership are separate.

The default file is `$XDG_CONFIG_HOME/nos/config.toml`, falling back to
`~/.config/nos/config.toml`. Override with `--config` or `NOSCTL_CONFIG`.
Select with `--context`, `NOSCTL_CONTEXT` or the current context, in that
order. Configuration contains file paths, endpoint pins and identities.
Keep it private. Updates take a lock and replace the file atomically.
`config remove-host b` forgets the local mapping only.

## Automatic VM placement

In a cluster context, omit `--node` to let `nosctl` find a suitable
machine. The default `spread` policy prefers the host with more room
after creation. `pack` prefers a tighter fit. Use a dry run to see the
choice before submitting. For example, with the local image already
on some of the machines, run

```sh
nosctl vm create worker1 --file /images/debian.raw --cpus 4 --memory 8GiB --size 40GiB --dry-run
nosctl vm create worker1 --file /images/debian.raw --cpus 4 --memory 8GiB --size 40GiB --start
nosctl vm create worker2 --image nbs:debian --network vnet:app --placement pack --no-wait
nosctl vm cpu-models --node a
nosctl vm create worker3 --file /images/debian.raw --cpu-model IvyBridge --tsc-mhz 2600 --dry-run
```

The default CPU model is `host`. Use `--cpu-model NAME` (alias `--model`)
with a name from `vm cpu-models --node HOST`. That command reports each
model with its default features and gives a reason for each refusal.
The switches `--avx2`, `--avx512`, `--amx`, `--aes` and `--sha` take
`on` or `off`. For example, `--cpu-model SapphireRapids --amx off`
disables tiles while retaining the other requirements of that model.
See [Guest CPU models](hypervisor.md#guest-cpu-models).

Omit `--tsc-mhz` to keep the TSC rate of the host where the VM boots.
For a named CPU model, `--tsc-mhz 2600` selects 2.6 GHz. Values from
10.000001 to 100000 MHz may have up to six decimal places. For example,
`--tsc-mhz 2600.04` sends `tsc_hz = 2600040000`. The API, JSON input and
`vm.toml` use Hz. Check the native rate and scaling support with
`nosctl vm host --node a`. A host without scaling must be within
250 ppm of the requested rate.

Model selection and feature switches need an updated `hv.ko`. The client
sends the CPU requirements directly to each candidate's `vm.capacity`
during the first pass. With an explicit target, `--dry-run` also checks
CPU admission. No image download or VM creation occurs in a dry run.

The client gets a quorum-confirmed registry view. Only enrolled voters
and learners outside maintenance are eligible. Each host has to pass
the normal API, pin and IPC identity checks. Placement requires the
updated x86-64 hypervisor with `vm.capacity`, an administrator key and
the host's virtualization extension enabled. Older or unreachable
hosts are skipped. Explicit `--node` and direct mode keep their
single-host semantics.

1. With a bound control database, explicit CPU count and memory, the
   default CPU profile and no NUMA pin, Linux placement first asks the
   native scheduler to probe hosts over IPC. If that pass is incomplete,
   unavailable or stale, or the request needs host defaults, up to four
   workers probe compute capacity directly. Only sizing fields and CPU requirements go to the VM
   provider in this pass. It applies the Linux or Windows
   defaults, checks VM slots, CPU availability under the host's core
   policy and the optional NUMA constraint, and free guest memory.
   A host configured with huge pages must supply the entire guest from
   that pool. Shared cores can be overcommitted according to host policy.
2. Hosts are ranked by the smallest fraction of CPU and memory left
   after the request, then the combined fractions, spare VM slots and
   current CPU load. A stable tie break based on VM and node names
   spreads equal requests for different VMs across equivalent machines.
3. The client checks the best two candidates together, then the next
   pair only if both fail. It checks the VM directory's mount, space,
   loader, image, ports and requested network. It chooses within the
   first successful pair using disk headroom as an additional resource.
   A worse-ranked machine may have more disk space. The expensive pass
   does not run on the rest of the cluster when a pair succeeds.
4. The client confirms membership and maintenance again and submits one
   create job on the checked connection. Only this endpoint receives the
   image URL, password and user data. The job repeats admission before
   writing. At most one automatic create per hypervisor can hold this
   admission through image preparation and optional startup.

The dry-run JSON reports `node`, `computeTransport` (`ipc` or `direct`), `computeProbes`, `computeFits`,
`detailedChecks`, the winning `capacity` and `rejected` reasons. A
failed search returns exit 1 and submits no job. A successful automatic
create includes the selected `node` in the reply. A failed or uncertain
submission never causes a second create on another host.

The disk budget includes 4 MiB for folder metadata and the seed.
A local image uses its virtual size or the larger requested size.
For URLs the client avoids downloads during planning. The host estimates
space for a download and converted disk at twice the requested size,
or 2 GiB total when no size was given. This is an estimate. NBS image
clones need local space for metadata only. NBS decides replica placement
and actual space availability. Choose `--node` explicitly to write an
image onto an existing volume or a device. A local file path refers to
the selected machine's copy. Distribute identical images or use NBS.

Create makes a one-time decision. A dry run reserves nothing. In a bound
context the planner accounts for managed CPU and memory commitments and
checks the budget revision when taking the create claim. An unbound
context has only live host inventory. Inspect the selected host before
retrying an interrupted operation. For durable ownership and reservations
use [managed VMs](#managed-vms).

## Inventory and operations

```sh
nosctl nodes --selector service=vm
nosctl node describe a
nosctl vm list -o json
nosctl vm list --wide
nosctl vm list --selector state=running --watch
nosctl vm create web01 --node a --file /images/debian.raw --cpus 4 --memory 8GiB --numa-node 0
nosctl vm start web01 --node a --no-wait
nosctl vm describe web01
nosctl vm console web01
nosctl vm stop web01 --node a --wait
nosctl vm delete web01 --node a --confirm web01
```

Use one source, a URL, a file in the remote host's `/images`, or
`--image nbs:debian --onto nbs:web01-root`. Use `--user-data-file`
or `--password-file` for sensitive input. A path of `-` reads stdin.
RAM and NBS sizes default to MiB, VM disk sizes to bytes. Binary suffixes
KiB through TiB are accepted without rounding. `--node` selects a host.
`--numa-node` chooses placement within it. Ctrl-] detaches the console.

For Linux, `--user-data-file ./cloud-init.yaml` reads a local file on
the computer running nosctl. It replaces the automatically generated
user data. Include SSH public keys explicitly and omit `--password-file`.
Use Control and the right bracket key in an English keyboard layout to
leave the console. Ctrl-C is sent to the guest.

### Deleting a VM

Stop the VM and check the owner and disks before confirming deletion.

```sh
nosctl vm disk list web01 --node a
nosctl vm delete web01 --node a --dry-run
nosctl vm delete web01 --node a --confirm web01 --preserve-disks
```

Omitting `--preserve-disks` deletes the local VM folder and its private
NBS root, including a clone given a custom name with `--onto`. The
original image or snapshot, raw devices and volumes supplied by the
operator stay in place. `--keep-disks` is an alias. When preserving an
NBS root, the generated cloud-init seed is removed. To start fresh with
the same VM name, use `--onto nbs:NEW_VOLUME` for the new clone.

Older VMs have no ownership record. Their NBS disks survive deletion.
The VM list can therefore be empty even if `nosctl nbs volume list`
shows a volume of the same name. The client never reuses it implicitly.
A missing, busy or replaced storage group cannot authorize deletion.
Upgrade `nbs-mds.ko` on **all** NBS members before using the new `hv.ko`
to create image clones. The new Raft command requires every decoder.
Cluster-mode nosctl verifies this on submission.

### Wide inventory

`vm list --wide` (also `-o wide`) adds the guest IP, public IP, TCP
forwards and UUID. Each mapping reads `host-port->guest-port`. A stopped
VM can still have a VNet port and saved rules. The client marks those
rules `(off)`. A dash means no value was reported. If a host cannot
return its live forwards, the column shows `?` and the list returns
exit code 3 with a diagnostic. The client reads the forward and VNet
port tables at most once per host per pass.

Cluster lists read a quorum-confirmed registry, query up to four nodes
at once and check membership again. Each node's API ID, registry ID,
node number, IPC name and key are verified. Rows include stopped VMs
and both observations of a name during a move. A missing provider or
unreachable endpoint leaves a gap. Selectors filter the displayed rows
and retain errors. JSON reports `items`, `observations`, `revision`,
`complete` and `errors`. A name alone needs a complete inventory and
one match. Select `--node` to operate on an explicit owner. Guarded
start, stop, reset, migration and deletion require the owner's UUID
support and a known VM identity.

Jobs normally wait. `--no-wait` returns a handle containing the node,
API host UUID, boot ID and job number. Use `nosctl job HANDLE`,
`nosctl wait HANDLE` or `nosctl cancel HANDLE`. A reboot invalidates
the handle. `--timeout` is in seconds, default 30. Use a longer deadline
for imports or moves. A client timeout leaves the job on the server.
Check the job and resource before submitting anything again.

| Exit | Meaning |
|---|---|
| 0 | Completed, or accepted with `--no-wait` |
| 1 | API refusal, failed job or blocked retirement |
| 2 | Invalid input, identity or connection failure before submission |
| 3 | Incomplete inventory |
| 4 | Uncertain outcome or lost job observation |
| 5 | Changes pending with `diff --exit-code` |

## Other resources and limits

```sh
nosctl node config get a
printf 'log_level = 2\n' > a.toml
nosctl node config diff a -f a.toml
nosctl node config apply a -f a.toml
nosctl firewall rule add local-web 'allow in tcp 443' --node a
nosctl forward add local01 --node a --port 8443 --guest-port 443
nosctl vnet create app --subnet 10.20.0.0/24 --mtu 1400
nosctl vnet firewall create web --via b
nosctl nbs volume create data01 --size 40GiB
nosctl nbs volume snapshot data01 --name before-upgrade
nosctl vm migrate web01 --to b --dry-run
nosctl vm migrate web01 --to b --wait --timeout 600
nosctl node maintenance a on --via b
nosctl node remove a --dry-run
```

Node settings cover live `log_level` only. Diff compares the value and
apply skips a match and reads back a change. Concurrent edits can race.
Ordinary VM folders keep their existing host-local power policy.

NBS and VNet commands discover an active member using the registry and
confirmed group membership. The client prefers the leader, checks the
group UUID and member number on failover, and asks for `--via MEMBER`
if it finds multiple groups. Use `nosctl nbs status --via b` to query
that host specifically, including when its NBS service is stopped.
Reads and checks can try another member. A submitted write or job is
never replayed on another host after a lost reply.

Automatic initialization checks all registered hosts for existing or
stopped membership. An attached volume's snapshot goes to its writer.
Device registration still requires `--node` to identify the physical
host. Use `--via` to force a particular group endpoint.

Omit `--from` to let `vm migrate` find a unique owner in a complete
inventory. The client checks the discovered UUID again on the source
before submitting the job. For duplicate names or incomplete inventory,
select a known source with `--from HOST`.

A migration needs an eligible running VM, including with `--cold`, which
pauses it for the whole copy. Dry runs use the migration protocol to check
both hosts, including the CPU model, TSC, disk, network and destination
limits. The check reserves nothing. On completion verify the UUID on the
destination, absence on the source, changed writer generations and, when
applicable, the VNet port generation.

## Register an NBS device

Use a matching nosctl and `nbs-mds.ko` with `device_check` and
`device_register`. Install storage hosts with `--nbs`. After joining the registry, initialize
NBS once and add the other hosts to the storage group. Skip these steps
on an existing group.

```sh
nosctl nbs init storage --via node1
nosctl nbs host add node2 --via node1 --wait
nosctl nbs host add node3 --via node1 --wait
nosctl node disks node1
nosctl vm devices --node node1
```

Use the stable `part:` ID of a spare partition such as `nos-data` or
the `disk:` ID of an unused whole disk. **NBS can format the device as
soon as registration commits.** Verify its identity and contents first.
Checking the headers cannot establish that every sector is unused.
Repeat for each storage host, using its own device ID.

```sh
id=part:01234567-89ab-cdef-0123-456789abcdef
nosctl nbs device add "$id" --node node1 --dry-run
nosctl nbs device add "$id" --node node1 --confirm "$id"
nosctl nbs device list
nosctl nbs cs
```

`--node` selects the physical owner. The client confirms that host's
NBS group and member number. To pin those values across separate runs
also pass `--group-id HEX --member N` from the preview. The provider
rechecks the identity, boot role, holder and signature on the node.
After an interrupted registration repeat the preview. An active device
of the same size on this member returns its original device number.
The typed command cannot wipe a disk, resume a drain or reactivate
a failed device. Registration alone does not confirm replica health.
Wait for three storage hosts with free space before creating volumes.

## RDB deployment

The cluster setup recipe and new `--nbs` installations load the RDB
module. On existing nodes start ipcnet and load the registry, then load
`/lib/modules/rdb.ko`. The module listens for offers and reopens existing
members. The default database slot is `control`. To provision several
independent slots on the same host, load it with
`insmod /lib/modules/rdb.ko db=control db=extra`. Keep the same slot names
in `/etc/rc` after reboot. Use up to eight names of 1–32 lower-case
letters, digits or hyphens. Each slot has a mailbox `rdb.<name>`, a
separate member file and Raft log in `/etc/rdb/<name>`. Plan disk space
and snapshot memory per instance. Loading a module never initializes a
database. Install matching versions on **all** participants before the
first write. A rolling downgrade across new Raft commands is unsafe.

Each database has a 16 MiB encoded data limit. Every member needs enough
snapshot space for that data, the membership record and the largest
session table. Check `db list` for `snapshot_limit` and
`snapshot_required` in bytes. An undersized slot stays stopped and
will not accept offers. Increase RAM before reloading it. A running
member also reports `snapshots_given_up` in `db status`. Monitor that
counter for increases.

Here `a`, `b` and `c` are already in the same registry and enrolled as
trusted endpoints. Keep at least two of the control voters as context
seeds so that recovery can proceed if a seed is lost.

```sh
nosctl db list --via a
nosctl db create control --nodes a,b,c --timeout 120s
nosctl config bind-db a
nosctl db status control --via b
nosctl db member add control d --via a
nosctl db member remove control d --confirm d --via b
```

`db create --nodes` checks every slot, bootstraps the first member and
waits for stable membership before adding the next. After a lost reply,
inspect `db status` and rerun with the original first member and order.
A joining slot reports the UUID from the durable offer while it catches
up. Keep an initialized member first and check the joining UUID against
it. A different UUID blocks the retry.
In a bound context, `db create` reserves the application alias in
the control catalog before initialization. The first host incarnation
owns the reservation until it publishes the UUID. A retry on a different
host cannot bootstrap a second database. Use `db catalog` to list
reservations. The named host is a discovery hint after publication.
Reads can reach another enrolled replica with the pinned UUID. Explicit
`--via` also checks that UUID. Before binding, names are local to
their slots. To register a pre-existing group, repeat `db create` with
the actual member list after binding. Direct administrative provider
calls bypass CLI provisioning, so use one bound context for creation. `db init NAME --via NODE` initializes a single member.
The client and the panel pin the control UUID. A cluster with a matching
name and another UUID cannot take over an operation journal.

The user key space is `user/`. System prefixes have separate writers.
`--expected 0` means create only. Omitting `--expected` reads the current
key first and guards against intervening edits. Prefix listings are
ordered and revision-pinned. A stale cursor requires restarting the scan.

```sh
nosctl db put control user/site rack-1 --expected 0
nosctl db get control user/site
nosctl db scan control --prefix user/
nosctl db delete control user/site --confirm user/site
nosctl db txn control -f reserve.json
```

A transaction file can create two counters and a placement atomically.

```json
{
  "compare": [{"op":"modified","key":"user/owner","revision":0}],
  "success": [
    {"op":"counter","key":"user/cpu","value":8},
    {"op":"counter","key":"user/ram","value":16384},
    {"op":"put","key":"user/owner","value":"b"}
  ],
  "failure": []
}
```

The result includes `matched`, `changed` and `revision`. A later
`{"op":"add","key":"user/cpu","delta":-4,"min":0,"max":8}` inside
`success` consumes capacity or aborts the whole branch. Use `value`,
`created`, `modified`, `empty` and `revision` comparisons. `empty` takes
a key prefix in `key`. See the [transaction rules and measurements](../plans/rdb.md).
The text API accepts up to 16 KiB of transaction JSON, subject to wire
limits. Values are up to 8 KiB. Eight-byte values have an additional
`as_u64` interpretation. No raw KV changes are allowed outside `user/`.

## Following changes

A scan returns `group_id` and `revision` with its ordered entries. Keep both
when restarting a consumer. Use the same database UUID with `--group-id`
and the last fully processed revision with `--after`.

```sh
nosctl db scan control --prefix user/
nosctl db watch control --prefix user/ --after 42 --once
nosctl db watch control --prefix operations/
```

Without `--after`, watching begins at the current confirmed revision.
Each JSON line contains `revision`, `more` and `batches`. Each batch lists
the changed keys and deletion flags for one transaction. Fetch current
values with `db get`. An empty page can advance the cursor past unrelated
writes. Process the entire page before advancing. With `--once`, repeat
while `more` is true. Continuous mode polls every 500 ms when caught up.

History retains up to 256 revisions and 2,048 changes per replica. A
snapshot restore restarts the window at the restored revision. On
`Compacted`, discard the derived view, scan again and resume at the scan
revision. A UUID mismatch requires checking the database identity.
Aborted transactions and identical writes generate no events.

## Leases

```sh
nosctl db lease grant control worker --owner agent1 --ttl 30
nosctl db lease renew control worker --owner agent1 --ttl 30 --expected 45
nosctl db lease revoke control worker --owner agent1 --expected 47
```

Replace the example revisions with the `revision` from the preceding
successful call. Each database admits 128 active leases. Names and
owners contain 1–64 ASCII letters, digits, dots, underscores or hyphens.
The grant revision is also the `epoch`. Renewing advances the modification
revision and preserves the epoch. A fresh grant has a new epoch. To
guard a transaction include `{"op":"lease","lease":"worker","epoch":45}`
in `compare`. Choose the failure branch accordingly. Only a committed
revocation or expiry removes the lease.

The leader observes a full TTL of 1–86,400 seconds before proposing
expiry. A new leader waits a full TTL again. Quorum loss can delay
expiry indefinitely. Owner labels identify writers. Authentication
still uses the host API credentials. An RDB epoch guards RDB writes only. Never
restart a VM on another host based on lease expiration alone.

## Application snapshots

`db snapshot` exports only `user/` from one confirmed revision. It
preserves byte values including counters. It excludes leases, ownership,
membership, operations and prepared shard data. Never use an independent
application export for disaster recovery of a control or shard group.

    nosctl db snapshot billing --out billing.rdb
    nosctl db create billing-copy --nodes a,b,c
    nosctl db restore billing-copy -f billing.rdb --dry-run
    nosctl db restore billing-copy -f billing.rdb --confirm billing-copy

Use a fresh destination UUID. Files are created privately without
overwriting an existing path. The file checksum detects corruption.
Store it in trusted storage. Restore verifies the file before writing and
compares the result byte for byte. Destination revisions are new. After
an interruption repeat the command with the same file. A replicated cursor
blocks normal reads and writes until the last batch commits. The target
must have room for the rows and the temporary cursor.

## Shared operations and recovery

`config bind-db NODE` enables shared operations for this context. Run
it on another workstation with independent credentials and the same
verified registry to see the same records. The CLI will stop if the
pinned database cannot be reached. Unbound contexts retain private local
journals beside the config file. Existing local records stay local.
Keep a copy of the old context to finish pre-binding operations first.

```sh
nosctl operation list
nosctl operation get 12345
nosctl operation resume 12345 --timeout 600s
nosctl db scan control --prefix reservations/
nosctl db scan control --prefix resources/vnet/
```

The control database stores VM job handles, image imports and deletions,
VNet applies, migrations, drain and retirement plans. The panel's Jobs
page reads the same records. Panel VM jobs are checkpointed when a
control member is available. The binding is retained on the appliance.
Request bodies, secrets, signed URLs and job results stay out of these
records. Local authentication data, enrollment, metrics and history stay
in the appliance's SQLite database. A record is limited to 8 KiB. Split
large evacuations by moving VMs separately first.

A create takes a claim on the VM name and selected node in the same
transaction as the submission marker. One managed create per node is
admitted while pending. This is a conservative temporary admission guard.
The hypervisor still checks CPU, memory, disk and network at execution.
An observed terminal job releases both claims. For `--no-wait`, use
`operation resume` or the controller below. A closing browser, a lost
response or a workstation crash cannot cancel an accepted host job.
For bound creates, upgrade the owner, client and panel together. The
owner keeps one durable record per control UUID in `/etc/hv/requests`.
Preserve this directory with the VM definitions. Each record binds the
reservation revision to a request digest, VM name, boot, operation and
job. An older request cannot replace a newer one. A reboot or eviction
from job history does not erase the last recorded result.

After losing a create response, run `nosctl operation resume ID` or
use **Check job** in the panel. Either action can finish the original
operation even if the submitting client never recorded the job ID.
If the owner never accepted the request, this explicit check closes it
against delayed delivery and records `not_submitted`. The background
controller leaves a missing receipt pending so that a live client has
time to submit. If execution stopped without a durable result, check the
VM folder, volumes and ports before retrying an `interrupted` creation.
No timeout releases a claim.

For a legacy create without owner receipts, try normal resume first.
If the outcome remains unknown, inspect the original owner and its
resources. After a verified reboot of that owner, use
`nosctl operation resolve ID --confirm VM` to record interruption and
release the claims. An unchanged boot or a replacement host is refused.
Other job types still require the original boot and matching job ID.

The control leader periodically removes older completed operations,
retaining the newest 512 by completion revision. Pending records,
reservations and accepted network specs survive this cleanup. Export
completed receipts to a separate store if you need a longer audit history.

### On-node power service and capacity discovery

`control.ko` loads with cluster setup. Reconciliation is disabled until
explicitly enabled. Configure the service on the control replicas and each
compute host to manage. The following commands configure one host at a time.

    nosctl controller schedule --node a --cpus 2 --memory 2GiB
    nosctl controller enable --node a
    nosctl controller status --node a
    nosctl controller disable --node a

The scheduler sends only sizing fields and group identity over IPC.
It excludes maintenance hosts and pending creates, ranks CPU and RAM
headroom after commitments, and reports missing responses. A host must
still check storage, network and final capacity before creation.
The service persists the control UUID in `/etc/control.group`. A
replica renews the controller lease in its own task. Each agent pulls
a bounded page of placement decisions and asks its local hypervisor
to execute eligible transitions. Every permit compares the decision,
attempt and lease again. A compute host can run managed guests without
a local RDB replica. `vmctl.control` checks its route against registry,
group and member identities. Only discovery fans out. Lost write
responses require inspection.

The on-node worker handles local power. Run
`nosctl controller run --operations-only` alongside native candidates
to finish accepted operations and recover shard transactions. This worker
claims `nosctl-observer` and cannot issue power or fencing requests.
Its checkpoint writes compare that lease epoch. The full external worker
uses the same power lease as native candidates. Disable native candidates
before switching to the full worker with external fencing. Disabling
reconciliation leaves guests and reservations intact.

### Background observation

```sh
nosctl controller run --once
nosctl controller run
```

Run the second command under a supervisor with a bound context and
access to the managed hosts. The process holds the `nosctl-controller`
lease for 30 seconds. A separate thread renews it every 10 seconds. Only the matching
epoch can commit its guarded checkpoint. A standby retries every five
seconds. After losing a worker, allow time for committed expiry.

The worker scans incomplete operations, follows changes and rebuilds
its queue after a gap. It checks up to 16 queued operations per turn
with retry delays up to 64 seconds. `--once` visits the current queue
once, reports `completed`, `pending` and `errors`, then releases the
lease. Pending work may require operator intervention.
A failed shard map leaves unrelated work eligible. Inspect
`operation_errors`, `shard_errors`, `shards_recovered` and
`placements_blocked` in the report. An incomplete pass with errors
returns a nonzero exit code.

The worker verifies host identity, boot, job ID, provider and method.
It can record completed VM jobs, imported images, confirmed image
deletions, accepted VNet changes, migration handovers, completed drains
and retired node identities. It never resubmits an uncertain job or
removes a member. It also recovers distributed transactions and reconciles
the power of explicitly adopted VMs. Inspect ambiguous submissions and
use `operation resume` to authorize remaining steps. The panel follows the same
operation changes on its Jobs page. Standalone hosts require no worker.

## Managed VMs

Upgrade all members first, including `rdb.ko`, `vnet.ko` and `hv.ko`.
Ensure each execution host can contact the same `control` database
over authenticated IPC. Enroll at least two surviving control seeds. Use an
administrator context with `config bind-db`. Start with a powered-off,
unprotected VM with a persisted UUID. Adoption is explicit.

```sh
nosctl vm manage worker --node a --restart here --dry-run
nosctl vm manage worker --node a --restart here
nosctl vm managed
nosctl vm desired worker running
nosctl controller run
```

Run the controller under a supervisor. A single `--once` pass also works.
The default desired state on first adoption is `stopped`. To request
immediate boot specify `--power running`. Repeating adoption completes
missing bindings, preserving an existing decision. Use `vm desired NAME`
to inspect the decision. For an adopted VM, `vm start` and `vm stop`
commit the desired state. The panel shows that state alongside actual
power. Check `vm describe NAME --node HOST` to verify execution.
The commands `vm desired`, `vm managed` and `vm unmanage` use
the recorded placement. Omit `--node` on these commands.

The control transaction claims the UUID and name and debits logical CPU
and MiB budgets for the primary and any standby. `db get control
capacity/a` shows the commitment. These are scheduling budgets. The
hypervisor still checks actual memory, placement and devices. Other
administrative workloads can exhaust physical capacity. The current
planner does not reserve individual NUMA pages, cores or disk blocks.

For each resource the allocator subtracts the unused part of the
commitment from current free capacity. For example, 5 GiB free with
4 GiB reserved for stopped guests leaves 1 GiB available. A running
managed guest already consumes its share of physical capacity. The
owner repeats the check before starting a downloaded image. A pending
assignment or unbind keeps the corresponding control member in the group.

`hv` binds a stopped definition by writing a `# nos-managed` marker to
its `vm.toml` under the VM name reservation. Leave this marker intact.
RDB pins a SHA-256 digest of the original file. Each host checks it
under the configuration lock at binding and again before each start.
The ordinary boot, restore, migration, editing and deletion paths refuse
the managed definition. The controller controls reset recovery while
bound. `never` permits one start per running decision. `here` permits
five attempts on that host. Attempts survive controller replacement.
After exhausting the limit inspect the guest, request `stopped`, wait
for shutdown and explicitly request `running` again. Changing policy
requires releasing management first.

### Moving a managed guest

After upgrading every RDB member and both hypervisors, an explicitly
managed guest with a local restart policy (`here` or `never`) can move
without dropping its management marker.

```sh
nosctl vm migrate worker --to b --dry-run
nosctl vm migrate worker --to b --wait --timeout 600
nosctl vm desired worker
```

The client reserves the target while keeping the original budget and
changes desired power to `moving`. Both ends check the ticket against
the placement. Generation checks on the writable volumes decide the
handover. The CLI confirms the running UUID, absence from the source,
disk writers and port before the receiving hypervisor confirms the
new placement under its VM slot lock. Conflicting power requests are
blocked in the meantime. An interrupted or asynchronous move requires
`nosctl operation resume ID --wait`. A timeout cannot settle a transfer.
If neither host can prove execution, leave the transfer pending for
operator inspection. The prepared `anywhere` policy uses its own
standby and the cold relocation protocol below.

```sh
nosctl vm desired worker stopped
nosctl controller run --once
nosctl vm unmanage worker --confirm worker
```

Each prepared host must confirm quiescence against the same stopped
revision. Release returns both budgets and leaves the VM on disk.
Repeat `unmanage` after a lost reply. Only the last owner can unseal
the definition. A duplicate cold copy remains sealed. Treat it as a
standby only and retire its files separately after verifying ownership.

### Fenced cold restart

```sh
nosctl vm manage db1 --node a --restart anywhere --standby b --power running
nosctl controller run --fence-agent /opt/nos/verify-power
```

Here `anywhere` selects one pre-authorized standby. Use at least three
voters in independent failure domains for the registry, control, NBS
and VNet. With an explicit standby and no `--prepare`, provision the
same stopped VM folder on both hosts before adoption. Both preparation
methods require identical `vm.toml` and UUID, compatible CPU and boot assets,
one to sixteen idle writable NBS volumes and no PCI passthrough. If
networked, use VNet with an existing port on the primary. A final
read-only `seed.iso` is supported when the digest matches on both hosts.
Back up the VM
and verify the fencing system before enabling unattended recovery.

To select and prepare a standby while the primary is healthy, use

```sh
nosctl vm manage db1 --node a --restart anywhere --standby auto --dry-run
nosctl vm manage db1 --node a --restart anywhere --standby auto
```

Use `--standby b --prepare` to choose the destination yourself. The
destination must have no conflicting VM folder and must provide the
boot loader and any kernel or initrd the guest uses. The client checks
capacity and group membership. The primary sends the sealed definition
and optional cloud seed directly to the member recorded in RDB. Only
the digests are recorded in the placement. Admission needs durable
bindings on both hosts. Repeat the command to resume interrupted
preparation using the existing placement. There is no selection of an
unprepared host after a crash. Leave the old owner fenced until it
can no longer resume its old execution context.

For a **planned cold move** to the prepared standby, stop the VM and
wait until both copies report `off`. Check that the disk writer is idle.
Both hosts must be reachable.

```sh
nosctl vm desired worker stopped
nosctl vm relocate worker --to b --start --dry-run
nosctl vm relocate worker --to b --start --confirm worker
nosctl vm desired worker
```

Relocation validates the same definitions, groups, volumes and VNet port
as adoption. Each host confirms an empty VM slot under its start lock.
RDB consumes both attestations at the same stopped revision, erases old
writer receipts and records a one-way change of owner. Without `--start`
the new owner remains stopped. With it the controller starts a new boot
on the target. Guest memory is lost. After a lost reply repeat the same
command to inspect the receipt. The source copy stays sealed, and both
budgets remain until management is released. This operation cannot
evacuate a failed host or replace a missing disk writer fence.

Cross-host restart is opt-in. The administrator supplies a trusted local
verifier with an absolute executable path. The verifier must consult an
independent authority that can prove the previous physical host is
powered off and held off across controller failures and delayed messages.
An outage, timeout, RDB lease, or an API health check cannot supply this
proof. NOS ships no hardware-specific power integration. Never use a
verifier that just echoes challenges or treats a failed check as success.

The controller invokes the executable directly with argument `verify-off`.
It sends one JSON object on standard input containing `cluster`, `host`,
`node`, `uuid`, `revision` and a fresh `nonce`. The adapter has five seconds
to exit successfully with up to 4096 bytes of JSON. Return the original
object as `challenge`, booleans `powered_off` and `held` both true, and
a non-secret audit identifier in `receipt`. Preserve integer precision
and the original types. Identify the physical host by the enrolled
cluster and member incarnation. Keep power inhibited independently
until explicit administrative recovery.

A fresh proof permits freezing the original decision. A second proof
bound to the frozen revision permits ownership transfer. A failed
verification leaves the old decision or the freeze in place. The
standby consumes a conditional permit, checks the recorded volume IDs
and writer generations and takes the exact VNet generation. Failed
storage or network checks prevent execution. Recovering a host with
the old disk cannot reuse a stale decision. There is no automatic
failback. Never downgrade a bound host, remove its marker, start an
unmanaged copy or boot an old control database while this policy is active.

When the original owner reboots before transfer, it can replace its
own stale NBS writer only if the volume, VM UUID, writer session digest
and previous boot agree with the permit recorded in control. The attach
checks the observed generation again. A previously idle volume must
still have no open sessions. The writer token itself stays private.
Upgrade all NBS and control members together. Before upgrading older
placements, stop the guests and confirm that their writers are detached.
A writer left behind without a matching receipt blocks automated recovery.

## Sharded databases

Provision each physical group with `db create` first. The logical
database uses the bound `control` group as coordinator. The directory
pins the group UUIDs and order at creation. The initial endpoints are
hints. When the replicas move, enroll a current member of each group.
Recovery searches enrolled registry members for the same confirmed
database name, UUID and local membership. Use two to eight distinct groups, which may run on
different sets of hosts. Keys are assigned by the first 64 bits of
SHA-256 in big endian order modulo the number of groups.

```sh
nosctl db shard create ledger --shards east@a,west@b
nosctl db shard status ledger
nosctl db shard txn ledger --id init-1 -f initial.json
nosctl db shard txn ledger --id move-1 -f transfer.json --dry-run
nosctl db shard txn ledger --id move-1 -f transfer.json
nosctl db shard get ledger alice bob
nosctl db shard scan ledger
nosctl db shard recover ledger
```

Use a JSON array in `initial.json`.

```json
[
  {"op":"put","key":"alice","value":"100","expected":0},
  {"op":"put","key":"bob","value":"0","expected":0}
]
```

An `add` delta is a signed 64-bit integer. For clients that use
floating-point JSON numbers, send a canonical decimal string outside
the exact range from −(2⁵³−1) through 2⁵³−1. Recovery also accepts
the decimal strings stored by older clients.

A `transfer.json` can check both balances in one atomic transfer.

```json
[
  {"op":"add","key":"alice","delta":-10,"min":0,"max":1000},
  {"op":"add","key":"bob","delta":10,"min":0,"max":1000}
]
```

`expected` compares the physical key's `modified` revision, with zero
for absence. Use `check` with `expected` for a predicate alone and
`delete` for removal. A failed comparison or counter bound aborts all
changes. Check `committed` in the result. Use one stable request ID
per program and retry with the same file. A lost response can leave the
map locked. Run `recover` or allow the controller to finish it. A committed
decision can only be completed. Unavailable participant or coordinator
quorums can block progress. No timeout discards prepared rows.

Use only `db shard` for application reads and writes. The internal
`shards/` rows, physical reads and `rdb.shard_txn` RPC are for the trusted
administrative protocol. Bypassing the coordinator loses the logical
isolation guarantee. A multi-key read returns one consistent view or
fails for retry. The coordinator serializes writes per logical database.
Independent maps can progress separately. No atomicity extends to
ordinary `db txn` calls on other keys, NBS, VNet or VM jobs.

Transactions allow 1–16 distinct keys of up to 96 bytes, string values
up to 2048 bytes and 4000 bytes of encoded operations. Counters are
unsigned decimal strings with signed deltas and inclusive bounds.
The coordinator retains request fingerprints for replay protection.
Monitor its key and byte budgets. To expire a whole set of request IDs, read the current epoch with
`db shard status MAP`, then run
`db shard compact MAP --epoch 0 --confirm MAP` with that epoch.
Only an idle map can advance. This fences all previous request IDs
before deleting their receipts. Pass the new `--epoch` on every new
transaction. A retry must always use its original epoch. An old binary
cannot open a rotated map. The command reclaims up to 32 receipts and
the external controller continues cleanup. Repeat the command with
the same old epoch to resume it manually. Online resharding and migration of existing user keys are
outside this interface.

## Images

```sh
nosctl image local --node a
nosctl image create debian --from /images/debian.raw --node a --timeout 900
nosctl image import test --from https://example.org/disk.qcow2 --node a
nosctl image list --via b -o json
nosctl image describe debian --via a
nosctl image delete test --dry-run --via a
nosctl image delete test --confirm test --via a
```

Paths refer to files on the selected NOS host. `create` and `import`
download or read the source, acquire a fresh NBS volume exclusively,
write it and freeze it. `list` pages through NBS and returns frozen
images only. `get` aliases `describe`. Deletion checks the database group,
the volume number and the image kind in the same NBS commit. A mutable
volume, a snapshot or a new image under an old name fails that check.

## Manifest directories

A directory groups up to 32 regular `.toml` files, one `nos/v1alpha1`
resource per file. Use names up to 64 ASCII characters containing
letters, digits, `-`, `_` or `.`. Each document is limited to 16 KiB.
The client skips other extensions, never descends into subdirectories
and refuses symlinked manifests. Use a single VNet file for `--adopt`.

```sh
nosctl diff -f site/ --exit-code
nosctl apply -f site/ --dry-run
nosctl apply -f site/ --wait
```

Use `metadata.depends_on` to name files that must succeed first. For
example, `site/worker.toml` can start an already managed VM after the
volume in `site/data.toml` is ready when applying with `--wait`.

```toml
apiVersion = "nos/v1alpha1"
kind = "ManagedVM"
[metadata]
name = "worker"
uuid = "14000000-0000-4000-8000-0123456789ab"
depends_on = ["data.toml"]
[spec]
power = "running"
```

The dependency orders the operations. The VM must already reference
the volume. A directory cannot create or attach a VM's devices. The
planner orders VNet creation and a referenced firewall before port
edits, ports before power changes for the same VM UUID, and VM settings
before TCP forwards for that VM. New NBS volumes in the same group
need consecutive numbers starting at the confirmed `next_volume`.
They run in allocation order even when filenames sort differently.

The client reads and validates the whole directory and checks each
target before writing. A duplicate target, missing dependency or cycle
stops the run. Review `diff` in dependency order. A nonempty diff
returns 5 with `--exit-code`. Up to two independent steps can run
concurrently. Writes to the same host, VNet table or NBS group run
serially. Each provider enforces its own preconditions at commit.
Use `--wait` to include each provider's readiness checks.

**Partial success.** Each step commits separately. An error stops
dependent work and leaves independent results in place. Exit 4 reports
an incomplete bundle. Inspect the parent ID printed by `apply`.

```sh
nosctl operation get ID
nosctl operation resume ID -f site/
```

The journal stores filenames, an input digest, target identities and
per-file results. In a context bound to `control`, another operator can
resume from RDB with the same files and endpoint. Otherwise use the
same local journal. The client rereads live state, checks completed
steps for drift and reopens any unfinished resource operations by ID.
For example, after a disk allocation fails for lack of space, add
capacity and resume the parent. A lost creation response is checked
against the original receipt. Recovery preserves earlier failures.

Changing filenames, file contents or targets requires a fresh `diff`
and `apply`. A failed dependency never causes a rollback. Deleting a
file leaves the resource intact. Directory recovery requires the
operator's files and an explicit `resume`.

## Persistent resource reconciliation

Ordinary `apply` remains a one-shot operation. To keep a reviewed
standalone manifest in RDB, upgrade the control group's `rdb.ko` on all
members and register it. The default mode observes drift. For example,
save a NodeSettings document and run

```sh
nosctl reconcile register -f node.toml --dry-run
nosctl reconcile register -f node.toml
nosctl reconcile list
nosctl reconcile get ID
nosctl reconcile status ID
nosctl controller run --reconcile --once
```

The ID identifies the resource and scope. The controller reads the
normalized manifest from the bound control database. Only the typed
intent API can change the `intents/` namespace. Comments and paths on
the workstation are omitted. Each stored document including metadata
must fit in 8 KiB. No guest credentials belong in these files.

To opt into repair, supply the revision from the current registration.
Use the new revision for subsequent edits or to stop tracking it.

```sh
nosctl reconcile register -f node.toml --enforce --expected REVISION
nosctl controller run --reconcile
nosctl reconcile forget ID --expected NEW_REVISION --confirm ID
```

Run the controller under a supervisor. Use a separate terminal for
`forget`. It removes only the desired state. An already authorized
change can finish. Each repair checks the controller lease and intent
revision in one RDB transaction, then uses the provider's own mutation
guards and compares again. There is no transaction spanning RDB and the
target host. A stale version, changed UUID or changed group still requires
review. A failed controller pass returns separate counts of drift,
repairs and resource errors. The continuous controller checks up to
four resources per pass and waits ten seconds between scans.

Repair is supported for NodeSettings, HostFirewall, VNetFirewall,
TCPForward, VNetPort and growth of existing NBS volumes. Other manifests
can be observed. VM power follows the separate managed decision so an
operator's stop takes precedence. Resource reconciliation never creates
a replacement VM, removes a live resource or performs a migration.
Only the separate `--balance` option enables automatic migration.
The full controller uses the power lease and cannot run alongside a
native power leader. The operations-only worker cannot apply repairs.

## Provisioning a VM from a manifest

With a bound control database, an existing NBS image and a VNet network,
save this as `web.toml`. Check the CPU model on your compute hosts.

```toml
apiVersion = "nos/v1alpha1"
kind = "VirtualMachine"
[metadata]
name = "web01"
[spec]
image = "nbs:ubuntu2404"
cpus = 2
memory = "2GiB"
size = "8GiB"
cpu_model = "IvyBridge"
network = "vnet:lan"
firewall = "default"
placement = "spread"
restart = "here"
power = "running"
```

```sh
nosctl diff -f web.toml
nosctl apply -f web.toml --wait --timeout 600
nosctl status vm web01
```

The client needs a complete inventory to establish absence. It chooses
a host, creates a stopped Linux VM and checks the returned UUID, CPU,
memory, root clone, network port and firewall before adopting it. A power
controller must be active to reach `running`. The placement stores the
creation parameters alongside the config digest. Subsequent applies
can change power. A different creation spec requires manual review.
Use `pack` or `spread` and a restart policy of `never`, `here` or
`anywhere`. The latter selects and prepares a standby on a second
host. Automatic takeover still requires the external power verifier.
The image uses the host's default cloud-init settings. Credential files,
public URLs and raw devices are outside this manifest.

Creation and adoption are separate commits. If the CLI loses the first
reply, inspect the create operation and the stopped VM before retrying.
To adopt the verified clone, add `uuid` and `config_sha256` from
`nosctl vm describe web01` to `[metadata]` in a single document and
use `nosctl apply --adopt -f web.toml --dry-run` before applying it.
If the placement already exists but its binding was interrupted, repeat
`vm manage` with that placement's node and restart policy while stopped.
No failed apply deletes a VM or reuses another machine's name.

## Declarative power and runtime settings

`diff` and `apply` accept one TOML document per file. A `ManagedVM`
document controls an already adopted guest. Use the UUID reported by
`nosctl vm desired worker`. The current owner can be the standby after
a handoff. Applying the same power twice preserves the decision revision
and the existing attempt budget.

```toml
apiVersion = "nos/v1alpha1"
kind = "ManagedVM"
[metadata]
name = "worker"
uuid = "14000000-0000-4000-8000-0123456789ab"
[spec]
power = "stopped"
```

```sh
nosctl diff -f worker.toml --exit-code
nosctl apply -f worker.toml --wait --timeout 90s
nosctl status vm worker
nosctl wait vm worker --for ready
```

Use `running` or `stopped`. A controller must be active for convergence.
A wait verifies the actual VM UUID, control group and configuration on
the recorded owner, and fails if another decision supersedes this one.
A changed diff exits with code 5 when `--exit-code` is set.

A `NodeSettings` document sets the current runtime log level (0 to 5)
with the same read-back as `node config apply`. Both commands guard
the previous value and boot ID at the provider. Upgrade the kernel
before using guarded writes. Reapply after a reboot.

```toml
apiVersion = "nos/v1alpha1"
kind = "NodeSettings"
[metadata]
name = "b"
[spec]
log_level = 2
```

## Declarative VM settings

Read an unmanaged VM's saved UUID, host identity and file version with
`nosctl status vmsettings web --node b`. A manifest can change CPUs,
memory in MiB or both. Omitted values keep their previous spelling and
value. Copy the three identity fields and the file digest from status.

```toml
apiVersion = "nos/v1alpha1"
kind = "VMSettings"
[metadata]
name = "web"
host = "b"
host_id = "201a42c8-e568-4af4-8e5c-17b51bd6c894"
uuid = "15000000-0000-4000-8000-0123456789ab"
config_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
[spec]
cpus = 4
memory_mib = 4096
```

```sh
nosctl diff -f web.toml --exit-code
nosctl apply -f web.toml --wait
nosctl wait vmsettings web --node b --for ready
```

The host previews the exact file it would write, retaining comments
and unrelated options. A write requires a stopped VM, a matching UUID
and the reviewed SHA-256. A start, save, migration, clone or removal
can block the update. A changed file requires a new review. Refresh
`config_sha256` before editing the manifest again.

`RestartRequired` means a running VM has different settings.
Stop it explicitly before applying a change. The client never restarts
it. A stopped VM is ready once the file matches. For a running VM,
`--wait` also checks the live CPU count and RAM. A lost response can
be checked with `nosctl operation resume ID`. The journal stores the
requested numbers and both file digests. The complete `vm.toml` stays
on the host, with its previous contents in `vm.toml.prev`.

## Declarative NBS volumes

Upgrade the metadata service on all NBS members, including learners.
Use `nosctl status nbsvolume work --via a` to obtain the confirmed
`group_id` and `next_volume`. For a missing volume, copy `next_volume`
into `metadata.id`, set `expected_mib = 0` and generate a fresh 128-bit
`create_id` once, for example with `uuidgen | tr -d '-'`. Keep that ID
in the manifest for retries. The preferred host must be an active NBS
member. NBS chooses the actual replicas.

```toml
apiVersion = "nos/v1alpha1"
kind = "NBSVolume"
[metadata]
name = "work"
group_id = "0123456789abcdef0123456789abcdef"
id = 9
expected_mib = 0
create_id = "71bc084cc15042b1859b1206c540bfe1"
[spec]
preferred_host = "a"
size_mib = 8192
```

```sh
nosctl diff -f work.toml --exit-code --via a
nosctl apply -f work.toml --via a --wait
nosctl wait nbsvolume work --via a --for ready
```

A concurrent allocation, including a new snapshot, can advance the
cursor. If the name is still free, inspect status and deliberately
update the number before trying again. A repeated create must find
its receipt on the same number, host and size. An unrelated disk of
the same name and size cannot satisfy it. A deleted disk stays deleted
on replay. The controller only observes accepted operations.

For growth, use `volume.volume` for the immutable disk number,
`committed_mib` for the size and `volume.generation` for the last writer
generation. Replace the creation fields with these checks.

```toml
apiVersion = "nos/v1alpha1"
kind = "NBSVolume"
[metadata]
name = "work"
group_id = "0123456789abcdef0123456789abcdef"
id = 9
expected_mib = 8192
generation = 4
[spec]
size_mib = 16384
```

An edit compares the group, disk number, previous size and writer
generation in the metadata log. It cannot shrink a disk, edit a snapshot
or image, change an attachment or take over a writer. After a lost
response use `nosctl operation resume ID`. `--wait` requires the committed
size and healthy replicas confirmed by the metadata leader. The result
reports `volume.health` and `attached` separately. If `check_guest_size`
is true after growth, check whether the active guest sees the added
space. Any guest rescan and filesystem expansion remain separate.

## Declarative TCP forwarding

Inspect an existing VM with `nosctl status tcpforward web --node b --port 8443`.
Use the API host ID and VM UUID from that response. The VM needs a NIC
and a writable, unmanaged definition. No listener is required for inspection.

```toml
apiVersion = "nos/v1alpha1"
kind = "TCPForward"
[metadata]
name = "web"
host = "b"
host_id = "00000000-0000-4000-8000-000000000001"
uuid = "14000000-0000-4000-8000-0123456789ab"
[spec]
port = 8443
guest_port = 443
```

```sh
nosctl diff -f forward.toml --exit-code
nosctl apply -f forward.toml
nosctl wait tcpforward web --node b --port 8443 --for ready
```

The response reports `saved` and `listener` guest ports separately. A stopped
VM stores the mapping with `deferred = true` until the next start. Apply
returns immediately in that case, even with `--wait`. A separate `wait`
follows activation. Readiness verifies the listener and saved mapping.
The guest firewall still governs access and the guest service must answer.

The provider refuses a port saved by another VM or a change to an
existing destination. To change one, remove the old mapping explicitly.
The provider holds the VM and serializes listener publication across
a version-checked configuration update. A running VM binds before
persisting a new mapping. If publication fails after persistence,
inspect the VM and reapply. Removing a manifest never deletes a forward.

## Declarative host firewall

Use `nosctl status hostfirewall edge --node b` to review the saved
policy, API host ID, file SHA-256, affected local ports and whether the
cache and virtual switch match the file. For an unused firewall the
switch has no work to perform. The implicit `default` uses `absent`
before a file exists. Other firewalls must already exist.

```toml
apiVersion = "nos/v1alpha1"
kind = "HostFirewall"
[metadata]
name = "edge"
host = "b"
host_id = "00000000-0000-4000-8000-000000000001"
file_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
[spec]
inbound = "deny"
outbound = "allow"
rules = ["allow in tcp 443"]
```

Replace both example identifiers with the values from `status`.

```sh
nosctl diff -f host-edge.toml --exit-code
nosctl apply -f host-edge.toml --wait
nosctl wait hostfirewall edge --node b --for ready
```

Apply validates the whole list and checks the file under the same lock
as `hv fw`. A policy change replaces the file in canonical format,
including its header, and the switch rechecks established flows.
Avoid concurrent edits outside hv. A changed file blocks a conflicting
write. If the file already matches but installation failed, apply can
finish installation without rewriting the file. A lost reply can also
be resolved with `nosctl operation resume ID`. After a successful
edit, refresh `file_sha256` before changing the policy again.

## Declarative cluster firewall

Inspect an existing policy with `nosctl status vnetfirewall edge --via a`.
Use the `firewall` object's `group_id`, `id` and `revision` in the
manifest. The top-level revision tracks the entire VNet table. Upgrade
all members before replacing a policy, including learners.

```toml
apiVersion = "nos/v1alpha1"
kind = "VNetFirewall"
[metadata]
name = "edge"
group_id = "0123456789abcdef0123456789abcdef"
id = 7
revision = 1
[spec]
inbound = "deny"
outbound = "allow"
rules = ["allow in tcp 443", "deny out tcp 25"]
```

```sh
nosctl diff -f edge.toml --exit-code --via a
nosctl apply -f edge.toml --wait --via a
nosctl wait vnetfirewall edge --for ready --via a
```

Both policies and the full ordered list of up to 64 rules are required.
The first matching rule wins. Use `rules = []` to clear all exceptions.
Review the affected ports before applying. Installation closes existing
flows the new policy denies. Each apply reads a fresh table. One Raft
entry compares that table revision, group, firewall ID and reviewed
policy revision before replacing the rules. Refresh the manifest revision
before the next edit. Reapplying an identical policy leaves it unchanged.

The operation journal stores the exact parameters for resuming a lost
response. Bound contexts require the plan to fit the 8 KiB journal entry.
`--wait` checks the table installed on the hypervisors. An unreachable
member leaves readiness unconfirmed. Create and delete remain explicit
`nosctl vnet firewall` commands.

## Declarative VNet port

Use `nosctl vnet port list --via a` to find an existing port and
`nosctl status vnetport 29 --via a` to inspect it. Copy the port number
as a decimal string and the `group_id`, VM `uuid`, `generation` and
`revision` from `binding`. The revision covers the entire VNet table.
All VNet members, including learners, need support for `port_apply`.

Choose an existing firewall with `nosctl status vnetfirewall edge --via a`
and use its `firewall.id`. For a public address, first arrange upstream
routing and reserve it with `nosctl vnet public add 198.51.100.55 b --via a`.
Check `nosctl vnet public list --via a` and look up the gateway host's
numeric registry node ID with `nosctl nodes`. Refresh the port status
after reserving the address.

```toml
apiVersion = "nos/v1alpha1"
kind = "VNetPort"
[metadata]
name = "29"
group_id = "0123456789abcdef0123456789abcdef"
uuid = "15000000-0000-4000-8000-0123456789ab"
generation = 4
revision = 21
[spec]
firewall_id = 7
public_ip = "198.51.100.55"
gateway = 2
```

```sh
nosctl diff -f port.toml --exit-code --via a
nosctl apply -f port.toml --wait --via a
nosctl wait vnetport 29 --for ready --via a
```

Set either the firewall or the address and gateway pair, or both.
Omitted settings stay in place. VNet commits both changes in one Raft
entry. A changed binding requires a fresh table revision. Even an
identical request must match the port generation and VM UUID. An
address in use by another port, a different gateway or an existing
different address on this port blocks the edit. Moving, releasing or
rerouting an address remains an explicit operation.

`--wait` checks the table installed on the port owner and gateway.
An idle host elsewhere can stay idle. A stopped guest or an inactive
keeper can leave the binding committed with readiness still pending.
After a lost response, `nosctl operation resume ID` checks the reviewed
change against the next revision. If another edit prevents confirmation,
inspect the current binding and run a fresh diff.

## Declarative VNet

Save one document in `app.toml`.

```toml
apiVersion = "nos/v1alpha1"
kind = "VNet"
[metadata]
name = "app"
manager = "platform"
[spec]
subnet = "10.20.0.0/24"
mtu = 1400
out = true
encrypt = true
```

```sh
nosctl diff -f app.toml --exit-code --via a
nosctl apply -f app.toml --dry-run --via a
nosctl apply -f app.toml --wait --timeout 90s --via a
nosctl status vnet app --via a
nosctl wait vnet app --for ready --via a
```

The VNet command checks group, revision, owner and VNI. Review a matching
unmanaged network before `--adopt`. A different manager or a replacement
subnet, MTU or outbound policy blocks the update. Omitted values on existing
networks survive. Encryption can be enabled explicitly during adoption.
With a bound control database, the accepted VNI, owner and desired state
are recorded alongside the completion receipt. Reapplying an identical
managed document skips writes. A changed VNI requires review. Readiness
compares each active keeper's instance, table revision and hosts digest
with its local VNet member. An idle switch without consumers needs no
installation. Unknown observations remain pending.
The `--wait` requirement survives a client restart. A controller
keeps the operation pending until the accepted VNI and version are
installed. `operation resume ID --wait` checks current readiness even
when a previous observation had already completed the operation.

## Capacity and balancing

```sh
nosctl node capacity
nosctl vm balance --dry-run --min-gain 10
nosctl vm balance --confirm VM_UUID --min-gain 10 --timeout 600
```

Capacity shows admitted resources, including cores excluded by the
hypervisor and outstanding reservations. Assigned vCPUs can be fewer
than occupied CPU slots. Free memory includes the effect of host
allocations. The percentages describe available placement capacity.
Use performance counters for CPU activity and guest I/O rates.

The planner ranks moves by the predicted reduction in the higher
of CPU and memory occupancy on the busier host. The default minimum
improvement is ten percentage points. At most eight candidates undergo
detailed migration checks. Previewing a plan makes no changes. Confirmation
requires the suggested UUID and repeats discovery and eligibility checks.
One invocation moves at most one guest.

For continuous balancing, explicitly enable `nosctl controller run
--balance --timeout 600`. The elected worker considers only managed
VirtualMachine manifests with spread placement and local restart policies.
It checks at most once every five minutes and skips balancing while a
managed move is outstanding. A committed transfer must match the controller
lease epoch. The controller never changes a prepared HA pair's owner
to rebalance capacity. Review interrupted transfers using the operation
journal. Replacing the worker also resets its local scheduling interval.

## Temporary maintenance

Use the following commands when a machine will return with its original
identity and disks.

```sh
nosctl node maintenance a on --evacuate --dry-run
nosctl node maintenance a on --evacuate --wait --timeout 1800
nosctl vm list --node a --wide
nosctl node maintenance a off
```

By default the planner finds destinations for the running guests. Use
`--to b` to constrain all moves to one target. It checks every move
before enabling maintenance. It leaves powered-off definitions alone.
Blocked migrations, a pending create or a managed reservation need
operator attention. The client records the destinations and checks
UUID, disk writers and VNet ownership before reporting success. Resume
an interrupted operation with `nosctl operation resume ID --wait`.
Clearing maintenance blocks further moves in a resumed operation.

Maintenance excludes the node from automatic placement. It does not
seal manual admission at the hypervisor or change group membership.
Check for new work, remaining quorums and replica health before a reboot.
Turn maintenance off after verifying the host. Guests stay on their
current owners. Without `--evacuate` the command only changes the flag.

## Planned retirement

```sh
nosctl node drain a --auto --via c --dry-run
nosctl node drain a --auto --via c --wait --timeout 1800
nosctl node drain a --to b --via c --dry-run
nosctl node drain a --to b --via c --wait --timeout 1800
nosctl node remove a --via c --dry-run
nosctl node remove a --confirm a --via c --timeout 180
```

Use either `--to` for one destination or `--auto` to spread running guests.
Automatic evacuation considers larger guests first, subtracts reservations
and earlier planned moves from CPU, RAM and slots, then verifies each
migration including NBS ownership and the VNet port. It records the
chosen destinations before sealing the source. It checks each again
before sending the first request. A resumed operation keeps its original
destinations. An incomplete plan sends no moves. Automatic selection
does not reserve capacity against unrelated changes during evacuation.

Drain is for **permanent retirement**. Use `node maintenance a on` for
temporary maintenance. Drain installs a registry ticket and seals new VM
admission in `/etc/hv/drain`. It moves eligible running VMs serially, then
seals VNet and NBS admissions and waits for storage copies. Move public
gateways and adjust upstream routing separately. Resolve stopped,
protected or folderless guests and host forwards explicitly. No disk or
VM folder is deleted as a shortcut. Three surviving storage hosts need
room for the remaining replicas.

Retirement requires reachable and verifiable members, including matching
cluster, hv, vnet, nbs-mds and rdb providers. An uninitialized data group
must be confirmed absent. The command retires VNet, NBS and each local
RDB member through surviving voters before removing the registry member.
A partial failure leaves maintenance in force. Reuse the operation ID
to finish after resolving the blocker. Verify `nosctl nodes`, remove the
retired mapping with `config remove-host`, then separately decommission
the server and its credentials. There is no force removal of a lost host.

Use `nosctl operation get ID` to see the durable evidence. The fields
`admission_closed` and `compute_empty` confirm the local ticket and
compute evacuation. `vnet` and `nbs` record group verification. For a
removal, `rdb-0`, `rdb-1` and subsequent entries refer to the databases
in `plan.databases` in order. `registry_ready` means the final checks
passed. Require `complete` before decommissioning.

After a lost response use `nosctl operation resume ID --wait` from the
same context or another workstation bound to the same control database.
The client checks the maintenance ticket, placements, outstanding
creates and database identities again. A new database or an unfinished
join blocks removal. The surviving voters must confirm departure before
the client asks the registry to retire the host.
