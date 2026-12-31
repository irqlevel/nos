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

The client reads the serving candidate's IPC details, obtains an
invitation from the named member and delivers its token in memory.
After a lost reply check `cluster hosts`, `cluster status --node b`
and `jobs --node b`. A repeat recognizes an existing verified member.
An outstanding invitation blocks another. To retire an unused invitation
use `nosctl cluster revoke b ID --via a` with its exact ID. Join touches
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
```

The client gets a quorum-confirmed registry view. Only enrolled voters
and learners outside maintenance are eligible. Each host has to pass
the normal API, pin and IPC identity checks. Placement requires the
updated x86-64 hypervisor with `vm.capacity`, an administrator key and
the host's virtualization extension enabled. Older or unreachable
hosts are skipped. Explicit `--node` and direct mode keep their
single-host semantics.

1. Up to four workers probe compute capacity. Only sizing fields go to
   the VM provider in this pass. It applies the Linux or Windows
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

The dry-run JSON reports `node`, `computeProbes`, `computeFits`,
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

Placement is a one-time decision. A dry run reserves nothing. Powered-off
VMs have no CPU or memory reservation. Normal explicit operations can
change availability between checks. Names remain local to each host.
Inspect the selected host before retrying an interrupted operation.
There is no cluster-wide name lock, automatic restart or rebalancing.

## Inventory and operations

```sh
nosctl nodes --selector service=vm
nosctl node describe a
nosctl vm list -o json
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

## Other resources and limits

```sh
nosctl node config get a
printf 'log_level = 2\n' > a.toml
nosctl node config diff a -f a.toml
nosctl node config apply a -f a.toml
nosctl firewall rule add local-web 'allow in tcp 443' --node a
nosctl forward add local01 --node a --port 8443 --guest-port 443
nosctl vnet create app --subnet 10.20.0.0/24 --mtu 1400 --via b
nosctl vnet firewall create web --via b
nosctl nbs volume create data01 --size 40GiB --via c
nosctl nbs volume snapshot data01 --name before-upgrade --via c
nosctl vm migrate web01 --from a --to b --dry-run
nosctl vm migrate web01 --from a --to b --wait --timeout 600
nosctl node maintenance a on --via b
nosctl node remove a --dry-run
```

Node settings cover live `log_level` only. Diff compares the value and
apply skips a match and reads back a change. Concurrent edits can race.
No background controller enforces VM power or configuration.

For replicated groups choose a known group member with `--via`. Select
the writer for an attached volume's snapshot. The registry check does
not establish group identity, writer generation or revision. Group
operations currently have the existing providers' concurrency semantics.
The client has no device initialization or wipe command.

A migration needs an eligible running VM and destination. `--cold`
pauses it for the whole copy. Migration dry runs check routing, identity and
visible prerequisites only. Resource reservations and the hypervisor's
storage, network and CPU checks happen at execution. After a successful
wait the client checks the destination UUID. After an interrupted move
inspect both hosts and the NBS writer before taking further action.

`node drain` and `node remove` only inspect with `--dry-run` and return
a blocked result. Safe retirement needs durable admission holds and
evacuation evidence from all groups. See the [remaining work](../plans/nosctl.md#delivery-order-and-acceptance).
