//! Works through the queue, and puts things right after a crash (PLAN section 10).

mod recovery;
mod view;

use view::list_from;
pub use view::{list, list_open, show};
pub(crate) use view::{newest_run, step_lines};

use crate::{
    agent::edit,
    fresh, grades,
    intake::{Contract, missing},
    limits, overview, prepared,
    process::{self, Family},
    project::Project,
    publish,
    queue::{
        Blocked, Claim, Ending, LEASE_S, New, Owner, Queue, RENEW, RenewError, State, Task,
        Unfinished,
    },
    run::{self, Halt, Place, Wait},
    runner, services,
    settings::Worker,
    waits,
    workspace::{Workspace, git},
};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Whether a task still counts as open: not merged, rejected or cancelled.
/// Pure: no files, no state.
pub fn is_open(state: State) -> bool {
    !matches!(state, State::Merged | State::Rejected | State::Cancelled)
}

/// How often the user pressed Ctrl-C.
static PRESSED: AtomicU32 = AtomicU32::new(0);

pub fn stopping() -> bool {
    PRESSED.load(Ordering::Relaxed) > 0
}

/// The first wait after an error, doubled each time, never past the limit.
const FIRST_WAIT: Duration = Duration::from_secs(2);
const MAX_WAIT: Duration = Duration::from_secs(60);

/// What an old worker says when the database was made by a newer Conyard.
const UPDATED: &str = "Conyard was updated. This worker ends, start it again.";

/// Waits longer after each error in a row and says each message only once.
/// Pure: no files, no state.
struct Backoff {
    errors: u32,
    last: Option<String>,
}

impl Backoff {
    fn new() -> Self {
        Backoff {
            errors: 0,
            last: None,
        }
    }

    /// Notes one error and answers how long to wait before the next try,
    /// and whether the message is new, so the same line is printed once.
    fn error(&mut self, why: &str) -> (Duration, bool) {
        let fresh = self.last.as_deref() != Some(why);
        self.last = Some(why.to_owned());
        self.errors = self.errors.saturating_add(1);
        let doubled = 2u64.saturating_pow(self.errors - 1);
        let secs = FIRST_WAIT.as_secs().saturating_mul(doubled);
        (Duration::from_secs(secs.min(MAX_WAIT.as_secs())), fresh)
    }

    /// A success starts over: the next error waits 2 seconds and its message is new.
    fn success(&mut self) {
        self.errors = 0;
        self.last = None;
    }
}

/// The own backoff and the time of the next try of one proven task.
struct PublishRetry {
    backoff: Backoff,
    next: Instant,
}

/// Connection pauses start at one minute, doubled each time up to 30 minutes.
/// After 8 in a row there is no pause: ask the user instead. Pure: no files, no state.
const FIRST_LATER: u64 = 60;
const MAX_LATER: u64 = 30 * 60;
const MAX_LATER_TRIES: i64 = 8;

/// A worker that is off, ended or over budget looks again after this pause,
/// forever. The user set the limits, so this never gives up or asks for help.
const LIMIT_PAUSE: Duration = Duration::from_secs(60);

/// How long a worker rests after its plan is used up when no reset time is known.
const REST_SECS: u64 = 3_600;
/// A provider may name a reset only seconds away, again and again. Each try starts the task
/// for nothing, so the worker always rests at least this long.
const SHORTEST_REST_SECS: i64 = 300;
/// A provider may report a reset weeks away, but waiting that long leaves the worker idle
/// for no gain: after seven days Conyard tries again, in case the limit has changed.
const LONGEST_REST_SECS: i64 = 7 * 24 * 3_600;

/// When a worker whose plan is used up may try again: the reset time of the provider, at
/// least five minutes and at most seven days from now, and an hour from now without a time
/// or with one that is past. A time that passed only just now, while the attempt came to its
/// end, still counts. Pure: no files, no clock.
fn rest_until(resets_at: Option<i64>, now: i64) -> i64 {
    let shortest = now.saturating_add(SHORTEST_REST_SECS);
    let longest = now.saturating_add(LONGEST_REST_SECS);
    resets_at
        .filter(|at| *at > now.saturating_sub(SHORTEST_REST_SECS))
        .map_or(now.saturating_add(REST_SECS as i64), |at| {
            at.clamp(shortest, longest)
        })
}

/// How long a broken base commit keeps every task of a project waiting.
/// After an hour tasks may try again, because the cause may have been the computer.
const BROKEN_REST: i64 = 3_600;

/// One common reason for every task of a project whose main branch fails its own checks.
/// Pure: no files, no clock.
fn broken_reason(commit: &str) -> String {
    let short: String = commit.chars().take(8).collect();
    if short.is_empty() {
        return "the main branch fails its own checks, so its tasks wait for a new commit".into();
    }
    format!("the main branch fails its own checks at {short}, so its tasks wait for a new commit")
}

/// Whether the memory of a broken main branch still holds back a task on that commit.
/// Pure: no files, no state.
fn still_broken(broken: &crate::queue::Broken, now: i64) -> bool {
    now.saturating_sub(broken.at) < BROKEN_REST
}

/// The first line and the end of the output, because errors stand at the end and the queue
/// keeps only 600 letters. Pure: no files, no state.
fn both_ends(why: &str) -> String {
    let (first, rest) = why.split_once('\n').unwrap_or((why, ""));
    format!("{first}\n{}", crate::check::tail(rest.trim_end(), 450))
}

/// Whether the untouched code passed its checks in this attempt. The agent starts only after
/// that, so its use is the sign. A task that ended with a question before it ran shows nothing.
/// Pure: no files, no state.
fn checks_passed(done: &run::Done) -> bool {
    match &done.outcome {
        Ok(_) => true,
        Err(Halt::BrokenMain(_)) => false,
        Err(_) => done.progress.tokens_in > 0,
    }
}

/// The base commit and the start time of this attempt, as recorded when it was claimed.
fn attempt_start(queue: &Queue, claim: &Claim) -> Option<(String, i64)> {
    queue
        .db
        .query_row(
            "SELECT base_sha, started_at FROM attempts WHERE id = ?1",
            [claim.attempt],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
}

fn later_pause(tries: i64) -> Option<Duration> {
    (tries < MAX_LATER_TRIES).then(|| {
        let doubled = 2_u64.saturating_pow(tries.clamp(0, 10) as u32);
        Duration::from_secs(FIRST_LATER.saturating_mul(doubled).min(MAX_LATER))
    })
}

/// One line with the reason and how long until the task goes on. Pure: no files, no state.
fn later_line(id: i64, why: &str, pause: Duration) -> String {
    format!(
        "Task {id} tries again in {} min because {why}.",
        pause.as_secs() / 60
    )
}

fn later_give_up(why: &str, tries: i64) -> String {
    format!("{why}; tried {tries} times in a row, so check the connection and retry")
}

fn blocked_why(blocked: Blocked) -> String {
    match blocked {
        Blocked::Ask(why) | Blocked::Later(why, _) | Blocked::Limited(why, _) => why,
    }
}

/// How many times to try saving an ending when the database cannot be written.
const SAVE_TRIES: u32 = 4;

/// Growing pause between tries to save an ending: 100 ms, 200 ms, 400 ms, ... Pure.
fn save_pause(try_n: u32) -> Duration {
    Duration::from_millis(100_u64.saturating_mul(2_u64.saturating_pow(try_n.min(4))))
}

/// A database error rather than a cancelled or taken-over task. The queue marks
/// every database failure with this prefix, and other refusals say why in plain words.
/// Pure: no files, no state.
fn cannot_save(why: &str) -> bool {
    why.starts_with("the task database failed:")
}

/// Saves an ending, trying again with a growing pause while the database cannot be
/// written. A cancelled or taken-over task is never tried again. Pure when `wait`
/// does not touch the clock; the worker passes `thread::sleep`.
fn save_with_retry(
    queue: &mut Queue,
    mut save: impl FnMut(&mut Queue) -> Result<(), String>,
    mut wait: impl FnMut(&mut Queue, Duration),
) -> Result<(), String> {
    let mut try_n = 0;
    loop {
        match save(queue) {
            Ok(()) => return Ok(()),
            Err(why) if cannot_save(&why) && try_n + 1 < SAVE_TRIES => {
                wait(queue, save_pause(try_n));
                try_n += 1;
            }
            Err(why) => return Err(why),
        }
    }
}

/// Attempts this process is executing now. Recovery never touches them.
static EXECUTING: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();

fn executing() -> &'static Mutex<HashSet<i64>> {
    EXECUTING.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Marks an attempt as being executed until this guard is dropped.
struct Executing(i64);

impl Executing {
    fn start(attempt: i64) -> Self {
        executing()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(attempt);
        Executing(attempt)
    }
}

impl Drop for Executing {
    fn drop(&mut self) {
        executing()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Sleeps through `seconds`, and leaves at once when the user presses Ctrl-C.
fn pause(seconds: Duration) {
    let until = Instant::now() + seconds;
    while !stopping() && Instant::now() < until {
        thread::sleep(Duration::from_millis(200));
    }
}

/// The `Hint:` line printed after a task was added when the contract looks too large.
/// Pure: no files, no state. Nothing when the contract has no hint.
fn hint_line(contract: &Contract) -> Option<String> {
    contract.size_hint().map(|hint| format!("Hint: {hint}"))
}

/// The `Hint:` lines for files the contract probably forgot. Pure: no files, no state.
fn missing_lines(found: &[(String, String)]) -> Vec<String> {
    found
        .iter()
        .map(|(path, name)| format!("Hint: {path} uses {name}, but the task may not change it."))
        .collect()
}

/// The `Hint:` lines for files that build a structure named in the contract. Pure: no files, no state.
fn builder_lines(built: &[missing::Built]) -> Vec<String> {
    built
        .iter()
        .map(|b| {
            let more = if b.more > 0 {
                format!(" and {} more", b.more)
            } else {
                String::new()
            };
            format!(
                "Hint: a new field on {} also changes: {}{more}.",
                b.name,
                b.files.join(", ")
            )
        })
        .collect()
}

/// At most three names of files, and how many more there are. Pure.
fn file_names(files: &[&str]) -> String {
    let more = files.len().saturating_sub(3);
    let tail = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!(
        "{}{tail}",
        files.iter().take(3).copied().collect::<Vec<_>>().join(", ")
    )
}

/// The `Hint:` line for existing tests that only a pattern in `paths` covers. Pure.
fn protected_line(files: &[String]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    Some(format!(
        "Hint: these existing tests stay protected, name each file in paths to let it change: {}.",
        file_names(&names)
    ))
}

/// The `Hint:` line for protected files of the main branch that a pattern in `paths` covers. Pure.
fn protected_pattern_line(
    paths: &[String],
    protected: &[String],
    files: &[String],
) -> Option<String> {
    let patterns: Vec<String> = paths
        .iter()
        .filter(|p| !prepared::plain(p))
        .cloned()
        .collect();
    if patterns.is_empty() {
        return None;
    }
    let mut entries = protected.to_vec();
    entries.extend(edit::ALWAYS_PROTECTED.iter().map(|p| (*p).to_string()));
    let (Ok(patterns), Ok(protected)) = (
        crate::project::globs(&patterns),
        crate::project::globs(&entries),
    ) else {
        return None;
    };
    let mut covered: Vec<&str> = files
        .iter()
        .map(String::as_str)
        .filter(|f| patterns.is_match(f) && protected.is_match(f))
        .collect();
    covered.sort_unstable();
    covered.dedup();
    if covered.is_empty() {
        return None;
    }
    Some(format!(
        "Hint: these files stay protected: {}.",
        file_names(&covered)
    ))
}

/// Hints about files of the main branch that the contract did not name.
/// Any error leaves it empty, so a warning never changes the add.
fn missing_hints(
    contract: &Contract,
    root: &Path,
    tests: &[String],
    protected: &[String],
) -> Vec<String> {
    let Ok(main) = crate::workspace::main_ref(root) else {
        return Vec::new();
    };
    let Ok(files) = missing::project_files(root, &main) else {
        return Vec::new();
    };
    let found = missing::find(
        &contract.goal,
        &contract.done_when,
        &contract.paths,
        files.iter().map(|(p, t)| (p.as_str(), t.as_str())),
    );
    let built = missing::builders(&contract.goal, &contract.done_when, &contract.paths, &files);
    let named: HashSet<&str> = built
        .iter()
        .flat_map(|b| b.files.iter().map(String::as_str))
        .collect();
    let found: Vec<_> = found
        .into_iter()
        .filter(|(path, _)| !named.contains(path.as_str()))
        .collect();
    let mut lines = missing_lines(&found);
    lines.extend(builder_lines(&built));
    let paths: Vec<String> = files.iter().map(|(p, _)| p.clone()).collect();
    if let Some(line) = protected_line(&missing::still_protected(&contract.paths, tests, &paths)) {
        lines.push(line);
    }
    if let Some(line) = protected_pattern_line(&contract.paths, protected, &paths) {
        lines.push(line);
    }
    lines
}

/// One more line after adding a task whose worker only does not answer.
const WAITING: &str = "The worker does not answer now, so the task waits.";

/// Checks the worker of a new task. True only when it just does not answer, so the
/// task may wait in the queue; any other problem refuses the add.
fn worker_waits(place: &Place, worker: Option<&str>) -> Result<bool, String> {
    match place.worker_or_later(worker) {
        Ok(_) => Ok(false),
        Err(None) => Ok(true),
        Err(Some(why)) => Err(why),
    }
}

/// The problems that stop a task before it is put in the queue, from the files of the main branch.
/// They name paths and words of an issue, so control characters are left out.
fn preparation(contract: &Contract, project: &Project) -> Result<Vec<String>, String> {
    let files: Vec<String> = git(
        &project.root,
        &["ls-tree", "-r", "--name-only", &project.base_sha],
    )?
    .lines()
    .map(str::to_string)
    .collect();
    let mut problems = prepared::stops(
        contract,
        &project.config.tests,
        &prepared::skipped(&project.config.checks),
        &files,
    )?;
    problems.extend(prepared::protected_paths(
        contract,
        &project.config.protected,
        &edit::ALWAYS_PROTECTED,
    )?);
    let plain = |p: String| p.chars().filter(|c| !c.is_control()).collect();
    Ok(problems.into_iter().map(plain).collect())
}

/// Refuses a task whose preparation has problems, unless a reason was given.
fn stops_add(problems: &[String], anyway: Option<&str>) -> Result<(), String> {
    if problems.is_empty() || anyway.is_some() {
        return Ok(());
    }
    let mut lines = vec!["The task was not added:".to_string()];
    lines.extend(problems.iter().map(|p| format!("- {p}")));
    lines.push("Correct it, or add it with --anyway \"REASON\".".to_string());
    Err(lines.join("\n"))
}

/// Says what is wrong with a task that got a reason. A known one was not added again.
fn says_anyway(problems: &[String], new: bool) {
    let what = if new { "Added anyway" } else { "Not prepared" };
    for p in problems {
        println!("{what}: {p}");
    }
}

/// Records the reason of `--anyway` in the history of the task, only when the preparation
/// had problems and this call added or updated the task. A well prepared task gets no such
/// event, also with a reason.
fn record_anyway(
    queue: &mut Queue,
    id: i64,
    changed: bool,
    problems: &[String],
    anyway: Option<&str>,
) -> Result<(), String> {
    match anyway.filter(|_| changed && !problems.is_empty()) {
        Some(reason) => queue.added_anyway(id, reason),
        None => Ok(()),
    }
}

/// `conyard add`
pub fn add(
    file: &Path,
    dir: &Path,
    worker: Option<&str>,
    priority: i64,
    anyway: Option<&str>,
) -> Result<(), String> {
    let place = Place::find()?;
    let (contract, project) = read(file, dir, &place.conyard_home)?;
    let problems = preparation(&contract, &project)?;
    stops_add(&problems, anyway)?;
    let waiting = worker_waits(&place, worker)?;
    let mut queue = Queue::open(&place.conyard_home)?;
    let key = serde_json::to_string(&contract).map_err(|e| e.to_string())?;
    let (id, new) = queue.add(&New {
        project: &project.root,
        source: "file",
        source_key: &key,
        contract: &contract,
        worker,
        priority,
    })?;
    record_anyway(&mut queue, id, new, &problems, anyway)?;
    let state = queue.task(id)?.state.name();
    if new {
        println!("Task {id} is {state}. Start the queue with: conyard work");
    } else {
        println!("This is already task {id}, and it is {state}.");
    }
    if waiting && new {
        println!("{WAITING}");
    }
    if let Some(line) = hint_line(&contract) {
        println!("{line}");
    }
    for line in missing_hints(
        &contract,
        &project.root,
        &project.config.tests,
        &project.config.protected,
    ) {
        println!("{line}");
    }
    says_anyway(&problems, new);
    Ok(())
}

/// The line `conyard add --issue` prints for the issue's task.
/// Pure: no files, no state.
fn issue_line(number: u64, task: i64, priority: i64, new: bool, updated: bool) -> String {
    if new {
        return format!("Issue {number} is now task {task}, with priority P{priority}.");
    }
    let end = if updated {
        "and was updated"
    } else {
        "and is unchanged"
    };
    format!("Issue {number} is already task {task}, with priority P{priority}, {end}.")
}

/// Adds a task, and tells whether it is new and whether a known one was updated by this call.
/// Its history before and after shows that, however fast one call follows another.
fn add_and_look(queue: &mut Queue, new: &New) -> Result<(i64, bool, bool), String> {
    let mut before = HashMap::new();
    for task in queue.tasks()? {
        before.insert(task.id, queue.events(task.id)?.len());
    }
    let (id, is_new) = queue.add(new)?;
    let events = queue.events(id)?;
    let since = before.get(&id).copied().unwrap_or(events.len());
    let updated = !is_new && events.iter().skip(since).any(|e| e.1 == "updated");
    Ok((id, is_new, updated))
}

/// `conyard add --issue`
pub fn add_issue(
    number: u64,
    dir: &Path,
    worker: Option<&str>,
    anyway: Option<&str>,
) -> Result<(), String> {
    let place = Place::find()?;
    let project = run::open_enabled(dir, &place.conyard_home)?;
    let issue = publish::read_issue(&project.root, number)?;
    let problems = preparation(&issue.contract, &project)?;
    stops_add(&problems, anyway)?;
    let waiting = worker_waits(&place, worker)?;
    let mut queue = Queue::open(&place.conyard_home)?;
    let (id, new, updated) = add_and_look(
        &mut queue,
        &New {
            project: &project.root,
            source: "github",
            source_key: &number.to_string(),
            contract: &issue.contract,
            worker,
            priority: issue.priority,
        },
    )?;
    queue.set_labels(id, &issue.labels)?;
    record_anyway(&mut queue, id, new || updated, &problems, anyway)?;
    println!("{}", issue_line(number, id, issue.priority, new, updated));
    if waiting && new {
        println!("{WAITING}");
    }
    if let Some(line) = hint_line(&issue.contract) {
        println!("{line}");
    }
    for line in missing_hints(
        &issue.contract,
        &project.root,
        &project.config.tests,
        &project.config.protected,
    ) {
        println!("{line}");
    }
    says_anyway(&problems, new);
    Ok(())
}

/// `conyard publish`
pub fn publish(id: i64) -> Result<(), String> {
    let place = Place::find()?;
    let mut queue = Queue::open(&place.conyard_home)?;
    match publish::publish(&place, &mut queue, id)? {
        publish::Published::Url(url) => println!("Task {id} waits for your review: {url}"),
        publish::Published::Busy => println!("Another Conyard is publishing task {id}."),
    }
    Ok(())
}

/// `conyard sync`
pub fn sync() -> Result<(), String> {
    let mut queue = open()?;
    publish::sync(&mut queue)
}

/// The two lines `conyard run` prints when its worker only does not answer.
fn waiting_lines(id: i64, worker: Option<&str>) -> [String; 2] {
    let why = match worker {
        Some(name) => format!("the worker {name} does not answer"),
        None => "no worker answers now".into(),
    };
    [
        format!("Task {id} waits, because {why}."),
        format!("Run `conyard work` to try it again, or `conyard cancel {id}` to stop it."),
    ]
}

/// `conyard run`: adds a task and works on it right away. True when it is proven.
pub fn run(file: &Path, dir: &Path, worker: Option<&str>) -> Result<bool, String> {
    let place = Place::find()?;
    // A worker that is not approved or not set up refuses the task. One that only does
    // not answer lets the task wait in the queue and try again by itself.
    let waiting = worker_waits(&place, worker)?;
    let (contract, project) = read(file, dir, &place.conyard_home)?;
    let mut queue = ready(&place)?;
    let owner = owner().map_err(blocked_why)?;
    let (id, _) = queue.add(&New {
        project: &project.root,
        source: "run",
        source_key: &format!("{:?}-{}", std::time::SystemTime::now(), std::process::id()),
        contract: &contract,
        worker,
        priority: 0,
    })?;
    if waiting {
        for line in waiting_lines(id, worker) {
            println!("{line}");
        }
        return Ok(false);
    }
    if !next(&place, &mut queue, &owner, Some(id), None).map_err(blocked_why)? {
        println!(
            "Task {id} waits, because another task is changing the same files or the queue kept changing. Run the command again later."
        );
    }
    Ok(queue.task(id)?.state == State::Review)
}

/// `conyard work`: takes tasks by priority until none is left, or for ever.
/// With `only`, tasks that name another worker stay queued; tasks without a
/// named worker run with it.
pub fn work(watch: bool, publish: bool, only: Option<&str>) -> Result<bool, String> {
    let place = Place::find()?;
    // The named worker must be approved and able before any task runs. When it only
    // fails to answer, its tasks wait in the queue and try again by themselves.
    if let Some(name) = only
        && let Err(Some(why)) = place.worker_or_later(Some(name))
    {
        return Err(why);
    }
    let mut queue = ready(&place)?;
    let owner = owner().map_err(blocked_why)?;
    if work_loop(&place, &mut queue, &owner, watch, publish, only)? {
        return Ok(true);
    }
    list_from(&queue, false)?;
    if queue.tasks()?.iter().any(|t| t.state == State::Queued) && !stopping() {
        println!(
            "\nThe queued tasks wait, because a result in review changes the same files, too many results wait for review, a worker did not answer, its limits forbid a start, or the queue kept changing."
        );
    }
    Ok(true)
}

/// Runs rounds of work on a prepared queue. True when this worker ended because a
/// newer Conyard made the database, after printing the one line about it.
fn work_loop(
    place: &Place,
    queue: &mut Queue,
    owner: &Owner,
    watch: bool,
    publish: bool,
    only: Option<&str>,
) -> Result<bool, String> {
    let mut asked = Instant::now();
    let mut errors = Backoff::new();
    let mut retries = HashMap::new();
    let mut over = HashMap::new();
    let mut sync_error: Option<String> = None;
    let publish_one = |queue: &mut Queue, id| publish::publish(place, queue, id);
    if publish {
        publish_proven(Instant::now(), queue, &mut retries, &publish_one, |line| {
            println!("{line}")
        })?;
        sync_or_say(queue, &mut sync_error);
    }
    while !stopping() {
        // An old worker must not take a task from a database made by a newer one.
        if queue.from_newer()? {
            println!("{UPDATED}");
            return Ok(true);
        }
        match next(place, queue, owner, None, only) {
            Err(Blocked::Ask(why)) if why == UPDATED => {
                println!("{why}");
                return Ok(true);
            }
            Ok(true) => {
                println!();
                errors.success();
            }
            // That task now waits for its time, so the ones behind it get their turn.
            Err(Blocked::Later(_, _) | Blocked::Limited(_, _)) => {}
            Ok(false) if !watch => break,
            Ok(false) => {
                thread::sleep(Duration::from_secs(2));
                // A merged pull request frees its files for the next task.
                if publish && asked.elapsed() > Duration::from_secs(60) {
                    sync_or_say(queue, &mut sync_error);
                    asked = Instant::now();
                }
            }
            Err(Blocked::Ask(why)) => {
                let (wait, fresh) = errors.error(&why);
                if fresh {
                    println!("{why}\n");
                }
                pause(wait);
            }
        }
        recovery::recover(place, queue, &mut over)?;
        if publish {
            publish_proven(Instant::now(), queue, &mut retries, &publish_one, |line| {
                println!("{line}")
            })?;
        }
    }
    Ok(false)
}

/// Says whether a sync error is new or changed, and what to remember after it.
/// A sync without an error forgets the last message. Pure: no files, no clock.
fn sync_error_step(last: Option<&str>, result: &Result<(), String>) -> (bool, Option<String>) {
    match result {
        Ok(()) => (false, None),
        Err(why) => (last != Some(why.as_str()), Some(why.clone())),
    }
}

/// Without a connection the work goes on, and the next try learns the same.
/// The error is printed only when its message changes.
fn sync_or_say(queue: &mut Queue, last_error: &mut Option<String>) {
    let result = publish::sync(queue);
    let (say, next) = sync_error_step(last_error.as_deref(), &result);
    *last_error = next;
    if say && let Err(why) = result {
        println!("GitHub was not asked: {why}");
    }
}

/// Tries proven tasks again after growing pauses, and says each reason only once.
fn publish_proven(
    now: Instant,
    queue: &mut Queue,
    retries: &mut HashMap<i64, PublishRetry>,
    mut publish: impl FnMut(&mut Queue, i64) -> Result<publish::Published, String>,
    mut say: impl FnMut(&str),
) -> Result<(), String> {
    for task in queue.tasks()? {
        let open = queue.publication(task.id)?.is_some_and(|p| p.url.is_some());
        // A proven repair still has to reach the pull request that is open already.
        if task.state != State::Review || (open && queue.repaired(task.id)?.is_none()) {
            retries.remove(&task.id);
            continue;
        }
        if retries.get(&task.id).is_some_and(|r| now < r.next) {
            continue;
        }
        match publish(queue, task.id) {
            Ok(publish::Published::Url(url)) => {
                retries.remove(&task.id);
                say(&format!("Task {} waits for your review: {url}\n", task.id))
            }
            // Another Conyard has this task; it will record the address.
            Ok(publish::Published::Busy) => {}
            // The result is safe in the queue, and `conyard publish` can try again.
            Err(why) => {
                let retry = retries.entry(task.id).or_insert_with(|| PublishRetry {
                    backoff: Backoff::new(),
                    next: now,
                });
                let (wait, fresh) = retry.backoff.error(&why);
                retry.next = now + wait;
                if fresh {
                    let what = if open {
                        "its repair is not in its pull request yet"
                    } else {
                        "has no pull request"
                    };
                    say(&format!("Task {} is proven, but {what}: {why}\n", task.id));
                }
            }
        }
    }
    Ok(())
}

fn read(file: &Path, dir: &Path, conyard_home: &Path) -> Result<(Contract, Project), String> {
    let text =
        fs::read_to_string(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    let contract = Contract::parse(&text)?;
    let project = run::open_enabled(dir, conyard_home)?;
    Ok((contract, project))
}

/// Everything that must be true before an agent may start.
pub fn ready(place: &Place) -> Result<Queue, String> {
    // The first Ctrl-C stops cleanly and puts the task back. The second one leaves at once;
    // the next start then cleans up. Both are wanted, so no note of an ended program stays.
    let home = place.conyard_home.clone();
    ctrlc::set_handler(move || {
        if PRESSED.fetch_add(1, Ordering::Relaxed) > 0 {
            services::forget_self(&home);
            std::process::exit(130);
        }
        eprintln!("\nStopping. Press Ctrl-C again to leave at once.");
    })
    .map_err(|e| format!("cannot listen for Ctrl-C: {e}"))?;
    place.locks_hold()?;
    let mut queue = Queue::open(&place.conyard_home)?;
    let mut over = HashMap::new();
    recovery::recover(place, &mut queue, &mut over)?;
    retire_runs(place, &queue)?;
    queue.forget_old_reviews(unix_now() - KEEP_RUNS.as_secs() as i64)?;
    retire_work(place, |pid| process::started(pid).is_some())?;
    Ok(queue)
}

/// Raw agent output is kept for 30 days, then removed for finished tasks (PLAN section 4).
/// The database is left alone: only `runs/<task id>` and `runs/review-<n>-<id>`
/// folders are removed.
const KEEP_RUNS: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The name of a review's run folder, made in `review.rs` as `review-<n>-<id>`.
fn is_review_run(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("review-") else {
        return false;
    };
    let Some((n, id)) = rest.split_once('-') else {
        return false;
    };
    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && run::work_id_pid(id).is_some()
}

fn retire_runs(place: &Place, queue: &Queue) -> Result<(), String> {
    let ended: HashSet<i64> = queue
        .tasks()?
        .into_iter()
        .filter(|t| !is_open(t.state))
        .map(|t| t.id)
        .collect();
    let Ok(entries) = fs::read_dir(place.conyard_home.join("runs")) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let task_id = name.parse::<i64>().ok().filter(|id| id.to_string() == name);
        if task_id.is_none() && !is_review_run(name) {
            continue;
        }
        if let Some(id) = task_id
            && !ended.contains(&id)
        {
            continue;
        }
        // `file_type` does not follow links, so a link with a fitting name stays.
        if !entry.file_type().is_ok_and(|f| f.is_dir()) {
            continue;
        }
        let dir = entry.path();
        let stale = newest_file(&dir).is_some_and(|at| {
            SystemTime::now()
                .duration_since(at)
                .is_ok_and(|age| age > KEEP_RUNS)
        });
        if stale {
            let _ = fs::remove_dir_all(&dir);
        }
    }
    Ok(())
}

/// Folders named by `run::new_id` (`<seconds>-<pid>`) belong to a `conyard check`
/// or a lock self-test. When that process is gone, nothing can be using them (PLAN section 10).
/// `alive` answers whether a process id still runs; `ready` passes `process::started`.
fn retire_work(place: &Place, alive: impl Fn(u32) -> bool) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(place.conyard_home.join("work")) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(pid) = run::work_id_pid(name) else {
            continue;
        };
        if !entry.file_type().is_ok_and(|f| f.is_dir()) || alive(pid) {
            continue;
        }
        let _ = fs::remove_dir_all(entry.path());
    }
    Ok(())
}

/// The newest regular file below `dir`, at any attempt depth.
fn newest_file(dir: &Path) -> Option<SystemTime> {
    let mut newest = None;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let found = if kind.is_dir() {
            newest_file(&entry.path())
        } else if kind.is_file() {
            entry.metadata().ok().and_then(|m| m.modified().ok())
        } else {
            None
        };
        if let Some(at) = found {
            newest = Some(newest.map_or(at, |old: SystemTime| old.max(at)));
        }
    }
    newest
}

/// The worker of `--only` by name and model, so a task stored under either one fits.
/// It is only looked up, not asked whether it answers: that is done once a task is there.
/// An error here comes back every round, and the wait grows with each one.
fn named(place: &Place, only: Option<&str>) -> Result<Option<(String, String)>, String> {
    only.map(|name| {
        let worker = place.settings.approved(name)?;
        Ok((worker.name.clone(), worker.model.clone()))
    })
    .transpose()
}

fn owner() -> Result<Owner, Blocked> {
    let pid = std::process::id();
    Ok(Owner {
        pid,
        started: process::started(pid)
            .ok_or_else(|| Blocked::Ask("cannot read when Conyard started".into()))?,
    })
}

/// Asks GitHub right after a task from an issue was taken whether its work is still needed.
/// Once for each start, and with nothing locked, so a slow GitHub holds up nobody else.
/// The question for a person, or nothing when the attempt may go on. Without an answer it
/// goes on, and the history says so.
fn question_before_start(
    queue: &mut Queue,
    claim: &Claim,
    told: &dyn Fn() -> bool,
) -> Result<Option<String>, String> {
    let task = &claim.task;
    let (source, number) = queue.source(task.id)?;
    if source != "github" {
        return Ok(None);
    }
    let known = queue.publication(task.id)?;
    let own = publish::OwnPr {
        task: task.id,
        url: known.as_ref().and_then(|p| p.url.as_deref()),
        branch: known.as_ref().map(|p| p.branch.as_str()),
        commit: known.as_ref().map(|p| p.commit.as_str()),
    };
    match publish::ask_needed(Path::new(&task.project), &number, &own, told) {
        // A cancel during the question: `run::execute` sees `told` first and ends the attempt.
        _ if told() => Ok(None),
        // Somebody saw this question and started the task again, so the answer was yes.
        Ok(Some(question)) if queue.was_asked(task.id, &question)? => Ok(None),
        Ok(question) => Ok(question),
        Err(why) => {
            queue.note(claim, "not_asked", &why)?;
            Ok(None)
        }
    }
}

/// Whether `worker` may start a task or a review now, by its switch, end date, rest and budget. The outer
/// error means that this could not be read.
pub(crate) fn may_start_now(
    place: &Place,
    worker: &str,
    now: i64,
) -> Result<Result<(), String>, String> {
    let limits = Queue::open_read_only(&place.conyard_home)?.limits(worker)?;
    let used = if limits.budget_requests.is_some() || limits.budget_tokens.is_some() {
        limits::used_in_meter(&place.conyard_home, worker, now)?
    } else {
        limits::no_use()
    };
    Ok(limits::may_start(&limits, &used, now))
}

/// The one line said when `origin` did not answer, with only the first line of why.
fn origin_error_line(id: i64, why: &str) -> String {
    let first = why.trim().lines().next().unwrap_or("");
    format!(
        "Task {id} starts from the code this computer has, because origin did not answer: {first}"
    )
}

/// The worker and enabled project for `task`, or why it waits. The limits of each worker are
/// checked before it is asked whether it answers.
fn base_of<'a>(
    place: &'a Place,
    task: &Task,
    only: Option<&str>,
    waiting: &RefCell<Option<(i64, String, Duration, i64)>>,
) -> Result<(&'a Worker, Project), Blocked> {
    let name = task.worker.as_deref().or(only);
    let now = unix_now();
    let read_error = RefCell::new(None);
    let may = |worker: &Worker| -> Result<(), String> {
        match may_start_now(place, &worker.name, now) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(why)) => Err(why),
            Err(why) => {
                *read_error.borrow_mut() = Some(why.clone());
                Err(why)
            }
        }
    };
    let worker = match place.worker_or_wait(name, &may) {
        Ok(worker) => worker,
        Err(Wait::Limited(why)) => {
            if let Some(why) = read_error.into_inner() {
                return Err(Blocked::Ask(why));
            }
            let pause = LIMIT_PAUSE;
            let until = now.saturating_add(pause.as_secs() as i64);
            *waiting.borrow_mut() = Some((task.id, why.clone(), pause, until));
            return Err(Blocked::Limited(why, until));
        }
        Err(Wait::Silent) => {
            let why = run::silent_why(name, None);
            let tries = Queue::open_read_only(&place.conyard_home)
                .map_err(Blocked::Ask)?
                .postponements(task.id)
                .map_err(Blocked::Ask)?;
            let Some(pause) = later_pause(tries) else {
                return Err(Blocked::Ask(later_give_up(&why, tries)));
            };
            let until = now.saturating_add(pause.as_secs() as i64);
            *waiting.borrow_mut() = Some((task.id, why.clone(), pause, until));
            return Err(Blocked::Later(why, until));
        }
        Err(Wait::Ask(why)) => return Err(Blocked::Ask(why)),
    };
    if let Err(why) = fresh::fetch(Path::new(&task.project), SystemTime::now()) {
        eprintln!("{}", origin_error_line(task.id, &why));
    }
    let mut project = run::open_enabled(Path::new(&task.project), &place.conyard_home)?;
    let queue = Queue::open_read_only(&place.conyard_home).map_err(Blocked::Ask)?;
    if queue.repair(task.id).map_err(Blocked::Ask)?.is_some() {
        // The earlier change fits exactly there, and its pull request rests on it.
        project.base_sha = queue.base(task.id).map_err(Blocked::Ask)?;
    }
    let broken = queue
        .broken(&task.project, &project.base_sha)
        .map_err(Blocked::Ask)?;
    if broken.is_some_and(|b| still_broken(&b, now)) {
        // Looks again soon: a new commit may come at any time.
        let why = broken_reason(&project.base_sha);
        let until = now.saturating_add(LIMIT_PAUSE.as_secs() as i64);
        *waiting.borrow_mut() = Some((task.id, why.clone(), LIMIT_PAUSE, until));
        return Err(Blocked::Limited(why, until));
    }
    Ok((worker, project))
}

/// Runs the next task. False when none may run now. `only` is the worker named
/// by `--only`: tasks that name another worker are left queued and block nothing.
/// A worker that does not answer waits after `later_pause`; one whose limits
/// forbid a start waits after `LIMIT_PAUSE` and never gives up.
fn next(
    place: &Place,
    queue: &mut Queue,
    owner: &Owner,
    id: Option<i64>,
    only: Option<&str>,
) -> Result<bool, Blocked> {
    let named = named(place, only)?;
    let chosen = RefCell::new(None);
    let waiting = RefCell::new(None);
    let claim = match queue.claim_only(
        id,
        named
            .as_ref()
            .map(|(name, model)| (name.as_str(), model.as_str())),
        owner,
        |task| {
            let (worker, project) = base_of(place, task, only, &waiting)?;
            let found = (worker.name.clone(), project.base_sha.clone());
            *chosen.borrow_mut() = Some((project, worker));
            Ok(found)
        },
    ) {
        Ok(claim) => claim,
        Err(why) => return Err(Blocked::Ask(why)),
    };
    // A look that was thrown away (the task changed meanwhile) leaves no wait behind:
    // only a wait the queue recorded for this task counts.
    if let Some((id, why, pause, until)) = waiting.into_inner() {
        let recorded = queue.task(id).map_err(Blocked::Ask)?;
        if recorded.not_before == Some(until) && recorded.reason.as_deref() == Some(why.as_str()) {
            println!("{}", later_line(id, &why, pause));
            return Err(Blocked::Later(why, until));
        }
    }
    let (Some(claim), Some((project, worker))) = (claim, chosen.into_inner()) else {
        return Ok(false);
    };
    let _awake = Awake::start();
    let _executing = Executing::start(claim.attempt);

    let (lost, done) = (&AtomicBool::new(false), &AtomicBool::new(false));
    let told = move || stopping() || lost.load(Ordering::Relaxed);
    let result = thread::scope(|s| {
        s.spawn(|| recovery::keep_alive(place, &claim, lost, done));
        let result = match question_before_start(queue, &claim, &told) {
            Ok(Some(question)) => Ok(run::Done {
                outcome: Err(Halt::Ask(question)),
                progress: runner::Progress::default(),
            }),
            Ok(None) => earlier_of(queue, claim.task.id).and_then(|earlier| {
                let steps = RefCell::new(&mut *queue);
                let step = |to: State| steps.borrow_mut().step(&claim, to);
                let earlier = earlier.as_ref();
                run::execute(place, &project, &claim, worker, &step, &told, earlier)
            }),
            Err(why) => Err(why),
        };
        done.store(true, Ordering::Relaxed);
        result
    });

    let run_dir = place.run_dir(claim.task.id, claim.n);
    let patch = run_dir.join(run::PATCH);
    let patch = fs::metadata(&patch)
        .is_ok_and(|m| m.len() > 0)
        .then(|| patch.display().to_string());
    if end_attempt(queue, &claim, result, patch.as_deref())? {
        return Err(Blocked::Ask(UPDATED.into()));
    }
    Ok(true)
}

/// The result that this task's repair goes on from, or nothing when it has no repair. A repair
/// is a further attempt of the same task, so the earlier change is the last one kept for it.
fn earlier_of(queue: &Queue, id: i64) -> Result<Option<run::Earlier>, String> {
    let Some((_, _, proof)) = queue.repair(id)? else {
        return Ok(None);
    };
    let patch = queue.patch(id)?.ok_or("the earlier change is gone")?;
    Ok(Some(run::Earlier {
        patch: patch.into(),
        proof,
    }))
}

/// Ends a claimed task after an attempt. True when an error came from a database
/// made by a newer Conyard: the task goes back with postpone and the time now,
/// never to needs_you, so the new worker can take it at once.
fn end_attempt(
    queue: &mut Queue,
    claim: &Claim,
    result: Result<run::Done, String>,
    patch: Option<&str>,
) -> Result<bool, Blocked> {
    end_attempt_with(queue, claim, result, patch, |_, pause| thread::sleep(pause))
}

/// The same ending with an injected pause, so a failed save can be tested
/// without sleeping or a real database lock.
fn end_attempt_with(
    queue: &mut Queue,
    claim: &Claim,
    result: Result<run::Done, String>,
    patch: Option<&str>,
    wait: impl FnMut(&mut Queue, Duration),
) -> Result<bool, Blocked> {
    let updated = result.is_err() && queue.from_newer().map_err(Blocked::Ask)?;
    // A refused key or an empty account switches the worker off; its task only waits.
    let off = match &result {
        Ok(run::Done {
            outcome: Err(Halt::Off(why)),
            ..
        }) => Some(*why),
        _ => None,
    };
    // The worker of this attempt, even when the task no longer names it.
    let name = queue
        .attempts(claim.task.id)
        .ok()
        .and_then(|rows| {
            rows.into_iter()
                .find(|a| a.id == claim.attempt)
                .map(|a| a.worker)
        })
        .or_else(|| claim.task.worker.clone())
        .unwrap_or_default();
    let off_claim = off.map(|why| {
        // The same text for the worker and its task: the next look at the queue writes the
        // text of the worker over that of the task, and the way out must not get lost.
        let why = format!("{why}; switch it on again with conyard worker {name} --on");
        (why, name.clone())
    });
    // An attempt that somebody else took over meanwhile says nothing about the worker of now.
    if let Some((why, name)) = &off_claim
        && queue.renew(claim).is_ok()
    {
        let already = queue
            .limits(name)
            .ok()
            .is_some_and(|limits| limits.off_why.is_some());
        if !already {
            match queue.set_off(name, why) {
                Ok(()) => println!("\n{name} is switched off: {why}"),
                Err(err) => println!("Could not switch {name} off: {err}"),
            }
        }
    }
    let off_reason = off_claim.map(|(why, _)| why);
    // A broken main branch is remembered for its base commit, so every task of the project
    // waits with one common reason until a new commit arrives. An ending after the checks passed
    // clears that. A stopped attempt and an error of Conyard say nothing about the checks.
    let broken_main = match &result {
        Ok(run::Done {
            outcome: Err(Halt::BrokenMain(why)),
            ..
        }) => Some(why.as_str()),
        _ => None,
    };
    let attempt = attempt_start(queue, claim);
    let base = attempt.as_ref().map(|(sha, _)| sha.as_str()).unwrap_or("");
    let broken_text = broken_main.map(|_| broken_reason(base));
    // Without a known commit nothing is remembered, because no task would find it.
    if let Some(why) = broken_main
        && !base.is_empty()
        && queue.renew(claim).is_ok()
        && let Err(err) = queue.set_broken(&claim.task.project, base, &both_ends(why))
    {
        println!("Could not remember the broken base: {err}");
    }
    let checks_passed = result.as_ref().is_ok_and(checks_passed);
    if checks_passed
        && let Some((base, started_at)) = &attempt
        && let Err(err) = queue.clear_broken(&claim.task.project, base, *started_at)
    {
        println!("Could not clear the broken base: {err}");
    }
    // A used-up plan rests the worker until the provider works again; its task waits and stays queued.
    let resets_at = result.as_ref().ok().and_then(|d| d.progress.resets_at);
    let used_up_until = matches!(
        &result,
        Ok(run::Done {
            outcome: Err(Halt::UsedUp),
            ..
        })
    )
    .then(|| {
        let until = rest_until(resets_at, unix_now());
        // As above: only the owner of the attempt may say something about the worker.
        if queue.renew(claim).is_ok()
            && let Err(err) = queue.set_rest(&name, until)
        {
            println!("Could not rest {name}: {err}");
        }
        // The task itself looks again soon, because another worker may be free to do it. The
        // one that rests is refused at every look until its rest is over.
        unix_now().saturating_add(LIMIT_PAUSE.as_secs() as i64)
    });
    // A task that stopped only because of the connection keeps its worker and gets another try.
    let later = match &result {
        Ok(done) => match &done.outcome {
            Err(Halt::Later(why)) => Some((why.as_str(), queue.postponements(claim.task.id)?)),
            _ => None,
        },
        _ => None,
    };
    let pause = later.and_then(|(_, tries)| later_pause(tries));
    let ask_later =
        later.and_then(|(why, tries)| (pause.is_none()).then(|| later_give_up(why, tries)));
    let (state, reason, progress) = match &result {
        Ok(d) => match &d.outcome {
            Ok(_) => (State::Review, None, Some(&d.progress)),
            Err(Halt::Ask(why)) => (State::NeedsYou, Some(why.as_str()), Some(&d.progress)),
            Err(Halt::Later(_)) => (
                if ask_later.is_some() {
                    State::NeedsYou
                } else {
                    State::Queued
                },
                ask_later.as_deref().or_else(|| later.map(|(why, _)| why)),
                Some(&d.progress),
            ),
            Err(Halt::Off(_)) => (State::Queued, off_reason.as_deref(), Some(&d.progress)),
            Err(Halt::UsedUp) => (State::Queued, Some(run::USED_UP), Some(&d.progress)),
            Err(Halt::BrokenMain(_)) => (State::Queued, broken_text.as_deref(), Some(&d.progress)),
            Err(Halt::Told) => (State::Queued, None, Some(&d.progress)),
        },
        Err(why) => (State::NeedsYou, Some(why.as_str()), None),
    };
    let ended = save_with_retry(
        queue,
        |queue| {
            queue.renew(claim).map_err(String::from).and_then(|_| {
                let tokens_in = progress.map(|p| p.tokens_in);
                let tokens_out = progress.map(|p| p.tokens_out);
                let session = progress.and_then(|p| p.session.as_deref());
                if updated {
                    return queue.postpone(
                        claim,
                        UPDATED,
                        unix_now(),
                        tokens_in,
                        tokens_out,
                        session,
                        false,
                    );
                }
                if let Some(why) = &off_reason {
                    return queue.postpone(
                        claim,
                        why,
                        unix_now().saturating_add(LIMIT_PAUSE.as_secs() as i64),
                        tokens_in,
                        tokens_out,
                        session,
                        false,
                    );
                }
                if let Some(why) = &broken_text {
                    return queue.postpone(
                        claim,
                        why,
                        unix_now().saturating_add(LIMIT_PAUSE.as_secs() as i64),
                        tokens_in,
                        tokens_out,
                        session,
                        false,
                    );
                }
                if let Some(until) = used_up_until {
                    return queue.postpone(
                        claim,
                        run::USED_UP,
                        until,
                        tokens_in,
                        tokens_out,
                        session,
                        false,
                    );
                }
                if let (Some((why, _)), Some(pause)) = (later, pause) {
                    return queue.postpone(
                        claim,
                        why,
                        unix_now().saturating_add(pause.as_secs() as i64),
                        tokens_in,
                        tokens_out,
                        session,
                        true,
                    );
                }
                queue.finish(
                    claim,
                    &Ending {
                        state,
                        reason,
                        session,
                        patch,
                        tokens_in: tokens_in.unwrap_or(0),
                        tokens_out: tokens_out.unwrap_or(0),
                    },
                )
            })
        },
        wait,
    );
    if let Err(why) = ended {
        // Cancelled, or taken over after a long sleep. The database already knows better.
        // An ending that still could not be saved is left for recovery to interrupt.
        println!("The result is dropped: {why}.");
        return Ok(false);
    }
    if updated {
        return Ok(true);
    }
    if let (Some((why, _)), Some(pause)) = (later, pause) {
        println!("{}", later_line(claim.task.id, why, pause));
    } else if used_up_until.is_some() {
        println!("{}", later_line(claim.task.id, run::USED_UP, LIMIT_PAUSE));
    } else if let Some(why) = &broken_text {
        println!("{}", later_line(claim.task.id, why, LIMIT_PAUSE));
    } else if let Some(ask) = &ask_later {
        println!("\nNEEDS YOU: {ask}");
    }
    result
        .map(|_| false)
        .map_err(|why| Blocked::Ask(format!("NEEDS YOU: {why}")))
}

/// Keeps the Mac awake while a task runs.
struct Awake(Option<Child>);

impl Awake {
    fn start() -> Self {
        let pid = std::process::id().to_string();
        let child = Command::new("/usr/bin/caffeinate")
            .args(["-i", "-w", &pid])
            .stdin(Stdio::null())
            .spawn();
        Awake(child.ok())
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn open() -> Result<Queue, String> {
    Queue::open(&Place::find()?.conyard_home)
}

/// Whether the whole patch is already in the project's files. Asks git to undo it
/// with `--check` only, so no file is ever changed. True when every change of the
/// patch is present; a patch that is missing, partial or shifted afterwards does
/// not fit and gives false.
fn already_applied(root: &Path, patch: &Path) -> bool {
    let file = patch.display().to_string();
    git(root, &["apply", "--reverse", "--check", "--binary", &file]).is_ok()
}

/// `conyard apply`: puts a proven patch into the project's files, without a commit.
/// When the whole patch is already in the files, the task is closed as merged.
pub fn apply(id: i64) -> Result<(), String> {
    let mut queue = open()?;
    let task: Task = queue.task(id)?;
    if task.state != State::Review {
        return Err(format!("task {id} is {}, not proven", task.state.name()));
    }
    let patch = queue.patch(id)?.ok_or("the patch is gone")?;
    let root = Path::new(&task.project);
    let refused = match git(root, &["apply", "--binary", "--whitespace=nowarn", &patch]) {
        Ok(_) => {
            queue.decide(id, State::Merged, Some("applied by the user"))?;
            println!(
                "Applied to {}. Look at it with git diff, then commit it.",
                task.project
            );
            return Ok(());
        }
        Err(why) => why,
    };
    // The patch may already be in the files; then there is nothing left to apply.
    if already_applied(root, Path::new(&patch)) {
        queue.decide(id, State::Merged, Some("was already applied"))?;
        println!("Task {id} is merged: the patch was already applied.");
        return Ok(());
    }
    Err(format!(
        "the patch does not fit your files any more. Nothing was changed.\n{refused}"
    ))
}

/// `conyard reject`, `retry` and `cancel`
pub fn decide(id: i64, to: State, why: Option<&str>) -> Result<(), String> {
    open()?.decide(id, to, why)?;
    println!("Task {id} is now {}.", to.name());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::recovery::recover_with;
    use super::*;
    use crate::settings::Settings;
    use std::{cell::Cell, fs::File, path::PathBuf, time::UNIX_EPOCH};

    const OLD: Duration = Duration::from_secs(31 * 24 * 60 * 60);
    const RECENT: Duration = Duration::from_secs(2 * 24 * 60 * 60);

    fn test_owner() -> Owner {
        Owner {
            pid: 1,
            started: "x".into(),
        }
    }

    #[test]
    fn only_the_call_that_changed_a_task_says_so() {
        let home = tempfile::tempdir().unwrap();
        let mut queue = Queue::open(home.path()).unwrap();
        let mut add = |path: &str| {
            let text = format!("goal='g'\ndone_when='d'\npaths=['{path}']\nkind='code'\n");
            let new = New {
                project: Path::new("/p"),
                source: "github",
                source_key: "7",
                contract: &Contract::parse(&text).unwrap(),
                worker: None,
                priority: 2,
            };
            let (_, new, updated) = add_and_look(&mut queue, &new).unwrap();
            (new, updated)
        };
        // All within the same second.
        assert_eq!(add("a"), (true, false));
        assert_eq!(add("a"), (false, false));
        assert_eq!(add("b"), (false, true));
        assert_eq!(add("b"), (false, false));
    }

    #[test]
    fn issue_line_says_new_updated_and_unchanged() {
        assert_eq!(
            issue_line(7, 3, 2, true, false),
            "Issue 7 is now task 3, with priority P2."
        );
        assert_eq!(
            issue_line(7, 3, 2, false, true),
            "Issue 7 is already task 3, with priority P2, and was updated."
        );
        assert_eq!(
            issue_line(7, 3, 2, false, false),
            "Issue 7 is already task 3, with priority P2, and is unchanged."
        );
    }

    #[test]
    fn is_open_covers_all_nine_states() {
        let cases = [
            (State::Proposed, true),
            (State::Queued, true),
            (State::Running, true),
            (State::Checking, true),
            (State::Review, true),
            (State::NeedsYou, true),
            (State::Merged, false),
            (State::Rejected, false),
            (State::Cancelled, false),
        ];
        assert_eq!(cases.len(), 9);
        for (state, open) in cases {
            assert_eq!(is_open(state), open, "{} was wrong", state.name());
        }
    }

    #[test]
    fn sync_error_is_said_only_when_it_changes() {
        let mut last: Option<String> = None;
        let mut step = |result: &Result<(), String>| {
            let (say, next) = sync_error_step(last.as_deref(), result);
            last = next;
            say
        };
        let one = Err("no gh".into());
        let other = Err("bad token".into());
        assert!(step(&one));
        assert!(!step(&one));
        assert!(step(&other));
        // The same error as before the success is news again.
        assert!(!step(&Ok(())));
        assert!(step(&other));
    }

    pub(super) struct Fixture {
        _home: tempfile::TempDir,
        pub(super) place: Place,
        pub(super) queue: Queue,
    }

    impl Fixture {
        pub(super) fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let place = Place {
                home: home.path().to_path_buf(),
                conyard_home: home.path().join(".conyard"),
                settings: Settings::load(home.path()).unwrap(),
            };
            let queue = Queue::open(&place.conyard_home).unwrap();
            Self {
                _home: home,
                place,
                queue,
            }
        }

        fn folder(&self, task: i64) -> PathBuf {
            self.place.run_dir(task, 1).parent().unwrap().to_path_buf()
        }

        pub(super) fn add(&mut self, key: &str) -> i64 {
            self.add_for(key, None)
        }

        fn add_for(&mut self, key: &str, worker: Option<&str>) -> i64 {
            let text = format!("goal='g'\ndone_when='d'\nkind='code'\npaths=['{key}']");
            let contract = Contract::parse(&text).unwrap();
            self.queue
                .add(&New {
                    project: Path::new("/p"),
                    source: "test",
                    source_key: key,
                    contract: &contract,
                    worker,
                    priority: 0,
                })
                .unwrap()
                .0
        }

        pub(super) fn claim(&mut self, id: i64) -> Claim {
            let owner = Owner {
                pid: 1,
                started: "x".into(),
            };
            self.queue
                .claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
                .unwrap()
                .unwrap()
        }

        /// Moves a new task into `state` through the queue's own transitions.
        fn in_state(&mut self, state: State) -> i64 {
            let id = self.add(state.name());
            match state {
                State::Queued | State::Proposed | State::Cancelled | State::NeedsYou => {
                    if state == State::Cancelled {
                        self.queue.decide(id, state, None).unwrap();
                    }
                    if state == State::NeedsYou {
                        let c = self.claim(id);
                        self.queue.step(&c, State::Checking).unwrap();
                        self.queue
                            .finish(
                                &c,
                                &Ending {
                                    state,
                                    reason: Some("question"),
                                    session: None,
                                    patch: None,
                                    tokens_in: 0,
                                    tokens_out: 0,
                                },
                            )
                            .unwrap();
                    }
                }
                State::Running => {
                    self.claim(id);
                }
                State::Checking => {
                    let c = self.claim(id);
                    self.queue.step(&c, State::Checking).unwrap();
                }
                _ => {
                    let c = self.claim(id);
                    self.queue.step(&c, State::Checking).unwrap();
                    self.queue
                        .finish(
                            &c,
                            &Ending {
                                state: State::Review,
                                reason: None,
                                session: None,
                                patch: None,
                                tokens_in: 0,
                                tokens_out: 0,
                            },
                        )
                        .unwrap();
                    if state != State::Review {
                        self.queue.decide(id, state, None).unwrap();
                    }
                }
            }
            id
        }

        /// Writes a file below the task's run folder with the given age.
        fn file(&self, path: &Path, age: Duration) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = File::create(path).unwrap();
            f.set_modified(SystemTime::now() - age).unwrap();
        }
    }

    #[test]
    fn waiting_for_one_worker_does_not_need_it_to_answer() {
        let mut f = Fixture::new();
        // A local worker whose server is off counts as switched off.
        let text = "[[workers]]\nname='mine'\ncli='opencode'\nmodel='a/b'\nlocal=true\n";
        f.place.settings = toml::from_str(text).unwrap();
        fs::write(
            f.place.home.join("opencode.json"),
            r#"{"providers":{"a":{"settings":{"baseURL":"http://127.0.0.1:9"}}}}"#,
        )
        .unwrap();
        assert!(f.place.worker(Some("mine")).is_err());
        let found = named(&f.place, Some("mine")).unwrap();
        assert_eq!(found, Some(("mine".into(), "a/b".into())));
        assert_eq!(named(&f.place, None), Ok(None));
        assert!(named(&f.place, Some("unknown")).is_err());
    }

    #[test]
    fn adding_waits_only_when_the_named_worker_is_silent() {
        let mut f = Fixture::new();
        // A local worker whose server is off does not answer.
        f.place.settings =
            toml::from_str("[[workers]]\nname='mine'\ncli='opencode'\nmodel='a/b'\nlocal=true\n")
                .unwrap();
        fs::write(
            f.place.home.join("opencode.json"),
            r#"{"providers":{"a":{"settings":{"baseURL":"http://127.0.0.1:9"}}}}"#,
        )
        .unwrap();
        assert_eq!(worker_waits(&f.place, Some("mine")), Ok(true));
        assert!(
            worker_waits(&f.place, Some("nobody"))
                .unwrap_err()
                .contains("not an approved worker")
        );
        assert_eq!(worker_waits(&f.place, None), Ok(true), "none answers");

        // A refused login is not silence.
        fs::write(
            f.place.home.join("opencode.json"),
            r#"{"providers":{"a":{"settings":{"baseURL":"http://127.0.0.1:9","apiKey":"bad\nkey"}}}}"#,
        )
        .unwrap();
        assert!(
            worker_waits(&f.place, Some("mine"))
                .unwrap_err()
                .contains("refused the login")
        );

        // A worker that cannot run tasks, and a ready one, are not silence either.
        f.place.settings = toml::from_str(
            "[[workers]]\nname='direct'\ncli='opencode'\nmodel='a/b'\ndirect=true\n\
             [[workers]]\nname='hosted'\ncli='opencode'\nmodel='c/d'\n",
        )
        .unwrap();
        assert!(
            worker_waits(&f.place, Some("direct"))
                .unwrap_err()
                .contains("cannot run tasks yet")
        );
        assert_eq!(worker_waits(&f.place, Some("hosted")), Ok(false));
    }

    #[test]
    fn a_silent_named_worker_waits_in_the_queue_and_tries_again() {
        let mut f = Fixture::new();
        // A local worker whose server is off does not answer.
        f.place.settings =
            toml::from_str("[[workers]]\nname='mine'\ncli='opencode'\nmodel='a/b'\nlocal=true\n")
                .unwrap();
        fs::write(
            f.place.home.join("opencode.json"),
            r#"{"providers":{"a":{"settings":{"baseURL":"http://127.0.0.1:9"}}}}"#,
        )
        .unwrap();
        let id = f.add_for("silent", Some("mine"));
        let before = unix_now();
        for (n, secs) in [(1, 60), (2, 120)] {
            let blocked = next(&f.place, &mut f.queue, &test_owner(), Some(id), None).unwrap_err();
            let Blocked::Later(why, until) = blocked else {
                panic!("a silent worker should try again later: {blocked:?}");
            };
            assert!(why.contains("mine does not answer"), "{why}");
            assert!(
                (before + secs..=unix_now() + secs).contains(&until),
                "{until}"
            );
            assert_eq!(f.queue.postponements(id).unwrap(), n);
            assert_eq!(f.queue.task(id).unwrap().state, State::Queued);
        }
        for _ in 3..=8 {
            assert!(matches!(
                next(&f.place, &mut f.queue, &test_owner(), Some(id), None),
                Err(Blocked::Later(_, _))
            ));
        }
        let blocked = next(&f.place, &mut f.queue, &test_owner(), Some(id), None).unwrap_err();
        let Blocked::Ask(why) = blocked else {
            panic!("too many postponements must ask: {blocked:?}");
        };
        assert!(why.contains("tried 8 times in a row"), "{why}");
        assert_eq!(f.queue.task(id).unwrap().state, State::NeedsYou);
    }

    #[test]
    fn a_task_for_any_worker_waits_too_and_only_is_the_worker_then() {
        let mut f = Fixture::new();
        f.place.settings =
            toml::from_str("[[workers]]\nname='mine'\ncli='opencode'\nmodel='a/b'\nlocal=true\n")
                .unwrap();
        fs::write(
            f.place.home.join("opencode.json"),
            r#"{"providers":{"a":{"settings":{"baseURL":"http://127.0.0.1:9"}}}}"#,
        )
        .unwrap();
        for (key, only, words) in [
            ("any", None, "no worker answers"),
            ("only", Some("mine"), "mine does not answer"),
        ] {
            let id = f.add_for(key, None);
            let blocked = next(&f.place, &mut f.queue, &test_owner(), Some(id), only).unwrap_err();
            let Blocked::Later(why, _) = blocked else {
                panic!("it should wait: {blocked:?}");
            };
            assert!(why.contains(words), "{why}");
            assert_eq!(f.queue.task(id).unwrap().state, State::Queued);
        }
    }

    #[test]
    fn a_silent_worker_does_not_hold_up_the_tasks_behind_it() {
        let mut f = Fixture::new();
        f.place.settings =
            toml::from_str("[[workers]]\nname='mine'\ncli='opencode'\nmodel='a/b'\nlocal=true\n")
                .unwrap();
        fs::write(
            f.place.home.join("opencode.json"),
            r#"{"providers":{"a":{"settings":{"baseURL":"http://127.0.0.1:9"}}}}"#,
        )
        .unwrap();
        let first = f.add_for("first", Some("mine"));
        let second = f.add_for("second", Some("mine"));
        for id in [first, second] {
            assert!(matches!(
                next(&f.place, &mut f.queue, &test_owner(), None, None),
                Err(Blocked::Later(_, _))
            ));
            assert_eq!(f.queue.postponements(id).unwrap(), 1);
        }
        // Both wait for their time now, so a run without --watch ends here.
        assert!(!next(&f.place, &mut f.queue, &test_owner(), None, None).unwrap());
    }

    #[test]
    fn a_refused_login_and_an_unknown_worker_ask_without_postponing() {
        let mut f = Fixture::new();
        f.place.settings =
            toml::from_str("[[workers]]\nname='mine'\ncli='opencode'\nmodel='a/b'\nlocal=true\n")
                .unwrap();
        // A key with a control character is refused before any network call.
        fs::write(
            f.place.home.join("opencode.json"),
            r#"{"providers":{"a":{"settings":{"baseURL":"http://127.0.0.1:9","apiKey":"bad\nkey"}}}}"#,
        )
        .unwrap();
        let refused = f.add_for("refused", Some("mine"));
        let blocked = next(&f.place, &mut f.queue, &test_owner(), Some(refused), None).unwrap_err();
        let Blocked::Ask(why) = blocked else {
            panic!("a refused login must ask: {blocked:?}");
        };
        assert!(why.contains("refused the login"), "{why}");
        assert_eq!(f.queue.task(refused).unwrap().state, State::NeedsYou);
        assert_eq!(f.queue.postponements(refused).unwrap(), 0);

        let unknown = f.add_for("unknown", Some("nobody"));
        let blocked = next(&f.place, &mut f.queue, &test_owner(), Some(unknown), None).unwrap_err();
        let Blocked::Ask(why) = blocked else {
            panic!("an unknown worker must ask: {blocked:?}");
        };
        assert!(why.contains("not an approved worker"), "{why}");
        assert_eq!(f.queue.task(unknown).unwrap().state, State::NeedsYou);
        assert_eq!(f.queue.postponements(unknown).unwrap(), 0);
    }

    pub(super) fn db(f: &Fixture) -> rusqlite::Connection {
        rusqlite::Connection::open(f.place.conyard_home.join("conyard.db")).unwrap()
    }

    fn version(f: &Fixture) -> i64 {
        db(f)
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    }

    fn raise_version(f: &Fixture, to: i64) {
        db(f).pragma_update(None, "user_version", to).unwrap();
    }

    #[test]
    fn an_old_worker_takes_nothing_when_the_database_is_newer() {
        assert_eq!(
            UPDATED,
            "Conyard was updated. This worker ends, start it again."
        );
        let mut f = Fixture::new();
        let id = f.add("newer");
        raise_version(&f, version(&f) + 1);

        assert!(work_loop(&f.place, &mut f.queue, &test_owner(), false, false, None).unwrap());
        assert_eq!(f.queue.task(id).unwrap().state, State::Queued);
        assert!(f.queue.attempts(id).unwrap().is_empty(), "it took nothing");
    }

    #[test]
    fn an_error_after_an_update_postpones_now_instead_of_needing_you() {
        let mut f = Fixture::new();
        let id = f.add("updated");
        let c = f.claim(id);
        let before = unix_now();
        raise_version(&f, version(&f) + 1);

        assert!(end_attempt(&mut f.queue, &c, Err("the schema changed".into()), None).unwrap());
        let task = f.queue.task(id).unwrap();
        assert_eq!(task.state, State::Queued);
        assert_eq!(task.reason.as_deref(), Some(UPDATED));
        assert!(
            task.not_before
                .is_some_and(|at| (before..=unix_now()).contains(&at)),
            "it must be ready for the new worker now"
        );
        assert_eq!(
            f.queue.attempts(id).unwrap()[0].stop_reason.as_deref(),
            Some(UPDATED)
        );
        let kinds: Vec<_> = f
            .queue
            .events(id)
            .unwrap()
            .into_iter()
            .map(|e| e.1)
            .collect();
        // It is no failed try, so it does not count as one.
        assert!(kinds.contains(&"limited".to_string()));
        assert!(!kinds.contains(&"needs_you".to_string()));
    }

    #[test]
    fn a_lost_connection_waits_before_the_next_try() {
        let mut f = Fixture::new();
        let id = f.add("lost");
        let c = f.claim(id);
        let before = unix_now();
        let lost = run::Done {
            outcome: Err(Halt::Later("the connection was lost".into())),
            progress: runner::Progress::default(),
        };
        assert!(!end_attempt(&mut f.queue, &c, Ok(lost), None).unwrap());
        let task = f.queue.task(id).unwrap();
        assert_eq!(task.state, State::Queued);
        assert!(task.not_before.is_some_and(|at| at >= before + 60));
        assert_eq!(f.queue.postponements(id).unwrap(), 1);
    }

    #[test]
    fn a_refused_key_switches_the_worker_off_and_the_task_waits() {
        let mut f = Fixture::new();
        let id = f.add("off");
        let c = f.claim(id);
        let before = unix_now();
        let off = run::Done {
            outcome: Err(Halt::Off("the provider refused its key or login")),
            progress: runner::Progress::default(),
        };
        assert!(!end_attempt(&mut f.queue, &c, Ok(off), None).unwrap());
        let task = f.queue.task(id).unwrap();
        assert_eq!(task.state, State::Queued);
        assert_eq!(
            task.reason.as_deref(),
            Some(
                "the provider refused its key or login; switch it on again with conyard worker w --on"
            )
        );
        assert!(
            task.not_before
                .is_some_and(|at| at >= before + LIMIT_PAUSE.as_secs() as i64)
        );
        assert_eq!(
            f.queue.limits("w").unwrap().off_why.as_deref(),
            task.reason.as_deref(),
            "the way back stays visible when the queue shows the text of the worker"
        );
        assert_eq!(f.queue.postponements(id).unwrap(), 0);
    }

    #[test]
    fn a_used_up_plan_rests_the_worker_and_the_task_waits() {
        let mut f = Fixture::new();
        let id = f.add("used up");
        let c = f.claim(id);
        let before = unix_now();
        let used_up = run::Done {
            outcome: Err(Halt::UsedUp),
            progress: runner::Progress::default(),
        };
        assert!(!end_attempt(&mut f.queue, &c, Ok(used_up), None).unwrap());
        let task = f.queue.task(id).unwrap();
        assert_eq!(task.state, State::Queued);
        assert_eq!(task.reason.as_deref(), Some(run::USED_UP));
        assert!(
            task.not_before
                .is_some_and(|at| at < before + REST_SECS as i64),
            "another worker may take it soon"
        );
        assert!(
            f.queue
                .limits("w")
                .unwrap()
                .rests_until
                .is_some_and(|at| at >= before + REST_SECS as i64),
            "the worker rests until the provider works again"
        );
        assert_eq!(f.queue.postponements(id).unwrap(), 0);
    }

    #[test]
    fn rest_until_uses_a_future_reset_time() {
        assert_eq!(
            rest_until(Some(1_800_000_900), 1_800_000_000),
            1_800_000_900
        );
    }

    #[test]
    fn rest_until_uses_an_hour_without_a_reset_time() {
        assert_eq!(
            rest_until(None, 1_800_000_000),
            1_800_000_000 + REST_SECS as i64
        );
    }

    #[test]
    fn rest_until_uses_an_hour_for_a_past_reset_time() {
        assert_eq!(
            rest_until(Some(1_799_999_000), 1_800_000_000),
            1_800_000_000 + REST_SECS as i64
        );
    }

    #[test]
    fn rest_until_is_never_longer_than_seven_days_or_shorter_than_five_minutes() {
        let now = 1_800_000_000;
        assert_eq!(
            rest_until(Some(now + LONGEST_REST_SECS + 60), now),
            now + LONGEST_REST_SECS
        );
        // A reset in a moment, named again and again, must not make a fast loop.
        assert_eq!(rest_until(Some(now + 1), now), now + SHORTEST_REST_SECS);
        // The attempt needed two seconds to end.
        assert_eq!(rest_until(Some(now - 2), now), now + SHORTEST_REST_SECS);
    }

    #[test]
    fn an_already_off_worker_stays_off_when_the_plan_is_used_up() {
        let mut f = Fixture::new();
        let id = f.add("used up");
        let c = f.claim(id);
        f.queue.set_off("w", "paused").unwrap();
        let used_up = run::Done {
            outcome: Err(Halt::UsedUp),
            progress: runner::Progress::default(),
        };
        assert!(!end_attempt(&mut f.queue, &c, Ok(used_up), None).unwrap());
        let limits = f.queue.limits("w").unwrap();
        assert_eq!(limits.off_why.as_deref(), Some("paused"));
        assert!(limits.rests_until.is_some());
        assert_eq!(f.queue.task(id).unwrap().state, State::Queued);
    }

    #[test]
    fn an_attempt_that_was_taken_over_switches_no_worker_off() {
        let mut f = Fixture::new();
        let id = f.add("off");
        let c = f.claim(id);
        f.queue.decide(id, State::Cancelled, None).unwrap();
        let off = run::Done {
            outcome: Err(Halt::Off("the provider refused its key or login")),
            progress: runner::Progress::default(),
        };
        assert!(!end_attempt(&mut f.queue, &c, Ok(off), None).unwrap());
        assert_eq!(f.queue.limits("w").unwrap().off_why, None);

        let id = f.add("used up");
        let c = f.claim(id);
        f.queue.decide(id, State::Cancelled, None).unwrap();
        let used_up = run::Done {
            outcome: Err(Halt::UsedUp),
            progress: runner::Progress::default(),
        };
        assert!(!end_attempt(&mut f.queue, &c, Ok(used_up), None).unwrap());
        assert_eq!(f.queue.limits("w").unwrap().rests_until, None);
    }

    #[test]
    fn an_already_off_worker_keeps_its_text_when_the_key_is_refused() {
        let mut f = Fixture::new();
        let id = f.add("off");
        let c = f.claim(id);
        f.queue.set_off("w", "paused").unwrap();
        let off = run::Done {
            outcome: Err(Halt::Off("the provider says there is no money left")),
            progress: runner::Progress::default(),
        };
        assert!(!end_attempt(&mut f.queue, &c, Ok(off), None).unwrap());
        let task = f.queue.task(id).unwrap();
        assert_eq!(task.state, State::Queued);
        assert_eq!(
            task.reason.as_deref(),
            Some(
                "the provider says there is no money left; switch it on again with conyard worker w --on"
            )
        );
        assert_eq!(
            f.queue.limits("w").unwrap().off_why.as_deref(),
            Some("paused")
        );
    }

    #[test]
    fn an_equal_version_keeps_the_worker_and_its_needs_you() {
        let mut f = Fixture::new();
        let equal = version(&f);
        raise_version(&f, equal);
        assert!(!work_loop(&f.place, &mut f.queue, &test_owner(), false, false, None).unwrap());

        let id = f.add("equal");
        let c = f.claim(id);
        assert_eq!(
            end_attempt(&mut f.queue, &c, Err("the agent failed".into()), None).unwrap_err(),
            Blocked::Ask("NEEDS YOU: the agent failed".into())
        );
        assert_eq!(f.queue.task(id).unwrap().state, State::NeedsYou);
    }

    #[test]
    fn backoff_waits_double_up_to_one_minute() {
        let mut b = Backoff::new();
        for secs in [2, 4, 8, 16, 32, 60] {
            assert_eq!(b.error("boom").0, Duration::from_secs(secs));
        }
        // Past the limit it keeps waiting one minute, however long it goes on.
        for _ in 0..100 {
            assert_eq!(b.error("boom").0, Duration::from_secs(60));
        }
    }

    #[test]
    fn the_same_error_is_said_once_and_a_new_one_is_said() {
        let mut b = Backoff::new();
        assert!(b.error("first").1, "the first message is new");
        assert!(!b.error("first").1, "the same message is not said again");
        assert!(b.error("other").1, "a new message is said");
        assert!(!b.error("other").1);
    }

    #[test]
    fn a_success_starts_the_wait_and_the_message_over() {
        let mut b = Backoff::new();
        for _ in 0..4 {
            b.error("boom");
        }
        b.success();
        let (wait, fresh) = b.error("boom");
        assert_eq!(wait, Duration::from_secs(2));
        assert!(fresh, "after a success the message is new again");
    }

    #[test]
    fn later_pause_doubles_up_to_thirty_minutes_then_asks() {
        for (tries, want) in [1, 2, 4, 8, 16, 30, 30, 30].iter().enumerate() {
            assert_eq!(
                later_pause(tries as i64),
                Some(Duration::from_secs(want * 60)),
                "tries {tries}"
            );
        }
        for tries in [8, 9, 100, i64::MAX] {
            assert_eq!(later_pause(tries), None, "tries {tries}");
        }
    }

    #[test]
    fn later_line_says_why_and_when_it_goes_on() {
        assert_eq!(
            later_line(7, "the provider was down", Duration::from_secs(60)),
            "Task 7 tries again in 1 min because the provider was down."
        );
        assert_eq!(
            later_line(7, "the agent stopped answering", Duration::from_secs(1800)),
            "Task 7 tries again in 30 min because the agent stopped answering."
        );
    }

    #[test]
    fn old_runs_of_merged_rejected_and_cancelled_tasks_are_removed() {
        let mut f = Fixture::new();
        let merged = f.in_state(State::Merged);
        let rejected = f.in_state(State::Rejected);
        let cancelled = f.in_state(State::Cancelled);
        for id in [merged, rejected, cancelled] {
            f.file(&f.place.run_dir(id, 1).join("events.jsonl"), OLD);
        }
        // Several attempts live under one task folder.
        f.file(&f.place.run_dir(merged, 2).join("result.json"), OLD);

        retire_runs(&f.place, &f.queue).unwrap();

        for id in [merged, rejected, cancelled] {
            assert!(!f.folder(id).exists(), "task {id} kept its old run folder");
        }
        // Database rows are untouched.
        assert_eq!(f.queue.tasks().unwrap().len(), 3);
        assert_eq!(f.queue.task(merged).unwrap().state, State::Merged);
        assert_eq!(f.queue.task(rejected).unwrap().state, State::Rejected);
        assert_eq!(f.queue.task(cancelled).unwrap().state, State::Cancelled);
    }

    #[test]
    fn old_runs_of_other_tasks_stay() {
        let mut f = Fixture::new();
        let states = [
            State::Queued,
            State::Running,
            State::Checking,
            State::Review,
            State::NeedsYou,
        ];
        let ids: Vec<i64> = states.iter().map(|s| f.in_state(*s)).collect();
        for id in &ids {
            f.file(&f.place.run_dir(*id, 1).join("events.jsonl"), OLD);
        }

        retire_runs(&f.place, &f.queue).unwrap();

        for (id, state) in ids.iter().zip(states) {
            assert!(
                f.folder(*id).exists(),
                "the {} task lost its run folder",
                state.name()
            );
            assert_eq!(f.queue.task(*id).unwrap().state, state);
        }
    }

    #[test]
    fn folders_without_a_task_id_stay() {
        let mut f = Fixture::new();
        let merged = f.in_state(State::Merged);
        f.file(&f.place.run_dir(merged, 1).join("events.jsonl"), OLD);
        let runs = f.place.conyard_home.join("runs");
        for name in ["notes", "1-old", "01", "999", "+1"] {
            f.file(&runs.join(name).join("events.jsonl"), OLD);
        }

        retire_runs(&f.place, &f.queue).unwrap();

        assert!(!f.folder(merged).exists());
        for name in ["notes", "1-old", "01", "999", "+1"] {
            assert!(runs.join(name).exists(), "{name} was removed");
        }
    }

    #[test]
    fn old_review_folders_are_removed() {
        let f = Fixture::new();
        let runs = f.place.conyard_home.join("runs");
        f.file(
            &runs.join("review-1-1700000000-11").join("events.jsonl"),
            OLD,
        );
        f.file(
            &runs.join("review-2-1700000000-12").join("events.jsonl"),
            RECENT,
        );
        fs::create_dir_all(runs.join("review-3-1700000000-13")).unwrap();
        for name in [
            "review-x-1",
            "review-5",
            "review-5-",
            "review-1-notes",
            "reviews",
        ] {
            f.file(&runs.join(name).join("events.jsonl"), OLD);
        }
        let outside = f.place.conyard_home.join("outside");
        f.file(&outside.join("events.jsonl"), OLD);
        std::os::unix::fs::symlink(&outside, runs.join("review-9-1700000000-14")).unwrap();

        retire_runs(&f.place, &f.queue).unwrap();

        assert!(!runs.join("review-1-1700000000-11").exists());
        for name in [
            "review-2-1700000000-12",
            "review-3-1700000000-13",
            "review-x-1",
            "review-5",
            "review-5-",
            "review-1-notes",
            "reviews",
            "review-9-1700000000-14",
        ] {
            assert!(runs.join(name).exists(), "{name} was removed");
        }
        assert!(
            outside.join("events.jsonl").exists(),
            "the link was followed"
        );
    }

    #[test]
    fn a_recent_file_in_any_attempt_keeps_the_run_folder() {
        let mut f = Fixture::new();
        let merged = f.in_state(State::Merged);
        let rejected = f.in_state(State::Rejected);
        f.file(&f.place.run_dir(merged, 1).join("events.jsonl"), OLD);
        f.file(
            &f.place.run_dir(merged, 2).join("events.jsonl"),
            KEEP_RUNS - Duration::from_secs(60),
        );
        // Just over the 30 day limit is removed.
        f.file(
            &f.place.run_dir(rejected, 1).join("events.jsonl"),
            KEEP_RUNS + Duration::from_secs(60),
        );

        retire_runs(&f.place, &f.queue).unwrap();

        assert!(f.folder(merged).exists(), "a fresh attempt was still kept");
        assert!(
            !f.folder(rejected).exists(),
            "a file older than 30 days was still kept"
        );
    }

    #[test]
    fn missing_runs_folder_is_fine_and_recent_runs_stay() {
        let mut f = Fixture::new();
        retire_runs(&f.place, &f.queue).unwrap();
        let cancelled = f.in_state(State::Cancelled);
        f.file(&f.place.run_dir(cancelled, 1).join("events.jsonl"), RECENT);
        retire_runs(&f.place, &f.queue).unwrap();
        assert!(f.folder(cancelled).exists());
    }

    /// A name in the exact form made by `run::new_id`, for the given process id.
    fn work_name(pid: u32) -> String {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        format!("{seconds}-{pid}")
    }

    #[test]
    fn work_folders_of_stopped_checks_are_removed() {
        let f = Fixture::new();
        retire_work(&f.place, |_| false).unwrap();
        let dead = f.place.conyard_home.join("work").join(work_name(u32::MAX));
        f.file(&dead.join("1").join("files").join("x.txt"), RECENT);

        retire_work(&f.place, |_| false).unwrap();

        assert!(!dead.exists(), "the leftover check folder was kept");
    }

    #[test]
    fn work_folders_with_other_names_stay() {
        let f = Fixture::new();
        let work = f.place.conyard_home.join("work");
        let names = ["1", "1/1", "notes", "1-old", "01-2", "1798458377-1-2"];
        for name in names {
            f.file(&work.join(name).join("x.txt"), RECENT);
        }

        retire_work(&f.place, |_| false).unwrap();

        for name in names {
            assert!(work.join(name).exists(), "{name} was removed");
        }
    }

    #[test]
    fn work_folders_of_running_processes_stay() {
        let f = Fixture::new();
        let pid = std::process::id();
        let live = f.place.conyard_home.join("work").join(work_name(pid));
        f.file(&live.join("1").join("x.txt"), RECENT);

        assert_eq!(
            run::work_id_pid(live.file_name().unwrap().to_str().unwrap()),
            Some(pid),
        );
        retire_work(&f.place, |p| p == pid).unwrap();

        assert!(live.exists(), "the live process lost its folder");
    }

    #[test]
    fn hint_line_prints_the_hint_or_nothing() {
        let small = Contract::parse("kind='code'\ngoal='g'\ndone_when='d'\npaths=['a']\n").unwrap();
        assert!(hint_line(&small).is_none(), "a small task has no hint");
        let big =
            Contract::parse("kind='code'\ngoal='g'\ndone_when='d'\npaths=['a', 'b', 'c', 'd']\n")
                .unwrap();
        assert_eq!(
            hint_line(&big).as_deref(),
            Some("Hint: The task touches more than three files; consider splitting it.")
        );
    }

    #[test]
    fn missing_lines_prints_none_one_and_five() {
        assert!(missing_lines(&[]).is_empty());
        let one = [("crates/x/tests/y.rs".into(), "foo_bar".into())];
        assert_eq!(
            missing_lines(&one),
            ["Hint: crates/x/tests/y.rs uses foo_bar, but the task may not change it."]
        );
        let five: Vec<(String, String)> = (0..5)
            .map(|i| (format!("crates/x/tests/y{i}.rs"), format!("Name{i}")))
            .collect();
        let lines = missing_lines(&five);
        assert_eq!(lines.len(), 5);
        assert_eq!(
            lines[4],
            "Hint: crates/x/tests/y4.rs uses Name4, but the task may not change it."
        );
    }

    #[test]
    fn builder_lines_name_the_files_and_count_the_rest() {
        let built = vec![
            missing::Built {
                name: "WidgetKind".into(),
                files: vec!["tests/a.rs".into(), "src/b.rs".into()],
                more: 0,
            },
            missing::Built {
                name: "GadgetKind".into(),
                files: vec!["src/c.rs".into()],
                more: 3,
            },
        ];
        assert_eq!(
            builder_lines(&built),
            [
                "Hint: a new field on WidgetKind also changes: tests/a.rs, src/b.rs.",
                "Hint: a new field on GadgetKind also changes: src/c.rs and 3 more.",
            ]
        );
    }

    #[test]
    fn the_protected_test_line_names_three_files_and_counts_the_rest() {
        let three = ["a.rs".to_string(), "b.rs".to_string(), "c.rs".to_string()];
        assert_eq!(
            protected_line(&three),
            Some(
                "Hint: these existing tests stay protected, name each file in paths to let it \
                 change: a.rs, b.rs, c.rs."
                    .to_string()
            )
        );
        let five = [
            "a.rs".to_string(),
            "b.rs".to_string(),
            "c.rs".to_string(),
            "d.rs".to_string(),
            "e.rs".to_string(),
        ];
        assert_eq!(
            protected_line(&five),
            Some(
                "Hint: these existing tests stay protected, name each file in paths to let it \
                 change: a.rs, b.rs, c.rs and 2 more."
                    .to_string()
            )
        );
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn a_pattern_over_protected_files_names_three_and_counts_the_rest() {
        let paths = words(&[".conyard/**"]);
        let protected = words(&["crates/*/Cargo.toml"]);
        let files = words(&[
            "src/a.rs",
            ".conyard/g/1.md",
            ".conyard/b.md",
            ".conyard/c.md",
            ".conyard/d.md",
            ".conyard/a.md",
            "crates/engine/Cargo.toml",
        ]);
        assert_eq!(
            protected_pattern_line(&paths, &protected, &files),
            Some(
                "Hint: these files stay protected: .conyard/a.md, .conyard/b.md, \
                 .conyard/c.md and 2 more."
                    .to_string()
            )
        );
        assert_eq!(
            protected_pattern_line(&words(&["src/a.rs"]), &protected, &files),
            None
        );
    }

    #[test]
    fn a_pattern_over_protected_files_of_the_main_branch_is_hinted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let at = |args: &[&str]| {
            let name = ["-c", "user.name=t", "-c", "user.email=t"];
            git(root, &[&name[..], args].concat()).unwrap()
        };
        at(&["init", "-q", "-b", "main"]);
        fs::create_dir_all(root.join(".conyard")).unwrap();
        fs::write(root.join(".conyard/project.toml"), "checks=[]\n").unwrap();
        for name in ["a.md", "b.md", "c.md", "d.md"] {
            fs::write(root.join(".conyard").join(name), "x\n").unwrap();
        }
        at(&["add", "-A"]);
        at(&["commit", "-q", "-m", "base"]);

        let contract = Contract::parse(
            "kind='code'\ngoal='Fix it.'\ndone_when='Done.'\npaths=['.conyard/**']\n",
        )
        .unwrap();
        assert_eq!(
            missing_hints(&contract, root, &[], &[]),
            [
                "Hint: these files stay protected: .conyard/a.md, .conyard/b.md, \
                 .conyard/c.md and 2 more."
            ]
        );
    }

    #[test]
    fn a_test_that_builds_the_struct_is_hinted_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let at = |args: &[&str]| {
            let name = ["-c", "user.name=t", "-c", "user.email=t"];
            git(root, &[&name[..], args].concat()).unwrap()
        };
        at(&["init", "-q", "-b", "main"]);
        fs::create_dir_all(root.join("crates/x/src")).unwrap();
        fs::create_dir_all(root.join("crates/x/tests")).unwrap();
        fs::write(
            root.join("crates/x/src/lib.rs"),
            "pub struct WidgetKind { pub x: u8 }\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/x/tests/y.rs"),
            "use x::WidgetKind;\nlet w = WidgetKind { x: 1 };\n",
        )
        .unwrap();
        at(&["add", "-A"]);
        at(&["commit", "-q", "-m", "base"]);

        let contract = Contract::parse(
            "kind='code'\ngoal='Add a field to WidgetKind.'\ndone_when='It works.'\npaths=['crates/x/src/lib.rs']\n",
        )
        .unwrap();
        assert_eq!(
            missing_hints(&contract, root, &[], &[]),
            ["Hint: a new field on WidgetKind also changes: crates/x/tests/y.rs."]
        );
    }

    #[test]
    fn a_forgotten_test_file_in_the_main_branch_is_hinted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let at = |args: &[&str]| {
            let name = ["-c", "user.name=t", "-c", "user.email=t"];
            git(root, &[&name[..], args].concat()).unwrap()
        };
        at(&["init", "-q", "-b", "main"]);
        fs::create_dir_all(root.join("crates/x/src")).unwrap();
        fs::create_dir_all(root.join("crates/x/tests")).unwrap();
        fs::create_dir_all(root.join("crates/x/assets")).unwrap();
        fs::write(root.join("crates/x/src/lib.rs"), "pub fn foo_bar() {}\n").unwrap();
        fs::write(root.join("crates/x/tests/y.rs"), "use x::foo_bar;\n").unwrap();
        fs::write(root.join("crates/x/assets/blob.bin"), b"foo_bar\0\xff\xfe").unwrap();
        // Readable as text, but a file with this sign is none.
        fs::write(root.join("crates/x/assets/zero.bin"), b"foo_bar\0").unwrap();
        at(&["add", "-A"]);
        at(&["commit", "-q", "-m", "base"]);

        // The folder is ignored: only the main branch in git is read.
        fs::remove_file(root.join("crates/x/tests/y.rs")).unwrap();
        fs::write(root.join("untracked.rs"), "foo_bar").unwrap();

        let contract = Contract::parse(
            "kind='code'\ngoal='Fix foo_bar.'\ndone_when='It works.'\npaths=['crates/x/src/lib.rs']\n",
        )
        .unwrap();
        assert_eq!(
            missing_hints(&contract, root, &[], &[]),
            ["Hint: crates/x/tests/y.rs uses foo_bar, but the task may not change it."]
        );
        assert!(
            missing_hints(&contract, Path::new("/no/such/project"), &[], &[]).is_empty(),
            "an error prints nothing"
        );
    }

    const BASE: &str = "alpha\nbeta\ngamma\ndelta\n";
    /// A patch with two changes on separate lines: `alpha` becomes `ALPHA`,
    /// `delta` becomes `DELTA`.
    const FULL: &str = "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n-alpha\n+ALPHA\n beta\n@@ -3,2 +3,2 @@\n gamma\n-delta\n+DELTA\n";
    /// Only the first change of the patch.
    const PART: &str = "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n-alpha\n+ALPHA\n beta\n";

    /// A small git repository with one file, for the patch decision tests.
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "--quiet"]).unwrap();
        fs::write(dir.path().join("a.txt"), BASE).unwrap();
        dir
    }

    fn apply_patch(root: &Path, patch: &Path) {
        let file = patch.display().to_string();
        git(root, &["apply", "--binary", &file]).unwrap();
    }

    #[test]
    fn the_patch_decision_sees_not_applied_applied_partial_and_changed() {
        let dir = repo();
        let root = dir.path();
        let patch = root.join("full.patch");
        fs::write(&patch, FULL).unwrap();

        // Not applied: none of the patch is in the files.
        assert!(
            !already_applied(root, &patch),
            "an absent patch must not count"
        );

        // Applied: every change of the patch is present.
        apply_patch(root, &patch);
        assert!(already_applied(root, &patch), "an applied patch must count");

        // Applied in part: only the first change is there, so the whole is not.
        fs::write(root.join("a.txt"), BASE).unwrap();
        let part = root.join("part.patch");
        fs::write(&part, PART).unwrap();
        apply_patch(root, &part);
        assert!(
            !already_applied(root, &patch),
            "a partial patch must not count"
        );

        // Changed afterwards: applied, then a patched line was edited further.
        fs::write(root.join("a.txt"), "ALPHA\nbeta\nGAMMA\nDELTA\n").unwrap();
        assert!(
            !already_applied(root, &patch),
            "a changed patch must not count"
        );
    }

    fn proven(f: &mut Fixture, key: &str) -> i64 {
        let id = f.add(key);
        let c = f.claim(id);
        f.queue.step(&c, State::Checking).unwrap();
        f.queue
            .finish(
                &c,
                &Ending {
                    state: State::Review,
                    reason: None,
                    session: None,
                    patch: None,
                    tokens_in: 0,
                    tokens_out: 0,
                },
            )
            .unwrap();
        id
    }

    fn pass_with(
        queue: &mut Queue,
        now: Instant,
        retries: &mut HashMap<i64, PublishRetry>,
        lines: &mut Vec<String>,
        publish: impl FnMut(&mut Queue, i64) -> Result<publish::Published, String>,
    ) {
        publish_proven(now, queue, retries, publish, |line| {
            lines.push(line.to_string())
        })
        .unwrap()
    }

    fn pass(
        f: &mut Fixture,
        now: Instant,
        retries: &mut HashMap<i64, PublishRetry>,
        lines: &mut Vec<String>,
    ) {
        let place = &f.place;
        pass_with(&mut f.queue, now, retries, lines, |queue, id| {
            publish::publish(place, queue, id)
        });
    }

    #[test]
    fn a_proven_task_says_why_it_waits_only_once_until_the_message_changes() {
        let mut f = Fixture::new();
        let mut waiting = Vec::new();
        for n in 0..5 {
            let id = proven(&mut f, &format!("t{n}"));
            f.queue.reserve(id, "b", "c").unwrap();
            waiting.push(id);
        }
        let sixth = proven(&mut f, "t5");
        let mut retries = HashMap::new();
        let mut lines = Vec::new();
        let mut now = Instant::now();

        pass(&mut f, now, &mut retries, &mut lines);
        assert_eq!(lines.len(), 6, "{lines:?}");
        assert!(
            lines[5].contains("5 pull requests already wait for review"),
            "{lines:?}"
        );
        assert!(lines[5].contains(&format!("Task {sixth}")), "{lines:?}");
        now += MAX_WAIT;
        pass(&mut f, now, &mut retries, &mut lines);
        assert_eq!(lines.len(), 6, "a message was printed again: {lines:?}");

        // With room, the reason changes to the missing patch, and that is said once.
        f.queue.decide(waiting[0], State::Merged, None).unwrap();
        now += MAX_WAIT;
        pass(&mut f, now, &mut retries, &mut lines);
        assert_eq!(lines.len(), 7, "{lines:?}");
        assert!(lines[6].contains("the patch is gone"), "{lines:?}");
        now += MAX_WAIT;
        pass(&mut f, now, &mut retries, &mut lines);
        assert_eq!(
            lines.len(),
            7,
            "the new message was printed again: {lines:?}"
        );
    }

    #[test]
    fn a_proven_task_that_cannot_be_published_backs_off_over_ten_minutes() {
        let mut f = Fixture::new();
        proven(&mut f, "slow");
        let mut retries = HashMap::new();
        let mut lines = Vec::new();
        let start = Instant::now();
        let mut tries = 0;
        // Every two seconds for ten minutes: trying on every pass was 300 tries.
        for s in (0..600).step_by(FIRST_WAIT.as_secs() as usize) {
            pass_with(
                &mut f.queue,
                start + Duration::from_secs(s),
                &mut retries,
                &mut lines,
                |_, _| {
                    tries += 1;
                    Err("GitHub is silent".into())
                },
            );
        }
        assert!(tries <= 15, "{tries} tries in ten minutes");
        assert_eq!(lines.len(), 1, "{lines:?}");
    }

    #[test]
    fn another_proven_task_is_published_although_the_first_one_fails() {
        let mut f = Fixture::new();
        let first = proven(&mut f, "first");
        let second = proven(&mut f, "second");
        let mut retries = HashMap::new();
        let mut lines = Vec::new();
        pass_with(
            &mut f.queue,
            Instant::now(),
            &mut retries,
            &mut lines,
            |_, id| {
                if id == first {
                    Err("GitHub is silent".into())
                } else {
                    Ok(publish::Published::Url(format!("pr-{id}")))
                }
            },
        );
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains(&format!("Task {first} is proven, but has no pull request")),
            "{lines:?}"
        );
        assert!(
            lines[1].contains(&format!("Task {second} waits for your review: pr-{second}")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_proven_repair_is_published_although_its_pull_request_is_open() {
        let mut f = Fixture::new();
        let id = proven(&mut f, "t");
        f.queue.reserve(id, "b", "c1").unwrap();
        f.queue.record_pull_request(id, "https://x/1").unwrap();
        let published = |f: &mut Fixture| {
            let (mut asked, mut lines) = (0, Vec::new());
            let mut retries = HashMap::new();
            let now = Instant::now();
            pass_with(&mut f.queue, now, &mut retries, &mut lines, |_, _| {
                asked += 1;
                Err("offline".into())
            });
            (asked, lines)
        };
        assert_eq!(published(&mut f).0, 0, "it has its pull request");
        let proof = crate::queue::repairs::Proof {
            check: "test".into(),
            link: None,
            failing: vec![],
            output: String::new(),
        };
        f.queue.start_repair(id, "c1", &proof, 2).unwrap();
        let c = f.claim(id);
        f.queue.step(&c, State::Checking).unwrap();
        let end = Ending {
            state: State::Review,
            reason: None,
            session: None,
            patch: None,
            tokens_in: 0,
            tokens_out: 0,
        };
        f.queue.finish(&c, &end).unwrap();
        let (asked, lines) = published(&mut f);
        assert_eq!(asked, 1);
        assert!(
            lines[0].contains("its repair is not in its pull request yet"),
            "{lines:?}"
        );
        f.queue.record_repaired(id, "c1", "c2").unwrap();
        assert_eq!(published(&mut f).0, 0);
    }

    #[test]
    fn a_failure_after_a_success_or_a_return_to_review_waits_first_wait_again() {
        let mut f = Fixture::new();
        let id = proven(&mut f, "again");
        let retries = RefCell::new(HashMap::new());
        let lines = RefCell::new(Vec::new());
        let ok = Cell::new(false);
        let tries = Cell::new(0);
        let pass_now = |queue: &mut Queue, now: Instant| {
            pass_with(
                queue,
                now,
                &mut retries.borrow_mut(),
                &mut lines.borrow_mut(),
                |_, _| {
                    tries.set(tries.get() + 1);
                    if ok.get() {
                        Ok(publish::Published::Url("pr".into()))
                    } else {
                        Err("GitHub is silent".into())
                    }
                },
            );
        };

        let start = Instant::now();
        pass_now(&mut f.queue, start);
        assert_eq!(tries.get(), 1);
        pass_now(&mut f.queue, start + FIRST_WAIT);
        assert_eq!(tries.get(), 2);
        assert_eq!(retries.borrow()[&id].next, start + Duration::from_secs(6));

        // Busy leaves the entry alone.
        let mut busy = 0;
        pass_with(
            &mut f.queue,
            start + Duration::from_secs(6),
            &mut retries.borrow_mut(),
            &mut lines.borrow_mut(),
            |_, _| {
                busy += 1;
                Ok(publish::Published::Busy)
            },
        );
        assert_eq!(busy, 1);
        assert_eq!(retries.borrow()[&id].next, start + Duration::from_secs(6));

        // A success forgets the entry, so the next failure waits only FIRST_WAIT.
        ok.set(true);
        pass_now(&mut f.queue, start + Duration::from_secs(6));
        assert_eq!(tries.get(), 3);
        assert!(retries.borrow().is_empty());
        ok.set(false);
        pass_now(&mut f.queue, start + Duration::from_secs(6));
        assert_eq!(tries.get(), 4);
        pass_now(&mut f.queue, start + Duration::from_secs(7));
        assert_eq!(tries.get(), 4, "no try before FIRST_WAIT");
        pass_now(&mut f.queue, start + Duration::from_secs(8));
        assert_eq!(tries.get(), 5, "a try after FIRST_WAIT");

        // Leaving review forgets the entry too, even while a pause is still pending.
        pass_now(&mut f.queue, start + Duration::from_secs(24));
        assert_eq!(tries.get(), 6);
        f.queue.decide(id, State::Merged, None).unwrap();
        pass_now(&mut f.queue, start + Duration::from_secs(24));
        assert_eq!(tries.get(), 6, "a task outside review is not published");
        assert!(retries.borrow().is_empty());
        db(&f)
            .execute("UPDATE tasks SET state = 'review' WHERE id = ?1", [id])
            .unwrap();
        let back = start + Duration::from_secs(25);
        pass_now(&mut f.queue, back);
        assert_eq!(tries.get(), 7, "back in review it is tried at once");
        pass_now(&mut f.queue, back + FIRST_WAIT - Duration::from_nanos(1));
        assert_eq!(tries.get(), 7, "no try before FIRST_WAIT");
        pass_now(&mut f.queue, back + FIRST_WAIT);
        assert_eq!(tries.get(), 8, "a try after FIRST_WAIT");
    }

    /// Two hosted workers: `off` can be limited, `free` never is.
    fn limited_fixture() -> Fixture {
        let mut f = Fixture::new();
        f.place.settings = toml::from_str(
            "[[workers]]\nname='off'\ncli='opencode'\nmodel='a/off'\n\
             [[workers]]\nname='free'\ncli='opencode'\nmodel='a/free'\n",
        )
        .unwrap();
        f
    }

    /// Records one past attempt of `worker` with `requests` step_finish lines.
    fn spend(
        f: &Fixture,
        task: i64,
        worker: &str,
        requests: usize,
        tokens_in: u64,
        tokens_out: u64,
    ) {
        let now = unix_now();
        db(f)
            .execute(
                "INSERT INTO attempts (task_id, n, worker, base_sha, state, lease_token, lease_until,
                     owner_pid, owner_started, started_at, ended_at)
                 VALUES (?1, 1, ?2, 'sha', 'ended', 't', ?3, 1, 'x', ?4, ?4)",
                rusqlite::params![task, worker, now + 60, now - 10],
            )
            .unwrap();
        let line = format!(
            r#"{{"type":"step_finish","timestamp":{},"part":{{"tokens":{{"input":{tokens_in},"output":{tokens_out},"reasoning":0,"cache":{{"read":0,"write":0}}}}}}}}"#,
            (now - 5) * 1_000
        );
        let dir = f.place.run_dir(task, 1);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("events.jsonl"), vec![line; requests].join("\n")).unwrap();
    }

    #[test]
    fn an_off_worker_waits_and_keeps_looking_without_asking() {
        let mut f = limited_fixture();
        let id = f.add_for("off", Some("off"));
        f.queue.set_off("off", "paused").unwrap();
        let before = unix_now();
        let blocked = next(&f.place, &mut f.queue, &test_owner(), None, Some("off")).unwrap_err();
        let Blocked::Later(_, _) = blocked else {
            panic!("an off worker must wait, not ask: {blocked:?}");
        };
        // Until the pause ends, the task is skipped; naming it rechecks its limits.
        assert!(!next(&f.place, &mut f.queue, &test_owner(), None, Some("off")).unwrap());
        // Past MAX_LATER_TRIES it still waits: limits never give up or need a person.
        for _ in 0..12 {
            let blocked =
                next(&f.place, &mut f.queue, &test_owner(), Some(id), Some("off")).unwrap_err();
            let Blocked::Later(why, until) = blocked else {
                panic!("an off worker must wait, not ask: {blocked:?}");
            };
            assert_eq!(why, "paused");
            assert!((before + 60..=unix_now() + 60).contains(&until), "{until}");
            let task = f.queue.task(id).unwrap();
            assert_eq!(task.state, State::Queued);
            assert_eq!(task.reason.as_deref(), Some("paused"));
            assert!(
                f.queue.attempts(id).unwrap().is_empty(),
                "no attempt started"
            );
        }
        // Told once, and no try of a worker that does not answer is used up.
        let events = f.queue.events(id).unwrap();
        assert_eq!(events.iter().filter(|e| e.1 == "limited").count(), 1);
        assert_eq!(f.queue.postponements(id).unwrap(), 0);
    }

    #[test]
    fn an_ended_worker_waits_with_the_day_it_ended() {
        let mut f = limited_fixture();
        let id = f.add_for("ended", Some("off"));
        f.queue.set_ends_at("off", unix_now() - 1).unwrap();
        let blocked = next(&f.place, &mut f.queue, &test_owner(), None, Some("off")).unwrap_err();
        let Blocked::Later(why, _) = blocked else {
            panic!("an ended worker must wait: {blocked:?}");
        };
        assert!(why.contains("the worker ended on"), "{why}");
        let task = f.queue.task(id).unwrap();
        assert_eq!(task.state, State::Queued);
        assert_eq!(task.reason.as_deref(), Some(why.as_str()));
        assert!(f.queue.attempts(id).unwrap().is_empty());
    }

    #[test]
    fn a_worker_past_its_request_or_token_budget_waits() {
        let mut f = limited_fixture();
        let id = f.add_for("budget", Some("off"));
        spend(&f, id, "off", 2, 300, 200);
        f.queue.set_budget_requests("off", 2).unwrap();
        let blocked = next(&f.place, &mut f.queue, &test_owner(), None, Some("off")).unwrap_err();
        let Blocked::Later(why, _) = blocked else {
            panic!("a worker over its request budget must wait: {blocked:?}");
        };
        assert_eq!(why, "the request budget of 2 is reached");
        assert_eq!(f.queue.task(id).unwrap().state, State::Queued);
        assert_eq!(
            f.queue.task(id).unwrap().reason.as_deref(),
            Some(why.as_str())
        );

        f.queue.clear_budget_requests("off").unwrap();
        f.queue.set_budget_tokens("off", 500).unwrap();
        let blocked =
            next(&f.place, &mut f.queue, &test_owner(), Some(id), Some("off")).unwrap_err();
        let Blocked::Later(why, _) = blocked else {
            panic!("a worker over its token budget must wait: {blocked:?}");
        };
        assert_eq!(why, "the token budget of 500 is reached");
        assert_eq!(f.queue.task(id).unwrap().state, State::Queued);
        assert_eq!(
            f.queue.attempts(id).unwrap().len(),
            1,
            "only the recorded spending attempt exists"
        );
    }

    #[test]
    fn a_limited_worker_does_not_hold_up_another_workers_task() {
        let mut f = limited_fixture();
        let first = f.add_for("first", Some("off"));
        let second = f.add_for("second", Some("free"));
        f.queue.set_off("off", "paused").unwrap();
        let blocked = next(&f.place, &mut f.queue, &test_owner(), None, None).unwrap_err();
        let Blocked::Later(why, _) = blocked else {
            panic!("an off worker must wait: {blocked:?}");
        };
        assert_eq!(why, "paused");
        assert_eq!(f.queue.task(first).unwrap().state, State::Queued);
        assert!(
            f.queue.attempts(first).unwrap().is_empty(),
            "it never changed worker"
        );

        let claim = f
            .queue
            .claim_only(None, None, &test_owner(), |t| {
                Ok((t.worker.clone().unwrap_or_default(), "sha".into()))
            })
            .unwrap()
            .unwrap();
        assert_eq!(claim.task.id, second, "the task behind it still runs");
        assert_eq!(claim.task.worker.as_deref(), Some("free"));
    }

    #[test]
    fn an_unnamed_task_waits_with_the_first_off_workers_reason() {
        let mut f = limited_fixture();
        let id = f.add("any");
        f.queue.set_off("off", "first paused").unwrap();
        f.queue.set_off("free", "second paused").unwrap();
        let blocked = next(&f.place, &mut f.queue, &test_owner(), Some(id), None).unwrap_err();
        let Blocked::Later(why, _) = blocked else {
            panic!("it should wait: {blocked:?}");
        };
        assert_eq!(why, "first paused");
        assert_eq!(f.queue.task(id).unwrap().state, State::Queued);
    }

    #[test]
    fn an_unnamed_task_skips_a_worker_that_ended_rests_or_is_over_its_budget() {
        type Limit = fn(&Fixture, i64);
        let limits: [Limit; 4] = [
            |f, _| f.queue.set_off("off", "paused").unwrap(),
            |f, _| f.queue.set_ends_at("off", 1).unwrap(),
            |f, _| f.queue.set_rest("off", unix_now() + 600).unwrap(),
            |f, id| {
                spend(f, id, "off", 1, 1, 1);
                f.queue.set_budget_requests("off", 1).unwrap();
            },
        ];
        for (n, limit) in limits.iter().enumerate() {
            let mut f = limited_fixture();
            let id = f.add("any");
            let may = |f: &Fixture| {
                let may = |w: &Worker| may_start_now(&f.place, &w.name, unix_now()).unwrap();
                f.place.worker_or_wait(None, &may).unwrap().name.clone()
            };
            assert_eq!(may(&f), "off", "without a limit, case {n}");
            limit(&f, id);
            assert_eq!(may(&f), "free", "case {n}");
        }
    }

    #[test]
    fn an_unnamed_task_waits_for_a_worker_whose_key_or_account_was_refused() {
        for refused in [
            "the provider refused its key or login",
            "the provider says there is no money left",
        ] {
            let mut f = limited_fixture();
            let first = f.add_for("first", Some("off"));
            let claim = f.claim(first);
            db(&f)
                .execute("UPDATE attempts SET worker = 'off'", [])
                .unwrap();
            let done = run::Done {
                outcome: Err(Halt::Off(refused)),
                progress: runner::Progress::default(),
            };
            end_attempt(&mut f.queue, &claim, Ok(done), None).unwrap();
            let id = f.add("any");
            let blocked = next(&f.place, &mut f.queue, &test_owner(), Some(id), None).unwrap_err();
            let Blocked::Later(why, _) = blocked else {
                panic!("it should wait: {blocked:?}");
            };
            assert!(why.starts_with(refused), "{why}");
            assert!(why.contains("conyard worker off --on"), "{why}");
            assert!(f.queue.attempts(id).unwrap().is_empty());
        }
    }

    #[test]
    fn a_named_off_worker_is_never_swapped_for_a_free_one() {
        let mut f = limited_fixture();
        let id = f.add_for("named", Some("off"));
        f.queue.set_off("off", "paused").unwrap();
        let blocked = next(&f.place, &mut f.queue, &test_owner(), Some(id), None).unwrap_err();
        let Blocked::Later(why, _) = blocked else {
            panic!("a named off worker must wait: {blocked:?}");
        };
        assert_eq!(why, "paused");
        assert!(f.queue.attempts(id).unwrap().is_empty());
    }

    /// This process as an owner, with a live recorded start time.
    pub(super) fn own_owner() -> Owner {
        Owner {
            pid: std::process::id(),
            started: "x".into(),
        }
    }

    /// Says that this process is live, without asking the system for its start time.
    pub(super) fn live_own(_pid: u32) -> Option<String> {
        Some("x".into())
    }

    fn query_only(queue: &mut Queue, on: bool) {
        let sql = if on {
            "PRAGMA query_only = true"
        } else {
            "PRAGMA query_only = false"
        };
        queue.db.execute_batch(sql).unwrap();
    }

    pub(super) fn attempt_state(f: &Fixture, task: i64, n: i64) -> String {
        db(f)
            .query_row(
                "SELECT state FROM attempts WHERE task_id = ?1 AND n = ?2",
                rusqlite::params![task, n],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn a_save_that_fails_once_is_tried_again_with_a_growing_pause() {
        assert_eq!(save_pause(0), Duration::from_millis(100));
        assert_eq!(save_pause(1), Duration::from_millis(200));
        let mut f = Fixture::new();
        let id = f.add("once");
        let c = f.claim(id);
        query_only(&mut f.queue, true);
        let mut pauses = Vec::new();
        let blocked = end_attempt_with(
            &mut f.queue,
            &c,
            Err("the agent failed".into()),
            None,
            |queue, pause| {
                pauses.push(pause);
                query_only(queue, false);
            },
        )
        .unwrap_err();
        assert_eq!(blocked, Blocked::Ask("NEEDS YOU: the agent failed".into()));
        assert_eq!(pauses, vec![save_pause(0)]);
        assert_eq!(f.queue.task(id).unwrap().state, State::NeedsYou);
        assert_eq!(attempt_state(&f, id, 1), "ended");

        // A postpone is saved the same way.
        let id = f.add("later");
        let c = f.claim(id);
        query_only(&mut f.queue, true);
        let lost = run::Done {
            outcome: Err(Halt::Later("the connection was lost".into())),
            progress: runner::Progress::default(),
        };
        assert!(
            !end_attempt_with(&mut f.queue, &c, Ok(lost), None, |queue, pause| {
                assert_eq!(pause, save_pause(0));
                query_only(queue, false);
            },)
            .unwrap()
        );
        assert_eq!(f.queue.task(id).unwrap().state, State::Queued);
        assert_eq!(attempt_state(&f, id, 1), "ended");
    }

    #[test]
    fn an_unsaved_ending_of_an_idle_own_attempt_is_freed_by_recovery() {
        let mut f = Fixture::new();
        let id = f.add("unsaved");
        let owner = own_owner();
        let c = f
            .queue
            .claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        query_only(&mut f.queue, true);
        let mut pauses = Vec::new();
        assert!(
            !end_attempt_with(
                &mut f.queue,
                &c,
                Err("the agent failed".into()),
                None,
                |_, pause| pauses.push(pause),
            )
            .unwrap()
        );
        assert_eq!(
            pauses,
            (0..SAVE_TRIES - 1).map(save_pause).collect::<Vec<_>>()
        );
        assert_eq!(f.queue.task(id).unwrap().state, State::Running);
        assert_eq!(attempt_state(&f, id, 1), "running");

        // While this process executes the attempt, recovery leaves it alone.
        let active = Executing::start(c.attempt);
        recover_with(&f.place, &mut f.queue, live_own, &mut HashMap::new()).unwrap();
        assert_eq!(f.queue.task(id).unwrap().state, State::Running);
        assert_eq!(attempt_state(&f, id, 1), "running");
        drop(active);

        // Once it is not executing, recovery interrupts it and the task runs again.
        query_only(&mut f.queue, false);
        recover_with(&f.place, &mut f.queue, live_own, &mut HashMap::new()).unwrap();
        assert_eq!(f.queue.task(id).unwrap().state, State::Queued);
        assert_eq!(attempt_state(&f, id, 1), "interrupted");
        let again = f
            .queue
            .claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        assert_eq!(again.n, 2, "the task runs again");
    }

    #[test]
    fn a_cancelled_task_is_dropped_without_retrying_the_save() {
        let mut f = Fixture::new();
        let id = f.add("cancelled");
        let owner = own_owner();
        let c = f
            .queue
            .claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        f.queue.decide(id, State::Cancelled, None).unwrap();
        let mut pauses = Vec::new();
        assert!(
            !end_attempt_with(
                &mut f.queue,
                &c,
                Err("the agent failed".into()),
                None,
                |_, pause| pauses.push(pause),
            )
            .unwrap()
        );
        assert!(pauses.is_empty(), "cancelled is not a failed save");
        assert_eq!(f.queue.task(id).unwrap().state, State::Cancelled);
        recover_with(&f.place, &mut f.queue, live_own, &mut HashMap::new()).unwrap();
        assert_eq!(f.queue.task(id).unwrap().state, State::Cancelled);
        assert!(
            f.queue
                .claim(Some(id), &owner, |_| unreachable!())
                .unwrap()
                .is_none()
        );
    }

    fn ended(outcome: Halt) -> Result<run::Done, String> {
        Ok(run::Done {
            outcome: Err(outcome),
            progress: runner::Progress::default(),
        })
    }

    #[test]
    fn a_broken_main_branch_lets_all_tasks_wait_with_one_reason() {
        let mut f = Fixture::new();
        for key in ["a", "b", "c"] {
            let id = f.add(key);
            let c = f.claim(id);
            let middle = "ok\n".repeat(500);
            let output = format!("the checks already fail\n{middle}\nerror: x\n");
            let broken = ended(Halt::BrokenMain(output));
            assert!(!end_attempt(&mut f.queue, &c, broken, None).unwrap());
            let task = f.queue.task(id).unwrap();
            assert_eq!(task.state, State::Queued);
            assert_eq!(
                task.reason.as_deref(),
                Some(
                    "the main branch fails its own checks at sha, so its tasks wait for a new commit"
                )
            );
        }
        let known = f.queue.broken("/p", "sha").unwrap().unwrap();
        assert!(known.why.starts_with("the checks already fail\n"));
        assert!(known.why.ends_with("error: x"), "{}", known.why);
        assert_eq!(f.queue.broken("/p", "repaired").unwrap(), None);
        assert_eq!(f.queue.all_broken().unwrap().len(), 1);
        // The cause may have been the computer, so one task may try again after an hour.
        assert!(still_broken(&known, known.at + BROKEN_REST - 1));
        assert!(!still_broken(&known, known.at + BROKEN_REST));
        assert!(broken_reason("1234abcd5678").contains("at 1234abcd,"));
    }

    #[test]
    fn only_checks_that_passed_clear_a_broken_main_branch() {
        let mut f = Fixture::new();
        f.queue.set_broken("/p", "sha", "x").unwrap();
        for (key, ending) in [
            ("told", ended(Halt::Told)),
            ("question", ended(Halt::Ask("still needed?".into()))),
            ("error", Err("no space on the disk".into())),
        ] {
            let id = f.add(key);
            let c = f.claim(id);
            let _ = end_attempt(&mut f.queue, &c, ending, None);
            assert!(f.queue.broken("/p", "sha").unwrap().is_some(), "{key}");
        }
        let id = f.add("asks");
        let c = f.claim(id);
        let mut worked = ended(Halt::Ask("too large".into())).unwrap();
        worked.progress.tokens_in = 5;
        end_attempt(&mut f.queue, &c, Ok(worked), None).unwrap();
        assert_eq!(f.queue.broken("/p", "sha").unwrap(), None);
    }

    #[test]
    fn origin_error_line_keeps_only_the_first_line() {
        assert_eq!(
            origin_error_line(12, "git fetch failed: no route\nmore detail\n"),
            "Task 12 starts from the code this computer has, because origin did not answer: git fetch failed: no route"
        );
    }
    /// git may not read the settings of the user inside a lock, so Conyard skips this when it
    /// checks itself.
    mod needs_lock {
        use super::*;

        #[test]
        fn a_task_gets_the_newest_commit_from_origin_as_its_base() {
            let mut f = Fixture::new();
            f.place.settings =
                toml::from_str("[[workers]]\nname='w'\ncli='opencode'\nmodel='a/b'\n").unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let (origin, local) = (tmp.path().join("origin"), tmp.path().join("local"));
            fs::create_dir_all(origin.join(".conyard")).unwrap();
            git(&origin, &["init", "-q", "-b", "main"]).unwrap();
            let commit = |file: &str, text: &str| -> String {
                fs::write(origin.join(file), text).unwrap();
                git(&origin, &["add", file]).unwrap();
                let who = ["-c", "user.name=t", "-c", "user.email=t@localhost"];
                let what = ["-c", "commit.gpgsign=false", "commit", "-q", "-m", "x"];
                git(&origin, &[&who[..], &what].concat()).unwrap();
                git(&origin, &["rev-parse", "HEAD"]).unwrap().trim().into()
            };
            let checks = "checks = ['true']\ntest_format = 'none'\n";
            commit(".conyard/project.toml", checks);
            git(tmp.path(), &["clone", "-q", "origin", "local"]).unwrap();
            crate::project::Project::open(&local)
                .unwrap()
                .enable(&f.place.conyard_home)
                .unwrap();
            let contract =
                Contract::parse("goal='g'\ndone_when='d'\nkind='code'\npaths=['a']").unwrap();
            let new = New {
                project: &local,
                source: "test",
                source_key: "fresh",
                contract: &contract,
                worker: None,
                priority: 0,
            };
            let id = f.queue.add(&new).unwrap().0;
            let task = f.queue.task(id).unwrap();
            // The origin moves on after the task was added, and the copy does not know it yet.
            let newest = commit("a.txt", "new\n");
            let (_, found) = base_of(&f.place, &task, None, &RefCell::new(None)).unwrap();
            assert_eq!(found.base_sha, newest);
        }
    }
}
