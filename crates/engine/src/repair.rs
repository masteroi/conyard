//! Decides what a failed check on GitHub means for a published result: wait, send it back to
//! its worker with the proof, or ask a person. Only plain facts count, never the word of a model.

use crate::{
    ci::{self, Ci, FailedCheck},
    leaks,
    queue::{
        Queue,
        repairs::{Proof, Repair},
    },
    sources::{GitHub, Repeat},
};

/// What GitHub is asked about one failed check, by its link.
pub trait Answers {
    fn repeat_once(&self, link: &str) -> Result<Option<Repeat>, String>;
    fn failed_on(&self, link: &str, check: &str, commit: &str) -> Result<Option<bool>, String>;
    fn failed_log(&self, link: &str) -> Result<Option<String>, String>;
}

impl Answers for GitHub {
    fn repeat_once(&self, link: &str) -> Result<Option<Repeat>, String> {
        GitHub::repeat_once(self, link)
    }
    fn failed_on(&self, link: &str, check: &str, commit: &str) -> Result<Option<bool>, String> {
        GitHub::failed_on(self, link, check, commit)
    }
    fn failed_log(&self, link: &str) -> Result<Option<String>, String> {
        GitHub::failed_log(self, link)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// A check runs once more, or will. The next look sees how it ended.
    Wait,
    /// The change is to blame, and this is the proof.
    Repair(Proof),
    /// No check is a clear proof. A person reads why.
    Ask(String),
}

/// What a sync does after it read the checks of the pull request of a task in review. `head` is
/// the newest commit there, `rounds` how many repairs are allowed, and `main` gives the newest
/// commit of the main branch. Returns the round of a repair that started.
pub fn act(
    queue: &mut Queue,
    id: i64,
    head: &str,
    said: &Ci,
    rounds: i64,
    main: &dyn Fn() -> Result<String, String>,
    github: &dyn Answers,
) -> Result<Option<i64>, String> {
    let failed = match said {
        Ci::Failed(failed) => failed,
        Ci::Passed => return queue.repair_settled(id).map(|()| None),
        _ => return Ok(None),
    };
    // Only our own commit goes back to a worker; what was said about it is no word about another.
    if queue.publication(id)?.is_none_or(|p| p.commit != head) {
        return queue.repair_settled(id).map(|()| None);
    }
    // A commit that was repaired already is either not pushed yet, or its repair failed and a
    // person reads the reason.
    if rounds < 1 || queue.repair(id)?.is_some() {
        return Ok(None);
    }
    let why = match look(failed, &main()?, github)? {
        Next::Wait => return Ok(None),
        Next::Ask(why) => why,
        Next::Repair(proof) => match queue.start_repair(id, head, &proof, rounds)? {
            Repair::Started(round) => return Ok(Some(round)),
            Repair::Known => return Ok(None),
            Repair::Limit => format!(
                "{} still fails, and the limit of repairs is {rounds}",
                proof.check
            ),
        },
    };
    queue.repair_asks(id, &why)?;
    Ok(None)
}

/// Looks at the failed checks in their order; the first one that is clear decides. `main` is the
/// newest commit of the main branch. An error says only that GitHub did not answer.
pub fn look(failed: &[FailedCheck], main: &str, github: &dyn Answers) -> Result<Next, String> {
    let mut unclear = Vec::new();
    for check in failed {
        let mut skip = |why: &str| unclear.push(format!("{} {why}", check.name));
        let Some(link) = check.link.as_deref() else {
            skip("has no link to its log");
            continue;
        };
        match github.repeat_once(link)? {
            Some(Repeat::Waits) => return Ok(Next::Wait),
            Some(Repeat::Already) => {}
            None => {
                skip("is no failed job that Conyard can read");
                continue;
            }
        }
        match github.failed_on(link, &check.name, main)? {
            Some(false) => {}
            Some(true) => {
                skip("fails on the main branch too");
                continue;
            }
            None => {
                skip("has no clear result on the main branch");
                continue;
            }
        }
        let Some(log) = github.failed_log(link)? else {
            skip("has no log");
            continue;
        };
        // The whole log is searched, because the cut could hide how a key began.
        let found = ci::failure(&leaks::hide(&log));
        return Ok(Next::Repair(Proof {
            check: check.name.clone(),
            link: check.link.clone(),
            failing: found.failing,
            output: found.output,
        }));
    }
    Ok(Next::Ask(unclear.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const LOG: &str = "test a::b ... FAILED\ntest c ... ok\nthe end\n";

    /// Made-up answers, and the questions that were asked.
    struct Fake {
        repeat: fn(&str) -> Result<Option<Repeat>, String>,
        main: fn(&str) -> Result<Option<bool>, String>,
        log: Option<String>,
        asked: RefCell<Vec<String>>,
    }

    impl Answers for Fake {
        fn repeat_once(&self, link: &str) -> Result<Option<Repeat>, String> {
            self.asked.borrow_mut().push(format!("repeat {link}"));
            (self.repeat)(link)
        }
        fn failed_on(&self, _: &str, check: &str, commit: &str) -> Result<Option<bool>, String> {
            self.asked.borrow_mut().push(format!("{check} on {commit}"));
            (self.main)(check)
        }
        fn failed_log(&self, link: &str) -> Result<Option<String>, String> {
            self.asked.borrow_mut().push(format!("log {link}"));
            Ok(self.log.clone())
        }
    }

    fn fake() -> Fake {
        Fake {
            repeat: |_| Ok(Some(Repeat::Already)),
            main: |_| Ok(Some(false)),
            log: Some(LOG.into()),
            asked: RefCell::default(),
        }
    }

    fn checks(names: &[&str]) -> Vec<FailedCheck> {
        names
            .iter()
            .map(|name| FailedCheck {
                name: name.to_string(),
                link: Some(format!("link-{name}")),
            })
            .collect()
    }

    fn reason(next: Result<Next, String>) -> String {
        match next {
            Ok(Next::Ask(why)) => why,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_second_failure_that_main_does_not_have_is_a_proof() {
        let github = fake();
        let next = look(&checks(&["test", "lint"]), "m1", &github);
        let Ok(Next::Repair(proof)) = next else {
            panic!("{next:?}");
        };
        assert_eq!(proof.check, "test");
        assert_eq!(proof.link.as_deref(), Some("link-test"));
        assert_eq!(proof.failing, ["a::b"]);
        assert!(proof.output.ends_with("the end"), "{}", proof.output);
        assert_eq!(
            *github.asked.borrow(),
            ["repeat link-test", "test on m1", "log link-test"]
        );
    }

    #[test]
    fn a_first_failure_only_waits() {
        let mut github = fake();
        github.repeat = |_| Ok(Some(Repeat::Waits));
        assert_eq!(
            look(&checks(&["test", "lint"]), "m1", &github),
            Ok(Next::Wait)
        );
        assert_eq!(*github.asked.borrow(), ["repeat link-test"]);
    }

    #[test]
    fn without_a_clear_answer_a_person_reads_why() {
        let mut github = fake();
        github.main = |check| Ok((check == "test").then_some(true));
        let why = reason(look(&checks(&["test", "lint"]), "m1", &github));
        assert_eq!(
            why,
            "test fails on the main branch too; lint has no clear result on the main branch"
        );
        let mut github = fake();
        github.repeat = |_| Ok(None);
        assert!(reason(look(&checks(&["test"]), "m1", &github)).contains("can read"));
        let mut github = fake();
        github.log = None;
        assert_eq!(
            reason(look(&checks(&["test"]), "m1", &github)),
            "test has no log"
        );
        let mut check = checks(&["test"]);
        check[0].link = None;
        assert!(reason(look(&check, "m1", &fake())).contains("no link"));
    }

    #[test]
    fn a_check_that_is_not_to_blame_does_not_hide_the_next_one() {
        let mut github = fake();
        github.main = |check| Ok(Some(check == "test"));
        let next = look(&checks(&["test", "lint"]), "m1", &github);
        assert!(matches!(next, Ok(Next::Repair(p)) if p.check == "lint"));
    }

    #[test]
    fn a_silent_github_starts_nothing() {
        let mut github = fake();
        github.repeat = |_| Err("offline".into());
        assert_eq!(
            look(&checks(&["test"]), "m1", &github),
            Err("offline".into())
        );
        let mut github = fake();
        github.main = |_| Err("offline".into());
        assert_eq!(
            look(&checks(&["test"]), "m1", &github),
            Err("offline".into())
        );
    }

    #[test]
    fn a_key_in_the_log_never_reaches_the_proof() {
        let key = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
        let mut github = fake();
        github.log = Some(format!("token={key}\n{LOG}"));
        let Ok(Next::Repair(proof)) = look(&checks(&["test"]), "m1", &github) else {
            panic!();
        };
        assert!(!proof.output.contains(&key), "{}", proof.output);
        assert!(proof.output.contains("the end"));
    }

    /// A published result with its commit `c1`, and a GitHub where the change is to blame.
    fn published() -> (tempfile::TempDir, Queue, i64, Fake) {
        use crate::{intake::Contract, queue::New};
        let home = tempfile::tempdir().unwrap();
        let mut q = Queue::open(home.path()).unwrap();
        let contract =
            Contract::parse("goal='g'\ndone_when='d'\nkind='code'\npaths=['a']").unwrap();
        let new = New {
            project: std::path::Path::new("/p"),
            source: "test",
            source_key: "t",
            contract: &contract,
            worker: None,
            priority: 0,
        };
        let id = q.add(&new).unwrap().0;
        prove(&mut q, id);
        q.reserve(id, "b", "c1").unwrap();
        q.record_pull_request(id, "https://x/1").unwrap();
        let github = Fake {
            repeat: |_| Ok(Some(Repeat::Already)),
            main: |_| Ok(Some(false)),
            log: Some(LOG.into()),
            asked: RefCell::default(),
        };
        (home, q, id, github)
    }

    /// One attempt that ends in review.
    fn prove(q: &mut Queue, id: i64) {
        use crate::queue::{Ending, Owner, State};
        let owner = Owner {
            pid: 1,
            started: "x".into(),
        };
        let c = q
            .claim(Some(id), &owner, |_| Ok(("w".into(), "base".into())))
            .unwrap()
            .unwrap();
        q.step(&c, State::Checking).unwrap();
        let end = Ending {
            state: State::Review,
            reason: None,
            session: None,
            patch: None,
            tokens_in: 0,
            tokens_out: 0,
        };
        q.finish(&c, &end).unwrap();
    }

    fn red() -> Ci {
        Ci::Failed(checks(&["test"]))
    }

    fn main() -> Result<String, String> {
        Ok("m1".into())
    }

    fn state_of(q: &Queue, id: i64) -> (&'static str, Option<String>) {
        let task = q.task(id).unwrap();
        (task.state.name(), task.reason)
    }

    #[test]
    fn a_project_without_repairs_asks_github_nothing() {
        let (_home, mut q, id, github) = published();
        assert_eq!(act(&mut q, id, "c1", &red(), 0, &main, &github), Ok(None));
        assert_eq!(state_of(&q, id), ("review", None));
        assert!(github.asked.borrow().is_empty());
    }

    #[test]
    fn a_failed_check_goes_back_to_work_once_and_at_the_limit_to_a_person() {
        let (home, mut q, id, github) = published();
        assert_eq!(
            act(&mut q, id, "c1", &red(), 1, &main, &github),
            Ok(Some(1))
        );
        assert_eq!(state_of(&q, id).0, "queued");
        prove(&mut q, id);
        // Proven, but not pushed yet: the old commit still fails on GitHub.
        assert_eq!(act(&mut q, id, "c1", &red(), 1, &main, &github), Ok(None));
        assert_eq!(state_of(&q, id), ("review", None));
        // Its new commit, as publishing records it. A restart forgets no round.
        q.record_newest_commit(id, "c2").unwrap();
        q.db.execute("UPDATE publications SET commit_sha = 'c2'", [])
            .unwrap();
        drop(q);
        let mut q = Queue::open(home.path()).unwrap();
        for _ in 0..2 {
            assert_eq!(act(&mut q, id, "c2", &red(), 1, &main, &github), Ok(None));
        }
        let why = "test still fails, and the limit of repairs is 1";
        assert_eq!(state_of(&q, id), ("review", Some(why.into())));
        let told = |q: &Queue| {
            let events = q.events(id).unwrap();
            events.iter().filter(|e| e.1 == "no_repair").count()
        };
        assert_eq!(told(&q), 1, "the history says it once");
        // Somebody repairs it by hand.
        assert_eq!(act(&mut q, id, "c3", &red(), 1, &main, &github), Ok(None));
        assert_eq!(state_of(&q, id), ("review", None));
    }

    #[test]
    fn a_check_that_fails_on_main_too_is_for_a_person_until_it_passes() {
        let (_home, mut q, id, mut github) = published();
        github.main = |_| Ok(Some(true));
        assert_eq!(act(&mut q, id, "c1", &red(), 2, &main, &github), Ok(None));
        let why = "test fails on the main branch too";
        assert_eq!(state_of(&q, id), ("review", Some(why.into())));
        // Running and unknown, as after a cancelled check, decide nothing.
        for said in [Ci::Running, Ci::Unknown, Ci::Nothing] {
            assert_eq!(act(&mut q, id, "c1", &said, 2, &main, &github), Ok(None));
            assert_eq!(state_of(&q, id), ("review", Some(why.into())));
        }
        assert_eq!(
            act(&mut q, id, "c1", &Ci::Passed, 2, &main, &github),
            Ok(None)
        );
        assert_eq!(state_of(&q, id), ("review", None));
    }

    #[test]
    fn a_repeated_check_or_a_silent_github_changes_nothing() {
        let (_home, mut q, id, mut github) = published();
        github.repeat = |_| Ok(Some(Repeat::Waits));
        assert_eq!(act(&mut q, id, "c1", &red(), 2, &main, &github), Ok(None));
        github.repeat = |_| Err("offline".into());
        assert!(act(&mut q, id, "c1", &red(), 2, &main, &github).is_err());
        let fails = || Err("no fetch".to_string());
        assert!(act(&mut q, id, "c1", &red(), 2, &fails, &github).is_err());
        assert_eq!(state_of(&q, id), ("review", None));
    }

    #[test]
    fn a_commit_of_somebody_else_is_not_sent_back() {
        let (_home, mut q, id, github) = published();
        q.record_newest_commit(id, "theirs").unwrap();
        assert_eq!(
            act(&mut q, id, "theirs", &red(), 2, &main, &github),
            Ok(None)
        );
        assert_eq!(state_of(&q, id).0, "review");
        assert!(github.asked.borrow().is_empty());
    }
}
