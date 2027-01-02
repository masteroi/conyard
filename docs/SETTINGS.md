# Settings

Conyard reads two files. `~/.conyard/settings.toml` says what may run on this computer, and
`.conyard/project.toml` says how one project is checked. Only you edit them; no model may
change either. A name the code does not know is refused, so a typo stops Conyard instead of
passing unnoticed.

Conyard approves no model by itself. Run `conyard setup`, or copy an example out of the file
Conyard writes the first time it starts. The first worker in the list is tried first.

## The settings file

### The top level

| Name | What it does | Default | Example |
|---|---|---|---|
| `workers` | The models that may run, each a section of its own; a task names one of them. | no worker approved | `[[workers]]` below |
| `providers` | Where a model is asked directly, when Conyard talks to it itself. | no provider listed | `[[providers]]` below |
| `reviews` | How models read pull requests. | the usual values below | `[reviews]` below |
| `work` | How much runs at once on this computer. | the usual value below | `[work]` below |
| `repairs` | For which projects a failed check on GitHub goes back to its worker. | off | `[repairs]` below |
| `board` | How the board can be reached from your own other devices. | empty | see below |

### `[[workers]]`

One section per approved model. `name`, `cli` and `model` must be there; the rest may be left
out, and then the usual value in the code is used.

| Name | What it does | Default | Example |
|---|---|---|---|
| `name` | A short name you give the worker, so a task can name it. | none, you choose it | `fast` |
| `cli` | Which agent program starts the model: `claude` or `opencode`. | none, you choose it | `opencode` |
| `model` | The model as `provider/model`, more slashes allowed. | none, you choose it | `provider/model` |
| `local` | Says the model runs on your own machine, which may be switched off on purpose. | `false` | `true` |
| `direct` | Conyard asks the model itself, without another agent program. | `false` | `true` |
| `own_agent` | Conyard's own agent does tasks with this model, only those that name it. In a review it can search and open files, unless `direct` is set too. | `false` | `true` |
| `room` | Letters of one conversation before old tool results are left out, at least 10 000. | 160 000 | `50000` |
| `answer_tokens` | Longest answer in tokens, with its thinking, at least 500. | 16 000 | `8000` |
| `thinking` | How much the model thinks when Conyard asks it itself (`direct` or `own_agent`), in the provider's own word such as `low`. | none, the provider decides | `low` |
| `program` | Full path of the agent program, when it is not the one on PATH. | the one on PATH | `/full/path/to/opencode` |
| `sign_in` | The folder of the Claude Code settings in which you signed in for this worker. | `claude` in Conyard's own folder | `/full/path/to/sign-in` |
| `time_limit_s` | Longest run of the worker, in seconds. | 900, or 2400 when `local` | `1200` |
| `silence_s` | Longest time without any output, in seconds. | 180, or 900 when `local` | `600` |

### `[[providers]]`

One section per provider that Conyard asks directly. The address ends before `/chat/completions`;
the key comes from `conyard key add`, never from this file.

| Name | What it does | Default | Example |
|---|---|---|---|
| `name` | The first part of the provider's model names. | none, you choose it | `provider` |
| `address` | Where its models are asked, without the request path behind it. | none, you choose it | `https://api.example.com/v1` |
| `key_starts` | How its keys begin, so that `conyard key add` can suggest it. | none | `abc-` |
| `session_header` | The header in which it wants one number for each conversation. | none | `x-session` |

### `[reviews]`

| Name | What it does | Default | Example |
|---|---|---|---|
| `readers` | Reviewers that share the pull requests, each with its share. When the one that is due is off or at a limit, another one reads. `--worker` goes before it. | none, chosen as for a task | `{ first = 4, second = 1 }` |
| `part` | Letters of one change that a single reading holds. | 60 000 | `40000` |
| `small_part` | The same for a model on your own machine, a direct one and our own agent. | 14 000 | `10000` |
| `parts` | More parts than this are left unread, and the review says so. | 8 | `5` |
| `findings` | Most findings that one review keeps. | 10 | `6` |
| `looks` | How often our own agent may search or open a file for one part, before it has to answer. | 20 | `10` |
| `answer_tokens` | Longest answer of a model that Conyard asks itself, with its thinking. | 4 000 | `3000` |
| `wait_s` | Longest pause for a provider that asks to slow down; then the review gives up. | 90 | `60` |

### `[work]`

| Name | What it does | Default | Example |
|---|---|---|---|
| `checks_at_once` | Checks of all tasks running at the same moment on this computer. | a quarter of the processors, at least 1 | `2` |
| `results_waiting` | Results of one project that may wait for review, with or without a pull request. From this number on its queued tasks hold, until enough are merged or closed. A worker reads it when it starts, so start your workers again after a change; the board shows the new number at once. | `5` | `10` |

### `[repairs]`

| Name | What it does | Default | Example |
|---|---|---|---|
| `projects` | Folders of the projects where a failed check on GitHub sends the result back to its worker. The check runs once more first, and nothing starts when it fails on the main branch too or when GitHub gives no clear answer. | none, so it is off | `["/home/me/project"]` |
| `rounds` | Repairs of one pull request. After that you are asked. More than 5 counts as 5, and 0 switches it off. | `2` | `1` |

### `[board]`

| Name | What it does | Default | Example |
|---|---|---|---|
| `further_address` | One more address under which the board may be opened, for your own devices in a private network. Over it you can read everything on the board, sign in and sign out; whatever changes something is refused. Conyard itself keeps listening on this computer only, so a private network with an HTTPS proxy has to stand in front of it. The proxy must keep the name of the host as it is and add `X-Forwarded-For`; one that only passes the bytes on, or writes another host, would count as this computer and is not safe. Never open it to the whole internet. Read when the board starts. | none | `"https://board.example.net"` |

## The project file

`.conyard/project.toml` sits in each project, on its main branch. It narrows what Conyard may
do there; it never widens the settings of the computer.

| Name | What it does | Default | Example |
|---|---|---|---|
| `private` | Says no part of this project may be shared with a hosted model. | `true` | `false` |
| `setup` | One command that prepares the project before an attempt. | none | `cargo fetch` |
| `checks` | The commands that prove a result; at least one must be here. | none, you choose them | `["cargo test"]` |
| `fix` | Commands that tidy the files before the patch is collected. | none | `["cargo fmt"]` |
| `tests` | Patterns of the tests of this project. | none | `["crates/*/tests/**"]` |
| `test_format` | How test names are read: `unittest`, `pytest`, `cargo`, `mixed` or `none`. | none, you choose it | `cargo` |
| `protected` | Patterns of files a task may not change, such as the safety files. | none | `["AGENTS.md"]` |
| `keep_builds` | Folders at the top of the project a build tool fills, kept between checks. | none | `["target"]` |
| `timeout_s` | Longest time one check may take, in seconds. | 300 | `600` |
| `max_diff_lines` | Longest patch a task may leave behind, in lines. With `max_test_lines` it counts only the files that are not tests. | 400 | `250` |
| `max_test_lines` | The same for files that match `tests`, counted apart. Without it they count in `max_diff_lines`. | none | `400` |

`conyard init` writes this file from what it finds in the project, without using a model, and
then you change it. The file is read from the main branch, never from the working folder, and
your approval with `conyard enable` is tied to its exact content.
