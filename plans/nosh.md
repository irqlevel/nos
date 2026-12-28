# Separating nosh from the deployment inventory

**Implemented.** [nosh-lang](../src/crates/common/text/nosh-lang/Cargo.toml)
is a freestanding library using `core` and `alloc`. It forbids unsafe code
and has no Cargo dependencies. The [language guide](../docs/nosh.md)
covers the syntax used in the installed scripts.

## Dependency direction

```text
mod-nosh   ─┐
            ├─> nosh-runtime ─> nosh-lang
mod-deploy ─┘        ├────────> inventory <─ mod-sshd
                     └────────> kcore
```

The diagram shows the language integration. The command modules also
use `kmod` and `kcore` directly. The deployment module uses `inventory`
and `conf` to read and update settings. `nosh-runtime` is a Rust library
linked into two existing modules. There is no separate runtime module,
kernel ABI or service to start.

| Component | Responsibility |
|---|---|
| [nosh-lang](../src/crates/common/text/nosh-lang/src/lib.rs) | Language syntax, typed values, imports, scopes, control flow, exit codes and diagnostics |
| [nosh-runtime](../src/crates/modules/tools/nosh-runtime/src/lib.rs) | Bind the language to command tasks, standard streams, prompts and session requests |
| [Context](../src/crates/modules/tools/nosh-runtime/src/context.rs) | Provide data for a single plan, resolve requested fields, check commands and bind destinations |
| [inventory](../src/crates/modules/mgmt/inventory/src/lib.rs) | Read and validate deployment records, addresses and SSH settings |
| [mod-nosh](../src/crates/modules/tools/nosh/src/lib.rs) | Resolve files and delegate entries with a `config` header to `recipes file` |
| [mod-deploy](../src/crates/modules/mgmt/deploy/src/commands.rs) | Supply recipe globals and network rows, check the batch and provision addresses before running services |

## Data boundary

The compiler requests a root collection by name. When it sees a direct
field on a bound row, it asks the environment for that field. The nos
adapter loads only the required settings. Literal text containing `.ip}`
cannot request a network check. A host test can supply a field called
`ip` without any dependency on networking.

[Value](../src/crates/common/text/nosh-lang/src/data.rs) represents
strings, integers, booleans, objects and ordered collections. An object
can expose a default word under the empty key. A collection can provide
a sample row to validate an empty loop body. The compiler discards the
steps for that body. Collection groups let two views of the same data
share the restriction on nested use.

| Expression | Language operation | Meaning in the nos adapter |
|---|---|---|
| `for h in hosts` | Iterate over a named collection | Coordinator followed by peers |
| `for p in peers` | Iterate over a second view | Same snapshot without the coordinator |
| `${h}` or `${h.name}` | Read the default word or a named field | Host name |
| `for d in h.disks` | Iterate over a child collection | Stable IDs selected in `nbs.toml` |
| `${net.mtu}` | Read an integer field | Validated MTU from the network table |
| `${h.ip}` | Request and read a field | Address from the snapshot or a pending value in a preview |

A [host test](../tests/fuzz/nosh/language.rs) supplies projects and
files instead. This example needs an embedding application that
provides `projects` and the `show` command.

```text
for project in projects
    for f in project.files
        run show ${project.name} ${f} ${f.size}
    end
end
```

Bindings retain a root name and a path of row indices and fields.
The environment must preserve row order as it populates fields.
The compiler copies the resulting words into the plan. Rows and
directives cannot be constructed from command output.

## Command boundary

1. **Plan.** `Environment::validate` checks command templates on both
   branches. The adapter checks nested commands, resolves aliases
   and holds the verified SSH inventory. The plan owns the environment.
   The compiler accepts an optional expected header supplied by the
   caller. It has no built-in TOML parser or service names.
2. **Resolve.** `nosh check` stays offline. A plain script requesting
   private addresses resolves them against its existing snapshot and
   recompiles. A deployment checks all selected recipes and prerequisites
   before provisioning. It rebuilds the final plans from the checked
   settings before starting the first service. Resolved addresses can
   also affect which interface reaches a peer.
3. **Run.** `Environment::bind` validates the rendered command against
   the same records. `Io::execute` either captures output or forwards
   the terminal for `exec`. The runtime keeps agent requests scoped to
   the invoking session. It distinguishes a completed command's nonzero
   exit code from transport failure and session closure.
4. **Report.** The language owns file and line numbers, branching,
   `exit_code` and function scope. `Environment::label` supplies the
   destination. The interpreter retains placeholders for captured
   words in the trace and diagnostics.

## Verification

Run `python3 tests/nosh-test.py` to compile the language with host
`rustc` alone. The tests exercise nested data, empty collections,
missing fields, inactive branches, imports, policy and status handling.
The [two-node test](../tests/deploy-test.py) removes the host file
between planning and execution in a disposable guest. Both `run ssh`
and `exec ssh` must still reach the pinned peer. The [SSH test](../tests/sshd-test.py)
checks local use before and after the server is loaded. The
[image test](../tests/image-test.py) exercises the installed menu.

The installed `nosh.ko` still links `inventory` through `nosh-runtime`
so plain scripts can use host collections. Removing that last link
would require a separate provider for these collections or an explicit
deployment entry point for scripts using them.
