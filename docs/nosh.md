# nosh

**nosh** runs a sequence of nos [shell commands](shell-commands.md)
from a `.nosh` file. A script can check a result, branch, call a
function and return a status to its caller. The installed
[setup menu](../build/image/setup/setup.nosh) is one such script.

The [nosh module](modules.md#nosh-and-deploy) registers the command.
Fresh installations load it from `/etc/rc`. On a system where `lsmod`
does not list `nosh`, run `insmod nosh` first. A local script can run
on the console with the SSH server unloaded.

## First script

Save the following text in `/version.nosh` on the nos machine.

```text
args expected:name
let report = run version
let system = word report 1
if ${system} != ${expected}
    print Expected ${expected}, found ${system}
    exit 3
end
print Running ${system}
```

At the nos prompt, preview the script, then try both paths.

```text
nosh check /version.nosh nos
nosh run /version.nosh nos
echo $?
nosh run /version.nosh other
echo $?
```

The preview lists both branches and ends with `preview only`. The
first run prints `Running nos` and returns 0. The second prints
`Expected other, found nos` and returns 3. In an interactive session,
`echo $?` reads the previous status. A one-shot SSH client receives
the script's status directly.

## Finding and checking a file

| Command | Effect |
|---|---|
| `nosh check <file.nosh> [args...]` | Load the sources, validate arguments and expand a plan without running its commands. |
| `nosh run <file.nosh> [args...]` | Build the plan, check prerequisites and execute the selected branches. |
| `setup plan` | Run the deployment menu's plan action. This can contact peers. |
| `setup --dry-run apply` | Preview the configured deployment offline. |

A bare name such as `version.nosh` is looked up in `/etc/setup`, then
`/lib/setup`, then `/`. An absolute path selects the exact file.
Use an absolute path for files in other directories. Only a missing
file permits a fallback. A broken override produces an error.

`check` reads local files. It checks imports, expanded calls, both
branches of a conditional, references and command policy. It cannot
predict a command's exit code, check a remote login, prove that a
module is loaded or evaluate text captured at run time. A function
body expands when it is called. Check a caller that exercises the
function you are editing.

## Commands, calls and output

| Statement | What happens |
|---|---|
| `run version` | Start a shell command on a task, wait for it and show its output. |
| `let report = run version` | Wait for the same command and capture the output silently. |
| `expect nos \| version` | Require a zero status and the literal substring `nos` in the output. |
| `call verify nos` | Expand the function in the caller's plan. Commands in its body start their own tasks. |
| `exec inventory hosts` | Forward input, output and diagnostics to the command. End the whole script with its status. |
| `print Ready` | Print one line. |
| `let reply = ask Continue?` | Prompt on the terminal and read an echoed line. Empty input becomes `-`. |
| `exit 3` | End the whole script immediately with status 3, even inside a function or loop. |

`run` and `expect` collect a command's stdout and stderr together.
They supply no interactive input. Use `exec` when the last command
needs the terminal or separate streams. `exec` also ends the script
when the command fails.

The vertical bar in `expect` separates the pattern from a single
command. It does not connect two commands. Each command receives
the remainder of its line according to its own syntax. For instance,
`ssh` accepts a quoted command.

## File structure and arguments

Use one statement per line. Blank lines and lines whose first
non-space character is `#` are ignored. Use printable ASCII for
statements. Indentation helps the reader. Each `if`, `for` and `fn`
ends at its matching `end`.

1. An optional first line declares `args` or selects a deployment
   [configuration](deploy.md#writing-a-script).
2. Place `include`, `fn`, `quiet` and `require file /absolute/path`
   before executable statements. `quiet` hides the normal trace and
   final `done` during execution. A required file must be nonempty
   at run time.
3. Put the main sequence after the declarations. Reaching the end
   returns success.

Pass arguments as whitespace-separated words. A declaration such as
`args label:name subnet:subnet ...options` requires the first two
words. The last parameter collects the rest. An entry file without
an `args` header accepts no positional arguments. A `config` recipe
uses its deployment command's arguments.

| Declaration | Accepted input |
|---|---|
| `args path` or `args path:word` | Up to 255 letters, digits or characters from `._-:/`. |
| `args node:name` | One to 63 lowercase ASCII letters, digits or hyphens. |
| `args subnet:subnet` | An aligned IPv4 network with a prefix from 1 to 30. |
| `args action:confirm` | The literal word `confirm`. |
| `args ...argv` | Zero to 32 words, up to 255 bytes each. The additional characters `+=@` are allowed. |

Use `${argv}` for the entire variadic list, `${argv.count}` for its
length and `${argv.1}` for its first word. A missing position expands
to `-`. The [menu](../build/image/setup/setup.nosh) uses these forms
to choose between prompting and forwarding arguments.

## Functions and include

Save a function in `/checks.nosh`.

```text
fn verify expected
    let report = run version
    let system = word report 1
    assert ${system} == ${expected}
end
```

Save its caller in `/audit.nosh` and run `nosh run /audit.nosh nos`.

```text
args name:name
include checks.nosh

call verify ${name}
if exit_code != 0
    print Version check failed
    exit exit_code
end
print Version check passed
```

A relative import starts in the importing file's directory. Absolute
imports work too. Use `.nosh` paths without empty components, `.` or
`..`. Each library can contain other imports and functions. Top-level
actions in a library, duplicate function definitions, cycles and
recursive calls are errors.

Function arguments are positional. A final `...line` parameter accepts
the remaining words. Pass loop variables explicitly. Function locals
expire on return. A function reaches `end` to return normally. There is
no independent child script invocation. Both `run nosh run child.nosh`
and `exec nosh run child.nosh` fail validation. Move shared work into
a function and `call` it from each entry file.

## Variables and checks

`let` binds a name for the rest of the block. Use a single word for
a literal. A captured value can have many lines. Refer to it by name
in a selector or predicate. Insert a single word with `${name}`.

| Expression | Result |
|---|---|
| `let name = word report 1` | First whitespace-separated word. The index starts at one. Use `last` for the final word. |
| `let entry = row report nos2 node` | First line whose leading words match the given words exactly. |
| `let token = after reply cluster join` | First word after the literal marker. |
| `let key = hex reply 64` | First complete line of 64 hexadecimal digits. |
| `if row report nos2 node` | A matching row exists. |
| `if line report ipcnet start` | A trimmed line equals the text. |
| `if contains report -- serving` | The text occurs anywhere in the output. |
| `if starts report nos` | The output starts with the text. |

A missing field fails the step. Captured command output loses trailing
line endings. A captured value inserted into a command must be a
nonempty word of letters, digits or `._-:/+=@`. It cannot select the
executable or the SSH destination. The trace shows placeholder names
for captured values. `print` and `exec` can still disclose data. Keep
secrets out of arguments, prompts and literal script text.

## Conditions and exit

A failed command stops the script by default. Choose a conditional
when failure is an expected answer, or an explicit status check
when failure needs a separate action.

```text
if run stat /etc/rc
    print Found the boot file
else
    print Cannot read the boot file
    exit $?
end
```

* `if run` tests the command's status and hides its output. `if expect`
  also checks for literal text. A normal nonzero command result takes
  the `else` branch, if present. A transport failure bypasses this
  test. Use `if exit_code` after `run ssh` to handle transport failures.
* `if <word> == <word>` and `if <word> != <word>` compare words. Use
  `if $? == 127` inside `else` to inspect the failed test's status
  before another test replaces it. `not` negates a test.
* `assert` accepts the usual command, predicate and word tests. A
  failed assertion stops execution unless its status is checked.
* `exit`, `exit $?` and `exit exit_code` propagate the current status.
  Literal exit codes range from 0 to 255. `print` preserves the
  previous status.

### Explicit cleanup

Write `if exit_code != 0` immediately after `run`, `expect`, `let`,
`assert` or `call` in the same block. Both `==` and `!=` accept an
unsigned decimal code. The comparison preserves the checked status.
A failed command inside a checked function skips the rest of the call
and reaches the nearest applicable check. The interpreter reports
the failing step even when a branch recovers and returns 0.
A function that reaches its end returns 0, even when its last
conditional tested false. An explicit `exit` ends the whole script.
A word assigned from an argument stays a word, including `run` and `ask`.

Save this example in `/probe.nosh`. It reserves a temporary file at
the path you supply. Use a new path such as `/nosh-probe`.

```text
args path:word
run touch ${path}
run stat /missing-for-nosh-test
if exit_code != 0
    let original = exit_code
    run rm ${path}
    if exit_code != 0
        print Remove ${path} manually
    end
    exit ${original}
end
run rm ${path}
```

When the probe fails, `let original = exit_code` keeps the first
failure across the cleanup command. Checking the cleanup matters
too. An unchecked cleanup error would end the script with its own
code. The interpreter schedules no automatic cleanup. The
[deployment recipes](deploy.md#explicit-cleanup) use explicit branches
to revoke an invitation and restore encryption.

| Status | Meaning |
|---|---|
| 0 | Success |
| 1 | Operation failed, assertion failed or expected text missing |
| 2 | Invalid arguments on commands that distinguish usage errors |
| 125 | Command task or output buffer could not be started |
| 127 | Unknown shell command |

A diagnostic includes the file, source line, destination, expanded
step number, operation and code. Check the first failing step when
a caller reports a second error.

## Loops

`for item in collection` binds one record at a time. Commands remain
local until the script explicitly runs `ssh`. The following file
requires a configured [inventory](deploy.md#connect). Run it from
the coordinator with an SSH agent forwarded to that session.

```text
for peer in peers
    run ssh ${peer.name} "version"
    if exit_code != 0
        print Could not check ${peer.name}
        exit exit_code
    end
end
```

These are the collections supplied by nos. An application embedding
the language can expose other records and nested lists through
[typed inputs](../src/crates/common/text/nosh-lang/src/data.rs).
A script can iterate over the data supplied by its environment.

| Collection | Available values |
|---|---|
| `hosts` | Coordinator first, then peers. `${host}` and `${host.name}` give the name. `${host.nic}` and `${host.ip}` request private network settings. |
| `peers` | The same fields, excluding the coordinator. |
| `host.disks` | Stable device IDs inside a loop with `host` bound. |
| `networks` | Available in a VNet recipe. Fields are `name`, `subnet`, `mtu` and `encryption`. |

Use different variable names in nested loops. A collection can be
active only once at a time. Empty peer and disk loops perform no work.
The compiler still validates their bodies. A VNet loop requires at
least one configured network. Ordinary peer checks can use only
`hosts.toml`. Referencing `${host.ip}` can trigger live private address
checks during `run`. See [deployment settings](deploy.md#management-and-private-addresses).

## Execution limits

The `nosh` entry module runs one script at a time. A concurrent or
recursive attempt can fail with `another script is running`. The
deployment module has its own guard for inventory and recipe operations.

Treat a script like commands typed by the administrator. The runner
checks command names and substitutions during planning and execution.
It rejects recursive invocations, `setup`, `rmmod`, `sshd stop`, reboot
and shutdown commands. Only `rc add` is accepted for `rc`, and the
startup command is checked too. NBS device registration requires
a [confirmed disk recipe](deploy.md#services). For SSH, the line
limit includes the resolved endpoint, interface and fingerprint.
The runner checks known lengths before execution and checks
substitutions from captured output when those values become available.

| Resource | Bound |
|---|---|
| Entry file and libraries | 32 files, 32 KiB per file, 128 KiB combined, import depth 16 |
| Functions and blocks | 128 functions, 16 nested blocks including calls |
| Statements and plan | 1,023 bytes per line, 1,024 executable steps, 2,048 instructions including control flow, 64 KiB of expanded text |
| Captured output | 64 KiB per command, 256 KiB for stored values |
| Deployment inventory | 16 hosts |

## Source map

Five Rust packages implement the runner and deployment support.
Two produce loadable modules. The other three are Rust libraries linked
into their consumers. The shell commands run in kernel tasks.

```
nosh run /audit.nosh nos
  nosh.ko -> nosh-lang -> nosh-runtime -> command task -> version

setup plan
  deploy.ko (setup) -> nosh run setup.nosh plan
    -> deploy.ko (recipes) -> nosh-lang -> preview

run ssh nos2 "version"
  command task -> sshd.ko (ssh) -> owning session -> peer
```

| Package | Source | Role |
|---|---|---|
| `mod-nosh` | [tools/nosh](../src/crates/modules/tools/nosh/src/lib.rs) | `nosh.ko` registers `nosh`, resolves paths and delegates a `config` entry to `recipes file`. |
| `nosh-lang` | [common/text/nosh-lang](../src/crates/common/text/nosh-lang/src/lib.rs) | Kernel-independent compiler, typed inputs, execution loop and status handling. |
| `nosh-runtime` | [tools/nosh-runtime](../src/crates/modules/tools/nosh-runtime/src/lib.rs) | Binds the language to command tasks, terminal I/O and a [snapshot of the inventory](../src/crates/modules/tools/nosh-runtime/src/context.rs). |
| `mod-deploy` | [mgmt/deploy](../src/crates/modules/mgmt/deploy/src/lib.rs) and [commands.rs](../src/crates/modules/mgmt/deploy/src/commands.rs) | `deploy.ko` registers `setup`, `inventory` and `recipes`. It supplies settings and checks deployments. |
| `inventory` | [mgmt/inventory](../src/crates/modules/mgmt/inventory/src/lib.rs) | Host records, [TOML settings](../src/crates/modules/mgmt/inventory/src/config.rs), [SSH destinations](../src/crates/modules/mgmt/inventory/src/client.rs) and [command policy](../src/crates/modules/mgmt/inventory/src/policy.rs). |

The language library loads imports in [source.rs](../src/crates/common/text/nosh-lang/src/source.rs),
expands loops and calls into a plan in [plan.rs](../src/crates/common/text/nosh-lang/src/plan.rs),
and follows its forward jumps in [script.rs](../src/crates/common/text/nosh-lang/src/script.rs).
[values.rs](../src/crates/common/text/nosh-lang/src/values.rs) handles
captures and substitutions. [steps.rs](../src/crates/common/text/nosh-lang/src/steps.rs)
passes commands to the embedding application's `Io` implementation.
In nos, the [runtime](../src/crates/modules/tools/nosh-runtime/src/steps.rs)
uses the [task I/O interface](rust.md#command-tasks).

The existing `sshd.ko` supplies the [SSH command](../src/crates/modules/net/sshd/src/client.rs)
and its [protocol client](../src/crates/common/net/ssh/src/connection/client.rs).
Only the incoming SSH session has the forwarded agent. A peer receiving
a single shell command needs that command and SSH. It can run without
`nosh.ko` and `deploy.ko`.

For the path from a script to a command, start with the
[Rust dispatcher](../src/crates/base/kcore/src/cmd.rs) and
[stdio wrapper](../src/crates/base/kcore/src/task/stdio.rs).
They use the [task ABI](../src/crates/base/ffi/src/task.rs) and
[command ABI](../src/crates/base/ffi/src/cmd.rs). On the C++ side,
[cmd.cpp](../src/base/kernel/cmd.cpp) looks up the handler.
[task_stdio.h](../src/base/kernel/task_stdio.h) and
[task_stdio.cpp](../src/base/kernel/task_stdio.cpp) define and service
the task's input, output, error and synchronous request channels.

### Build and installation paths

The [workspace](../src/crates/Cargo.toml) builds `mod-nosh` and
`mod-deploy` as static libraries. The [Makefile](../Makefile) links
each into a loadable ELF module. The `nosh`, `setup`, `inventory`,
`recipes` and `ssh` commands are registered by modules. There are no
separate executable files for these commands.

| Stage | Files |
|---|---|
| Rust static archives | `src/crates/target/modules/<target>/release/libmod_nosh.a` and `libmod_deploy.a` in the same directory |
| x86-64 modules | `out/x86_64/modules/nosh.ko` and `out/x86_64/modules/deploy.ko` |
| arm64 modules | `out/aarch64/modules/nosh.ko` and `out/aarch64/modules/deploy.ko` |
| System image staging | `out/x86_64/image/lib/modules/` and `out/x86_64/image/lib/setup/` |
| On the coordinator | `/lib/modules/nosh.ko`, `/lib/modules/deploy.ko`, `/lib/modules/sshd.ko` and `/etc/setup/` for overrides and settings |

The Rust targets are `x86_64-unknown-none` and
`aarch64-unknown-none-softfloat`. The [installer](../scripts/nos-install)
and [VM disk builder](../scripts/vm-disk.sh) copy the
[recipes and examples](../build/image/setup) to `/lib/setup/`.
[The default boot file](../build/image/rc) loads both modules.
See [module versions](modules.md) for how a versioned installation
chooses the matching module files.

The deployment module also embeds copies of the recipes. This gives
`setup init` a source for missing files after an upgrade. Review existing
files and local overrides when upgrading.

### Dependencies and tests

The [language crate](../src/crates/common/text/nosh-lang/Cargo.toml)
uses only `core` and `alloc`. It defines `Environment` for data, file
requirements and command policy, and `Io` for execution, prompts,
output and diagnostics. A plan owns its environment. Both `nosh.ko`
and `deploy.ko` link `nosh-runtime`, which depends on `inventory` and
`kcore`. The [design notes](../plans/nosh.md) describe these boundaries.

Run `python3 tests/nosh-test.py` to exercise the language on the host
without a kernel build. The [tests](../tests/fuzz/nosh/language.rs)
supply their own data and commands. The collections in the
[deployment examples](#loops) come from the nos adapter.
The [SSH test](../tests/sshd-test.py) checks standalone loading,
the [deployment test](../tests/deploy-test.py) exercises two nodes,
and the [image test](../tests/image-test.py) checks the installed menu.
