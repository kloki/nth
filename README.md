[![demo](https://private-user-images.githubusercontent.com/1433121/715084860-5128cd6c-eb49-4096-a422-6e60d18cca54.gif?jwt=eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJnaXRodWIuY29tIiwiYXVkIjoicmF3LmdpdGh1YnVzZXJjb250ZW50LmNvbSIsImtleSI6ImtleTUiLCJleHAiOjE3OTUzNDk1MzUsIm5iZiI6MTc5NTM0OTIzNSwicGF0aCI6Ii8xNDMzMTIxLzcxNTA4NDg2MC01MTI4Y2Q2Yy1lYjQ5LTQwOTYtYTQyMi02ZTYwZDE4Y2NhNTQuZ2lmP1gtQW16LUFsZ29yaXRobT1BV1M0LUhNQUMtU0hBMjU2JlgtQW16LUNyZWRlbnRpYWw9QUtJQVZDT0RZTFNBNTNQUUs0WkElMkYyMDI2MTEyMiUyRnVzLWVhc3QtMSUyRnMzJTJGYXdzNF9yZXF1ZXN0JlgtQW16LURhdGU9MjAyNjExMjJUMTIwNzE1WiZYLUFtei1FeHBpcmVzPTMwMCZYLUFtei1TaWduYXR1cmU9M2MzNmIzNDgyNzNkMTdjMDkxZTg5YjA3NzRkNDU0M2ZmMzNhYjQyOTE1MWY1OGNlMmJiNTM2NDRhOTk0M2VkNSZYLUFtei1TaWduZWRIZWFkZXJzPWhvc3QmcmVzcG9uc2UtY29udGVudC10eXBlPWltYWdlJTJGZ2lmIn0._zK1Vy_ZeElmU5PKtOmKX4JHQPg09GMS5_VPxDaZ4c0)](https://asciinema.org/a/GRchItxf7PiKr16w)

# nth

> I've asked you for the n-th time!

I wanted to tweak my coding harness more than I could, so I product engineered it myself.

Whenever I did not know what to do, I copied [opencode](https://github.com/anomalyco/opencode). So all props to them.

# Install

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/kloki/nth/releases/latest/download/nth-installer.sh | sh
```

## Optional

`nth` integrates with these tools, and uses them automatically when they are installed:

- [rtk](https://github.com/rtk-ai/rtk) compresses the output of common commands for the model.
- [agent-browser](https://github.com/vercel-labs/agent-browser) drives a browser from the `browser` skill.

# Set up

```
nth init
```

## Setup providers

- Set up a provider in the config. There are examples for opencode go and zen
- Set your API key as an environment variable: `  export OPENCODE_API_KEY=...`

## Setup subscriptions

Only Openai is supported.

- run `nth connect`

# Features

## Tabbed view

- `nth` supports a tabbed view for main chat, plan, subagents, etc w
- The agent is aware of this and can control it
- automatically swap switch to split view if therre is room

## Plan view

- When the plan updates, show a diff view
- Place a comment directly in the plan to be processed
- Finalize with /approve

## Worktree

- `nth` will actually use worktrees when making features
- `/setup-worktrees` to optimize it for your project

## Workplan

- Complete a task in cycles
- The model will dynamically update the plan based on its findings
- `nth` will automatically use it when needed
- Visualize progress on long runnig tasks

## Profiles

- Profiles configure different models for plan/act/subagent
- Defined in your config
- ctrl-p toggles between them

## Curios

- Local version of claude's artifacts
- `curios-design` skill: design guidance adapted from Claude's artifact skills

## Repository data

- All persisted data is stored insided the repository folder. `.nth/`
- Deleted the repository deletes all data
