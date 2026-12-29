# Handing work over

`ah handoff` compiles what the next agent needs to know into one Markdown page. It needs no
model, no login and no running agent, so it also works for a session that is closed or has
reached its usage limit.

```sh
ah handoff --copy                    # latest session of this project, to the clipboard
ah handoff --last codex --stdout     # latest session of Codex, printed
ah handoff --to claude               # start Claude Code with it
ah handoff --list                    # latest sessions with their IDs
ah handoff --session 0199f3 --file   # one session, saved to a file
ah handoff "Finish the parser"       # say what to do next
```

| Option | Meaning |
| --- | --- |
| `GOAL` | What to do next. Without it, the requests in the session say so |
| `--last AGENT` | Latest session of `claude`, `codex`, `opencode` or `gemini` in this project |
| `--session ID` | A session by its ID or the start of it |
| `--copy` | Put the page on the clipboard |
| `--file` | Save it to a new file and print the path. This is the default |
| `--stdout` | Print it |
| `--to AGENT` | Start an agent that continues from it |
| `--summarize` | Ask the small model of the same vendor for a summary first |
| `--list` | Show the latest sessions |

## In the workspace

Press `Ctrl+\` and `h`. The bar at the bottom offers:

| Key | Action |
| --- | --- |
| `c` | Copy |
| `f` | Save to a file |
| `s` | Summarize first |
| `t` | Send to another pane or a new agent |
| `p` | Preview |
| `Esc` | Cancel |

`/handoff codex Finish the parser` goes straight to another agent. When an agent reaches
its limit, a packet is saved at once and the workspace shows the key to press.

## What is in the page

| Section | Source |
| --- | --- |
| Goal | First and latest requests in the session, or your `GOAL` |
| Summary, since the summary | The last summary of a model, if there is one, and what happened after it |
| What the agent reported | Its final replies |
| Files it changed | Edits by turn, the most recent work first |
| Did not work | Commands that never succeeded later, with the error. Fixed ones take one line |
| Repository now | Branch, commit, uncommitted changes and a part of the diff |
| Verify | Test, build and lint commands of the session and their last result |
| Evidence | IDs for `ah read-blob` and the tool `read_blob` |

The page has up to 1,800 tokens. If the diff does not fit, the whole diff is saved next to
the file. Secrets are masked by patterns, which can miss one. Read the page before you
give it to somebody else.

If Git takes longer than 35 ms, the page comes without that part and names the command to
run.

## Files

```text
~/.local/share/agenthub/handoffs/PROJECT-ID/
  20261230-142501_0199f3aa.md
  20261230-142501_0199f3aa.diff      only if the page has a part of it
  INDEX.md                           one line per packet
  CHRONICLE.md                       request and decisions of each packet, if you turn it on
```

Files are private (0600), and `ah` never overwrites or deletes one.

## Usage limits

The status bar of the workspace shows how much of the 5-hour limit is used, and the weekly
limit and the context window from 80%. The numbers come from the status
line of Claude Code, the log of Codex and `agy usage`. OpenCode reports none. An existing
status line of Claude Code keeps working, and `~/.claude/settings.json` is not changed.

## Summaries by a small model

A summary explains reasons that a log does not show. It is off by default, because it uses
your quota. `--summarize` asks for one now. To let `ah` do it before a limit is reached:

```toml
[handoff]
checkpoints = true
```

| Agent | Model |
| --- | --- |
| Claude Code | `claude-haiku-5-5` |
| Codex | `gpt-6-luna` |
| OpenCode | `opencode/deepseek-v4.1-flash-free` |
| Antigravity | `gemini-helium-low` |

`ah` starts the official program of the vendor that has the session, in an empty folder in
the sandbox. It gets a digest of about 20,000 tokens. An answer without the headings that
the digest asks for, such as a refusal or a question, is not used. One summary runs at a time, only
after 5 new turns or 3 changed files, and not after a limit. If it fails or takes more than
25 seconds, nothing changes, and the page is complete without it.

All settings with their defaults:

```toml
[handoff]
tokens = 1800                      # size of the page
git_ms = 35                        # longest wait for Git
chronicle = []                     # projects with a CHRONICLE.md, by folder
checkpoints = false
steps = [20, 40, 60, 80, 90]       # percent of the 5-hour limit
context_step = 80                  # percent of the context window
min_turns = 5
min_files = 3
digest_tokens = 20000
digest_max_tokens = 25000
timeout_secs = 25
memory_mb = 512

[handoff.summarizer.codex]         # another model or program for one agent
model = "gpt-6-luna"
# command = ["my-summarizer"]      # reads the digest from its input, prints "## State" and more
# profile = "work"                 # API account from [auth.profiles]
```

With `command` or another vendor's model, the digest leaves the vendor that has the
session. That is your decision, and `ah` never does it by itself.

Version 0.4.0 does not know `[handoff]` and refuses to start with it. Remove the section
before you go back.

## For agents

| Tool | Use |
| --- | --- |
| `capsule_read` | Without an ID, the packet of the latest session here. With `last` or `session`, of another one |
| `capsule_write` | Saves a packet with a goal and returns its ID |
| `read_blob` | Shows the full record behind an ID in the packet |

An agent without tools can read the page as text. It contains everything it needs to start.
