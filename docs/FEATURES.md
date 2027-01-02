# Features

Other pages in `docs`:

- [COMMANDS.md](COMMANDS.md): How do I call each command, and what does it do?
- [GUIDE.md](GUIDE.md): What happens to a task, step by step, from an idea to a merge?
- [BOARD.md](BOARD.md): What does the local web board show, and how do I use it?
- [SETTINGS.md](SETTINGS.md): Which settings file says what may run and how a project is checked?
- [TROUBLESHOOTING.md](TROUBLESHOOTING.md): What does a common message mean, and what do I do next?
- [task.example.toml](task.example.toml): What does a local task file look like?
- [PLAN.md](PLAN.md): What is Conyard meant to build, and in what order?
- [UI.md](UI.md): How should the board look and behave as it grows?
- [HARNESS.md](HARNESS.md): How will Conyard replace the program that talks to the worker?
- [RELEASING.md](RELEASING.md): How is a release branched, reviewed, merged and tagged?

## Adding tasks

- **Ideas** — Write an idea down in order, or mark it done.
  Command/page: [`conyard idea`](COMMANDS.md#conyard-idea), [`conyard ideas`](COMMANDS.md#conyard-ideas), [Guide §1](GUIDE.md#1-idea).
  Limits: at most 2000 characters; an idea is only a note and never starts a task.

- **Add a task** — Queue a task from a local file or one of your open GitHub issues.
  Command/page: [`conyard add`](COMMANDS.md#conyard-add), [task.example.toml](task.example.toml), [Guide §2](GUIDE.md#2-issue-with-a-contract).
  Limits: priority is P0 to P3, default P2; an issue must be yours, open, and hold a contract; the same issue is not added twice; [a wrong path in `paths`](TROUBLESHOOTING.md#a-path-in-paths-is-not-a-valid-pattern).

- **Queue order** — Take tasks in priority order, held back by `after` issues, file conflicts and worker limits.
  Command/page: [Guide §3](GUIDE.md#3-queue), [a queued card that says it waits](TROUBLESHOOTING.md#a-queued-card-that-says-it-waits).
  Limits: a task that cannot start stays `queued` with a reason and a later time, or goes to `needs_you`.

## Workers

- **Approve workers and store keys** — Choose which workers may run tasks and store their keys hidden.
  Command/page: [`conyard setup`](COMMANDS.md#conyard-setup), [`conyard key`](COMMANDS.md#conyard-key), [Settings](SETTINGS.md).
  Limits: only approved workers run; a key is typed hidden or piped in, never an argument.

- **Check the setup** — Prove the tools, the locks and one tiny live call per approved worker.
  Command/page: [`conyard doctor`](COMMANDS.md#conyard-doctor), [Troubleshooting](TROUBLESHOOTING.md).
  Limits: `--offline` skips the live calls, `--worker` calls only one worker.

- **Set worker limits** — Show one worker and set its switch, end date, request count and token count.
  Command/page: [`conyard worker`](COMMANDS.md#conyard-worker), [Settings](SETTINGS.md).
  Limits: a budget counts the last 30 days; limits stop a new task, not one already running; `--clear` removes all limits.

- **Work through the queue** — Claim tasks most urgent first, one attempt each, and optionally publish what passes.
  Command/page: [`conyard work`](COMMANDS.md#conyard-work), [Guide §4](GUIDE.md#4-claim).
  Limits: `--watch` keeps waiting, `--publish` opens pull requests, `--only` takes one worker; [no worker is working](TROUBLESHOOTING.md#no-worker-is-working).

## Checks and proof

- **Prepare a project** — Write `.conyard/project.toml` for a git project and approve its checks.
  Command/page: [`conyard init`](COMMANDS.md#conyard-init), [`conyard enable`](COMMANDS.md#conyard-enable), [Settings](SETTINGS.md#the-project-file).
  Limits: `init` needs a git project and changes nothing if `.conyard/` exists; `--dry-run` only prints; `enable --yes` approves without asking.

- **Run checks alone** — Run a project's checks in the lock without an agent.
  Command/page: [`conyard check`](COMMANDS.md#conyard-check), [Guide §5](GUIDE.md#5-agent-in-the-lock).
  Limits: uses the project's approved checks; [the checks already fail before any change](TROUBLESHOOTING.md#the-checks-already-fail-before-any-change).

- **Run one task and prove it** — Start an approved worker on a clean copy, check the diff and save the proof.
  Command/page: [`conyard run`](COMMANDS.md#conyard-run), [Guide §5](GUIDE.md#5-agent-in-the-lock), [Guide §8](GUIDE.md#8-proof).
  Limits: the task file must be complete and the worker approved; the task runs at priority 0 and may wait for a file conflict.

- **Check the proof by breaking lines** — Break the changed lines of a proven patch and report what no test noticed.
  Command/page: [`conyard break`](COMMANDS.md#conyard-break), [Guide §8](GUIDE.md#8-proof).
  Limits: needs a patch, an enabled project and free locks; `--max` caps the breaks tried (default 5).

## Pull requests and reviews

- **Open a pull request** — Put a proven patch on a new branch and open a pull request that closes its issue.
  Command/page: [`conyard publish`](COMMANDS.md#conyard-publish), [`conyard work --publish`](COMMANDS.md#conyard-work), [Guide §9](GUIDE.md#9-pull-request).
  Limits: only proven tasks; one publisher holds the lock; your files, index and branches are untouched; [another Conyard is publishing](TROUBLESHOOTING.md#another-conyard-is-publishing-task).

- **Review a pull request** — Let an approved worker read a pull request and post findings as a comment.
  Command/page: [`conyard review`](COMMANDS.md#conyard-review), [Settings](SETTINGS.md#reviews), [Guide §10](GUIDE.md#10-review).
  Limits: works on `ai-review` labels or one number; `--dry-run` prints instead of posting; findings never approve or change a task's state.

- **Sync with GitHub** — Record which pull requests were merged or closed and which awaited issues were closed.
  Command/page: [`conyard sync`](COMMANDS.md#conyard-sync), [Guide §11](GUIDE.md#11-merge).
  Limits: only reports what GitHub already did; it never merges.

- **Repair a failed check** — Send a result whose check failed on GitHub back to its worker, and push the repair to the same pull request.
  Command/page: [Settings](SETTINGS.md#repairs), [`conyard sync`](COMMANDS.md#conyard-sync).
  Limits: off until a project is named; only GitHub Actions; not when the check fails on the main branch too; at most `rounds` repairs, then you are asked.

- **Pull the labelled issues** — See which issues of one label Conyard would take, and why not the others.
  Command/page: [`conyard pull`](COMMANDS.md#conyard-pull).
  Limits: reads GitHub and the queue only; it never adds, starts or changes a task. `--label` names the label.

- **Apply or reject a patch locally** — Put a proven patch in your files, or turn it down with a reason.
  Command/page: [`conyard apply`](COMMANDS.md#conyard-apply), [`conyard reject`](COMMANDS.md#conyard-reject), [Guide §11](GUIDE.md#11-merge).
  Limits: only from `review`; `apply` refuses and changes nothing when the patch no longer fits.

## Limits and use

- **List and show tasks** — See all tasks, only open ones, why they stopped, or the full story of one.
  Command/page: [`conyard list`](COMMANDS.md#conyard-list), [`conyard show`](COMMANDS.md#conyard-show), [Guide §All states](GUIDE.md#all-states-of-a-task).
  Limits: `--open` leaves out merged, rejected and cancelled; `--reasons` counts the last 30 days.

- **Usage numbers** — See what each worker used in requests, refusals, tokens and reported cost.
  Command/page: [`conyard usage`](COMMANDS.md#conyard-usage), [Board §Usage](BOARD.md#the-usage-page).
  Limits: spans are the last hour, today UTC and the last 30 days; `--watch` prints again every five seconds until Ctrl-C.

- **Retry and cancel** — Put a task back in the queue, or stop it even while it runs.
  Command/page: [`conyard retry`](COMMANDS.md#conyard-retry), [`conyard cancel`](COMMANDS.md#conyard-cancel), [Guide §Ways out](GUIDE.md#ways-out).
  Limits: retry works from `proposed` or `needs_you`; `merged`, `rejected` and `cancelled` are final.

- **Health check** — Check the board, workers, tasks, disk space and GitHub in one list.
  Command/page: [`conyard health`](COMMANDS.md#conyard-health).
  Limits: default shows problems and what could not be checked; `--all` shows what is fine too; exit code is 0 only when all is well.

- **Background status** — See whether the board, the worker and the review watcher run in the background, and end them with [`conyard down`](COMMANDS.md#conyard-down).
  Command/page: [`conyard status`](COMMANDS.md#conyard-status).
  Limits: reads the remembered service record and checks the process; `down` sends one interrupt and waits up to 30 seconds.

- **Not built yet** — [What does not work yet](GUIDE.md#what-does-not-work-yet).

## The board

- **Local web board** — Look at the boards, worker state, task story, usage and archive in a browser.
  Command/page: [`conyard web`](COMMANDS.md#conyard-web), [Board](BOARD.md).
  Limits: only your own computer can reach it; a login token lasts 12 hours; `--port` and `--show-token` change the port and what is printed.

- **Terminal board** — See the live board in a terminal until `q`.
  Command/page: [`conyard board`](COMMANDS.md#conyard-board), [Board](BOARD.md).
  Limits: needs a real terminal; [`conyard list`](COMMANDS.md#conyard-list) works in a pipe.

## Safety

- **Locks and clean copies** — Run agents and checks in a restricted lock on a fresh copy of the main branch.
  Command/page: [Guide §5](GUIDE.md#5-agent-in-the-lock), [Troubleshooting](TROUBLESHOOTING.md#files-of-the-project-changed-while-the-checks-ran), [map of lock files](../.conyard/map.md).
  Limits: the lock is an allowlist; a program planted in a writable folder cannot be stopped from starting, but stays inside the lock.

- **Protected files and privacy** — Keep a project private by default and refuse changes to the safety files.
  Command/page: [Settings](SETTINGS.md#the-project-file), [Guide §6](GUIDE.md#6-checks), [Plan §5](PLAN.md#5-project-folder).
  Limits: `private` defaults to true; the protected list, `.conyard/` and a leaked login are refused; [a file outside the task's paths](TROUBLESHOOTING.md#a-file-is-outside-the-tasks-paths).

- **Recorded facts decide** — The agent proposes; Conyard decides from checks, diffs, your decisions and recorded events.
  Command/page: [Guide](GUIDE.md), [Plan §1](PLAN.md#1-what-success-means), [map of engine files](../.conyard/map.md).
  Limits: only the `queue` module writes task state; tests use the fake agent.
