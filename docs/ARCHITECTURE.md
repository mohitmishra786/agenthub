# Architecture of agenthub

`agenthub` runs the official command lines of Claude Code, Codex, OpenCode and
Antigravity side by side on one Mac. It puts each of them in a sandbox with a memory
limit, keeps one private memory of all their sessions, and can hand the work of one
agent to another at any moment, including after a usage limit. It contains no model
client. All model calls are made by the vendors' own programs.

Contents: [60 seconds](#in-60-seconds) |
[High-level design](#high-level-design) |
[Starting an agent](#starting-an-agent) |
[Handoff engine](#handoff-engine) |
[Storage and telemetry](#storage-and-telemetry) |
[Web engine](#web-engine) |
[Terminal workspace](#terminal-workspace) |
[Threat model](#threat-model) |
[Failures and recovery](#failures-and-recovery) |
[Budgets](#budgets) |
[Decisions](#decisions)

## In 60 seconds

![agenthub in eight numbered steps, from typing ah to the next agent](diagrams/02-high-level-overview.png)

Think of a workshop with a small desk and four contractors who do not talk to each
other. `agenthub` is the foreman.

- It gives each contractor a room with a lock. An agent can change your project and
  its own files. Your SSH keys and other private folders stay closed.
- It watches the desk. An agent that uses too much memory is stopped before the Mac
  slows down, and its work is noted first.
- It keeps the notebook. Everything an agent was asked, ran and changed goes into one
  local database, after passwords and keys are blacked out.
- It writes the shift report. When one contractor has to leave, the next one gets a
  page with the goal, the changes, what already failed and what to check.

The shift report is written by a program and not by a model. So it costs nothing, takes
milliseconds and works when the account of the first agent is used up.

## High-level design

![All parts of agenthub and memcage and the data that flows between them](diagrams/01-master-system-architecture.png)

| Part | Runs as | Job |
| --- | --- | --- |
| `ah` | One process per terminal | Starts agents, draws panes, answers their tools, checks their network, watches limits |
| Agent | The vendor's program in a memcage lease | Does the work, with its own login |
| `hub daemon` | One background process | Reads the logs of all agents into the store |
| `hub hook`, `hub mcp` | Short or idle children of an agent | Pass events and tool calls to `ah` |
| Store | Files in `~/.local/share/agenthub` | Remembers |
| [memcage](https://github.com/mohitmishra786/memcage/tree/v0.1.1) | A library inside `ah` | Sandbox policies, leases, memory watchdog, caches, guests |

Four rules hold everywhere:

1. **The dependency runs one way.** `agenthub` uses `memcage` 0.1.1. `memcage` knows
   nothing about agents or models.
2. **Text is redacted before it is stored and again before it leaves.** `hub-redact`
   sits in front of the store, the clipboard, handoff files, digests and web results.
3. **Logins belong to the vendors.** `agenthub` never reads, copies or forwards a
   subscription token.
4. **An agent never opens the store.** It asks the `ah` process that started it,
   through a private socket.

The 13 libraries and one program are listed in the
[workspace map](../README.md#workspace-map).

## Starting an agent

![Six steps from the command line to a pane, with the account, file and network rules](diagrams/03-lld-workspace-auth-sandbox.png)

### Account

`hub-schema::auth` picks the account. A subscription is the default: `ah` removes every
account variable of all vendors from the environment, and the program uses its own login.
An API profile names a variable or a Keychain item, and only this one process gets the
key. The configuration holds names of keys and rejects keys.

### Lease

`hub-capsule` turns each start into a memcage lease with an ID, a budget
(`harness_mb`, 3 GB) and one of `max_agents` slots. `ah` starts a second copy of itself,
which waits until the lease is stored, enters Seatbelt and then becomes the agent. The
policy travels through a pipe and does not show up in process listings.

The watchdog measures the footprint of the process group every 250 ms:

| Event | Agent in use | Agent waiting in the line shell |
| --- | --- | --- |
| Memory pressure "warning" | Continues | Ends with a capsule |
| 80% of the hard limit | Ends with a capsule after the turn. Raw terminals and one-shot runs continue | Ends with a capsule |
| No activity for `harness_idle` | Ends with a capsule. Raw terminals and one-shot runs continue | Ends with a capsule |
| Hard limit, or pressure "critical" | Ends with a capsule | Ends with a capsule |

### Files

The policy starts from "nothing". `hub-capsule/src/preset.rs` adds the project, the
agent's own folders, its installation and what the options name. memcage adds the shared
`/private/tmp`. Skills are readable and
never writable, because a changed skill would act in every later session.
`ah sandbox status` prints the result for the current folder.

macOS does not nest sandboxes, so the agents' own sandboxes are off under `ah`.
`--clone` works on a copy-on-write copy of the project. `--sandbox IMAGE` runs the agent
in a Linux guest through `msb`.

### Network

`--net` or `harness_network` selects one of four modes:

| Mode | Direct connections | Names | Web tools of agenthub |
| --- | --- | --- | --- |
| `allow` (default) | All | All | All |
| `localhost` | This Mac | None | Browser tools on local pages |
| `deny` | None | None | None |
| `allowlist` | One port, the proxy | None | `web_fetch` for listed hosts |

In `allowlist` mode, `hub-capsule/src/egress.rs` runs a proxy inside the `ah` process:

1. The policy denies all network access and then opens the port of the proxy, listed
   ports of `localhost` and the certificate service of macOS. A program that ignores
   `HTTPS_PROXY` cannot connect, and it cannot look up a name either.
2. The proxy accepts `CONNECT` and plain `http://` requests with the random token of this
   agent. Another sandboxed agent may be able to reach the port and does not know the token.
3. The host and port have to match the list. An entry is an exact name, `*.example.org`
   or a name with a port. Without a port, 80 and 443 are open.
4. Only then does the proxy look up the name. If any address is private, loopback,
   link-local or multicast, it refuses. It dials the addresses it checked, so a second
   DNS answer cannot change the destination.
5. TLS stays between the agent and the server. The proxy sees host names and no content.

The list has the hosts that each harness needs, plus GitHub, crates.io, npm and PyPI.
`allow_hosts` adds more, and `"!github.com"` in it closes one. The proxy is a set of tasks owned by the lease and ends with it.
Refused names go to `logs/egress.jsonl` after redaction.

Two agents need more. Antigravity listens on a free local port. OpenCode also connects to
its own server on a changing port, so in this mode it can reach every server on this Mac.

### Relay

MCP servers and hooks inside an agent reach `ah` through a Unix socket below
`/private/tmp`, protected by a random token in `AGENTHUB_RELAY`. `ah` answers with the
network mode, account and delegation depth of that agent, so its tools cannot do more
than the agent itself.

## Handoff engine

![Layer 1 compiles a packet without a model, Layer 2 senses limits and adds a summary](diagrams/04-lld-hybrid-handoff-engine.png)

[HANDOFF.md](HANDOFF.md) describes the use. This section describes the machinery.

### Layer 1: the compiler

`hub-handoff` builds a Markdown packet from four sources:

- **Signals.** While ingest reads a record, `hub-adapters::signals` keeps what a handoff
  needs: prompts, final replies, commands with exit codes, errors and limits. Reading a
  session is then an index lookup and not a second pass over its log.
- **Edges.** Which turn changed which lines of which file.
- **Git.** `status`, `diff` and `log` run in parallel with a shared deadline of 35 ms and
  without taking locks. If one is late, the packet names the command to run.
- **The last summary** of Layer 2, if there is one.

The compiler ranks files by recent edits, and separates failures into three groups. A
command that never succeeded later is a dead end and is shown with its error. One that
was fixed later becomes a single line. A search without a match is dropped. Sections
follow in the order of how rarely they change, so a prompt cache can keep the start of
the packet. The text is cut to `handoff.tokens` (1,800) and redacted once more.

If the daemon has not seen the end of a log yet, the compiler reads the missing tail
first. A session without an index takes longer once, and is indexed after that.

### Delivery

| Way | Guarantee |
| --- | --- |
| `--copy` | Goes to `pbcopy` through a pipe, never through arguments |
| `--file` | New file with mode 0600, never overwritten. A lock protects `INDEX.md` |
| `--stdout` | Only the packet |
| `--to AGENT` | Starts the agent with the instruction to read the packet |
| `capsule_read` | The same packet for an agent that asks by itself |

Two handoffs in the same second get different file names, because a file is created only
if it does not exist.

### Layer 2: sensing and summaries

`hub-acp/src/sense.rs` watches each interactive agent:

| Source | Signal |
| --- | --- |
| Status line of Claude Code, passed by `ah` for this run only | 5-hour and weekly limit, context window |
| Log of Codex | 5-hour and weekly limit, context window |
| `agy usage --json`, every 5 minutes while a pane is open | 5-hour and weekly limit |
| Error records in any log | Limit reached |
| Screen of a pane | Limit messages, if the log does not say it |

When a limit is reached, the packet is saved at once as a shadow copy without a model,
and the workspace shows `Press Ctrl+\ h to export handoff`.

Summaries are off by default. With `handoff.checkpoints = true`, `ah` asks a small model
at 20, 40, 60, 80 and 90% of the 5-hour limit, at 80% of the context window and under
memory pressure. It does so only after 5 new turns or 3 changed files, and one at a time.
The model reads a digest of 15,000 to 25,000 tokens. The digest keeps the first request,
the latest turns, open errors and final replies, and says how much was shortened.

The same vendor's command line writes the summary, in an empty folder in the sandbox, with
512 MB and 25 seconds. After a limit, no model is asked. Any failure, also an answer
without the headings that the digest asks for, leaves the last summary in place. A later packet merges that summary with everything that happened since,
again without a model.

## Storage and telemetry

![Ingest pipeline, tables and files of the store, and the tiers of the web engine](diagrams/05-lld-storage-telemetry-moli.png)

```text
~/.local/share/agenthub/   0700, files 0600
  config.toml              settings
  state.db                 SQLite in WAL mode with FTS5
  blobs/                   redacted records as Zstd files, named by BLAKE3
  handoffs/PROJECT-ID/     packets, INDEX.md and optionally CHRONICLE.md
  toc/                     the short context that SessionStart prints
  logs/egress.jsonl        hosts that the allowlist refused
~/.local/state/memcage/    leases.db and private scratch folders
~/.cache/memcage/          shared build caches and browsers
```

- **Ingest.** The daemon follows the JSONL files of Claude Code, Codex and Antigravity by
  offset, and reads a private snapshot of the SQLite database of OpenCode. It also accepts
  OTLP on `127.0.0.1:4318`. When a harness reports usage in both, the log counts.
- **Records above 4 MiB** are copied as a stream. Long strings are redacted, then
  shortened, so that half a secret cannot pass as ordinary text.
- **Search.** FTS5 indexes at most 2 KB per record: paths, identifiers and errors first.
  The full text stays in the blob.
- **Packing.** A new blob is a file, so ingest never waits for compression. When idle, the
  daemon joins small blobs into 256 KiB groups in `state.db`, decompresses each group,
  checks every hash, commits, and only then removes the files.
- **Writers.** Every writing transaction takes the lock at its start and holds it for
  about 100 ms at most. Others try again every 4 ms for up to 15 seconds.
- **Schema.** The store has version 9. The tables of the handoff engine exist next to it
  without a new version, so version 0.4.0 can still open the store and ignores them. What
  it writes meanwhile is indexed later.
- **Telemetry stays local.** `ah telemetry` reads tokens, tools, memory and accounts from
  the store. Nothing is sent anywhere.

The session context comes from `toc/`: `hub hook SessionStart` reads one small file of the
current project and opens no database.

## Web engine

`hub-web` tries the cheapest tier first and moves on only if the page needs it: search
APIs, a Rust HTTP client that extracts readable text, Moli without painting, Moli with
layout, and headless Chrome. The browsers run in leases with their own sandbox, and end
after 90 and 60 seconds without use. [WEB.md](WEB.md) has the details.

`allowlist` mode stops at the second tier for remote pages. A browser page can open
connections, such as WebRTC, that the address check does not see.

## Terminal workspace

`ah` without arguments runs `hub-tui`. Each pane is an ordinary lease on a terminal of its
own.

- One thread per pane feeds the output of the agent into `alacritty_terminal`. If this
  engine panics, only that pane gets a new screen.
- Keys reach the agent as the bytes that the terminal sent. Only the prefix key, the
  mouse, pasted text and answers to our own questions are taken out.
- Output within 8 ms becomes one frame that contains the changed cells.
- The first frame does not wait for the store or for recovery after a crash.
- Work that may block, such as a handoff, runs outside the drawing loop.

[WORKSPACE.md](WORKSPACE.md) lists keys and commands.

## Threat model

The agent is trusted to be useful and not trusted to be careful. It may follow
instructions hidden in a web page or a dependency, and so may the programs it starts.

| Threat | Protection | What remains |
| --- | --- | --- |
| Reading credentials in the home folder | Closed by default. No setting opens `~/.ssh`, `~/.aws`, `~/.gnupg` or Keychains | Claude Code may read the login Keychain file, because its own login is there |
| Sending the project to a stranger | `--net allowlist` | **Allowed hosts accept uploads.** An agent can push to any repository on `github.com` that its token or a planted token can write to, publish a gist or a package, or send text to its own provider. `allow_hosts = ["!github.com"]` closes GitHub |
| Reaching a host behind an allowed one | Exact names, checked addresses | A content network can serve several customers from one address and route by the name inside TLS, which the proxy does not read |
| Leaking through DNS | No name lookups in the sandbox | None known |
| Leaking through a system service | `allowlist` opens no service that downloads for others | `trustd` checks certificates and may fetch issuer certificates from an address named in one |
| Reaching local services | Closed in `allowlist` and `deny`, except listed ports | OpenCode can reach servers on this Mac |
| Secrets in the archive or a handoff | Redaction by patterns and entropy, before storage and before each delivery | Heuristic. Read a packet before you share it |
| Changing what later sessions do | Skills, the store and the settings of `ah` are not writable | An agent can write its own settings folder, as it does without `ah` |
| Files of other programs in `/private/tmp` | Sockets and private folders of `ah` there are closed | The rest of this folder is open to every agent |
| Using another account | All account variables removed, one key for one process | None known |
| Instructions in archived text | The packet says that quoted output is data | A model may follow them anyway |

Out of scope: an attacker who already runs code as you outside the sandbox, flaws in
macOS Seatbelt, and what a vendor does with the prompts it receives.

## Failures and recovery

| Failure | What happens by itself | What you can do |
| --- | --- | --- |
| Usage limit in the middle of work | Shadow packet, banner, no model call | `Ctrl+\` `h`, or `ah handoff --to codex` |
| Agent killed for memory | Capsule with goal and diff, reason on the screen | `ah handoff --last claude --to claude` |
| `ah` or the Mac crashes | The next start ends orphans and removes scratch folders | `ah gc --dry-run` shows what is left |
| Terminal looks broken after `kill -9` | Nothing | `reset` |
| Daemon stopped | Logs wait. A handoff reads the missing tail itself | `hub daemon`, or load the LaunchAgent |
| Git slow or locked | The packet comes on time and names the command | Run that command |
| Summary times out or fails | The last one stays. The packet covers the rest | `ah handoff --summarize` later |
| Host refused | 403 with the reason. `ah` names the host at the end | `ah sandbox allow --host example.org` |
| Path refused | The error names the path and the option | `ah sandbox allow PATH` |
| `config.toml` invalid | Start refused, the unknown field is named | Fix it, or restore your copy |
| Store damaged | Commands name the problem, `hub doctor` checks it | Restore the backup, then `ah trace rebuild` |
| Downgrade to 0.4.0 | It opens the same store | First remove `[handoff]` and `allow_hosts` from `config.toml`, which it does not know |

## Budgets

Measured on an Apple Silicon MacBook with 16 GB and macOS 26 during normal use of the
machine, with the release build of 0.5.0. Handoffs use a copy of a real archive. Times of
commands include the start of the process.

| Measurement | Limit | Measured |
| --- | --- | --- |
| Size of the program | 30 MB | 29.5 MB |
| First frame of `ah` | 10 ms median, 25 ms at most | 9.5 ms median, 19 ms at most |
| Key to its echo on the screen | 2 ms | 0.6 ms median, 0.8 ms p95 |
| Switch between panes | 5 ms | 0.6 ms median, 0.8 ms p95 |
| Memory of `ah` with two panes | 15 MB | 10 MB |
| `hub hook SessionStart` | 5 ms p95 | 2.9 ms median, 4.7 ms p95 |
| `ah handoff --stdout`, 37 sessions | 50 ms p95 | 19 ms median, 45 ms p95 |
| Merge of a summary and later work | 50 ms p95 | 32 ms median, 40 ms p95 |
| Model tokens for both | 0 | 0 |
| Digest of a session with 148,000 tokens | 15,000 to 25,000 tokens | 20,300 tokens |
| Planted secrets that came out anywhere | 0 | 0 of 6,000 |

`benches/README.md` describes the browser benchmarks.

## Decisions

Each entry has the choice, the reason and its price.

**ADR 1. The packet is compiled and not written by a model.** A handoff is needed most
when no model can be asked. A program gives the same result each time and cannot invent a
passing test. Price: it reports what happened and explains little. Layer 2 exists for that.

**ADR 2. Signals are extracted during ingest.** Reading the log of a session that is
not indexed takes about 0.3 seconds, and an indexed one fits into 50 ms. Price: more rows
in the store, and one slower handoff for a session that was never indexed.

**ADR 3. No schema version for the new tables.** Version 0.4.0 refuses a store with a
higher version. Additive tables keep the way back open. Price: a small state table that
records what the older version wrote meanwhile.

**ADR 4. Summaries go through the vendor's own command line.** `agenthub` needs no HTTP
client for models, no keys and no copied logins, and the text stays with the vendor that
has it already. Price: a process start of some seconds, and four sets of options to follow.

**ADR 5. Summaries are off by default.** They use the quota of the user. Price: fewer
people will find them.

**ADR 6. The allowlist is a proxy and not a list of addresses.** Seatbelt can name ports
and cannot name hosts. Addresses of large services change all the time. Price: programs
that ignore proxy variables, such as `ssh`, do not work in this mode.

**ADR 7. The proxy does not open TLS.** Inspection would need our certificate in every
program and would show all prompts to `ah`. Price: the proxy cannot see what is uploaded
to an allowed host.

**ADR 8. The proxy lives in the `ah` process.** It ends with the agent and cannot be left
behind. Price: one proxy per agent instead of a shared one.

**ADR 9. The status line of Claude Code is set per run.** `ah` passes it on the command
line and keeps an existing one working. Price: sessions started without `ah` show no
limits.

**ADR 10. One sandbox, and it is ours.** macOS does not nest sandboxes, so `ah` switches
off those of the agents and enforces its own. Price: one policy has to fit four
programs, and it is kept in one file for that reason.
