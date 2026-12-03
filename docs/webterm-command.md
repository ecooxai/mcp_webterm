# WebTerm MCP tools and CLI

## Terminal actions

Call the `webterm` tool with an `action`. For Bash or Python, pass an absolute
`workspace` folder within the configured roots and literal source in `cmd`.
New commands run in a real PTY and return its `terminal_id`. The default wait
is 20 seconds. Pass `wait_s: 0` to return immediately and read the terminal
as the command runs.

```json
{"action":"bash","workspace":"/home/dev/project/app","cmd":"cargo test --locked","wait_s":0}
{"action":"python","workspace":"/home/dev/project/app","cmd":"print('hello')"}
{"action":"read","terminal_id":42}
{"action":"read","terminal_id":42,"filter":"grep -nF 'test result' | tail -20"}
{"action":"type","terminal_id":42,"text":"yes","keys":["Enter"]}
{"action":"type","terminal_id":42,"keys":"Ctrl+C"}
{"action":"destroy","terminal_id":42}
```

- **Read** returns up to the latest 1,000 whitespace-separated words and 8 KiB.
  A Bash filter receives the full retained text on standard input, runs in the
  workspace with a five-second deadline, and is applied before the same response
  limit. The response gives the command's `exit_code` and the filter's
  `filter_exit_code` separately. A grep miss has filter code 1 and empty text.
  `truncated` refers to the returned text, and `retention_limited` indicates
  the input may itself be incomplete. The action accepts no full-output option.
- **Type** sends literal `text`, a key chord or list of `keys`, or both. Keys
  follow the text in one input write. Use `Enter` to submit a line, `Alt+B`
  for a Meta chord, `Shift+Tab` for Backtab, or `Ctrl+Shift+Left` for a
  modified arrow. Without a chord, literal text is sent without adding Enter.
- **Destroy** stops the terminal, removes its record and deletes its retained
  command output. Files in the workspace are preserved.

Read, type and destroy infer the owning workspace from the terminal ID. Supply
`workspace` to require a particular owner. IDs are local to the WebTerm database.
Command source is limited to 32 KiB of UTF-8, input to 64 KiB, and filter code
to 4 KiB. Use workspace files for logs that must outlast bounded PTY and runner
retention. Filters execute with the server user's Bash permissions.

Command previews, exit status and terminal IDs are available in
`structuredContent` and as a JSON text block for clients that read `content`.
For audit tracking, optionally provide `task` and `summary` as a pair. Reuse
the task name on related calls and begin the summary with a quality score such
as `75/100`, followed by a one-line status under 50 words.

## Workspace files

```json
{"workspace_id":"/home/dev/project/app","paths":["README.md","notes.txt"]}
{"workspace_id":"/home/dev/project/app","paths":["out/voice.wav","out/music.flac"]}
```

Pass the first arguments to `get_textfiles` for UTF-8 text blocks. Pass the
second to `get_audios` for native MCP audio blocks. Both return file metadata
in the same order as the requested paths and accept up to 16 paths per call.
The combined limit is 256 KiB for text and 16 MiB for audio. Use `get_image`
for an image. Paths are scoped to the requested workspace.

## CLI and compatibility

The standalone CLI supports `new`, `read`, `write`, `run`, `python`, `ls`,
`ensure`, `resize`, `stop`, `status` and `help`. Use `webterm help read`
for CLI flags, including CLI-only output and polling options. Use
`webterm ls terminals` to recover native terminal IDs. Older MCP clients can
still call the previous command-string interface during migration. Refresh
tool discovery to load the action and file tool schemas.

## Lightweight password sign-in

Unauthenticated requests now receive a small sign-in document with inline critical styles and one small independent JavaScript file. The terminal, explorer, monitor and other application assets load only after authentication. The gateway serves the sign-in page and script locally, without waiting for runtime health, cold-start completion, or terminal assets. Ready-state app/auth requests no longer perform a redundant health-check round trip. Preview routes retain their readiness checks.

The form has keyboard submission, password reveal, mobile sizing, visible pending/error states, duplicate-submit prevention and a 12-second client request deadline. Password URL sign-in in browsers removes the credential from browser history before exchanging it by JSON POST. Existing non-browser password-URL redirects remain compatible. Authentication, password hashing, origin/CSRF checks, secure cookies and rate limits are not weakened.


## Colab management and proxy

The gateway's `colab(cmd)` tool supports `status`,
`start [highram|l4|tpu-v5e1|tpu-v6e1]`, `backup`,
`details [timing|backup|graphics|errors]`, `stop`, and `help`.
Run and verify a backup before stopping when you need to keep the workspace.
Reconnect the MCP client to refresh the upstream tool catalog.

## Verification

Run `cargo test --locked` and `cargo build --locked --all-targets`. Run
`python3 tests/mcp_actions_integration.py` with the Python MCP SDK and
`httpx` installed. The suite launches an isolated WebTerm server, initializes
a client over Streamable HTTP, and verifies every advertised tool. Set
`WEBTERM_TEST_BIN` to use a different server binary. The legacy command, CLI
and browser suite is `tests/unified_webterm_integration.py`.
