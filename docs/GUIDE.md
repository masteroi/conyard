# Guide: the path of a task

Conyard takes a task from an idea or a GitHub issue to a pull request.
The agent proposes, Conyard decides.
Model text never changes a task's state.
Only checks, diffs, your decisions and recorded events do.

## The whole path

```mermaid
flowchart TD
    idea["Idea: a note, or a proposed task (planned)"] -->|"you approve (planned)"| queue
    issue["Your GitHub issue with a toml contract"] -->|"conyard add --issue N"| queue
    file["A task file"] -->|"conyard add"| queue
    queue["Queue: one SQLite file"]
    queue -->|"conyard work: claim"| claim["Claim: one attempt with a lease"]
    claim --> agent["Agent in the lock, on a clean copy"]
    agent --> checks["Checks: baseline, tests, proof"]
    checks -->|"checks fail"| repair["Repair round"]
    repair --> checks
    checks -->|"proof holds"| proof["Proof: patch and check results"]
    proof -->|"conyard publish, or work --publish"| pr["Pull request"]
    pr --> review["Review: you read it; a model may comment"]
    review -->|"you merge"| merged["Merged"]
    pr -->|"you close it"| rejected["Rejected"]
    queue -->|"conyard cancel"| cancelled["Cancelled"]
    claim -->|"needs an answer"| needsyou["Needs you"]
    checks -->|"stops with no proof"| needsyou
    queue -->|"postponed: waits, still queued"| postponed["Postponed: still queued, with a time"]
    claim -->|"postponed: waits, still queued"| postponed
    postponed -->|"its time has come"| queue
    postponed -->|"eight silent tries"| needsyou
    claim -->|"conyard cancel, also while it runs"| cancelled
    needsyou -->|"conyard retry"| queue
    needsyou -->|"conyard cancel"| cancelled
    pr -->|"conyard sync: GitHub merged"| merged
    pr -->|"conyard sync: GitHub closed"| rejected
```

The `queue` module in `crates/engine/src/queue.rs` is the only place that writes state.
Every step below works today unless it says **planned**.

## The states of a task

`State` in `crates/engine/src/queue.rs` has nine states, with the names it stores.
Every change of state is written by `queue` alone, with an event.

| State | Meaning | What comes next |
|---|---|---|
| `proposed` | Work Conyard suggests itself, **planned**: no command creates such tasks yet. | Only you can move it to `queued` with `conyard retry`. |
| `queued` | Waiting its turn in priority order for `conyard work` to claim it. | `conyard work` claims it when nothing holds it back, or you can `conyard cancel`. |
| `running` | An approved worker is making one attempt with a lease renewed while it runs. | Checks run next. A pause puts it back in `queued`; too many pauses or a question of the agent lead to `needs_you`. You can `conyard cancel`. |
| `checking` | Conyard is proving that attempt's diff with its own checks, not the agent's words. | Proof moves it to `review`; a rejected check sends it back to `running` or to `needs_you`. |
| `review` | The patch is proven and waits for your review, with a pull request when publish ran. | `conyard publish` opens a pull request; `conyard apply` or a merge on GitHub reaches `merged`, and `conyard reject` or a closed pull request reaches `rejected`. |
| `merged` | You accepted the result on GitHub or applied the patch locally. | The task is finished and cannot change state. |
| `rejected` | You turned the result down, or GitHub closed the pull request. | The task is finished, unless you add its GitHub issue again: then the same task goes back to `queued`. |
| `needs_you` | Conyard stopped with one question or reason and waits for you. | `conyard retry` puts it back in `queued`, or `conyard cancel` ends it. |
| `cancelled` | You cancelled the task, also while an attempt was running. | The task is finished, unless you add it again: then the same task goes back to `queued` with the contract given now. |

## 1. Idea

- **Starts:** You run `conyard idea "text"` to save an idea in order.
- **Checks:** An idea is only a note.
  Turning it into a `proposed` task that you approve is **planned**: the state exists, but no command creates such tasks yet.
- **If it fails:** Nothing is queued.
- **See:** [Ideas in COMMANDS.md](COMMANDS.md#conyard-idea).

## 2. Issue with a contract

- **Starts:** You run `conyard add --issue N` on your own open GitHub issue, or `conyard add task.toml` for a local file.
- **Checks:** The issue must be yours, open, and hold a `toml` contract block; the first one counts.
  Priority comes from its P0 to P3 label, or defaults to P2.
  Only that block reaches a worker.
  The same issue number is not added twice, unless it was cancelled or rejected.
- **If it fails:** The command prints why and makes no task.
- **See:** [conyard add](COMMANDS.md#conyard-add), [a wrong path in `paths`](TROUBLESHOOTING.md#a-path-in-paths-is-not-a-valid-pattern).

## 3. Queue

- **Starts:** `add` puts a new task in `queued` and writes an `added` event.
  `conyard work` reads the queue; `--watch` keeps reading, and `--publish` also opens pull requests.
- **Checks:** `queue` checks priority, `after` issues, tasks holding files, worker availability, and limits.
  Only `queue` may change state, and every change writes an event.
- **If it fails:** The task stays in `queued` with a reason and a later time, or goes to `needs_you` when it cannot start.
- **See:** [The board page](BOARD.md#the-board-page), [conyard work](COMMANDS.md#conyard-work), [a card that says it waits](TROUBLESHOOTING.md#a-queued-card-that-says-it-waits), [a task that waits for an issue](TROUBLESHOOTING.md#a-task-waits-for-issue-n).

## 4. Claim

- **Starts:** `conyard work` asks the queue for the next task it may run.
- **Checks:** The queue reads the task, asks whether the base branch can be used, takes the write lock, and checks that the same task, contract and worker are still first.
  For a GitHub issue it also asks whether the issue is still open, and whether another open or merged pull request says that it closes it.
  It then writes one attempt with a lease token, renewed while the attempt runs.
- **If it fails:** A changed queue means a new look.
  A missing base, a closed issue, or another pull request for the same issue goes to `needs_you`.
  A busy worker or limit postpones the task.
- **See:** [conyard work](COMMANDS.md#conyard-work), [The task page](BOARD.md#the-task-page), [a worker that does not answer](TROUBLESHOOTING.md#a-worker-does-not-answer-and-the-task-tries-again-later).

## 5. Agent in the lock

- **Starts:** `run::execute` makes a clean workspace from the project's main branch and starts the approved worker.
  Checks take one of the places that this computer allows at once.
- **Checks:** The contract's `paths`, protected files and the check slot are enforced outside the worker.
  A baseline runs the project's checks on the clean copy first.
  No test names readable, or checks failing before any change, stops the attempt.
- **If it fails:** A time limit, a size limit or a file outside `paths` goes to `needs_you`; a lost connection or a silent worker postpones the attempt back to `queued`.
- **See:** [The checks already fail before any change](TROUBLESHOOTING.md#the-checks-already-fail-before-any-change), [no test names could be read](TROUBLESHOOTING.md#no-test-names-could-be-read), [the agent reached its time limit](TROUBLESHOOTING.md#the-agent-reached-its-time-limit), [a file outside the task's paths](TROUBLESHOOTING.md#a-file-is-outside-the-tasks-paths).

## 6. Checks

- **Starts:** The queue moves the claimed task to `checking` before `verify` runs.
- **Checks:** Only the changed files and exit codes count, never what the agent said.
  Verifier tidies, collects the diff, refuses forbidden files or a leaked login, runs the checks against the baseline, and runs new tests on the old code.
- **If it fails:** Verifier returns a reason and prints `Rejected: ...`, then step 7 starts.
- **See:** [The task page](BOARD.md#the-task-page), [files changed while the checks ran](TROUBLESHOOTING.md#files-of-the-project-changed-while-the-checks-ran), [conyard check](COMMANDS.md#conyard-check).

## 7. Repair round

- **Starts:** A rejected check result sends the same workspace back to the worker with the reason and the tail of the check output.
- **Checks:** After a rejection the same worker gets one more turn in the same workspace, when its session can go on, and `running` is written again before checks run once more.
- **If it fails:** The task goes to `needs_you` with the last reason and the agent's last unchecked words.
- **See:** [The task page](BOARD.md#the-task-page), [the change has too many lines](TROUBLESHOOTING.md#the-change-has-n-lines-the-limit-is-m), [conyard show](COMMANDS.md#conyard-show).

## 8. Proof

- **Starts:** Checks pass and verifier accepts the patch.
- **Checks:** The patch, check output, flags, token counts and seconds are saved in the run folder, and `result.json` records the accepted result.
  The queue moves the task to `review` and records the patch on the attempt.
- **If it fails:** A run that does not pass never reaches `review` and its patch is not offered as a proof.
- **See:** [Ready for you on the board](BOARD.md#the-board-page), [conyard apply](COMMANDS.md#conyard-apply).

## 9. Pull request

- **Starts:** You run `conyard publish 1`, or `conyard work --publish` publishes proven tasks.
- **Checks:** The queue reserves a review slot in the same transaction and takes a publish lock.
  Publishing commits without touching your files, index or branches, pushes a `conyard/<task>-...` branch, and opens a pull request that closes the issue when there is one.
- **If it fails:** Another publisher holds the lock, or GitHub refused the push or PR.
  No pull request is recorded; the command can be repeated.
- **See:** [conyard publish](COMMANDS.md#conyard-publish), [another Conyard is publishing](TROUBLESHOOTING.md#another-conyard-is-publishing-task), [The board page](BOARD.md#the-board-page).

## 10. Review

- **Starts:** You read the pull request and the board.
  You may run `conyard review --watch`, which looks for pull requests with the `ai-review` label and posts findings as a comment.
- **Checks:** `conyard sync` records GitHub's review state on the publication, and `conyard review` writes its own result down as soon as it is posted, unless a newer commit came in; a model review never approves and never changes a task's state.
- **If it fails:** A commit is tried three times with pauses, then skipped until a new commit.
  Findings from a model are only comments on the pull request.
- **See:** [conyard review](COMMANDS.md#conyard-review), [Approved on the board](BOARD.md#the-board-page), [no worker is working](TROUBLESHOOTING.md#no-worker-is-working).

A card with a pull request stands in the column [Code review](BOARD.md#the-board-page) until a reviewer that is on has read its newest commit and GitHub's checks have passed, and then in [Ready for you](BOARD.md#the-board-page). Without a reviewer that is on it goes straight to Ready for you once the checks have passed. A failed check on GitHub moves it to [Needs you](BOARD.md#the-board-page).

## 11. Merge

- **Starts:** You merge the pull request on GitHub, or run `conyard apply 1` to apply the patch locally.
  `conyard sync`, also run by `conyard work --publish`, reads GitHub and calls `decide` for merged or closed pull requests.
- **Checks:** `conyard apply` requires `review` and applies the saved patch with `git apply`.
  `sync` only reports what GitHub already did; tasks waiting on an issue unlock after a merge.
- **If it fails:** `conyard apply` refuses when the patch no longer fits your files and changes nothing.
  Closing the pull request records `rejected`.
- **See:** [conyard sync](COMMANDS.md#conyard-sync), [conyard apply](COMMANDS.md#conyard-apply), [Done on the board](BOARD.md#the-board-page).

## Ways out

- **Needs you:** Conyard stopped with one question or reason.
  Run `conyard retry` to put it back in the queue, or `conyard cancel` to end it.
  See [conyard retry](COMMANDS.md#conyard-retry) and [Needs you on the board](BOARD.md#the-board-page).
- **Rejected:** You turned the result down, or GitHub closed the pull request.
  See [conyard reject](COMMANDS.md#conyard-reject).
- **Cancelled:** You ran `conyard cancel`, also while the task was running.
  See [conyard cancel](COMMANDS.md#conyard-cancel).
- **Postponed:** Not a state; the task stays `queued` with a reason and a `not_before` time, and a `postponed` event is written.
  After eight silent tries it goes to `needs_you` instead.
  See [a worker that does not answer](TROUBLESHOOTING.md#a-worker-does-not-answer-and-the-task-tries-again-later).

## All states of a task

See [The states of a task](#the-states-of-a-task) for every state, what it means and what comes next.

## What does not work yet

The path above works today with the steps you start yourself.
What is **planned** is that these four happen without you.

- A review does not start by itself: `conyard review` works, but you run it, or keep `conyard review --watch` running and set the label (#769).
- Findings do not go back to a worker: they are comments on the pull request and no task or attempt is started from them (#497).
- Nothing merges by itself: only you merge on GitHub or run `conyard apply`; `sync` only records what GitHub did (#498).
- No Linux computer runs it all the time yet: the workflows here only check and label pull requests, and `--watch` commands work only while your own computer runs them (#191).

## For developers

The map of engine and CLI files is in [.conyard/map.md](../.conyard/map.md).
Only the `queue` module writes task state; tests use the fake agent.
