//! Read-only view of tasks and workers for the board (docs/UI.md).
//! Never writes: broken or missing files leave the board partial, not in error.

mod cache;
pub mod tail;

use crate::{
    check,
    ci::Ci,
    limits::Limits,
    process,
    queue::{self, Queue},
    settings::{self, Settings},
    waits, work,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Default, Debug, Clone)]
pub struct Card {
    pub id: i64,
    pub goal: String,
    pub done_when: String,
    pub priority: i64,
    /// Last folder name only, never a full path.
    pub project: String,
    pub issue: Option<u64>,
    pub state: queue::State,
    pub reason: Option<String>,
    /// Unix second until which a queued task waits before its next try.
    pub not_before: Option<i64>,
    pub worker: Option<String>,
    pub local: Option<bool>,
    /// Seconds since the running attempt started.
    pub seconds: Option<u64>,
    /// Seconds since the task last changed, for a card that is not running.
    pub waiting: Option<u64>,
    pub attempt: Option<i64>,
    /// Newest step from `events.jsonl` of the running attempt, such as "edit src/work.rs".
    pub step: Option<String>,
    /// Last three plain steps of the newest attempt, for the hover preview.
    pub recent_steps: Vec<String>,
    /// Tests passed by the checks of the newest attempt.
    pub checks: Option<usize>,
    /// Seconds the newest run took, from its `result.json`.
    pub took: Option<u64>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub flags: Vec<String>,
    pub pull_request: Option<String>,
    pub changed_at: i64,
    /// What GitHub reports about the pull request, and who said it.
    pub review: Option<queue::Review>,
    pub reviewers: Vec<queue::Reviewer>,
    /// Labels of the issue this task came from, in the order GitHub gave them.
    pub labels: Vec<String>,
    /// What a queued task waits for, from `waits::reasons`.
    pub waits: Option<waits::Reason>,
    /// Whether the code review has read the newest commit of the pull request.
    pub code_review: Option<queue::CodeReview>,
    /// Who reads that commit now, and the Unix second of the start. Only while it still runs.
    pub reading: Option<(String, i64)>,
    /// Who posted the newest recorded code review of the newest commit.
    pub read_by: Option<String>,
    /// What GitHub's checks said about the pull request of this card.
    pub ci: Option<queue::CiSeen>,
}

/// Why GitHub's checks hold up a card in review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    Failed(String),
    Waits(String),
}

#[derive(Debug, Clone)]
pub struct WorkerInfo {
    pub name: String,
    pub local: bool,
    /// How much the model thinks: `thinking` from the settings, the word after `#`
    /// in the model name, or `default`.
    pub effort: String,
    /// Conyard's own agent runs this worker.
    pub own_agent: bool,
    /// A direct model runs this worker and it only reviews; it never changes files.
    pub reviews_only: bool,
    /// "working", "idle" or "off".
    pub state: &'static str,
    /// Every task this worker is running or checking now.
    pub tasks: Vec<i64>,
}

#[derive(Debug, Clone)]
pub struct Overview {
    pub cards: Vec<Card>,
    pub workers: Vec<WorkerInfo>,
    /// One line for each project whose main branch fails its checks (docs/BOARD.md).
    pub broken: Vec<String>,
}

impl Overview {
    /// True when a card still waits for a code review: in review, not approved,
    /// the newest commit unread, and a worker that only reviews is on.
    pub fn waits_for_code_review(&self, card: &Card) -> bool {
        card.state == queue::State::Review
            && card.review != Some(queue::Review::Approved)
            && card.code_review == Some(queue::CodeReview::Waiting)
            && self.has_reviewer()
    }

    /// True when a worker that only reviews is on.
    pub fn has_reviewer(&self) -> bool {
        self.workers
            .iter()
            .any(|w| w.reviews_only && w.state != "off")
    }

    /// Why GitHub's checks hold up a card in review, if they do. Pure: no files, no clock.
    pub fn held(&self, card: &Card) -> Option<Held> {
        if card.state != queue::State::Review || card.pull_request.is_none() {
            return None;
        }
        match &card.ci.as_ref()?.said {
            Ci::Failed(failed) => {
                let first = failed.first()?;
                let text = if failed.len() == 1 {
                    format!("GitHub: {} failed", first.name)
                } else {
                    format!(
                        "GitHub: {} and {} more failed",
                        first.name,
                        failed.len() - 1
                    )
                };
                // Why no repair runs, when a person has to look.
                Some(Held::Failed(match &card.reason {
                    Some(why) => format!("{text}. {}", why.lines().next().unwrap_or("")),
                    None => text,
                }))
            }
            Ci::Running => Some(Held::Waits("GitHub is checking".into())),
            Ci::Unknown => Some(Held::Waits(
                "What GitHub's checks say is not known yet".into(),
            )),
            Ci::Passed | Ci::Nothing => None,
        }
    }
}

/// Reads what the board shows, without changing any file or task state.
pub fn read(conyard_home: &Path) -> Result<Overview, String> {
    let settings = Settings::look(conyard_home);
    let queue = Queue::open_read_only(conyard_home).ok();
    let summaries = queue
        .as_ref()
        .and_then(|q| q.summaries().ok())
        .unwrap_or_default();
    let now = now();
    let tasks = queue
        .as_ref()
        .and_then(|q| q.tasks().ok())
        .unwrap_or_default();
    let limits = queue
        .as_ref()
        .and_then(|q| q.all_limits().ok())
        .unwrap_or_default();
    let merged = merged_issues(queue.as_ref());
    let most = settings.work.results_waiting();
    let waits = wait_reasons(&tasks, &merged, most, now);
    let cards: Vec<Card> = summaries
        .into_iter()
        .map(|s| {
            let wait = waits.get(&s.id).cloned();
            card(conyard_home, queue.as_ref(), &settings, s, now, wait)
        })
        .collect();
    let mut workers = workers(&settings, &cards);
    mark_off(&mut workers, &limits, now);
    let broken = queue
        .as_ref()
        .and_then(|q| q.all_broken().ok())
        .unwrap_or_default()
        .iter()
        .map(broken_line)
        .collect();
    Ok(Overview {
        cards,
        workers,
        broken,
    })
}

/// One short line for a project whose main branch fails its checks. Pure: no files, no clock.
fn broken_line(broken: &queue::Broken) -> String {
    let name = broken.project.rsplit('/').next().unwrap_or(&broken.project);
    let commit: String = broken.commit.chars().take(8).collect();
    // The output of a check may hold colours and signs that turn a line around.
    let turns = |c: &char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let last: String = (broken.why.lines().rev())
        .map(|line| {
            let line: String = (crate::story::plain(line).chars())
                .filter(|c| !turns(c))
                .collect();
            line.trim().to_string()
        })
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .take(160)
        .collect();
    format!("The main branch of {name} fails its checks at {commit}: {last}")
}

/// Source keys of merged github issues, grouped by their project path.
pub(crate) fn merged_issues(queue: Option<&Queue>) -> HashMap<String, Vec<String>> {
    let mut merged: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(q) = queue
        && let Ok(rows) = q.merged_issues()
    {
        for (project, key) in rows {
            merged.entry(project).or_default().push(key);
        }
    }
    merged
}

/// Asks `waits::reasons` for each project's queued tasks with the merged github
/// issues of that project, and indexes the reasons by task id.
pub(crate) fn wait_reasons(
    tasks: &[queue::Task],
    merged: &HashMap<String, Vec<String>>,
    most: usize,
    at: i64,
) -> HashMap<i64, waits::Reason> {
    let mut projects: Vec<&str> = tasks.iter().map(|t| t.project.as_str()).collect();
    projects.sort_unstable();
    projects.dedup();
    projects
        .iter()
        .flat_map(|project| {
            let list: Vec<_> = tasks
                .iter()
                .filter(|t| t.project == *project)
                .cloned()
                .collect();
            let keys = merged.get(*project).map(Vec::as_slice).unwrap_or(&[]);
            waits::reasons(&list, keys, most, at)
        })
        .collect()
}

/// One plain line why nothing runs, while no card is running or checking.
pub fn idle_line(cards: &[Card]) -> Option<String> {
    if cards
        .iter()
        .any(|c| matches!(c.state, queue::State::Running | queue::State::Checking))
    {
        return None;
    }
    let states = cards.iter().map(|c| (c.id, c.state)).collect::<Vec<_>>();
    let reasons = cards
        .iter()
        .filter(|c| c.state == queue::State::Queued)
        .filter_map(|c| c.waits.as_ref().map(|r| (c.id, r.clone())))
        .collect::<Vec<_>>();
    Some(waits::idle_words(&waits::idle(&states, &reasons)))
}

/// Reads a recorded code review only while its process still runs. Pure: time and
/// process state come from the caller, so tests need no real process.
pub(crate) fn reading(
    r: Option<&queue::Reading>,
    started: impl Fn(u32) -> Option<String>,
) -> Option<(String, i64)> {
    let r = r?;
    (started(r.pid) == Some(r.started.clone())).then(|| (r.by.clone(), r.since))
}

fn card(
    conyard_home: &Path,
    queue: Option<&Queue>,
    settings: &Settings,
    s: queue::Summary,
    now: i64,
    wait: Option<waits::Reason>,
) -> Card {
    let active = queue
        .and_then(|q| q.active(s.id).ok().flatten())
        .filter(|_| matches!(s.state, queue::State::Running | queue::State::Checking));
    let n = active.as_ref().map(|a| a.n);
    let seconds = active
        .as_ref()
        .and_then(|a| u64::try_from(now.saturating_sub(a.started_at)).ok());
    // Also for a finished task, whose proof is in its newest run.
    let run_dir = work::newest_run(conyard_home, s.id);
    // The number of the newest attempt, also for a finished task.
    let newest = n.or_else(|| run_dir.as_ref()?.file_name()?.to_str()?.parse().ok());
    let result = run_dir.as_deref().and_then(read_result);
    let took = result.as_ref().and_then(|r| r["seconds"].as_u64());
    let worker = s.worker.or_else(|| active.map(|a| a.worker));
    let local = result
        .as_ref()
        .and_then(|r| r["local"].as_bool())
        .or_else(|| settings_local(settings, worker.as_deref()));
    let flags = result
        .as_ref()
        .and_then(|r| r["flags"].as_array())
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let checks = run_dir.as_deref().and_then(passed_checks);
    let issue = queue
        .and_then(|q| q.source(s.id).ok())
        .and_then(|(source, key)| {
            if source == "github" {
                key.parse::<u64>().ok()
            } else {
                None
            }
        });
    let pull_request = queue
        .and_then(|q| q.publication(s.id).ok().flatten())
        .and_then(|p| p.url);
    let step = run_dir.as_deref().and_then(newest_step);
    let recent_steps = run_dir
        .as_deref()
        .map(recent_step_texts)
        .unwrap_or_default();
    let waiting = (!matches!(s.state, queue::State::Running | queue::State::Checking))
        .then(|| u64::try_from(now.saturating_sub(s.changed_at)).unwrap_or(0));
    let read_by = match s.code_review {
        Some(queue::CodeReview::Read(_)) => queue
            .and_then(|q| q.reviews(s.id).ok())
            .and_then(|entries| entries.last().cloned())
            .and_then(|entry| {
                entry
                    .steps
                    .iter()
                    .any(|step| step.did == queue::reviews::Did::Posted)
                    .then_some(entry.by)
            }),
        _ => None,
    };
    Card {
        id: s.id,
        goal: s.goal,
        done_when: s.done_when,
        priority: s.priority,
        project: folder(&s.project),
        issue,
        state: s.state,
        reason: s.reason,
        not_before: s.not_before,
        worker,
        local,
        seconds,
        waiting,
        attempt: newest,
        step,
        recent_steps,
        checks,
        took,
        tokens_in: result
            .as_ref()
            .and_then(|r| r["tokens_in"].as_u64())
            .unwrap_or(0),
        tokens_out: result
            .as_ref()
            .and_then(|r| r["tokens_out"].as_u64())
            .unwrap_or(0),
        flags,
        pull_request,
        changed_at: s.changed_at,
        review: s.review,
        reviewers: s.reviewers,
        labels: s.labels,
        waits: wait,
        code_review: s.code_review,
        reading: reading(s.reading.as_ref(), process::started),
        read_by,
        ci: s.ci,
    }
}

fn workers(settings: &Settings, cards: &[Card]) -> Vec<WorkerInfo> {
    settings
        .workers
        .iter()
        .map(|w| {
            let mut tasks: Vec<i64> = cards
                .iter()
                .filter(|c| {
                    matches!(c.state, queue::State::Running | queue::State::Checking)
                        && c.worker
                            .as_deref()
                            .is_some_and(|name| name == w.name || name == w.model)
                })
                .map(|c| c.id)
                .collect();
            tasks.sort_unstable();
            WorkerInfo {
                name: w.name.clone(),
                local: w.local,
                effort: effort(w),
                own_agent: w.own_agent,
                reviews_only: w.direct,
                state: if tasks.is_empty() { "idle" } else { "working" },
                tasks,
            }
        })
        .collect()
}

/// Thinking from the settings first, then the word after `#` in the model name.
/// Never guesses what a provider uses when neither is given.
fn effort(w: &settings::Worker) -> String {
    w.thinking
        .as_deref()
        .filter(|t| !t.is_empty())
        .or_else(|| {
            w.model
                .rsplit_once('#')
                .map(|(_, e)| e)
                .filter(|e| !e.is_empty())
        })
        .unwrap_or("default")
        .to_string()
}

/// An idle worker that is switched off or past its end date shows as "off",
/// one resting shows as "cooling down", and a worker with a running or checking
/// task stays "working".
fn mark_off(workers: &mut [WorkerInfo], limits: &[(String, Limits)], now: i64) {
    for w in workers {
        if w.state == "working" {
            continue;
        }
        if let Some((_, limit)) = limits.iter().find(|(name, _)| name == &w.name) {
            if limit.off_why.is_some() || limit.ends_at.is_some_and(|end| now >= end) {
                w.state = "off";
            } else if limit.rests_until.is_some_and(|until| now < until) {
                w.state = "cooling down";
            }
        }
    }
}

fn settings_local(settings: &Settings, name: Option<&str>) -> Option<bool> {
    settings
        .workers
        .iter()
        .find(|w| Some(w.name.as_str()) == name || Some(w.model.as_str()) == name)
        .map(|w| w.local)
}

fn folder(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_string())
}

fn read_result(dir: &Path) -> Option<Value> {
    cache::RESULTS.get(&dir.join("result.json"), |path| {
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
    })
}

/// Counts the tests reported as passed by the check log of one attempt.
fn passed_checks(dir: &Path) -> Option<usize> {
    cache::PASSED_CHECKS.get(&dir.join("check-result.log"), |path| {
        let log = fs::read_to_string(path).ok()?;
        let tests = check::parse_tests(&log);
        let passed = tests.values().filter(|s| **s == check::Status::Pass);
        Some(passed.count()).filter(|n| *n > 0)
    })
}

/// Most bytes read from the end of `events.jsonl` for the board's step view.
const STEP_LOG_BYTES: u64 = 256 * 1024;

/// Step lines from the end of one attempt's `events.jsonl`, using `work::step_lines`.
/// A first line cut by the window is dropped, and a cut inside a character is tolerated.
fn step_lines_of_log(dir: &Path) -> Vec<String> {
    cache::STEP_LINES
        .get(&dir.join("events.jsonl"), read_step_lines)
        .unwrap_or_default()
}

fn read_step_lines(path: &Path) -> Option<Vec<String>> {
    let Ok(mut file) = fs::File::open(path) else {
        return None;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return None;
    };
    // One byte more, so a line that begins exactly at the limit is seen to be whole.
    let start = len.saturating_sub(STEP_LOG_BYTES + 1);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return None;
    }
    let mut bytes = Vec::new();
    if file
        .take(STEP_LOG_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return None;
    }
    if start > 0 {
        let end = bytes.iter().position(|&b| b == b'\n')?;
        return Some(work::step_lines(&String::from_utf8_lossy(
            &bytes[end + 1..],
        )));
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return None;
    };
    Some(work::step_lines(&text))
}

/// Reuses `step_lines_of_log` for parsing and takes the newest step as plain text.
fn newest_step(dir: &Path) -> Option<String> {
    step_lines_of_log(dir).last().map(|last| step_text(last))
}

fn step_text(line: &str) -> String {
    line.split_whitespace()
        .skip(2)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Last three steps of one attempt as plain text ("edit src/work.rs", "says ...").
fn recent_step_texts(dir: &Path) -> Vec<String> {
    step_lines_of_log(dir)
        .iter()
        .rev()
        .take(3)
        .rev()
        .map(|line| step_text(line))
        .filter(|text| !text.is_empty())
        .collect()
}

fn now() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    i64::try_from(secs).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{intake::Contract, queue::New};

    fn contract(goal: &str, path: &str) -> Contract {
        Contract::parse(&format!(
            "goal='{goal}'\ndone_when='d'\nkind='code'\npaths=['{path}']"
        ))
        .unwrap()
    }

    fn add(q: &mut Queue, key: &str, goal: &str, priority: i64) -> i64 {
        let project = if key == "issue" {
            Path::new("/projects/demo-shop")
        } else {
            Path::new("/projects/other")
        };
        q.add(&New {
            project,
            source: if key == "issue" { "github" } else { "file" },
            source_key: if key == "issue" { "126" } else { key },
            contract: &contract(goal, key),
            worker: None,
            priority,
        })
        .unwrap()
        .0
    }

    #[test]
    fn missing_or_broken_files_are_not_errors() {
        let home = tempfile::tempdir().unwrap();
        let empty = read(home.path()).unwrap();
        assert!(empty.cards.is_empty() && empty.workers.is_empty());
        assert!(!home.path().join("settings.toml").exists());

        fs::write(home.path().join("settings.toml"), "workers = 3").unwrap();
        fs::write(home.path().join("conyard.db"), "not a database").unwrap();
        let broken = read(home.path()).unwrap();
        assert!(broken.cards.is_empty() && broken.workers.is_empty());
    }

    #[test]
    fn reads_cards_workers_steps_and_proof() {
        let home = tempfile::tempdir().unwrap();
        let settings = "[[workers]]\nname='local-w'\ncli='opencode'\nmodel='a/b'\nlocal=true\n\
                        [[workers]]\nname='host-w'\ncli='claude'\nmodel='c/d'\n";
        fs::write(home.path().join("settings.toml"), settings).unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let by_issue = add(&mut q, "issue", "Fix the rounding", 0);
        let running = add(&mut q, "run", "Replace N+1 queries", 1);
        let review = add(&mut q, "rev", "Cache category counts", 1);

        let owner = queue::Owner {
            pid: 1,
            started: "x".into(),
        };
        let claim = q
            .claim(Some(running), &owner, |_| {
                Ok(("local-w".into(), "sha".into()))
            })
            .unwrap()
            .unwrap();
        let dir = home
            .path()
            .join("runs")
            .join(running.to_string())
            .join(claim.n.to_string());
        fs::create_dir_all(&dir).unwrap();
        let step = serde_json::json!({
            "type": "tool_use",
            "timestamp": 1_798_458_375_103_u64,
            "part": {"tool": "edit", "state": {"input": {"path": "src/work.rs"}}}
        })
        .to_string();
        fs::write(dir.join("events.jsonl"), format!("{step}\n")).unwrap();

        let c = q
            .claim(Some(review), &owner, |_| {
                Ok(("host-w".into(), "sha".into()))
            })
            .unwrap()
            .unwrap();
        q.step(&c, queue::State::Checking).unwrap();
        q.finish(
            &c,
            &queue::Ending {
                state: queue::State::Review,
                reason: None,
                session: None,
                patch: None,
                tokens_in: 1,
                tokens_out: 1,
            },
        )
        .unwrap();
        let review_dir = home
            .path()
            .join("runs")
            .join(review.to_string())
            .join(c.n.to_string());
        fs::create_dir_all(&review_dir).unwrap();
        fs::write(
            review_dir.join("result.json"),
            r#"{"local": false, "flags": ["deleted lines"], "tokens_in": 12, "tokens_out": 34}"#,
        )
        .unwrap();
        fs::write(review_dir.join("events.jsonl"), format!("{step}\n{step}\n")).unwrap();
        fs::write(
            review_dir.join("check-result.log"),
            "test a ... ok\ntest b ... ok\ntest result: ok. 2 passed; 0 failed\n",
        )
        .unwrap();
        q.reserve(review, "branch", "commit").unwrap();
        q.record_pull_request(review, "https://github.com/o/r/pull/404")
            .unwrap();
        q.record_review(
            review,
            Some(queue::Review::Approved),
            &[queue::Reviewer {
                login: "alice".into(),
                said: "approved".into(),
            }],
        )
        .unwrap();
        drop(q);

        let view = read(home.path()).unwrap();
        assert_eq!(view.cards.len(), 3);
        let found = |id| view.cards.iter().find(|c| c.id == id).unwrap();
        assert_eq!(found(by_issue).project, "demo-shop");
        assert_eq!(found(by_issue).issue, Some(126));
        assert_eq!(found(by_issue).goal, "Fix the rounding");
        assert_eq!(found(by_issue).done_when, "d");
        assert!(found(by_issue).waiting.is_some());
        let run = found(running);
        assert_eq!(run.state, queue::State::Running);
        assert_eq!(
            (run.attempt, run.step.as_deref()),
            (Some(1), Some("edit src/work.rs"))
        );
        assert!(run.seconds.is_some());
        assert_eq!(run.local, Some(true));
        let rev = found(review);
        assert_eq!(rev.checks, Some(2));
        assert_eq!((rev.tokens_in, rev.tokens_out), (12, 34));
        assert_eq!(
            rev.recent_steps,
            vec!["edit src/work.rs", "edit src/work.rs"]
        );
        assert_eq!(rev.flags, vec!["deleted lines"]);
        assert_eq!(rev.local, Some(false));
        assert_eq!(
            rev.pull_request.as_deref(),
            Some("https://github.com/o/r/pull/404")
        );
        assert_eq!(rev.review, Some(queue::Review::Approved));
        assert_eq!(rev.reviewers.len(), 1);
        assert_eq!(rev.reviewers[0].login, "alice");

        assert_eq!(view.workers.len(), 2);
        assert_eq!(view.workers[0].state, "working");
        assert_eq!(view.workers[0].tasks, vec![running]);
        assert_eq!(view.workers[1].state, "idle");
        assert!(view.workers[1].tasks.is_empty());
    }

    #[test]
    fn own_agent_covers_both_own_agent_and_direct_workers() {
        let home = tempfile::tempdir().unwrap();
        let settings = "[[workers]]\nname='own-w'\ncli='opencode'\nmodel='a/b'\nown_agent=true\n\
                        [[workers]]\nname='direct-w'\ncli='claude'\nmodel='c/d'\ndirect=true\n\
                        [[workers]]\nname='other-w'\ncli='opencode'\nmodel='e/f'\n";
        fs::write(home.path().join("settings.toml"), settings).unwrap();

        let view = read(home.path()).unwrap();
        let flags: Vec<_> = view
            .workers
            .iter()
            .map(|w| (w.name.as_str(), w.own_agent, w.reviews_only))
            .collect();
        assert_eq!(
            flags,
            [
                ("own-w", true, false),
                ("direct-w", false, true),
                ("other-w", false, false)
            ]
        );
    }

    #[test]
    fn a_worker_carries_its_effort_from_thinking_model_or_default() {
        let home = tempfile::tempdir().unwrap();
        let settings = "[[workers]]\nname='thinking-w'\ncli='claude'\nmodel='c/d#low'\nthinking='high'\n\
                        [[workers]]\nname='model-w'\ncli='claude'\nmodel='c/d#high'\n\
                        [[workers]]\nname='plain-w'\ncli='claude'\nmodel='c/d'\n";
        fs::write(home.path().join("settings.toml"), settings).unwrap();

        let view = read(home.path()).unwrap();
        let efforts: Vec<_> = view
            .workers
            .iter()
            .map(|w| (w.name.as_str(), w.effort.as_str()))
            .collect();
        assert_eq!(
            efforts,
            [
                ("thinking-w", "high"),
                ("model-w", "high"),
                ("plain-w", "default")
            ]
        );
    }

    #[test]
    fn a_worker_lists_every_active_task_in_order() {
        let settings: Settings =
            toml::from_str("[[workers]]\nname='w'\ncli='opencode'\nmodel='m'\n").unwrap();
        let card = |id, state, worker: Option<&str>| Card {
            id,
            goal: format!("Goal {id}"),
            done_when: String::new(),
            priority: 0,
            project: "demo-shop".into(),
            issue: None,
            state,
            reason: None,
            not_before: None,
            worker: worker.map(String::from),
            local: Some(true),
            seconds: None,
            waiting: None,
            attempt: None,
            step: None,
            recent_steps: Vec::new(),
            tokens_in: 0,
            tokens_out: 0,
            checks: None,
            took: None,
            flags: Vec::new(),
            pull_request: None,
            changed_at: 0,
            review: None,
            reviewers: Vec::new(),
            labels: Vec::new(),
            waits: None,
            code_review: None,
            reading: None,
            read_by: None,
            ci: None,
        };
        let cards = vec![
            card(10, queue::State::Running, Some("w")),
            card(8, queue::State::Checking, Some("m")),
            card(9, queue::State::Running, Some("w")),
            card(7, queue::State::Review, Some("w")),
            card(11, queue::State::Running, Some("other")),
        ];
        let list = workers(&settings, &cards);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].state, "working");
        assert_eq!(list[0].tasks, vec![8, 9, 10]);
    }

    fn worker_state(limit: impl FnOnce(&Queue), running: bool) -> &'static str {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("settings.toml"),
            "[[workers]]\nname='w'\ncli='opencode'\nmodel='m'\n",
        )
        .unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        if running {
            let id = add(&mut q, "run", "Replace N+1 queries", 0);
            let owner = queue::Owner {
                pid: 1,
                started: "x".into(),
            };
            q.claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
                .unwrap()
                .unwrap();
        }
        limit(&q);
        drop(q);
        read(home.path()).unwrap().workers[0].state
    }

    #[test]
    fn a_switched_off_worker_is_off() {
        assert_eq!(
            worker_state(|q| q.set_off("w", "paused").unwrap(), false),
            "off"
        );
    }

    #[test]
    fn an_ended_worker_is_off() {
        assert_eq!(
            worker_state(|q| q.set_ends_at("w", now() - 60).unwrap(), false),
            "off"
        );
    }

    #[test]
    fn a_worker_that_ends_in_the_future_stays_idle() {
        assert_eq!(
            worker_state(|q| q.set_ends_at("w", now() + 3600).unwrap(), false),
            "idle"
        );
    }

    #[test]
    fn an_off_worker_with_a_task_stays_working() {
        assert_eq!(
            worker_state(|q| q.set_off("w", "paused").unwrap(), true),
            "working"
        );
        assert_eq!(
            worker_state(|q| q.set_ends_at("w", now() - 60).unwrap(), true),
            "working"
        );
    }

    #[test]
    fn a_resting_worker_cools_down() {
        assert_eq!(
            worker_state(|q| q.set_rest("w", now() + 3600).unwrap(), false),
            "cooling down"
        );
    }

    #[test]
    fn a_worker_whose_rest_is_over_stays_idle() {
        assert_eq!(
            worker_state(|q| q.set_rest("w", now() - 60).unwrap(), false),
            "idle"
        );
    }

    #[test]
    fn an_off_or_ended_worker_cooling_down_is_off() {
        assert_eq!(
            worker_state(
                |q| {
                    q.set_rest("w", now() + 3600).unwrap();
                    q.set_off("w", "paused").unwrap();
                },
                false
            ),
            "off"
        );
        assert_eq!(
            worker_state(
                |q| {
                    q.set_rest("w", now() + 3600).unwrap();
                    q.set_ends_at("w", now() - 60).unwrap();
                },
                false
            ),
            "off"
        );
    }

    #[test]
    fn a_cooling_down_worker_with_a_task_stays_working() {
        assert_eq!(
            worker_state(|q| q.set_rest("w", now() + 3600).unwrap(), true),
            "working"
        );
    }

    #[test]
    fn a_broken_limits_table_changes_nothing() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("settings.toml"),
            "[[workers]]\nname='w'\ncli='opencode'\nmodel='m'\n",
        )
        .unwrap();
        let q = Queue::open(home.path()).unwrap();
        q.set_off("w", "paused").unwrap();
        drop(q);
        rusqlite::Connection::open(home.path().join("conyard.db"))
            .unwrap()
            .execute_batch("DROP TABLE worker_limits;")
            .unwrap();
        assert_eq!(read(home.path()).unwrap().workers[0].state, "idle");
    }

    #[test]
    fn reads_the_seconds_of_the_newest_result_json() {
        let home = tempfile::tempdir().unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let id = add(&mut q, "rev", "Cache category counts", 1);
        drop(q);

        for (n, json) in [
            (1, r#"{"seconds": 90}"#),
            (2, r#"{"seconds": 250, "flags": []}"#),
        ] {
            let dir = home
                .path()
                .join("runs")
                .join(id.to_string())
                .join(n.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("result.json"), json).unwrap();
        }

        let view = read(home.path()).unwrap();
        assert_eq!(
            view.cards.iter().find(|c| c.id == id).unwrap().took,
            Some(250)
        );
    }

    #[test]
    fn missing_or_broken_result_json_has_no_duration() {
        let home = tempfile::tempdir().unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let missing = add(&mut q, "one", "No run folder", 1);
        let broken = add(&mut q, "two", "Broken result", 1);
        let no_seconds = add(&mut q, "three", "No seconds field", 1);
        drop(q);

        let bad = home.path().join("runs").join(broken.to_string()).join("1");
        fs::create_dir_all(&bad).unwrap();
        fs::write(bad.join("result.json"), "{not json").unwrap();
        let plain = home
            .path()
            .join("runs")
            .join(no_seconds.to_string())
            .join("1");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("result.json"), r#"{"flags": []}"#).unwrap();

        let view = read(home.path()).unwrap();
        for id in [missing, broken, no_seconds] {
            assert_eq!(view.cards.iter().find(|c| c.id == id).unwrap().took, None);
        }
    }

    #[test]
    fn a_card_carries_the_labels_of_its_task() {
        let home = tempfile::tempdir().unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let id = add(&mut q, "issue", "Fix the rounding", 0);
        q.set_labels(id, &["area: web".into(), "bug".into(), "P0".into()])
            .unwrap();
        drop(q);

        let view = read(home.path()).unwrap();
        let card = view.cards.iter().find(|c| c.id == id).unwrap();
        assert_eq!(card.labels, ["area: web", "bug", "P0"]);
        assert!(card.flags.is_empty());
    }

    #[test]
    fn a_card_carries_whether_the_code_review_read_the_newest_commit() {
        let home = tempfile::tempdir().unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let id = add(&mut q, "issue", "Fix the rounding", 0);
        let owner = queue::Owner {
            pid: 1,
            started: "x".into(),
        };
        let c = q
            .claim(Some(id), &owner, |_| Ok(("local-w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        q.step(&c, queue::State::Checking).unwrap();
        q.finish(
            &c,
            &queue::Ending {
                state: queue::State::Review,
                reason: None,
                session: None,
                patch: None,
                tokens_in: 1,
                tokens_out: 1,
            },
        )
        .unwrap();
        q.reserve(id, "branch", "commit").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/404")
            .unwrap();
        q.record_code_review(id, "commit", Some(2)).unwrap();
        drop(q);

        let card = |c: &Card| (c.pull_request.is_some(), c.code_review);
        let view = read(home.path()).unwrap();
        assert_eq!(
            card(view.cards.iter().find(|c| c.id == id).unwrap()),
            (true, Some(queue::CodeReview::Read(Some(2))))
        );

        let mut q = Queue::open(home.path()).unwrap();
        q.record_newest_commit(id, "fix").unwrap();
        drop(q);
        let view = read(home.path()).unwrap();
        assert_eq!(
            card(view.cards.iter().find(|c| c.id == id).unwrap()),
            (true, Some(queue::CodeReview::Waiting))
        );
    }

    #[test]
    fn a_card_names_who_posted_the_newest_reading() {
        let home = tempfile::tempdir().unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let owner = queue::Owner {
            pid: 1,
            started: "x".into(),
        };
        let ready = |q: &mut Queue, key: &str, commit: &str| {
            let id = add(q, key, "Fix the rounding", 0);
            let c = q
                .claim(Some(id), &owner, |_| Ok(("local-w".into(), commit.into())))
                .unwrap()
                .unwrap();
            q.step(&c, queue::State::Checking).unwrap();
            q.finish(
                &c,
                &queue::Ending {
                    state: queue::State::Review,
                    reason: None,
                    session: None,
                    patch: None,
                    tokens_in: 1,
                    tokens_out: 1,
                },
            )
            .unwrap();
            q.reserve(id, "branch", commit).unwrap();
            q.record_pull_request(id, &format!("https://github.com/o/r/pull/{id}"))
                .unwrap();
            id
        };

        let posted = ready(&mut q, "issue", "commit");
        let r = q.begin_review(posted, "commit", "alice").unwrap();
        q.review_step(r, queue::reviews::Did::Posted).unwrap();
        q.record_code_review(posted, "commit", Some(0)).unwrap();

        let stopped = ready(&mut q, "other", "commit");
        let r = q.begin_review(stopped, "commit", "alice").unwrap();
        q.review_step(r, queue::reviews::Did::Posted).unwrap();
        let r = q.begin_review(stopped, "commit", "bob").unwrap();
        q.review_step(
            r,
            queue::reviews::Did::Stopped {
                why: "timed out".into(),
            },
        )
        .unwrap();
        q.record_code_review(stopped, "commit", Some(0)).unwrap();

        let none = ready(&mut q, "another", "commit");
        q.record_code_review(none, "commit", Some(0)).unwrap();

        // The reading of an older commit says nothing about the newest one.
        let newer = ready(&mut q, "newer", "commit");
        let r = q.begin_review(newer, "commit", "alice").unwrap();
        q.review_step(r, queue::reviews::Did::Posted).unwrap();
        q.record_code_review(newer, "commit", Some(0)).unwrap();
        q.record_newest_commit(newer, "fix").unwrap();
        drop(q);

        let view = read(home.path()).unwrap();
        let by = |id| {
            view.cards
                .iter()
                .find(|c| c.id == id)
                .unwrap()
                .read_by
                .as_deref()
        };
        assert_eq!(by(posted), Some("alice"));
        assert_eq!(by(stopped), None, "the newest reading stopped");
        assert_eq!(by(none), None, "nobody read it");
        assert_eq!(by(newer), None, "the newest commit waits");
    }

    #[test]
    fn reading_lasts_only_while_its_process_runs() {
        let r = queue::Reading {
            by: "alice".into(),
            since: 1000,
            pid: 42,
            started: "42@1000".into(),
        };
        assert_eq!(
            reading(Some(&r), |_| Some("42@1000".into())),
            Some(("alice".into(), 1000))
        );
        assert_eq!(reading(Some(&r), |_| Some("42@999".into())), None);
        assert_eq!(reading(Some(&r), |_| None), None);
        assert_eq!(reading(None, |_| Some("42@1000".into())), None);
    }

    #[test]
    fn waits_for_code_review_follows_the_rule() {
        let rows = [
            (
                queue::State::Review,
                None,
                Some(queue::CodeReview::Waiting),
                Some((true, "idle")),
                true,
            ),
            (
                queue::State::Review,
                Some(queue::Review::Approved),
                Some(queue::CodeReview::Waiting),
                Some((true, "idle")),
                false,
            ),
            (
                queue::State::Review,
                None,
                Some(queue::CodeReview::Read(None)),
                Some((true, "idle")),
                false,
            ),
            (
                queue::State::Review,
                None,
                Some(queue::CodeReview::Waiting),
                Some((true, "off")),
                false,
            ),
            (
                queue::State::Review,
                None,
                Some(queue::CodeReview::Waiting),
                Some((false, "idle")),
                false,
            ),
            (
                queue::State::Queued,
                None,
                Some(queue::CodeReview::Waiting),
                Some((true, "idle")),
                false,
            ),
        ];
        for (state, review, code_review, worker, want) in rows {
            let view = Overview {
                cards: vec![Card {
                    state,
                    review,
                    code_review,
                    ..Card::default()
                }],
                workers: worker
                    .map(|(reviews_only, state)| WorkerInfo {
                        name: "r".into(),
                        local: true,
                        effort: String::new(),
                        own_agent: false,
                        reviews_only,
                        state,
                        tasks: Vec::new(),
                    })
                    .into_iter()
                    .collect(),
                broken: Vec::new(),
            };
            assert_eq!(
                view.waits_for_code_review(&view.cards[0]),
                want,
                "{state:?} {review:?} {code_review:?} {worker:?}"
            );
        }
    }

    fn ci_card(said: Ci, state: queue::State, pr: bool) -> Card {
        Card {
            state,
            pull_request: pr.then(|| "https://github.com/o/r/pull/7".into()),
            ci: Some(queue::CiSeen { said, at: None }),
            ..Card::default()
        }
    }

    #[test]
    fn held_follows_what_github_said() {
        let view = Overview {
            cards: Vec::new(),
            workers: Vec::new(),
            broken: Vec::new(),
        };
        let failed = |name: &str| crate::ci::FailedCheck {
            name: name.into(),
            link: None,
        };
        assert_eq!(
            view.held(&ci_card(Ci::Passed, queue::State::Review, true)),
            None
        );
        assert_eq!(
            view.held(&ci_card(Ci::Nothing, queue::State::Review, true)),
            None
        );
        assert_eq!(
            view.held(&ci_card(
                Ci::Failed(vec![failed("build")]),
                queue::State::Review,
                true
            )),
            Some(Held::Failed("GitHub: build failed".into()))
        );
        assert_eq!(
            view.held(&ci_card(
                Ci::Failed(vec![failed("build"), failed("test"), failed("lint")]),
                queue::State::Review,
                true
            )),
            Some(Held::Failed("GitHub: build and 2 more failed".into()))
        );
        let mut asks = ci_card(
            Ci::Failed(vec![crate::ci::FailedCheck {
                name: "build".into(),
                link: None,
            }]),
            queue::State::Review,
            true,
        );
        asks.reason = Some("build fails on the main branch too\nmore".into());
        assert_eq!(
            view.held(&asks),
            Some(Held::Failed(
                "GitHub: build failed. build fails on the main branch too".into()
            ))
        );
        assert_eq!(
            view.held(&ci_card(Ci::Running, queue::State::Review, true)),
            Some(Held::Waits("GitHub is checking".into()))
        );
        assert_eq!(
            view.held(&ci_card(Ci::Unknown, queue::State::Review, true)),
            Some(Held::Waits(
                "What GitHub's checks say is not known yet".into()
            ))
        );
    }

    #[test]
    fn held_only_applies_to_review_cards_with_a_pull_request() {
        let view = Overview {
            cards: Vec::new(),
            workers: Vec::new(),
            broken: Vec::new(),
        };
        let seen = || {
            Ci::Failed(vec![crate::ci::FailedCheck {
                name: "build".into(),
                link: None,
            }])
        };
        for state in [
            queue::State::Queued,
            queue::State::Running,
            queue::State::Merged,
        ] {
            assert_eq!(view.held(&ci_card(seen(), state, true)), None);
        }
        assert_eq!(
            view.held(&ci_card(seen(), queue::State::Review, false)),
            None
        );
        assert_eq!(
            view.held(&Card {
                state: queue::State::Review,
                pull_request: Some("https://github.com/o/r/pull/7".into()),
                ..Card::default()
            }),
            None
        );
    }

    #[test]
    fn a_card_carries_what_githubs_checks_said() {
        let home = tempfile::tempdir().unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let id = add(&mut q, "issue", "Fix the rounding", 0);
        let owner = queue::Owner {
            pid: 1,
            started: "x".into(),
        };
        let c = q
            .claim(Some(id), &owner, |_| Ok(("local-w".into(), "c".into())))
            .unwrap()
            .unwrap();
        q.step(&c, queue::State::Checking).unwrap();
        q.finish(
            &c,
            &queue::Ending {
                state: queue::State::Review,
                reason: None,
                session: None,
                patch: None,
                tokens_in: 0,
                tokens_out: 0,
            },
        )
        .unwrap();
        q.reserve(id, "b", "c").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();
        let said = Ci::Failed(vec![crate::ci::FailedCheck {
            name: "build".into(),
            link: None,
        }]);
        q.record_ci(id, "c", &said).unwrap();
        drop(q);

        let view = read(home.path()).unwrap();
        let card = view.cards.iter().find(|c| c.id == id).unwrap();
        assert_eq!(card.ci.as_ref().map(|c| c.said.clone()), Some(said));
        assert_eq!(
            view.held(card),
            Some(Held::Failed("GitHub: build failed".into()))
        );
    }

    #[test]
    fn queued_cards_carry_what_they_wait_for_per_project() {
        let home = tempfile::tempdir().unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let demo = Path::new("/projects/demo-shop");
        let other = Path::new("/projects/other");
        let add = |q: &mut Queue, project: &Path, source: &str, key: &str, contract: &str| {
            q.add(&New {
                project,
                source,
                source_key: key,
                contract: &Contract::parse(contract).unwrap(),
                worker: None,
                priority: 0,
            })
            .unwrap()
            .0
        };
        let base = "goal='g'\ndone_when='d'\nkind='code'\n";
        let merged = add(
            &mut q,
            demo,
            "github",
            "166",
            &format!("{base}paths=['done.rs']"),
        );
        let owner = queue::Owner {
            pid: 1,
            started: "x".into(),
        };
        let claim = q
            .claim(Some(merged), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        q.step(&claim, queue::State::Checking).unwrap();
        q.finish(
            &claim,
            &queue::Ending {
                state: queue::State::Review,
                reason: None,
                session: None,
                patch: None,
                tokens_in: 0,
                tokens_out: 0,
            },
        )
        .unwrap();
        q.decide(merged, queue::State::Merged, None).unwrap();
        let running = add(
            &mut q,
            demo,
            "file",
            "run",
            &format!("{base}paths=['crates/web/assets/board.css']"),
        );
        q.claim(Some(running), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap();
        let held = add(
            &mut q,
            demo,
            "file",
            "held",
            &format!("{base}paths=['crates/web/assets/board.css']"),
        );
        let after = add(
            &mut q,
            demo,
            "file",
            "after",
            &format!("{base}paths=['a.rs']\nafter=[166, 200]"),
        );
        let free = add(
            &mut q,
            demo,
            "file",
            "free",
            &format!("{base}paths=['b.rs']\nafter=[166]"),
        );
        let across = add(
            &mut q,
            other,
            "file",
            "across",
            &format!("{base}paths=['c.rs']\nafter=[166]"),
        );
        drop(q);

        let view = read(home.path()).unwrap();
        let got = |id| {
            view.cards
                .iter()
                .find(|c| c.id == id)
                .unwrap()
                .waits
                .clone()
        };
        assert_eq!(
            got(held),
            Some(waits::Reason::Held(
                running,
                "crates/web/assets/board.css".into()
            ))
        );
        assert_eq!(got(after), Some(waits::Reason::After(200)));
        assert_eq!(got(free), Some(waits::Reason::FreeWorker));
        assert_eq!(got(across), Some(waits::Reason::After(166)));
        assert_eq!(got(running), None);
    }

    #[test]
    fn a_running_task_without_a_run_folder_has_no_step() {
        let home = tempfile::tempdir().unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let id = add(&mut q, "run", "Replace N+1 queries", 1);
        let owner = queue::Owner {
            pid: 1,
            started: "x".into(),
        };
        q.claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap();
        drop(q);
        let view = read(home.path()).unwrap();
        let card = view.cards.iter().find(|c| c.id == id).unwrap();
        assert_eq!(card.step, None);
        assert_eq!(card.checks, None);
        assert!(card.flags.is_empty());
    }

    fn step(tool: &str, detail: &str) -> String {
        serde_json::json!({
            "type": "tool_use",
            "timestamp": 1_798_458_375_103_u64,
            "part": {"tool": tool, "state": {"input": {"path": detail}}}
        })
        .to_string()
    }

    fn events(dir: &Path, text: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("events.jsonl"), text).unwrap();
    }

    #[test]
    fn reads_only_the_end_of_a_large_events_log() {
        let dir = tempfile::tempdir().unwrap();
        let newest = step("edit", "src/end.rs");
        let padding = "x".repeat(STEP_LOG_BYTES as usize + 77);
        events(dir.path(), &format!("{padding}\n{newest}\n"));
        assert_eq!(newest_step(dir.path()).as_deref(), Some("edit src/end.rs"));
        assert_eq!(recent_step_texts(dir.path()), vec!["edit src/end.rs"]);

        events(dir.path(), &format!("{padding}\n"));
        assert_eq!(newest_step(dir.path()), None);
        assert!(recent_step_texts(dir.path()).is_empty());
    }

    #[test]
    fn a_cut_inside_a_multibyte_character_does_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let newest = step("edit", "src/α.rs");
        // The window starts on the last byte of `€`, cuts that line, then holds the newest step.
        let pad = STEP_LOG_BYTES as usize - newest.len() - 3;
        events(dir.path(), &format!("€{}\n{}\n", "a".repeat(pad), newest));
        assert_eq!(newest_step(dir.path()).as_deref(), Some("edit src/α.rs"));
        assert_eq!(recent_step_texts(dir.path()), vec!["edit src/α.rs"]);
    }

    #[test]
    fn reads_a_small_events_log_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let first = step("edit", "src/one.rs");
        let second = step("read", "src/two.rs");
        let third = step("says", "done");
        events(dir.path(), &format!("{first}\n{second}\n{third}\n"));
        assert_eq!(newest_step(dir.path()).as_deref(), Some("says done"));
        assert_eq!(
            recent_step_texts(dir.path()),
            vec!["edit src/one.rs", "read src/two.rs", "says done"]
        );
    }

    #[test]
    fn a_line_that_begins_exactly_at_the_limit_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let step = |path: &str, fill: usize| {
            let output = "x".repeat(fill);
            format!(
                r#"{{"type":"tool_use","timestamp":1000,"part":{{"tool":"read","state":{{"input":{{"path":"{path}"}},"output":"{output}"}}}}}}"#
            ) + "\n"
        };
        let empty = step("whole.rs", 0).len();
        let whole = step("whole.rs", STEP_LOG_BYTES as usize - empty);
        assert_eq!(whole.len() as u64, STEP_LOG_BYTES);
        let log = dir.path().join("events.jsonl");
        fs::write(&log, step("before.rs", 10) + &whole).unwrap();
        let lines = step_lines_of_log(dir.path());
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("whole.rs"), "{lines:?}");
        // One byte longer, and its beginning is cut off.
        let longer = step("whole.rs", STEP_LOG_BYTES as usize - empty + 1);
        fs::write(&log, step("before.rs", 10) + &longer).unwrap();
        assert!(step_lines_of_log(dir.path()).is_empty());
    }

    #[test]
    fn idle_line_hides_while_a_card_runs_and_names_a_review_when_none_do() {
        let running = Card {
            id: 1,
            state: queue::State::Running,
            ..Card::default()
        };
        let review = Card {
            id: 2,
            state: queue::State::Review,
            ..Card::default()
        };
        let held = Card {
            id: 3,
            state: queue::State::Queued,
            waits: Some(waits::Reason::Held(2, "src/a.rs".into())),
            ..Card::default()
        };
        assert_eq!(idle_line(&[running, review.clone(), held.clone()]), None);
        assert_eq!(
            idle_line(&[review, held]),
            Some("1 result waits for your review".into())
        );
    }

    #[test]
    fn broken_lines_name_each_project_commit_and_last_error() {
        let home = tempfile::tempdir().unwrap();
        assert!(read(home.path()).unwrap().broken.is_empty());

        let q = Queue::open(home.path()).unwrap();
        q.set_broken(
            "/projects/demo-shop",
            "abcdef1234567890",
            "checking...\nerror[E0425]: cannot find value\n\nwarning: 1 warning\nerror: test failed\n   \n\u{202e}\n",
        )
        .unwrap();
        assert_eq!(
            read(home.path()).unwrap().broken,
            ["The main branch of demo-shop fails its checks at abcdef12: error: test failed"]
        );

        q.set_broken(
            "/projects/other/repo",
            "9999aaaa2222bbbb",
            "first\nlast line\n",
        )
        .unwrap();
        let two = read(home.path()).unwrap().broken;
        assert_eq!(two.len(), 2);
        assert!(two[0].contains("demo-shop"), "{two:?}");
        assert_eq!(
            two[1],
            "The main branch of repo fails its checks at 9999aaaa: last line"
        );

        q.set_broken(
            "/projects/demo-shop",
            "abcdef1234567890",
            &format!("head\n\u{1b}[31m\u{202e}{}\u{1b}[0m", "x".repeat(300)),
        )
        .unwrap();
        let long = &read(home.path()).unwrap().broken[0];
        assert!(
            long.ends_with(&format!("abcdef12: {}", "x".repeat(160))),
            "{long}"
        );
    }
}
