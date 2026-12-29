# Web and UI tools

Run `hub mcp` as a stdio server. Each server owns a browser slot. Calls to
inspect and act on a page must use the same server. A new navigation retires
the previous context. Separate MCP processes have separate lifetimes.

| Tool | Example arguments |
| --- | --- |
| `web_search` | `{"query":"sqlite wal checkpoint"}` |
| `web_fetch` | `{"url":"https://example.org/"}` |
| `ui_inspect` | `{"url":"http://127.0.0.1:3000","layout":true}` |
| `ui_act` | `{"actions":[{"op":"fill","ref":"@e1","value":"test"},{"op":"click","ref":"@e2"}]}` |
| `ui_screenshot` | `{"url":"http://127.0.0.1:3000","width":1440,"height":900}` |

Inspect returns compact references and a scrubbed DOM blob ID for `read_blob`.
Use layout mode for hit testing, hover and geometry. Pass `reason` such as
`animation`, `iframe` or `webfont` to select Chrome. A screenshot without
a URL shows the current page. If that page has no layout or its browser ended
after being idle, it is loaded again from its current address, and the answer
contains `"re_rendered":true`. Clicks and typed values are not repeated, so such
an image shows a fresh page and its refs need a new inspect. Inspect with
`"layout":true` first to capture a state that you reached by actions. A local
page that loaded a document from elsewhere, such as an embedded frame, and then
changed its own address needs an explicit URL. Ref IDs belong to the current document and can change after actions.

After an action, `ui_act` returns the refs that changed and the visible text that
appeared or went away. Text in live regions carries its role, such as
`status: Saved`. Password fields are masked, and what was typed into one is hidden
in all later output of the browser. A screenshot shows the page as it is, so a page
that prints a password as text also prints it in the image.

## Browser isolation

Each real launch needs macOS Seatbelt and a private GuiTier4 profile.
Moli must list `--host` in `moli serve --help`. The probe runs inside
the sandbox and is cached by binary path and file identity. It also finds the
option for each mode: `--mock` for DOM workers and `--lazy` for layout workers.
A build that lists no layout option is skipped for screenshots, and Chrome is
used if installed. When the binary
advertises `--block-host-file-access`, the launcher passes it to both DOM and
layout workers. Seatbelt confinement is required in either case. Both browsers
bind an ephemeral port on `127.0.0.1`. The returned WebSocket endpoint
must match the requested address and port exactly.

Moli uses a 400 MiB limit, 90-second idle lifetime, 25-context recycle and
15-second HTTP/2 timeout. Chrome uses a 1.2 GB limit and 60-second idle
lifetime. Switching between local and remote targets replaces the worker.
Current versions of Chrome Headless Shell start a sandbox of their own for child
processes. macOS refuses that inside Seatbelt, so they exit before they are ready,
and `ui_inspect` reports `browser exited before CDP ready`. Agenthub does not
disable Chrome's sandbox on its own. Moli is not affected.

The default permits local browser navigation. Set the top-level option
`browser_network = "allow"` for remote browser requests. URL, redirect and
resolved-address checks still apply. Use a standalone `hub mcp` for browser
work when the harness sandbox cannot open the authoritative lease store.

## Setup

Install trusted browser distributions independently. Set absolute paths under
`[browsers]` in config.toml, put the executables on PATH or use the cache
at `~/.cache/memcage/browsers/`. For a standalone binary, run
`hub setup moli /absolute/path/to/moli`. For Chrome distributions requiring
adjacent resources, point config at the intact installation.

```toml
sensitive_domains = ["billing.example.org"]
providers = ["exa", "parallel", "brave", "linkup"]
timeout_secs = 15
cache_secs = 3600

[browsers]
moli = "/opt/moli/bin/moli"
chrome-headless-shell = "/opt/chrome-headless-shell/chrome-headless-shell"

[keychain]
exa = "agenthub-exa"
```

Set provider credentials outside config using `EXA_API_KEY`,
`PARALLEL_API_KEY`, `BRAVE_API_KEY` or `LINKUP_API_KEY`. On macOS,
Keychain entries are looked up by service name. Provider endpoint overrides
under `[provider_urls]` receive credentials, so use only trusted endpoints.

## Boundaries

HTTP fetch checks DNS and pins each connection, including redirect hops.
Local development requires an explicit loopback URL. Configure individual
private LAN addresses through `allow_private`. Browser interception checks
requested destinations through CDP. A browser performs its own DNS resolution.
Do not treat this application-level filter as network isolation.

Profiles are temporary. Screenshots remain in memory and are returned to the
caller as PNG content. The capture guard masks form fields and frames and
denies sensitive domains. Mark additional private elements with
`data-sensitive`. Text painted into a canvas or unrelated page content can
still disclose information. Keep confidential domains on the denylist.
