# Conyard UI

## Goal
When many tasks run, the user sees at a glance what runs, who does it, what needs them, and what is ready for them.
The board is calm and dense, like a control room.
Amber marks what needs a person, and a code review that waits.
Colour is never the only sign.
No emoji.

## Style
The four brand colours are Ink #0F172A, Paper #F8FAFC, Amber #F59E0B and Night #0B1220.
They live in assets/brand and become CSS tokens in crates/web/assets/tokens.css.
Light and dark themes use the same tokens.
Text pairs reach at least 4.5:1 contrast.

## State colour and movement
| State | Colour | Movement |
|---|---|---|
| Waiting (proposed, queued) | grey (`--muted`) | still |
| Working, checking | blue (`--work` on `--work-soft`) | breathes once every `--breath` (2.4s) |
| Needs you, and a code review that waits | amber (`--amber-text` on `--amber-soft`) | still |
| Ready for you, approved, done | green (`--ok` on `--ok-soft`) | still |
| Failed | red (`--bad` on `--bad-soft`) | still |

Blue is the only colour that moves; one breath is `--breath`, 2.4s.
Movement stops with `prefers-reduced-motion`.
Colour is never the only sign: every state has a word beside its dot.

## Screens
- Board (/board): the first screen. A worker strip, eight columns, and a small header for what runs, what needs you, and what it cost.
- Usage (/usage): requests, refusals, tokens and reported cost of each worker for the last hour, today and 30 days. Made at most once a minute for all open pages.
- Archive (/archive): every merged, rejected and cancelled task by day, with a search and pages of 50. It does not update by itself.
- Task panel (/tasks/:id): opens at the side with its own URL. Shows contract, live steps, checks with output, diff, history, and buttons allowed now. A Code review section follows the report card and shows who reads, how far each reading got, and what was found.
- Insights (/insights): measured results per worker.
- Components (/components): one example of every component.
- Login (/login): the token form.
- Issues tray (/issues): open GitHub issues. Step 6.
- Automation (/automation): label rules, off by default. Step 7.
Every screen can be read with JavaScript off.

## Columns
Tasks sit in columns by state, ordered by priority (0 runs first), then id. Two columns differ: Code review has its own order (see below), and Done shows the newest first.
| Column | Queue states | Notes |
|---|---|---|
| Proposed | proposed | Work Conyard found. Only the user approves it. |
| Queued | queued | Waiting to run. Order inside is priority. |
| In progress | running, checking | An attempt holds a lease. |
| Needs you | needs_you | One plain question. Always visible, also when empty. |
| Code review | review (code review waiting) | Checks passed, no approval yet, and the newest commit has not been read by a reviewer. Locked. Only used while a worker that only reviews is approved and not switched off. |
| Ready for you | review | Checks passed, no approval yet, and the code review read the newest commit, or there is no reviewer. At most five results of a project wait, or the number in the settings; then its queued tasks hold and say so. |
| Approved | review (approved) | GitHub shows an approval; ready to merge. Only the user merges. |
| Done | merged | Rejected and cancelled are folded away. |
Each column shows its count. Eight columns fit at 1440 px and scroll sideways below 1280 px.

## What a card shows
Every card shows: id, goal (two lines at most), priority P0-P3, project, issue number, and worker chip.
In progress also shows the current step (for example "reading crates/engine/src/work.rs"), elapsed time, turn 1 or 2, and a quiet line running -> checking.
Needs you also shows the one-line question.
Code review has two looks. A card that is read has a moving dot in the colour of running work and says who reads it and for how long; a card that waits has a still amber dot and says how long, or that the reviewer rests. Read cards stand on top, then the oldest pull request, because the reviewer takes that one next. The head counts both, for example "1 reading, 2 waiting".

Ready for you also shows tests passed, files changed, flags, and a pull request link.
Every card in review shows what a person said in words: "changes asked by NAME", "commented by NAME" or "approved by NAME". Colour is never the only sign.
Clicking a card opens /tasks/:id.

## Worker states
A worker chip shows name, "local" or "hosted", and a dot plus a word.
| Word | Meaning |
|---|---|
| working | Running an attempt now. |
| idle | Ready for work. |
| off | Local machine unavailable. |
| cooling down | Usage window limit reached. |
A strip above the board shows working workers as tiles beside each other in one wrapping row, each with symbol, name, state and task, or the quiet line `No worker is working` when none works.
When no task is running or checking, that line says in one line why, such as `No worker is working: 3 results wait for your review` or `No worker is working: No task is ready to start`.
All other workers fold into one closed line that counts them by state and leaves out zeros, such as `8 idle, 1 cooling down, 1 off`; opening it shows the three groups `◆ Conyard's own harness`, `↗ Through other programs` then `◇ Only reviews`, each with its heading and small name-and-state chips, leaving out an empty group and stacking the groups on a narrow page.
The marks name how each worker runs: `◆` Conyard's own agent, `↗` through another program, and `◇` only reviews.
Without other workers the fold is left out.
Amber marks what needs a person, and a code review that waits.

## Insights
One row per worker.
Each row shows tasks proven of tasks tried, median time, tokens, and usual reasons for rejection.
Each figure shows the number of tasks behind it.
Under five tasks the row says "too few to judge".
Insights come from attempts and events, never from model opinion.

## Drag rules
A drop is only a request to crates/engine/src/queue.rs, which decides.
Places where a card may not go are dimmed.
Every drag has a menu button and a keyboard way.
| From | To | Allowed | Result |
|---|---|---|---|
| Proposed | Queued | Yes | Approve; queue puts it in order. |
| Needs you | Queued | Yes | Retry the task. |
| Queued | Queued | Yes | Change priority order. |
| Most cards | Cancel | Yes | Ask queue to cancel; the attempt loses its lease. |
| Any | In progress | No | Dimmed. Proof and the lease decide. |
| Any | Code review | No | Dimmed. The code review reads the newest commit. |
| Any | Ready for you | No | Dimmed. Checks and the code review decide. |
| Any | Approved | No | Dimmed. GitHub reviews decide. |
| Any | Done | No | Dimmed. GitHub and the user decide. |

## Layers
Data and rules flow one way only: queue -> view -> web -> templates -> JavaScript.
| Layer | Files | Job |
|---|---|---|
| queue | crates/engine/src/queue.rs | The only module that writes state and checks transitions. |
| view | crates/web/src/view/board.rs, crates/web/src/view/card.rs, crates/web/src/view/worker.rs, crates/web/src/view/panel.rs, crates/web/src/view/insights.rs, crates/web/src/view/issues.rs | Pure functions from data to view models. Fully unit tested. |
| web | crates/web/src/server.rs, crates/web/src/server/auth.rs, crates/web/src/server/board.rs, crates/web/src/server/panel.rs, crates/web/src/server/stream.rs, crates/web/src/server/insights.rs, crates/web/src/server/issues.rs | Routes and auth. No rules. Calls queue and view. |
| templates | crates/web/templates/layout.html, crates/web/templates/board.html, crates/web/templates/panel.html, crates/web/templates/insights.html, crates/web/templates/issues.html, crates/web/templates/components.html, crates/web/templates/login.html, crates/web/templates/parts/*.html | Loops and ifs only. |
| assets/web | tokens.css, layout.css, parts.css, board.css, theme.js, board.js, panel.js, stream.js | Plain CSS tokens and one small JS file per feature. JS moves things, decides nothing. |
Rust, axum, askama, and server-sent events.
No Node build and no framework.

## Live updates
Server-sent events carry board changes, worker state, and task steps.
Events are append-only in the events table and have an id cursor.
A reconnect sends Last-Event-ID and receives only later events.
JavaScript appends text with textContent, never innerHTML.
A lost connection shows a plain error message and retries.
With JavaScript off, a normal page load shows the same data.

## Security
The server binds 127.0.0.1 only, on port 7700 (7701 for conyard-dev).
Host and Origin must name this computer. The setting `further_address` adds exactly one more host, over HTTPS; a request to it may only read, sign in and sign out.
A request for this computer that says a proxy passed it on is refused. A proxy that changes the host and does not say so cannot be told from this computer, so the guide asks for one that keeps the host.
Wrong tries over the further address are counted on their own, so they never lock out a person at this computer.
A generated token opens the session through an HttpOnly, SameSite=Strict cookie.
A session lasts 12 hours and survives a restart. The file `web-sessions` keeps only its end and a fingerprint made with the token, so it opens nothing by itself, and a new token ends every session.
Every POST and SSE stream checks the Origin header and the token.
No token appears in a query string or a log.
Askama escapes all untrusted fields, including patch text, reasons, and issue titles.
Content-Security-Policy blocks outside scripts and styles.
No page loads an external URL.

## Accessibility
Every page has a skip link, landmarks, and a clear heading order.
Every control has a label, an accessible name, and a visible focus style.
Every state badge has a text word beside its dot.
Live regions announce SSE updates without stealing focus.
Every drag has a menu button and a keyboard path.
Theme follows prefers-color-scheme and can be switched and remembered.
Tests check labels, heading order, live regions, and contrast in both themes.

## Keeping control as it grows
One topic per pull request, under 400 lines.
A file over 400 lines is split.
Each component has one owner file, one example on /components, and tests.
No copy of a component.
A hard-to-undo decision gets a short record in docs/decisions/.
No unused options.
A new dependency needs a reason in the pull request.
fmt, clippy with -D warnings, and tests pass before a change is done.

## Order of the seven steps
Each step can be used by itself.
| Step | Build | Use |
|---|---|---|
| 1 | Read-only board | Eight columns, counts, cards, worker strip. |
| 2 | Live updates | SSE board and steps, no refresh. |
| 3 | Task panel | Contract, steps, checks, diff, history, own URL. |
| 4 | Actions and drag and drop | Allowed requests to queue, with menu and keyboard ways. |
| 5 | Insights | Proven rate, time, tokens, rejection reasons. |
| 6 | Issues tray | Open GitHub issues, dragged onto Queued. |
| 7 | Automation | Rules by label, off by default. |
