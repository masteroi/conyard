# Commands

Every command of `conyard`, grouped by what you use it for. Run `conyard <command> --help` for its options.

## Set up

### conyard setup

Choose which models may do your tasks.
`--model NAME` approves that model from `opencode models` without asking, and can be given more than once. A model that `opencode` does not know is refused.
```sh
conyard setup
```

### conyard doctor

Check the tools, the locks and one tiny live call per approved worker.
`--offline` skips the live calls to the models.
`--worker NAME` checks only that approved worker, named by its name or its model.
```sh
conyard doctor
```

### conyard health

Show the health of Conyard with one line on top: the problems first, then what
could not be checked, with the next step in the line below when there is one.
Each task that waits for an answer is a problem: up to three are named with their
reason, and the rest share one line with `conyard list` as the next step.
A worker that is neither off nor resting and has no running program is a problem only
when somebody misses it: queued tasks or pull requests whose code waits for a review
need it, or its own program ended by itself. Otherwise the line is fine. When tasks wait
and no worker for tasks runs at all, one line stands for all of them; the same holds for
reviewers.
`--all` also shows what is fine. The exit code is 0 when all is well, 1 when
there is a problem or something could not be checked.
```sh
conyard health
conyard health --all
```

### conyard worker

Show one approved worker from `settings.toml`: whether it is on, its end date,
its rest and its budget. While a rest stands after the plan was used up, it
shows `rests until: YYYY-MM-DD HH:MM UTC`. `--off [WHY]` and `--on` switch it,
`--until YYYY-MM-DD` ends it at the end of that day in UTC, `--requests N` and
`--tokens N` set the budget, and `--clear` removes all limits. `--on` leaves the
end date and the budget as they are; `--on` and `--clear` also end a rest. A date
in the past, a wrong date and a number below one are refused without changing
anything. A worker that is switched off, has ended, rests or has used up its
budget starts no new task: its tasks stay in the queue with the reason and are
looked at again. A task that already runs goes on, also when the budget is
reached meanwhile (#327). A budget counts the use of the last 30 days.
```sh
conyard worker fast
conyard worker fast --off "too expensive" --until 2027-04-01 --requests 20
conyard worker fast --clear
```

### conyard init

Create the project's `.conyard/` folder by detecting its tests and checks, without using a model.
`--project DIR` detects the folder given instead of the current one (`.` by default).
`--dry-run` prints what would be written without creating the folder.
```sh
conyard init
```

### conyard enable

Show a project's checks and ask you to approve them. Read them first: they will run on your computer.
`--project DIR` names the folder to approve (`.` by default).
`--yes` approves the checks without asking.
```sh
conyard enable
```

### conyard check

Run a project's checks in the lock, without an agent. The checks run on a clean copy of the project's main branch, not on your working folder. The first line names the branch and the first 8 characters of its commit. If your folder is on another commit, a second line says that your checked-out commit is not part of this check. Uncommitted changes are not checked either.
`--project DIR` names the project to check (`.` by default).
```sh
conyard check
```

## Tasks

### conyard run

Run one task from a task file and prove the result.
`--project DIR` names the project (`.` by default).
`--worker NAME` makes only that approved worker do the task. When it does not answer, the
task waits in the queue, and `conyard work` tries it again.
```sh
conyard run task.toml
```

### conyard add

Put a task from a file or from your own GitHub issue into the queue.
A cancelled task or a rejected GitHub issue can be added again; it becomes queued with the contract given now.
`--issue NUMBER` takes the task from your own GitHub issue instead of a file.
`--project DIR` names the project (`.` by default).
`--worker NAME` names the approved worker for this task.
`--priority N` (or `-p`) puts 0 first and 3 last, with 2 as the default. It is only for a task file: an issue has its own priority.
`--anyway "REASON"` adds the task even when its preparation has problems, and prints each one, for example `conyard add task.toml --anyway "a.rs is on another branch"`.
```sh
conyard add task.toml -p 1
```

### conyard work

Work through the queue, most urgent first.
`--only NAME` runs only tasks of that approved worker, and tasks with no named worker.
```sh
conyard work --watch --publish
```

### conyard apply

Put a proven patch into the project's files.
```sh
conyard apply 1
```

### conyard break

Break the changed lines of a proven task one at a time and list the breaks no test noticed.
`--max` limits how many breaks are tried and defaults to 5.
```sh
conyard break 1 --max 5
```

### conyard reject

Turn a proven patch down, with an optional reason.
```sh
conyard reject 1 "wrong approach"
```

### conyard retry

Let a task that needs you run again.
```sh
conyard retry 1
```

### conyard cancel

Cancel a task, also while it runs.
```sh
conyard cancel 1
```

## GitHub

### conyard publish

Open a pull request for a proven task.
```sh
conyard publish 1
```

### conyard review

Let an approved model read a pull request and post what it finds.
`--dry-run` shows the review instead of posting it.
`--project DIR` names the project (`.` by default).
`--worker NAME` picks the approved worker for the review.
```sh
conyard review --watch
```

### conyard sync

Learn from GitHub which pull requests were merged or closed and which awaited issues were closed as completed.
For a project in [`[repairs]`](SETTINGS.md#repairs) a result whose check failed there goes back to its worker, or the task says why a person has to look.
Prints each changed task and each finished issue, and errors when something went wrong; prints `Nothing changed on GitHub.` when there was neither. `conyard list` shows all tasks.
```sh
conyard sync
```

### conyard pull

Show which labelled issues Conyard would take, and why it would not take the others.
`--label NAME` names the label (default `conyard`). It only looks: it adds, starts and
changes no task.
```sh
conyard pull
conyard pull --label bug
```

## Board

### conyard board

Show the live board in this terminal, also over SSH. Move with the arrow keys or `h` `j` `k` `l`, open the details of a task with Enter, close them with Esc, and leave with `q`. It only shows; it changes nothing.
```sh
conyard board
```

### conyard web

Serve the local board on 127.0.0.1.
`--show-token` prints the login token to the terminal.
```sh
conyard web --port 7700
```

### conyard down

End the board, the workers and the reviewer cleanly. Each running program gets one
interrupt, and `conyard down` waits up to 30 seconds for all of them together, then
prints one line for each. A task that was running goes
back into the queue when the next worker starts. The exit code is 0 only when all ended.
```sh
conyard down
```

### conyard status

Show whether the board and the worker run in the background.
```sh
conyard status
```

### conyard list

List all tasks, or only the open ones with `--open`. With `--reasons`, count why
tasks stopped in the last 30 days: one line per kind with its number and one example
task, most common first, or say that nothing stopped.
```sh
conyard list --open
conyard list --reasons
```

### conyard show

Show one task and what happened to it. A queued task says what it waits for.
```sh
conyard show 1
```

### conyard usage

Show the requests and tokens each worker used in the last hour, today and the last 30 days, and a table of where the time of the tasks merged in the last 7 days went (middle and slow tenth). `--watch` prints it again every few seconds.
```sh
conyard usage
```

## Ideas

### conyard idea

Write an idea down in the order you chose and print its number. `--done NUMBER`
marks that idea as done.
```sh
conyard idea "a simpler board"
conyard idea --done 1
```

### conyard ideas

List the open ideas in their order, each with its number and first line, or say
that there are none. `--all` also shows the done and planned ideas with their
state.
```sh
conyard ideas
conyard ideas --all
```

## Keys

### conyard key

Store your own keys of model providers, typed hidden or piped in with `key add`.
With `key add`, `--provider` names the first part of its models' names.
`--name` gives your own name for the key, or the provider if you leave it out.
```sh
conyard key add
```
