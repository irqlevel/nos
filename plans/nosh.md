# Separating nosh from the deployment inventory

**Proposal.** The [current runner](../docs/nosh.md#source-map) links
`inventory` into `nosh-lang`. The goal is to compile and execute the
language with arbitrary data sources, while keeping existing `.nosh`
files and their failure behavior.

## Where the dependency enters

| Current code | Responsibility to move |
|---|---|
| [plan.rs](../src/crates/modules/tools/nosh-lang/src/plan.rs) | `Plan.hosts` owns `Vec<Node>`. The compiler knows the `hosts`, `peers` and `host.disks` collections, host fields, a pending IP and the subnet argument validator. |
| [lib.rs](../src/crates/modules/tools/nosh-lang/src/lib.rs) | The runner loads TOML settings and calls private address checks through `inventory`. |
| [steps.rs](../src/crates/modules/tools/nosh-lang/src/steps.rs) and [script.rs](../src/crates/modules/tools/nosh-lang/src/script.rs) | Preflight, labels, dispatch and `exec` parse and bind `inventory::policy::Command`. |
| [The entry module](../src/crates/modules/tools/nosh/src/lib.rs) | The file runner recognizes a `config` header, passes `Node` slices and triggers address resolution for `.ip`. |
| [The deployment module](../src/crates/modules/mgmt/deploy/src/commands.rs) | `Settings::compile` already constructs a generic table named `networks` and supplies globals. It still passes hosts separately. |

Removing the `inventory` dependency from the manifest alone would leave
all four uses in the language library. Start from the table interface
already used for networks.

## Proposed dependency direction

```text
mod-nosh   ─┐
            ├─> nosh-runtime ─> nosh-lang
mod-deploy ─┘        ├────────> inventory <─ mod-sshd
                     └────────> kcore
```

`nosh-runtime` is a proposed Rust library shared by the two command
modules. It implements the interfaces defined by `nosh-lang` using nos
services. It adds no kernel module, command, network service or new
cross-module ABI. Keep the SSH client independent of the language.
Putting the language adapter in `inventory` itself would also link
the language into the SSH dependency graph.

The first milestone removes `inventory` from the language library.
The existing command modules can keep their other direct dependencies.
A separate step can move the task runner and filesystem access behind
the same boundary for a host-testable `no_std` plus `alloc` core.

## Data boundary

Let the compiler ask for an ordered collection by name, a row's default
word, a named field or a child collection. The environment owns the
records for one invocation. A row handle belongs to that snapshot.
Return distinct errors for an unknown collection, an unknown field
and an unavailable value. Keep the field schema available for an empty
collection so the compiler can check a loop body without executing it.

| Expression | Generic operation | Deployment adapter |
|---|---|---|
| `for h in hosts` | Look up a collection | Coordinator followed by peers |
| `for p in peers` | Look up another collection | A view of the same snapshot with the coordinator omitted |
| `${h}` or `${h.name}` | Read the default word or a field | Host name |
| `for d in h.disks` | Read a child collection on the current row | Stable IDs selected in `nbs.toml` |
| `${net.mtu}` | Read a field on the current row | Validated MTU from the network table |
| `${h.ip}` | Request a field that may need resolution | Preview a pending value or resolve the checked address before running |

Only the adapter maps those names to TOML files, validates settings,
filters peers and understands addresses. Record field requests while
parsing expressions. This replaces the current source-wide searches
for strings such as `.ip}`. An unrelated field named `ip` or a line
of text must never trigger private network configuration.

Keep script identifiers and safe word substitution in the language.
Move command-independent string helpers there or into a shared text
library. Let the runtime supply domain-specific argument validators
such as `subnet`. Resolve a `config` header in the entry module, then
pass the body, globals and source line offsets to the compiler.

## Command boundary

1. **Plan.** Validate each command template, including both branches.
   Ask the runtime for an opaque prepared command and a display label.
   The runtime checks the outer command and nested SSH or startup
   command. Bind an alias to the checked endpoint, fingerprint and
   interface from the same inventory snapshot.
2. **Resolve.** Keep `nosh check` offline. For execution, resolve only
   requested live fields and finish preflight before running the first
   action. Preserve the existing checks across all selected recipes.
   Keep the same host identities through address resolution.
3. **Run.** Render safe captured words, revalidate the final command
   and dispatch through the existing task API. Preserve the distinction
   between a completed command, a failed transport and a closed session.
   `run`, `expect`, `let`, conditions and `exec` must use the same policy.
   Keep agent requests scoped to the invoking session.
4. **Report.** The language owns file and line numbers, branching,
   `exit_code` and function scope. Use the runtime label in diagnostics.
   Keep captured values and credentials out of the preview and trace.

## Migration and checks

* First move records and field lookup behind the data interface.
  Exercise a synthetic `projects` collection with a `project.files`
  child collection and no host settings. Verify empty rows, nested
  scopes, missing fields and the plan size limit.
* Move policy, command binding and address checks to the adapter.
  Test a modified `hosts.toml` between two steps. The second step must
  still use the original verified host. Test an offline preview with
  neither an SSH agent nor an active private network.
* Remove the dependency from [Cargo.toml](../src/crates/modules/tools/nosh-lang/Cargo.toml)
  and inspect the transitive dependency graph. Build both architectures
  and run the [two-node test](../tests/deploy-test.py), [SSH test](../tests/sshd-test.py)
  and [image test](../tests/image-test.py). Preserve existing scripts,
  the explicit cleanup branches and the short `setup` command.

This proposal makes the **language library** independent of inventory.
The installed `nosh.ko` would still link the adapter to support existing
plain scripts with host loops. A fully inventory-free `nosh.ko` would
require supplying those collections through a separate provider or
requiring an explicit deployment entry point for such scripts.
