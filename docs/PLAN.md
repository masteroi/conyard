# Conyard plan

Conyard takes a coding task, gives it to the cheapest model likely to finish it, proves the result with checks it runs itself, and opens a pull request. The user reviews and merges.

**One rule above all: the agent proposes, Conyard decides.** A model's claim never changes a task's state. Only exit codes, diffs and recorded events do.

## 1. What success means

Measured on 20 real tasks from real projects, against plain Claude Code with subagents:

| Measure | Target |
|---|---|
| Tasks merged without a rewrite | at least 70% |
| Claude usage per merged task | at least 50% lower |
| Tasks reported as passed that turn out broken | at most 1 in 20 |
| User time per task, write plus review | not higher |

The benchmark's tasks and patches stay outside this public repository; only totals are published. Before it runs, write down what counts as a rewrite and how user time is measured, and charge planning to both sides.

**All four must hold at the end of M3.** If not, stop and keep the simpler setup (one strong model with cheap helpers). Claude usage means the dollar value Claude Code reports, failed attempts and planning included. In M3 "merged" means the user accepted the diff.

Expect the saving to come from cheaper workers and lean launches, not from escalation alone: a published cascade saved 16% of compute at equal quality and took 1.6 to 2 times longer (arXiv 2611.24324).

## 2. Shape

One Rust binary, one SQLite file, one home folder (`~/.conyard`) for this computer, and one `.conyard/` folder inside each project (section 5). No Docker, Postgres, Redis or Node build.

```text
 CLI  ─┐                         ┌─ claude   (small and strong hosted)
 MCP  ─┤→ intake → queue → router ┼─ opencode (cheap hosted)
 Web  ─┤             ▲            └─ opencode → own machine
 Issues┘             │                    │ diff only
        dashboard ← events ← verifier ← clean checkout → pull request
```

- **Claude talks to Conyard through MCP** (`task_add`, `task_status`, `task_result`). This makes it the daily tool: the main session plans, Conyard does the work, and only a short result returns to Claude's context.
- Libraries: tokio, axum, rusqlite, serde, toml, askama, tracing, clap, each added when first needed. Git and GitHub through the `git` and `gh` commands.
- One repository with four packages, so the compiler keeps the borders: `crates/engine` (queue, locks, verifier, workers) uses none of ours, `crates/web` (board, design system) and `crates/tui` (the same board in a terminal) may use the engine, and `crates/cli` is the `conyard` command. A part gets its own repository only when it has its own releases or its own people.
- The web page is server-rendered with server-sent events and a small script.

## 3. A task

A task is a contract. Small models do better with one, and it makes checking possible.

| Field | Meaning |
|---|---|
| goal | One result, one or two sentences |
| done_when | Observable outcome; an acceptance test when possible |
| paths | Files it may change |
| not | What to leave alone |
| kind | code, tests, docs, research |
| bug | Yes for a bug fix: it must add a test that fails on the old code |
| break | For `tests` tasks: the mistake the new tests must catch |
| hard | Yes for design, security, concurrency, unclear bugs |
| can_wait | Yes if hours do not matter: it waits for the local machine or a fresh usage window instead of moving to a paid worker |

Claude writes contracts from a loose request, **planned**: no MCP tool `task_add` exists yet. A task touching more than about 5 files is split first, **planned**: the contract only hints to split it today. Missing `goal` or `done_when` means the task does not start.

### States

```text
proposed → queued → running → checking → publishing → review → merged
              ▲        │          │                       └→ rejected
              └────────┴──────────┘ retry or escalate
any → needs_you   any → cancelled
```

`publishing` in this picture is **planned**: `State` in `crates/engine/src/queue.rs` has no such state, and a task stays in `review` while `publish` pushes, opens and records.

- `proposed` is work Conyard found itself, **planned**: the state exists but nothing creates such tasks yet. **Only the user moves it to `queued`.** Tasks the user or Claude adds start in `queued`. The queue runs by priority.
- Every transition is one database transaction that also writes an event. Only the queue module writes state.
- Every run has an attempt number and a lease, renewed every 10 seconds. A finishing run must present both, or its result is dropped. An expired attempt is first marked dead in the database, then its process group is killed and confirmed gone, and only then may the task run again.
- The exact patch and check results are saved before a task leaves `checking`, so finished work is never paid for twice.
- `needs_you` always carries one plain question or reason.

## 4. Data

- `projects(id, path)`; approvals are in `enabled.json`, tied to the exact project file
- `tasks(id, project_id, source, source_key, contract_json, worker, state, reason, priority, created_at)`, unique `(project_id, source, source_key)`. Adding the same task again returns the existing one. Priority 0 runs first.
- `attempts(id, task_id, n, worker, base_sha, state, lease_token, lease_until, owner_pid, owner_started, session_id, patch_path, stop_reason, tokens_in, tokens_out, cost_usd, started_at, ended_at)`. The agent's processes are listed in a file beside its log, because they change every second.
- `events(id, task_id, attempt_id, at, kind, data)`: append only, feeds the live view
- Later, each when first needed: `checks` (until then in `result.json` and the check logs), `publications(task_id unique, branch, pushed_sha, pr_url, state)`
- `workers(id, cli, model, tier, private_ok, slots, cooling_until, used_json)`

Raw agent output is a file per attempt, `runs/<task>/<n>/events.jsonl`. Keep 30 days. The steps and findings of each code review stand in the database and are removed after the same time, once the task has ended.

### Keys of providers

A user may add keys of model providers for temporary workers (#212).

- **The key itself** lives in the key store of the system. On macOS that is the user's login keychain, written and read with the system's own `security` program. The key goes in through its input, never through its arguments.
- **The database** knows only the name, the provider, the last four characters, dates and limits. Nothing in it is worth stealing.
- **On a server without a key store**, the key is in a file, encrypted with an established library and a new random value for each write. The master key is in a second file that only the user can read. Someone who copies both files has the keys, so backups leave the master key out.
- **No salted hash:** that fits passwords, which are only compared. A key must be readable again.
- **Who reads it:** only Conyard, right before an attempt. The attempt gets the one key of its own provider, as with other logins, and the copy goes away with it. The agent lock forbids `security` and hides the user's folders. The check lock has no network and never gets a key.
- **What stays possible:** another program of the same user could ask the key store too, and a hijacked agent could leak the one key it was lent. So a key should have a limit at its provider, and removing it in Conyard does not cancel it there.

## 5. Project folder

Every project carries its own `.conyard/` folder in its git, so the project can move to another machine or be imported later and any agent has what it needs. Nothing in it may depend on this computer: no absolute paths, logins or secrets.

| Part | Holds |
|---|---|
| `project.toml` | Checks, privacy, protected files, optional tighter limits |
| `map.md` | Structure and where to find things |
| `strategy.md` | How to work here, rules, priorities |
| `knowledge/` | One file per finding, decision or past mistake, naming the files it rests on |
| `playbooks/` | Steps for repeated jobs |
| `tuning.toml` | Summary of results per model and kind of task, so routing experience travels too |
| `local/` | Caches and logs that only make sense on one machine. The only part not in git |

`project.toml` is always read from the project's main branch (GitHub's default branch, for Conyard itself `develop`), never from the agent's copy.

```toml
private = true                     # missing means private; free models need an explicit false
setup  = "..."                      # optional, cached
fix    = ["cargo fmt"]              # tidy commands, approved with the checks
checks = ["python3 -m unittest discover -s tests"]
tests = ["tests/**"]               # new files allowed; existing ones only if the contract names them
test_format = "unittest"           # how to read test names and results
protected = [".github/**", ".conyard/**"]   # never changed by an agent; .conyard/ is always protected
timeout_s = 300
max_diff_lines = 400
max_test_lines = 400               # optional: test files counted apart, so that good tests do not push out the code
keep_builds = ["target"]           # optional: stays between the checks an agent asks for, never for the proof
```

- **`conyard init`** detects languages, tests and checks without AI. Then one approved cheap model drafts `map.md` and `strategy.md`, and the user approves the result: **planned** (#50), no part of it drafts these files today.
- **Importing:** a folder that comes with a project is untrusted, since its checks are commands and its notes go into prompts. Conyard shows the checks and privacy setting and does nothing until the user enables the project. A changed `project.toml` needs approval again (`conyard enable`).
- **Approved models and usage limits live in `~/.conyard/settings.toml`**, on this computer. A project may narrow them, never widen them.
- **Task package:** each task gets only the parts that match its `paths` and `kind`, with a size limit, never the whole folder.
- **Learning:** an agent may only suggest a finding, in its final answer. Conyard scans it for secrets, checks that the named files exist, and adds it as a suggestion. It counts only once the user accepts it.
- **Stale:** each finding stores the hashes of the files it rests on. When they change, it is marked stale and left out of task packages until checked.

This replaces the workbench notes. The context center indexes every project's folder.

## 6. Router

Plain rules in one table, evaluated top to bottom. No model chooses the model.

**Use as little paid usage as possible: local first, then OpenCode, then Claude.** The best fit still wins when a cheap start would only waste a run.

First, who is allowed. These always win:

1. Remove every model not on the approved list: the workers the user chose, each with a tier: local, cheap, small or strong. An unapproved model cannot run, not even as a fallback or a live test. Only the user edits the list. It starts empty, and `conyard setup` adds what the user picks.
2. Private project: remove free hosted models. The local machine is the user's own machine, so it may see private code.
3. Remove workers that failed their last live test, are cooling down or are full.
4. Remove workers past their usage limit. Hosted workers start nothing new at 50% of any usage window; a run already going may finish, but is stopped at 60%.

Then, who is best among those left:

5. The user named a worker: use it. If rules 1 to 4 removed it, go to `needs_you` with the reason; never swap silently.
6. `hard`: the strong hosted model. Starting cheap on hard work wastes time and money.
7. Everything else: the local model. If the local machine is busy or off, a `can_wait` task waits for it. Other tasks go to the cheap hosted model, then the small one.
8. Checks failed: one repair turn in the same session with the failing output. Still failing: a fresh start one step up (local, cheap, strong) with a short note on what failed. A task with a named worker never escalates by itself. After the strong hosted model fails, `needs_you`.

When the limits leave no worker, `can_wait` tasks wait for the window to reset. Others go to `needs_you`, asking whether to wait or go past the limit once.

- Two tasks in one project run together only if their `paths` do not overlap. A result that waits for review holds its files too, because a second change would start from old code. `conyard work --watch --publish` asks GitHub every minute and goes on after a merge.
- Escalate only on hard signals: failed check, empty diff, timeout, loop. Never on model opinion or step count.
- A provider can list a model and still refuse it, for example because of an account's region setting. So each approved worker must pass a tiny live test before it gets work.
- Claude reports its 5-hour and weekly use in every run (`rate_limit_event`), so rule 4 uses real numbers. A provider that reports no usage gets an estimate from counted tokens and an allowance set in `settings.toml`, corrected when a limit error arrives.
- Until the router exists (M3), the first OpenCode worker in `settings.toml` does the work, and a local one that does not answer is skipped. Its address and login go into the CLI's private folder, never between the project's files.
- The local machine counts as busy while it does other heavy work. Conyard never starts the local model server by itself. The local machine only serves the model; the agent and the checks run in a lock on the computer that runs Conyard, with sandbox-exec on macOS and bubblewrap on Linux (`crates/engine/src/locks/macos.rs` and `linux.rs`).
- Each worker gets a tier in `settings.toml` (local, cheap or strong), so these rules also work for people with other models.
- Missing usage numbers count as unknown, not as zero: fall back to our own counts.
- Rule 7 is a starting guess. The benchmark in M3 tests it, and `tuning.toml` keeps it honest per kind of task.

## 7. Running an agent

1. **Baseline first.** Run the checks on the untouched base. If they fail, stop with `needs_you` before spending anything.
2. Give the agent a plain copy of the files in `~/.conyard/work/<task>/<n>/files`. **Git's data stays outside, in a separate folder only Conyard uses**, made with `--no-hardlinks`. Tested: an agent that can edit its copy's git settings can make a plain `git diff` run any program, outside every lock. With separate git data, Conyard collects changes safely, new files included.
3. Launch lean, in its own process group:
   - Claude Code: `claude -p --output-format stream-json --verbose --restricted --tools "Read,Edit,Write,Grep,Glob" --permission-mode dontAsk --strict-mcp-config`, with the check as its one other tool (`conyard-check --mcp`). So its model has no shell and can start nothing. Hooks are off: in testing a project's own hook ran a command on launch. The unmodified program signs in by itself, from a settings folder that belongs only to this worker. Conyard never reads, copies or stores that sign-in, and no variable with an API key reaches the program. A trial, on macOS so far: only tasks that name this worker get it
   - `opencode run --standalone --format json -m M` with a permission file that denies everything not listed
   - The project's own `opencode.json`, `.opencode` and `.claude` are taken out of the agent's copy and put back before the changes are collected, so they cannot load plugins or widen permissions
   - Conyard puts the project's rules (`AGENTS.md`, `CLAUDE.md`) and the task package into the prompt itself; with these options Claude ignored `CLAUDE.md` in testing
   - Never with permission checks switched off. Leaving out user settings also stops the user's own "delegate to agents" rule from starting agents inside agents.
4. **Lock the agent process too** with its own profile: it sees only its files, its own CLI's login and the network. Tested: the small hosted model and the hosted model both finish an edit inside it, while other projects and SSH keys stay unreadable. Pass a clean environment. The agent reaches nothing in `~/.claude`, has private folders for config, state, cache and data, and cannot change its own permissions or programs.
   - **One login, lent:** OpenCode keeps every login and every old session in one database, so the agent never sees it. Conyard copies the one login the model needs into a new database for this attempt, with OpenCode's own `auth export` and `auth import`, through pipes only. The copy has no refresh token, because a copy that renews itself would sign the user out. It is deleted with the attempt.
   - **Few programs:** when the agent is a program of its own, on macOS only the shell, OpenCode, its search tool and `conyard-check` may start. An agent that is a script needs its interpreter, so there the known risky programs and everything in writable folders are blocked instead. On Linux, risky programs and script languages are covered up, but bubblewrap cannot stop a program the agent wrote itself; it stays inside the lock and reaches nothing more than the agent does.
   - **The lent login stays inside:** a change that contains it, plain or as base64, is refused and its patch is not kept, and it is hidden in everything the agent says before that is logged, shown or posted.
   - A hijacked agent could still leak its own files or the lent login over the network, or hide the login in a change in a way that is not recognised; that is the accepted risk, and why outside issue text is not run automatically.
5. The only shell command allowed is `conyard-check`. It asks the service over a local socket to run the project's checks in the stricter, offline lock, because macOS does not allow one lock inside another. One fixed name avoids the denied-command loops we saw. Tested with the small hosted model and the hosted model: the command ran; other commands, files outside the folder and `conyard-check; touch ...` were all denied.
6. Each worker supports `start` and `resume`. Resume is used for the one repair turn. Tested on Claude and OpenCode, inside the lock.
7. Stop on: time limit, cost limit, the same step 3 times, or no output for 3 minutes (10 on the local machine). Interrupt, wait, terminate, kill the whole group.

## 8. Checking the result

When the checks fail on the untouched code they run once more on a new copy of the same code; if the second run passes, tests that gave two different results are taken out of the baseline and named under `shaky` with a flag for the reviewer, while a second failure still asks a person, and both logs are kept.
Before collecting, Conyard runs the project's `fix` commands in the offline lock, so their edits become part of the patch and pass the same rules. In this order, stopping at the first failure:

1. Collect the changes with Conyard's own git data. Reject changes outside `paths`, any `protected` file, existing tests the contract does not name, binaries, links leaving the project, or a diff over the size limit.
2. Apply the patch to a fresh copy of the base commit.
3. Run `checks` in the offline lock.
4. Compare test names and results with the baseline: every test that existed and passed must still exist and pass, and none may be newly skipped. Counting tests is not enough, since two empty tests can replace one good one. The runner's own summary must also be there and fit the names read, because code under test can print result lines and quit. For Python, the checks also run once more with a planted test of a random name that must fail; if they still pass, the output is forged. For cargo a forged summary inside one test program is still possible.
5. Prove new tests mean something. Bug fix: the new test must run and fail on the old code and pass on the new. A test that cannot run there, for example because it uses a function that the fix adds, shows nothing. `tests` task: it must fail when the behaviour named in `done_when` is broken, using the break given in the contract. Without one, the result says "test strength not proven". Every other code task: the new tests run on the old code. One that fails there twice proves the goal. Tests that fail only once, that cannot run there, that also pass there, or that are missing leave it weak on the report card, but do not stop the task. This finds mistakes, not deceit: a test can be written to tell old code from new, so somebody still looks at the tests.
6. Reject when a file of the project was touched while the checks ran, also when its old content is back. Code under test could otherwise change the tests. Files that the checks touch on the untouched code too are left out, and a lock file that a build tool had to update is only flagged.
7. Flag for closer review, without rejecting: new skip markers, hard-coded expected values, deleted code, dependency changes.

A new kind of check starts as such a flag. It may reject work only after real results show it is right, because a hard gate that is wrong blocks good work and invites gaming. When the user keeps making the same review comment, make it a check, not a longer prompt. The agent is told to report a test that looks wrong instead of changing it.

**Load:** all checks on one computer share a few places, held as locked files, so a crash frees them. The usual number is a quarter of the processors. Waiting for a place counts neither as time of the check nor of the agent.

**Sandbox:** macOS `sandbox-exec`. Tested with `crates/engine/src/locks/check.sb`: writing outside, reading logins and other projects, internet and LAN were all blocked. Checks also reach no system service except user and group names, temporary folders and logging, so code under test cannot read the clipboard, and an agent program cannot read it either. The text of a pull request holds only what Conyard recorded: the commands, how they ended and how many tests passed, never their output. A Python app's 103 tests passed at the same speed, and a Rust project built and passed its 6. Apple marks the tool as deprecated, so it sits behind one small interface and a startup self-test, and every system brings its own lock: `crates/engine/src/locks/macos.rs`, and `crates/engine/src/locks/linux.rs` with bubblewrap; if the self-test fails, Conyard refuses to run checks.

What this cannot catch: code that passes and is still wrong. That is why the user reviews every pull request, and why `done_when` should be a test.

## 9. Publishing

- Conyard pushes and opens the pull request; agents never get a GitHub token.
- The branch is `conyard/<task>`. `publishing` is its own state, **planned**: `State` has no such state, and the task stays in `review` while a `publishing` event marks each step. Push, open and record are separate steps, each safe to repeat.
- The commit is made without touching the user's files, index or branches. `conyard work --publish` opens a pull request for every proven task, and `conyard sync` learns what was merged or closed.
- Before making that commit, Conyard fetches the newest `main` and checks the proven patch joined with it on a clean copy; if the check fails or the work is already there, the task stays in review with the reason and no pull request is made.
- **A failed check on GitHub goes back to the worker**, for the projects in `[repairs]` of the settings; without them nothing does. `conyard sync` decides by facts only. The failed job runs once more first. It is no fault of the change when the newest run of this check fails on the newest `main` too, and it stays open when GitHub gives no clear answer: then the task stays in review and says why. Otherwise the same task is queued again with the failing tests and the end of the log, where likely secrets are hidden and everything is marked as data. Only Conyard's own newest commit is repaired, once, and at most `rounds` times for one pull request. A repair must keep every test of the earlier change, passes all checks like any result, and becomes one more commit on the same branch, never with force. A repair that fails leaves the pull request as it was, with the reason.
- The description shows: contract, worker, attempts, checks with real output, cost, flags.
- **At most 5 results of a project wait for review**, or the number `results_waiting` in the settings. Then its other tasks hold, except for a new task that a person starts from a file with `conyard run`. A proven result counts from the start, because it will need a place; a running task does not, so for a while a few more can wait. A pull request is refused only when all places are taken by others, so that proven results cannot keep each other from one. The queue module reserves the slot in the same transaction that starts publishing, so two tasks cannot both take the last one. Teams running agents report review, not coding, as the bottleneck.
- Issues count only when the user's own account opened them and added the `conyard` label. The task is a ```toml block in the issue, the same contract as in a file. Only this block is used; the rest of the text never reaches an agent. Until the label is read automatically, `conyard add --issue N` is the user's approval.

### Reviews by a model

- A maintainer puts the label `ai-review` on a pull request. `conyard review --watch`, on any maintainer's computer and with their own approved model, notices it, reads the change in the agent lock and posts a comment. No machine is shared, and GitHub starts nothing on anyone's computer.
- A large change is read in parts of whole files or hunks. A model on an own machine gets small parts with the code around each change, no tools, and its setting with little thinking when the user has one: on #115 it spent 5 minutes thinking before a needless search. What was not read is said in the review.
- The model can only read and search. It gets no checks, runs no code and never sees a GitHub login.
- A finding counts only with a real line of a changed file and an example of what goes wrong. The rest is dropped and counted.
- **It never approves.** The text of a pull request can talk a model into anything, so its opinion must not open the gate. Approval by a model needs measured results first, and never covers the protected files.

## 10. Restart and sleep

Ctrl-C stops the agent and puts the task back in the queue. On start: mark unfinished attempts `interrupted` when their Conyard is gone, kill any surviving process group even if its leader is gone (checking start times, since ids are reused), save the diff of any leftover work folder next to its log, then delete the folder and requeue. Publishing is repeatable: look for the branch and pull request first, then continue from there. An interruption does not count as a failure, but three on one task means `needs_you`. While work runs on macOS, keep the computer awake with `caffeinate`. Back up the database before every migration.

## 11. Dashboard

The first screen answers three questions: what is running, what needs me, what did it cost. Then the board: tasks in columns by state, ordered by priority, where the user approves, reorders or drops proposed work, **planned**: the board has no such request yet, only retry and cancel. Then a live step view for each run, the diff with check results, and usage per worker. Listens on 127.0.0.1 with a login token and an origin check.

The full design is in [UI.md](UI.md), with a clickable [mockup](ui/mockup.html). Steps 1 to 3 (a board to look at, live updates, the task panel) come before the M3 decision, because they change nothing in how tasks run and the overview is needed now.

## 12. Using it while building it

- `conyard` (stable, port 7700, `~/.conyard`) does daily work. `conyard-dev` (7701, `~/.conyard-dev`) is under development. Separate databases and work folders.
- `conyard promote` installs a build only if CI passed, the self-test passes and one small real task succeeds on dev. It keeps the last 3 binaries and the database backup. `conyard rollback` restores them.
- **Conyard checks itself** with `conyard check`. A lock cannot start inside a lock, so tests that start one are in modules named `needs_lock`: skipped there, run in CI. The files they guard are protected in `.conyard/project.toml`.
- **Live test:** `scripts/live-test.sh` installs the built program in an empty home, sets up a new project and runs whole tasks with the fake agent. CI does this on a fresh Linux machine for every change, and on macOS after a merge, before anything is released.
- Conyard may open pull requests on itself. Changes to `verify`, `router`, the sandbox or CI are always `hard` and flagged.

### Testing only what changed

- A pull request with documents only builds nothing. Anything not on that short list counts as code.
- Libraries come compiled from the last merge. Only merged code may fill this cache.
- A new push stops the run of the old one.
- For code, all tests run. They take well under a minute, and a wrong guess about which tests matter would let a bug through. When that gets slow, split the crate, and test the changed parts and everything that depends on them.
- The same idea belongs in Conyard: while an agent works, `conyard-check` may run only the affected checks, but the final verdict always comes from all of them on a clean copy.

## 13. Versions and milestones

Two versions come first. Each makes one promise, and an issue belongs to it only when the promise fails without it.

| Version | Promise |
|---|---|
| 0.1 | On one computer, Conyard takes a task from an issue to a reviewed pull request, and tells you when something is wrong. |
| 0.2 | Twenty real tasks show in numbers whether Conyard is worth it: **go or stop**, see section 1. |

Linux and Claude as a worker are on trial in 0.1: both work, but the promise does not include them yet.

The milestones below group the work by its part of Conyard. What is in none of the two versions stays there. Each ends with something usable and a check that proves it; for M7 to M11 that check is not decided yet.

| | Builds | Done when |
|---|---|---|
| M0 | Repo, CI (fmt, clippy, tests), self-test for sandbox and CLIs | CI is green; self-test passes on this computer |
| M1 | `project.toml`, `conyard init` without AI, `conyard run`: one task, the hosted model, isolated copy, locked checks, diff | Fixes the planted bug in a Python app; a cheating fake agent is rejected |
| M2 | Conyard checks itself, issue to pull request (a first version, moved here from M4 so Conyard can develop itself), database, queue, attempts, recovery, Claude and local machine workers, project map and task packages | Killing Conyard mid-run loses nothing and leaves no processes |
| M3 | Router, usage tracking, 20-task benchmark from the command line | Numbers for section 1: **go or stop** |
| M4 | MCP for Claude, pull requests, GitHub issues, review limit, saved knowledge, proposed tasks | Claude hands over a task, and it becomes a pull request with evidence |
| M5 | Dashboard, task board, live view | The three questions are answered at a glance |
| M6 | Stable and dev, promote, rollback | Conyard fixes one of its own issues, and a rollback works |
| M7 | Own agent: Conyard works with models directly, without needing another agent program | Not decided yet |
| M8 | Teams of agents: the user sets up a team with roles, and work goes through them | Not decided yet |
| M9 | One service, many machines: one place holds logins, context and the queue; machines and people connect to it | Not decided yet |
| M10 | Home on an always-on machine: all of Conyard runs on one machine that is always on | Not decided yet |
| M11 | Online account: an account holds the settings and connects the machines | Not decided yet |

M7 to M11 come after the first versions. M10 comes before M9, and M9 before M11. When M7 and M8 follow is not decided yet.

**After M6:** Conyard works from the board like a team member, taking tasks in priority order and starting small safe ones alone. Each step up in autonomy is a setting the user can switch per project, from "ask before every start" to "run alone and only ask to merge".

A fake agent (a script that replays recorded output, loops, cheats, hangs or crashes) is built in M1, so nearly all tests run without a model or any cost.

## 14. Risks and early signs

| Risk | Early sign | Answer |
|---|---|---|
| Building it takes longer than it saves | M3 not reached, or numbers miss | Stop rule in section 1 |
| Vague tasks | Many `needs_you` or rejected | Better contracts, not better models |
| Check failures caused by setup | Baselines fail | Fix `.conyard/project.toml` first |
| CLI output changes | Unknown events rise | Pin versions, replay tests, tolerate unknown fields |
| Subscription rules or limits change | Limit errors | Workers are replaceable; use only official CLIs with the user's own login |
| Review pile-up | 5 waiting | Hold new work |

## 15. Not in version 1

Automatic merging, several users, remote access, containers, plugins, model-chosen routing, own coding agent, starting self-found work without approval, other heavy work and special hardware tests as checks.
