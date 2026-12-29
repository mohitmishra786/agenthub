# Running agents with `ah`

`ah` is the same program as `hub` under a shorter name. Create it as a symbolic link:

```sh
ln -s hub ~/.local/bin/ah
```

`ah <agent> [ARGS]` starts the official command line of an agent in your terminal,
inside a sandbox, and passes its exit status on.

```sh
ah claude                            # interactive
ah codex exec "Explain src/main.rs"  # everything after the name goes to the agent
ah opencode --add-dir ../shared
ah gemini --net deny                 # Antigravity, if only `agy` is installed
ah antigravity
ah claude --capsule 4a80571c0811     # continue from a handoff capsule
ah                                   # workspace with several agents, see WORKSPACE.md
```

These options belong to `ah` before or after the name of the agent. Everything
after `--` goes to the agent unchanged.

| Option | Meaning |
| --- | --- |
| `--auth subscription\|api` | Account for this run. The default is the subscription |
| `--profile NAME` | API account from `[auth.profiles]` |
| `--max-budget-usd N` | Spend cap for one-shot runs of Claude Code. Refused elsewhere |
| `--add-dir DIR` | Another folder that the agent may change. Can be repeated |
| `--allow-read PATH` | Another file or folder that it may read. Can be repeated |
| `--net allow\|localhost\|deny` | Network. Open by default |
| `--no-sandbox` | Run without a sandbox |

## Accounts

`ah auth status` shows the login of each agent without printing keys or identities,
and warns about settings that would override the subscription, such as an
`apiKeyHelper` or a key in the project's `.env`.

With a subscription, `ah` removes every account variable from the environment of
the agent, including `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY` and
the variables for Bedrock and Vertex. The agent then uses its own login. Agenthub
never reads, copies or forwards these logins.

With `--auth api`, `ah` takes the key from the usual variable of the vendor. A
profile can name another variable or a Keychain item. The configuration holds the
name of the key and never the key.

```toml
[auth.default]
gemini = "work"                 # the default is "subscription"

[auth.profiles.work]
key_env = "WORK_GEMINI_KEY"     # or: keychain = "service name of the item"

[auth.profiles.proxy]
harness = "claude"
key_env = "PROXY_KEY"
base_url = "https://llm.example.org"
model = "model-name"
max_budget_usd = 2.0            # one-shot runs only

[harnesses.my-agent]            # started with `ah my-agent`
command = ["/opt/my-agent/bin/agent", "--chat"]
auth = "work"                   # or "subscription"
```

`inject_as` in a profile sets the variable that the agent reads the key from.

## Sandbox

An agent can change its project, its own folders, such as `~/.claude`, and the
folders from `--add-dir`. The project is the repository around the current folder.
It can read the system and its own installation. The rest of the home directory is
closed, including `~/.ssh`, browser profiles and the store of agenthub. When an
agent fails after the sandbox denied a path, `ah` prints the path and the option
that allows it.

`ah` refuses to start in the home directory itself. Tool folders such as `~/.cargo`
and `~/.rustup` are closed too. Open what your projects need for good:

```toml
[presets.claude]
read = ["~/.cargo", "~/.rustup"]
write = ["~/.cargo/registry"]
# deny = ["~/project/secrets"]
# network = "localhost"
# keychain = "write"
```

Claude Code keeps its login in the macOS Keychain. With a subscription, its
sandbox may read the login keychain file, and the other agents and all API runs
may not. Read access is enough to use the login and not enough to store a renewed
one. `ah` warns when the login is old. Then run `claude` once without `ah`, or set
`keychain = "write"`.

macOS does not allow a sandbox inside a sandbox, so `ah` cannot run inside an agent
that has a sandbox of its own, and the agents' own sandboxes are off under `ah`.

## Skills

Agents read Agent Skills and cannot change them, because a changed skill would act
in every later session. This covers `~/.agents/skills` and `~/.agent/skills` for all
agents, the same folders in the project, and the folders of each harness:

| Agent | Own folders |
| --- | --- |
| `claude` | `~/.claude/skills`, `.claude/skills` |
| `codex` | `~/.codex/skills`, `.codex/skills` |
| `opencode` | `skill` and `skills` in `~/.config/opencode` and `.opencode`, and the folders of `claude` |
| `gemini`, `antigravity` | `skills`, `config/skills`, `antigravity/skills` and `antigravity-cli/skills` in `~/.gemini`, and `.gemini/skills` |

A link to a skill opens that skill and nothing next to it. A link stays closed when
it leads to your home directory, to credentials or to something that is not a skill,
and when it belongs to the project and leads out of it. `ah skills list` shows every
skill, its agents and the reason for each closed link.

```toml
[skills]
enabled = true                  # false hides shared and linked skills
read = ["~/team/skills"]        # more folders for all agents
```

Skills are also protected in the project, so an agent cannot switch to a branch with
other skills in `.claude/skills`. It also cannot create `.agents` or the folder of
another agent in a project without one, or move these folders, because skills could
come along. `ah` creates the agent's own folder, such as `.claude`, and removes it at
the end if it is still empty. To install or edit skills, or to let Codex update
the ones that it brings along, start the agent without `ah` or with `--no-sandbox`.

## MCP servers

Remote servers work while the network is open. Local servers run inside the sandbox
of their agent, so their own folders are closed. `ah` says so when an agent starts,
and `ah doctor` lists all servers by name. A server that asks for a login, or reports
`Operation not permitted`, usually needs its folder:

```sh
ah claude --allow-read ~/.railway
```

```toml
harness_read = ["~/.railway"]   # for good and for all agents
```

## Memory, search and tools inside an agent

The store is closed to agents. `hub mcp` and `hub hook` inside an agent talk to the
`ah` process that started it, over a private socket with a random token. That
process answers for them and applies the network setting of the agent to the web
tools. A delegated agent cannot delegate again (`max_delegate_depth = 1`).

Up to three agents run at once (`max_agents`) with 3 GB each (`harness_mb`). `ah`
warns when macOS reports memory pressure.

## Telemetry

`ah telemetry [--days N] [--harness NAME] [--auth subscription|api] [--json]`
summarizes tool calls and their success and time, tokens and cache hits per model,
peak memory, hook times and delegations. Everything comes from local logs and the
local receiver. Nothing leaves the machine.

`ah trace rebuild` reads the logs of the sessions in the archive again and fills
the index behind `trace_for_files`, including files that shell commands changed.
`--days N` adds other sessions of the last N days. Archived records stay as they are.

The logs already give tokens, tools and edits. OTLP adds the exact time of each
tool call and the account of each session. `hub init` prints the settings for all
agents. Tokens that arrive both ways count once.

## Capsules

`ah capsule list` shows all handoff capsules. `ah capsule delete ID` deletes one and
accepts the first six or more characters of the ID.
