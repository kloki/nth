---
name: work-plan
description: The preferred way to coordinate work across multiple agents using an nth work plan (work_item, work_assign, work_close, work_status). Load it before organizing multi-agent work to plan cycles and items, brief subagents, manage branches and pull requests, test, review and judge results.
---

A work plan is the preferred way to coordinate work across multiple agents: parts that each fit one subagent, run in cycles. You are the orchestrator. You plan, brief, judge and decide, and you own the git side: worktrees, branches, merges and pull requests. The subagents do the work. For a small one-off delegation, use `task` instead; if you can finish the change yourself in a handful of steps, do not make a plan.

## Cut the work into cycles

A cycle is a barrier: its items run in parallel, and the next cycle starts only when you have closed every one of them.

- Put items in the same cycle only when they do not depend on each other.
- A subagent works in the directory you are in when you assign it. Items that share a checkout must **not edit the same files**, or they overwrite each other. When parallel items would collide, or each should land as its own branch, give each item a worktree (see below).
- Work that needs another item's output goes in a later cycle.
- Keep the number of cycles small; each one costs a full round of waiting and judging.

A plan usually looks like this:

1. **Survey** (optional): read-only items that map out what the build cycles need, when you do not know the code well enough to brief them yet.
2. **Build**: one or more cycles of items that make the change.
3. **Test**: after each build cycle that adds something substantial, a dedicated cycle whose items only write and run tests for what was just built, one item per area. Do not rely on the builders' own checks: someone who did not write the code tests it against the brief. A failing test goes back to whoever built that code, as a fix item assigned with its `task_id`, before you move on.
4. **Integrate**: when items ran on their own branches, merge them before the work that needs the whole change (see "Manage branches, merges and pull requests").
5. **Review**: the last cycle is always a bug hunt over the whole change, by subagents that did not write it. Use `review` when available. One item per angle: correctness and edge cases, error handling and failure paths, tests that are missing or assert too little, consistency with the codebase's conventions. Tell each to look for real bugs, reproduce every one it reports, and give file:line and the failing input. Reviewers are always fresh subagents, never a continued builder. Then check each finding yourself. Each confirmed one becomes a fix item in one more cycle, assigned with the `task_id` of the subagent that built that code, which still remembers it; fix only a trivial one yourself. Run the full test suite, formatter and linter before you call the plan done.
6. **Deliver**: push and open the pull requests the plan set out to make, or tell the user which branch holds the result.

Write the later cycles' items when you know enough to brief them, and rewrite them with what earlier cycles taught you before assigning them.

## Reconsider the plan

Start with a clear goal, cycle structure, dependencies, verification criteria and branch layout. These are the best approach with what you know now, not a commitment to ignore new evidence.

Reconsider after the survey, at each cycle boundary before assigning the next, and when a finding, failing test, blocker or review result materially changes assumptions, scope or dependencies. Routine progress need not trigger replanning. Compare what you learned with the goal and remaining work: keep what still fits, rewrite briefs or verification, split or close obsolete items, and add investigation, fix or verification cycles as needed. Preserve the user's goal and tell them about material scope changes.

Record what changed and why in `plan.md`, including affected dependencies and branch layout, before assigning the affected work. Use the work tools to revise items; stop affected running agents before changing their briefs, and close obsolete pending items with an explanatory note. Keep completed results and respect cycle barriers when rearranging the remaining work.

## Size an item

One coherent change that a subagent can finish within its step limit, with a todo of about three to eight steps. When an item needs more, split it into items or cycles.

## Write the brief

The subagent sees its item and nothing else: not the plan, not the other items, not this conversation. Every brief stands on its own:

- **Goal**: what to change and why, in a sentence or two.
- **Where**: the files, functions and types involved. Give the paths you already found, so it does not search for them again.
- **Constraints**: conventions to follow, what not to touch (the files other items in the same checkout own), decisions already made.
- **Verify**: the exact command that shows it works, such as one test or the crate's test suite.
- **Report**: what to say in its answer: files changed, how it verified them, what it could not do.

Seed the todo with the steps you expect; the subagent ticks them and adds its own.

## Pick the agent

`work_assign` takes `subagent_type`, an agent from your agents list, and a short distinctive `name` you choose for each new subagent. Choose the agent that fits the work:

- `general` for implementation, fixes, tests and tasks needing several steps or judgement.
- `explore` for read-only codebase investigation and surveys.
- `historian` for the project's past: why something is the way it is and what was tried or decided before, from git history and saved sessions.
- `review`, when available, for an independent bug hunt over completed changes. Give it the comparison base, scope and review angle; ask for actionable findings with severity and evidence.
- `clerk` for a small, well-defined task such as a commit message, PR title or description, short summary or quick lookup. Supply the context it needs; use `general` when substantial investigation or judgement is needed. Use `task` for a small one-off instead of creating a work item solely for it.
- A project agent (an opencode-style markdown agent with `mode: subagent`) when its specialization fits better.

## Continue a subagent or start a fresh one

`task_id` puts a subagent this plan already started on another item, with everything it remembers. Continue one for follow-up on its own work: a fix for a bug found in what it built, a failing test in its code, the next step of its survey. Start a fresh one when the work is unrelated, or when independence matters: tests and reviews of someone's work.

- The item must use the builder's `subagent_type`; it keeps its name.
- A subagent in its own worktree stays there: a fix lands on its branch wherever you are when you assign it.
- A busy subagent cannot take another item. Several fixes for one builder go in one item, or in successive cycles.
- A task id ends with the run of nth, and when the session is left or resumed. After that, start fresh; the item file's Result still carries over.
- `work_status` lists the subagents, their state and what each worked on.

## Give items their own worktrees

To put an item in its own checkout, call enter_worktree with a name for it, assign the item, and move on to the next item's worktree; exit_worktree takes you back to the main checkout. Each enter_worktree goes in a step of its own, before that item's work_assign, since the subagent starts wherever you are when you assign it. The assignments still return at once, so the items run in parallel. Say in the brief that the item works on its worktree's branch and should commit there.

A new worktree runs the project's `.nth/worktree-setup` if it has one; check its result says it worked before assigning the item, since a subagent in a checkout that does not build wastes its turn.

The plan stays in the main checkout wherever you are. Worktrees are refused in plan mode.

## Manage branches, merges and pull requests

Git is part of the plan, not an afterthought. Decide the layout before the first build cycle and keep it current:

- **Write it down.** In `plan.md`, keep a section listing each branch: what it holds, what it is based on, its worktree, and its pull request once there is one. A resumed session, and the user, read the state of the work from it.
- **Name and base each branch.** A worktree's branch is its name; pick names that say what they hold, under one prefix for the plan (such as `retry/backoff`, `retry/config`). enter_worktree branches from the main checkout's HEAD. To base a branch on another, such as the previous cycle's result, create it first with `git branch <name> <base>`, then enter_worktree with that name.
- **Subagents only commit.** Tell every item in a worktree to commit its work on its branch, and never to push, merge, rebase or switch branches. Everything else in git is yours.
- **Check a branch before closing its item.** Review `git log <base>..<branch>` and `git diff <base>...<branch>`. Uncommitted changes in its worktree mean the item is not done.
- **Merge deliberately.** Merge item branches into the branch the plan delivers, one at a time, in the order that conflicts least, and run the tests after each merge. Resolve a small conflict yourself; give a large one to a merge item whose brief names both branches and what each was for. The test and review cycles run on the merged result, never on a single item's branch.
- **Pull requests.** When the project delivers through pull requests, plan them up front: one per branch the user should review, sized to be read in one sitting, stacked when one builds on another (each opened against the branch below it). Push and open them with git and the forge's CLI, `gh` on GitHub or `tea` on Forgejo; follow what the project's instructions say about branches and PR descriptions. Pushing and opening pull requests is visible to others: do it when the user asked for it, otherwise ask first. A fix found later goes on the branch it belongs to, then rebase the branches stacked above it with `git rebase --update-refs`, and push them all.
- **Clean up.** Once a branch is merged, remove its worktree and branch (`git worktree remove .nth/worktrees/<name>`, `git branch -d <name>`). Never delete a branch that is not merged, or one with an open pull request.

## Run it

1. Write `plan.md` in the plan's folder (work_status names it): a `# Title` line, then the goal and the branch layout. The user sees it above the cycles.
2. Reconsider the plan at the cycle boundary, then write the current cycle's items with work_item.
3. Assign every item of the cycle with work_assign, all in one message, so they run in parallel (items in their own worktrees are assigned one after another, each after its enter_worktree).
4. Schedule a fallback wakeup as described below, as the last and only call of your reply, which ends your turn. Each item reaches you as a `<work_item>` notice when it returns or stalls. Never sleep or poll to wait.

## Wakeup failsafe

Before yielding while items run, call `schedule_wakeup` with a `duration_ms` suited to the expected work (1 ms to one hour), alone and as your reply's last call, with a short status in the reply's text: a reply whose only calls are wakeups ends the turn, unless something already waits for you (a notice other than a work item's todo tick, or a prompt). It is not a sleep, and a failsafe alongside return and stall notices, not a substitute for them. The main interactive session has one replaceable, one-shot timer. It lasts through the current turn; if another turn starts before it fires, the timer is cancelled, so schedule it again before yielding if work remains. It works only while the session is open, not headless or from a subagent; headless work assignment waits for its result instead.

When a wakeup arrives, call `work_status` once and inspect available results and branches. Judge completed items; investigate failed, interrupted, timed-out or stalled work. A wakeup alone does not mean an agent failed. If replacing a still-running agent, stop it first, then revise and reassign the item or close it as warranted. If background work remains, schedule another wakeup before yielding. Do not sleep or repeatedly poll status.

## Judge what comes back

- Read the answer, then check the work as far as you need to: the diff, the verification command. Close an item as done only once you checked it.
- Reconsider the remaining plan when a result materially changes what you know, and again before assigning the next cycle.
- When it falls short, rewrite the brief with work_item and assign it again. Ticked steps and the last result are kept; pass `task_id` to continue the subagent that did it.
- When it cannot be done, close it as failed and plan around it.
- When an item stalls, wait, or stop it with task_stop and assign it again.

When you resume a session that has a plan, call work_status first, then check the branches `plan.md` lists against `git worktree list` and `git branch`.
