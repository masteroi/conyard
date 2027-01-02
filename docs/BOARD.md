# The board, a first look

The board is a small web page that shows every task, what each worker is doing, and what it used. This guide walks through it once. Every step below works today.

## Start the board

Run this in a terminal:

```sh
conyard web
```

The page is at http://127.0.0.1:7700. Only your own computer can reach it; nobody else on a network can. `--port` picks another port, `--show-token` prints the login token to the terminal.

## Sign in

The board asks for a login token. It sits in the file `web-token` inside your Conyard folder, usually `~/.conyard/web-token`. Paste it into the form and press **Sign in**.

Your sign-in lasts 12 hours. The browser keeps a small session cookie for it, and the board remembers sessions across its own restarts. After 12 hours, or after **Sign out** in the page header, you sign in again. A new token ends every older sign-in.

## The page frame

Every page shares one frame. The top bar holds the Conyard mark, the page name, and three links: **Board**, **Usage**, **Archive**. Beside them, a status word, a **Sign out** button and a theme button. The theme button switches between light and dark; your choice is remembered in the browser.

## The board page

The board page itself shows three counts in its header: how many tasks are running, how many need you, how many are ready for you. The word **Live** means the page updates itself as tasks change. Below it, a strip shows each worker and what it is doing now. The folded line counts the remaining workers by state; opening it shows them in two groups, and live updates keep it open or closed as you left it.

Eight columns follow, in this order:

1. **Proposed** — work suggested but not queued yet.
2. **Queued** — tasks waiting their turn, sorted by priority.
3. **In progress** — running or checking right now.
4. **Needs you** — a task asks you a question.
5. **Code review** — Conyard's checks passed, no approval yet, and the newest commit was not read yet by a reviewer that is on (one past its end date counts as off). Without a reviewer that is on, the card stands under Ready for you instead. A card that only waits for GitHub's checks stands here too, also without a reviewer. Each card shows its look: a moving work-coloured dot and `NAME reads the code, N min` while it is read, or a still amber dot and `Waits for a reviewer, N min` (`Waits, the reviewer rests` when every reviewer on is cooling down). Locked; it says `No code waits for a review` when empty.
6. **Ready for you** — proven work with a pull request to look at; where a reviewer is on, it has read the newest commit, with or without findings. A new commit sends the card back to Code review by itself.
7. **Approved** — a person approved the pull request; ready to merge. An approved card stays here even while a new commit waits for review, but not while GitHub's checks fail or are not finished.
8. **Done** — merged work, newest first. Older merged tasks fold away, and a note says how many more are in the archive. Rejected and cancelled tasks fold away too.

On the web board a pull request stands under Ready for you only when GitHub's checks of its newest commit passed, or when its project has no checks on GitHub; the card then says `no checks on GitHub`. A failed check moves it to Needs you with the failure, a link to the check and, where [repairs](SETTINGS.md#repairs) are on, why no repair runs, and checks still running or of unknown answer move it to Code review with a `Waits` look.

On a narrow screen, a row of column names with their counts lets you move sideways to one column at a time, and live updates keep your place.

Colour never stands alone; each badge also carries a word:

- Grey — queued or cancelled, nothing happening.
- Blue, gently breathing — active work, running or checking.
- Amber — something waits: proposed work, a question, or code that waits for a reviewer.
- Green — in review, or merged.
- Red — rejected.

## Cards

Each card shows the task number, its priority (P0 is most urgent, P3 can wait), the goal, the project, an issue number if it came from GitHub, a worker chip saying `local` or `hosted`, and a word for its state, such as `working` or `planned`. A card in the queue also says what it waits for, or when it is tried again. Clicking the goal opens the task page.

A card in Ready for you also shows next to its pull request whether the code review has read the newest commit: `code not reviewed` in amber, `code reviewed`, or `code reviewed, 2 findings` (one finding in the singular). A card in Code review shows its look instead, so it has no such line. Merged and rejected cards show no code review line.

The area tag on a card is a filter. Click it and the board shows only tasks of that area, with a line like "Only web, 4 hidden" and a **Show all** link. The filter lives in the address, so you can share or keep it.

## The task page

Click a card's goal to open `/tasks/NUMBER`. You see the goal, the worker, when it started and ended, and the story: what the agent did, the checks, the changes, and the full log. The story updates live while the page is open.

- **Filter log** picks which entries to show; **Newest first** flips the order.
- **Try again** appears when the queue allows it. It puts the task back in the queue.
- **Cancel task…** asks first, then cancels the task, even while it runs.

Buttons appear only when the queue says the step is allowed. If a step is refused, the page says so and changes nothing.

## The Usage page

**Usage** in the header lists what each worker used, from its own records: requests, refused requests, tokens in and out, and reported cost, in tables by period. New numbers arrive every minute; a day starts at midnight UTC.

## The Archive page

**Archive** lists every merged, rejected and cancelled task, newest first, grouped by day. The search box takes words or `#number`; a search that matches nothing offers a **Show all** link. **Newer** and **Older** walk through the pages, and the page count shows where you are.

## Live updates

The board and the task page keep one connection open. When a task changes, the changed part arrives by itself; there is no refresh button to press. When the connection is lost, the word **Live** changes to `Not connected, trying again`, and the page connects again by itself.

After a page's own style or script changes, an open board or task page loads the page again once so the new files take effect. It never reloads while you have a text field focused; the next update tries again.

## Stop the board

Press Ctrl-C in the terminal that runs `conyard web`. It stops cleanly: answers already running finish, and open pages stop after a moment. Tasks keep their state; nothing is lost.
