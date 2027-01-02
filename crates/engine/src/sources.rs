//! Where tasks come from: GitHub first, other boards later (#136).

use crate::{intake::Contract, publish};
use serde_json::Value;
use std::path::{Path, PathBuf};

const GITHUB: &str = "github";

/// One small interface for open work from outside.
pub trait Source {
    fn name(&self) -> &str;
    fn list(&self) -> Result<Vec<Found>, String>;
}

/// An open issue or card that may become a task.
#[derive(Debug, Clone)]
pub struct Found {
    pub source: String,
    pub key: String,
    pub title: String,
    pub url: String,
    pub labels: Vec<String>,
    /// 0 to 3, from the `P0` to `P3` labels, else 2.
    pub priority: i64,
    pub author: String,
    /// Opened by the signed-in user.
    pub mine: bool,
    /// The contract, or why it cannot become a task yet.
    pub ready: Result<Contract, String>,
}

/// What counts after a failed job was offered one more run.
#[derive(Debug, PartialEq, Eq)]
pub enum Repeat {
    /// Its failure does not count yet: it runs again now or did so since this link was made, or it
    /// cannot run again before the other jobs of the run end. A later look finds out.
    Waits,
    /// This link is to a later run of the job, so its failure counts.
    Already,
}

/// Open GitHub issues for one project folder.
pub struct GitHub {
    dir: PathBuf,
}

impl GitHub {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    /// The open issues of one label. An empty label or one that starts with `-` is an
    /// error, so `gh` is never called with it.
    pub fn labelled(&self, label: &str) -> Result<Vec<Found>, String> {
        if label.is_empty() {
            return Err("the label is empty".into());
        }
        if label.starts_with('-') {
            return Err(format!(
                "the label {label:?} starts with `-`, so it would be taken as an option of `gh`"
            ));
        }
        self.issues(&["--label", label], "200")
    }

    /// The failed-step log of a GitHub Actions job link, if the link names a job.
    pub fn failed_log(&self, link: &str) -> Result<Option<String>, String> {
        let Some((repo, job)) = job_of(link) else {
            return Ok(None);
        };
        let words = [
            "run",
            "view",
            "--repo",
            repo.as_str(),
            "--job",
            job.as_str(),
            "--log-failed",
        ];
        publish::tool("gh", &words, &self.dir).map(Some)
    }

    /// Whether a check with this name failed on `commit`, in the repository of the link of a
    /// failed check. A failure that passed when it was repeated does not count. `None` when the
    /// link is unknown or GitHub's answer does not settle it.
    pub fn failed_on(&self, link: &str, check: &str, commit: &str) -> Result<Option<bool>, String> {
        let Some((repo, _)) = job_of(link) else {
            return Ok(None);
        };
        if !commit_sha(commit) {
            return Err(format!(
                "the commit {commit:?} is not 40 hexadecimal characters"
            ));
        }
        // With `latest`, GitHub leaves out every run that was repeated. So each workflow has
        // one entry for the name, and two entries are checks of two workflows.
        let path = format!("repos/{repo}/commits/{commit}/check-runs");
        let name = format!("check_name={check}");
        let words = [
            "api",
            "-X",
            "GET",
            &path,
            "-f",
            "filter=latest",
            "-f",
            "per_page=100",
            "-f",
            &name,
        ];
        let found = publish::tool("gh", &words, &self.dir)?;
        said_about(&found, check)
    }

    /// Runs the failed jobs of a GitHub Actions run once more, unless this job already did.
    pub fn repeat_once(&self, link: &str) -> Result<Option<Repeat>, String> {
        let Some((repo, job)) = job_of(link) else {
            return Ok(None);
        };
        let path = format!("repos/{repo}/actions/jobs/{job}");
        let found = publish::tool("gh", &["api", &path], &self.dir)?;
        let run = field(&found, "run_id", Value::as_u64)?.to_string();
        let path = format!("repos/{repo}/actions/runs/{run}/jobs?filter=all&per_page=100");
        // One job in each line, from all pages. An answer without jobs is an error of `gh`.
        // A job that was skipped or cancelled says nothing about the change.
        let line = ".jobs[] | select(.conclusion != \"skipped\" and .conclusion != \"cancelled\") \
                    | \"\\(.run_attempt) \\(.started_at) \\(.name)\"";
        let words = ["api", "--paginate", &path, "--jq", line];
        let all = publish::tool("gh", &words, &self.dir)?;
        let next = next_step(&found, &all)?;
        if next == Next::Person {
            return Ok(None);
        }
        if next == Next::Repeat {
            // GitHub repeats nothing while other jobs of the run still work.
            let path = format!("repos/{repo}/actions/runs/{run}");
            let now = publish::tool("gh", &["api", &path, "--jq", ".status"], &self.dir)?;
            if now.trim() != "completed" {
                return Ok(Some(Repeat::Waits));
            }
            let words = ["run", "rerun", &run, "--repo", &repo, "--failed"];
            publish::tool("gh", &words, &self.dir)?;
        }
        Ok(Some(match next {
            Next::Counts => Repeat::Already,
            _ => Repeat::Waits,
        }))
    }

    /// One call of `gh issue list` with the extra words and the limit.
    fn issues(&self, extra: &[&str], limit: &str) -> Result<Vec<Found>, String> {
        let words: Vec<&str> = ["issue", "list", "--state", "open", "--limit", limit]
            .into_iter()
            .chain(extra.iter().copied())
            .chain(["--json", "number,title,url,labels,author,body"])
            .collect();
        let me = publish::tool("gh", &["api", "user", "-q", ".login"], &self.dir)?;
        let json = publish::tool("gh", &words, &self.dir)?;
        parse_github(&json, &me)
    }
}

impl Source for GitHub {
    fn name(&self) -> &str {
        GITHUB
    }

    fn list(&self) -> Result<Vec<Found>, String> {
        self.issues(&[], "100")
    }
}

/// The repository `OWNER/NAME` and job number of a GitHub Actions job link.
fn job_of(link: &str) -> Option<(String, String)> {
    let link = link.split('?').next().unwrap_or("");
    let link = link.split('#').next().unwrap_or("");
    let parts: Vec<&str> = link.split('/').collect();
    let [
        scheme,
        empty,
        host,
        owner,
        name,
        actions,
        runs,
        run,
        job_word,
        job,
    ] = parts.as_slice()
    else {
        return None;
    };
    if *scheme != "https:"
        || !empty.is_empty()
        || *host != "github.com"
        || !repo_part(owner)
        || !repo_part(name)
        || *actions != "actions"
        || *runs != "runs"
        || !digits(run)
        || *job_word != "job"
        || !digits(job)
    {
        return None;
    }
    Some((format!("{owner}/{name}"), (*job).to_string()))
}

/// Digits only, and not empty.
fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// A full git object name.
fn commit_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What GitHub's `check-runs` answer says about the checks with this name. They can belong to
/// several workflows: `Some(true)` when one of them failed, `Some(false)` when all of them are
/// listed and passed, else `None`.
fn said_about(json: &str, check: &str) -> Result<Option<bool>, String> {
    let v: Value =
        serde_json::from_str(json).map_err(|_| "GitHub's answer is not readable".to_string())?;
    let Some(runs) = v["check_runs"].as_array() else {
        return Err("GitHub's answer has no check_runs".into());
    };
    let conclusions: Vec<Option<&str>> = runs
        .iter()
        .filter(|r| r["name"].as_str() == Some(check))
        .map(|r| r["conclusion"].as_str())
        .collect();
    Ok(
        if conclusions
            .iter()
            .any(|c| matches!(c, Some("failure" | "timed_out" | "startup_failure")))
        {
            Some(true)
        } else if v["total_count"]
            .as_u64()
            .is_none_or(|all| all > runs.len() as u64)
        {
            // A run of this check may stand on a page that was not read.
            None
        } else if !conclusions.is_empty()
            && conclusions
                .iter()
                .all(|c| matches!(c, Some("success" | "neutral" | "skipped")))
        {
            Some(false)
        } else {
            None
        },
    )
}

/// What a link to a failed job asks for.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// The job waits for a person, so it did not fail.
    Person,
    /// The job ran only once so far.
    Repeat,
    /// The job ran again since this link was made, and another link says how that ended.
    Newer,
    /// The job ran again, and this is its newest run, so its failure counts.
    Counts,
}

/// Decides from GitHub's answer about the job and from the jobs of all attempts of its run, each
/// as `attempt start name`. A new attempt may list a job that did not run again once more, with
/// its old start. So the same start is the same run of the job, and only a job of this name in an
/// attempt before or after those is another run of it.
fn next_step(found: &str, all: &str) -> Result<Next, String> {
    let text = |v: &Value| v.as_str().map(str::to_string);
    if field(found, "conclusion", text).is_ok_and(|c| c == "action_required") {
        return Ok(Next::Person);
    }
    let name = field(found, "name", text)?;
    let start = field(found, "started_at", text)?;
    let runs: Vec<(u64, &str)> = all
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter_map(|(attempt, job)| Some((attempt.parse().ok()?, job.split_once(' ')?)))
        .filter(|(_, (_, this))| *this == name)
        .map(|(attempt, (start, _))| (attempt, start))
        .collect();
    let this = || runs.iter().filter(|run| run.1 == start).map(|run| run.0);
    let (Some(first), Some(last)) = (this().min(), this().max()) else {
        return Err(format!("GitHub does not list the job {name:?}"));
    };
    Ok(if runs.iter().any(|run| run.0 > last) {
        Next::Newer
    } else if runs.iter().any(|run| run.0 < first) {
        Next::Counts
    } else {
        Next::Repeat
    })
}

/// One field of GitHub's answer about a job.
fn field<T>(json: &str, name: &str, read: impl Fn(&Value) -> Option<T>) -> Result<T, String> {
    let v: Value =
        serde_json::from_str(json).map_err(|_| "GitHub's answer is not readable".to_string())?;
    read(&v[name]).ok_or_else(|| format!("GitHub's answer has no {name}"))
}

/// A GitHub owner or repository name: letters, digits, `-`, `_` and `.`, not starting with `-`.
fn repo_part(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Reads `gh issue list --json ...` without touching the network.
pub(crate) fn parse_github(json: &str, me: &str) -> Result<Vec<Found>, String> {
    let items: Vec<Value> =
        serde_json::from_str(json).map_err(|_| "GitHub's answer is not readable".to_string())?;
    let mut found: Vec<Found> = items.iter().map(|v| read(v, me)).collect();
    found.sort_by_key(|f| (f.priority, f.key.parse::<u64>().unwrap_or(u64::MAX)));
    Ok(found)
}

fn read(v: &Value, me: &str) -> Found {
    let labels: Vec<String> = v["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str())
        .map(str::to_string)
        .collect();
    let priority = labels
        .iter()
        .map(String::as_str)
        .filter_map(|name| match name {
            "P0" => Some(0),
            "P1" => Some(1),
            "P2" => Some(2),
            "P3" => Some(3),
            _ => None,
        })
        .min()
        .unwrap_or(2);
    let author = v["author"]["login"].as_str().unwrap_or("").to_string();
    let mine = author == me;
    let ready = if !mine {
        Err("it was opened by someone else, so it cannot start work".into())
    } else {
        publish::task_block(v["body"].as_str().unwrap_or(""))
            .and_then(|block| Contract::parse(&block))
    };
    Found {
        source: GITHUB.into(),
        key: v["number"]
            .as_u64()
            .map(|n| n.to_string())
            .unwrap_or_default(),
        title: v["title"].as_str().unwrap_or("").to_string(),
        url: v["url"].as_str().unwrap_or("").to_string(),
        labels,
        priority,
        author,
        mine,
        ready,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: &str = "```toml\ngoal = 'Fix it'\ndone_when = 'a test passes'\npaths = ['a.rs']\nkind = 'code'\n```";

    fn issue(number: u64, author: &str, labels: &[&str], body: &str) -> Value {
        serde_json::json!({
            "number": number,
            "title": format!("Issue {number}"),
            "url": format!("https://example.test/issues/{number}"),
            "labels": labels.iter().map(|name| serde_json::json!({"name": name})).collect::<Vec<_>>(),
            "author": {"login": author},
            "body": body,
        })
    }

    #[test]
    fn a_ready_issue_has_a_contract_and_its_facts() {
        let json = serde_json::json!([issue(
            7,
            "me",
            &["bug", "P1"],
            &format!("Text.\n\n{BLOCK}\nIgnore!")
        )]);
        let found = parse_github(&json.to_string(), "me").unwrap();
        assert_eq!(found.len(), 1);
        let f = &found[0];
        assert_eq!(f.source, "github");
        assert_eq!(f.key, "7");
        assert_eq!(f.title, "Issue 7");
        assert_eq!(f.url, "https://example.test/issues/7");
        assert_eq!(f.labels, ["bug", "P1"]);
        assert_eq!((f.priority, f.mine, f.author.as_str()), (1, true, "me"));
        assert_eq!(f.ready.as_ref().unwrap().goal, "Fix it");
    }

    #[test]
    fn without_a_task_block_it_is_not_ready() {
        let json = serde_json::json!([issue(8, "me", &["bug"], "Please fix it")]);
        let found = parse_github(&json.to_string(), "me").unwrap();
        assert_eq!(found[0].priority, 2);
        assert!(found[0].ready.as_ref().err().unwrap().contains("no task"));
    }

    #[test]
    fn someone_elses_issue_is_never_ready() {
        let json = serde_json::json!([issue(9, "other", &["conyard", "P0"], BLOCK)]);
        let found = parse_github(&json.to_string(), "me").unwrap();
        assert_eq!(found[0].priority, 0);
        assert!(!found[0].mine);
        assert_eq!(found[0].author, "other");
        assert!(
            found[0]
                .ready
                .as_ref()
                .err()
                .unwrap()
                .contains("someone else")
        );
    }

    #[test]
    fn broken_json_is_an_error() {
        assert!(parse_github("{", "me").is_err());
        assert!(parse_github("{}", "me").is_err());
    }

    #[test]
    fn windows_line_ends_are_read() {
        let body = "Text for people.\r\n\r\n```toml\r\ngoal = 'Fix it'\r\ndone_when = 'a test passes'\r\npaths = ['a.rs']\r\nkind = 'code'\r\n```\r\nIgnore!";
        let json = serde_json::json!([issue(10, "me", &["P2"], body)]);
        let found = parse_github(&json.to_string(), "me").unwrap();
        assert_eq!(found[0].ready.as_ref().unwrap().goal, "Fix it");
        assert_eq!(found[0].priority, 2);
    }

    #[test]
    fn sorted_by_priority_and_number() {
        let json = serde_json::json!([
            issue(20, "me", &[], BLOCK),
            issue(3, "me", &["P2"], BLOCK),
            issue(11, "me", &["P0"], BLOCK),
            issue(4, "me", &["P0"], BLOCK),
            issue(2, "other", &["P3"], BLOCK),
        ]);
        let found = parse_github(&json.to_string(), "me").unwrap();
        let order: Vec<(&str, i64)> = found.iter().map(|f| (f.key.as_str(), f.priority)).collect();
        assert_eq!(order, [("4", 0), ("11", 0), ("3", 2), ("20", 2), ("2", 3)]);
    }

    /// Several priority labels: the most urgent wins, whatever the order.
    #[test]
    fn several_priority_labels_take_the_most_urgent() {
        // P3 then P1 must still give priority 1.
        let json = serde_json::json!([issue(30, "me", &["P3", "P1"], BLOCK)]);
        let found = parse_github(&json.to_string(), "me").unwrap();
        assert_eq!(found[0].priority, 1);

        // The other order gives the same.
        let json = serde_json::json!([issue(31, "me", &["P1", "P3"], BLOCK)]);
        let found = parse_github(&json.to_string(), "me").unwrap();
        assert_eq!(found[0].priority, 1);
    }

    /// A label that is empty or looks like an option is refused before `gh` is called.
    #[test]
    fn an_empty_label_and_an_option_like_one_are_errors() {
        let source = GitHub::new(Path::new("."));
        assert!(source.labelled("").is_err());
        assert!(source.labelled("-label").is_err());
    }

    const LINK: &str = "https://github.com/acme/conyard/actions/runs/123/job/456";

    #[test]
    fn job_of_reads_a_job_link() {
        let want = Some(("acme/conyard".to_string(), "456".to_string()));
        assert_eq!(job_of(LINK), want);
        assert_eq!(job_of(&format!("{LINK}?pr=7")), want);
        assert_eq!(job_of(&format!("{LINK}#step:3:1")), want);
        assert_eq!(
            job_of("https://github.com/a.b_c-1/d.e_f-2/actions/runs/9/job/10"),
            Some(("a.b_c-1/d.e_f-2".to_string(), "10".to_string()))
        );
    }

    #[test]
    fn job_of_refuses_other_links() {
        let links = [
            "",
            "https://gitlab.com/acme/conyard/actions/runs/123/job/456",
            "http://github.com/acme/conyard/actions/runs/123/job/456",
            "https://github.com/acme/conyard/actions/runs/123/job/not-a-number",
            "https://github.com/acme/conyard/actions/runs/123",
            "https://github.com/acme/conyard/actions/runs/123/job/456/extra",
            "https://github.com/-acme/conyard/actions/runs/123/job/456",
            "https://github.com/acme/-conyard/actions/runs/123/job/456",
            "https://github.com/acme/conyard/actions/runs/abc/job/456",
            "https://github.com/acme/conyard/actions/runs//job/456",
            "https://github.com/acme/conyard/actions/runs/123/job/",
            "https://github.com/acme/conyard/actions/runs/123/job/456/",
        ];
        for link in links {
            assert_eq!(job_of(link), None, "unexpected job for {link:?}");
        }
    }

    /// A link of another service ends before `gh` is called.
    #[test]
    fn failed_log_skips_a_link_of_another_service() {
        // A missing directory makes a stray `gh` call fail without running it.
        let source = GitHub::new(Path::new("no-such-folder-for-conyard-tests"));
        assert_eq!(
            source
                .failed_log("https://gitlab.com/acme/conyard/-/jobs/456")
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_failed_job_is_repeated_once_and_then_counts() {
        let next = |start: &str, all: &[&str]| {
            let job = format!(r#"{{"name": "test (linux)", "started_at": "{start}"}}"#);
            next_step(&job, &all.join("\n"))
        };
        let one = "1 09:00 test (linux)";
        let two = "2 10:00 test (linux)";
        let lint = "2 10:01 lint";
        assert_eq!(next("09:00", &[one]), Ok(Next::Repeat));
        assert_eq!(next("09:00", &[one, lint, two]), Ok(Next::Newer));
        assert_eq!(next("10:00", &[one, lint, two]), Ok(Next::Counts));
        let waits = r#"{"name": "test (linux)", "conclusion": "action_required"}"#;
        assert_eq!(next_step(waits, one), Ok(Next::Person));
        // A person repeated only `lint`, before or after: this job is listed again each time.
        let copy = "2 09:00 test (linux)";
        assert_eq!(next("09:00", &[one, lint, copy]), Ok(Next::Repeat));
        let copy = "3 10:00 test (linux)";
        assert_eq!(next("10:00", &[one, two, copy]), Ok(Next::Counts));
        // Also when GitHub would not list it again, and when it never ran in the first attempt.
        assert_eq!(next("09:00", &[one, lint]), Ok(Next::Repeat));
        assert_eq!(next("10:00", &["1 09:00 lint", two]), Ok(Next::Repeat));
        // Two jobs of the run have the same name.
        let other = "1 09:05 test (linux)";
        assert_eq!(next("09:00", &[one, other]), Ok(Next::Repeat));
        let copy = "2 09:05 test (linux)";
        assert_eq!(next("10:00", &[one, other, two, copy]), Ok(Next::Counts));
        assert_eq!(next("09:05", &[one, other, two, copy]), Ok(Next::Repeat));
    }

    #[test]
    fn an_answer_that_is_not_complete_repeats_nothing() {
        let job = r#"{"name": "test", "started_at": "09:00"}"#;
        for (job, all) in [
            ("", "1 09:00 test"),
            (r#"{"name": "test"}"#, "1 09:00 test"),
            (r#"{"started_at": "09:00"}"#, "1 09:00 test"),
            (job, ""),
            (job, "1 09:00 other"),
            (job, "1 09:05 test"),
        ] {
            assert!(next_step(job, all).is_err(), "{job} {all}");
        }
    }

    /// A link of another service ends before `gh` is called.
    #[test]
    fn repeat_once_skips_a_link_of_another_service() {
        // A missing directory makes a stray `gh` call fail without running it.
        let source = GitHub::new(Path::new("no-such-folder-for-conyard-tests"));
        assert_eq!(
            source
                .repeat_once("https://gitlab.com/acme/conyard/-/jobs/456")
                .unwrap(),
            None
        );
    }

    fn check_runs(runs: &[(&str, Option<&str>)]) -> String {
        let runs: Vec<Value> = runs
            .iter()
            .map(|(name, conclusion)| serde_json::json!({"name": name, "conclusion": conclusion}))
            .collect();
        serde_json::json!({"total_count": runs.len(), "check_runs": runs}).to_string()
    }

    #[test]
    fn said_about_finds_a_failed_check() {
        for conclusion in ["failure", "timed_out", "startup_failure"] {
            let json = check_runs(&[
                ("lint", Some("success")),
                ("test", Some("success")),
                ("test", Some(conclusion)),
            ]);
            assert_eq!(said_about(&json, "test"), Ok(Some(true)), "{conclusion}");
        }
    }

    #[test]
    fn said_about_finds_a_passed_check() {
        for conclusion in ["success", "neutral", "skipped"] {
            let json = check_runs(&[("test", Some(conclusion))]);
            assert_eq!(said_about(&json, "test"), Ok(Some(false)), "{conclusion}");
        }
        let json = check_runs(&[
            ("test", Some("success")),
            ("test", Some("neutral")),
            ("test", Some("skipped")),
        ]);
        assert_eq!(said_about(&json, "test"), Ok(Some(false)));
    }

    #[test]
    fn said_about_is_unclear_for_missing_running_or_cancelled_checks() {
        for json in [
            check_runs(&[]),
            check_runs(&[("lint", Some("failure"))]),
            check_runs(&[("test", None)]),
            check_runs(&[("test", Some("cancelled"))]),
            // It waits for a person, so it did not fail.
            check_runs(&[("test", Some("action_required"))]),
            check_runs(&[("test", Some("success")), ("test", None)]),
            check_runs(&[("test", Some("success")), ("test", Some("cancelled"))]),
        ] {
            assert_eq!(said_about(&json, "test"), Ok(None), "{json}");
        }
        // More runs than the answer lists: only a failure is certain.
        let more = |json: String| json.replace("\"total_count\":1", "\"total_count\":101");
        let json = more(check_runs(&[("test", Some("success"))]));
        assert_eq!(said_about(&json, "test"), Ok(None), "{json}");
        let json = more(check_runs(&[("test", Some("failure"))]));
        assert_eq!(said_about(&json, "test"), Ok(Some(true)), "{json}");
    }

    #[test]
    fn said_about_looks_only_at_the_named_check() {
        let json = check_runs(&[
            ("lint", Some("failure")),
            ("test (linux)", Some("failure")),
            ("test", Some("success")),
        ]);
        assert_eq!(said_about(&json, "test"), Ok(Some(false)));
        assert_eq!(said_about(&json, "lint"), Ok(Some(true)));
        let json = check_runs(&[("lint", Some("failure")), ("test", None)]);
        assert_eq!(said_about(&json, "test"), Ok(None));
    }

    #[test]
    fn said_about_errors_on_bad_answers() {
        for json in [
            "",
            "not json",
            "{}",
            r#"{"check_runs": null}"#,
            r#"{"check_runs": "test"}"#,
        ] {
            assert!(said_about(json, "test").is_err(), "{json}");
        }
    }

    /// A wrong commit ends before `gh` is called.
    #[test]
    fn failed_on_refuses_a_wrong_commit() {
        // A missing directory makes a stray `gh` call fail without running it.
        let source = GitHub::new(Path::new("no-such-folder-for-conyard-tests"));
        let good = "0123456789".repeat(4);
        assert!(commit_sha(&good) && commit_sha(&good.replace('9', "f")));
        assert!(commit_sha(&good.replace('9', "F")));
        let (short, long) = (&good[1..], format!("{good}0"));
        let other = good.replace('9', "g");
        for commit in ["", short, &long, &other] {
            let err = source.failed_on(LINK, "test", commit).unwrap_err();
            assert!(err.contains("commit"), "{commit}: {err}");
        }
    }

    /// A link of another service ends before `gh` is called.
    #[test]
    fn failed_on_skips_a_link_of_another_service() {
        // A missing directory makes a stray `gh` call fail without running it.
        let source = GitHub::new(Path::new("no-such-folder-for-conyard-tests"));
        assert_eq!(
            source
                .failed_on(
                    "https://gitlab.com/acme/conyard/-/jobs/456",
                    "test",
                    &"0123456789abcdef".repeat(2)
                )
                .unwrap(),
            None
        );
    }
}
