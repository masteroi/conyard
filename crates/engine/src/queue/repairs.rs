//! Sending a published result back to work together with the proof that GitHub rejected it.

use super::{Queue, State, event, now, state, text, version};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

/// The version of the database that brought the table `repairs`.
const SINCE: i64 = 17;
/// Letters of the check output that are kept.
const OUTPUT: usize = 8_000;
/// How many failing names, and letters of each name, are kept.
const NAMES: usize = 20;
const NAME: usize = 200;

/// Why a published commit has to be repaired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proof {
    pub check: String,
    pub link: Option<String>,
    pub failing: Vec<String>,
    pub output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repair {
    /// The round of the new repair.
    Started(i64),
    /// This commit has a repair already.
    Known,
    /// The task has reached its limit of repairs.
    Limit,
}

impl Queue {
    /// Sends the newest commit of a published result back to work with `proof`, once for that
    /// commit. All of it happens in one write transaction, because several programs may look
    /// at the same time.
    pub fn start_repair(
        &mut self,
        id: i64,
        commit: &str,
        proof: &Proof,
        most: i64,
    ) -> Result<Repair, String> {
        let proof = Proof {
            check: proof.check.clone(),
            link: proof.link.clone(),
            failing: proof
                .failing
                .iter()
                .take(NAMES)
                .map(|name| name.chars().take(NAME).collect())
                .collect(),
            output: tail(&proof.output, OUTPUT),
        };
        let json =
            serde_json::to_string(&proof).map_err(|e| format!("cannot keep a repair: {e}"))?;
        let tx = self.write()?;
        let newest: Option<String> = tx
            .query_row(
                "SELECT COALESCE(newest_commit, commit_sha) FROM publications
                 WHERE task_id = ?1 AND pr_url IS NOT NULL",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(text)?;
        let Some(newest) = newest else {
            return Err(format!("task {id} has no pull request yet"));
        };
        if newest != commit {
            return Err(format!("commit {commit} is not newest for {id}"));
        }
        let known: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM repairs WHERE task_id = ?1 AND commit_sha = ?2)",
                params![id, commit],
                |r| r.get(0),
            )
            .map_err(text)?;
        if known {
            return Ok(Repair::Known);
        }
        let (count, round): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(round), 0) + 1
                 FROM repairs WHERE task_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(text)?;
        if count >= most {
            return Ok(Repair::Limit);
        }
        if state(&tx, id)? != State::Review {
            return Err(format!("task {id} is not in review"));
        }
        tx.execute(
            "INSERT INTO repairs (task_id, round, commit_sha, proof, at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, round, commit, json, now()],
        )
        .map_err(text)?;
        let why = format!("repair {round}: {} failed on GitHub", proof.check);
        // `can_become` allows no way from review back to queued; this one carries its proof.
        tx.execute(
            "UPDATE tasks SET state = 'queued', reason = ?1, not_before = NULL WHERE id = ?2",
            params![why, id],
        )
        .map_err(text)?;
        event(&tx, id, None, "repair", &why)?;
        tx.commit().map_err(text)?;
        Ok(Repair::Started(round))
    }

    /// Keeps why a person has to look at the failed checks of a result in review. The task stays
    /// in review, and the history gets each reason once.
    pub fn repair_asks(&mut self, id: i64, why: &str) -> Result<(), String> {
        let tx = self.write()?;
        let changed = tx
            .execute(
                "UPDATE tasks SET reason = ?1
                 WHERE id = ?2 AND state = 'review' AND reason IS NOT ?1",
                params![why, id],
            )
            .map_err(text)?;
        if changed > 0 {
            event(&tx, id, None, "no_repair", why)?;
        }
        tx.commit().map_err(text)
    }

    /// Forgets that reason, because the checks passed or the pull request has another commit.
    pub fn repair_settled(&mut self, id: i64) -> Result<(), String> {
        let tx = self.write()?;
        tx.execute(
            "UPDATE tasks SET reason = NULL
             WHERE id = ?1 AND state = 'review' AND reason IS NOT NULL",
            [id],
        )
        .map_err(text)?;
        tx.commit().map_err(text)
    }

    /// The newest repair of the task, while its commit is still the newest commit of the pull
    /// request. None in a database from before repairs existed.
    pub fn repair(&self, id: i64) -> Result<Option<(i64, String, Proof)>, String> {
        if version(&self.db)? < SINCE {
            return Ok(None);
        }
        let row: Option<(i64, String, String)> = self
            .db
            .query_row(
                "SELECT r.round, r.commit_sha, r.proof FROM repairs r
                 JOIN publications p ON p.task_id = r.task_id
                 WHERE r.task_id = ?1 AND r.commit_sha = COALESCE(p.newest_commit, p.commit_sha)
                 ORDER BY r.id DESC LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(text)?;
        let Some((round, commit, json)) = row else {
            return Ok(None);
        };
        let proof: Proof = serde_json::from_str(&json)
            .map_err(|e| format!("a kept repair is not readable: {e}"))?;
        Ok(Some((round, commit, proof)))
    }

    /// The commit that a proven repair goes on top of, until its new commit is recorded. None
    /// also after a failed repair: its `review` event has a reason.
    pub fn repaired(&self, id: i64) -> Result<Option<String>, String> {
        if version(&self.db)? < SINCE {
            return Ok(None);
        }
        // Compared with our own last commit and not with the newest one of the pull request: a
        // look at GitHub may already have seen the new commit before it is recorded here.
        self.db
            .query_row(
                "SELECT r.commit_sha FROM repairs r
                 JOIN publications p ON p.task_id = r.task_id AND p.commit_sha = r.commit_sha
                 WHERE r.task_id = ?1 AND p.pr_url IS NOT NULL
                   AND (SELECT MAX(id) FROM events WHERE task_id = ?1 AND kind = 'review'
                          AND attempt_id IS NOT NULL AND data = '')
                     > (SELECT MAX(id) FROM events WHERE task_id = ?1 AND kind = 'repair')
                 ORDER BY r.id DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(text)
    }

    /// Records a proven repair as the newest commit of the pull request, in one write
    /// transaction. Refuses without a change when the newest commit is neither `old` nor `new`.
    pub fn record_repaired(&mut self, id: i64, old: &str, new: &str) -> Result<(), String> {
        let tx = self.write()?;
        let newest: Option<String> = tx
            .query_row(
                "SELECT COALESCE(newest_commit, commit_sha) FROM publications
                 WHERE task_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(text)?;
        // A look at GitHub may have seen the new commit first.
        if newest.as_deref() != Some(old) && newest.as_deref() != Some(new) {
            return Err(format!("commit {old} is not newest for {id}"));
        }
        tx.execute(
            "UPDATE publications SET commit_sha = ?1, newest_commit = ?1 WHERE task_id = ?2",
            params![new, id],
        )
        .map_err(text)?;
        event(&tx, id, None, "repaired", new)?;
        tx.commit().map_err(text)
    }
}

/// Whether this task was sent back to work once. It then has a pull request and a proven patch.
/// In review its newest patch counts as proven, so no other attempt may store one.
pub(super) fn has_repair(tx: &Transaction, id: i64) -> Result<bool, String> {
    if version(tx)? < SINCE {
        return Ok(false);
    }
    tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM repairs WHERE task_id = ?1)",
        [id],
        |r| r.get(0),
    )
    .map_err(text)
}

/// Deletes the repairs of a task that is added again. Its `repair` events stay, so the history
/// still shows them. Does nothing in a database older than `SINCE`.
pub(super) fn forget(tx: &Transaction, id: i64) -> Result<(), String> {
    if version(tx)? < SINCE {
        return Ok(());
    }
    tx.execute("DELETE FROM repairs WHERE task_id = ?1", [id])
        .map_err(text)?;
    Ok(())
}

fn tail(long: &str, most: usize) -> String {
    let skip = long.chars().count().saturating_sub(most);
    long.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        super::{Blocked, Claim, Ending, MIGRATIONS, NAMES as STATE_NAMES, New, Owner, migrate},
        *,
    };
    use crate::intake::Contract;
    use rusqlite::Connection;
    use std::path::Path;

    fn open() -> (tempfile::TempDir, Queue) {
        let home = tempfile::tempdir().unwrap();
        let queue = Queue::open(home.path()).unwrap();
        (home, queue)
    }

    fn add(q: &mut Queue, key: &str) -> i64 {
        let contract =
            Contract::parse("goal='g'\ndone_when='d'\nkind='code'\npaths=['a']").unwrap();
        let new = New {
            project: Path::new("/p"),
            source: "test",
            source_key: key,
            contract: &contract,
            worker: None,
            priority: 0,
        };
        q.add(&new).unwrap().0
    }

    fn to_review(q: &Queue, id: i64) {
        q.db.execute("UPDATE tasks SET state = 'review' WHERE id = ?1", [id])
            .unwrap();
    }

    fn published(q: &mut Queue, key: &str, commit: &str) -> i64 {
        let id = add(q, key);
        to_review(q, id);
        q.reserve(id, "b", commit).unwrap();
        q.record_pull_request(id, &format!("https://github.com/o/r/pull/{id}"))
            .unwrap();
        id
    }

    fn proof(check: &str) -> Proof {
        Proof {
            check: check.into(),
            link: None,
            failing: Vec::new(),
            output: "out".into(),
        }
    }

    fn count(q: &Queue) -> i64 {
        q.db.query_row("SELECT COUNT(*) FROM repairs", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_started_repair_has_its_round_state_and_event() {
        let (_home, mut q) = open();
        let id = published(&mut q, "p", "c");
        let before = q.events(id).unwrap().len();
        let p = proof("ci/test");
        assert_eq!(q.start_repair(id, "c", &p, 3), Ok(Repair::Started(1)));
        assert_eq!(count(&q), 1);
        let at: i64 =
            q.db.query_row("SELECT at FROM repairs", [], |r| r.get(0))
                .unwrap();
        assert!(at > 0);
        let task = q.task(id).unwrap();
        assert_eq!(task.state, State::Queued);
        assert_eq!(
            task.reason.as_deref(),
            Some("repair 1: ci/test failed on GitHub")
        );
        let events = q.events(id).unwrap();
        assert_eq!(events.len(), before + 1);
        assert_eq!(
            (
                events.last().unwrap().1.as_str(),
                events.last().unwrap().2.as_str()
            ),
            ("repair", "repair 1: ci/test failed on GitHub")
        );
        assert_eq!(q.repair(id).unwrap(), Some((1, "c".into(), p)));
    }

    #[test]
    fn the_same_commit_twice_is_known_without_a_change() {
        let (_home, mut q) = open();
        let id = published(&mut q, "p", "c");
        assert_eq!(
            q.start_repair(id, "c", &proof("ci"), 3),
            Ok(Repair::Started(1))
        );
        let events = q.events(id).unwrap();
        let task = q.task(id).unwrap();
        assert_eq!(
            q.start_repair(id, "c", &proof("other"), 3),
            Ok(Repair::Known)
        );
        assert_eq!(q.events(id).unwrap(), events);
        assert_eq!(q.task(id).unwrap().reason, task.reason);
        assert_eq!(count(&q), 1);
    }

    #[test]
    fn a_newer_commit_ends_the_repair_of_the_old_one() {
        let (_home, mut q) = open();
        let id = published(&mut q, "p", "c");
        q.start_repair(id, "c", &proof("ci"), 3).unwrap();
        assert!(q.repair(id).unwrap().is_some());
        q.record_newest_commit(id, "c2").unwrap();
        assert_eq!(q.repair(id).unwrap(), None);
        // It is kept, so the old commit still counts as known work.
        assert_eq!(count(&q), 1);
    }

    #[test]
    fn no_more_than_most_repairs() {
        let (_home, mut q) = open();
        let id = published(&mut q, "p", "c");
        assert_eq!(
            q.start_repair(id, "c", &proof("ci"), 1),
            Ok(Repair::Started(1))
        );
        q.record_newest_commit(id, "c2").unwrap();
        let events = q.events(id).unwrap();
        assert_eq!(q.start_repair(id, "c2", &proof("ci"), 1), Ok(Repair::Limit));
        assert_eq!(q.events(id).unwrap(), events);
        assert_eq!(q.task(id).unwrap().state, State::Queued);
        assert_eq!(count(&q), 1);
    }

    #[test]
    fn a_wrong_commit_or_no_pull_request_changes_nothing() {
        let (_home, mut q) = open();
        let id = published(&mut q, "p", "c");
        let events = q.events(id).unwrap();
        assert!(q.start_repair(id, "other", &proof("ci"), 3).is_err());
        assert_eq!(q.events(id).unwrap(), events);
        assert_eq!(q.task(id).unwrap().state, State::Review);
        assert_eq!(count(&q), 0);

        let without = add(&mut q, "without");
        to_review(&q, without);
        q.reserve(without, "b", "c").unwrap();
        let events = q.events(without).unwrap();
        assert!(q.start_repair(without, "c", &proof("ci"), 3).is_err());
        assert_eq!(q.events(without).unwrap(), events);
        assert_eq!(q.task(without).unwrap().state, State::Review);
        assert_eq!(count(&q), 0);
    }

    #[test]
    fn every_other_state_refuses_without_a_change() {
        let (_home, mut q) = open();
        for (i, (state, name)) in STATE_NAMES.iter().enumerate() {
            if *state == State::Review {
                continue;
            }
            let id = add(&mut q, &format!("s{i}"));
            q.db.execute(
                "UPDATE tasks SET state = ?1 WHERE id = ?2",
                params![name, id],
            )
            .unwrap();
            q.db.execute(
                "INSERT INTO publications (task_id, branch, commit_sha, pr_url)
                 VALUES (?1, 'b', 'c', 'u')",
                [id],
            )
            .unwrap();
            let events = q.events(id).unwrap().len();
            assert!(q.start_repair(id, "c", &proof("ci"), 3).is_err(), "{name}");
            assert_eq!(q.events(id).unwrap().len(), events, "{name}");
            assert_eq!(q.task(id).unwrap().state, *state, "{name}");
        }
        assert_eq!(count(&q), 0);
    }

    #[test]
    fn long_output_and_failing_names_are_cut() {
        let (_home, mut q) = open();
        let id = published(&mut q, "p", "c");
        let p = Proof {
            check: "ci".into(),
            link: Some("https://example.test/build".into()),
            failing: (0..25)
                .map(|n| format!("{n}-{}", "x".repeat(300)))
                .collect(),
            output: format!("{}TAIL", "é".repeat(9_000)),
        };
        assert_eq!(q.start_repair(id, "c", &p, 3), Ok(Repair::Started(1)));
        let (_, _, kept) = q.repair(id).unwrap().unwrap();
        assert_eq!(kept.output, format!("{}TAIL", "é".repeat(OUTPUT - 4)));
        assert_eq!(kept.failing.len(), NAMES);
        assert!(kept.failing.iter().all(|n| n.chars().count() <= NAME));
        assert_eq!(kept.failing[0], format!("0-{}", "x".repeat(NAME - 2)));
        assert_eq!(kept.link, p.link);
    }

    #[test]
    fn an_old_database_without_the_table_gives_none() {
        let home = tempfile::tempdir().unwrap();
        let mut db = Connection::open(home.path().join("conyard.db")).unwrap();
        migrate(&mut db, &MIGRATIONS[..16], home.path()).unwrap();
        db.execute_batch(
            "INSERT INTO projects (path) VALUES ('/p');
             INSERT INTO tasks (id, project_id, source, source_key, contract_json, state,
                                priority, created_at)
             VALUES (1, 1, 'test', 'old', '{}', 'review', 0, 1);
             INSERT INTO publications (task_id, branch, commit_sha, pr_url)
             VALUES (1, 'b', 'c', 'u');",
        )
        .unwrap();
        drop(db);
        let old = Queue::open_read_only(home.path()).unwrap();
        assert_eq!(old.repair(1).unwrap(), None);
        drop(old);

        let mut q = Queue::open(home.path()).unwrap();
        assert_eq!(q.repair(1).unwrap(), None);
        assert_eq!(
            q.start_repair(1, "c", &proof("ci"), 3),
            Ok(Repair::Started(1))
        );
    }

    /// Claims one named task through the queue and moves it to `checking`.
    fn claim_to_checking(q: &mut Queue, id: i64) -> Claim {
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        let c = q
            .claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        q.step(&c, State::Checking).unwrap();
        c
    }

    /// Finishes an attempt with the given end state and reason.
    fn ending(state: State, reason: &str) -> Ending<'_> {
        Ending {
            state,
            reason: Some(reason),
            session: None,
            patch: None,
            tokens_in: 1,
            tokens_out: 2,
        }
    }

    /// Publishes a task using the queue's own state changes, not a direct update.
    fn real_published(q: &mut Queue, key: &str, commit: &str) -> i64 {
        let id = add(q, key);
        let c = claim_to_checking(q, id);
        q.finish(
            &c,
            &Ending {
                state: State::Review,
                reason: None,
                session: None,
                patch: None,
                tokens_in: 1,
                tokens_out: 2,
            },
        )
        .unwrap();
        q.reserve(id, "b", commit).unwrap();
        q.record_pull_request(id, &format!("https://github.com/o/r/pull/{id}"))
            .unwrap();
        id
    }

    #[test]
    fn a_failed_repair_goes_back_to_review_with_its_reason() {
        let (_home, mut q) = open();
        let id = real_published(&mut q, "p", "c");
        assert_eq!(
            q.start_repair(id, "c", &proof("ci/test"), 3),
            Ok(Repair::Started(1))
        );

        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &ending(State::NeedsYou, "checks still fail"))
            .unwrap();

        let task = q.task(id).unwrap();
        assert_eq!(task.state, State::Review);
        assert_eq!(task.reason.as_deref(), Some("checks still fail"));
        let (stop_reason, attempt_state): (String, String) =
            q.db.query_row(
                "SELECT stop_reason, state FROM attempts WHERE id = ?1",
                [c.attempt],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stop_reason, "checks still fail");
        assert_eq!(attempt_state, "ended");
        let last = q.timeline(id).unwrap().pop().unwrap();
        assert_eq!(last.2, "review");
        assert_eq!(last.3, "checks still fail");
        assert_eq!(last.1, Some(c.n));

        q.decide(id, State::Merged, None).unwrap();
        assert_eq!(q.task(id).unwrap().state, State::Merged);
    }

    #[test]
    fn a_repair_that_fails_before_any_check_ends_in_review() {
        let (_home, mut q) = open();
        let id = real_published(&mut q, "p", "c");
        q.start_repair(id, "c", &proof("ci/test"), 3).unwrap();
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        let c = q
            .claim(Some(id), &owner, |_| Ok(("w".into(), "sha".into())))
            .unwrap()
            .unwrap();
        q.finish(&c, &ending(State::NeedsYou, "the agent gave up"))
            .unwrap();
        let task = q.task(id).unwrap();
        assert_eq!(task.state, State::Review);
        assert_eq!(task.reason.as_deref(), Some("the agent gave up"));
        let open: i64 =
            q.db.query_row(
                "SELECT COUNT(*) FROM attempts WHERE ended_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open, 0);
        let last = q.timeline(id).unwrap().pop().unwrap();
        assert_eq!((last.1, last.2.as_str()), (Some(c.n), "review"));
    }

    #[test]
    fn the_patch_of_a_failed_repair_never_counts_as_proven() {
        let (_home, mut q) = open();
        let id = add(&mut q, "p");
        let c = claim_to_checking(&mut q, id);
        let with = |state, patch| Ending {
            patch: Some(patch),
            ..ending(state, "r")
        };
        q.finish(&c, &with(State::Review, "proven.patch")).unwrap();
        q.reserve(id, "b", "c").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();

        q.start_repair(id, "c", &proof("ci"), 3).unwrap();
        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &with(State::NeedsYou, "broken.patch"))
            .unwrap();
        assert_eq!(q.patch(id).unwrap().as_deref(), Some("proven.patch"));

        q.record_newest_commit(id, "c2").unwrap();
        q.start_repair(id, "c2", &proof("ci"), 3).unwrap();
        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &with(State::Review, "better.patch")).unwrap();
        assert_eq!(q.patch(id).unwrap().as_deref(), Some("better.patch"));
    }

    #[test]
    fn a_failed_repair_stays_watched_when_a_newer_commit_came() {
        let (_home, mut q) = open();
        let id = real_published(&mut q, "p", "c");
        q.start_repair(id, "c", &proof("ci"), 3).unwrap();
        let c = claim_to_checking(&mut q, id);
        q.record_newest_commit(id, "c2").unwrap();
        q.finish(&c, &ending(State::NeedsYou, "checks still fail"))
            .unwrap();
        assert_eq!(q.task(id).unwrap().state, State::Review);
    }

    #[test]
    fn an_interrupted_or_crashed_repair_leaves_no_unproven_patch() {
        let (_home, mut q) = open();
        let id = add(&mut q, "p");
        let c = claim_to_checking(&mut q, id);
        let with = |state, patch| Ending {
            patch: Some(patch),
            ..ending(state, "r")
        };
        q.finish(&c, &with(State::Review, "proven.patch")).unwrap();
        q.reserve(id, "b", "c").unwrap();
        q.record_pull_request(id, "https://github.com/o/r/pull/7")
            .unwrap();
        q.start_repair(id, "c", &proof("ci"), 3).unwrap();

        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &with(State::Queued, "told.patch")).unwrap();
        assert_eq!(q.patch(id).unwrap().as_deref(), Some("proven.patch"));

        let c = claim_to_checking(&mut q, id);
        q.after_interruption(id, c.attempt, Some("crashed.patch"))
            .unwrap();
        assert_eq!(q.patch(id).unwrap().as_deref(), Some("proven.patch"));
        assert_eq!(q.task(id).unwrap().state, State::Queued);
    }

    #[test]
    fn a_repair_that_is_interrupted_too_often_goes_back_to_review() {
        let (_home, mut q) = open();
        let id = real_published(&mut q, "p", "c");
        q.start_repair(id, "c", &proof("ci"), 3).unwrap();
        for _ in 0..3 {
            assert_eq!(q.task(id).unwrap().state, State::Queued);
            let c = claim_to_checking(&mut q, id);
            q.finish(&c, &ending(State::Queued, "stopped")).unwrap();
        }
        let task = q.task(id).unwrap();
        assert_eq!(task.state, State::Review);
        assert!(task.reason.unwrap().contains("interrupted 3 times"));
    }

    #[test]
    fn a_repair_that_cannot_start_goes_back_to_review() {
        let (_home, mut q) = open();
        let id = real_published(&mut q, "p", "c");
        q.start_repair(id, "c", &proof("ci"), 3).unwrap();
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        let asked = q.claim(Some(id), &owner, |_| Err(Blocked::Ask("no worker".into())));
        assert!(asked.is_err());
        let task = q.task(id).unwrap();
        assert_eq!(task.state, State::Review);
        assert_eq!(task.reason.as_deref(), Some("no worker"));
    }

    #[test]
    fn a_successful_repair_ends_in_review() {
        let (_home, mut q) = open();
        let id = real_published(&mut q, "p", "c");
        assert_eq!(
            q.start_repair(id, "c", &proof("ci/test"), 3),
            Ok(Repair::Started(1))
        );

        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &ending(State::Review, "fixed the check"))
            .unwrap();

        let task = q.task(id).unwrap();
        assert_eq!(task.state, State::Review);
        assert_eq!(task.reason.as_deref(), Some("fixed the check"));
        let last = q.timeline(id).unwrap().pop().unwrap();
        assert_eq!(last.2, "review");
        assert_eq!(last.3, "fixed the check");
        assert_eq!(last.1, Some(c.n));
    }

    #[test]
    fn a_task_without_a_repair_still_needs_you() {
        let (_home, mut q) = open();
        let id = add(&mut q, "plain");
        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &ending(State::NeedsYou, "no worker available"))
            .unwrap();

        let task = q.task(id).unwrap();
        assert_eq!(task.state, State::NeedsYou);
        assert_eq!(task.reason.as_deref(), Some("no worker available"));
        let last = q.timeline(id).unwrap().pop().unwrap();
        assert_eq!(last.2, "needs_you");
        assert_eq!(last.3, "no worker available");
        assert_eq!(last.1, Some(c.n));
        assert_eq!(q.repair(id).unwrap(), None);
    }

    #[test]
    fn an_interrupted_repair_is_queued_with_its_proof() {
        let (_home, mut q) = open();
        let id = real_published(&mut q, "p", "c");
        let p = proof("ci/test");
        assert_eq!(q.start_repair(id, "c", &p, 3), Ok(Repair::Started(1)));

        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &ending(State::Queued, "worker stopped"))
            .unwrap();

        let task = q.task(id).unwrap();
        assert_eq!(task.state, State::Queued);
        assert_eq!(task.reason.as_deref(), Some("interrupted"));
        let events = q.events(id).unwrap();
        let last = events.last().unwrap();
        assert_eq!(last.1, "queued");
        assert_eq!(last.2, "interrupted");
        assert_eq!(q.repair(id).unwrap(), Some((1, "c".into(), p)));

        // The same repair can be claimed again and still watches the pull request.
        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &ending(State::NeedsYou, "checks still fail"))
            .unwrap();
        assert_eq!(q.task(id).unwrap().state, State::Review);
    }

    fn add_from(q: &mut Queue, key: &str, source: &str) -> (i64, bool) {
        let contract =
            Contract::parse("goal='g'\ndone_when='d'\nkind='code'\npaths=['a']").unwrap();
        let new = New {
            project: Path::new("/p"),
            source,
            source_key: key,
            contract: &contract,
            worker: None,
            priority: 0,
        };
        q.add(&new).unwrap()
    }

    fn has(q: &mut Queue, id: i64) -> bool {
        let tx = q.db.transaction().unwrap();
        let found = has_repair(&tx, id).unwrap();
        tx.commit().unwrap();
        found
    }

    fn republish(q: &mut Queue, id: i64, commit: &str) {
        to_review(q, id);
        q.reserve(id, "b", commit).unwrap();
        q.record_pull_request(id, &format!("https://github.com/o/r/pull/{id}"))
            .unwrap();
    }

    #[test]
    fn adding_a_cancelled_task_again_starts_without_its_earlier_repair() {
        let (_home, mut q) = open();
        let id = published(&mut q, "p", "c");
        assert_eq!(
            q.start_repair(id, "c", &proof("ci"), 3),
            Ok(Repair::Started(1))
        );
        assert!(has(&mut q, id));
        assert!(q.repair(id).unwrap().is_some());
        q.decide(id, State::Cancelled, None).unwrap();

        assert_eq!(add_from(&mut q, "p", "test"), (id, true));
        assert!(!has(&mut q, id));
        assert_eq!(q.repair(id).unwrap(), None);
        assert_eq!(count(&q), 0);
        assert!(q.events(id).unwrap().iter().any(|e| e.1 == "repair"));

        // The same commit can be repaired again once there is a new publication.
        republish(&mut q, id, "c");
        assert_eq!(
            q.start_repair(id, "c", &proof("ci"), 1),
            Ok(Repair::Started(1))
        );
        assert!(has(&mut q, id));
    }

    #[test]
    fn adding_a_rejected_github_task_again_starts_without_its_earlier_repair() {
        let (_home, mut q) = open();
        let id = add_from(&mut q, "10", "github").0;
        republish(&mut q, id, "c");
        assert_eq!(
            q.start_repair(id, "c", &proof("ci"), 3),
            Ok(Repair::Started(1))
        );
        assert!(has(&mut q, id));
        // A failed repair goes back to review, where the user can reject the task.
        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &ending(State::NeedsYou, "checks still fail"))
            .unwrap();
        q.decide(id, State::Rejected, Some("wrong approach"))
            .unwrap();

        assert_eq!(add_from(&mut q, "10", "github"), (id, true));
        assert!(!has(&mut q, id));
        assert_eq!(q.repair(id).unwrap(), None);
        assert_eq!(count(&q), 0);
        assert!(q.events(id).unwrap().iter().any(|e| e.1 == "repair"));

        republish(&mut q, id, "c");
        assert_eq!(
            q.start_repair(id, "c", &proof("ci"), 1),
            Ok(Repair::Started(1))
        );
        assert!(has(&mut q, id));
    }

    #[test]
    fn adding_a_cancelled_task_again_leaves_another_tasks_repair() {
        let (_home, mut q) = open();
        let first = published(&mut q, "first", "c");
        let other = published(&mut q, "other", "c2");
        q.start_repair(first, "c", &proof("ci"), 3).unwrap();
        q.start_repair(other, "c2", &proof("ci"), 3).unwrap();

        q.decide(first, State::Cancelled, None).unwrap();
        assert_eq!(add_from(&mut q, "first", "test"), (first, true));

        assert!(!has(&mut q, first));
        assert!(has(&mut q, other));
        assert!(q.repair(other).unwrap().is_some());
        assert_eq!(count(&q), 1);
    }

    #[test]
    fn adding_a_task_again_without_cancelling_or_rejecting_keeps_its_repair() {
        let (_home, mut q) = open();
        let id = published(&mut q, "p", "c");
        q.start_repair(id, "c", &proof("ci"), 3).unwrap();
        assert_eq!(add_from(&mut q, "p", "test"), (id, false));
        assert!(has(&mut q, id));
        assert!(q.repair(id).unwrap().is_some());

        let issue = add_from(&mut q, "10", "github").0;
        republish(&mut q, issue, "g");
        q.start_repair(issue, "g", &proof("ci"), 3).unwrap();
        let c = claim_to_checking(&mut q, issue);
        q.finish(&c, &ending(State::NeedsYou, "checks still fail"))
            .unwrap();
        let events = q.events(issue).unwrap();
        assert_eq!(add_from(&mut q, "10", "github"), (issue, false));
        assert_eq!(q.events(issue).unwrap(), events);
        assert!(has(&mut q, issue));
        assert!(q.repair(issue).unwrap().is_some());
    }

    #[test]
    fn repaired_waits_for_a_proven_repair_and_not_a_failed_one() {
        let (_home, mut q) = open();
        let id = real_published(&mut q, "p", "c");
        // The review of the first result is older than any repair.
        assert_eq!(q.repaired(id), Ok(None));

        q.start_repair(id, "c", &proof("ci/test"), 3).unwrap();
        assert_eq!(q.repaired(id), Ok(None));

        let c = claim_to_checking(&mut q, id);
        q.finish(&c, &ending(State::NeedsYou, "checks still fail"))
            .unwrap();
        assert_eq!(q.repaired(id), Ok(None), "a failed repair is not proven");
        assert_eq!(q.repair(id).unwrap().unwrap().1, "c");

        q.record_repaired(id, "c", "d").unwrap();
        q.start_repair(id, "d", &proof("ci/test"), 3).unwrap();
        assert_eq!(q.repaired(id), Ok(None));

        let c = claim_to_checking(&mut q, id);
        q.finish(
            &c,
            &Ending {
                state: State::Review,
                reason: None,
                session: None,
                patch: None,
                tokens_in: 1,
                tokens_out: 2,
            },
        )
        .unwrap();
        assert_eq!(q.repaired(id), Ok(Some("d".into())));
        assert_eq!(q.repair(id).unwrap().unwrap().1, "d");

        q.record_repaired(id, "d", "e").unwrap();
        assert_eq!(q.repaired(id), Ok(None), "the repair is recorded");
    }

    #[test]
    fn record_repaired_needs_the_newest_commit() {
        let (_home, mut q) = open();
        let id = published(&mut q, "p", "c");
        let before = q.events(id).unwrap();
        assert_eq!(
            q.record_repaired(id, "wrong", "d"),
            Err(format!("commit wrong is not newest for {id}"))
        );
        assert_eq!(q.events(id).unwrap(), before);
        let sha: String =
            q.db.query_row(
                "SELECT COALESCE(newest_commit, commit_sha) FROM publications WHERE task_id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sha, "c");

        q.record_repaired(id, "c", "d").unwrap();
        let (commit, newest): (String, String) =
            q.db.query_row(
                "SELECT commit_sha, newest_commit FROM publications WHERE task_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((commit.as_str(), newest.as_str()), ("d", "d"));
        let last = q.events(id).unwrap().pop().unwrap();
        assert_eq!((last.1.as_str(), last.2.as_str()), ("repaired", "d"));
        assert!(q.record_repaired(id, "c", "e").is_err());
    }
}
