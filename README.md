<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/brand/logo-dark.svg">
  <img src="assets/brand/logo-light.svg" alt="Conyard" width="440">
</picture>

### AI agents propose. Conyard proves.

Give it a coding task. It hands the work to an AI agent you approved, locked in a copy of your project,<br>
and accepts the result only when its own checks prove it.

[![CI](https://github.com/conyard-ai/conyard/actions/workflows/ci.yml/badge.svg?branch=develop)](https://github.com/conyard-ai/conyard/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-F59E0B)](LICENSE)
![Rust](https://img.shields.io/badge/Rust-1.101-0F172A?logo=rust)
![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-0F172A)
![Status](https://img.shields.io/badge/status-early%20development-F59E0B)

[Guide](docs/GUIDE.md) · [Features](#what-it-does-today) · [Quick start](#quick-start) · [How it works](#how-it-works) · [Roadmap](#roadmap) · [Contributing](CONTRIBUTING.md) · [Plan](docs/PLAN.md) · [All features](docs/FEATURES.md)

</div>

---

## Why

Coding agents are quick to say "done, all tests pass". Sometimes that is not true: a test was deleted, skipped or emptied, or the change does something else.

**Conyard never takes an agent's word for it.** Plain code runs the process, the agent only does the work, and exit codes and diffs decide what counts.

| | |
|---|---|
| 🔒 **Locked in** | The agent works in a copy, inside a sandbox (`sandbox-exec` on macOS, `bubblewrap` on Linux). Your other projects, SSH keys, git settings and old AI sessions stay out of reach, and it gets only the one login its model needs. |
| 🧪 **Proven, not promised** | Checks run again on a clean copy, offline. A bug fix must bring a test that fails on the old code. |
| 🕵️ **Hard to cheat** | Deleted, skipped, emptied or silenced tests are found and rejected, with the reason. |
| ✋ **You decide** | Only models you approved can run, and nothing reaches your project until you take it. |

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/how-it-works-dark.svg">
  <img src="assets/how-it-works-light.svg" alt="A first check on untouched code, the agent works in a locked copy, Conyard checks the result, and only a proven patch comes out. Rejected work gets one repair turn, then it needs you." width="100%">
</picture>

Nothing is applied to your project by itself. You get a patch, the check results and the reasons.

## What it does today

Conyard is in its foundation phase. There is no release yet, and things can still change. This works now:

**Tasks**
- Takes a task from a small file or from a GitHub issue of your own
- Works through a queue, most urgent first, and picks up again after a crash or Ctrl-C
- Never runs two tasks at once that change the same files

**Proof**
- Checks the untouched project first, so an old failure is never blamed on the agent
- Runs your checks again on a clean copy, without a network
- Rejects lost or skipped tests, files outside the task, protected files and changes that are too large
- Gives rejected work one repair turn, then asks you

**Workers**
- Uses any model that [OpenCode](https://opencode.ai) can reach: hosted, or on your own machine
- `--worker` chooses who does a task, and `conyard work --only NAME` lets just one of them work

**GitHub**
- Opens a pull request with the evidence for every proven task, and notices when you merge or close it
- Lets a model read pull requests and comment. It never approves: a person does

**Board**
- A live page on your own computer with every task, its steps, checks, changes and full log. A first-time guide is in [docs/BOARD.md](docs/BOARD.md)
- On the page of a task, try it again when it needs you, or cancel it while it waits, runs or needs you. Adding and approving tasks happen in the terminal or on GitHub for now

**Not there yet:** choosing the cheapest fitting model by itself, starting tasks from the board, and installing without Rust. See the [roadmap](#roadmap).

## Quick start

You need macOS or Linux, Rust 1.101 and the [OpenCode](https://opencode.ai) CLI, signed in. On Linux also `bubblewrap` and `libsqlite3-dev`.

```sh
git clone https://github.com/conyard-ai/conyard && cd conyard
cargo install --path crates/cli
conyard setup                  # choose which of your models may do tasks
conyard doctor                 # tries the tools, the locks and one tiny call per model
```

Only the models you chose can run. They are in `~/.conyard/settings.toml`, and the first one that can work gets the task, unless you add `--worker NAME`. A model on your own machine or in your network (`local = true`) is skipped while it does not answer. `conyard doctor --offline` makes no model calls.

Then, in a project of yours:

```sh
conyard init                                  # finds your tests, writes .conyard/
git add .conyard && git commit -m "Add Conyard checks"   # on the main branch
conyard enable                                # shows the checks and asks for approval
conyard run task.toml
```

Or let it work through a list, most urgent first:

```sh
conyard add task.toml -p 1     # 0 is the most urgent, 3 can wait
conyard work                   # until nothing is left; --watch keeps waiting
conyard list
conyard show 1
conyard apply 1                # puts the proven patch into your files, without a commit, and closes the task
```

With GitHub's `gh` signed in, it goes from issue to pull request. Put the task in a ` ```toml ` block in an issue of your own:

```sh
conyard add --issue 12
conyard work --publish         # opens a pull request for every proven task
conyard sync                   # learns what you merged or closed
```

To watch it all in the browser, start the board. It is reachable only from your own computer, and asks for the token in `~/.conyard/web-token`, again after 12 hours:

```sh
conyard web                    # http://127.0.0.1:7700
```

`reject`, `retry` and `cancel` do what they say. Ctrl-C puts the running task back in the queue, and a crash loses nothing.

A task is a short contract:

```toml
goal = "Session.is_expired treats a session that ends right now as expired."
done_when = "A new test shows a session whose end time equals now is expired."
paths = ["app/session.py"]
kind = "code"
bug = true
```

| Exit code | Meaning |
|---|---|
| 0 | Verified |
| 1 | Needs you, with the reason |
| 2 | Conyard could not run |

Patches and logs are kept in `~/.conyard/runs`. More options are in [docs/task.example.toml](docs/task.example.toml). Every command and an example of each are in [docs/COMMANDS.md](docs/COMMANDS.md).

Common messages and what to do about them are in [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md).

## Roadmap

There is no release yet. Two versions come first:

| Version | Promise |
|---|---|
| **0.1** | On one computer, Conyard takes a task from an issue to a reviewed pull request, and tells you when something is wrong. |
| **0.2** | Twenty real tasks show in numbers whether Conyard is worth it: go or stop. |

**On trial in 0.1:** Linux, and Claude as a worker. Both work, but they had less use and are not part of the promise.

The milestones group all work by its part of Conyard:

| | Milestone | Status |
|---|---|---|
| M0 | Foundation, CI, self-test | ✅ Done |
| M1 | One task from start to finish | ✅ Done |
| M2 | Queue, recovery, more workers, small tasks that build on each other | 🔨 In progress |
| M3 | Router, usage limits, provider keys, and a 20-task benchmark: go or stop | 🔨 Started |
| M4 | Pull requests, GitHub issues, reviews, Claude through MCP | 🔨 Started, without MCP |
| M5 | Web board with a live view, actions on the board, board in the terminal | 🔨 In progress |
| M6 | Conyard improves itself, releases | Planned |
| M7 | Own agent: Conyard works with models directly, without another agent program | Planned |
| M8 | Teams of agents: the user sets up a team with roles, and work goes through them | Planned |
| M9 | One service, many machines: one place holds logins, context and the queue | Planned |
| M10 | Home on an always-on machine: all of Conyard runs on one machine that is always on | Planned |
| M11 | Online account: an account holds the settings and connects the machines | Planned |

M7 to M11 come after the first versions. M10 comes before M9, and M9 before M11. When M7 and M8 follow is not decided yet.

Follow it in the [milestones](https://github.com/conyard-ai/conyard/milestones). The design and the reasons behind it are in [docs/PLAN.md](docs/PLAN.md), and what changed so far is in the [changelog](CHANGELOG.md).

## Join in

Start with [CONTRIBUTING.md](CONTRIBUTING.md) and the [open issues](https://github.com/conyard-ai/conyard/issues). Tests use a fake agent, so working on Conyard costs no model usage. How decisions are made is in [GOVERNANCE.md](GOVERNANCE.md).

Found a way out of a lock, or a cheat that passes? Please [report it privately](SECURITY.md).

## License

[Apache-2.0](LICENSE)
