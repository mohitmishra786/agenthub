# The workspace

`ah` without arguments opens a workspace in the current project. It runs up to three
agents side by side in one terminal. Every agent is the official command line of its
vendor, with the same accounts, sandbox and tools as under `ah claude`.

```sh
cd ~/src/project
ah                 # subscriptions
ah --auth api      # API keys for all agents of this workspace
```

Type `claude` and press Enter, then press `Ctrl+\`, `/`, and type `codex`. The second
agent opens next to the first one.

## Keys

All keys go to the agent in the selected pane, except `Ctrl+\`. After it, one more key
is a command:

| Key | Action |
| --- | --- |
| `/` | Type a command |
| Arrows | Go to the pane in this direction |
| `1` to `9`, `Tab` | Go to an agent by its number, or to the next one |
| `v`, `s` | Open a pane on the right or below |
| `z` | Show only this pane, or all again |
| `h` | Export a handoff: copy, save, summarize, send or preview |
| `r` | Continue in a new agent of the same kind |
| `x` | End this agent |
| `PgUp`, `PgDn` | Scroll |
| `?` | Help |
| `q` | End all agents and leave |
| `Ctrl+\` | Send `Ctrl+\` to the agent |

With the mouse, click a pane or a name in the status bar to select it, and scroll with
the wheel. Programs that use the mouse themselves, such as OpenCode, get its events in
the selected pane.

To select text with the mouse, bypass the workspace:

| Terminal | Selection |
| --- | --- |
| iTerm2 | Hold Option while dragging |
| Ghostty and most others | Hold Shift while dragging |
| Terminal | Turn off *View > Allow Mouse Reporting* (`Cmd+R`). Holding Fn while dragging may work too |

`mouse = false` in the configuration leaves the mouse to the terminal at all times.

## Commands

| Command | Action |
| --- | --- |
| `/claude`, `/codex`, `/opencode`, `/gemini`, `/antigravity` | Start an agent. `/gemini` starts Antigravity if only that is installed |
| `/NAME` | Start an agent from `[harnesses.NAME]` |
| `/split`, `/vsplit`, `/hsplit [AGENT]` | Open a pane where there is more room, on the right or below |
| `/zoom` | Show only this pane, or all again |
| `/handoff AGENT [GOAL]` | Let another agent continue this work |
| `/rotate` | Continue in a new agent of the same kind |
| `/hide` | Take the pane away and keep the agent |
| `/close` | End this agent. Asks first while it works |
| `/kill` | End this agent and all its processes without a question |
| `/telemetry`, `/auth`, `/skills` | Open the reports of `ah` |
| `/notices` | Show earlier messages of the workspace |
| `/help`, `/quit` | |

Options follow the name of the agent, as on the command line. Those of `ah` are
`--auth`, `--profile`, `--net`, `--add-dir`, `--allow-read`, `--clone` and
`--no-sandbox`. All others go to the agent.

```
/codex --profile work
/vsplit claude --model opus "Explain src/main.rs"
```

A new agent opens next to the others while every pane has at least 50 columns.
Otherwise it takes the place of the selected one, which keeps running and has a
number in the status bar.

## Status bar

```
 project  1 claude sub working 412 MB  2 codex api idle 160 MB     572 MB pressure normal
```

Each agent shows its account (`sub` for a subscription, `api` for a key), its state and
the memory of all its processes. In a narrow terminal, the bar leaves out the less
important parts. `!` means that an agent rang the bell while another one was selected.

With a subscription, the bar shows how much of the 5-hour limit is used (`5h 62%`), and
from 80% also the weekly limit and the context window. `limited` means that no requests
are left.

The state comes from the rhythm of the output and from the process. The workspace
reads the screen only to find a message about a limit. An agent that animates its start
screen therefore shows as working for a moment.

## Handing work over

`Ctrl+\` `h` opens the export bar for the selected agent:

```
 [c] copy  [f] save file  [s] summarize  [t] send to pane  [p] preview  [Esc] cancel
```

When an agent reaches its limit, a handoff is saved at once and a line says
`[codex rate-limited] Press Ctrl+\ h to export handoff`. No model is asked.
[Handing work over](HANDOFF.md) describes the page, its files and optional summaries.

`/handoff codex Finish the parser` sends the same page to another agent, with this goal.

- If Codex is not open, it starts with the instruction to read it.
- If it is open, the instruction appears in its input. Press Enter to send it.

`/rotate` does the same with a new agent of the same kind and ends the old one. The
workspace suggests it when an agent comes close to its soft memory limit or when macOS
reports memory pressure. It never ends an agent in use because of a warning. The hard
limit (`harness_mb`) and critical pressure still end agents, after saving a capsule.

When as many agents run as `max_agents` allows, the workspace asks which one to end or
to hand over.

## Leaving

Agents belong to the workspace. `/quit`, closing the terminal window and `SIGTERM` end
all of them with their processes. Use the resume option of an agent to continue a
conversation, such as `/claude --continue`.

The terminal gets its old mode back, also after a crash of `ah`. Only `kill -9` leaves
no time for that. Type `reset` then. The next `ah` cleans up the processes.

## Settings

```toml
[workspace]
prefix = 'ctrl+\'     # ctrl+ and a letter, or one of \ ] ^ _ space
mouse = true
scrollback = 500      # lines for each pane
auto_split = true     # false opens new agents in the selected pane
```

Without a terminal, `ah` reads prompts line by line from its input, as before. `ah shell`
starts this line shell on a terminal as well.
