# nth — UI layout

The screen is three bands stacked top to bottom. Each band has one job, and none of them knows how the others draw.

| Band          | Job                    | Default                           |
| ------------- | ---------------------- | --------------------------------- |
| Content panel | What you look at       | Chat history, or another open tab |
| Input panel   | What you type into     | The prompt                        |
| Status bar    | What is true right now | Always 2 lines                    |

```
 [› chat] ● diagnostics                                    nth 0.2.0  header
 ▎ you  add retry to the fetch client                                 ┐ content
 ▎ read  src/client.rs                                                │
 ▎ Added exponential backoff with jitter …                            ┘
▎ plan · opencode/glm-5.3                                             ┐
▎ Ask anything.                                                       │ input, 4 rows
▎                                                                     │
▎                                                                     ┘
 ~/repos/nth 24m ◘ 42% $0.38               git · fix-auth #123 +3 *4  ┐ status, 2 lines
 > 2 queued · fix the test                     + docs, hoodrich  ● lsp ◇ ┘
```

There are no borders or divider lines. Bands are told apart by coloured bars and spacing.

## Sizing

Heights are decided bottom-up, in lines:

1. **Status bar**: fixed at 2 lines.
2. **Input panel**: the active input panel's own height. Each input panel declares a fixed number of lines; the prompt is 4, a label row and three rows of text. A picker or question asks for at most half the screen, and every request is clamped to what the header, content, status and spacing leave.
3. **Content panel**: everything left over.

Swapping input panels therefore resizes the content panel. The content panel keeps its bottom anchored, so a chat scrolled to the end stays at the end. On a terminal too short for all three, the spacing goes first, then the content panel shrinks to zero, then the input panel; every view tolerates a zero or tiny rectangle, and the status bar keeps its two rows whenever the terminal has them.

## Content panel

- **Default: chat history.** The transcript, scrolled. Until anything is said, an ASCII field fills it instead (`hero.rs`, after performative-ui's AsciiHero): dim characters that drift with time and ripple and brighten under the mouse.
- **Tabs.** The content panel holds a list of tabs, and chat is always the first and can't be closed. Diagnostics, Context, Usage, Plan, Work, Keymaps, a tab per file the model showed, a tab per monitor and a tab per subagent are the others so far. Later come Diff and comment threads on the plan.
- **Tab strip.** On the left of the header, always shown: `[› chat] ● diagnostics  ≡ plan +3 -1  ⊞ work 3/7  $ ci  @ find tabs`, in the order the tabs were opened. Each tab is its icon and name on the default background; the showing one is wrapped in `[ ]` and the others in spaces, so moving between them never shifts the strip. `nth` and its version own the right side first, and no tab is drawn or clicked over them. When the strip does not fit, each pane shows a window that keeps its focused tab in view, and a plain `…` closes the strip at its right edge; a tab keeps its original index for clicks, and only drawn tabs are clickable.
- **Split.** On a terminal at least `[layout] split_width` columns wide (160 by default; 0 never splits), once a tab besides chat is open, the content panel splits in two equal halves with no line between them: chat always on the left, the other tabs on the right. The strip splits with it: chat's tab sits over the left pane and the other tabs start over the right one, both showing tabs in `[ ]`, `[› chat]  …  [● diagnostics]  $ ci`. The one with the focus is bold: the scroll keys move it, ctrl+q closes it, and on a subagent's tab the prompt talks to it. Focusing chat keeps the right pane on its tab. Moving the mouse over a pane gives it the focus. Narrower, or with only chat open, one tab fills the panel as before.
- **Tab colours.** A tab's foreground says how it is doing, the same way for every kind:

  | Colour  | State                              | Chat                    | Plan         | Monitor | Subagent            |
  | ------- | ---------------------------------- | ----------------------- | ------------ | ------- | ------------------- |
  | default | nothing to tell                    | idle, or you stopped it | not approved |         |                     |
  | blue    | working                            | turn running            |              | running | starting or running |
  | green   | done, until the tab has shown      | turn ended while away   | approved     |         | answered, showing   |
  | red     | failed, until it is something else | turn failed             |              |         | stopped or failed   |
  | magenta | needs you                          | a question waits        |              |         |                     |

  Diagnostics, Context, Usage and Keymaps are always the default. A monitor's tab closes once its process stops, so it is only ever blue; a subagent's closes once it answered, so green shows only on the one you are looking at. Green fades once you have looked at the tab, so it means something new to see; the plan's stays until the plan is revised, since an approval is a fact about it. Red stays. The work tab is blue while an item runs, magenta while an item is lost (see [Work](#work)), red while an item failed, and green once every item is done.

- **Read and navigate only.** Content tabs scroll and select, but text entry always goes through the input panel. Scrolling keys move the focused tab, and the mouse wheel the one under it.
- **Mouse.** A click on a tab in the header shows it. In a chat, a click on a link opens it in your browser (markdown links and bare `http(s)://` addresses; nothing else opens, as the model writes the targets), and a right click on an entry copies what it says, an answer as its markdown, a tool row as its output. On the status bar, a left click opens the pull request or latest Curio; a right click copies the working directory or branch. The copy goes through the terminal (OSC 52), so it works over ssh; tmux needs `set-clipboard on`. The status bar says `copied` or `opened …`, meaning the terminal or the opener was told: neither reports back. `/copy` copies the last completed answer of the shown chat — a subagent's while its tab shows — as raw Markdown, and the latest compaction summary counts as an answer; with nothing to copy it says `nothing to copy`.
- **Independent of the input panel.** Switching tabs never changes the input panel, and the other way round. The tab keys work with any input panel open. The one exception is a subagent's tab: the prompt stays, but talks to that subagent and says so in its label; see [Subagents](#subagents).

| Key              | Does                                                                                                        |
| ---------------- | ----------------------------------------------------------------------------------------------------------- |
| ctrl+t           | Shows the next tab, from the last back to chat                                                              |
| ctrl+shift+t     | Shows the previous tab, from chat back to the last                                                          |
| ctrl+1 … ctrl+4  | Shows that tab; chat is always 1                                                                            |
| ctrl+q, `/close` | Closes the showing tab, unless it is chat, a monitor, a running subagent, or the work tab with a plan       |
| ctrl+w           | On a monitor's tab: stops it, and the tab closes. On a subagent's: stops it, or closes the tab once stopped |
| esc              | On a subagent's tab: stops its turn; elsewhere cancels the main session's turn                              |
| ctrl+g           | Opens your editor on the plan while its tab shows, else the prompt; see [Plan](#plan)                       |
| ctrl+z           | Stops nth and hands the terminal to the shell until `fg`; see [Prompt](#prompt)                             |

Ctrl with a digit, and ctrl+shift+t, only arrive as their own keys in terminals that disambiguate escape codes (kitty, foot, wezterm, ghostty); elsewhere ctrl+t reaches every tab.

- **Opening.** A command opens its tab, or shows it when it is already open. The agent can switch tabs too, with the `panel` tool (`chat`, `context`, `diagnostics`, `plan` or `work`); in `nth run` there is nothing to switch, and the tool tells the model so.

## Context

`/context` opens a read-only preview of the main session's next model input, in grey-barred sections like Diagnostics and Usage. The `summary` at the top is the request's budget: the model, mode and effort, any live state, the estimated input against the context window, a colour-coded budget bar (`■` input, `▒` output reserve, `·` available), the token cost of the system prompt, conversation, tool definitions and images, the reserve, and the last reported usage. The conversation itself is not shown; only its token count stays in that table.

Below the summary is the actual context sent: `context · system prompt` gives the system prompt in full, with the persona, environment, added directories, instruction files, memory, skills and agents, and `context · tool definitions` gives every offered tool with its description and JSON schema. `pending` appears when a prompt, an instruction-file change or a next-turn reminder is waiting to join the request. Scroll to read them; the normal prompt stays available. Estimates are approximate, and the preview identifies work still pending, such as a reply, tool results or compaction. It excludes the unsent prompt. The preview describes nth's logical request; a provider may package or count it differently.

## Files

The `show_user` tool puts a file in front of you: it opens a tab for it and shows it, or shows the tab it already has, so several files can be open at once. The label is `◫` and the file's name, `◫ notes.md`. The tab starts with the file's path relative to the working directory, dimmed, then the file: markdown rendered with its syntax hidden, as the plan is, and any other file highlighted by its extension and wrapped, behind dim line numbers.

The tab follows the file on disk. It looks every half second, so it picks up a write by the model, by a command or by your editor, and it keeps its scroll position when the file reloads. A file that goes away leaves the tab open with `· gone` after its path, and the tab shows the file again if it comes back. Only you close the tab, with ctrl+q or `/close`. In `nth run` there is nothing to show the file on, and the tool tells the model so. Subagents don't get the tool.

## Monitors

The `monitor` tool leaves a command running; each one gets its own tab, opened without being shown so the chat keeps the focus. The label is `$` and the monitor's description, `$ ci`, in blue.

```
$ tail -f deploy.log | grep --line-buffered ERROR
running · 42s · 3 events · ~/.local/share/nth/sessions/monitors/<session>/1.log

ERROR db timeout
warning: slow query        (stderr, dim)
> retry                    (written to stdin, cyan)
```

The tab follows the newest line unless scrolled up, and keeps the last 2000 lines; the log has all of them.

- **From bash.** A bash command still running at its timeout (or just before the session's limit for one tool call) moves to the background as a monitor rather than being killed; the call returns at once with the output so far and the monitor's id. Its tab is labelled with the description the model gave the bash call, says `output in the log` where others count events, and shows `moved here from bash at its time limit; the model hears only how it ends` instead of lines: its output, stderr merged in, goes only to the log, which starts at the command's first byte and keeps at most 100 MiB (a line then says it was cut, and the rest is read and discarded), and the model hears only how it ended. It is killed if it still runs 30 minutes after the move, and its end notice says it expired. Without a front-end (`nth run`, a subagent), or for an agent that may not use `monitor` and `monitor_stop`, the command is killed at its timeout as before.
- **Stdin.** A monitor the model started with `stdin` takes what it writes with `monitor_input`. Each line written (the first 20 of a write, each cut at 4096 bytes) shows as `>` and the text, in cyan, between the output it answers, and goes to the log as `stdin: `; it is no event and never reaches the model as a notice.
- **Stopping.** ctrl+w stops the showing monitor. The model stops one with `monitor_stop`, and one also ends by exiting, timing out, printing too much or, moved from bash, expiring.
- **Closing.** A monitor's tab closes by itself the moment its process stops, however it ended; the log keeps all of its output, and the model hears how it ended. ctrl+q and `/close` leave a running one open and say on the status bar to stop it first.
- **Leaving.** `/clear` and `/resume` stop every monitor; their tabs close as each process stops.
- **Quitting.** With monitors running, ctrl+c on an empty prompt (or `/exit`) only warns on the status bar: `1 monitor running · ctrl+c again to quit`. The second ctrl+c stops them and saves their end notices in the session, so a resumed model knows they are gone.
- **Notices.** What a monitor says reaches the model between its steps, or starts a turn when idle; after Esc it waits for your next prompt. The chat shows each as a row: `& monitor 1 · ci · 2 lines`.

## Subagents

The `task` tool starts a subagent: an agent nth-context found (`nth agents` lists them: opencode's `general` and `explore`, nth's `clerk`, `experimenter` and `historian`, plus your own `.claude/agents/*.md` and the like) on a session of its own, in the background. The call returns at once with the subagent's id, and the answer reaches the model as a notice when it is done, as a monitor's output does: between its steps, or waking it when idle. Each subagent gets its own tab, opened without being shown. The label is the name the model gave it, cut at 20 characters, behind `@`: `@ Atlas`, coloured by its state: blue while its turn runs, green once it answered, red when it was stopped or failed. While its turn runs, a one-character braille spinner stands in for the `@`, so the tab keeps its width.

```
Atlas · @explore · find how tabs open · running · 12s · 3 tool calls · 1 queued · zen/glm

▎ Find where the content panel's tabs are opened …
  ≡ read   crates/nth-tui/src/app/content.rs
▎ Tabs open in `Content::open` …
```

- **Header.** Its name and agent in cyan, what the model asked of it (`work <cycle>/<item>` for one on a work item, the item it is on now once the model continued it on another), its state in colour (running yellow, done green, interrupted yellow, failed red), how long, how many tool calls this turn, how many prompts wait in its inbox, and last the model it runs on as the prompt's label draws one (the provider bright white, the id blue): the row is cut in a narrow tab, and the model is what can go.
- **Chat.** Its own transcript under the header, drawn like the main chat: the prompt it got, its tool calls with their output, its answer, and a turn summary.
- **The prompt is its.** While a subagent's tab shows, the input panel talks to it: the label row reads the agent's name, `explore`, in cyan in place of `plan` or `act`, and the bar turns cyan with it. Enter sends what you typed to the subagent; it waits in its inbox behind whatever the subagent is doing, and the tab shows it once its turn starts. The spinner and `esc to cancel` follow the subagent's turn, not the main session's. Tab and shift+Tab do nothing: the mode belongs to the main session. The main session never hears what you say to a subagent; the model gets only the answers to its own tasks, and continues a subagent with `task_id`.
- **Commands.** `/` commands work as everywhere. A `!` command belongs to the main session, so running one from a subagent's tab shows the chat tab where its output lands.
- **Stopping.** Esc or ctrl+w stops the subagent's running turn and drops the prompts queued behind it; the tab stays, red, and the subagent can be prompted again. Esc on the chat tab cancels the main session's turn only; subagents keep running, like monitors. The model can stop one of its own with `task_stop`, which the tab shows the same way.
- **Budget.** A turn the model started fails once it has spent `[task] max_steps` model requests (50) or `[task] timeout_secs` seconds (900, 0 for no clock); the tab turns red with the reason and the model's notice says so, and it can continue the subagent by its `task_id`. A prompt you type on the tab has no clock: you are watching it.
- **Closing.** A subagent's tab only closes once its turn has ended. It closes by itself once the subagent answered, or when you leave it if it is showing; a stopped or failed one stays, red, to say why, until ctrl+w, ctrl+q or `/close`. On a running one, ctrl+q and `/close` say on the status bar to stop it first. A closed tab opens again when the model continues its subagent, with its earlier turns, so nothing runs out of sight.
- **Leaving.** `/clear` and `/resume` end every subagent: what they had queued never runs, and what they answer does not reach the next session's model. Their tabs close as each turn ends.
- **Quitting.** With subagents running, ctrl+c on an empty prompt (or `/exit`) only warns on the status bar: `1 subagent running · ctrl+c again to quit`, counted with the monitors. The second ctrl+c stops them and saves their notices in the session, so a resumed model knows they are gone.
- **In the chat.** The task call is one row, `↳ task  find how tabs open`, its result the id the model continues it with. The answer shows as a notice row when it arrives: `↳ subagent 1 · explore · completed` (or `failed`, `interrupted`); its text is for the model.
- **Headless.** `nth run` has nothing to wake the model, so there the task tool waits for the subagent and returns its answer in the call.

## Plan

The plan file of plan mode, `.nth/plans/<session>.md`, with what its latest change did marked in colour. The tab opens and shows the moment the model writes the first plan. ctrl+q and `/close` dismiss it, `/plan` shows it again, and the next revision brings it back. A revision only updates the tab and its label, so the chat keeps the focus and the model's reply stays in view; a plan already there when a session opens gets its tab without being shown.

```
.nth/plans/6b2e….md · +3 -1 · ctrl+g edit · /approve

  # Retry for the fetch client
- 1. Wrap every request in a retry loop.
+ 1. Wrap idempotent requests in a retry loop.
+ 2. Back off with jitter, 2 s doubling.
  ## Verification
```

- **Label.** `≡ plan` in the tab strip, or `≡ plan +3 -1` while lines are marked; green once approved, until the plan changes.
- **Header.** The file, what changed, and the keys, dim.
- **Scrolling.** Like the chat: the scroll keys and the wheel move it, and a grey scrollbar thumb sits in the right margin while the plan is longer than the tab.
- **Lines.** Every line of the plan, wrapped at the tab's width. An added line is green behind `+`, a removed one red behind `-`, and an unchanged one has no mark.
- **What is marked.** The changes of the latest turn that changed the plan, against the plan as it was before that turn. A turn that only talks leaves the marks as they are, so asking a question about the plan does not wipe what its last revision did. The first plan of a session is shown unmarked too, since every line of it would be new, and so is the session's plan when it is opened by starting nth or `/resume`.
- **Reading.** The file is read after every write, edit or apply_patch, at the end of each turn, and when a session opens. A plan deleted from disk closes the tab.

**ctrl+g: commenting on the plan.** You are not expected to write the plan yourself, but you can leave comments in it. On this tab, ctrl+g opens a copy of the plan in `$VISUAL`, else `$EDITOR`, else vi, run through the shell so `code --wait` works. Write comments anywhere (`<!-- why not X? -->`, a `>>` line, `[which crate?]`), reword or delete lines, then save and quit.

- **What the model gets.** The diff from the plan to your copy, in a `<plan-edits>` element, then an instruction: these edits are review feedback, a plain change is carried into the plan, a question is answered, an objection is met or argued, each comment is removed once handled, and the plan file itself is edited, never your copy. The instruction is `crates/nth-session/src/plan/plan_edits.md`.
- **In the chat.** One row, `✎ plan edits · +2 -0`, the diff and instruction being for the model only.
- **Nothing to send.** Saving without changes says `no changes to the plan`. Quitting the editor with an error, vim's `:cq`, drops the edits. An editor that fails to start says why on the status bar.
- **While the editor runs.** nth keeps running but draws nothing: a turn goes on, monitors keep reporting, and their output shows when you come back. Edits made during a turn wait for it to end.

**`/approve [instructions]`.** Approves the plan: the mode switches to act, the chat shows, the marks clear, and the model gets the approval and the reminder that plan mode ended. Optional final instructions are shown in the chat and sent to the model; they override conflicting details in the plan. For example, `/approve Use SQLite instead of Postgres` approves the plan with that change. While a turn runs, the mode switches at once and the approval waits for it to end. If that turn is interrupted or fails, the status bar says `plan approval discarded`, and the instructions return to the prompt as ordinary text alongside other unsent prompts. Without a plan file, the status bar says `no plan to approve`, and an argument-bearing command remains in the prompt for editing.

## Work

The work plan the model orchestrates, from `.nth/work/<session>/`: serial cycles of items worked on in parallel, one subagent an item. The model writes items with `work_item`, puts subagents on them with `work_assign`, a fresh one or one that worked on an earlier item of the plan, and closes them with `work_close`; nothing moves on by itself. The tab opens without being shown once there is a plan, and stays while there is one.

```
▎ .nth/work/6b2e… · 3/7 done · 1 running · 1 returned
▎ zen/glm 4 · chatgpt/gpt-5 1
▎
▎ Retry for the fetch client
▎ Add retries with jitter to every client call.

▎ ✓ 1 scaffold  2/2
▎   ✓ client-trait  3/3  Atlas @general #1 · zen/glm · high
▎   ✓ retry-config  2/2  Cleo @general #2 · zen/glm

▎ → 2 implement  1/3
▎   ✓ backoff  4/4  Atlas @general #1 · zen/glm · high
▎   ⠋ http-retry  2/5  Borg @general #3 · chatgpt/gpt-5 · 42s · 7 calls
▎     ☒ wrap idempotent requests
▎     ☐ cap at 5 tries
▎   ∎ docs  3/3  Dana @explore #4 · zen/glm · returned completed
▎     ☒ write the section

▎ ● 3 verify  0/2
▎   ● integration-test  0/4
▎   ● changelog  0/1
```

- **Label.** `⊞ work`, then `⊞ work 3/7` once there are items: done over all.
- **Bars.** Every row has the chat's `▎` bar, coloured by the state of what it belongs to, so the plan's progress reads down the left edge. The header and overview are one block with a grey (bright black) bar; then a block per cycle, a bare blank line between them. A cycle's row carries the cycle's colour, an item's row and its todos and note the item's.
- **Header.** The directory and how many items are done, running, returned, failed and lost, dim; counts of zero are left out. Under it, once an item has one, the models the items were worked on and how many items each, most first: the model in the prompt's colours, the count dim, a model moving to the next row with its count where the tab is too narrow.
- **Overview.** `plan.md` rendered as markdown — its first heading, then the rest — when the model wrote one.
- **Cycles.** `✓` and a green bar once every item is closed, `→` and a blue bar for the current one (the first with an item not yet closed, whose items are the ones the model may assign), `●` dim with a grey bar for the ones after it. Closed items over all follow.
- **Items.** Indented under their cycle, the bar in the mark's colour (grey for pending): `●` dim pending, a yellow spinner while its subagent's turn runs (`●` when the file says running but the turn just ended), `∎` magenta returned and waiting for the model's verdict, `✓` green done, `✗` red failed or not readable as an item. Then ticked steps over all, and who worked on it, on every item that had a subagent: its name and `@agent` in cyan, the subagent id dim, and the model with its effort as the prompt's label draws them, each only when the item's file has it. On a done item, or one sent back to pending, all of that is dim, so finished work recedes. A running item shows how long its turn has run and its tool calls, from the subagent's own tab.
- **Todos.** Under the item's name, behind its bar, for the items in play (running, returned, failed): `☒` green with dim text, `☐` dim. A pending item's list is unstarted and a done one's finished, so their counts say it. The model's note on a closed item shows under it, dim.
- **Lost.** An item whose file says running with no work subagent of this run under the number the file names: nth stopped while it ran. It shows `⏹ … · lost` in yellow and turns the tab magenta, until the next work tool call settles it as interrupted and the model can assign it again.
- **Where.** Under the main checkout, also once a worktree tool moved the session, so the plan stays one plan. A folder that is not `NN-slug`, or a second folder for a cycle's number, is left out, and `work_status` names it.
- **Reading.** After every `work_*` call, in the model's turn or a subagent's `work_todo`, when a subagent's turn ends, at the end of each turn and when a session opens. A plan deleted from disk closes the tab.
- **Opening and closing.** `/work` shows it, and so does the model with the `panel` tool. ctrl+q and `/close` leave it open while there is a plan.
- **Scrolling.** Like the chat: the scroll keys and the wheel move it, and a grey scrollbar thumb sits in the right margin while the tree is longer than the tab. The header and overview scroll with it.
- **In the chat.** Every change to an item reaches the model as a `<work_item>` notice, shown as one row: `⊞ work 02-implement/http-retry · todo 2/5 · @general #3`, `· returned completed 5/5`, or `· stalled` when its subagent has said nothing for `[work] stall_secs`.
- **Waking the model.** A return or a stall wakes it; todo ticks do not, and go along with the next notice that does or between the steps of a turn that runs, so parallel items do not cost a turn a tick. After Esc, work notices wait for your next message like every other notice: the subagents keep running, and the model hears from them once you speak.
- **The subagents.** Each has its usual tab, labelled with its name; `work <cycle>/<item>` is what its header says it was asked. Its turn may take `[work] max_steps` requests (100) and `[work] timeout_secs` seconds (900) before the item returns failed or timed out.
- **Outside the TUI.** `nth work [<session>]` prints the plan of a saved session as a tree, with guides in place of the bars, `--json` for the plan as data.

## Diagnostics

Opened with `/diagnostics`, or by the agent. What nth found and runs for this project, for when something does not work as expected. It scrolls like the chat, with the same scrollbar while it does not all fit.

```
▎ lsp usage
▎   rust  ~/repos/nth  pid 1234  connected · 1 active · last used now · 12% CPU · 80 MiB RSS
▎   agent usage
▎     main session  rust → ~/repos/nth · 1 active · last used now
▎     @explore #1  rust → ~/repos/nth · idle · last used 5s ago

▎ model
▎     plan  kimi-k3 · high · 256k context
▎   → act   glm-5.3 · 128k context
▎   25 models served

▎ instructions
▎   ~/repos/nth/CLAUDE.md

▎ skills
▎   ✦ research-opencode  project  ~/repos/nth/.claude/skills/research-opencode

▎ agents
▎   ↳ explore  builtin
▎   ↳ general  builtin

▎ tools
▎   ✓ rtk            ~/.cargo/bin/rtk
▎   ✗ agent-browser  not on PATH, the browser skill installs it

▎ language servers
▎   ✓ rust      ~/.cargo/bin/rust-analyzer  → ~/repos/nth
▎   ● ruff      ~/.local/bin/ruff  → ~/repos/nth
▎   ✗ gopls     not on PATH

▎ formatters
▎   ✓ rustfmt   rustfmt $FILE
▎   ✗ prettier  no package.json here

```

- **Sections.** Each a block marked with a grey (bright black) `▎` bar down its left, as chat entries are: a bold title, and rows under it: lsp usage, model, instructions, skills, agents, tools, language servers, formatters. Context warnings follow the agents in yellow.
- **Skills and agents.** Each row names where it came from: its source and, for one found on disk, the folder it lives in with `~` for home (`global  ~/.claude/skills`), so the Claude Code, opencode, agents and nth folders are told apart. A built-in or internal one has no folder and shows its source alone (`internal`, `builtin`).
- **Model.** A row per mode, plan then act, each with the model, effort and context window it runs with, in blue. A `→` marks the mode the next turn runs in; the other mode's name is dim.
- **Servers and formatters.** Every one nth knows, the ones that can run here first: a green `✓` with the name in cyan, the program and where it would run dim. A server the tools started shows its status-bar dot in place of the tick, and a broken one its reason in red, ending with the restart the next touch makes or that nth gave up after three and is tried again only once nth restarts. One that can't run is dim with a red `✗` and why.
- **LSP usage.** Separate from the availability inventory, this live section shows actual pooled clients, one process row per server ID and project root, including PID, starting, connected or broken state, active checks, last use, CPU percentage and resident memory in MiB. A client that failed to start stays as broken with its failure reason; an empty pool has an explicit empty state. Usage updates while Diagnostics is open. Idle eviction, a crash, a stall or shutdown removes the process and its usage records.
- **Agent usage.** Under LSP usage, the main session or primary agent and each subagent have their own group, with stable identities distinguishing children of the same agent type. Each group lists the server/root pairs it used, active operations and last use. Completed operations are idle or recent, not ongoing. Attribution is retained only while the corresponding pool entry exists.
- **Shared resources.** Language-server processes are shared between agents. CPU and memory appear once per process, not as per-agent consumption. CPU is sampled over an interval, with 100% meaning one fully used logical core; RSS is the language-server process's own resident memory. Unavailable metrics, including before a usable sample, are shown as unavailable rather than zero. Sampling runs while the usage view is subscribed.
- **Tools.** The programs the tools run through, each a green `✓` with its path in cyan when it is on PATH, or dim with a red `✗` and why: the `rtk` bash would rewrite the model's commands through ("not on PATH", or "disabled in the config" when `[tools.bash] rtk` is off), and the `agent-browser` the browser skill drives a browser with ("not on PATH, the browser skill installs it").
- **Fresh on open.** Servers, formatters and the tools' programs are looked up each time the tab opens, since programs may have been installed since; "checking…" shows until they are.

## Usage

Opened with `/usage`, icon `∑`. Two parts: `current session`, what the session spent, its subagents included — all of it, then per model, then per turn — and `all time`, the turns run on each model across runs. Each spend row gives the requests that reported usage, tokens in, the share of them read from the provider's prompt cache, tokens out and the price at models.dev's rates. A subagent's turn names its agent: `#2 @explore kimi-k3`; it shows once the turn ended and the session took its spend, at once while the main session is idle, else when its running turn ends (the subagent's own tab shows its requests as they come). The running turn's own spend shows as it goes. It scrolls like the chat.

```
▎ current session
▎   all  4 steps  1.0M in  77% cached  20k out  $0.38+

▎ per model
▎   glm-5.3   1 step  1.0M in  80% cached  20k out  $0.38
▎   kimi-k3  3 steps   40k in     cache ?  900 out

▎ per turn
▎   #1 glm-5.3             1 step  1.0M in  80% cached  20k out  $0.38
▎   #2 @explore kimi-k3  3 steps   40k in     cache ?  900 out
▎
▎   prices are list-price estimates from models.dev, whatever your plan bills

▎ all time
▎   opencode/glm-5.3  ██████████████████████████████  142
▎   openrouter/kimi   ███████▍                         35
▎   opencode/qwen-4   ▏                                 1
```

`cache ?` means the provider never said what it cached. A price ending in `+` leaves out a model without one. Models are blue and agents cyan, turn numbers and step counts dim, the cache share green from half on and yellow under it (dim when unknown), and prices magenta. The `all` row is bold. Each part is a block with a grey (bright black) `▎` bar down its left, as on the diagnostics tab; the price note sits in the per-turn block. The `all time` bars are one per model that ran a turn, most first, blue and scaled to the busiest one; the eighth blocks give the end of a bar, any used model shows at least one, and the count follows dim — "no turns yet" until there is one.

## Chat

The chat tab is the transcript, which scrolls. While scrolled up, a grey scrollbar thumb in the right margin shows where the view is; it goes away once you are back at the bottom and following again. Each tool call keeps the output it produced right under its row.

```
▎ add retry to the fetch client

  ∴ thought · 2.1s
  ≡ read   src/client.rs
▎ use std::time::Duration;
▎ pub struct Client {
  $ bash   cargo test -p nth-llm
▎    Compiling nth-llm v0.1.0
▎ test sse::parses_go_stream ... ok

▎ Added exponential backoff with jitter …

  ∎ glm-5.3 · 2 tool calls · 14.2s
```

**Transcript**

| Entry        | Bar   | Shape                                                            |
| ------------ | ----- | ---------------------------------------------------------------- |
| Your message | green | Wrapped text under the bar                                       |
| Model answer | blue  | Wrapped text under the bar                                       |
| Thinking     | none  | `∴ thinking · 1.2s`, dim; the reasoning in italic below          |
| Tool call    | cyan  | The tool's icon, name in cyan, summary in dim; one line          |
| Turn summary | none  | `∎ model · N tool calls · 14.2s`, dim, after a blank line        |
| Interrupted  | none  | `⏹ interrupted · 3.0s` in yellow, after a blank line             |
| Retry        | none  | `⟳ retrying in 2s · attempt 1`, dim, the icon yellow             |
| Continued    | none  | `⟳ continued after the output token limit`, dim, the icon yellow |
| Error        | red   | `✗ message` in red                                               |

- **Tool icon.** Each tool has its own icon, so calls are told apart at a glance: `≡` read, `>` write, `±` edit, `Δ` apply_patch, `$` bash, `*` glob, `/` grep, `↓` webfetch, `?` websearch and question, `✦` skill, `▣` panel, `→` resume_session, and `•` for any other. There is no success mark: the icon is dim while the call runs and cyan once it is done. A failed call turns its icon and name red and shows the error's first line. The error and any output under the row lose their terminal escapes (colours, links, cursor moves) before they are drawn, since a program's coloured stderr can end up in either. A bash command stopped before its exit (Esc, its timeout) shows why on its row and keeps what it printed under it, also in a resumed session.
- **Tool summary.** read and write show the path relative to the working directory. bash shows the command itself, not the model's description of it. skill shows the skill's name. question shows the questions' headers. A multi-line command shows its first line followed by `…`.
- **Retry.** A provider error that a new attempt may fix shows as its own row, and the retried answer starts a fresh block under it. When this machine cannot reach the provider's host (its name does not resolve, or there is no route to it), the row names it first, `⟳ can't reach api.openai.com · retrying in 30s · attempt 12`, and nth keeps retrying for up to an hour, every 30 s at most, where other errors give up after five attempts.
- **Continued.** A reply cut at the model's output token limit ends with a note saying so, `[reply cut at the output token limit]` (or `…; its tool calls were dropped`), and nth asks the model to go on by itself: the request it adds shows as the continued row, not as your message, after the rows of any notices that waited, and the next reply starts a fresh block under it. A prompt you sent while the cut reply streamed goes instead, as a prompt sent mid-turn does, so it never waits behind a continuation. After two continuations in a row, a third cut reply ends the turn. `nth run` ends the cut line and prints the same row, dim, on stderr.
- **Taken back.** A prompt Esc took back before the model answered (see Prompt) leaves the chat with what streamed after it, its thinking or a retry row, and the turn gets no interrupted row; the rows of notices that went with it stay.
- **Turn summary.** `∎` closes the turn, as `∴` opens its thinking, and stays dim. The blank line above separates the summary from the last entry of the turn.

**Tool output**

Each tool call shows its output under its row as it streams in, and keeps it once the call finishes, so output that scrolls past too fast to read can be read back.

- **Bar.** Cyan, continuing the call's own bar, so the call and its output read as one block that lines up with the messages around it.
- **Body.** At most 10 lines:

| Tool     | Body                                                                           |
| -------- | ------------------------------------------------------------------------------ |
| read     | The file content it read, the first 10 lines                                   |
| write    | The content being written, the first 10 lines, taken from the call's arguments |
| bash     | The command's output, stdout and stderr interleaved, the last 10 lines         |
| skill    | None: the row says which skill was loaded, and its body is for the model only  |
| question | None: the row says what was asked, and the answers are for the model only      |

- **After a write.** Once a write, edit or apply_patch is done, what checked it shows under its row and any content: a dim note per formatter that ran (`Formatted with rustfmt.`), then for each file a language server found errors in, its path and the `ERROR [line:col] message` lines, in red. Warnings are left out, as they are for the model. At most 12 lines.

- **Parallel calls.** The model can start several tool calls at once, and they run together. Each call's output stays under its own row, in the order they started.

## Input panel

- **Default: the prompt.** See [Prompt](#prompt) below. The completion popup for `/` commands and `@` agents and files floats right above the row being typed, lined up with the `/` or `@` it completes.
- **One style.** Every input panel looks the same; see [Input panel style](#input-panel-style).
- **Context swaps it.** The model picker, the question tool, the session picker and settings are the ones so far; each is its own input panel.
- **Each input panel declares its height in lines.** The prompt is 4; the model and session pickers are a header, a query row and a list, 16 rows but at most half the screen. The height is fixed while the panel is open, so typing or filtering never makes the layout jump.
- **The model picker keeps the listing's order** and opens on the model in use. A model that takes images (the read tool shows them) has `◩` in a dim column after its limits; the column is there only when some listed model takes images.
- **Session names.** `/rename <title>` gives the session a saved name, shown in the chat tab and terminal title. Without one, its first prompt names it. The `/resume` picker marks manually named sessions with `★`, independently of the checkmark on the current session; naming one also makes it easy to find again.
- **The model moves the chat.** Ask about a particular older session, or to continue it, and the model can find it and move the chat into it with the `resume_session` tool, as `/resume` would. A question that names none ("did we ever do this before?") is answered here with what it found and an offer to move. The move is made once its turn has ended: the status bar says `moving to <title>`, then `moved to <title>`, and the question it carried shows as a prompt in that session and is answered there. What you have half typed stays in the prompt. In plan mode, or as a primary agent that may not write or run commands, the session opens in plan mode whatever it was saved in, and the hint says `in plan mode`; otherwise it opens as it was saved. Anything you do first wins and drops the move with its question: a prompt or command sent, Esc, `/clear`, a session picked in `/resume`. So do background work, news from it that the model has not heard, a failed save of this session and your editor being open; the hint says why, `not moved: you sent something`. A session that cannot be read is a red error in the chat, which stays where it is.
- **Empty and failed listings.** A successful listing with nothing in it is neutral: `no models available`, or `no saved sessions yet` on `/resume` (`no saved sessions in this repo` when only this repository's are listed and it has none). A query that matches nothing says `no matches` and stays a filtering state, not an error. A provider that could not be listed is a red row after the models; ↑↓ reaches it, and Enter or an effort change on it does nothing. When every provider fails and no model is usable, those failures remain. A listing that fails outright is one red error.
- **Tab picks what the model picker changes.** The title row lists `plan · act · subagent · clerk`, the one the pick goes to in bold magenta; it opens on the current mode, and Tab and shift+Tab cycle it, wrapping. Each target marks and highlights what it runs on now. `subagent` is what subagents run on (an agent's own `model` still wins), the current mode's until picked; `clerk` is what the built-in clerk runs on, the subagents' until picked. Enter sets the target to the highlighted model and leaves the picker open, the pick marked and the query kept, so Tab can move on to set another target; esc closes it.
- **Pickers filter as you type, as telescope does.** The model and session pickers have a query row under the title: `> query`, and how many items match against the right edge. Typing narrows the list by fuzzy matching (`fuzzy.rs`, nucleo, smart case, words in any order) and highlights the best match; the matched characters are bold and underlined. A model matches by its id and name, a session by its title and directory, or by its id: a query that is a whole session id (as `/copy-id`, `nth session list` and notices show it, any case, hyphens or not), or at least 8 of its leading hex digits, shows the sessions whose id it is or starts with, newest first, with nothing marked; one that names no session is matched fuzzily as any other, so a number typed to find a title still finds it. The session picker's hint reads `filter by title, place, id`. Tab there switches between all sessions, which it opens on, and only this repository's: those with the same main checkout, so sessions in its worktrees count, deleted ones too; outside git, those of the same directory. The title then reads `resume · this repo`, the count is of the sessions in scope, and the query (an id too) finds only those. The query stays on a switch, and so does the highlighted session while it is still listed. A paste goes into either picker's query, line breaks dropped. Subagents' sessions are not saved, so only main sessions are listed or found. Backspace widens the list again; ctrl+c clears the query, then closes. With an empty query the list keeps its own order: the listing's for models, newest first for sessions.
- **One input panel at a time.** Opening one replaces the prompt; finishing or `esc` returns to the prompt. The prompt keeps its text while hidden.
- **Keys go to the input panel first.** It handles what it knows and passes the rest on to app-level keys: content scrolling, tab switching and quit.

| Input panel    | Height   | Opens on          | Returns on         |
| -------------- | -------- | ----------------- | ------------------ |
| Prompt         | 4        | default           | —                  |
| Model picker   | ≤16      | `/models`, ctrl+m | esc, ctrl+m        |
| Agent picker   | ≤16      | `/agents`, ctrl+a | enter, esc, ctrl+a |
| Profile picker | ≤16      | `/profiles`       | enter, esc         |
| Session picker | ≤16      | `/resume`         | enter, esc         |
| Question       | per call | the agent asks    | answer, esc        |
| Settings       | 3        | `/settings`       | esc                |

## Input panel style

Every input panel has the same shape, so a new one reads as the same kind of thing as the prompt. In code this is `theme::panel_title` and `theme::panel_row` in `crates/nth-tui/src/theme.rs`; build a new panel from those.

```
▎ switch model  plan · act · subagent · clerk  tab target · type to filter · ↑↓ model · ←→ effort · enter · esc
▎ >                                                                    3/3
▎   opencode/kimi      Kimi     256k ctx ·   8k out
▎ → openrouter/glm   ✓ GLM 5.3    1M ctx · 128k out  ◂ high    ▸
▎   openrouter/plain   Plain     32k ctx ·  32k out
```

With models from more than one provider, the picker shows ids with their `provider/` prefix in one list; with one, without it. A provider that could not be listed is one red `✗ OpenRouter: 401 …` row after the models. The context and output counts are right-aligned in their own columns, so `ctx` and `out` sit on one column in every row, and the effort toggle follows the limits at a fixed column, its name padded, so the arrows stay put while the effort changes.

- **No border, default background.** The panel stands out by its bar, not by a box or a fill.
- **One accent colour.** The bar `▎` runs down every row in it, and the top row holds the panel's title or label in it too. The title is plain, not bold, so the content stays the loudest thing.
- **Content under the title.** Each row starts after the bar. A highlighted item is bold magenta (`theme::pick`), the same as in the completion popup.

| Panel        | Accent                                                                                            | Title                                                                                                                   |
| ------------ | ------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| Prompt       | the mode's colour: blue for plan, magenta for act; yellow for a command; cyan on a subagent's tab | the mode label (`cmd` for a command, the agent's name on a subagent's tab), or the spinner, then the model it runs with |
| Model picker | magenta                                                                                           | `switch model`                                                                                                          |
| Question     | cyan                                                                                              | `question`, or a tab per question                                                                                       |
| Settings     | magenta                                                                                           | `settings`                                                                                                              |

## Prompt

Modelled on opencode's prompt, in the [input panel style](#input-panel-style).

```
▎ plan · opencode/glm-5.3 · go
▎ add retry to the fetch client, and
▎ back off with jitter█
▎
```

- **Shape.** 4 rows: the mode and model label, then three rows of text. Text wraps at the full width and scrolls to keep the cursor in view.
- **Mode label.** The top row shows the mode in lower case: `plan` or `act`. A new chat starts in plan, or in `[mode] default` from the config; a resumed session in the mode it was left in.
- **Runs with.** After the mode, the model the next turn runs with: a dim `·` between them, the model's `provider/` prefix in bright white, the id in blue, and the effort after another `·` unless it is the default, as `▎ act  · opencode/glm-5.3 · high`. The active profile's name follows the effort, ` · go`, while both modes still run that profile's llms; picking a model leaves the profile for both, which hides the name until ctrl+p puts the profile back. The mode field is always 4 columns wide, so `plan`, `act` and the spinner never move what follows; a bare model id (an old session) shows whole, with no provider. `cmd` and an agent's name show no model: a command runs without one, and a subagent runs its own.
- **Switching modes.** Tab and shift+Tab at the prompt switch between plan and act. Each mode keeps its own model and effort, from the active profile's `plan` and `act` tables in the config, and the model picker changes the current mode's unless Tab in it picks another target. A running turn keeps its mode and model; the next one runs in the new one.
- **Profiles.** A new chat starts on the first `[[profiles]]` in the config, and both modes run the config's `model` with the default effort when there are none. ctrl+p moves to the next profile: both modes and the subagents take its models and efforts (the subagents' `[profiles.subagent]`, with no model there they run on the mode's; the clerk's `[profiles.clerk]`, with no model there it runs on the subagents'), the label names it, the status bar says `Profile set to <name>`, and after the last it wraps to the first. One whose provider has no key set is skipped, which the status bar says. A model picked in the model picker leaves the profile for both modes — the name leaves the label — and the next ctrl+p restores the same profile before cycling moves on.
- **Profile picker.** `/profiles` opens a searchable table of configured profiles with columns for plan, act, subagent and clerk models and efforts, including inherited slots. The current profile is marked; unavailable profiles remain visible with their reason. Left and right select which slot is shown in the detail row. Enter selects an available profile, and Esc closes the picker. ctrl+p still cycles profiles.
- **Primary agents.** `/agents` or ctrl+a swaps in a picker over the prompt, titled `run as`; ctrl+a closes it again. It lists plan and act first, then the primary agents (`mode: primary` or `all` in an agent file, not opencode's `hidden` ones), each with its description, filtered as you type; a ✓ marks what runs now. Enter on an agent runs later turns as it in place of the mode: its prompt replaces the model's persona, it gets only the tools it allows, it writes as act does, and the label reads its name in green, as `▎ research · opencode/glm-5.3`. It runs on what it was last picked in this run, else its own `model`, else act's; the model picker opens on an `agent` target while it runs. Tab goes back to the mode it ran in place of (Tab again switches modes as ever), and so does picking plan or act. A resumed session goes on as the agent it was left running as, or in its mode when that agent is gone. The model is told when it enters or leaves an agent mid-conversation.
- **Review agent.** The built-in `review` agent is available in the picker and as `@review`. It inspects the requested changes and reports actionable findings without fixing them; absent a specified scope, it reviews staged, unstaged and untracked changes.
- **Plan mode.** The model may write only its plan file, `.nth/plans/<session>.md`; write, edit and apply_patch refuse any other path. Bash is not restricted, as in opencode, but the reminder the model gets on entering plan mode forbids changing anything with it. Switching to act tells the model so and points it at the plan file.
- **Mode colour.** The bar and the mode label share one colour per mode: plan is blue, act is magenta. The typed text is the default fg.
- **Commands.** `!` typed at the very start of the prompt makes it a command, as in opencode: the `!` is not kept, the label reads `cmd` and the bar turns yellow, and the placeholder becomes "Run a command.". Esc, ctrl+c on an empty prompt, or Backspace at the start goes back to the mode; Tab does nothing meanwhile. Enter runs the text with bash in the session's directory, with no timeout, and the model does not answer. The chat shows it as a bash row with its output, and the session keeps it the way opencode does: a user message saying the user ran a tool, then a bash call with its result, so the model sees it next turn. It runs like a turn: the spinner shows, Esc kills it, and a command sent while a turn runs is queued like a prompt. Prompt history keeps it with its `!`, and recalling it comes back as a command.
- **Placeholder.** "Ask anything." in dim when the prompt is empty.
- **Completion popup.** Sits right above the cursor's row, lined up with the `/` or `@` it completes, and moves left when it would run off the right edge.
- **Agents and files.** `@` starting a word lists the agents whose name starts with what follows (not opencode's `hidden` ones, and none on a subagent's tab), `@explore` with the first line of its description, then the files under the working directory that fuzzy-match it, and the files under a directory added with `/add-dir` after them, by absolute path, at most 8 rows in all; a query with a `/` in it is a path and lists files only. Ctrl+N or Enter fills in `@name `. Sent, `@explore` tells the model to call the task tool with that agent, as in opencode: you pick the agent, the model writes the task. The chat shows the prompt as typed; a word that is also a file under the working directory is the file.
- **Skills as commands.** `/` lists nth's commands first, then every skill, at most 10 rows; typing narrows them. A skill's row shows the first line of its description. Ctrl+N or Enter fills in `/name ` for the arguments, and Enter on a fully typed `/name [args]` runs it. The chat shows the command as typed; the model gets the skill's body with `$1`…`$N` and `$ARGUMENTS` filled in, `` !`cmd` `` replaced by the command's output and `@path` files attached. A skill named like a command is hidden behind the command.
- **Added directories.** `/add-dir <dir>` adds a working directory to the session, as Claude Code's does: the path expanded (`~`, or against the working directory) and canonicalized, and only when it names a directory that is not inside the working directory or one already added, nor around one. Typing after `/add-dir ` completes to the directories under the one being typed, symlinked ones too; Ctrl+N fills the highlighted one in over the whole argument, and so does Enter until the argument is a directory ending in `/`, when it runs the command, so Enter on `/add-dir ` or `/add-dir ~` walks down rather than adding the working or the home directory. `/add-dir` with nothing says how it is used. Their names show in the status bar's widget area; their files list in `@` (20,000 in all, the working directory's first), and the model and its subagents are told of them in their system prompts and may read and edit them by absolute path. They are saved with the session at once and kept by `/clear` and `/resume`, as the working directory is.
- **History.** Up and Down recall sent prompts, newest first, and Down past the newest gives back what was being typed. An edited recalled prompt is never replaced: Up and Down do nothing until it is sent or cleared. The last 100 prompts are kept across runs in `$XDG_DATA_HOME/nth/prompt-history.jsonl`, one JSON string per line. Builtin commands are not recorded.
- **External editor.** ctrl+g opens the prompt in `$VISUAL`, else `$EDITOR`, else vi, as the plan does on its tab. The text you save and quit comes back into the prompt; an empty prompt opens an empty buffer. Saving with no change or quitting with an error (vim's `:cq`) leaves the prompt as it was, the latter with a hint. While the plan tab shows, ctrl+g edits the plan, not the prompt (see [Plan](#plan)).
- **Suspending.** ctrl+z, whatever panel is open, gives the terminal back as it was before nth started and stops nth's job, as ctrl+z stops a program that does not read keys itself: `jobs` lists it as stopped, and `fg` brings it back redrawn with the same panel open. Nothing of nth runs while it is stopped, a turn included; the turn carries on after `fg`, but the clock kept going, so after a long stop a running bash call or the provider's stream may time out right after `fg`. Where no shell can continue it (a terminal started on nth alone), the system ignores the stop and nth just redraws.

**While a turn runs**

The mode label is replaced by a braille spinner in the same mode colour; the model stays after it. Its frames are the `waverows` spinner, copied into nth: 16 frames, 4 characters wide, at 80 ms a frame.

```
⠖⠉⠉⠑ ⡠⠖⠉⠉ ⣠⡠⠖⠉ ⣄⣠⡠⠖ ⠢⣄⣠⡠ ⠙⠢⣄⣠ ⠉⠙⠢⣄ ⠊⠉⠙⠢ ⠜⠊⠉⠙ ⡤⠜⠊⠉ ⣀⡤⠜⠊ ⢤⣀⡤⠜ ⠣⢤⣀⡤ ⠑⠣⢤⣀ ⠉⠑⠣⢤ ⠋⠉⠑⠣
```

```
▎ ⣄⣠⡠⠖ · opencode/glm-5.3                            esc to cancel
▎ add retry to the fetch client
▎
▎
```

The bar keeps the mode colour. Enter still sends, and a plain prompt does not wait for the turn to end: the turn picks it up at its next step, skipping the tool calls it was about to run — they show as interrupted, like an Esc'd one — and the model hears your message at its next step. A reply without tool calls finishes first, and the prompt then runs as its own turn, ahead of anything that queued after it. A `!` command, `/approve`, plan edits and a `/skill` still wait for the turn to end well, as does a prompt sent while one of those already waits, while a command runs, or after Tab or the model picker changed what the next turn runs with. After Esc or a failed turn, what the turn had not picked up is not sent; it goes back into the prompt, ahead of what is typed, separated by blank lines. Esc before the model answered (no text and no tool call yet; thinking does not count) also takes back the prompt that started the turn, as opencode does, since the likeliest reason to stop that early is to reword it: it leaves the session's history and the chat, goes into the prompt first, ahead of the rest and of what is typed, and the status bar says `prompt returned to the input`. Notices that went with it stay in the history and join the next prompt. A `/skill` run, `/approve`, plan edits, a turn for notices alone and a turn that compacted keep their prompt, and so does quitting mid-turn, so `nth -c` continues it; `nth run` keeps it too. A dim "esc to cancel" sits against the right edge of the label row. When the turn ends, the mode label comes back and the hint goes.

**Quitting mid-turn.** ctrl+c on an empty prompt (or `/exit`) while a turn runs only warns on the status bar: `turn running · ctrl+c again to quit`, counted with the monitors and subagents. The second ctrl+c stops the turn as Esc does, with `stopping the turn…` as the hint, and waits up to five seconds for it to end and save, every call it was running answered as interrupted, so `nth -c` continues from there. A turn that will not stop in time is dropped, and once the terminal is back nth says the session was last saved after its previous turn.

The spinner runs for the whole turn: thinking, writing and tool calls. What exactly the turn is doing shows in the chat.

## Question

The question tool lets the model stop mid-turn and ask you something, as Claude Code's AskUserQuestion does. One call asks 1 to 4 questions. Each has 2 to 4 options, picks one or any number of them, and can give every option a one-line description and a multi-line preview. Every question also gets an open field for your own answer, so the model never adds an "Other" option itself.

The panel is cyan, the model answer's colour, because this is the model talking to you.

**One question, one choice**

```
▎ question                                   ↑↓ · 1-4 · enter · esc
▎ Which auth method should the client use?
▎ → 1. OAuth (Recommended)   Standard, works with SSO
▎   2. API key               Simplest; one secret per user
▎   3. mTLS                  Strongest, needs client certs
▎   4. Type your own answer…
```

- **Title row.** `question` in cyan, the keys dim against the right edge, dropped when the row is too narrow, as in the model picker.
- **Question.** Default fg, wrapped, at most 3 rows.
- **Options.** A number, then the label in blue, as model ids are in the model picker. The highlighted one has `→` and is bold magenta (`theme::pick`). The description is dim, in one column after the longest label, and is cut with `…` when it does not fit. Once a one-choice question is answered, a green `✓` follows the chosen label, so it still shows when you come back to its tab.
- **Open field.** Always the last row. Highlighting it and typing writes straight into it, with no separate edit mode; typing a letter on an option jumps there and starts your answer. "Type your own answer…" is the dim placeholder.
- **Answering.** Enter on an option, or on an open field with text, answers. A lone one-choice question is sent right away.

**Any number of choices**

```
▎ question                              ↑↓ · space toggle · enter · esc
▎ Which checks should run before commit?
▎ → [x] 1. fmt        cargo fmt --check
▎   [x] 2. clippy     -D warnings
▎   [ ] 3. test       the whole workspace
▎   [ ] 4. Type your own answer…
```

`[x]` and `[ ]` sit in front of the number. Space or the number toggles an option, the open field counts as ticked once it has text, and Enter moves on.

**Previews**

An option can also carry a `preview`: several lines of text, such as an ASCII mockup of a layout, a code snippet or a config, for when the choice is easier to see than to describe. When any option of the question has one, the panel splits in two, and the right side shows the highlighted option's preview, then its description under it. Moving the highlight swaps what the right side shows.

```
▎ question                                         ↑↓ · 1-3 · enter · esc
▎ Which layout for the status bar?
▎ → 1. Two lines     │ ┌──────────────────────────┐
▎   2. One line      │ │ ~/repos/nth              │
▎   3. Type your…    │ │ git · main +2 *1         │
▎                    │ └──────────────────────────┘
▎                    │ Room for git on its own row
```

- **Left: the options.** Numbers and labels as above, without the description column, which moves to the right side. The column is as wide as the longest label, at most 40% of the panel; longer labels are cut with `…`.
- **The rule.** A dim `│` between the sides, down every row under the question. It is the only divider line in nth: two columns of free text, one of them ASCII art, need something to keep them apart.
- **Right: the preview.** Shown as written, in the default fg, never wrapped, so a mockup keeps its shape; lines too long for the side are cut. The description follows on the next row, dim and wrapped.
- **Nothing to show.** An option without a preview shows only its description, and the open field shows nothing.
- **Height.** The tallest preview plus its description counts towards the panel's height alongside the options, still within half the terminal. A preview taller than that is cut at the bottom.

**Several questions**

```
▎ ☒ Auth   ☐ Checks   ✓ Submit       tab question · ↑↓ · space toggle · enter · esc
▎ Which checks should run before commit?
▎ → [x] 1. fmt        cargo fmt --check
```

- **Tab row.** Replaces the title: each question's short header, `☒` once it is answered and `☐` before, the current one bold magenta. Tab and shift+Tab move between them, and so do ←→ except while the open field is highlighted, where they move the cursor. Answering one moves to the next unanswered one.
- **Submit.** The last tab reviews every answer before they go. Enter sends them; an unanswered question shows in yellow, and Enter waits until there are none.

```
▎ ☒ Auth   ☒ Checks   ✓ Submit                          enter send · esc
▎ Auth    OAuth (Recommended)
▎ Checks  fmt, clippy, "and a doc check"
```

**Height.** Set once, when the panel opens: the title row plus the tallest question with its options and open field, or its tallest preview, at most half the terminal; past that the options scroll. It stays fixed while open, like every input panel, so moving between questions never makes the layout jump.

**In the chat.** The call's row is `? question  Auth, Checks`, with the dim icon while you answer. It stays one row once answered, like skill: the answers are for the model.

**Several at once.** Tool calls run in parallel, so two can ask together; the second waits until the first is answered or declined. A question that arrives while another panel is open (a picker, settings, search) waits too, until you close that panel, so keys meant for it never answer the question; the chat tab is magenta meanwhile. When the turn ends, any question still open or waiting goes with it.

**Esc.** Declines: the panel goes, the prompt comes back with its text, and the model reads that you declined and carries on. Esc at the prompt cancels the turn, as it always does.

## Settings

Opened with `/settings`. What the chats show, for this run of nth only: a change is never written to the config or the saved session, and the next nth starts with everything on.

```
▎ settings                   ↑↓ setting · enter toggle · esc
▎ → [x] thinking     the model's reasoning under ∴
▎   [ ] tool output  what each tool call returned
```

- **Toggles.** ↑↓ move, Enter or Space flips the highlighted one, Esc goes back to the prompt with its text kept. A change shows in the chat behind the panel at once.
- **Thinking.** Off, a reasoning entry is only its `∴ thought · 2.1s` line, without the text under it.
- **Tool output.** Off, a tool call is only its row, with any format note and language server errors under it, without what it returned.
- **Every chat.** Both apply to the main chat and every subagent's tab, and stay through `/clear` and `/resume`.

## Keymaps

`/keymaps` opens a read-only keyboard reference tab, titled `KEYBOARD REFERENCE · scroll to browse · ctrl+q closes this tab`. Its bindings are grouped by where they apply — content tabs, anywhere (ctrl+z), the normal prompt and the mouse — and it scrolls like the other content tabs. ctrl+q or `/close` closes it.

## Status bar

Fixed at 2 lines, always visible below every input panel, without borders. Four areas keep session, repository, hint and auxiliary information apart. Each row allocates space to its left area first, with a one-column gap before the right area; the right area is clipped first on narrow terminals.

```
 ~/repos/nth 24m ◘ 42% $0.38                 git · fix-auth #123 +3 *4
 > 2 queued · fix the failing test             + docs, hoodrich  ● lsp ◇
```

**Session section: top left**

The working directory in magenta, with home written as `~`, then session age, context used and session cost. The model and effort the next turn runs with sit on the prompt's label row.

Colours here are the terminal's standard colours; see [Colours](#colours). Purple in the starship config is magenta.

| Part    | Shows                                                                                                                    | Colour                                       |
| ------- | ------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------- |
| Place   | The working directory, with home written as `~`                                                                          | magenta                                      |
| Time    | How long the session has run, from its creation: `24m`, then `1h32m`, and `2d3h` past a day                              | ANSI white (`Color::Gray`), not bright white |
| Context | Context used as a percentage of the model's window behind `◘`: `42%`, rounded to the nearest percent, capped at 100%     | white, yellow, magenta                       |
| Spent   | What the session spent, subagents included: its price at the catalogue's rates, `$3.10`; nothing while no price is known | yellow                                       |

The context figure shows `◘ 0%` until the first turn reports usage, and is hidden when the model's context window is unknown. It is rounded to the nearest percent and capped at 100%, and turns yellow at 50% and magenta at 80%. What the session spent shows from the first reported usage on. The price is a list-price estimate from models.dev, whatever the plan bills, and ends in `+` when some model had no price; it is left out when none had one. The time counts from the session's creation (`created_at`), so a resumed session carries on from where it left off and shows days when it is old, while `/clear` starts it over; it updates at each whole minute even when nothing else happens.

**Repository section: top right**

Prefixed with a bright white `git · ` and the current branch in green, then the parts of starship's `git_status`, in its order. Each part shows only when its count is non-zero, and the whole section is hidden outside a git repo.

| Part                                   | Mark  | Colour  |
| -------------------------------------- | ----- | ------- |
| Conflicted                             | `=`   | red     |
| Ahead                                  | `+N`  | yellow  |
| Behind                                 | `-N`  | yellow  |
| Diverged, in place of ahead and behind | `⇕`   | white   |
| Modified                               | `*N`  | magenta |
| Renamed                                | `» N` | yellow  |
| Deleted                                | `✘ N` | red     |
| Staged                                 | `✚ N` | blue    |
| Untracked                              | `? N` | white   |
| Stashed                                | `$`   | white   |

The marks are starship's defaults, except where the counts' `+N` and `*N` would clash. Conflicts are red rather than the default colour, because they block a commit and should be the first thing you notice.

The status comes from one `git status --porcelain=v2 --branch` plus a stash check. It is refreshed at start-up, after every tool call that can write, and at the end of each turn, off the async runtime.

**The branch's pull request**

After the branch, when the branch has one, the pull request's `#N` in yellow: a left click opens the PR in the browser, with `opened <url>` on line 2 as a hint. A right click on the working directory copies its full path, and one on the branch copies its name, with `copied` on line 2. Each of them turns white while the pointer is over it. It shows whichever state the PR is in — open, merged or closed — and no link while the branch has none or the forge's tool cannot find it.

Which tool is asked is decided by where `origin` points: `gh pr view` on a GitHub remote (github.com, or an instance under it), `tea pr list` on any other, matched to the branch. The check runs at start-up, at the end of each turn and when the session moves, not after every write, since it goes over the network; no PR found by either is no error — there is simply no link. When the line is too narrow the link is cut with the rest of the right side, and cut off it is not clickable.

**Hint area: bottom left**

A hint, a word on what the last key or click did or did not do (`copied`, `no plan to approve`), in yellow. It comes in as a wave so it catches the eye: over 640ms (eight ticks) a reversed head, black on yellow and two cells wide, runs left to right, the cells ahead of it still blank and those behind it plain, so the hint is typed in. It goes at the next key, at once, or after a second, when the same head runs across again and wipes it out behind it.

Otherwise, while prompts wait — queued behind the turn, on their way into it, or waiting for a save — `> N queued · ` and the first line of the next one, in white. Blank otherwise.

**Widget area: bottom right**

Conditional widgets appear in order: extra directories, language-server health, then the Curio shortcut. Each is hidden when unavailable.

- **Extra directories.** `+ docs, hoodrich`: a plain `+`, magenta names and neutral punctuation. Duplicate basenames use the shortest distinguishing path suffix. Names fit whole within the available widget space, reserving room for LSP and Curio; `+N` counts omitted directories. An individually overlong name is shortened with an ellipsis when possible, preserving the overflow count. These names have no click action.
- **Language servers.** `● lsp`, lowercase and without a count, appears once any server exists. Its dot reflects the worst state across all clients and roots: broken red, otherwise starting yellow, otherwise connected green. Servers start on the first read or write of a file they cover; Diagnostics gives their per-process and per-agent usage. Formatters are not shown here; `nth formatters` lists them.
- **Curio.** A cyan `◇` appears when a Curio is available; left click opens the latest one, and hover gives the existing link feedback.

Fully clipped pointer targets are inactive. The working directory and branch remain right-click copy targets, and the PR remains a left-click target on the first row.

## Icons

Every icon comes from nth-icons, for the TUI and the CLI alike: the glyphs this document shows, Unicode any font has, each one column wide. Separators (`·`), ellipses, the block bar, the spinner and the usage bars are not icons and stay as they are.

## Colours

Every colour is one of the terminal's 16 standard colours, so the terminal theme decides how it looks. nth never sets a colour of its own.

| Name in this doc | Terminal colour | Used for                                                              |
| ---------------- | --------------- | --------------------------------------------------------------------- |
| red              | red             | path, deleted, conflicted, errors                                     |
| green            | green           | branch, your messages, success                                        |
| yellow, orange   | yellow          | ahead, behind, renamed, interrupted                                   |
| blue             | blue            | model, plan mode, staged, model answer bar                            |
| magenta, purple  | magenta         | act mode, model picker, highlighted items, modified, status bar place |
| cyan             | cyan            | tool names, tool call and output bar                                  |
| white            | white           | context percentage, untracked, stashed                                |
| bright white     | bright white    | the `git · ` prefix and the provider in the prompt's label            |

Orange is not a standard terminal colour, so it means yellow.

This doc's white is the terminal's ANSI white, `Color::Gray` in ratatui; bright white is `Color::White`.
