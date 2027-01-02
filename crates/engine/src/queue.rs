//! The only module that writes task state (PLAN sections 3 and 4).
//! Every change of state is one transaction that also writes an event.

use crate::{
    intake::Contract,
    keys::{self, Known},
    settings::Settings,
    usage,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub mod at_work;
mod ci;
pub mod joined;
pub mod repairs;
pub mod reviews;

pub use self::ci::CiSeen;
pub use self::repairs::{Proof, Repair};

/// A running attempt renews its lease every 10 seconds.
pub const RENEW: Duration = Duration::from_secs(10);
pub const LEASE_S: i64 = 40;
/// So many interruptions of one task mean that something is wrong with it.
const MAX_INTERRUPTED: i64 = 3;
/// How often a claim looks again when the queue changed while its worker was asked.
const CLAIM_TRIES: usize = 3;
/// The most characters of the reason a task was added anyway with.
const ANYWAY_MAX: usize = 500;

/// One step per version. Never change a step that was released; add a new one.
pub(crate) const MIGRATIONS: [&str; 19] = [
    "
CREATE TABLE projects (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE
);
CREATE TABLE tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id INTEGER NOT NULL REFERENCES projects(id),
    source TEXT NOT NULL,
    source_key TEXT NOT NULL,
    contract_json TEXT NOT NULL,
    worker TEXT,
    state TEXT NOT NULL,
    reason TEXT,
    priority INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE (project_id, source, source_key)
);
CREATE TABLE attempts (
    id INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES tasks(id),
    n INTEGER NOT NULL,
    worker TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    state TEXT NOT NULL,
    lease_token TEXT NOT NULL,
    lease_until INTEGER NOT NULL,
    owner_pid INTEGER NOT NULL,
    owner_started TEXT NOT NULL,
    session_id TEXT,
    patch_path TEXT,
    stop_reason TEXT,
    tokens_in INTEGER NOT NULL DEFAULT 0,
    tokens_out INTEGER NOT NULL DEFAULT 0,
    cost_usd REAL,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    UNIQUE (task_id, n)
);
CREATE TABLE events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id INTEGER NOT NULL REFERENCES tasks(id),
    attempt_id INTEGER REFERENCES attempts(id),
    at INTEGER NOT NULL,
    kind TEXT NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX events_by_task ON events(task_id);
CREATE INDEX tasks_by_state ON tasks(state, priority, id);
",
    "
CREATE TABLE publications (
    task_id INTEGER PRIMARY KEY REFERENCES tasks(id),
    branch TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    pr_url TEXT
);
",
    "
    ALTER TABLE publications ADD COLUMN review TEXT;
    ALTER TABLE publications ADD COLUMN reviewers TEXT;
    ",
    "
    CREATE TABLE provider_keys (
        name TEXT NOT NULL UNIQUE,
        provider TEXT NOT NULL,
        last4 TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        replaced_at INTEGER
    );
    ",
    "
    ALTER TABLE tasks ADD COLUMN not_before INTEGER;
    ",
    "
    ALTER TABLE tasks ADD COLUMN labels TEXT NOT NULL DEFAULT '[]';
    ",
    "
    CREATE TABLE provider_left (
        provider TEXT NOT NULL PRIMARY KEY,
        requests INTEGER,
        requests_limit INTEGER,
        tokens INTEGER,
        tokens_limit INTEGER,
        resets_at INTEGER,
        seen_at INTEGER NOT NULL
    );
    ",
    "
    CREATE TABLE worker_limits (
        name TEXT NOT NULL PRIMARY KEY,
        off_why TEXT,
        ends_at INTEGER,
        budget_requests INTEGER,
        budget_tokens INTEGER
    );
    ",
    "
    CREATE TABLE ideas (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        text TEXT NOT NULL,
        date INTEGER NOT NULL,
        position INTEGER NOT NULL,
        state TEXT NOT NULL
    );
    CREATE INDEX ideas_by_position ON ideas(position, id);
    ",
    "
    CREATE TABLE done_issues (
        project_id INTEGER NOT NULL REFERENCES projects(id),
        number INTEGER NOT NULL,
        PRIMARY KEY (project_id, number)
    );
    ",
    "
    ALTER TABLE worker_limits ADD COLUMN rests_until INTEGER;
    ",
    "
    ALTER TABLE publications ADD COLUMN reviewed_commit TEXT;
    ALTER TABLE publications ADD COLUMN review_findings INTEGER;
    ALTER TABLE publications ADD COLUMN newest_commit TEXT;
    ",
    "
    CREATE TABLE broken_bases (
        project_id INTEGER NOT NULL REFERENCES projects(id),
        commit_sha TEXT NOT NULL,
        why TEXT NOT NULL,
        at INTEGER NOT NULL,
        PRIMARY KEY (project_id, commit_sha)
    );
    ",
    "
    ALTER TABLE publications ADD COLUMN reading_commit TEXT;
    ALTER TABLE publications ADD COLUMN reading_by TEXT;
    ALTER TABLE publications ADD COLUMN reading_since INTEGER;
    ALTER TABLE publications ADD COLUMN reading_pid INTEGER;
    ALTER TABLE publications ADD COLUMN reading_started TEXT;
    ",
    "
    CREATE TABLE code_reviews (
        id INTEGER PRIMARY KEY,
        task_id INTEGER NOT NULL REFERENCES tasks(id),
        commit_sha TEXT NOT NULL,
        reader TEXT NOT NULL,
        changed_at INTEGER NOT NULL,
        steps TEXT NOT NULL,
        findings TEXT
    );
    CREATE INDEX code_reviews_by_task ON code_reviews (task_id);
    ",
    "
    ALTER TABLE publications ADD COLUMN ci_commit TEXT;
    ALTER TABLE publications ADD COLUMN ci TEXT;
    ALTER TABLE publications ADD COLUMN ci_at INTEGER;
    ALTER TABLE projects ADD COLUMN has_checks INTEGER NOT NULL DEFAULT 0;
    ",
    "
    CREATE TABLE repairs (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        task_id INTEGER NOT NULL REFERENCES tasks(id),
        round INTEGER NOT NULL,
        commit_sha TEXT NOT NULL,
        proof TEXT NOT NULL,
        at INTEGER NOT NULL,
        UNIQUE (task_id, commit_sha)
    );
    ",
    "
    ALTER TABLE worker_limits ADD COLUMN on_since INTEGER;
    ",
    "
    CREATE TABLE at_work (
        id INTEGER PRIMARY KEY AUTOINCREMENT, who TEXT NOT NULL,
        kind TEXT NOT NULL, subject TEXT NOT NULL,
        started_at INTEGER NOT NULL, pid INTEGER NOT NULL,
        pid_started TEXT NOT NULL, step TEXT NOT NULL,
        step_at INTEGER NOT NULL, ended_at INTEGER, end_reason TEXT
    );
    CREATE INDEX at_work_open ON at_work (ended_at, started_at, id);
    ",
];

const READING_SINCE: i64 = 14;
/// The version of the database that knows what GitHub's checks said.
const CI_SINCE: i64 = 16;
/// The version of the database that brought the column `on_since` of `worker_limits`.
pub(crate) const ON_SINCE_SINCE: i64 = 18;
/// The version of the database that knows which commit the code review read.
const CODE_REVIEW_SINCE: i64 = 12;
/// The version of the database that brought the table `broken_bases`.
const BROKEN_BASES_SINCE: i64 = 13;
/// The version of the database that brought the table `done_issues`.
const DONE_ISSUES_SINCE: i64 = 10;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Proposed,
    #[default]
    Queued,
    Running,
    Checking,
    Review,
    Merged,
    Rejected,
    NeedsYou,
    Cancelled,
}
use State::*;

const NAMES: [(State, &str); 9] = [
    (Proposed, "proposed"),
    (Queued, "queued"),
    (Running, "running"),
    (Checking, "checking"),
    (Review, "review"),
    (Merged, "merged"),
    (Rejected, "rejected"),
    (NeedsYou, "needs_you"),
    (Cancelled, "cancelled"),
];

impl State {
    pub fn name(self) -> &'static str {
        NAMES
            .iter()
            .find(|(s, _)| *s == self)
            .expect("all are listed")
            .1
    }

    fn parse(name: &str) -> Result<Self, String> {
        let found = NAMES.iter().find(|(_, n)| *n == name);
        found
            .map(|(s, _)| *s)
            .ok_or_else(|| format!("the database holds an unknown state: {name}"))
    }

    fn can_become(self, to: State, by: By) -> bool {
        let user = by == By::User;
        match (self, to) {
            // Work Conyard proposes, or that waits for an answer, starts only by the user.
            (Proposed | NeedsYou, Queued) => user,
            // Two exceptions belong to repairs: `start_repair` takes a task from `review` back to
            // `queued` with a stored proof, and `change` takes a failed repair back to `review`.
            (Review, Merged | Rejected) => user,
            (Merged | Rejected | Cancelled, _) => false,
            (_, Cancelled) => user,
            (Queued, Running) | (Running, Checking) | (Checking, Running | Review) => !user,
            (Running | Checking, Queued) => !user,
            (Running | Checking, NeedsYou) => !user,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    User,
    Conyard,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub id: i64,
    pub project: String,
    pub contract: Contract,
    pub worker: Option<String>,
    pub state: State,
    pub reason: Option<String>,
    pub not_before: Option<i64>,
    pub priority: i64,
    pub labels: Vec<String>,
}

pub struct New<'a> {
    pub project: &'a Path,
    pub source: &'a str,
    pub source_key: &'a str,
    pub contract: &'a Contract,
    pub worker: Option<&'a str>,
    pub priority: i64,
}

/// Why a claimed task cannot start: ask the user, or leave it for later until a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    Ask(String),
    Later(String, i64),
    /// Its worker may not start, because of what the user decided. Looked at again after this
    /// time, as often as needed: it counts as no failed try and is told once in the history.
    Limited(String, i64),
}

impl From<String> for Blocked {
    fn from(why: String) -> Self {
        Blocked::Ask(why)
    }
}

/// Why an attempt stopped holding its claim: the queue no longer owns it, or the
/// database could not be asked or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenewError {
    /// Cancelled, taken over, or ended.
    Lost(String),
    /// The database could not be reached; trying again is allowed while the lease lasts.
    Unavailable(String),
}

impl From<RenewError> for String {
    fn from(err: RenewError) -> Self {
        match err {
            RenewError::Lost(why) | RenewError::Unavailable(why) => why,
        }
    }
}

/// The right to work on one attempt. Every write needs its token and a live lease.
#[derive(Debug, Clone)]
pub struct Claim {
    pub task: Task,
    pub attempt: i64,
    pub n: i64,
    token: String,
}

/// Who runs an attempt, so a restart can tell a dead owner from a busy one.
#[derive(Debug, Clone)]
pub struct Owner {
    pub pid: u32,
    pub started: String,
}

pub struct Ending<'a> {
    pub state: State,
    pub reason: Option<&'a str>,
    pub session: Option<&'a str>,
    pub patch: Option<&'a str>,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

pub struct Unfinished {
    pub task: i64,
    pub attempt: i64,
    pub n: i64,
    pub base_sha: String,
    pub owner: Owner,
    pub lease_until: i64,
    pub lease_over: bool,
    /// Already marked as interrupted, but its task was not put back yet.
    pub marked: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Publication {
    pub branch: String,
    pub commit: String,
    pub url: Option<String>,
}

/// What a person said on the pull request, as GitHub reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Review {
    Approved,
    Changes,
    Commented,
}

impl Review {
    pub fn name(self) -> &'static str {
        match self {
            Review::Approved => "approved",
            Review::Changes => "changes",
            Review::Commented => "commented",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "approved" => Some(Review::Approved),
            "changes" => Some(Review::Changes),
            "commented" => Some(Review::Commented),
            _ => None,
        }
    }
}

/// One person's review of a pull request: who, and what they said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviewer {
    pub login: String,
    pub said: String,
}

/// What the code review has done for the current pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeReview {
    Waiting,
    Read(Option<u32>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub by: String,
    pub since: i64,
    pub pid: u32,
    pub started: String,
}

/// Read-only task fields for the board.
#[derive(Debug, Clone)]
pub struct Summary {
    pub id: i64,
    pub goal: String,
    pub done_when: String,
    pub project: String,
    pub worker: Option<String>,
    pub state: State,
    pub reason: Option<String>,
    /// Unix second until which a queued task waits after being postponed.
    pub not_before: Option<i64>,
    pub priority: i64,
    /// Time of the newest event, or when the task was added.
    pub changed_at: i64,
    /// What GitHub reports about the pull request, and who said it.
    pub review: Option<Review>,
    pub reviewers: Vec<Reviewer>,
    pub labels: Vec<String>,
    /// Whether the code review has read the commit of the current pull request.
    pub code_review: Option<CodeReview>,
    /// Who is reading the commit of the current pull request.
    pub reading: Option<Reading>,
    /// What GitHub's checks said about the commit of the current pull request.
    pub ci: Option<CiSeen>,
}

/// One recorded attempt, read only (for the task panel).
#[derive(Debug, Clone)]
pub struct AttemptRow {
    pub id: i64,
    pub n: i64,
    pub worker: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub stop_reason: Option<String>,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

/// One attempt whose time touches a span of time, for the usage meter.
#[derive(Debug, Clone)]
pub struct SpanAttempt {
    pub task: i64,
    pub n: i64,
    pub worker: String,
}

/// The attempt that currently holds a running or checking task.
#[derive(Debug, Clone)]
pub struct Active {
    pub n: i64,
    pub worker: String,
    pub started_at: i64,
}

/// One event of a task: when, in which attempt, its kind and its details.
pub type Happening = (i64, Option<i64>, String, String);

/// A commit of a project's main branch whose checks fail on untouched code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broken {
    pub project: String,
    pub commit: String,
    pub why: String,
    pub at: i64,
}

pub struct Queue {
    pub(crate) db: Connection,
    /// Results of one project that may wait for review, from the settings.
    most_waiting: usize,
}

fn most_waiting(conyard_home: &Path) -> usize {
    Settings::look(conyard_home).work.results_waiting()
}

fn text(e: rusqlite::Error) -> String {
    format!("the task database failed: {e}")
}

fn labels(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

pub(crate) fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs() as i64
}

impl Queue {
    pub fn open(conyard_home: &Path) -> Result<Self, String> {
        let io = |e: std::io::Error| format!("cannot open the task database: {e}");
        // A new folder is only for the user; the rights of one that exists stay as they are.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(conyard_home)
            .map_err(io)?;
        let path = conyard_home.join("conyard.db");
        let mut db = Connection::open(&path).map_err(text)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(io)?;
        close_backups(conyard_home);
        db.busy_timeout(Duration::from_secs(10)).map_err(text)?;
        db.pragma_update(None, "journal_mode", "WAL")
            .map_err(text)?;
        db.pragma_update(None, "foreign_keys", true).map_err(text)?;
        migrate(&mut db, &MIGRATIONS, conyard_home)?;
        Ok(Queue {
            db,
            most_waiting: most_waiting(conyard_home),
        })
    }

    /// Opens an existing database without creating, writing or migrating it.
    pub fn open_read_only(conyard_home: &Path) -> Result<Self, String> {
        let path = conyard_home.join("conyard.db");
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("cannot read the task database: {e}"))?;
        Ok(Queue {
            db,
            most_waiting: most_waiting(conyard_home),
        })
    }

    /// How many results of one project may wait for review before its other tasks hold.
    pub fn most_waiting(&self) -> usize {
        self.most_waiting
    }

    /// Whether the database was made by a newer Conyard than this one.
    pub fn from_newer(&self) -> Result<bool, String> {
        let version: i64 = self
            .db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(text)?;
        Ok(version > MIGRATIONS.len() as i64)
    }

    /// Project path and source key of every merged github task or recorded done issue.
    pub fn merged_issues(&self) -> Result<Vec<(String, String)>, String> {
        merged_issues(&self.db)
    }

    /// Remembers that this commit of the project's main branch fails the checks untouched.
    /// Each commit has its own row, because workers may check different ones at a time.
    pub fn set_broken(&self, project: &str, commit: &str, why: &str) -> Result<(), String> {
        let at = now();
        let why: String = why.chars().take(600).collect();
        self.db
            .execute(
                "INSERT OR IGNORE INTO projects (path) VALUES (?1)",
                [project],
            )
            .map_err(text)?;
        self.db
            .execute(
                "INSERT INTO broken_bases (project_id, commit_sha, why, at)
                 SELECT id, ?2, ?3, ?4 FROM projects WHERE path = ?1
                 ON CONFLICT(project_id, commit_sha) DO UPDATE SET
                     why = excluded.why,
                     at = excluded.at",
                params![project, commit, why, at],
            )
            .map_err(text)?;
        Ok(())
    }

    /// This commit passed in a check that began at `since`. Its own row goes, and so do those
    /// from before the check. A row that somebody wrote meanwhile for another commit stays.
    pub fn clear_broken(&self, project: &str, commit: &str, since: i64) -> Result<(), String> {
        self.db
            .execute(
                "DELETE FROM broken_bases WHERE (commit_sha = ?2 OR at < ?3)
                 AND project_id IN (SELECT id FROM projects WHERE path = ?1)",
                params![project, commit, since],
            )
            .map_err(text)?;
        Ok(())
    }

    /// Whether this commit of the project failed the checks untouched.
    pub fn broken(&self, project: &str, commit: &str) -> Result<Option<Broken>, String> {
        let all = broken_bases(&self.db)?;
        Ok(all
            .into_iter()
            .find(|b| b.project == project && b.commit == commit))
    }

    /// The newest broken commit of each project, by path.
    pub fn all_broken(&self) -> Result<Vec<Broken>, String> {
        let mut all = broken_bases(&self.db)?;
        all.dedup_by(|later, first| later.project == first.project);
        Ok(all)
    }

    /// Records that an issue was done outside a merged pull request. Twice is no error.
    pub fn record_done_issue(&mut self, project: &str, number: i64) -> Result<(), String> {
        let tx = self.write()?;
        let id: Option<i64> = tx
            .query_row("SELECT id FROM projects WHERE path = ?1", [project], |r| {
                r.get(0)
            })
            .optional()
            .map_err(text)?;
        let id = id.ok_or_else(|| format!("there is no project {project}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO done_issues (project_id, number) VALUES (?1, ?2)",
            params![id, number],
        )
        .map_err(text)?;
        tx.commit().map_err(text)
    }

    /// Project path and number of each issue still awaited by a queued task.
    pub fn awaited_issues(&self) -> Result<Vec<(String, i64)>, String> {
        let waiting = select(
            &self.db,
            "WHERE t.state = 'queued' ORDER BY t.priority, t.id",
            [],
        )?;
        let merged = merged_issues(&self.db)?;
        let mut out: Vec<(String, i64)> = waiting
            .iter()
            .flat_map(|t| {
                t.contract
                    .after
                    .iter()
                    .map(move |&n| (t.project.clone(), n))
            })
            .filter(|(p, n)| !merged.iter().any(|(mp, k)| mp == p && k == &n.to_string()))
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Every task with its goal and the time it last changed.
    pub fn summaries(&self) -> Result<Vec<Summary>, String> {
        // The board only reads, and right after an update nobody may have changed the
        // database yet. Then it shows all cards, without what the code review said.
        let code_review = if version(&self.db)? >= CODE_REVIEW_SINCE {
            "COALESCE(publications.newest_commit, publications.commit_sha),
             publications.reviewed_commit, publications.review_findings"
        } else {
            "publications.commit_sha, NULL, NULL"
        };
        let reading = if version(&self.db)? >= READING_SINCE {
            "publications.reading_commit, publications.reading_by,
             publications.reading_since, publications.reading_pid, publications.reading_started"
        } else {
            "NULL, NULL, NULL, NULL, NULL"
        };
        let (ci_columns, with_checks) = if version(&self.db)? >= CI_SINCE {
            (
                "publications.ci_commit, publications.ci, publications.ci_at",
                self.projects_with_checks()?,
            )
        } else {
            ("NULL, NULL, NULL", HashSet::new())
        };
        let mut q = self
            .db
            .prepare(&format!(
                "SELECT t.id, t.contract_json, p.path, t.worker, t.state, t.reason, t.priority,
                        COALESCE((SELECT MAX(e.at) FROM events e WHERE e.task_id = t.id), t.created_at),
                        publications.review, publications.reviewers, t.labels, t.not_before,
                        publications.pr_url,
                        {code_review},
                        {reading},
                        {ci_columns}
                 FROM tasks t JOIN projects p ON p.id = t.project_id
                 LEFT JOIN publications ON publications.task_id = t.id
                 ORDER BY t.priority, t.id",
            ))
            .map_err(text)?;
        let mut rows = q.query([]).map_err(text)?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().map_err(text)? {
            let contract: String = r.get(1).map_err(text)?;
            let parsed = serde_json::from_str::<serde_json::Value>(&contract).unwrap_or_default();
            let field = |name: &str| parsed[name].as_str().map(String::from).unwrap_or_default();
            let state: String = r.get(4).map_err(text)?;
            let review: Option<String> = r.get(8).map_err(text)?;
            let reviewers: Option<String> = r.get(9).map_err(text)?;
            let raw_labels: String = r.get(10).map_err(text)?;
            let pr_url: Option<String> = r.get(12).map_err(text)?;
            let project: String = r.get(2).map_err(text)?;
            let commit: Option<String> = r.get(13).map_err(text)?;
            let reviewed_commit: Option<String> = r.get(14).map_err(text)?;
            let findings: Option<i64> = r.get(15).map_err(text)?;
            let code_review = pr_url.as_ref().map(|_| match (&reviewed_commit, &commit) {
                (Some(reviewed), Some(commit)) if reviewed == commit => {
                    CodeReview::Read(findings.and_then(|n| u32::try_from(n).ok()))
                }
                _ => CodeReview::Waiting,
            });
            let reading = match (
                pr_url.as_ref(),
                r.get::<_, Option<String>>(16).map_err(text)?,
                &commit,
            ) {
                (Some(_), Some(rc), Some(c)) if &rc == c => Some(Reading {
                    by: r.get(17).map_err(text)?,
                    since: r.get(18).map_err(text)?,
                    pid: r.get(19).map_err(text)?,
                    started: r.get(20).map_err(text)?,
                }),
                _ => None,
            };
            let kept_ci = (
                r.get(21).map_err(text)?,
                r.get(22).map_err(text)?,
                r.get(23).map_err(text)?,
            );
            let has_checks = with_checks.contains(&project);
            let ci = pr_url
                .as_ref()
                .map(|_| CiSeen::of(kept_ci, commit.as_deref(), has_checks));
            out.push(Summary {
                id: r.get(0).map_err(text)?,
                goal: field("goal"),
                done_when: field("done_when"),
                project,
                worker: r.get(3).map_err(text)?,
                state: State::parse(&state)?,
                reason: r.get(5).map_err(text)?,
                not_before: r.get(11).map_err(text)?,
                priority: r.get(6).map_err(text)?,
                changed_at: r.get(7).map_err(text)?,
                // A broken review row leaves the board partial, never in error.
                review: review.as_deref().and_then(Review::parse),
                reviewers: reviewers
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Vec<Reviewer>>(s).ok())
                    .unwrap_or_default(),
                labels: labels(&raw_labels),
                code_review,
                reading,
                ci,
            });
        }
        Ok(out)
    }

    /// The attempt that currently holds `task`, if any.
    pub fn active(&self, task: i64) -> Result<Option<Active>, String> {
        self.db
            .query_row(
                "SELECT n, worker, started_at FROM attempts
                 WHERE task_id = ?1 AND state = 'running' ORDER BY n DESC LIMIT 1",
                [task],
                |r| {
                    Ok(Active {
                        n: r.get(0)?,
                        worker: r.get(1)?,
                        started_at: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(text)
    }

    /// Adds a task, or returns the existing one with the same source. True when new.
    /// A known task that was cancelled, or that was rejected on github, comes back
    /// without its earlier repairs or publication: the same transaction stores the new
    /// contract, worker and priority, sets the state to queued, clears the reason,
    /// deletes its old publication and repairs, and records an event, and returns
    /// the same id with true. The `repair` events stay, so the history still shows
    /// the earlier repairs. A cancelled or rejected github issue records `updated`
    /// before `added` when its contract changed, and only `added` when it did not. A github issue that is queued or
    /// proposed and has no attempt yet, or that is in needs_you even when it has
    /// attempts, takes the new contract, worker and priority when one of them
    /// differs and records an `updated` event, staying in its state; a worker that
    /// is not named keeps the old one. When nothing differs, no event is written.
    /// Everything else stays untouched and returns false.
    pub fn add(&mut self, new: &New) -> Result<(i64, bool), String> {
        let contract = serde_json::to_string(new.contract).map_err(|e| e.to_string())?;
        let tx = self.write()?;
        let path = new.project.display().to_string();
        tx.execute("INSERT OR IGNORE INTO projects (path) VALUES (?1)", [&path])
            .map_err(text)?;
        let project: i64 = tx
            .query_row("SELECT id FROM projects WHERE path = ?1", [&path], |r| {
                r.get(0)
            })
            .map_err(text)?;
        let known: Option<i64> = tx
            .query_row(
                "SELECT id FROM tasks WHERE project_id = ?1 AND source = ?2 AND source_key = ?3",
                params![project, new.source, new.source_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(text)?;
        if let Some(id) = known {
            let (old_contract, old_worker, old_priority, old_state): (
                String,
                Option<String>,
                i64,
                String,
            ) = tx
                .query_row(
                    "SELECT contract_json, worker, priority, state FROM tasks WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .map_err(text)?;
            let old_state = State::parse(&old_state)?;
            if old_state == Cancelled || (old_state == Rejected && new.source == "github") {
                // A cancelled task or a rejected github issue is added again with the contract given now.
                tx.execute(
                    "UPDATE tasks SET contract_json = ?1, worker = ?2, priority = ?3,
                     state = ?4, reason = NULL WHERE id = ?5",
                    params![contract, new.worker, new.priority, Queued.name(), id],
                )
                .map_err(text)?;
                // The old branch and pull request belong to the previous attempt.
                tx.execute("DELETE FROM publications WHERE task_id = ?1", [id])
                    .map_err(text)?;
                // A task added again starts without its earlier repairs, but keeps its events.
                repairs::forget(&tx, id)?;
                if new.source == "github" && contract != old_contract {
                    event(&tx, id, None, "updated", new.source)?;
                }
                event(&tx, id, None, "added", new.source)?;
                tx.commit().map_err(text)?;
                return Ok((id, true));
            }
            // An issue keeps its number when edited, so adding it again before it
            // starts takes the contract, worker and priority given now. Other
            // sources name the task by its contract or by a unique key.
            let update = new.source == "github"
                && match old_state {
                    Queued | Proposed => {
                        let has_attempt: bool = tx
                            .query_row(
                                "SELECT EXISTS (SELECT 1 FROM attempts WHERE task_id = ?1)",
                                [id],
                                |r| r.get(0),
                            )
                            .map_err(text)?;
                        !has_attempt
                    }
                    NeedsYou => true,
                    _ => false,
                };
            if update {
                let old_worker = old_worker.as_deref();
                let worker = new.worker.or(old_worker);
                if contract != old_contract || worker != old_worker || new.priority != old_priority
                {
                    tx.execute(
                        "UPDATE tasks SET contract_json = ?1, worker = ?2, priority = ?3
                         WHERE id = ?4",
                        params![contract, worker, new.priority, id],
                    )
                    .map_err(text)?;
                    event(&tx, id, None, "updated", new.source)?;
                    tx.commit().map_err(text)?;
                }
            }
            return Ok((id, false));
        }
        tx.execute(
            "INSERT INTO tasks (project_id, source, source_key, contract_json, worker, state,
                 priority, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                project,
                new.source,
                new.source_key,
                contract,
                new.worker,
                Queued.name(),
                new.priority,
                now()
            ],
        )
        .map_err(text)?;
        let id = tx.last_insert_rowid();
        event(&tx, id, None, "added", new.source)?;
        tx.commit().map_err(text)?;
        Ok((id, true))
    }

    pub fn task(&self, id: i64) -> Result<Task, String> {
        let mut found = self.select("WHERE t.id = ?1", [id])?;
        found.pop().ok_or_else(|| format!("there is no task {id}"))
    }

    /// Open tasks first, in the order they will run.
    pub fn tasks(&self) -> Result<Vec<Task>, String> {
        self.select(
            "ORDER BY t.state IN ('merged', 'rejected', 'cancelled'), t.priority, t.id",
            [],
        )
    }

    fn select(&self, rest: &str, with: impl rusqlite::Params) -> Result<Vec<Task>, String> {
        select(&self.db, rest, with)
    }

    /// Remembers that a key exists. The key itself belongs in the key store.
    pub fn remember_key(&self, name: &str, provider: &str, last4: &str) -> Result<Known, String> {
        keys::add(&self.db, name, provider, last4)
    }

    /// The key that Conyard keeps for this provider, without the key itself.
    pub fn provider_key(&self, provider: &str) -> Result<Option<Known>, String> {
        keys::of_provider(&self.db, provider)
    }

    /// Remembers the last limits a provider reported; an all-empty report changes nothing.
    pub fn remember_left(
        &self,
        provider: &str,
        left: &usage::Left,
        now: i64,
    ) -> Result<(), String> {
        if left.requests.is_none()
            && left.requests_limit.is_none()
            && left.tokens.is_none()
            && left.tokens_limit.is_none()
            && left.resets_at.is_none()
        {
            return Ok(());
        }
        let num = |v: Option<u64>| v.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        self.db
            .execute(
                "INSERT INTO provider_left
                 (provider, requests, requests_limit, tokens, tokens_limit, resets_at, seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(provider) DO UPDATE SET
                     requests = excluded.requests,
                     requests_limit = excluded.requests_limit,
                     tokens = excluded.tokens,
                     tokens_limit = excluded.tokens_limit,
                     resets_at = excluded.resets_at,
                     seen_at = excluded.seen_at",
                params![
                    provider,
                    num(left.requests),
                    num(left.requests_limit),
                    num(left.tokens),
                    num(left.tokens_limit),
                    left.resets_at,
                    now
                ],
            )
            .map_err(text)?;
        Ok(())
    }

    /// The last report of each provider, sorted by provider.
    pub fn known_left(&self) -> Result<Vec<(String, usage::Left, i64)>, String> {
        let mut q = self
            .db
            .prepare(
                "SELECT provider, requests, requests_limit, tokens, tokens_limit, resets_at, seen_at
                 FROM provider_left ORDER BY provider",
            )
            .map_err(text)?;
        let rows = q
            .query_map([], |r| {
                let num = |i: usize| r.get::<_, Option<i64>>(i).map(|v| v.map(|n| n as u64));
                Ok((
                    r.get(0)?,
                    usage::Left {
                        requests: num(1)?,
                        requests_limit: num(2)?,
                        tokens: num(3)?,
                        tokens_limit: num(4)?,
                        resets_at: r.get(5)?,
                    },
                    r.get(6)?,
                ))
            })
            .map_err(text)?;
        rows.collect::<Result<_, _>>().map_err(text)
    }

    /// What happened to a task: time, kind and details.
    pub fn events(&self, id: i64) -> Result<Vec<(i64, String, String)>, String> {
        let mut q = self
            .db
            .prepare("SELECT at, kind, data FROM events WHERE task_id = ?1 ORDER BY id")
            .map_err(text)?;
        let rows = q
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(text)?;
        rows.collect::<Result<_, _>>().map_err(text)
    }

    /// Events with the attempt number they belong to, in recorded order.
    pub fn timeline(&self, id: i64) -> Result<Vec<Happening>, String> {
        let mut q = self
            .db
            .prepare(
                "SELECT e.at, a.n, e.kind, e.data FROM events e
                 LEFT JOIN attempts a ON a.id = e.attempt_id
                 WHERE e.task_id = ?1 ORDER BY e.id",
            )
            .map_err(text)?;
        let rows = q
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(text)?;
        rows.collect::<Result<_, _>>().map_err(text)
    }

    /// Every attempt of a task, oldest first.
    pub fn attempts(&self, id: i64) -> Result<Vec<AttemptRow>, String> {
        let mut q = self
            .db
            .prepare(
                "SELECT id, n, worker, started_at, ended_at, stop_reason, tokens_in, tokens_out
                 FROM attempts WHERE task_id = ?1 ORDER BY n",
            )
            .map_err(text)?;
        let rows = q
            .query_map([id], |r| {
                Ok(AttemptRow {
                    id: r.get(0)?,
                    n: r.get(1)?,
                    worker: r.get(2)?,
                    started_at: r.get(3)?,
                    ended_at: r.get(4)?,
                    stop_reason: r.get(5)?,
                    tokens_in: r.get::<_, i64>(6)? as u64,
                    tokens_out: r.get::<_, i64>(7)? as u64,
                })
            })
            .map_err(text)?;
        rows.collect::<Result<_, _>>().map_err(text)
    }

    /// Every attempt whose time touches `from <= time < to`, running ones too.
    /// An attempt touches the span when it started before `to` and had not ended
    /// before `from`. Oldest task first, then by attempt number.
    pub fn attempts_touching(&self, from: i64, to: i64) -> Result<Vec<SpanAttempt>, String> {
        let mut q = self
            .db
            .prepare(
                "SELECT task_id, n, worker FROM attempts
                 WHERE started_at < ?1 AND (ended_at IS NULL OR ended_at >= ?2)
                 ORDER BY task_id, n",
            )
            .map_err(text)?;
        let rows = q
            .query_map(params![to, from], |r| {
                Ok(SpanAttempt {
                    task: r.get(0)?,
                    n: r.get(1)?,
                    worker: r.get(2)?,
                })
            })
            .map_err(text)?;
        rows.collect::<Result<_, _>>().map_err(text)
    }

    /// The patch of the newest attempt that has one.
    pub fn patch(&self, id: i64) -> Result<Option<String>, String> {
        self.db
            .query_row(
                "SELECT patch_path FROM attempts WHERE task_id = ?1 AND patch_path IS NOT NULL
                 ORDER BY n DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(text)
    }

    /// A decision of the user: approve, retry, cancel, accept or reject.
    pub fn decide(&mut self, id: i64, to: State, why: Option<&str>) -> Result<(), String> {
        let tx = self.write()?;
        change(&tx, id, None, to, By::User, why)?;
        tx.commit().map_err(text)
    }

    /// Takes the next task that may run now, or the given one.
    pub fn claim(
        &mut self,
        only: Option<i64>,
        owner: &Owner,
        base_of: impl Fn(&Task) -> Result<(String, String), Blocked>,
    ) -> Result<Option<Claim>, String> {
        self.claim_only(only, None, owner, base_of)
    }

    /// Takes the next task that this worker may run now, or the given one.
    /// `worker` is the name and model of the one worker named by `conyard work --only`.
    /// A queued task that names another worker is left where it is and blocks nothing:
    /// the tasks behind it are the next to be considered. A task without a named
    /// worker runs with it. `None` lets every task run, as before.
    pub fn claim_only(
        &mut self,
        only: Option<i64>,
        worker: Option<(&str, &str)>,
        owner: &Owner,
        base_of: impl Fn(&Task) -> Result<(String, String), Blocked>,
    ) -> Result<Option<Claim>, String> {
        for _ in 0..CLAIM_TRIES {
            if let Some(claim) = self.claim_once(only, worker, owner, &base_of)? {
                return Ok(claim);
            }
        }
        // The queue changed on every look. Give up for now: the next look tries again.
        Ok(None)
    }

    /// One look: read the next task, ask its worker with no lock held, then choose again
    /// under the write lock. Only the same task, with the same contract and worker, is
    /// started or recorded. The result is `None` when the queue changed meanwhile (nothing
    /// was recorded), `Some(None)` when nothing starts now, and `Some(Some(claim))` when a
    /// task starts.
    fn claim_once(
        &mut self,
        only: Option<i64>,
        worker: Option<(&str, &str)>,
        owner: &Owner,
        base_of: impl Fn(&Task) -> Result<(String, String), Blocked>,
    ) -> Result<Option<Option<Claim>>, String> {
        let seen = {
            let look = self.db.transaction().map_err(text)?;
            next_task(&look, only, worker, self.most_waiting, now())?
        };
        let Some(seen) = seen else {
            return Ok(Some(None));
        };
        let found = base_of(&seen);
        let most = self.most_waiting;
        let tx = self.write()?;
        let chosen = next_task(&tx, only, worker, most, now())?;
        let Some(task) = chosen.filter(|t| same_task(t, &seen)) else {
            return Ok(None);
        };
        let (worker, base) = match found {
            Ok(found) => found,
            Err(Blocked::Ask(why)) => {
                // It cannot start, so it must not block the tasks behind it.
                change(&tx, task.id, None, Running, By::Conyard, None)?;
                change(&tx, task.id, None, NeedsYou, By::Conyard, Some(&why))?;
                tx.commit().map_err(text)?;
                return Err(format!("task {} needs you: {why}", task.id));
            }
            Err(Blocked::Later(why, until)) => {
                tx.execute(
                    "UPDATE tasks SET reason = ?1, not_before = ?2 WHERE id = ?3",
                    params![why, until, task.id],
                )
                .map_err(text)?;
                event(&tx, task.id, None, "postponed", &why)?;
                tx.commit().map_err(text)?;
                return Ok(Some(None));
            }
            Err(Blocked::Limited(why, until)) => {
                tx.execute(
                    "UPDATE tasks SET reason = ?1, not_before = ?2 WHERE id = ?3",
                    params![why, until, task.id],
                )
                .map_err(text)?;
                if task.reason.as_ref() != Some(&why) {
                    event(&tx, task.id, None, "limited", &why)?;
                }
                tx.commit().map_err(text)?;
                return Ok(Some(None));
            }
        };
        let n: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(n), 0) + 1 FROM attempts WHERE task_id = ?1",
                [task.id],
                |r| r.get(0),
            )
            .map_err(text)?;
        let token: String = tx
            .query_row("SELECT hex(randomblob(16))", [], |r| r.get(0))
            .map_err(text)?;
        tx.execute(
            "INSERT INTO attempts (task_id, n, worker, base_sha, state, lease_token, lease_until,
                 owner_pid, owner_started, started_at)
             VALUES (?1, ?2, ?3, ?4, 'running', ?5, ?6, ?7, ?8, ?9)",
            params![
                task.id,
                n,
                worker,
                base,
                token,
                now() + LEASE_S,
                owner.pid,
                owner.started,
                now()
            ],
        )
        .map_err(text)?;
        let attempt = tx.last_insert_rowid();
        change(&tx, task.id, Some(attempt), Running, By::Conyard, None)?;
        tx.commit().map_err(text)?;
        Ok(Some(Some(Claim {
            task,
            attempt,
            n,
            token,
        })))
    }

    /// Keeps the attempt alive and returns the time its lease now lasts until.
    /// `Lost` means the claim is gone and the attempt must stop at once; `Unavailable`
    /// means the database could not be asked or written and may be tried again.
    /// A lease that ran out while the Mac slept is renewed if nobody took the task.
    pub fn renew(&mut self, claim: &Claim) -> Result<i64, RenewError> {
        let tx = self.write().map_err(RenewError::Unavailable)?;
        if !owns(&tx, claim, 0).map_err(RenewError::Unavailable)? {
            return Err(RenewError::Lost(lost(claim)));
        }
        let until = now() + LEASE_S;
        tx.execute(
            "UPDATE attempts SET lease_until = ?1 WHERE id = ?2",
            params![until, claim.attempt],
        )
        .map_err(|e| RenewError::Unavailable(text(e)))?;
        tx.commit().map_err(|e| RenewError::Unavailable(text(e)))?;
        Ok(until)
    }

    /// Moves a claimed task between running and checking.
    pub fn step(&mut self, claim: &Claim, to: State) -> Result<(), String> {
        let tx = self.write()?;
        owned(&tx, claim, now())?;
        change(
            &tx,
            claim.task.id,
            Some(claim.attempt),
            to,
            By::Conyard,
            None,
        )?;
        tx.commit().map_err(text)
    }

    /// Ends an attempt. A late result is dropped with an error and changes nothing.
    pub fn finish(&mut self, claim: &Claim, end: &Ending) -> Result<(), String> {
        let tx = self.write()?;
        owned(&tx, claim, now())?;
        let keeps = end.state == Review || !repairs::has_repair(&tx, claim.task.id)?;
        let patch = end.patch.filter(|_| keeps);
        tx.execute(
            "UPDATE attempts SET state = ?1, stop_reason = ?2, session_id = ?3, patch_path = ?4,
                 tokens_in = ?5, tokens_out = ?6, ended_at = ?7 WHERE id = ?8",
            params![
                if end.state == Queued {
                    "interrupted"
                } else {
                    "ended"
                },
                end.reason,
                end.session,
                patch,
                end.tokens_in as i64,
                end.tokens_out as i64,
                now(),
                claim.attempt
            ],
        )
        .map_err(text)?;
        let (id, attempt) = (claim.task.id, Some(claim.attempt));
        if end.state == Queued {
            requeue(&tx, id, claim.attempt)?;
        } else {
            change(&tx, id, attempt, end.state, By::Conyard, end.reason)?;
        }
        tx.commit().map_err(text)
    }

    /// Puts a claimed task back in the queue with a reason, not to start before `until`.
    /// Ends its attempt and records a `postponed` event when `counts`, or `limited` otherwise.
    /// A late claim is refused.
    /// Keeps the token numbers and session like `finish`; unknown stays unknown.
    #[allow(clippy::too_many_arguments)]
    pub fn postpone(
        &mut self,
        claim: &Claim,
        why: &str,
        until: i64,
        tokens_in: Option<u64>,
        tokens_out: Option<u64>,
        session: Option<&str>,
        counts: bool,
    ) -> Result<(), String> {
        let tx = self.write()?;
        owned(&tx, claim, now())?;
        tx.execute(
            "UPDATE attempts SET state = 'ended', stop_reason = ?1, ended_at = ?2,
                 session_id = ?3, tokens_in = COALESCE(?4, tokens_in),
                 tokens_out = COALESCE(?5, tokens_out) WHERE id = ?6",
            params![
                why,
                now(),
                session,
                tokens_in.map(|n| n as i64),
                tokens_out.map(|n| n as i64),
                claim.attempt
            ],
        )
        .map_err(text)?;
        change(
            &tx,
            claim.task.id,
            Some(claim.attempt),
            Queued,
            By::Conyard,
            Some(why),
        )?;
        tx.execute(
            "UPDATE tasks SET not_before = ?1 WHERE id = ?2",
            params![until, claim.task.id],
        )
        .map_err(text)?;
        event(
            &tx,
            claim.task.id,
            Some(claim.attempt),
            if counts { "postponed" } else { "limited" },
            why,
        )?;
        tx.commit().map_err(text)
    }

    /// Lets the waiting tasks of `worker`, and those that name no worker, try at once.
    /// Clears their reason and waiting time and writes a `woken` event for each, in one
    /// transaction. Other workers, tasks without a waiting time and other states are left alone.
    pub fn wake(&mut self, worker: &str) -> Result<usize, String> {
        let tx = self.write()?;
        let mut q = tx
            .prepare(
                "SELECT id FROM tasks WHERE state = 'queued' AND not_before IS NOT NULL
                 AND (worker = ?1 OR worker IS NULL)",
            )
            .map_err(text)?;
        let ids: Vec<i64> = q
            .query_map([worker], |r| r.get(0))
            .map_err(text)?
            .collect::<Result<_, _>>()
            .map_err(text)?;
        drop(q);
        let why = format!("{worker} was switched on");
        for id in &ids {
            tx.execute(
                "UPDATE tasks SET reason = NULL, not_before = NULL WHERE id = ?1",
                [id],
            )
            .map_err(text)?;
            event(&tx, *id, None, "woken", &why)?;
        }
        tx.commit().map_err(text)?;
        Ok(ids.len())
    }

    /// Writes something worth knowing about a running attempt into the history. It changes no
    /// state, and only the owner of the attempt may do it.
    pub fn note(&mut self, claim: &Claim, kind: &str, data: &str) -> Result<(), String> {
        let tx = self.write()?;
        owned(&tx, claim, now())?;
        event(&tx, claim.task.id, Some(claim.attempt), kind, data)?;
        tx.commit().map_err(text)
    }

    /// Writes why a task was added even though its preparation had problems. The reason is
    /// cut to 500 characters and has no control characters. It changes no state.
    pub fn added_anyway(&mut self, id: i64, reason: &str) -> Result<(), String> {
        // A line break or a tab becomes one space, so that no words run together.
        let parts: Vec<&str> = reason
            .split(char::is_control)
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        let plain: String = parts.join(" ").chars().take(ANYWAY_MAX).collect();
        let tx = self.write()?;
        let known: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ?1)",
                [id],
                |r| r.get(0),
            )
            .map_err(text)?;
        if !known {
            return Err(format!("there is no task {id}"));
        }
        event(&tx, id, None, "anyway", &plain)?;
        tx.commit().map_err(text)
    }

    /// Whether this task needed a person before for exactly this reason.
    pub fn was_asked(&self, id: i64, why: &str) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM events
                 WHERE task_id = ?1 AND kind = 'needs_you' AND data = ?2)",
                params![id, why],
                |r| r.get(0),
            )
            .map_err(text)
    }

    /// How often a task was postponed since it was last added, retried or proven.
    pub fn postponements(&self, id: i64) -> Result<i64, String> {
        self.db
            .query_row(
                "SELECT COUNT(*) FROM events
                 WHERE task_id = ?1 AND kind = 'postponed'
                   AND id > COALESCE((SELECT MAX(id) FROM events WHERE task_id = ?1
                     AND (kind IN ('added', 'retried', 'proven', 'review')
                          OR (kind = 'queued' AND attempt_id IS NULL))), 0)",
                [id],
                |r| r.get(0),
            )
            .map_err(text)
    }

    /// Attempts that never ended.
    pub fn unfinished(&self) -> Result<Vec<Unfinished>, String> {
        let mut q = self
            .db
            .prepare(
                "SELECT a.task_id, a.id, a.n, a.base_sha, a.owner_pid, a.owner_started,
                     a.lease_until, a.state = 'interrupted'
                 FROM attempts a JOIN tasks t ON t.id = a.task_id
                 WHERE a.state = 'running'
                    OR (a.state = 'interrupted' AND t.state IN ('running', 'checking')
                        AND a.n = (SELECT MAX(n) FROM attempts WHERE task_id = t.id))",
            )
            .map_err(text)?;
        let rows = q
            .query_map([], |r| {
                Ok(Unfinished {
                    task: r.get(0)?,
                    attempt: r.get(1)?,
                    n: r.get(2)?,
                    base_sha: r.get(3)?,
                    owner: Owner {
                        pid: r.get(4)?,
                        started: r.get(5)?,
                    },
                    lease_until: r.get(6)?,
                    lease_over: r.get::<_, i64>(6)? < now(),
                    marked: r.get(7)?,
                })
            })
            .map_err(text)?;
        rows.collect::<Result<_, _>>().map_err(text)
    }

    /// First marks a dead attempt, so its late result can no longer count.
    /// False when someone else was faster, or when its owner renewed the lease after it
    /// was looked at: then the owner lives, and the attempt stays its own.
    pub fn mark_interrupted(&mut self, attempt: i64, lease_until: i64) -> Result<bool, String> {
        let tx = self.write()?;
        let changed = tx
            .execute(
                "UPDATE attempts SET state = 'interrupted', ended_at = ?1
                 WHERE id = ?2 AND state = 'running' AND lease_until = ?3",
                params![now(), attempt, lease_until],
            )
            .map_err(text)?;
        tx.commit().map_err(text)?;
        Ok(changed == 1)
    }

    /// Then, once its processes are gone, the task may run again.
    pub fn after_interruption(
        &mut self,
        task: i64,
        attempt: i64,
        patch: Option<&str>,
    ) -> Result<(), String> {
        let tx = self.write()?;
        let keeps = !repairs::has_repair(&tx, task)?;
        let patch = patch.filter(|_| keeps);
        tx.execute(
            "UPDATE attempts SET patch_path = ?1 WHERE id = ?2",
            params![patch, attempt],
        )
        .map_err(text)?;
        if matches!(state(&tx, task)?, Running | Checking) {
            requeue(&tx, task, attempt)?;
        }
        tx.commit().map_err(text)
    }

    /// Whether one more pull request of the project of this task may wait for review.
    /// `publish` asks before it commits, and `reserve` asks again in its transaction before
    /// taking the place.
    pub fn has_room(&self, id: i64) -> Result<(), String> {
        has_room(&self.db, id, self.most_waiting)
    }

    /// Reserves a place for one more pull request. The same task gets its own place back,
    /// so a step that was cut off can be repeated.
    pub fn reserve(&mut self, id: i64, branch: &str, commit: &str) -> Result<Publication, String> {
        let most = self.most_waiting;
        let tx = self.write()?;
        if state(&tx, id)? != Review {
            return Err(format!(
                "task {id} is not a proven result waiting for review"
            ));
        }
        if let Some(known) = publication(&tx, id)? {
            return Ok(known);
        }
        has_room(&tx, id, most)?;
        tx.execute(
            "INSERT INTO publications (task_id, branch, commit_sha) VALUES (?1, ?2, ?3)",
            params![id, branch, commit],
        )
        .map_err(text)?;
        event(&tx, id, None, "publishing", branch)?;
        tx.commit().map_err(text)?;
        Ok(Publication {
            branch: branch.into(),
            commit: commit.into(),
            url: None,
        })
    }

    pub fn record_pull_request(&mut self, id: i64, url: &str) -> Result<(), String> {
        let tx = self.write()?;
        tx.execute(
            "UPDATE publications SET pr_url = ?1 WHERE task_id = ?2",
            params![url, id],
        )
        .map_err(text)?;
        event(&tx, id, None, "pull_request", url)?;
        tx.commit().map_err(text)
    }

    /// Records what people said on the pull request. Approval is a fact about GitHub,
    /// never a state change here: only the user decides about merging.
    pub fn record_review(
        &mut self,
        id: i64,
        review: Option<Review>,
        reviewers: &[Reviewer],
    ) -> Result<(), String> {
        let tx = self.write()?;
        let old: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT review, reviewers FROM publications WHERE task_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(text)?;
        let (old_review, old_reviewers) =
            old.ok_or_else(|| format!("task {id} has no publication yet"))?;
        let name = review.map(Review::name);
        let json =
            serde_json::to_string(reviewers).map_err(|e| format!("cannot store reviews: {e}"))?;
        if old_review.as_deref() == name && old_reviewers.as_deref().unwrap_or("[]") == json {
            return Ok(());
        }
        tx.execute(
            "UPDATE publications SET review = ?1, reviewers = ?2 WHERE task_id = ?3",
            params![name, json, id],
        )
        .map_err(text)?;
        event(&tx, id, None, "reviewed", name.unwrap_or(""))?;
        tx.commit().map_err(text)
    }

    /// Records the newest commit of the pull request, as GitHub tells it. The commit that
    /// Conyard published stays as it is, because it names our own pull request.
    pub fn record_newest_commit(&mut self, id: i64, commit: &str) -> Result<(), String> {
        let tx = self.write()?;
        let changed = tx
            .execute(
                "UPDATE publications SET newest_commit = ?1 WHERE task_id = ?2",
                params![commit, id],
            )
            .map_err(text)?;
        if changed == 0 {
            return Err(format!("task {id} has no publication yet"));
        }
        tx.commit().map_err(text)
    }

    /// Records that `reading.by` started reading `commit` of an open pull request, replacing
    /// any older one.
    /// Writes no event and changes no state; the caller must end the reading.
    pub fn start_reading(
        &mut self,
        id: i64,
        commit: &str,
        reading: &Reading,
    ) -> Result<(), String> {
        let tx = self.write()?;
        let changed = tx
            .execute(
                "UPDATE publications SET reading_commit = ?1, reading_by = ?2,
                        reading_since = ?3, reading_pid = ?4, reading_started = ?5
                 WHERE task_id = ?6 AND pr_url IS NOT NULL",
                params![
                    commit,
                    reading.by,
                    reading.since,
                    reading.pid,
                    reading.started,
                    id
                ],
            )
            .map_err(text)?;
        if changed == 0 {
            return Err(format!("task {id} has no pull request yet"));
        }
        tx.commit().map_err(text)
    }

    /// Forgets a reading of this commit. One of another commit stays.
    pub fn end_reading(&mut self, id: i64, commit: &str) -> Result<(), String> {
        let tx = self.write()?;
        clear_reading(&tx, id, commit)?;
        tx.commit().map_err(text)
    }

    /// Records a review that this computer has just posted, so that nobody has to wait for
    /// the next sync. When a newer commit is known by now, only the reading ends: the old
    /// answer must not replace one about the newer commit.
    pub fn code_review_posted(
        &mut self,
        id: i64,
        commit: &str,
        findings: Option<u32>,
    ) -> Result<(), String> {
        let newest: String = self
            .db
            .query_row(
                "SELECT COALESCE(newest_commit, commit_sha) FROM publications WHERE task_id = ?1",
                [id],
                |r| r.get(0),
            )
            .map_err(text)?;
        if newest == commit {
            self.record_code_review(id, commit, findings)
        } else {
            self.end_reading(id, commit)
        }
    }

    /// Records which commit the code review read and how many findings it gave.
    /// Writes one event when the recorded answer changed.
    pub fn record_code_review(
        &mut self,
        id: i64,
        commit: &str,
        findings: Option<u32>,
    ) -> Result<(), String> {
        let tx = self.write()?;
        let old: Option<(Option<String>, Option<i64>)> = tx
            .query_row(
                "SELECT reviewed_commit, review_findings FROM publications WHERE task_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(text)?;
        let (old_commit, old_findings) =
            old.ok_or_else(|| format!("task {id} has no publication yet"))?;
        let found = findings.map(i64::from);
        clear_reading(&tx, id, commit)?;
        if old_commit.as_deref() == Some(commit) && old_findings == found {
            return tx.commit().map_err(text);
        }
        tx.execute(
            "UPDATE publications SET reviewed_commit = ?1, review_findings = ?2 WHERE task_id = ?3",
            params![commit, found, id],
        )
        .map_err(text)?;
        let data = match findings {
            Some(n) => format!("{n} findings"),
            None => "read".into(),
        };
        event(&tx, id, None, "reviewed", &data)?;
        tx.commit().map_err(text)
    }

    pub fn publication(&self, id: i64) -> Result<Option<Publication>, String> {
        publication(&self.db, id)
    }

    /// Where a task came from: the source and its key.
    pub fn source(&self, id: i64) -> Result<(String, String), String> {
        self.db
            .query_row(
                "SELECT source, source_key FROM tasks WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(text)
    }

    /// Stores the labels of the issue this task came from, replacing any earlier ones.
    pub fn set_labels(&self, id: i64, labels: &[String]) -> Result<(), String> {
        let json =
            serde_json::to_string(labels).map_err(|e| format!("cannot store labels: {e}"))?;
        let changed = self
            .db
            .execute(
                "UPDATE tasks SET labels = ?1 WHERE id = ?2",
                params![json, id],
            )
            .map_err(text)?;
        if changed == 0 {
            return Err(format!("there is no task {id}"));
        }
        Ok(())
    }

    /// The base commit of the attempt that made the newest patch.
    pub fn base(&self, id: i64) -> Result<String, String> {
        self.db
            .query_row(
                "SELECT base_sha FROM attempts WHERE task_id = ?1 AND patch_path IS NOT NULL
                 ORDER BY n DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )
            .map_err(text)
    }

    fn write(&mut self) -> Result<Transaction<'_>, String> {
        self.db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(text)
    }
}

/// A counter for the copies this process makes. With the time and the process id, two
/// programs opening the same older database never write to the same file, also not when
/// the system gives out an old process id again.
static BACKUP_N: AtomicU64 = AtomicU64::new(0);

/// SQLite makes the file itself, with the rights of any new file. So it is made in a folder
/// that only the user can enter, and gets the rights of the database before it moves out.
fn private_copy(db: &Connection, copy: &Path) -> Result<(), String> {
    let io = |e: std::io::Error| format!("cannot make a copy of the task database: {e}");
    if copy.exists() {
        return Err(format!("{} exists already", copy.display()));
    }
    let room = copy.with_extension("new");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&room)
        .map_err(io)?;
    let inside = room.join("copy.db");
    let made = db
        .execute("VACUUM INTO ?1", [inside.display().to_string()])
        .map_err(text)
        .and_then(|_| {
            fs::set_permissions(&inside, fs::Permissions::from_mode(0o600))
                .and_then(|()| fs::rename(&inside, copy))
                .map_err(io)
        });
    let _ = fs::remove_dir_all(&room);
    made
}

/// Copies from earlier versions got the rights of any new file. This gives them those of the
/// database. A copy that cannot be changed stops no upgrade.
fn close_backups(home: &Path) {
    for file in fs::read_dir(home).into_iter().flatten().flatten() {
        let name = file.file_name();
        let name = name.to_string_lossy();
        let is_file = file.file_type().is_ok_and(|t| t.is_file());
        if is_file && name.starts_with("conyard-backup-") && name.ends_with(".db") {
            let _ = fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600));
        }
    }
}

fn backup_path(home: &Path, version: usize) -> PathBuf {
    let n = BACKUP_N.fetch_add(1, Ordering::Relaxed);
    home.join(format!(
        "conyard-backup-v{version}-{}-{}-{n}.db",
        now(),
        std::process::id()
    ))
}

pub(crate) fn migrate(db: &mut Connection, steps: &[&str], home: &Path) -> Result<(), String> {
    let version = |db: &Connection| -> Result<usize, String> {
        let v: i64 = db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(text)?;
        Ok(v as usize)
    };
    let at = version(db)?;
    if at > steps.len() {
        return Err("the task database was made by a newer Conyard".into());
    }
    if at == steps.len() {
        return Ok(());
    }
    let copy = if at > 0 {
        let copy = backup_path(home, at);
        private_copy(db, &copy)?;
        Some(copy)
    } else {
        None
    };
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(text)?;
    // Another process may have done it while this one made the copy.
    let at = version(&tx)?;
    if at >= steps.len()
        && let Some(copy) = copy
    {
        let _ = fs::remove_file(copy);
    }
    for (i, step) in steps.iter().enumerate().skip(at) {
        tx.execute_batch(step).map_err(text)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)
            .map_err(text)?;
    }
    tx.commit().map_err(text)
}

fn select(db: &Connection, rest: &str, with: impl rusqlite::Params) -> Result<Vec<Task>, String> {
    let sql = format!(
        "SELECT t.id, p.path, t.contract_json, t.worker, t.state, t.reason, t.not_before, t.priority,
                t.labels
         FROM tasks t JOIN projects p ON p.id = t.project_id {rest}"
    );
    let mut q = db.prepare(&sql).map_err(text)?;
    let mut rows = q.query(with).map_err(text)?;
    let mut tasks = Vec::new();
    while let Some(r) = rows.next().map_err(text)? {
        let contract: String = r.get(2).map_err(text)?;
        let state: String = r.get(4).map_err(text)?;
        let raw_labels: String = r.get(8).map_err(text)?;
        tasks.push(Task {
            id: r.get(0).map_err(text)?,
            project: r.get(1).map_err(text)?,
            contract: serde_json::from_str(&contract)
                .map_err(|e| format!("the database holds a broken task: {e}"))?,
            worker: r.get(3).map_err(text)?,
            state: State::parse(&state)?,
            reason: r.get(5).map_err(text)?,
            not_before: r.get(6).map_err(text)?,
            priority: r.get(7).map_err(text)?,
            labels: labels(&raw_labels),
        });
    }
    Ok(tasks)
}

pub(crate) fn version(db: &Connection) -> Result<i64, String> {
    db.pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(text)
}

/// Project path and source key of every merged github task and recorded done issue.
fn merged_issues(db: &Connection) -> Result<Vec<(String, String)>, String> {
    let mut sql = "SELECT p.path, t.source_key FROM tasks t JOIN projects p ON p.id = t.project_id
         WHERE t.source = 'github' AND t.state = 'merged'"
        .to_string();
    // The board only reads. Right after an update it may see a database that no other
    // program has changed yet, and must not lose the merged tasks because of that.
    if version(db)? >= DONE_ISSUES_SINCE {
        sql += " UNION SELECT p.path, CAST(d.number AS TEXT) FROM done_issues d
             JOIN projects p ON p.id = d.project_id";
    }
    db.prepare(&sql)
        .map_err(text)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(text)?
        .collect::<Result<_, _>>()
        .map_err(text)
}

/// Every broken commit, by the path of its project, the newest first.
fn broken_bases(db: &Connection) -> Result<Vec<Broken>, String> {
    // The board only reads. Right after an update it may see a database that no other
    // program has changed yet, and must not fail because the table is not there yet.
    if version(db)? < BROKEN_BASES_SINCE {
        return Ok(Vec::new());
    }
    let mut q = db
        .prepare(
            "SELECT p.path, b.commit_sha, b.why, b.at
             FROM broken_bases b JOIN projects p ON p.id = b.project_id
             ORDER BY p.path, b.at DESC, b.rowid DESC",
        )
        .map_err(text)?;
    let rows = q
        .query_map([], |r| {
            Ok(Broken {
                project: r.get(0)?,
                commit: r.get(1)?,
                why: r.get(2)?,
                at: r.get(3)?,
            })
        })
        .map_err(text)?;
    rows.collect::<Result<_, _>>().map_err(text)
}

/// The one rule for which task is next. The look before `base_of` and the choice under
/// the write lock both call it, so they cannot disagree.
fn next_task(
    db: &Connection,
    only: Option<i64>,
    worker: Option<(&str, &str)>,
    most_waiting: usize,
    at: i64,
) -> Result<Option<Task>, String> {
    // A result that waits for review counts too: a second change of the same files
    // would start from old code and conflict with it. A task the user asks for by
    // number runs anyway.
    let busy = select(db, "WHERE t.state IN ('running', 'checking', 'review')", [])?;
    let waiting = select(db, "WHERE t.state = 'queued' ORDER BY t.priority, t.id", [])?;
    // An issue in `after` is done when a github task for it in the same project was
    // merged or the issue was recorded as done. An unknown issue is not done.
    let merged = merged_issues(db)?;
    Ok(waiting
        .into_iter()
        .filter(|t| match worker {
            None => true,
            Some((name, model)) => t.worker.as_deref().is_none_or(|w| w == name || w == model),
        })
        .find(|t| {
            let blocks = |b: &&Task| {
                (only.is_none() || b.state != Review)
                    && b.project == t.project
                    && overlap(&b.contract.paths, &t.contract.paths)
            };
            // A task the user asks for by number is not held back by `after`.
            let waits = only.is_none()
                && t.contract.after.iter().any(|n| {
                    !merged
                        .iter()
                        .any(|(p, k)| p == &t.project && k == &n.to_string())
                });
            // A postponed task waits for its time, unless the user named it.
            // It must not hold back the tasks behind it.
            let too_early = only.is_none() && t.not_before.is_some_and(|until| until > at);
            // Too many results of its project wait for a person already.
            let full = only.is_none() && results(&busy, &t.project) >= most_waiting;
            only.is_none_or(|id| id == t.id)
                && busy.iter().find(blocks).is_none()
                && !waits
                && !too_early
                && !full
        }))
}

/// Results of a project that wait for review, with a pull request or still without one,
/// because each of them will need a place. This decides whether a new task may start.
/// Running tasks do not count, so a few more results than allowed can come together.
pub(crate) fn results(tasks: &[Task], project: &str) -> usize {
    let waits = |t: &&Task| t.state == Review && t.project == project;
    tasks.iter().filter(waits).count()
}

/// The same task with the same contract and worker: the only kind of task a claim may use.
fn same_task(a: &Task, b: &Task) -> bool {
    a.id == b.id
        && a.worker == b.worker
        && serde_json::to_value(&a.contract).ok() == serde_json::to_value(&b.contract).ok()
}

/// Forgets who reads `commit`. A reading of another commit stays.
fn clear_reading(db: &Connection, id: i64, commit: &str) -> Result<(), String> {
    db.execute(
        "UPDATE publications SET reading_commit = NULL, reading_by = NULL,
                reading_since = NULL, reading_pid = NULL, reading_started = NULL
         WHERE task_id = ?1 AND reading_commit = ?2",
        params![id, commit],
    )
    .map(|_| ())
    .map_err(text)
}

/// The one place where the limit on waiting pull requests is checked. It counts only places
/// that are taken, not every proven result as `results` does: else five results without a
/// pull request would keep each other from getting one.
fn has_room(db: &Connection, id: i64, most: usize) -> Result<(), String> {
    let waiting: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM publications p JOIN tasks t ON t.id = p.task_id
             WHERE t.state = 'review'
               AND t.project_id = (SELECT project_id FROM tasks WHERE id = ?1)",
            [id],
            |r| r.get(0),
        )
        .map_err(text)?;
    if waiting >= most as i64 {
        return Err(format!(
            "{waiting} pull requests already wait for review in this project. Merge or close one first"
        ));
    }
    Ok(())
}

fn publication(db: &Connection, id: i64) -> Result<Option<Publication>, String> {
    db.query_row(
        "SELECT branch, commit_sha, pr_url FROM publications WHERE task_id = ?1",
        [id],
        |r| {
            Ok(Publication {
                branch: r.get(0)?,
                commit: r.get(1)?,
                url: r.get(2)?,
            })
        },
    )
    .optional()
    .map_err(text)
}

fn state(tx: &Transaction, id: i64) -> Result<State, String> {
    let name: Option<String> = tx
        .query_row("SELECT state FROM tasks WHERE id = ?1", [id], |r| r.get(0))
        .optional()
        .map_err(text)?;
    State::parse(&name.ok_or_else(|| format!("there is no task {id}"))?)
}

/// The one place where a task's state changes.
fn change(
    tx: &Transaction,
    id: i64,
    attempt: Option<i64>,
    to: State,
    by: By,
    why: Option<&str>,
) -> Result<(), String> {
    let from = state(tx, id)?;
    if !from.can_become(to, by) {
        return Err(format!(
            "task {id} is {}, so it cannot become {}",
            from.name(),
            to.name()
        ));
    }
    // A repair that fails, in whatever way, goes back to review with its reason, so that its
    // pull request stays watched. Its patch was never stored, so the proven one still counts.
    let to = if to == NeedsYou && repairs::has_repair(tx, id)? {
        Review
    } else {
        to
    };
    // Every state change forgets a waiting time; `postpone` sets a new one afterwards.
    tx.execute(
        "UPDATE tasks SET state = ?1, reason = ?2, not_before = NULL WHERE id = ?3",
        params![to.name(), why, id],
    )
    .map_err(text)?;
    event(tx, id, attempt, to.name(), why.unwrap_or(""))
}

fn event(
    tx: &Transaction,
    task: i64,
    attempt: Option<i64>,
    kind: &str,
    data: &str,
) -> Result<(), String> {
    tx.execute(
        "INSERT INTO events (task_id, attempt_id, at, kind, data) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![task, attempt, now(), kind, data],
    )
    .map_err(text)?;
    Ok(())
}

/// Fails unless this attempt still holds the task, with a lease that lasts until `at`.
fn owned(tx: &Transaction, claim: &Claim, at: i64) -> Result<(), String> {
    if owns(tx, claim, at)? {
        Ok(())
    } else {
        Err(lost(claim))
    }
}

/// True when this attempt still holds the task, with a lease that lasts until `at`.
fn owns(tx: &Transaction, claim: &Claim, at: i64) -> Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM attempts a JOIN tasks t ON t.id = a.task_id
             WHERE a.id = ?1 AND a.n = ?2 AND a.lease_token = ?3 AND a.state = 'running'
               AND a.lease_until >= ?4 AND t.state IN ('running', 'checking'))",
        params![claim.attempt, claim.n, claim.token, at],
        |r| r.get(0),
    )
    .map_err(text)
}

fn lost(claim: &Claim) -> String {
    format!(
        "attempt {} of task {} no longer counts",
        claim.n, claim.task.id
    )
}

/// An interruption is not a failure, but too many of them are a question for the user.
fn requeue(tx: &Transaction, id: i64, attempt: i64) -> Result<(), String> {
    let times: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM attempts WHERE task_id = ?1 AND state = 'interrupted'",
            [id],
            |r| r.get(0),
        )
        .map_err(text)?;
    if times > 0 && times % MAX_INTERRUPTED == 0 {
        let why = format!("it was interrupted {times} times. Try again, or cancel it?");
        return change(tx, id, Some(attempt), NeedsYou, By::Conyard, Some(&why));
    }
    change(
        tx,
        id,
        Some(attempt),
        Queued,
        By::Conyard,
        Some("interrupted"),
    )
}

/// True when two tasks might touch the same file. When in doubt, yes.
pub(crate) fn overlap(a: &[String], b: &[String]) -> bool {
    let fixed = |p: &String| {
        let end = p.find(['*', '?', '[', '{']).unwrap_or(p.len());
        p[..end].to_lowercase()
    };
    a.iter().map(fixed).any(|x| {
        b.iter()
            .map(fixed)
            .any(|y| x.starts_with(&y) || y.starts_with(&x))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::time::Instant;

    fn contract(paths: &str) -> Contract {
        let text = format!("goal='g'\ndone_when='d'\nkind='code'\npaths=[{paths}]");
        Contract::parse(&text).unwrap()
    }

    fn open() -> (tempfile::TempDir, Queue) {
        let home = tempfile::tempdir().unwrap();
        let queue = Queue::open(home.path()).unwrap();
        (home, queue)
    }

    fn add(q: &mut Queue, key: &str, paths: &str, priority: i64) -> i64 {
        add_worker(q, key, paths, priority, None)
    }

    fn add_worker(
        q: &mut Queue,
        key: &str,
        paths: &str,
        priority: i64,
        worker: Option<&str>,
    ) -> i64 {
        let new = New {
            project: Path::new("/p"),
            source: "test",
            source_key: key,
            contract: &contract(paths),
            worker,
            priority,
        };
        q.add(&new).unwrap().0
    }

    fn add_issue(q: &mut Queue, number: &str, paths: &str, priority: i64, after: &[i64]) -> i64 {
        let after: String = after
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let text =
            format!("goal='g'\ndone_when='d'\nkind='code'\npaths=[{paths}]\nafter=[{after}]");
        let contract = Contract::parse(&text).unwrap();
        let new = New {
            project: Path::new("/p"),
            source: "github",
            source_key: number,
            contract: &contract,
            worker: None,
            priority,
        };
        q.add(&new).unwrap().0
    }

    fn merge(q: &mut Queue, id: i64) {
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        let c = q
            .claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.decide(id, Merged, None).unwrap();
    }

    fn claim(q: &mut Queue) -> Option<Claim> {
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        q.claim(None, &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
    }

    /// Starts this task, also when its project is full.
    fn claim_number(q: &mut Queue, id: i64) -> Claim {
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        q.claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap()
    }

    fn claim_only(q: &mut Queue, worker: Option<(&str, &str)>) -> Option<Claim> {
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        q.claim_only(None, worker, &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
    }

    fn ending(state: State) -> Ending<'static> {
        Ending {
            state,
            reason: None,
            session: None,
            patch: None,
            tokens_in: 1,
            tokens_out: 2,
        }
    }

    #[test]
    fn the_same_task_is_added_once() {
        let (_home, mut q) = open();
        let first = add(&mut q, "a", "'a'", 2);
        assert_eq!(add(&mut q, "a", "'a'", 2), first);
        assert_eq!(q.tasks().unwrap().len(), 1);
        assert_eq!(q.events(first).unwrap().len(), 1);
    }

    #[test]
    fn adding_a_cancelled_task_queues_it_again_with_the_new_contract() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        q.decide(id, Cancelled, Some("the user stopped it"))
            .unwrap();
        let again = New {
            project: Path::new("/p"),
            source: "test",
            source_key: "a",
            contract: &contract("'b'"),
            worker: Some("fix"),
            priority: 5,
        };
        assert_eq!(q.add(&again).unwrap(), (id, true));
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Queued);
        assert_eq!(task.reason, None);
        assert_eq!(task.priority, 5);
        assert_eq!(task.worker.as_deref(), Some("fix"));
        assert_eq!(task.contract.paths, vec!["b".to_string()]);
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["added", "cancelled", "added"]);
        // It runs again as a new attempt of the same task.
        assert_eq!(claim(&mut q).unwrap().n, 1);
    }

    #[test]
    fn adding_a_cancelled_task_forgets_its_old_publication() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.reserve(id, "conyard/1-a", "c").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();
        assert!(q.publication(id).unwrap().is_some());

        q.decide(id, Cancelled, None).unwrap();
        let again = New {
            project: Path::new("/p"),
            source: "test",
            source_key: "a",
            contract: &contract("'b'"),
            worker: None,
            priority: 2,
        };
        assert_eq!(q.add(&again).unwrap(), (id, true));
        assert_eq!(q.publication(id).unwrap(), None);
    }

    #[test]
    fn a_queued_or_waiting_task_keeps_its_publication() {
        let (_home, mut q) = open();
        let queued = add(&mut q, "queued", "'q'", 1);
        let waiting = add(&mut q, "waiting", "'w'", 2);
        // A queued task with a publication row, and one waiting for review.
        q.db.execute(
            "INSERT INTO publications (task_id, branch, commit_sha) VALUES (?1, 'b', 'c')",
            [queued],
        )
        .unwrap();
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        let c = q
            .claim(Some(waiting), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.reserve(waiting, "conyard/2-w", "c").unwrap();

        for (key, id, branch) in [("queued", queued, "b"), ("waiting", waiting, "conyard/2-w")] {
            let again = New {
                project: Path::new("/p"),
                source: "test",
                source_key: key,
                contract: &contract("'other'"),
                worker: None,
                priority: 9,
            };
            assert_eq!(q.add(&again).unwrap(), (id, false));
            assert_eq!(
                q.publication(id).unwrap().unwrap().branch,
                branch,
                "task {id} lost its publication"
            );
        }
    }

    fn add_again(
        q: &mut Queue,
        key: &str,
        paths: &str,
        worker: Option<&str>,
        priority: i64,
    ) -> (i64, bool) {
        let contract = contract(paths);
        q.add(&New {
            project: Path::new("/p"),
            source: "github",
            source_key: key,
            contract: &contract,
            worker,
            priority,
        })
        .unwrap()
    }

    #[test]
    fn adding_an_issue_again_updates_a_task_that_has_not_started() {
        let (_home, mut q) = open();
        let id = add_again(&mut q, "10", "'a'", None, 2).0;
        assert_eq!(add_again(&mut q, "10", "'b'", Some("fix"), 5), (id, false));
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Queued);
        assert_eq!(task.contract.paths, vec!["b".to_string()]);
        assert_eq!(task.worker.as_deref(), Some("fix"));
        assert_eq!(task.priority, 5);
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["added", "updated"]);

        // Proposed work is updated in place, without starting it.
        q.db.execute("UPDATE tasks SET state = 'proposed' WHERE id = ?1", [id])
            .unwrap();
        assert_eq!(add_again(&mut q, "10", "'c'", Some("fix"), 1), (id, false));
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Proposed);
        assert_eq!(task.contract.paths, vec!["c".to_string()]);
        assert_eq!(task.priority, 1);
    }

    #[test]
    fn adding_an_issue_again_with_the_same_contract_writes_no_event() {
        let (_home, mut q) = open();
        let id = add_again(&mut q, "10", "'a'", Some("fix"), 2).0;
        assert_eq!(add_again(&mut q, "10", "'a'", Some("fix"), 2), (id, false));
        assert_eq!(q.events(id).unwrap().len(), 1);
        assert_eq!(q.task(id).unwrap().priority, 2);
    }

    #[test]
    fn adding_an_issue_again_leaves_a_task_with_an_attempt_alone() {
        let (_home, mut q) = open();
        let id = add_again(&mut q, "10", "'a'", None, 2).0;
        let c = claim(&mut q).unwrap();
        q.postpone(&c, "cooling down", now() - 1, None, None, None, true)
            .unwrap();
        assert_eq!(q.task(id).unwrap().state, Queued);
        assert_eq!(add_again(&mut q, "10", "'b'", Some("fix"), 5), (id, false));
        let task = q.task(id).unwrap();
        assert_eq!(task.contract.paths, vec!["a".to_string()]);
        assert_eq!(task.worker, None);
        assert_eq!(task.priority, 2);
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert!(!kinds.contains(&"updated".to_string()));
    }

    #[test]
    fn adding_an_issue_again_leaves_a_running_task_alone() {
        let (_home, mut q) = open();
        let id = add_again(&mut q, "10", "'a'", None, 2).0;
        let _c = claim(&mut q).unwrap();
        assert_eq!(add_again(&mut q, "10", "'b'", Some("fix"), 5), (id, false));
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Running);
        assert_eq!(task.contract.paths, vec!["a".to_string()]);
        assert_eq!(task.priority, 2);
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["added", "running"]);
    }

    #[test]
    fn adding_an_issue_again_without_a_worker_keeps_the_old_one() {
        let (_home, mut q) = open();
        let id = add_again(&mut q, "10", "'a'", Some("fix"), 2).0;
        assert_eq!(add_again(&mut q, "10", "'b'", None, 5), (id, false));
        let task = q.task(id).unwrap();
        assert_eq!(task.worker.as_deref(), Some("fix"));
        assert_eq!(task.contract.paths, vec!["b".to_string()]);
        assert_eq!(task.priority, 5);
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["added", "updated"]);
    }

    #[test]
    fn adding_a_queued_task_again_changes_nothing() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        let again = New {
            project: Path::new("/p"),
            source: "test",
            source_key: "a",
            contract: &contract("'other'"),
            worker: Some("fix"),
            priority: 7,
        };
        assert_eq!(q.add(&again).unwrap(), (id, false));
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Queued);
        assert_eq!(task.reason, None);
        assert_eq!(task.priority, 2);
        assert_eq!(task.worker, None);
        assert_eq!(task.contract.paths, vec!["a".to_string()]);
        assert_eq!(q.events(id).unwrap().len(), 1);
    }

    #[test]
    fn adding_an_issue_again_updates_a_task_that_needs_you_with_attempts() {
        let (_home, mut q) = open();
        let id = add_again(&mut q, "10", "'a'", Some("fix"), 2).0;
        let c = claim(&mut q).unwrap();
        q.finish(&c, &ending(NeedsYou)).unwrap();
        let kinds =
            |q: &Queue| -> Vec<String> { q.events(id).unwrap().into_iter().map(|e| e.1).collect() };
        assert_eq!(kinds(&q), ["added", "running", "needs_you"]);

        // Another contract changes only the contract and records one event.
        assert_eq!(add_again(&mut q, "10", "'b'", Some("fix"), 2), (id, false));
        let task = q.task(id).unwrap();
        assert_eq!(task.state, NeedsYou);
        assert_eq!(task.contract.paths, vec!["b".to_string()]);
        assert_eq!(task.worker.as_deref(), Some("fix"));
        assert_eq!(task.priority, 2);
        assert_eq!(q.attempts(id).unwrap().len(), 1);
        assert_eq!(kinds(&q), ["added", "running", "needs_you", "updated"]);

        // A new worker, then a new priority, each records one event.
        assert_eq!(
            add_again(&mut q, "10", "'b'", Some("other"), 2),
            (id, false)
        );
        assert_eq!(
            add_again(&mut q, "10", "'b'", Some("other"), 5),
            (id, false)
        );
        let task = q.task(id).unwrap();
        assert_eq!(task.state, NeedsYou);
        assert_eq!(task.worker.as_deref(), Some("other"));
        assert_eq!(task.priority, 5);
        assert_eq!(
            kinds(&q),
            [
                "added",
                "running",
                "needs_you",
                "updated",
                "updated",
                "updated"
            ]
        );

        // No difference writes no event, and a missing worker keeps the old one.
        assert_eq!(
            add_again(&mut q, "10", "'b'", Some("other"), 5),
            (id, false)
        );
        assert_eq!(q.events(id).unwrap().len(), 6);
        assert_eq!(add_again(&mut q, "10", "'b'", None, 5), (id, false));
        assert_eq!(q.task(id).unwrap().worker.as_deref(), Some("other"));
        assert_eq!(q.events(id).unwrap().len(), 6);
    }

    #[test]
    fn adding_a_cancelled_issue_again_with_another_contract_records_updated_before_added() {
        let (_home, mut q) = open();
        let id = add_again(&mut q, "10", "'a'", None, 2).0;
        q.decide(id, Cancelled, Some("the user stopped it"))
            .unwrap();
        assert_eq!(add_again(&mut q, "10", "'b'", Some("fix"), 5), (id, true));
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["added", "cancelled", "updated", "added"]);
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Queued);
        assert_eq!(task.contract.paths, vec!["b".to_string()]);
        assert_eq!(task.worker.as_deref(), Some("fix"));
        assert_eq!(task.priority, 5);
    }

    #[test]
    fn adding_a_cancelled_issue_again_with_the_same_contract_records_only_added() {
        let (_home, mut q) = open();
        let id = add_again(&mut q, "10", "'a'", None, 2).0;
        q.decide(id, Cancelled, Some("the user stopped it"))
            .unwrap();
        assert_eq!(add_again(&mut q, "10", "'a'", Some("fix"), 5), (id, true));
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["added", "cancelled", "added"]);
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Queued);
        assert_eq!(task.worker.as_deref(), Some("fix"));
        assert_eq!(task.priority, 5);
    }

    #[test]
    fn adding_a_rejected_issue_again_queues_it_with_the_new_contract() {
        let (_home, mut q) = open();
        let id = add_again(&mut q, "10", "'a'", None, 2).0;
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.reserve(id, "conyard/10-a", "c").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();
        q.decide(id, Rejected, Some("wrong approach")).unwrap();
        assert_eq!(q.task(id).unwrap().state, Rejected);

        assert_eq!(add_again(&mut q, "10", "'b'", Some("fix"), 5), (id, true));
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Queued);
        assert_eq!(task.reason, None);
        assert_eq!(task.contract.paths, vec!["b".to_string()]);
        assert_eq!(task.worker.as_deref(), Some("fix"));
        assert_eq!(task.priority, 5);
        assert_eq!(q.publication(id).unwrap(), None);
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(
            kinds,
            [
                "added",
                "running",
                "checking",
                "review",
                "publishing",
                "pull_request",
                "rejected",
                "updated",
                "added"
            ]
        );
        // It runs again as a new attempt, starting with the new contract.
        assert_eq!(claim(&mut q).unwrap().n, 2);
        assert_eq!(q.task(id).unwrap().contract.paths, vec!["b".to_string()]);
    }

    #[test]
    fn adding_a_rejected_task_of_another_source_again_changes_nothing() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.decide(id, Rejected, Some("wrong approach")).unwrap();
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        let again = New {
            project: Path::new("/p"),
            source: "test",
            source_key: "a",
            contract: &contract("'b'"),
            worker: Some("fix"),
            priority: 5,
        };
        assert_eq!(q.add(&again).unwrap(), (id, false));
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Rejected);
        assert_eq!(task.reason.as_deref(), Some("wrong approach"));
        assert_eq!(task.contract.paths, vec!["a".to_string()]);
        assert_eq!(task.worker, None);
        assert_eq!(task.priority, 2);
        let after: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(after, kinds);
    }

    #[test]
    fn adding_an_issue_again_leaves_checking_and_review_tasks_with_an_attempt_alone() {
        let (_home, mut q) = open();
        let checking = add_again(&mut q, "10", "'a'", None, 2).0;
        let review = add_again(&mut q, "11", "'c'", None, 3).0;
        let first = claim(&mut q).unwrap();
        q.step(&first, Checking).unwrap();
        let second = claim(&mut q).unwrap();
        q.step(&second, Checking).unwrap();
        q.finish(&second, &ending(Review)).unwrap();

        for (id, key, paths, state, priority) in [
            (checking, "10", "a", Checking, 2),
            (review, "11", "c", Review, 3),
        ] {
            assert_eq!(add_again(&mut q, key, "'z'", Some("fix"), 9), (id, false));
            let task = q.task(id).unwrap();
            assert_eq!(task.state, state);
            assert_eq!(task.contract.paths, vec![paths.to_string()]);
            assert_eq!(task.worker, None);
            assert_eq!(task.priority, priority);
            let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
            assert!(!kinds.contains(&"updated".to_string()));
        }
    }

    #[test]
    fn priority_decides_and_overlapping_paths_wait() {
        let (_home, mut q) = open();
        let low = add(&mut q, "low", "'docs/'", 3);
        let same = add(&mut q, "same", "'src/a.rs'", 1);
        let high = add(&mut q, "high", "'src/*.rs'", 0);
        assert_eq!(claim(&mut q).unwrap().task.id, high);
        assert_eq!(claim(&mut q).unwrap().task.id, low);
        assert!(claim(&mut q).is_none(), "{same} overlaps {high}");
    }

    #[test]
    fn a_named_worker_runs_its_tasks_and_the_ones_without_a_worker() {
        let (_home, mut q) = open();
        // Most urgent, but it names another worker and touches the same files as `mine`.
        let other = add_worker(&mut q, "other", "'src/m.rs'", 0, Some("bob"));
        let mine = add_worker(&mut q, "mine", "'src/m.rs'", 1, Some("fix"));
        let free = add_worker(&mut q, "free", "'src/f.rs'", 2, None);
        let worker = Some(("fix", "the-model"));

        // The other worker's task is skipped, and it must not block the next one.
        assert_eq!(claim_only(&mut q, worker).unwrap().task.id, mine);
        // A task without a named worker runs with the named one.
        assert_eq!(claim_only(&mut q, worker).unwrap().task.id, free);
        // Nothing else belongs to this worker.
        assert!(claim_only(&mut q, worker).is_none());
        assert_eq!(
            q.task(other).unwrap().state,
            State::Queued,
            "{other} must wait for its own worker"
        );
    }

    fn one_owner() -> Owner {
        Owner {
            pid: 1,
            started: "x".into(),
        }
    }

    /// A look is slow: another connection writes meanwhile, as another Conyard would.
    #[test]
    fn another_connection_may_write_while_a_task_is_looked_at() {
        let (home, mut q) = open();
        let first = add(&mut q, "first", "'src/a.rs'", 0);
        let other = RefCell::new(Queue::open(home.path()).unwrap());
        let written = RefCell::new(None);
        let claim = q
            .claim(None, &one_owner(), |_| {
                // Under the old lock this write waited out the busy timeout and failed.
                let late = add(&mut other.borrow_mut(), "late", "'src/late.rs'", 5);
                *written.borrow_mut() = Some(late);
                Ok(("w".into(), "sha".into()))
            })
            .unwrap()
            .unwrap();
        assert_eq!(claim.task.id, first);
        let late = written.into_inner().unwrap();
        assert_eq!(q.task(late).unwrap().state, State::Queued);
    }

    #[test]
    fn a_task_cancelled_during_its_look_is_not_started_and_keeps_no_reason() {
        let (home, mut q) = open();
        let gone = add(&mut q, "gone", "'src/a.rs'", 0);
        let next = add(&mut q, "next", "'src/b.rs'", 1);
        let other = RefCell::new(Queue::open(home.path()).unwrap());
        let claim = q
            .claim(None, &one_owner(), |task| {
                if task.id != gone {
                    return Ok(("w".into(), "sha".into()));
                }
                other
                    .borrow_mut()
                    .decide(gone, State::Cancelled, None)
                    .unwrap();
                Err(Blocked::Ask("the look said no".into()))
            })
            .unwrap()
            .unwrap();
        assert_eq!(claim.task.id, next);
        let task = q.task(gone).unwrap();
        assert_eq!(task.state, State::Cancelled);
        assert_eq!(task.reason, None, "the look's reason must not reach it");
    }

    #[test]
    fn a_task_changed_during_its_look_is_judged_again() {
        let (home, mut q) = open();
        let first = add(&mut q, "first", "'src/a.rs'", 0);
        let other = RefCell::new(Queue::open(home.path()).unwrap());
        let looks = Cell::new(0);
        let claim = q
            .claim(None, &one_owner(), |task| {
                looks.set(looks.get() + 1);
                if looks.get() == 1 {
                    // Another Conyard moves the task to another worker while this one asks.
                    other
                        .borrow()
                        .db
                        .execute("UPDATE tasks SET worker = 'bob' WHERE id = ?1", [task.id])
                        .unwrap();
                    return Err(Blocked::Ask("the old worker said no".into()));
                }
                Ok(("w".into(), "sha".into()))
            })
            .unwrap()
            .unwrap();
        assert_eq!(claim.task.id, first);
        assert_eq!(claim.task.worker.as_deref(), Some("bob"));
        assert_eq!(looks.get(), 2);
        assert_eq!(q.task(first).unwrap().reason, None);
    }

    #[test]
    fn a_second_conyard_that_claims_it_first_wins() {
        let (home, mut q) = open();
        let task = add(&mut q, "task", "'src/a.rs'", 0);
        let other = RefCell::new(Queue::open(home.path()).unwrap());
        let theirs = RefCell::new(None);
        let mine = q
            .claim(None, &one_owner(), |_| {
                // The other Conyard looks, asks and claims while this one is still asking.
                let claimed = other
                    .borrow_mut()
                    .claim(None, &one_owner(), |_| Ok(("w".into(), "sha".into())))
                    .unwrap();
                *theirs.borrow_mut() = claimed;
                Ok(("w".into(), "sha".into()))
            })
            .unwrap();
        assert_eq!(theirs.into_inner().unwrap().task.id, task);
        assert!(
            mine.is_none(),
            "{task} is already running in the other Conyard"
        );
        assert_eq!(q.task(task).unwrap().state, State::Running);
    }

    #[test]
    fn a_task_that_keeps_changing_ends_the_look_with_none() {
        let (home, mut q) = open();
        let task = add(&mut q, "task", "'src/a.rs'", 0);
        let other = RefCell::new(Queue::open(home.path()).unwrap());
        let looks = Cell::new(0);
        let mine = q
            .claim(None, &one_owner(), |seen| {
                looks.set(looks.get() + 1);
                let worker = format!("w{}", looks.get());
                other
                    .borrow()
                    .db
                    .execute(
                        "UPDATE tasks SET worker = ?2 WHERE id = ?1",
                        rusqlite::params![seen.id, worker],
                    )
                    .unwrap();
                Ok(("w".into(), "sha".into()))
            })
            .unwrap();
        assert!(mine.is_none());
        assert_eq!(looks.get(), CLAIM_TRIES);
        assert_eq!(q.task(task).unwrap().state, State::Queued);
    }

    #[test]
    fn a_result_in_review_holds_its_files() {
        let (_home, mut q) = open();
        let first = add(&mut q, "first", "'src/a.rs'", 1);
        let second = add(&mut q, "second", "'src/'", 1);
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        assert!(claim(&mut q).is_none());
        q.decide(first, Merged, None).unwrap();
        let c = claim(&mut q).unwrap();
        assert_eq!(c.task.id, second);
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();

        let asked = add(&mut q, "asked", "'src/a.rs'", 1);
        assert!(claim(&mut q).is_none());
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        let base = |_: &Task| Ok(("w".into(), "sha".into()));
        assert!(q.claim(Some(asked), &owner, base).unwrap().is_some());
    }

    #[test]
    fn a_task_waits_until_its_after_issue_is_merged() {
        let (_home, mut q) = open();
        let first = add_issue(&mut q, "10", "'a'", 0, &[]);
        let second = add_issue(&mut q, "11", "'b'", 1, &[10]);
        let c = claim(&mut q).unwrap();
        assert_eq!(c.task.id, first);
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        assert!(claim(&mut q).is_none(), "issue 10 is not merged yet");
        q.decide(first, Merged, None).unwrap();
        assert_eq!(claim(&mut q).unwrap().task.id, second);
    }

    #[test]
    fn an_after_issue_without_a_task_is_not_done() {
        let (_home, mut q) = open();
        let waiting = add_issue(&mut q, "11", "'b'", 0, &[10]);
        assert!(claim(&mut q).is_none(), "there is no task for issue 10");
        let first = add_issue(&mut q, "10", "'a'", 1, &[]);
        merge(&mut q, first);
        assert_eq!(claim(&mut q).unwrap().task.id, waiting);
    }

    #[test]
    fn a_waiting_task_does_not_block_the_one_behind_it() {
        let (_home, mut q) = open();
        let first = add_issue(&mut q, "10", "'a'", 0, &[]);
        let waiting = add_issue(&mut q, "11", "'b'", 1, &[10]);
        let behind = add(&mut q, "behind", "'c'", 2);
        let first_claim = claim(&mut q).unwrap();
        assert_eq!(first_claim.task.id, first);
        // `waiting` is skipped, so `behind` is next although it has lower priority.
        let other = claim(&mut q).unwrap();
        assert_eq!(other.task.id, behind, "task {waiting} must not block it");
        q.step(&first_claim, Checking).unwrap();
        q.finish(&first_claim, &ending(Review)).unwrap();
        q.decide(first, Merged, None).unwrap();
        assert_eq!(claim(&mut q).unwrap().task.id, waiting);
    }

    #[test]
    fn a_task_asked_for_by_number_is_not_held_back_by_after() {
        let (_home, mut q) = open();
        let waiting = add_issue(&mut q, "11", "'b'", 0, &[10]);
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        let c = q
            .claim(Some(waiting), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        assert_eq!(c.task.id, waiting);
    }

    #[test]
    fn only_a_merged_github_task_of_the_same_project_counts() {
        let (_home, mut q) = open();
        let waiting = add_issue(&mut q, "11", "'b'", 0, &[10]);
        for (project, source) in [("/other", "github"), ("/p", "file")] {
            let new = New {
                project: Path::new(project),
                source,
                source_key: "10",
                contract: &contract("'a'"),
                worker: None,
                priority: 1,
            };
            let decoy = q.add(&new).unwrap().0;
            merge(&mut q, decoy);
        }
        assert!(claim(&mut q).is_none(), "issue 10 is not merged in /p");
        let first = add_issue(&mut q, "10", "'a'", 2, &[]);
        merge(&mut q, first);
        assert_eq!(claim(&mut q).unwrap().task.id, waiting);
    }

    #[test]
    fn merged_issues_lists_merged_github_tasks_of_all_projects() {
        let (_home, mut q) = open();
        let add = |q: &mut Queue, project: &str, source: &str, key: &str, merged: bool| {
            let new = New {
                project: Path::new(project),
                source,
                source_key: key,
                contract: &contract("'a'"),
                worker: None,
                priority: 0,
            };
            let id = q.add(&new).unwrap().0;
            if merged {
                merge(q, id);
            }
            id
        };
        add(&mut q, "/p", "github", "10", true);
        add(&mut q, "/p", "file", "file-1", true);
        add(&mut q, "/other", "github", "20", true);
        add(&mut q, "/other", "github", "21", false);

        let mut got = q.merged_issues().unwrap();
        got.sort();
        assert_eq!(
            got,
            [("/other".into(), "20".into()), ("/p".into(), "10".into())]
        );
    }

    #[test]
    fn a_recorded_done_issue_lets_a_waiting_task_start() {
        let (_home, mut q) = open();
        let waiting = add_issue(&mut q, "11", "'b'", 0, &[10]);
        assert!(claim(&mut q).is_none(), "issue 10 is not done yet");

        q.db.execute("INSERT INTO projects (path) VALUES ('/other')", [])
            .unwrap();
        q.record_done_issue("/other", 10).unwrap();
        assert!(claim(&mut q).is_none(), "the record is for another project");

        q.record_done_issue("/p", 10).unwrap();
        q.record_done_issue("/p", 10).unwrap();
        assert_eq!(claim(&mut q).unwrap().task.id, waiting);
        assert_eq!(q.awaited_issues().unwrap(), []);
        let mut got = q.merged_issues().unwrap();
        got.sort();
        assert_eq!(
            got,
            [("/other".into(), "10".into()), ("/p".into(), "10".into())]
        );
    }

    #[test]
    fn record_done_issue_refuses_an_unknown_project() {
        let (_home, mut q) = open();
        let err = q.record_done_issue("/p", 10).unwrap_err();
        assert!(err.contains("/p"), "{err}");
    }

    #[test]
    fn awaited_issues_lists_each_missing_after_once_in_order() {
        let (_home, mut q) = open();
        let add_other = |q: &mut Queue| {
            let text = "goal='g'\ndone_when='d'\nkind='code'\npaths=['c']\nafter=[2, 3, 4]";
            let new = New {
                project: Path::new("/other"),
                source: "github",
                source_key: "13",
                contract: &Contract::parse(text).unwrap(),
                worker: None,
                priority: 0,
            };
            q.add(&new).unwrap().0
        };
        add_issue(&mut q, "11", "'b'", 0, &[8, 3, 8]);
        add_issue(&mut q, "12", "'d'", 1, &[3, 5, 9]);
        add_other(&mut q);
        assert_eq!(
            q.awaited_issues().unwrap(),
            [
                ("/other".into(), 2),
                ("/other".into(), 3),
                ("/other".into(), 4),
                ("/p".into(), 3),
                ("/p".into(), 5),
                ("/p".into(), 8),
                ("/p".into(), 9),
            ]
        );

        let done = add_issue(&mut q, "5", "'a'", 2, &[]);
        merge(&mut q, done);
        q.record_done_issue("/p", 3).unwrap();
        q.record_done_issue("/other", 2).unwrap();
        assert_eq!(
            q.awaited_issues().unwrap(),
            // Issue 3 is done in the other project only.
            [
                ("/other".into(), 3),
                ("/other".into(), 4),
                ("/p".into(), 8),
                ("/p".into(), 9)
            ]
        );
        assert!(claim(&mut q).is_none(), "issues 8 and 9 are still awaited");
    }

    #[test]
    fn merged_issues_can_be_read_before_the_database_was_upgraded() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..9], home.path()).unwrap();
        db.execute_batch(
            "INSERT INTO projects (path) VALUES ('/p');
             INSERT INTO tasks (project_id, source, source_key, contract_json, state, priority, created_at)
             VALUES (1, 'github', '10', '{}', 'merged', 0, 1);",
        )
        .unwrap();
        drop(db);
        let q = Queue::open_read_only(home.path()).unwrap();
        assert_eq!(q.merged_issues().unwrap(), [("/p".into(), "10".into())]);
    }

    #[test]
    fn upgrading_an_older_database_keeps_its_tasks_and_records_done_issues() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..9], home.path()).unwrap();
        let c = Contract::parse("goal='g'\ndone_when='d'\nkind='code'\npaths=['a']\nafter=[10]")
            .unwrap();
        db.execute("INSERT INTO projects (path) VALUES ('/p')", [])
            .unwrap();
        db.execute(
            "INSERT INTO tasks (project_id, source, source_key, contract_json, state, priority, created_at)
             VALUES (1, 'github', '11', ?1, 'queued', 0, 1);",
            params![serde_json::to_string(&c).unwrap()],
        )
        .unwrap();
        migrate(&mut db, &MIGRATIONS, home.path()).unwrap();
        drop(db);

        let mut q = Queue::open(home.path()).unwrap();
        assert_eq!(q.tasks().unwrap().len(), 1);
        assert_eq!(q.awaited_issues().unwrap(), [("/p".into(), 10)]);
        assert!(claim(&mut q).is_none());
        q.record_done_issue("/p", 10).unwrap();
        assert_eq!(claim(&mut q).unwrap().task.id, 1);
    }

    #[test]
    fn upgrading_an_older_database_adds_rests_until_and_keeps_the_other_limits() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..10], home.path()).unwrap();
        db.execute(
            "INSERT INTO worker_limits (name, off_why, ends_at, budget_requests, budget_tokens)
             VALUES ('a', 'paused', 1700, 10, 500)",
            [],
        )
        .unwrap();
        migrate(&mut db, &MIGRATIONS, home.path()).unwrap();
        drop(db);

        let q = Queue::open(home.path()).unwrap();
        let got = q.limits("a").unwrap();
        assert_eq!(got.rests_until, None);
        assert_eq!(
            (
                got.off_why.as_deref(),
                got.ends_at,
                got.budget_requests,
                got.budget_tokens
            ),
            (Some("paused"), Some(1700), Some(10), Some(500))
        );
        q.set_rest("a", 1_769_868_300).unwrap();
        assert_eq!(q.limits("a").unwrap().rests_until, Some(1_769_868_300));
        q.clear_rest("a").unwrap();
        assert_eq!(q.limits("a").unwrap().rests_until, None);
    }

    #[test]
    fn a_late_result_is_dropped() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        let first = claim(&mut q).unwrap();
        assert!(mark(&mut q, first.attempt));
        assert!(!mark(&mut q, first.attempt));
        q.after_interruption(id, first.attempt, None).unwrap();
        let second = claim(&mut q).unwrap();
        assert_eq!(second.n, 2);
        assert!(q.finish(&first, &ending(NeedsYou)).is_err());
        assert!(q.renew(&first).is_err());
        assert_eq!(q.task(id).unwrap().state, Running);

        q.db.execute("UPDATE attempts SET lease_until = 0", [])
            .unwrap();
        assert!(q.finish(&second, &ending(NeedsYou)).is_err());
        assert!(q.unfinished().unwrap()[0].lease_over);
        q.renew(&second).unwrap();
        q.finish(&second, &ending(NeedsYou)).unwrap();
        assert!(q.unfinished().unwrap().is_empty());
    }

    #[test]
    fn a_crash_during_recovery_is_seen_again() {
        let (_home, mut q) = open();
        add(&mut q, "a", "'a'", 2);
        let c = claim(&mut q).unwrap();
        mark(&mut q, c.attempt);
        assert!(q.unfinished().unwrap()[0].marked);
    }

    #[test]
    fn forbidden_changes_change_nothing() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        for to in [Running, Review, Merged, Rejected, NeedsYou] {
            assert!(q.decide(id, to, None).is_err());
        }
        assert_eq!(q.task(id).unwrap().state, Queued);
        assert_eq!(q.events(id).unwrap().len(), 1);

        let c = claim(&mut q).unwrap();
        assert!(q.step(&c, Merged).is_err(), "only the user merges");
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.decide(id, Merged, None).unwrap();
        assert!(q.decide(id, Queued, None).is_err());
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["added", "running", "checking", "review", "merged"]);
    }

    #[test]
    fn proposed_work_starts_only_by_the_user() {
        assert!(Proposed.can_become(Queued, By::User));
        assert!(!Proposed.can_become(Queued, By::Conyard));
        assert!(!NeedsYou.can_become(Queued, By::Conyard));
        assert!(!Proposed.can_become(Running, By::Conyard));
    }

    #[test]
    fn renew_tells_a_lost_claim_from_an_unreachable_database() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        let c = claim(&mut q).unwrap();
        q.db.execute_batch("PRAGMA query_only = true").unwrap();
        assert!(matches!(q.renew(&c), Err(RenewError::Unavailable(_))));
        q.db.execute_batch("PRAGMA query_only = false").unwrap();
        assert!(q.renew(&c).is_ok());
        q.decide(id, Cancelled, None).unwrap();
        assert!(matches!(q.renew(&c), Err(RenewError::Lost(_))));
    }

    #[test]
    fn cancelling_takes_the_task_from_its_attempt() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        let c = claim(&mut q).unwrap();
        q.decide(id, Cancelled, None).unwrap();
        assert!(q.renew(&c).is_err());
        assert!(q.finish(&c, &ending(Review)).is_err());
    }

    #[test]
    fn three_interruptions_ask_the_user() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        for _ in 0..3 {
            let c = claim(&mut q).unwrap();
            q.finish(&c, &ending(Queued)).unwrap();
        }
        assert_eq!(q.task(id).unwrap().state, NeedsYou);
        q.decide(id, Queued, None).unwrap();
        assert_eq!(claim(&mut q).unwrap().n, 4);
    }

    #[test]
    fn only_five_pull_requests_wait() {
        let (_home, mut q) = open();
        let mut ids = Vec::new();
        for n in 0..6 {
            let key = format!("t{n}");
            ids.push(add(&mut q, &key, &format!("'{key}'"), 2));
            assert!(q.reserve(ids[n], "b", "c").is_err(), "it is not proven yet");
            let c = claim_number(&mut q, ids[n]);
            q.step(&c, Checking).unwrap();
            q.finish(&c, &ending(Review)).unwrap();
        }
        for id in &ids[..5] {
            q.reserve(*id, "b", "c").unwrap();
        }
        assert!(q.reserve(ids[5], "b", "c").unwrap_err().contains("5 pull"));
        // Repeating a step gives the same place back.
        assert_eq!(q.reserve(ids[0], "other", "other").unwrap().branch, "b");
        q.decide(ids[0], Merged, None).unwrap();
        q.reserve(ids[5], "b", "c").unwrap();
    }

    #[test]
    fn the_room_question_and_reserve_use_the_same_limit() {
        let (_home, mut q) = open();
        let mut ids = Vec::new();
        for n in 0..6 {
            let key = format!("t{n}");
            ids.push(add(&mut q, &key, &format!("'{key}'"), 2));
            let c = claim_number(&mut q, ids[n]);
            q.step(&c, Checking).unwrap();
            q.finish(&c, &ending(Review)).unwrap();
        }
        for id in &ids[..5] {
            q.reserve(*id, "b", "c").unwrap();
        }
        assert_eq!(
            q.has_room(ids[5]).unwrap_err(),
            q.reserve(ids[5], "b", "c").unwrap_err()
        );
        q.decide(ids[0], Merged, None).unwrap();
        assert!(q.has_room(ids[5]).is_ok());
        q.reserve(ids[5], "b", "c").unwrap();
        assert!(q.has_room(ids[5]).is_err());
    }

    /// A queue whose settings let only two results of a project wait.
    fn open_for_two() -> (tempfile::TempDir, Queue) {
        let home = tempfile::tempdir().unwrap();
        let settings = home.path().join("settings.toml");
        fs::write(settings, "[work]\nresults_waiting = 2\n").unwrap();
        let queue = Queue::open(home.path()).unwrap();
        (home, queue)
    }

    /// Adds a task to a project and gives its number.
    fn add_to(q: &mut Queue, project: &str, key: &str) -> i64 {
        let new = New {
            project: Path::new(project),
            source: "test",
            source_key: key,
            contract: &contract(&format!("'{key}'")),
            worker: None,
            priority: 2,
        };
        q.add(&new).unwrap().0
    }

    fn prove(q: &mut Queue, c: &Claim) {
        q.step(c, Checking).unwrap();
        q.finish(c, &ending(Review)).unwrap();
    }

    #[test]
    fn a_full_project_starts_nothing_new_until_a_result_is_decided() {
        let (_home, mut q) = open_for_two();
        let ids: Vec<i64> = (0..4)
            .map(|n| add_to(&mut q, "/p", &format!("{n}")))
            .collect();
        let first = claim(&mut q).unwrap();
        prove(&mut q, &first);
        // One place is free. The result has no pull request yet and counts already.
        let second = claim(&mut q).unwrap();
        prove(&mut q, &second);
        assert!(claim(&mut q).is_none());
        // Another project has its own places.
        let other = add_to(&mut q, "/q", "0");
        assert_eq!(claim(&mut q).unwrap().task.id, other);
        // A pull request changes nothing, a merge gives the place back.
        q.reserve(ids[0], "b", "c").unwrap();
        assert!(claim(&mut q).is_none());
        q.decide(ids[0], Merged, None).unwrap();
        assert_eq!(claim(&mut q).unwrap().task.id, ids[2]);
        // A running task takes no place, so one more may start beside it.
        assert_eq!(claim(&mut q).unwrap().task.id, ids[3]);
    }

    #[test]
    fn a_task_named_by_number_starts_in_a_full_project() {
        let (_home, mut q) = open_for_two();
        let ids: Vec<i64> = (0..3)
            .map(|n| add_to(&mut q, "/p", &format!("{n}")))
            .collect();
        for _ in 0..2 {
            let c = claim(&mut q).unwrap();
            prove(&mut q, &c);
        }
        assert!(claim(&mut q).is_none());
        assert_eq!(claim_number(&mut q, ids[2]).task.id, ids[2]);
    }

    #[test]
    fn results_without_a_pull_request_do_not_keep_each_other_from_one() {
        let (_home, mut q) = open_for_two();
        let ids: Vec<i64> = (0..3)
            .map(|n| add_to(&mut q, "/p", &format!("{n}")))
            .collect();
        // Three tasks ran at once, so one more is proven than may wait.
        let claims: Vec<Claim> = (0..3).map(|_| claim(&mut q).unwrap()).collect();
        for c in &claims {
            prove(&mut q, c);
        }
        // Another project does not take their places.
        let other = add_to(&mut q, "/q", "0");
        let c = claim(&mut q).unwrap();
        prove(&mut q, &c);
        q.reserve(other, "b", "c").unwrap();
        for id in &ids[..2] {
            q.has_room(*id).unwrap();
            q.reserve(*id, "b", "c").unwrap();
        }
        assert!(q.has_room(ids[2]).is_err());
        q.decide(ids[0], Merged, None).unwrap();
        q.reserve(ids[2], "b", "c").unwrap();
    }

    #[test]
    fn a_task_that_cannot_start_does_not_block_others() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 0);
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        assert!(
            q.claim(None, &owner, |_| Err(Blocked::Ask("no project".into())))
                .is_err()
        );
        assert_eq!(
            Blocked::from("no project".to_string()),
            Blocked::Ask("no project".into())
        );
        let task = q.task(id).unwrap();
        assert_eq!(
            (task.state, task.reason.as_deref()),
            (NeedsYou, Some("no project"))
        );
    }

    #[test]
    fn a_task_left_for_later_waits_and_does_not_block_the_next_one() {
        let (_home, mut q) = open();
        let first = add(&mut q, "first", "'a'", 0);
        let behind = add(&mut q, "behind", "'b'", 1);
        let until = now() + 60;
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        assert!(
            q.claim(None, &owner, |t| {
                if t.id == first {
                    Err(Blocked::Later("busy".into(), until))
                } else {
                    Ok(("w".into(), "sha".into()))
                }
            })
            .unwrap()
            .is_none()
        );
        let task = q.task(first).unwrap();
        assert_eq!(task.state, Queued);
        assert_eq!(task.reason.as_deref(), Some("busy"));
        assert_eq!(task.not_before, Some(until));
        assert!(q.attempts(first).unwrap().is_empty());
        let postponed: Vec<_> = q
            .events(first)
            .unwrap()
            .into_iter()
            .filter(|e| e.1 == "postponed")
            .collect();
        assert_eq!(postponed.len(), 1);
        assert_eq!(postponed[0].2, "busy");

        // It waits for its time, and the next call claims the task behind it.
        assert_eq!(claim(&mut q).unwrap().task.id, behind);
        q.db.execute(
            "UPDATE tasks SET not_before = ?1 WHERE id = ?2",
            params![now() - 1, first],
        )
        .unwrap();
        assert_eq!(claim(&mut q).unwrap().task.id, first);
        let task = q.task(first).unwrap();
        assert_eq!(task.state, Running);
        assert_eq!(task.reason, None);
        assert_eq!(task.not_before, None);
    }

    #[test]
    fn a_newer_user_version_is_detected_but_an_equal_one_is_not() {
        let (home, q) = open();
        assert!(!q.from_newer().unwrap());
        // Another Conyard may have migrated the file while this connection was open.
        let db = Connection::open(home.path().join("conyard.db")).unwrap();
        db.pragma_update(None, "user_version", MIGRATIONS.len() as i64)
            .unwrap();
        assert!(!q.from_newer().unwrap(), "the same version is not newer");
        db.pragma_update(None, "user_version", MIGRATIONS.len() as i64 + 1)
            .unwrap();
        assert!(q.from_newer().unwrap(), "a newer version was not seen");
    }

    #[test]
    fn opening_an_up_to_date_database_does_not_wait_for_a_writer() {
        let (home, mut q) = open();
        add(&mut q, "k", "'a'", 0);
        drop(q);

        let blocker = Connection::open(home.path().join("conyard.db")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();

        let start = Instant::now();
        let mut q = Queue::open(home.path()).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "opening waited for the writer"
        );
        assert!(!q.from_newer().unwrap());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "reading the version waited for the writer"
        );

        blocker.execute_batch("ROLLBACK").unwrap();
        let start = Instant::now();
        assert_eq!(claim(&mut q).unwrap().task.id, 1);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "claiming waited after the writer finished"
        );
    }

    #[test]
    fn copies_of_the_database_are_only_for_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("new");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        drop(Queue::open(&home).unwrap());
        assert_eq!(mode(&home), 0o700);

        let old = home.join("conyard-backup-v1-1.db");
        let other = home.join("notes.db");
        for file in [&old, &other] {
            fs::write(file, "x").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
        }
        drop(Queue::open(&home).unwrap());
        assert_eq!(mode(&old), 0o600, "corrected without an upgrade");
        let mut db = Connection::open(home.join("conyard.db")).unwrap();
        assert!(private_copy(&db, &old).is_err());
        assert_eq!(fs::read_to_string(&old).unwrap(), "x");
        let mut steps = MIGRATIONS.to_vec();
        steps.push("CREATE TABLE one_more (id INTEGER);");
        migrate(&mut db, &steps, &home).unwrap();
        let copies: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .map(|f| f.unwrap().path())
            .filter(|p| p.to_string_lossy().contains("conyard-backup-"))
            .collect();
        assert_eq!(copies.len(), 2);
        assert!(copies.iter().all(|c| mode(c) == 0o600));
        assert_eq!(mode(&other), 0o644);
        assert!(
            !fs::read_dir(&home).unwrap().any(|f| f
                .unwrap()
                .path()
                .extension()
                .is_some_and(|e| e == "new"))
        );
        // The new copy is a whole database and no empty file.
        let copy = copies.iter().find(|c| **c != old).unwrap();
        let tasks: i64 = Connection::open(copy)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tasks, 0);
    }

    #[test]
    fn a_migration_makes_a_backup_first() {
        let (home, q) = open();
        drop(q);
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        let mut steps = MIGRATIONS.to_vec();
        steps.push("CREATE TABLE more (id INTEGER)");
        migrate(&mut db, &steps, home.path()).unwrap();
        let backup = format!("backup-v{}", MIGRATIONS.len());
        let backups = fs::read_dir(home.path())
            .unwrap()
            .flatten()
            .filter(|f| f.file_name().to_string_lossy().contains(&backup))
            .count();
        assert_eq!(backups, 1);
        drop(db);
        assert!(
            Queue::open(home.path()).is_err(),
            "it is from a newer version"
        );
    }

    #[test]
    fn the_third_migration_adds_review_columns() {
        let (_home, q) = open();
        let columns: Vec<String> =
            q.db.prepare("PRAGMA table_info(publications)")
                .unwrap()
                .query_map([], |r| r.get(1))
                .unwrap()
                .map(|c| c.unwrap())
                .collect();
        assert!(columns.contains(&"review".to_string()));
        assert!(columns.contains(&"reviewers".to_string()));
    }

    #[test]
    fn the_fourth_migration_makes_provider_keys() {
        let (_home, q) = open();
        let columns: Vec<String> =
            q.db.prepare("PRAGMA table_info(provider_keys)")
                .unwrap()
                .query_map([], |r| r.get(1))
                .unwrap()
                .map(|c| c.unwrap())
                .collect();
        for name in ["name", "provider", "last4", "created_at", "replaced_at"] {
            assert!(columns.contains(&name.to_string()), "{name}");
        }
        let unique: i64 =
            q.db.query_row(
                "SELECT COUNT(*) FROM pragma_index_list('provider_keys')
                 WHERE \"unique\" = 1 AND origin = 'u'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unique, 1);
    }

    #[test]
    fn a_review_is_recorded_once_per_change_and_never_merges_the_task() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.reserve(id, "b", "c").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();

        let alice = Reviewer {
            login: "alice".into(),
            said: Review::Approved.name().into(),
        };
        q.record_review(id, Some(Review::Approved), std::slice::from_ref(&alice))
            .unwrap();
        let summary = q.summaries().unwrap().remove(0);
        assert_eq!(summary.review, Some(Review::Approved));
        assert_eq!(summary.reviewers, vec![alice.clone()]);
        assert_eq!(q.task(id).unwrap().state, Review, "only GitHub decides");

        // Asking again with the same answer writes nothing.
        q.record_review(id, Some(Review::Approved), &[alice])
            .unwrap();
        assert_eq!(
            q.events(id)
                .unwrap()
                .into_iter()
                .filter(|e| e.1 == "reviewed")
                .count(),
            1
        );

        let bob = Reviewer {
            login: "bob".into(),
            said: Review::Changes.name().into(),
        };
        q.record_review(id, Some(Review::Changes), std::slice::from_ref(&bob))
            .unwrap();
        assert_eq!(q.task(id).unwrap().state, Review);
        let reviewed: Vec<_> = q
            .events(id)
            .unwrap()
            .into_iter()
            .filter(|e| e.1 == "reviewed")
            .collect();
        assert_eq!(reviewed.len(), 2);
        assert_eq!(reviewed[1].2, "changes");
        let summary = q.summaries().unwrap().remove(0);
        assert_eq!(summary.review, Some(Review::Changes));
        assert_eq!(summary.reviewers, vec![bob]);
    }

    #[test]
    fn a_code_review_waits_for_the_pull_request_and_is_read_once() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.reserve(id, "b", "c").unwrap();
        assert_eq!(q.summaries().unwrap()[0].code_review, None);

        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();
        assert_eq!(
            q.summaries().unwrap()[0].code_review,
            Some(CodeReview::Waiting)
        );

        q.record_code_review(id, "c", Some(3)).unwrap();
        assert_eq!(
            q.summaries().unwrap()[0].code_review,
            Some(CodeReview::Read(Some(3)))
        );
        let reviewed: Vec<_> = q
            .events(id)
            .unwrap()
            .into_iter()
            .filter(|e| e.1 == "reviewed")
            .collect();
        assert_eq!(reviewed.len(), 1);
        assert_eq!(reviewed[0].2, "3 findings");

        // The same record twice writes no second event.
        q.record_code_review(id, "c", Some(3)).unwrap();
        assert_eq!(
            q.events(id)
                .unwrap()
                .into_iter()
                .filter(|e| e.1 == "reviewed")
                .count(),
            1
        );
    }

    #[test]
    fn a_code_review_without_findings_is_read_and_an_older_commit_waits() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.reserve(id, "b", "c").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();

        q.record_code_review(id, "old", None).unwrap();
        assert_eq!(
            q.summaries().unwrap()[0].code_review,
            Some(CodeReview::Waiting),
            "the review read an older commit"
        );
        let last = q.events(id).unwrap().pop().unwrap();
        assert_eq!((last.1.as_str(), last.2.as_str()), ("reviewed", "read"));

        q.record_code_review(id, "c", None).unwrap();
        assert_eq!(
            q.summaries().unwrap()[0].code_review,
            Some(CodeReview::Read(None))
        );
        let last = q.events(id).unwrap().pop().unwrap();
        assert_eq!((last.1.as_str(), last.2.as_str()), ("reviewed", "read"));
    }

    #[test]
    fn a_code_review_belongs_to_the_newest_commit_of_the_pull_request() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        assert!(q.record_newest_commit(id, "fix").is_err());
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.reserve(id, "b", "c").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();
        q.record_code_review(id, "c", Some(1)).unwrap();

        // Somebody pushed a fix: the old review says nothing about it.
        q.record_newest_commit(id, "fix").unwrap();
        assert_eq!(
            q.summaries().unwrap()[0].code_review,
            Some(CodeReview::Waiting)
        );
        q.record_code_review(id, "fix", Some(0)).unwrap();
        assert_eq!(
            q.summaries().unwrap()[0].code_review,
            Some(CodeReview::Read(Some(0)))
        );
        // The published commit still names our own pull request.
        assert_eq!(q.publication(id).unwrap().unwrap().commit, "c");
    }

    #[test]
    fn the_cards_can_be_read_before_the_database_was_upgraded() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..11], home.path()).unwrap();
        db.execute_batch(
            "INSERT INTO projects (path) VALUES ('/p');
             INSERT INTO tasks (project_id, source, source_key, contract_json, state, priority, created_at)
             VALUES (1, 'test', 'old', '{}', 'review', 0, 1);
             INSERT INTO publications (task_id, branch, commit_sha, pr_url)
             VALUES (1, 'b', 'c', 'https://github.com/o/r/pull/7');",
        )
        .unwrap();
        drop(db);
        let q = Queue::open_read_only(home.path()).unwrap();
        let cards = q.summaries().unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].code_review, Some(CodeReview::Waiting));
    }

    #[test]
    fn upgrading_an_older_database_adds_code_review_columns() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..11], home.path()).unwrap();
        db.execute_batch(
            "INSERT INTO projects (path) VALUES ('/p');
             INSERT INTO tasks (project_id, source, source_key, contract_json, state, priority, created_at)
             VALUES (1, 'test', 'old', '{}', 'review', 0, 1);
             INSERT INTO publications (task_id, branch, commit_sha, pr_url, review)
             VALUES (1, 'b', 'c', 'https://github.com/o/r/pull/7', 'approved');",
        )
        .unwrap();
        migrate(&mut db, &MIGRATIONS, home.path()).unwrap();
        drop(db);

        let mut q = Queue::open(home.path()).unwrap();
        let summary = q.summaries().unwrap().remove(0);
        assert_eq!(summary.review, Some(Review::Approved));
        assert_eq!(summary.code_review, Some(CodeReview::Waiting));
        q.record_code_review(1, "c", Some(2)).unwrap();
        assert_eq!(
            q.summaries().unwrap()[0].code_review,
            Some(CodeReview::Read(Some(2)))
        );
    }

    #[test]
    fn a_postponed_task_waits_until_its_time_and_then_starts() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 0);
        let c = claim(&mut q).unwrap();
        q.postpone(&c, "cooling down", now() + 60, None, None, None, true)
            .unwrap();

        let task = q.task(id).unwrap();
        assert_eq!(task.state, Queued);
        assert_eq!(task.reason.as_deref(), Some("cooling down"));
        assert!(task.not_before.unwrap() > now());
        let attempts = q.attempts(id).unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].stop_reason.as_deref(), Some("cooling down"));
        assert!(attempts[0].ended_at.is_some());
        let state: String =
            q.db.query_row(
                "SELECT state FROM attempts WHERE id = ?1",
                [c.attempt],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "ended");
        let kinds: Vec<_> = q.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert!(kinds.contains(&"postponed".to_string()));

        assert!(claim(&mut q).is_none(), "its time has not come yet");
        q.db.execute(
            "UPDATE tasks SET not_before = ?1 WHERE id = ?2",
            params![now() - 1, id],
        )
        .unwrap();
        assert_eq!(claim(&mut q).unwrap().task.id, id);
        let task = q.task(id).unwrap();
        assert_eq!(task.state, Running);
        assert_eq!(task.reason, None);
        assert_eq!(task.not_before, None);
    }

    #[test]
    fn a_postponed_attempt_keeps_its_token_numbers_and_session() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 0);
        let c = claim(&mut q).unwrap();
        q.postpone(
            &c,
            "cooling down",
            now() + 60,
            Some(12),
            Some(34),
            Some("sess-1"),
            true,
        )
        .unwrap();

        let attempts = q.attempts(id).unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!((attempts[0].tokens_in, attempts[0].tokens_out), (12, 34));
        let session: Option<String> =
            q.db.query_row(
                "SELECT session_id FROM attempts WHERE id = ?1",
                [c.attempt],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(session.as_deref(), Some("sess-1"));
    }

    #[test]
    fn a_postponed_attempt_without_numbers_keeps_unknown() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 0);
        let c = claim(&mut q).unwrap();
        q.postpone(&c, "cooling down", now() + 60, None, None, None, true)
            .unwrap();

        let attempts = q.attempts(id).unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!((attempts[0].tokens_in, attempts[0].tokens_out), (0, 0));
        let session: Option<String> =
            q.db.query_row(
                "SELECT session_id FROM attempts WHERE id = ?1",
                [c.attempt],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(session, None);
    }

    #[test]
    fn a_postponed_task_does_not_block_the_one_behind_it() {
        let (_home, mut q) = open();
        let first = add(&mut q, "first", "'a'", 0);
        let behind = add(&mut q, "behind", "'b'", 1);
        let c = claim(&mut q).unwrap();
        assert_eq!(c.task.id, first);
        q.postpone(&c, "cooling down", now() + 60, None, None, None, true)
            .unwrap();

        // `first` is skipped, so `behind` runs although it has lower priority.
        let c = claim(&mut q).unwrap();
        assert_eq!(c.task.id, behind);
        // The user can start the postponed task by number at once.
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        let c = q
            .claim(Some(first), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        assert_eq!(c.task.id, first);
        let task = q.task(first).unwrap();
        assert_eq!(task.reason, None);
        assert_eq!(task.not_before, None);
    }

    #[test]
    fn a_late_postponement_is_refused() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 0);
        let first = claim(&mut q).unwrap();
        mark(&mut q, first.attempt);
        q.after_interruption(id, first.attempt, None).unwrap();
        let second = claim(&mut q).unwrap();
        assert_eq!(second.n, 2);

        assert!(
            q.postpone(&first, "too late", now() + 60, None, None, None, true)
                .is_err()
        );
        assert_eq!(q.task(id).unwrap().state, Running);
        assert_eq!(q.task(id).unwrap().not_before, None);
        assert_eq!(
            q.events(id)
                .unwrap()
                .into_iter()
                .filter(|e| e.1 == "postponed")
                .count(),
            0
        );
    }

    #[test]
    fn postponements_count_since_added_retried_or_proven() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 0);
        let postpone = |q: &mut Queue| {
            let c = claim(q).unwrap();
            q.postpone(&c, "cooling down", now() - 1, None, None, None, true)
                .unwrap();
        };
        assert_eq!(q.postponements(id).unwrap(), 0);
        postpone(&mut q);
        assert_eq!(q.postponements(id).unwrap(), 1);
        postpone(&mut q);
        assert_eq!(q.postponements(id).unwrap(), 2);

        // A user retry forgets the earlier postponements.
        let c = claim(&mut q).unwrap();
        q.finish(&c, &ending(NeedsYou)).unwrap();
        q.decide(id, Queued, None).unwrap();
        assert_eq!(q.postponements(id).unwrap(), 0);

        postpone(&mut q);
        assert_eq!(q.postponements(id).unwrap(), 1);
        // A proven result forgets them too.
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        assert_eq!(q.postponements(id).unwrap(), 0);
    }

    #[test]
    fn a_pause_that_does_not_count_leaves_postponements_as_it_was() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 0);
        let c = claim(&mut q).unwrap();
        q.postpone(&c, "lost", now() - 1, None, None, None, true)
            .unwrap();
        let c = claim(&mut q).unwrap();
        q.postpone(&c, "resting", now() + 60, None, None, None, false)
            .unwrap();
        assert_eq!(q.postponements(id).unwrap(), 1, "neither one more nor none");
        let last = q.events(id).unwrap().pop().unwrap();
        assert_eq!((last.1.as_str(), last.2.as_str()), ("limited", "resting"));
    }

    #[test]
    fn switching_a_worker_on_wakes_its_waiting_tasks_and_those_without_a_worker() {
        let (_home, mut q) = open();
        let named = add_worker(&mut q, "named", "'a'", 0, Some("w"));
        let any = add(&mut q, "any", "'b'", 1);
        let tasks = [named, any];
        for &id in &tasks {
            let c = claim_number(&mut q, id);
            q.postpone(&c, "cooling down", now() + 60, None, None, None, true)
                .unwrap();
            assert_eq!(q.postponements(id).unwrap(), 1);
        }
        let before = tasks.map(|id| q.events(id).unwrap().len());

        assert_eq!(q.wake("w").unwrap(), 2);
        for (id, n) in tasks.into_iter().zip(before) {
            let task = q.task(id).unwrap();
            assert_eq!(task.state, Queued);
            assert_eq!(task.reason, None);
            assert_eq!(task.not_before, None);
            let events = q.timeline(id).unwrap();
            assert_eq!(events.len(), n + 1);
            assert_eq!(
                (events[n].1, events[n].2.as_str(), events[n].3.as_str()),
                (None, "woken", "w was switched on")
            );
            assert_eq!(q.postponements(id).unwrap(), 1);
        }

        let after = tasks.map(|id| q.events(id).unwrap().len());
        assert_eq!(q.wake("w").unwrap(), 0, "a second call wakes none");
        for (id, n) in tasks.into_iter().zip(after) {
            assert_eq!(q.events(id).unwrap().len(), n);
        }
        assert_eq!(
            claim(&mut q).unwrap().task.id,
            named,
            "the woken task starts at once"
        );
    }

    #[test]
    fn waking_leaves_other_workers_untimed_tasks_and_review_alone() {
        let (_home, mut q) = open();
        let other = add_worker(&mut q, "other", "'a'", 0, Some("other"));
        let untimed = add_worker(&mut q, "untimed", "'b'", 1, Some("w"));
        let review = add_worker(&mut q, "review", "'c'", 2, Some("w"));
        let c = claim_number(&mut q, other);
        q.postpone(&c, "cooling down", now() + 60, None, None, None, true)
            .unwrap();
        q.db.execute(
            "UPDATE tasks SET reason = 'cooling down' WHERE id = ?1",
            [untimed],
        )
        .unwrap();
        let c = claim_number(&mut q, review);
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.db.execute(
            "UPDATE tasks SET reason = 'waiting', not_before = ?1 WHERE id = ?2",
            params![now() + 60, review],
        )
        .unwrap();

        let tasks = [other, untimed, review];
        let before: Vec<_> = tasks
            .iter()
            .map(|id| {
                let t = q.task(*id).unwrap();
                (
                    t.state,
                    t.reason,
                    t.not_before,
                    q.events(*id).unwrap().len(),
                )
            })
            .collect();
        assert_eq!(q.wake("w").unwrap(), 0);
        for (id, expected) in tasks.into_iter().zip(before) {
            let t = q.task(id).unwrap();
            assert_eq!(
                (t.state, t.reason, t.not_before),
                (expected.0, expected.1, expected.2)
            );
            assert_eq!(q.events(id).unwrap().len(), expected.3);
        }
        assert_eq!(q.postponements(other).unwrap(), 1);
    }

    #[test]
    fn the_fifth_migration_adds_not_before_empty_for_existing_tasks() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..4], home.path()).unwrap();
        db.execute_batch(
            "INSERT INTO projects (path) VALUES ('/p');
             INSERT INTO tasks (project_id, source, source_key, contract_json, state, priority, created_at)
             VALUES (1, 'test', 'old', '{}', 'queued', 0, 1);",
        )
        .unwrap();
        migrate(&mut db, &MIGRATIONS, home.path()).unwrap();
        let columns: Vec<String> = db
            .prepare("PRAGMA table_info(tasks)")
            .unwrap()
            .query_map([], |r| r.get(1))
            .unwrap()
            .map(|c| c.unwrap())
            .collect();
        assert!(columns.contains(&"not_before".to_string()));
        let before: Option<i64> = db
            .query_row(
                "SELECT not_before FROM tasks WHERE source_key = 'old'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(before, None);
        drop(db);
        assert!(Queue::open(home.path()).is_ok());
    }

    #[test]
    fn the_sixth_migration_adds_labels_empty_for_existing_tasks() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..5], home.path()).unwrap();
        db.execute_batch(
            "INSERT INTO projects (path) VALUES ('/p');
             INSERT INTO tasks (project_id, source, source_key, contract_json, state, priority, created_at)
             VALUES (1, 'test', 'old', '{\"kind\":\"code\"}', 'queued', 0, 1);",
        )
        .unwrap();
        migrate(&mut db, &MIGRATIONS, home.path()).unwrap();
        let columns: Vec<String> = db
            .prepare("PRAGMA table_info(tasks)")
            .unwrap()
            .query_map([], |r| r.get(1))
            .unwrap()
            .map(|c| c.unwrap())
            .collect();
        assert!(columns.contains(&"labels".to_string()));
        let raw: String = db
            .query_row(
                "SELECT labels FROM tasks WHERE source_key = 'old'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw, "[]");
        drop(db);
        let q = Queue::open(home.path()).unwrap();
        assert!(q.task(1).unwrap().labels.is_empty());
        assert!(q.summaries().unwrap()[0].labels.is_empty());
    }

    #[test]
    fn labels_are_saved_and_read_on_a_task_and_its_summary() {
        let (_home, mut q) = open();
        let id = add(&mut q, "a", "'a'", 2);
        assert!(q.task(id).unwrap().labels.is_empty());
        assert!(q.summaries().unwrap()[0].labels.is_empty());

        q.set_labels(id, &["bug".into(), "P1".into()]).unwrap();
        assert_eq!(q.task(id).unwrap().labels, ["bug", "P1"]);
        assert_eq!(q.summaries().unwrap()[0].labels, ["bug", "P1"]);

        // Adding the same issue again replaces the earlier labels.
        q.set_labels(id, &["P0".into()]).unwrap();
        assert_eq!(q.task(id).unwrap().labels, ["P0"]);
        assert_eq!(q.summaries().unwrap()[0].labels, ["P0"]);
        assert!(q.set_labels(999, &[]).is_err());
    }

    #[test]
    fn attempts_touching_lists_running_and_ended_attempts_of_a_span() {
        let (_home, mut q) = open();
        let task = add(&mut q, "a", "'a'", 2);
        let c = claim(&mut q).unwrap();
        let now = now();
        // A running attempt has not ended, so a span that lies ahead of its
        // start still counts it.
        let ahead = q.attempts_touching(now + 60, now + 120).unwrap();
        assert_eq!(ahead.len(), 1);
        assert_eq!(ahead[0].task, task);
        assert_eq!(ahead[0].n, 1);
        assert_eq!(ahead[0].worker, "w");
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        // The ended attempt still touches the span that covers its end.
        assert_eq!(q.attempts_touching(now - 60, now + 60).unwrap().len(), 1);
        // A span wholly after the end holds nothing.
        assert!(q.attempts_touching(now + 60, now + 120).unwrap().is_empty());
        // A span wholly before the start holds nothing.
        assert!(
            q.attempts_touching(now - 7200, now - 3600)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn provider_left_is_saved_replaced_and_left_alone_on_an_empty_report() {
        let (_home, q) = open();
        let first = usage::Left {
            requests: Some(9),
            requests_limit: Some(10),
            tokens: Some(500),
            tokens_limit: Some(1000),
            resets_at: Some(1700),
        };
        assert!(q.known_left().unwrap().is_empty());
        q.remember_left("a", &usage::Left::default(), 10).unwrap();
        assert!(q.known_left().unwrap().is_empty());
        q.remember_left("a", &first, 100).unwrap();
        assert_eq!(q.known_left().unwrap(), [("a".into(), first.clone(), 100)]);
        q.remember_left("a", &usage::Left::default(), 200).unwrap();
        assert_eq!(q.known_left().unwrap(), [("a".into(), first, 100)]);
        let next = usage::Left {
            requests: Some(3),
            ..Default::default()
        };
        q.remember_left("a", &next, 300).unwrap();
        assert_eq!(q.known_left().unwrap(), [("a".into(), next, 300)]);
    }

    #[test]
    fn known_left_sorts_providers() {
        let (_home, q) = open();
        let b = usage::Left {
            requests: Some(2),
            ..Default::default()
        };
        let a = usage::Left {
            tokens: Some(40),
            ..Default::default()
        };
        q.remember_left("b", &b, 20).unwrap();
        q.remember_left("a", &a, 10).unwrap();
        assert_eq!(
            q.known_left().unwrap(),
            [("a".into(), a, 10), ("b".into(), b, 20)]
        );
    }

    #[test]
    fn the_name_of_a_copy_holds_its_version_time_and_process() {
        let (first, second) = (
            backup_path(Path::new("/h"), 4),
            backup_path(Path::new("/h"), 4),
        );
        assert_ne!(first, second);
        let name = first.file_name().unwrap().to_str().unwrap().to_string();
        let parts: Vec<&str> = name.trim_end_matches(".db").split('-').collect();
        assert_eq!(parts[..3], ["conyard", "backup", "v4"]);
        assert!(now() - parts[3].parse::<i64>().unwrap() < 60, "{name}");
        assert_eq!(parts[4], std::process::id().to_string());
    }

    #[test]
    fn four_programs_can_open_the_same_older_database_at_once() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        for _ in 0..3 {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("conyard.db");
            let mut db = Connection::open(&path).unwrap();
            db.busy_timeout(Duration::from_secs(10)).unwrap();
            db.pragma_update(None, "journal_mode", "WAL").unwrap();
            migrate(&mut db, &MIGRATIONS[..4], home.path()).unwrap();
            drop(db);

            let barrier = Arc::new(Barrier::new(4));
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    let home = home.path().to_path_buf();
                    let barrier = barrier.clone();
                    thread::spawn(move || {
                        barrier.wait();
                        Queue::open(&home)
                    })
                })
                .collect();
            for (i, handle) in handles.into_iter().enumerate() {
                handle
                    .join()
                    .unwrap()
                    .unwrap_or_else(|e| panic!("open {i} failed: {e}"));
            }

            let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let version: i64 = db
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(version, MIGRATIONS.len() as i64);
            // Any step running twice would fail on a duplicate column or table.
            let tables: i64 = db
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table'
                     AND name IN ('provider_keys', 'provider_left', 'worker_limits', 'ideas')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tables, 4, "the later migrations ran once");
            let columns: i64 = db
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('tasks')
                     WHERE name IN ('not_before', 'labels')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(columns, 2);
            drop(db);

            let backups: Vec<_> = fs::read_dir(home.path())
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("conyard-backup-v4-")
                })
                .collect();
            assert!(backups.len() <= 4, "each program makes at most one copy");
            let old_copies = backups
                .iter()
                .filter(|p| {
                    let copy =
                        Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
                    let v: i64 = copy
                        .pragma_query_value(None, "user_version", |r| r.get(0))
                        .unwrap();
                    v == 4
                })
                .count();
            assert!(old_copies >= 1, "no copy of the old version is left");
        }
    }

    /// Marks an attempt with the lease it has right now.
    fn mark(q: &mut Queue, attempt: i64) -> bool {
        let found = q.unfinished().unwrap();
        let lease = found
            .iter()
            .find(|u| u.attempt == attempt)
            .map_or(0, |u| u.lease_until);
        q.mark_interrupted(attempt, lease).unwrap()
    }

    #[test]
    fn an_attempt_renewed_after_the_look_is_not_marked() {
        let (_home, mut q) = open();
        add(&mut q, "a", "'a'", 0);
        let c = claim(&mut q).unwrap();
        q.db.execute("UPDATE attempts SET lease_until = 5", [])
            .unwrap();
        let seen = q.unfinished().unwrap().remove(0);
        assert!(seen.lease_over && seen.lease_until == 5);
        q.renew(&c).unwrap();
        assert!(!q.mark_interrupted(c.attempt, seen.lease_until).unwrap());
        q.step(&c, Checking).unwrap();
        assert!(mark(&mut q, c.attempt));
    }

    #[test]
    fn a_broken_commit_can_be_written_replaced_and_cleared() {
        let (_home, q) = open();
        assert_eq!(q.broken("/p", "aaa").unwrap(), None);
        q.clear_broken("/p", "aaa", 0).unwrap();

        q.set_broken("/p", "aaa", "checks failed").unwrap();
        let got = q.broken("/p", "aaa").unwrap().unwrap();
        assert_eq!(
            (got.project.as_str(), got.commit.as_str(), got.why.as_str()),
            ("/p", "aaa", "checks failed")
        );
        assert!(now() - got.at < 60, "at is a Unix second");
        assert_eq!(q.broken("/p", "bbb").unwrap(), None);

        q.set_broken("/p", "aaa", &"x".repeat(700)).unwrap();
        let all = q.all_broken().unwrap();
        assert_eq!(all.len(), 1, "the row was replaced");
        assert_eq!(all[0].why.chars().count(), 600);

        q.clear_broken("/p", "aaa", 0).unwrap();
        assert_eq!(q.all_broken().unwrap(), []);
    }

    #[test]
    fn a_passed_commit_never_removes_what_was_found_meanwhile_for_another() {
        let (_home, q) = open();
        q.set_broken("/p", "old", "from before").unwrap();
        q.db.execute("UPDATE broken_bases SET at = 100", [])
            .unwrap();
        // A check of another commit begins at 200 and passes; meanwhile somebody finds `new`.
        q.set_broken("/p", "new", "found meanwhile").unwrap();
        q.clear_broken("/p", "passed", 200).unwrap();
        assert_eq!(q.broken("/p", "old").unwrap(), None);
        assert!(q.broken("/p", "new").unwrap().is_some());

        // A late answer about an older commit does not hide the newer one either.
        q.set_broken("/p", "old", "late").unwrap();
        assert!(q.broken("/p", "new").unwrap().is_some());
        assert_eq!(
            q.all_broken().unwrap().len(),
            1,
            "one line for each project"
        );
    }

    #[test]
    fn broken_commits_are_kept_per_project() {
        let (_home, q) = open();
        q.set_broken("/p", "same", "p checks").unwrap();
        q.set_broken("/other", "same", "other checks").unwrap();
        assert_eq!(q.broken("/missing", "same").unwrap(), None);
        let all = q.all_broken().unwrap();
        assert_eq!(
            all.iter().map(|b| b.project.as_str()).collect::<Vec<_>>(),
            ["/other", "/p"]
        );
        q.clear_broken("/p", "same", now() + 1).unwrap();
        assert_eq!(
            q.broken("/other", "same").unwrap().unwrap().why,
            "other checks"
        );
        assert_eq!(q.all_broken().unwrap().len(), 1);
    }

    #[test]
    fn broken_bases_can_be_read_before_the_database_was_upgraded() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..12], home.path()).unwrap();
        db.execute_batch(
            "INSERT INTO projects (path) VALUES ('/p');
             INSERT INTO tasks (project_id, source, source_key, contract_json, state, priority, created_at)
             VALUES (1, 'test', 'old', '{}', 'queued', 0, 1);",
        )
        .unwrap();
        drop(db);
        let q = Queue::open_read_only(home.path()).unwrap();
        assert_eq!(q.broken("/p", "c").unwrap(), None);
        assert_eq!(q.all_broken().unwrap(), []);
    }

    #[test]
    fn upgrading_a_version_12_database_adds_broken_bases_and_keeps_its_tasks() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..12], home.path()).unwrap();
        db.execute("INSERT INTO projects (path) VALUES ('/p')", [])
            .unwrap();
        db.execute(
            "INSERT INTO tasks (project_id, source, source_key, contract_json, state, priority, created_at)
             VALUES (1, 'test', 'old', ?1, 'queued', 0, 1);",
            params![serde_json::to_string(&contract("'a'")).unwrap()],
        )
        .unwrap();
        drop(db);

        let mut q = Queue::open(home.path()).unwrap();
        assert_eq!(q.tasks().unwrap().len(), 1);
        assert_eq!(claim(&mut q).unwrap().task.id, 1);
        q.set_broken("/p", "c0ffee", "cargo test failed").unwrap();
        let got = q.broken("/p", "c0ffee").unwrap().unwrap();
        assert_eq!(
            (got.project.as_str(), got.commit.as_str(), got.why.as_str()),
            ("/p", "c0ffee", "cargo test failed")
        );
        assert!(now() - got.at < 60);
        assert_eq!(q.all_broken().unwrap().len(), 1);
    }

    fn published(q: &mut Queue) -> i64 {
        let id = add(q, "a", "'a'", 2);
        let c = claim(q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.reserve(id, "b", "c").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();
        id
    }

    fn reading() -> Reading {
        Reading {
            by: "w".into(),
            since: 100,
            pid: 42,
            started: "2026-01-01".into(),
        }
    }

    #[test]
    fn a_reading_is_started_shown_and_ended_without_events_or_state_change() {
        let (_home, mut q) = open();
        let id = published(&mut q);
        let events = q.events(id).unwrap().len();
        assert!(q.start_reading(id + 1, "c", &reading()).is_err());
        // A place is reserved, but there is no pull request yet.
        let reserved = add(&mut q, "b", "'b'", 2);
        let c = claim(&mut q).unwrap();
        q.step(&c, Checking).unwrap();
        q.finish(&c, &ending(Review)).unwrap();
        q.reserve(reserved, "b2", "c2").unwrap();
        assert!(q.start_reading(reserved, "c2", &reading()).is_err());
        q.start_reading(id, "c", &reading()).unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, Some(reading()));
        assert_eq!(q.events(id).unwrap().len(), events);
        assert_eq!(q.task(id).unwrap().state, Review);

        let other = Reading {
            by: "other".into(),
            ..reading()
        };
        q.start_reading(id, "c", &other).unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, Some(other));

        q.end_reading(id, "old").unwrap();
        assert!(q.summaries().unwrap()[0].reading.is_some());
        q.end_reading(id, "c").unwrap();
        q.end_reading(id, "c").unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, None);
        assert_eq!(q.events(id).unwrap().len(), events);
        assert_eq!(q.task(id).unwrap().state, Review);
    }

    #[test]
    fn a_new_commit_hides_the_reading_and_end_reading_only_clears_its_own_commit() {
        let (_home, mut q) = open();
        let id = published(&mut q);
        q.start_reading(id, "c", &reading()).unwrap();
        q.record_newest_commit(id, "fix").unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, None);
        q.end_reading(id, "fix").unwrap();
        let by: Option<String> =
            q.db.query_row(
                "SELECT reading_by FROM publications WHERE task_id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(by.as_deref(), Some("w"), "another commit did not clear it");
        q.end_reading(id, "c").unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, None);
        q.start_reading(id, "fix", &reading()).unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, Some(reading()));
    }

    #[test]
    fn recording_a_code_review_clears_the_reading_of_that_commit() {
        let (_home, mut q) = open();
        let id = published(&mut q);
        let events = q.events(id).unwrap().len();
        q.start_reading(id, "c", &reading()).unwrap();
        q.record_code_review(id, "other", None).unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, Some(reading()));
        q.record_code_review(id, "c", Some(2)).unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, None);
        assert_eq!(
            q.summaries().unwrap()[0].code_review,
            Some(CodeReview::Read(Some(2)))
        );
        assert_eq!(q.events(id).unwrap().len(), events + 2);
        // The same result once more writes no event, but the reading is over all the same.
        q.start_reading(id, "c", &reading()).unwrap();
        q.record_code_review(id, "c", Some(2)).unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, None);
        assert_eq!(q.events(id).unwrap().len(), events + 2);
    }

    #[test]
    fn a_reason_of_anyway_is_one_event_that_changes_no_state() {
        let (_home, mut q) = open();
        let id = add(&mut q, "140", "'src/a.rs'", 1);
        let before = q.task(id).unwrap();
        q.added_anyway(id, "it is on another branch").unwrap();
        let events = q.events(id).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1].2, "it is on another branch",
            "the reason stands in the history"
        );
        let after = q.task(id).unwrap();
        assert_eq!(after.state, before.state, "the state stays");
        assert_eq!(after.reason, before.reason, "the reason stays");
    }

    #[test]
    fn a_long_reason_of_anyway_is_cut_and_loses_its_control_characters() {
        let (_home, mut q) = open();
        let id = add(&mut q, "141", "'src/a.rs'", 1);
        let long: String = "x".repeat(600);
        q.added_anyway(id, &format!("  {long}\u{7}\r  ")).unwrap();
        let data = q.events(id).unwrap().last().unwrap().2.clone();
        assert_eq!(data.chars().count(), 500);
        assert!(!data.chars().any(char::is_control), "{data:?}");
    }

    #[test]
    fn the_lines_of_a_reason_of_anyway_do_not_run_together() {
        let (_home, mut q) = open();
        let id = add(&mut q, "142", "'src/a.rs'", 1);
        q.added_anyway(id, "line one\r\nline two\tend\n").unwrap();
        assert_eq!(
            q.events(id).unwrap().last().unwrap().2,
            "line one line two end"
        );
    }

    #[test]
    fn an_unknown_task_has_no_reason_of_anyway_and_writes_nothing() {
        let (_home, mut q) = open();
        let err = q.added_anyway(999, "why not").unwrap_err();
        assert!(err.contains("999"), "{err}");
        assert_eq!(q.events(999).unwrap().len(), 0);
        assert!(q.tasks().unwrap().is_empty());
    }

    #[test]
    fn upgrading_a_version_13_database_adds_reading_columns_and_keeps_its_rows() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..13], home.path()).unwrap();
        db.execute_batch(
            "INSERT INTO projects (path) VALUES ('/p');
             INSERT INTO tasks (project_id, source, source_key, contract_json, state, priority, created_at)
             VALUES (1, 'test', 'old', '{}', 'review', 0, 1);
             INSERT INTO publications (task_id, branch, commit_sha, pr_url)
             VALUES (1, 'b', 'c', 'https://github.com/o/r/pull/7');",
        )
        .unwrap();
        drop(db);
        let old = Queue::open_read_only(home.path()).unwrap();
        assert_eq!(old.summaries().unwrap()[0].reading, None);
        drop(old);

        let mut q = Queue::open(home.path()).unwrap();
        assert_eq!(q.summaries().unwrap().len(), 1);
        assert_eq!(q.summaries().unwrap()[0].reading, None);
        q.start_reading(1, "c", &reading()).unwrap();
        assert_eq!(q.summaries().unwrap()[0].reading, Some(reading()));
    }
}
