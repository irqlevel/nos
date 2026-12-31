# The nos panel

The management panel of a nos host -- or of several: a Next.js application
that runs in a VM of its own on the host (the appliance), and manages the
host through its API (docs/api.md) as any client does, TLS 1.3 with its own
key, the host's key pinned. Everything a browser touches -- the login, the
sessions, the pages -- is here, in Linux; nos keeps its API alone.

- `src/lib/nosapi.ts` -- a host's API: the pinned TLS connection (the
  host's key checked before a byte of HTTP is sent), HTTP/1.1 kept alive, a
  few connections a host, and the stream (a WebSocket) on one of its own.
- `src/lib/hub.ts` -- one stream a host, kept open: its metrics, log and
  jobs handed to every page watching (server-sent events), and the numbers
  kept as history in SQLite -- an hour a second at a time, thirty days a
  minute at a time.
- `src/lib/auth.ts` -- `root` and the password nos-install made (scrypt),
  sessions in a `__Host-` cookie (Secure, HttpOnly, SameSite=Strict), a
  change asked from the panel's own origin alone, logins counted per address.
- `src/lib/hosts.ts` -- the hosts, and the seed: what `api panel create`
  hands the appliance (the host's API and key, the panel's identity there,
  root's password's hash), read once on the first start.
- `src/proxy.ts` -- a Content Security Policy with a nonce of its own on
  every page, nothing framed; a page with no session sent to the login.
- Pages: the dashboard; every provider's page made of its descriptor alone
  (`ProviderView`: its resources as tables, their rows' actions, every
  other method a form; an enum's value with the dot of its tone where the
  descriptor gives its values `tones` -- docs/mgmt.md) -- a provider the panel has never heard of gets its
  pages the same way -- the cluster's and NBS's among them, from making
  each on a host of none to its hosts and devices; the VMs' own (a list, a
  create from a Linux or prepared Windows image by its URL, a local qcow2 or
  raw file directly under `/images` on the host, or an image of NBS's, onto a
  file, a device or a volume of NBS's -- the local source left in place --
  Windows selecting CloudHv with Hyper-V and no cloud-init seed -- a VM's overview -- a snapshot of its volume taken there
  and its snapshots listed, each a click from a VM of it -- its console in
  xterm.js, its vm.toml, its disks -- each one's IOPS and bandwidth, read and
  written, charted as the vm provider's `disk_io` is asked every two seconds,
  a volume of NBS's as any disk, its edge coloured by the worst of its I/O
  -- red while it fails, yellow while its requests wait past 50 ms on the
  average -- what NBS says of the volume's replicas, and NBS having no
  leader -- and forwards); NBS's page has what to look at first, its
  alerts, each in its tone; the images (NBS's images and
  snapshots, a new image of a URL); the jobs; the hosts; the settings.
  English and Russian.

## On the mock

`mock/server.mjs` is the host API as the panel sees it, with the providers'
own descriptors read from the tree and numbers that move, and what api.ko
lets in at once with no api.toml -- two connections in their handshake, eight
of one key, twelve in all -- one past them reset as nos resets it; and how many streams each
VM's console has open (`api.status`'s `consoles`, the mock's own: one,
however many tabs show it).

Use Node 24.22.1 to match the appliance and avoid older runtimes' experimental
SQLite warning. For a production build run `npm ci`, `npm run build` and
`npm start -- -p 3100` inside `panel/`.

```
cd panel && npm install
node mock/server.mjs --port 39299 --state /tmp/nos-mock &
node mock/seed.mjs /tmp/nos-mock 39299 'a password' > /tmp/nos-seed.json
PANEL_SEED=/tmp/nos-seed.json PANEL_DATA=/tmp/nos-panel npx next dev -p 3100
```

and log in at http://localhost:3100 as `root`. `nosctl` works against the
mock too: its keys are in the state folder, and it prints the host key.

A second host, for the Hosts page: another state folder is another host,
`--name` names it, and `--trust` lets the panel's key in -- the first
mock's admin's, which the seed made of it -- as `api client add` would on a
second nos:

```
node mock/server.mjs --port 39300 --state /tmp/nos-mock-b --name nos-b --trust /tmp/nos-mock/admin.crt &
```

then add it on the Hosts page by `127.0.0.1:39300` and the key it prints.
With `--fresh` a mock is a host of no cluster yet -- the registry's or
NBS's -- for the panel to make one of; without it, it is a member of a
cluster of three and of an NBS cluster of them.

## Cluster operations

For a new three-host registry the setup wizard can also bootstrap
`control` before adding NBS devices. This is opt-in. It checks all three
empty slots, the snapshot budget, registry keys and voting membership.
Keep the first host fixed. After an interrupted initialization inspect
`nosctl db status control`, then resume with `nosctl db create control
--nodes a,b,c` using the original order. Controller activation is a
separate action.

The **Hosts** overview combines enrolled machines from one confirmed
registry. It shows VM inventory, compute totals, reservations, volume
counts per NBS member and control database status. A missing host makes
the totals partial. Each volume count describes the entire NBS group
seen by that host. Switching on the controller persists the selected
control UUID on that host and starts applying managed power decisions.

Choose **spread** or **pack** in the VM form to rank hosts through
the native scheduler. This requires the control database and controller
module. Automatic placement supports URLs and shared NBS images.
Only the chosen host receives the URL and password. A failed submission
leaves the selected host in the journal for verification. Check Jobs
before retrying a create whose outcome is unknown.

The Jobs page also lists operations from a [control database](../docs/nosctl.md#rdb-deployment).
The panel tries the selected host, known routes, then enrolled endpoints
in batches of four to find a confirmed control member. The server pins
the registry and database IDs in its local settings. A VM job records its
owner and boot, then its handle, and can be verified again from Jobs or
with `nosctl operation resume ID`. An optional `nosctl controller run`
worker can record results after the browser closes. The page polls for
changes every three seconds, refreshing after a change or an expired
watch cursor. The journal excludes the job body,
client credentials, download URLs and logs. Standalone hosts continue
to use the ordinary host jobs API. The panel retains its access credentials,
login state, enrolled endpoints and metric history locally.

The VM page shows the current owner and desired power of a
[managed VM](../docs/nosctl.md#managed-vms). A power request checks the
folder UUID, control UUID and the last observed decision revision.
The page displays actual power separately until the controller converges.
Use `nosctl` for adoption, release and fencing configuration.

## More hosts

The panel manages every host added on its Hosts page by its API's address
and key, each its own dashboard, pages and history; the panel is one client
of all of them, by the key its seed gave it. **Connect a host with one
command** makes a one-time token and the `api enroll` command to run on the
new host. It lets the panel's key in, restricts the API's allowlist to the
panel host's address, and calls the panel back over pinned TLS; the host then
appears in the list, and the token cannot be used again. **Set up cluster and
NBS** initializes the registry and NBS on selected hosts, joins the others
and adds the devices chosen from each host's own list, with an explicit wipe
confirmation where a device holds data.

The manual alternative on a host to add:

```
api client add panel-3fe5cf7a admin 3fe5cf7a...   # what the Hosts page prints: the panel's key
edit /etc/api/api.toml                            # listen = ["hv0", "eth0"], allow_eth0 = [<the panel's host's address>]
api stop; api start
api status                                        # the host's key, which the panel pins
```

The panel's VM reaches another host from its own host's address, through
hv's NAT -- the address to let in on eth0. `panel` is that host's own
panel's name, where it has one; the panel's is `panel-` and its key's first
digits.

## Tests

`npx playwright test` builds nothing itself: `npm run build` first. It
starts the mock and the panel (`playwright.config.ts`) and drives a browser
through the login, the dashboard, the providers' pages in both languages, a
VM made, cloned and deleted as jobs -- its name typed again before it goes,
a job's log said once and nothing asked of it once it is done -- a
protected one's delete refused, a console typed at, a second host
added and reached by the panel's key while one showing another key is not,
added again once taken away -- its connections of then closed with it -- an
enrollment token used once, three fresh hosts taken through the cluster/NBS
setup wizard, devices offered by what may use them and wiped only when
confirmed, and a cluster and an NBS cluster made there, a device given to its chunk
server and drained; NBS's members removed, added and replaced as jobs; VMs
made of an image of NBS's and poured onto a volume of it; a local image
selected from `/images` and made a VM without a download; an image of a URL,
a VM of it, its snapshot from its page and a VM of that, a VM of a file's
refused -- said, though its name is no field of the form; a VM's disks'
IOPS and bandwidth charted as it runs, a volume of NBS's among them, and one
that is off saying so;
the theme and the language -- the charts drawn in the theme the page is in,
switched on an open page too, and a table's values each on one line in a
narrow window -- and that through all of it, and a dozen requests at once,
the panel never went past what a host lets in at once (the mock's `busy`). `npm run typecheck` is the
translations' gate: the Russian dictionary is the English one's shape.
CI runs all of it (`.github/workflows/panel.yml`).
