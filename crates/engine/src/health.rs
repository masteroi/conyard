//! Health rules: facts about programs, tasks, disk and GitHub become lines.
//! The rules in `lines` and `top` are pure; `gather` collects the facts and never fails as a whole.

use crate::{
    limits::Limits,
    overview, process,
    queue::{CodeReview, Queue, State},
    services,
    settings::Settings,
    story, waits, work,
};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// How long `df` and `gh auth status` may take, and how long the answer of `gh` is kept.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
const GH_TTL: Duration = Duration::from_secs(60);
static GH_CACHE: Mutex<Option<(Instant, Option<bool>)>> = Mutex::new(None);

/// Longest time a running or checking task may go without a sign of life.
pub const MAX_SILENCE_S: u64 = 20 * 60;
/// Longest time a proven task may wait for a pull request.
pub const MAX_PROVEN_WITHOUT_PR_S: u64 = 30 * 60;
/// Fewest bytes that may be free on the disk.
pub const MIN_FREE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// The part that is named when settings or limits cannot be read.
const WORKERS: &str = "The state of the workers";
/// One gigabyte, for the words shown to a person.
const GB: u64 = 1024 * 1024 * 1024;
/// Most tasks waiting for an answer that get a line of their own.
const MAX_NAMED_WAITING: usize = 3;
/// Longest reason shown for a task waiting for an answer, including `…`.
const REASON_MAX: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Fine,
    Problem,
    Unknown,
}

/// One checked fact, or several of the same kind, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub mark: Mark,
    pub what: String,
    pub next: Option<String>,
    /// How many facts the line stands for.
    pub count: usize,
}

/// A running Conyard program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Web,
    Work,
    Review,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub kind: Kind,
    /// The only worker this program serves, or None for every worker of its kind.
    pub worker: Option<String>,
    /// Unix second when it started.
    pub since: i64,
}

/// One approved worker from the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worker {
    pub name: String,
    pub off: bool,
    pub resting: bool,
    pub reviews_only: bool,
}

/// One task from the queue and its publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    /// The folder of its project.
    pub project: String,
    pub state: State,
    /// Why the task stopped and waits for an answer.
    pub reason: Option<String>,
    /// Seconds since the running attempt last gave a sign of life.
    pub sign_of_life: Option<u64>,
    pub pull_request: Option<String>,
    /// Seconds since the result was proven.
    pub proven: Option<u64>,
    /// The worker the task asks for, or None for any.
    pub worker: Option<String>,
    /// Its pull request has code that waits for a code review.
    pub waits_for_review: bool,
    /// It is queued, but too many results of its project wait for review.
    pub waits_for_room: bool,
    /// What GitHub's checks say about its pull request, from `overview::held`.
    pub held: Option<overview::Held>,
}

/// Everything the rules need. A `None` fact could not be checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    /// How many results of one project may wait for review, from the settings.
    pub most_waiting: usize,
    pub programs: Vec<Program>,
    /// Programs that ended by themselves, as `services::ended` remembers them. For these only
    /// kind and worker count, not `since`.
    pub ended: Vec<Program>,
    pub workers: Vec<Worker>,
    pub tasks: Vec<Task>,
    pub free_bytes: Option<u64>,
    pub github: Option<bool>,
    /// The parts that could not be read. An empty list above would look like good news.
    pub unread: Vec<&'static str>,
    pub now: i64,
}

fn line(mark: Mark, what: impl Into<String>, next: Option<String>) -> Line {
    Line {
        mark,
        what: what.into(),
        next,
        count: 1,
    }
}
fn fine(what: impl Into<String>) -> Line {
    line(Mark::Fine, what, None)
}
fn problem(what: impl Into<String>, next: impl Into<String>) -> Line {
    line(Mark::Problem, what, Some(next.into()))
}
fn unknown(subject: impl Into<String>) -> Line {
    line(
        Mark::Unknown,
        format!("{} could not be checked", subject.into()),
        None,
    )
}

fn uptime(now: i64, since: i64) -> String {
    let s = now.saturating_sub(since).max(0);
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s / 60)
    } else {
        format!("{} h", s / 3600)
    }
}
fn minutes(s: u64) -> String {
    format!("{} min", s / 60)
}
/// "1 task waits" for one, `many` for more.
fn many(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}
fn start_command(w: &Worker) -> String {
    if w.reviews_only {
        format!("Run: conyard review --watch --worker {}", w.name)
    } else {
        format!("Run: conyard work --watch --only {}", w.name)
    }
}
/// The number at the end of a pull request address, so the oldest one comes first.
fn pr_number(address: &str) -> u64 {
    address
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(u64::MAX)
}

/// The first line of a reason, cleaned and short enough for one health line.
fn short_reason(reason: Option<&str>) -> Option<String> {
    let plain = story::plain(reason?);
    let line = plain.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= REASON_MAX {
        return Some(line.to_string());
    }
    let cut: String = line.chars().take(REASON_MAX - 1).collect();
    Some(format!("{}…", cut.trim_end()))
}

/// The results of one project that wait for a person, and what they hold back.
#[derive(Default)]
struct Room<'a> {
    /// Every task in review, and the pull requests among them.
    results: Vec<i64>,
    open: Vec<&'a str>,
    /// Proven for long, but without a pull request, because there is no place.
    blocked: usize,
    /// Queued tasks that do not start before a result is merged or closed.
    held: usize,
}

impl Room<'_> {
    /// One line for the whole project, when its results hold something back.
    fn line(&self, project: &str) -> Option<Line> {
        let mut what = if self.blocked > 0 {
            let results = many(self.blocked, "result waits", "results wait");
            let open = self.open.len();
            format!("{results}, because {open} pull requests are open already")
        } else if self.held > 0 {
            let name = Path::new(project).file_name().unwrap_or_default();
            let results = many(self.results.len(), "result waits", "results wait");
            format!(
                "No new task of {} starts: {results} for review",
                name.display()
            )
        } else {
            return None;
        };
        if self.blocked > 0 && self.held > 0 {
            what += ", and no new task starts";
        }
        let mut oldest = self.open.clone();
        oldest.sort_by_key(|a| pr_number(a));
        oldest.truncate(MAX_NAMED_WAITING);
        let next = match (oldest.is_empty(), self.results.iter().min()) {
            (true, Some(id)) => format!("Run: conyard publish {id}"),
            _ => format!(
                "Merge or close one of them, the oldest first: {}",
                oldest.join(", ")
            ),
        };
        Some(Line {
            count: self.blocked.max(1),
            ..problem(what, next)
        })
    }
}

/// One line per checked fact, in the order of the rules.
pub fn lines(facts: &Facts) -> Vec<Line> {
    let mut out = Vec::new();
    let programs = &facts.programs;

    match programs.iter().find(|p| p.kind == Kind::Web) {
        Some(web) => out.push(fine(format!(
            "The board (web) has been running for {}",
            uptime(facts.now, web.since)
        ))),
        None => out.push(problem(
            "The board (web) is not running",
            "Run: conyard web",
        )),
    }
    // Also when the settings were lost: then nothing can work, and silence would hide it.
    if facts.workers.is_empty() && !facts.unread.contains(&WORKERS) {
        out.push(problem("No worker is approved", "Run: conyard setup"));
    }
    let queued: Vec<&Task> = (facts.tasks.iter())
        .filter(|t| t.state == State::Queued)
        .collect();
    let review_waiting = facts.tasks.iter().filter(|t| t.waits_for_review).count();
    // Rule (1) gives one line for all workers, so it counts them instead of naming them.
    let (mut idle_work, mut idle_review) = (0, 0);
    for w in &facts.workers {
        if w.off || w.resting {
            continue;
        }
        // A program without a name serves every worker of its kind.
        let kind = if w.reviews_only {
            Kind::Review
        } else {
            Kind::Work
        };
        let name = w.name.as_str();
        let served = |p: &Program| p.kind == kind && p.worker.as_deref().is_none_or(|n| n == name);
        if programs.iter().any(served) {
            out.push(fine(format!("Worker {name} is running")));
            continue;
        }
        // A worker that does not run is a problem only when somebody misses it.
        let waiting = if w.reviews_only {
            review_waiting
        } else {
            queued.len()
        };
        if waiting > 0 && !programs.iter().any(|p| p.kind == kind) {
            if w.reviews_only {
                idle_review += 1
            } else {
                idle_work += 1
            }
        } else if let Some(t) = (queued.iter())
            .filter(|t| t.worker.as_deref() == Some(name))
            .min_by_key(|t| t.id)
        {
            let what = format!(
                "Task {} waits for worker {name}, which is not running",
                t.id
            );
            out.push(problem(what, start_command(w)));
        } else if (facts.ended.iter()).any(|p| p.kind == kind && p.worker.as_deref() == Some(name))
        {
            let what = format!("Worker {name} ended by itself");
            out.push(problem(what, start_command(w)));
        } else {
            out.push(fine(format!(
                "Worker {name} is not running, and no task needs it"
            )));
        }
    }
    if idle_work > 0 {
        let what = many(queued.len(), "task waits", "tasks wait");
        let line = format!("{what}, and no worker for tasks is running");
        out.push(problem(line, "Run: conyard work --watch"));
    }
    if idle_review > 0 {
        let what = many(
            review_waiting,
            "pull request waits for a code review",
            "pull requests wait for a code review",
        );
        let line = format!("{what}, and no reviewer is running");
        out.push(problem(line, "Run: conyard review --watch"));
    }

    // The limit holds for each project, so the results are counted for each one too.
    let mut rooms: BTreeMap<&str, Room> = BTreeMap::new();
    for t in &facts.tasks {
        let room = rooms.entry(&t.project).or_default();
        room.held += usize::from(t.waits_for_room);
        if t.state == State::Review {
            room.results.push(t.id);
            room.open.extend(t.pull_request.as_deref());
        }
    }

    for t in &facts.tasks {
        if matches!(t.state, State::Running | State::Checking) {
            match t.sign_of_life {
                None => out.push(unknown(format!("Sign of life of task {}", t.id))),
                Some(s) if s > MAX_SILENCE_S => out.push(problem(
                    format!("Task {} has had no sign of life for {}", t.id, minutes(s)),
                    format!("Inspect with: conyard show {}", t.id),
                )),
                Some(_) => out.push(fine(format!("Task {} is alive", t.id))),
            }
        }
        if t.state == State::Review {
            if let Some(room) = rooms.get_mut(t.project.as_str())
                && room.open.len() >= facts.most_waiting
                && t.pull_request.is_none()
                && t.proven.is_some_and(|s| s > MAX_PROVEN_WITHOUT_PR_S)
            {
                room.blocked += 1;
                continue;
            }
            match t.proven {
                None => out.push(unknown(format!("Proof of task {}", t.id))),
                Some(_) if t.pull_request.is_some() => match t.held.as_ref() {
                    Some(overview::Held::Failed(words)) => out.push(problem(
                        format!("Task {}: {words}", t.id),
                        format!("Inspect with: conyard show {}", t.id),
                    )),
                    Some(overview::Held::Waits(words)) => {
                        out.push(fine(format!("Task {} has a pull request, {words}", t.id)))
                    }
                    None => out.push(fine(format!(
                        "Task {} has a pull request that waits for a merge",
                        t.id
                    ))),
                },
                Some(s) if s > MAX_PROVEN_WITHOUT_PR_S => out.push(problem(
                    format!(
                        "Task {} has been proven without a pull request for {}",
                        t.id,
                        minutes(s)
                    ),
                    format!("Run: conyard publish {}", t.id),
                )),
                Some(_) => out.push(fine(format!("Task {} waits for its pull request", t.id))),
            }
        }
    }
    out.extend(
        rooms
            .iter()
            .filter_map(|(project, room)| room.line(project)),
    );

    let mut waiting: Vec<_> = facts
        .tasks
        .iter()
        .filter(|t| t.state == State::NeedsYou)
        .collect();
    waiting.sort_by_key(|t| t.id);
    for t in waiting.iter().take(MAX_NAMED_WAITING) {
        let what = match short_reason(t.reason.as_deref()) {
            Some(reason) => format!("Task {} waits for your answer: {reason}", t.id),
            None => format!("Task {} waits for your answer", t.id),
        };
        out.push(problem(
            what,
            format!("Read it with: conyard show {}", t.id),
        ));
    }
    let more = waiting.len().saturating_sub(MAX_NAMED_WAITING);
    if more > 0 {
        let what = if more == 1 {
            "1 more task waits for your answer".into()
        } else {
            format!("{more} more tasks wait for your answer")
        };
        out.push(Line {
            count: more,
            ..problem(what, "See them with: conyard list")
        });
    }

    out.extend(facts.unread.iter().map(|part| unknown(*part)));
    match facts.free_bytes {
        None => out.push(unknown("Free disk space")),
        Some(b) if b < MIN_FREE_BYTES => out.push(problem(
            format!("Only {} GB of disk space is free", b / GB),
            "Free space on the disk",
        )),
        Some(b) => out.push(fine(format!("{} GB of disk space is free", b / GB))),
    }
    match facts.github {
        None => out.push(unknown("GitHub")),
        Some(false) => out.push(problem(
            "GitHub cannot be reached",
            "Check the network and the sign-in",
        )),
        Some(true) => out.push(fine("GitHub can be reached")),
    }
    out
}

/// The single line on top: all well, how many problems, or not all checked.
pub fn top(lines: &[Line]) -> Line {
    let problems: usize = lines
        .iter()
        .filter(|l| l.mark == Mark::Problem)
        .map(|l| l.count)
        .sum();
    if problems > 0 {
        let what = if problems == 1 {
            "1 problem".into()
        } else {
            format!("{problems} problems")
        };
        return line(Mark::Problem, what, None);
    }
    if lines.iter().any(|l| l.mark == Mark::Unknown) {
        return line(Mark::Unknown, "Not everything could be checked", None);
    }
    fine("All is well")
}

/// Collects the facts for the health rules. Every part stands on its own: a part that cannot be
/// read becomes `None` or an empty list, never an error that hides the other parts.
pub fn gather(conyard_home: &Path) -> Facts {
    gather_with(conyard_home, process::started)
}

fn gather_with(conyard_home: &Path, started: impl Fn(u32) -> Option<String>) -> Facts {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut unread = Vec::new();
    let queue = Queue::open_read_only(conyard_home);
    // Before the first task there is no database yet. That is nothing to worry about.
    let new = fs::symlink_metadata(conyard_home.join("conyard.db"))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    let limits = match &queue {
        _ if new => Some(Vec::new()),
        Ok(q) => q.all_limits().ok(),
        Err(_) => None,
    };
    let workers = match (read_settings(conyard_home), limits) {
        (Some(settings), Some(limits)) => workers(settings, limits, now),
        _ => {
            unread.push(WORKERS);
            Vec::new()
        }
    };
    // The overview shows an empty board when the queue cannot be read, so this asks first.
    let readable = queue
        .as_ref()
        .is_ok_and(|q| q.summaries().is_ok() && q.tasks().is_ok());
    if !readable && !new {
        unread.push("The tasks");
    }
    // The running programs are read first: that notes the ones that just ended.
    Facts {
        most_waiting: Settings::look(conyard_home).work.results_waiting(),
        programs: programs(conyard_home, now, &started),
        ended: ended_programs(conyard_home, now),
        workers,
        tasks: tasks(conyard_home, queue.as_ref().ok(), now),
        free_bytes: disk(conyard_home),
        github: github(),
        unread,
        now,
    }
}

/// The running programs that Conyard remembers.
fn programs(
    conyard_home: &Path,
    now: i64,
    started: &impl Fn(u32) -> Option<String>,
) -> Vec<Program> {
    services::read(conyard_home, started)
        .into_iter()
        .filter_map(|s| {
            let kind = kind_of(&s.kind)?;
            // Its file was written when it started. The recorded start is text in local time.
            let since = fs::metadata(services::file(conyard_home, s.pid))
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map_or(now, |d| d.as_secs() as i64);
            Some(Program {
                kind,
                worker: s.worker,
                since,
            })
        })
        .collect()
}

fn kind_of(kind: &str) -> Option<Kind> {
    match kind {
        services::WEB => Some(Kind::Web),
        services::WORK => Some(Kind::Work),
        services::REVIEW => Some(Kind::Review),
        _ => None,
    }
}

/// The programs that ended by themselves. A `since` means nothing for them.
fn ended_programs(conyard_home: &Path, now: i64) -> Vec<Program> {
    (services::ended(conyard_home).into_iter())
        .filter_map(|s| {
            Some(Program {
                kind: kind_of(&s.kind)?,
                worker: s.worker,
                since: now,
            })
        })
        .collect()
}

/// Settings tell which workers exist, `Queue::all_limits` tells which are off or resting.
fn workers(settings: Settings, limits: Vec<(String, Limits)>, now: i64) -> Vec<Worker> {
    let limits: HashMap<_, _> = limits.into_iter().collect();
    settings
        .workers
        .into_iter()
        .map(|w| {
            let limit = limits.get(&w.name);
            Worker {
                name: w.name,
                off: limit.is_some_and(|l| {
                    l.off_why.is_some() || l.ends_at.is_some_and(|end| now >= end)
                }),
                resting: limit.is_some_and(|l| l.rests_until.is_some_and(|until| now < until)),
                reviews_only: w.direct,
            }
        })
        .collect()
}

fn read_settings(conyard_home: &Path) -> Option<Settings> {
    match fs::read_to_string(conyard_home.join("settings.toml")) {
        Ok(text) => toml::from_str(&text).ok(),
        // Nobody has approved a worker yet.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Settings::default()),
        Err(_) => None,
    }
}

/// The newest modification time of the plain files directly in `dir`, or of `dir` itself when it
/// holds none. Folders and links inside it do not count.
fn newest_sign(dir: &Path) -> Option<SystemTime> {
    let entries = fs::read_dir(dir).ok()?;
    let newest = entries
        .flatten()
        .filter_map(|entry| {
            let meta = fs::symlink_metadata(entry.path()).ok()?;
            meta.is_file().then_some(meta)
        })
        .filter_map(|meta| meta.modified().ok())
        .max();
    match newest {
        Some(at) => Some(at),
        None => fs::metadata(dir).ok()?.modified().ok(),
    }
}

fn tasks(conyard_home: &Path, queue: Option<&Queue>, now: i64) -> Vec<Task> {
    let Ok(view) = overview::read(conyard_home) else {
        return Vec::new();
    };
    // A card holds only the name of the folder, which two projects can share.
    let mut projects: HashMap<i64, String> = queue
        .and_then(|q| q.tasks().ok())
        .unwrap_or_default()
        .into_iter()
        .map(|t| (t.id, t.project))
        .collect();
    // What GitHub's checks say about the pull request of each card, while the cards still exist.
    let mut held: HashMap<i64, overview::Held> = view
        .cards
        .iter()
        .filter_map(|card| view.held(card).map(|h| (card.id, h)))
        .collect();
    view.cards
        .into_iter()
        .map(|card| {
            // Code that waits for a review needs a pull request to be read.
            let waits_for_review =
                card.pull_request.is_some() && card.code_review == Some(CodeReview::Waiting);
            Task {
                id: card.id,
                project: projects.remove(&card.id).unwrap_or(card.project),
                waits_for_room: matches!(card.waits, Some(waits::Reason::Full(_))),
                state: card.state,
                reason: card.reason,
                sign_of_life: work::newest_run(conyard_home, card.id)
                    .and_then(|dir| newest_sign(&dir))
                    .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .map(|at| now.saturating_sub(at as i64).max(0) as u64),
                pull_request: card.pull_request,
                proven: u64::try_from(now.saturating_sub(card.changed_at)).ok(),
                worker: card.worker,
                waits_for_review,
                held: held.remove(&card.id),
            }
        })
        .collect()
}

/// Free bytes on the disk that holds `conyard_home`, or `None` if `df` cannot be read.
fn disk(conyard_home: &Path) -> Option<u64> {
    let (ok, text) = answer_of(Command::new("/bin/df").arg("-k").arg(conyard_home))?;
    ok.then(|| free_bytes(&text))?
}

/// Available bytes from `/bin/df -k`. A long filesystem name makes `df` wrap the numbers onto
/// the next line, so find the `Use%` column and take the column before it.
fn free_bytes(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let pct = words.iter().position(|w| w.ends_with('%'))?;
            (pct >= 3).then(|| words[pct - 1].parse::<u64>().ok())?
        })
        .map(|kb| kb.saturating_mul(1024))
}

/// Answer from `gh auth status`, at most once a minute. No output or login text is kept.
fn github() -> Option<bool> {
    let mut cache = GH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, answer)) = *cache
        && at.elapsed() < GH_TTL
    {
        return answer;
    }
    let answer = gh_auth_status();
    *cache = Some((Instant::now(), answer));
    answer
}

fn gh_auth_status() -> Option<bool> {
    answer_of(Command::new("gh").args(["auth", "status"])).map(|(ok, _)| ok)
}

/// Runs a small program and gives its success and its output, or None when it cannot start or
/// takes too long. A disk that hangs must not hold up everything else.
fn answer_of(command: &mut Command) -> Option<(bool, String)> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Read while it runs, so that a long answer never blocks it. A helper of the program may
    // keep its output open, so even the end of the output has a time limit.
    let mut output = child.stdout.take()?;
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let _ = send.send(output.read_to_string(&mut text).map(|_| text));
    });
    let deadline = Instant::now() + ANSWER_TIMEOUT;
    let text = receive
        .recv_timeout(ANSWER_TIMEOUT)
        .ok()
        .and_then(Result::ok);
    while text.is_some() && Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return text.map(|text| (status.success(), text));
        }
        thread::sleep(Duration::from_millis(5));
    }
    // A program that hangs in the system may not even end now, so only a thread waits for it,
    // and the system can forget it afterwards.
    let _ = child.kill();
    thread::spawn(move || child.wait());
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            most_waiting: 5,
            programs: vec![program(Kind::Web, None)],
            ended: vec![],
            // Switched off, so it needs no program and gets no line.
            workers: vec![Worker {
                off: true,
                ..worker("off")
            }],
            tasks: vec![],
            free_bytes: Some(MIN_FREE_BYTES),
            github: Some(true),
            unread: vec![],
            now: 100,
        }
    }
    fn program(kind: Kind, worker: Option<&str>) -> Program {
        Program {
            kind,
            worker: worker.map(str::to_owned),
            since: 90,
        }
    }
    fn worker(name: &str) -> Worker {
        Worker {
            name: name.into(),
            off: false,
            resting: false,
            reviews_only: false,
        }
    }
    fn task(id: i64, state: State) -> Task {
        Task {
            id,
            project: "/p".into(),
            waits_for_room: false,
            state,
            reason: None,
            sign_of_life: None,
            pull_request: None,
            proven: None,
            worker: None,
            waits_for_review: false,
            held: None,
        }
    }
    fn find<'a>(got: &'a [Line], needle: &str) -> Option<&'a Line> {
        got.iter().find(|l| l.what.contains(needle))
    }
    fn check(got: &[Line], needle: &str, mark: Mark, next: Option<&str>) {
        let l = find(got, needle).unwrap_or_else(|| panic!("no line for {needle}"));
        assert_eq!(l.mark, mark, "{needle}");
        assert_eq!(l.next.as_deref(), next, "{needle}");
    }
    fn cannot_check(got: &[Line], needle: &str) {
        let l = find(got, needle).unwrap();
        assert_eq!(l.mark, Mark::Unknown);
        assert!(l.what.contains("could not be checked"));
        assert!(l.next.is_none());
    }

    #[test]
    fn all_is_well_when_every_fact_is_fine() {
        let got = lines(&facts());
        assert!(got.iter().all(|l| l.mark == Mark::Fine));
        assert!(find(&got, "board (web)").unwrap().what.contains("10 s"));
        assert_eq!(top(&got), fine("All is well"));
    }

    #[test]
    fn without_an_approved_worker_nothing_can_work() {
        let mut f = facts();
        f.workers.clear();
        let next = Some("Run: conyard setup");
        check(&lines(&f), "No worker is approved", Mark::Problem, next);
        f.unread.push(WORKERS);
        assert!(find(&lines(&f), "No worker is approved").is_none());
    }

    #[test]
    fn no_web_program_is_a_problem() {
        let mut f = facts();
        f.programs.clear();
        check(
            &lines(&f),
            "board (web)",
            Mark::Problem,
            Some("Run: conyard web"),
        );
    }

    #[test]
    fn a_worker_is_running_only_with_a_program() {
        let mut f = facts();
        f.workers.push(worker("fast"));
        check(&lines(&f), "Worker fast is not running", Mark::Fine, None);
        f.programs.push(program(Kind::Work, Some("fast")));
        check(&lines(&f), "Worker fast is running", Mark::Fine, None);
    }

    #[test]
    fn a_worker_that_is_off_or_resting_needs_no_program() {
        let mut f = facts();
        let mut off = worker("off");
        off.off = true;
        let mut resting = worker("rest");
        resting.resting = true;
        f.workers.extend([off, resting]);
        let got = lines(&f);
        assert!(got.iter().all(|l| l.mark == Mark::Fine));
        assert!(find(&got, "is not running").is_none());
    }

    #[test]
    fn a_reviews_only_worker_needs_a_review_program() {
        let mut f = facts();
        let mut direct = worker("reviewer");
        direct.reviews_only = true;
        f.workers.push(direct);
        let missing = "Worker reviewer is not running";
        check(&lines(&f), missing, Mark::Fine, None);
        f.programs.push(program(Kind::Work, Some("reviewer")));
        check(&lines(&f), missing, Mark::Fine, None);
        f.programs.push(program(Kind::Review, Some("reviewer")));
        check(&lines(&f), "Worker reviewer is running", Mark::Fine, None);
    }

    #[test]
    fn a_program_without_a_name_serves_every_worker_of_its_kind() {
        let mut f = facts();
        let mut reviewer = worker("reviewer");
        reviewer.reviews_only = true;
        f.workers.extend([worker("a"), worker("b"), reviewer]);
        f.programs.push(program(Kind::Work, None));
        let got = lines(&f);
        check(&got, "Worker a is running", Mark::Fine, None);
        check(&got, "Worker b is running", Mark::Fine, None);
        check(&got, "Worker reviewer is not running", Mark::Fine, None);
        f.programs.push(program(Kind::Review, None));
        check(&lines(&f), "Worker reviewer is running", Mark::Fine, None);
    }

    #[test]
    fn waiting_tasks_without_a_worker_program_make_one_problem() {
        // Also with nothing ended: after a restart the tasks still need a worker.
        let mut f = facts();
        f.workers.extend([worker("a"), worker("b")]);
        f.tasks
            .extend([task(1, State::Queued), task(2, State::Queued)]);
        let got = lines(&f);
        check(
            &got,
            "2 tasks wait, and no worker for tasks is running",
            Mark::Problem,
            Some("Run: conyard work --watch"),
        );
        assert_eq!(
            got.iter()
                .filter(|l| l.what.contains("no worker for"))
                .count(),
            1
        );
        assert!(find(&got, "ended by itself").is_none());

        let mut f = facts();
        let mut reader = worker("reader");
        reader.reviews_only = true;
        let mut reader2 = worker("reader2");
        reader2.reviews_only = true;
        f.workers.extend([reader, reader2]);
        let mut t = task(3, State::Review);
        t.pull_request = Some("https://github.com/o/r/pull/1".into());
        t.waits_for_review = true;
        f.tasks.push(t);
        let got = lines(&f);
        check(
            &got,
            "1 pull request waits for a code review, and no reviewer is running",
            Mark::Problem,
            Some("Run: conyard review --watch"),
        );
        assert_eq!(
            got.iter()
                .filter(|l| l.what.contains("no reviewer"))
                .count(),
            1
        );
    }

    #[test]
    fn no_program_for_tasks_wins_over_a_named_task_and_an_ended_program() {
        let mut f = facts();
        f.workers.extend([worker("a"), worker("b")]);
        f.ended.push(program(Kind::Work, Some("a")));
        let mut t = task(5, State::Queued);
        t.worker = Some("b".into());
        f.tasks.push(t);
        let got = lines(&f);
        check(
            &got,
            "1 task waits, and no worker for tasks is running",
            Mark::Problem,
            Some("Run: conyard work --watch"),
        );
        assert!(find(&got, "ended by itself").is_none());
        assert!(find(&got, "Task 5 waits for worker").is_none());
    }

    #[test]
    fn a_queued_task_names_the_worker_that_is_not_running() {
        let mut f = facts();
        f.workers.extend([worker("fast"), worker("other")]);
        f.programs.push(program(Kind::Work, Some("other")));
        for id in [7, 3] {
            let mut t = task(id, State::Queued);
            t.worker = Some("fast".into());
            f.tasks.push(t);
        }
        let got = lines(&f);
        check(
            &got,
            "Task 3 waits for worker fast, which is not running",
            Mark::Problem,
            Some("Run: conyard work --watch --only fast"),
        );
        assert!(find(&got, "Task 7 waits").is_none());
    }

    #[test]
    fn a_worker_whose_program_ended_by_itself_is_named() {
        let mut f = facts();
        f.workers.push(worker("fast"));
        f.ended.push(program(Kind::Work, Some("fast")));
        // An end of a worker that is not in the settings, and of the board, gives no line.
        f.ended.push(program(Kind::Work, Some("gone")));
        f.ended.push(program(Kind::Web, None));
        // A reviewer of the same name is another program.
        f.workers.push(worker("calm"));
        f.ended.push(program(Kind::Review, Some("calm")));
        let got = lines(&f);
        check(
            &got,
            "Worker fast ended by itself",
            Mark::Problem,
            Some("Run: conyard work --watch --only fast"),
        );
        assert!(find(&got, "gone").is_none());
        check(&got, "Worker calm is not running", Mark::Fine, None);
        assert_eq!(got.iter().filter(|l| l.what.contains("(web)")).count(), 1);
    }

    #[test]
    fn a_worker_that_nobody_misses_leaves_all_well() {
        let mut f = facts();
        f.workers.push(worker("fast"));
        let got = lines(&f);
        check(
            &got,
            "Worker fast is not running, and no task needs it",
            Mark::Fine,
            None,
        );
        assert_eq!(top(&got), fine("All is well"));
    }

    #[test]
    fn a_silent_running_or_checking_task_is_a_problem_past_the_limit() {
        for state in [State::Running, State::Checking] {
            let mut f = facts();
            let mut t = task(7, state);
            for s in [MAX_SILENCE_S - 1, MAX_SILENCE_S, MAX_SILENCE_S + 1] {
                t.sign_of_life = Some(s);
                f.tasks = vec![t.clone()];
                let mark = if s > MAX_SILENCE_S {
                    Mark::Problem
                } else {
                    Mark::Fine
                };
                let next = (s > MAX_SILENCE_S).then_some("Inspect with: conyard show 7");
                check(&lines(&f), "Task 7", mark, next);
            }
            t.state = State::Queued;
            t.sign_of_life = Some(MAX_SILENCE_S + 10_000);
            f.tasks = vec![t];
            assert!(find(&lines(&f), "Task 7").is_none());
        }
    }

    #[test]
    fn a_task_without_a_sign_of_life_fact_is_unknown() {
        let mut f = facts();
        f.tasks.push(task(8, State::Running));
        cannot_check(&lines(&f), "Sign of life of task 8");
    }

    #[test]
    fn a_proven_task_without_a_pull_request_is_a_problem_past_the_limit() {
        let mut f = facts();
        let mut t = task(3, State::Review);
        for s in [
            MAX_PROVEN_WITHOUT_PR_S - 1,
            MAX_PROVEN_WITHOUT_PR_S,
            MAX_PROVEN_WITHOUT_PR_S + 1,
        ] {
            t.proven = Some(s);
            f.tasks = vec![t.clone()];
            let mark = if s > MAX_PROVEN_WITHOUT_PR_S {
                Mark::Problem
            } else {
                Mark::Fine
            };
            let next = (s > MAX_PROVEN_WITHOUT_PR_S).then_some("Run: conyard publish 3");
            check(&lines(&f), "Task 3", mark, next);
        }
        t.pull_request = Some("https://github.com/o/r/pull/1".into());
        t.proven = Some(MAX_PROVEN_WITHOUT_PR_S + 10_000);
        f.tasks = vec![t.clone()];
        check(&lines(&f), "Task 3", Mark::Fine, None);
        t.pull_request = None;
        t.proven = None;
        f.tasks = vec![t];
        cannot_check(&lines(&f), "Proof of task 3");
    }

    #[test]
    fn a_task_waiting_for_an_answer_is_a_problem_with_its_reason() {
        let mut f = facts();
        let mut t = task(7, State::NeedsYou);
        t.reason = Some("\u{1b}[31mWhich model?\u{1b}[0m\t\x07\nsecond line".into());
        f.tasks = vec![t.clone(), task(9, State::NeedsYou)];
        let got = lines(&f);
        check(
            &got,
            "Task 7 waits for your answer: Which model?",
            Mark::Problem,
            Some("Read it with: conyard show 7"),
        );
        check(
            &got,
            "Task 9 waits for your answer",
            Mark::Problem,
            Some("Read it with: conyard show 9"),
        );
        // Nothing stands behind the reason: no second line and no rest of a colour code.
        let what = |got: &[Line]| find(got, "Task 7").unwrap().what.clone();
        assert_eq!(what(&got), "Task 7 waits for your answer: Which model?");
        assert_eq!(top(&got), line(Mark::Problem, "2 problems", None));

        t.reason = Some("x".repeat(REASON_MAX + 10));
        f.tasks = vec![t];
        let cut = "x".repeat(REASON_MAX - 1);
        let got = lines(&f);
        assert_eq!(what(&got), format!("Task 7 waits for your answer: {cut}…"));
    }

    #[test]
    fn at_most_three_waiting_tasks_get_a_line_of_their_own() {
        let mut f = facts();
        f.tasks = [9, 2, 5, 7, 3]
            .into_iter()
            .map(|id| task(id, State::NeedsYou))
            .collect();
        let got = lines(&f);
        let named: Vec<_> = got
            .iter()
            .filter(|l| l.what.starts_with("Task ") && l.what.contains("waits for your answer"))
            .collect();
        assert_eq!(named.len(), 3);
        for (l, id) in named.iter().zip([2, 3, 5]) {
            assert_eq!(l.what, format!("Task {id} waits for your answer"));
            assert_eq!(
                l.next.as_deref(),
                Some(format!("Read it with: conyard show {id}").as_str())
            );
        }
        check(
            &got,
            "2 more tasks wait for your answer",
            Mark::Problem,
            Some("See them with: conyard list"),
        );
        assert_eq!(top(&got), line(Mark::Problem, "5 problems", None));
        f.tasks.pop();
        check(
            &lines(&f),
            "1 more task waits for your answer",
            Mark::Problem,
            Some("See them with: conyard list"),
        );
    }

    #[test]
    fn a_task_in_review_with_a_pull_request_waits_for_a_merge() {
        let mut f = facts();
        let mut t = task(4, State::Review);
        t.proven = Some(10);
        t.pull_request = Some("https://github.com/o/r/pull/1".into());
        f.tasks = vec![t, task(5, State::NeedsYou)];
        let got = lines(&f);
        check(
            &got,
            "Task 4 has a pull request that waits for a merge",
            Mark::Fine,
            None,
        );
        assert_eq!(top(&got), line(Mark::Problem, "1 problem", None));
    }

    #[test]
    fn a_failed_check_of_the_pull_request_is_one_problem() {
        let mut f = facts();
        let mut t = task(4, State::Review);
        t.proven = Some(10);
        t.pull_request = Some("https://github.com/o/r/pull/1".into());
        t.held = Some(overview::Held::Failed("GitHub: tests failed".into()));
        f.tasks = vec![t];
        let got = lines(&f);
        check(
            &got,
            "Task 4: GitHub: tests failed",
            Mark::Problem,
            Some("Inspect with: conyard show 4"),
        );
        assert!(find(&got, "waits for a merge").is_none());
    }

    #[test]
    fn running_checks_of_the_pull_request_are_a_fine_line() {
        let mut f = facts();
        let mut t = task(4, State::Review);
        t.proven = Some(10);
        t.pull_request = Some("https://github.com/o/r/pull/1".into());
        t.held = Some(overview::Held::Waits("GitHub is checking".into()));
        f.tasks = vec![t];
        let got = lines(&f);
        check(
            &got,
            "Task 4 has a pull request, GitHub is checking",
            Mark::Fine,
            None,
        );
        assert_eq!(top(&got), fine("All is well"));
    }

    #[test]
    fn a_pull_request_without_an_answer_keeps_the_line_of_today() {
        let mut f = facts();
        let mut t = task(4, State::Review);
        t.proven = Some(10);
        t.pull_request = Some("https://github.com/o/r/pull/1".into());
        f.tasks = vec![t];
        let got = lines(&f);
        check(
            &got,
            "Task 4 has a pull request that waits for a merge",
            Mark::Fine,
            None,
        );
    }

    #[test]
    fn results_wait_when_pull_requests_fill_the_queue() {
        let mut f = facts();
        for (id, n) in [(1, 20), (2, 3), (3, 10), (4, 40), (5, 7)] {
            let mut t = task(id, State::Review);
            t.proven = Some(10);
            t.pull_request = Some(format!("https://github.com/o/r/pull/{n}"));
            f.tasks.push(t);
        }
        for id in [6, 7] {
            let mut t = task(id, State::Review);
            t.proven = Some(MAX_PROVEN_WITHOUT_PR_S + 1);
            f.tasks.push(t);
        }
        let got = lines(&f);
        check(
            &got,
            "2 results wait, because 5 pull requests are open already",
            Mark::Problem,
            Some(
                "Merge or close one of them, the oldest first: https://github.com/o/r/pull/3, https://github.com/o/r/pull/7, https://github.com/o/r/pull/10",
            ),
        );
        assert!(find(&got, "Task 6").is_none());
        assert!(find(&got, "Task 7").is_none());
    }

    #[test]
    fn one_less_than_the_limit_keeps_the_line_of_today() {
        let mut f = facts();
        for id in 1..5 {
            let mut t = task(id, State::Review);
            t.proven = Some(10);
            t.pull_request = Some(format!("https://github.com/o/r/pull/{id}"));
            f.tasks.push(t);
        }
        let mut t = task(9, State::Review);
        t.proven = Some(MAX_PROVEN_WITHOUT_PR_S + 1);
        f.tasks.push(t);
        let got = lines(&f);
        check(
            &got,
            "Task 9 has been proven without a pull request",
            Mark::Problem,
            Some("Run: conyard publish 9"),
        );
        assert!(find(&got, "results wait, because").is_none());
    }

    #[test]
    fn a_full_queue_without_waiting_results_says_nothing() {
        let mut f = facts();
        for id in 1..=5 {
            let mut t = task(id, State::Review);
            t.proven = Some(10);
            t.pull_request = Some(format!("https://github.com/o/r/pull/{id}"));
            f.tasks.push(t);
        }
        assert!(find(&lines(&f), "results wait, because").is_none());
    }

    #[test]
    fn a_full_project_that_holds_tasks_is_named_once() {
        let mut f = facts();
        f.most_waiting = 2;
        for (id, project) in [(1, "/x/shop"), (2, "/x/shop"), (3, "/x/blog")] {
            let mut t = task(id, State::Review);
            t.project = project.into();
            t.proven = Some(10);
            f.tasks.push(t);
        }
        for id in [4, 5] {
            let mut t = task(id, State::Queued);
            t.project = "/x/shop".into();
            t.waits_for_room = true;
            f.tasks.push(t);
        }
        let what = "No new task of shop starts: 2 results wait for review";
        // Without a pull request there is nothing to merge yet.
        check(
            &lines(&f),
            what,
            Mark::Problem,
            Some("Run: conyard publish 1"),
        );
        f.tasks[1].pull_request = Some("https://github.com/o/r/pull/8".into());
        let next = "Merge or close one of them, the oldest first: https://github.com/o/r/pull/8";
        let got = lines(&f);
        check(&got, what, Mark::Problem, Some(next));
        assert_eq!(got.iter().filter(|l| l.what.contains("starts")).count(), 1);
        assert!(find(&got, "blog").is_none());
    }

    #[test]
    fn disk_space_is_a_problem_below_five_gigabytes() {
        let mut f = facts();
        check(&lines(&f), "disk space", Mark::Fine, None);
        f.free_bytes = Some(MIN_FREE_BYTES - 1);
        check(
            &lines(&f),
            "disk space",
            Mark::Problem,
            Some("Free space on the disk"),
        );
        f.free_bytes = None;
        cannot_check(&lines(&f), "Free disk space");
    }

    #[test]
    fn github_false_is_a_problem_and_missing_github_is_unknown() {
        let mut f = facts();
        check(&lines(&f), "GitHub", Mark::Fine, None);
        f.github = Some(false);
        check(
            &lines(&f),
            "GitHub",
            Mark::Problem,
            Some("Check the network and the sign-in"),
        );
        f.github = None;
        cannot_check(&lines(&f), "GitHub");
    }

    #[test]
    fn top_counts_problems_and_only_reports_unknown_when_there_are_none() {
        let ok = fine("ok");
        let bad = line(Mark::Problem, "bad", None);
        let missing = unknown("something");
        assert_eq!(top(&[]), fine("All is well"));
        assert_eq!(top(std::slice::from_ref(&ok)), fine("All is well"));
        assert_eq!(
            top(&[ok.clone(), bad.clone()]),
            line(Mark::Problem, "1 problem", None)
        );
        assert_eq!(
            top(&[bad.clone(), bad, missing.clone()]),
            line(Mark::Problem, "2 problems", None)
        );
        assert_eq!(
            top(&[ok, missing]),
            line(Mark::Unknown, "Not everything could be checked", None)
        );
    }

    fn set_time(path: &Path, at: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    #[test]
    fn newest_sign_of_a_folder_that_cannot_be_read_is_none() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(newest_sign(&home.path().join("missing")), None);
    }

    #[test]
    fn newest_sign_of_an_empty_folder_is_its_own_time() {
        let home = tempfile::tempdir().unwrap();
        let own = fs::metadata(home.path()).unwrap().modified().unwrap();
        assert_eq!(newest_sign(home.path()), Some(own));
    }

    #[test]
    fn newest_sign_takes_the_newer_of_two_files() {
        let home = tempfile::tempdir().unwrap();
        let older = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let newer = older + Duration::from_secs(60);
        for (name, at) in [("first.log", older), ("second.log", newer)] {
            let path = home.path().join(name);
            fs::write(&path, "x").unwrap();
            set_time(&path, at);
        }
        assert_eq!(newest_sign(home.path()), Some(newer));
    }

    #[test]
    fn newest_sign_leaves_out_a_newer_folder_and_a_link() {
        let home = tempfile::tempdir().unwrap();
        let at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let log = home.path().join("check-baseline.log");
        fs::write(&log, "x").unwrap();
        set_time(&log, at);

        let inner = home.path().join("nested");
        fs::create_dir(&inner).unwrap();
        fs::File::open(&inner)
            .unwrap()
            .set_modified(at + Duration::from_secs(3600))
            .unwrap();
        #[cfg(unix)]
        {
            let target = inner.join("newer-target.log");
            fs::write(&target, "x").unwrap();
            set_time(&target, at + Duration::from_secs(7200));
            std::os::unix::fs::symlink(&target, home.path().join("link.log")).unwrap();
        }
        assert_eq!(newest_sign(home.path()), Some(at));
    }

    #[test]
    fn gather_reads_a_running_program_an_off_worker_and_an_old_task() {
        use crate::{intake::Contract, queue, queue::New, services};

        let home = tempfile::tempdir().unwrap();
        services::save(
            home.path(),
            services::Service {
                kind: services::WEB.into(),
                worker: None,
                pid: std::process::id(),
                started: "Mon Dec 29 10:00:00 2026".into(),
            },
        )
        .unwrap();
        fs::write(
            home.path().join("settings.toml"),
            "[[workers]]\nname='local-w'\ncli='opencode'\nmodel='a/b'\n",
        )
        .unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        q.set_off("local-w", "too expensive").unwrap();
        let id = q
            .add(&New {
                project: Path::new("/projects/demo"),
                source: "file",
                source_key: "old",
                contract: &Contract::parse(
                    "goal='Old task'\ndone_when='d'\nkind='code'\npaths=['old.rs']",
                )
                .unwrap(),
                worker: None,
                priority: 2,
            })
            .unwrap()
            .0;
        let claim = q
            .claim(
                Some(id),
                &queue::Owner {
                    pid: 1,
                    started: "x".into(),
                },
                |_| Ok(("local-w".into(), "sha".into())),
            )
            .unwrap()
            .unwrap();
        drop(q);

        let run = home
            .path()
            .join("runs")
            .join(id.to_string())
            .join(claim.n.to_string());
        fs::create_dir_all(&run).unwrap();
        let log = run.join("events.jsonl");
        fs::write(&log, "{}\n").unwrap();
        let old = SystemTime::now() - Duration::from_secs(40 * 60);
        fs::File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let started = "Mon Dec 29 10:00:00 2026";
        let facts = gather_with(home.path(), |_| Some(started.into()));
        assert_eq!(facts.programs.len(), 1);
        assert_eq!(facts.programs[0].kind, Kind::Web);
        assert!((facts.now - facts.programs[0].since).abs() < 60);
        assert_eq!(facts.workers.len(), 1);
        assert!(facts.workers[0].off && !facts.workers[0].resting);
        assert_eq!(facts.tasks.len(), 1);
        assert_eq!(facts.tasks[0].id, id);
        assert_eq!(facts.tasks[0].state, State::Running);
        assert!(
            facts.tasks[0]
                .sign_of_life
                .is_some_and(|s| s >= MAX_SILENCE_S)
        );
        check(
            &lines(&facts),
            &format!("Task {id} has had no sign of life for"),
            Mark::Problem,
            Some(&format!("Inspect with: conyard show {id}")),
        );
        check(
            &lines(&facts),
            "The board (web) has been running for",
            Mark::Fine,
            None,
        );
    }

    #[test]
    fn gather_sees_a_check_baseline_log_as_a_sign_of_life() {
        use crate::{intake::Contract, queue, queue::New, services};

        let home = tempfile::tempdir().unwrap();
        services::save(
            home.path(),
            services::Service {
                kind: services::WEB.into(),
                worker: None,
                pid: std::process::id(),
                started: "Mon Dec 29 10:00:00 2026".into(),
            },
        )
        .unwrap();
        fs::write(
            home.path().join("settings.toml"),
            "[[workers]]\nname='local-w'\ncli='opencode'\nmodel='a/b'\n",
        )
        .unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        q.set_off("local-w", "too expensive").unwrap();
        let id = q
            .add(&New {
                project: Path::new("/projects/demo"),
                source: "file",
                source_key: "baseline",
                contract: &Contract::parse(
                    "goal='Baseline task'\ndone_when='d'\nkind='code'\npaths=['old.rs']",
                )
                .unwrap(),
                worker: None,
                priority: 2,
            })
            .unwrap()
            .0;
        let claim = q
            .claim(
                Some(id),
                &queue::Owner {
                    pid: 1,
                    started: "x".into(),
                },
                |_| Ok(("local-w".into(), "sha".into())),
            )
            .unwrap()
            .unwrap();
        drop(q);

        let run = home
            .path()
            .join("runs")
            .join(id.to_string())
            .join(claim.n.to_string());
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("check-baseline.log"), "ok\n").unwrap();

        let started = "Mon Dec 29 10:00:00 2026";
        let facts = gather_with(home.path(), |_| Some(started.into()));
        assert_eq!(facts.tasks.len(), 1);
        assert_eq!(facts.tasks[0].id, id);
        assert_eq!(facts.tasks[0].state, State::Running);
        assert!(
            facts.tasks[0]
                .sign_of_life
                .is_some_and(|s| s < MAX_SILENCE_S)
        );
        check(
            &lines(&facts),
            &format!("Task {id} is alive"),
            Mark::Fine,
            None,
        );
    }

    #[test]
    fn what_cannot_be_read_never_looks_healthy() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("conyard.db"), "no database").unwrap();
        fs::write(home.path().join("settings.toml"), "[[workers]\nbroken").unwrap();
        let facts = gather_with(home.path(), |_| None);
        assert_eq!(facts.unread, ["The state of the workers", "The tasks"]);
        let got = lines(&facts);
        cannot_check(&got, "The tasks");
        cannot_check(&got, "The state of the workers");
        assert_ne!(top(&got).mark, Mark::Fine);
    }

    #[test]
    fn a_new_home_has_nothing_that_could_not_be_checked() {
        let home = tempfile::tempdir().unwrap();
        let facts = gather_with(home.path(), |_| None);
        assert!(facts.unread.is_empty(), "{:?}", facts.unread);
        assert!(facts.workers.is_empty() && facts.tasks.is_empty());
        assert!(!home.path().join("conyard.db").exists(), "it only reads");
    }

    #[test]
    fn a_program_answers_with_its_success_and_its_output() {
        let answer = answer_of(Command::new("/bin/echo").arg("hello"));
        assert_eq!(answer, Some((true, "hello\n".into())));
        assert_eq!(answer_of(&mut Command::new("/no/such/program")), None);
        // More than the system keeps between two programs.
        let mut long = Command::new("/bin/sh");
        long.args(["-c", "i=0; while [ $i -lt 3000 ]; do echo 0123456789012345678901234567890123456789; i=$((i+1)); done"]);
        assert_eq!(answer_of(&mut long).unwrap().1.len(), 3000 * 41);
    }

    #[test]
    fn free_bytes_reads_normal_long_and_broken_df_output() {
        let normal = "Filesystem     1K-blocks    Used Available Use% Mounted on\n\
                      /dev/sda1      104857600 50000000  54857600  48% /\n";
        assert_eq!(free_bytes(normal), Some(54857600 * 1024));

        let long = "Filesystem     1K-blocks    Used Available Use% Mounted on\n\
                    /dev/mapper/conyard-very-long-volume-name\n                  104857600 50000000  41943040  40% /\n";
        assert_eq!(free_bytes(long), Some(41943040 * 1024));

        assert_eq!(free_bytes(""), None);
        assert_eq!(
            free_bytes("df: cannot read the table of file systems: broken\n"),
            None
        );
        assert_eq!(
            free_bytes("Filesystem 1K-blocks Available\n/dev/sda1 100 50\n"),
            None
        );
    }
}
