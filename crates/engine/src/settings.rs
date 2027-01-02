//! `~/.conyard/settings.toml`: the approved workers. Only the user edits it.
//! A model that is not listed cannot run.

use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};

const DEFAULT: &str = include_str!("settings.default.toml");

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Cli {
    Claude,
    Opencode,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Worker {
    pub name: String,
    pub cli: Cli,
    pub model: String,
    /// Runs on the user's own machine, which may be switched off on purpose.
    #[serde(default)]
    pub local: bool,
    /// Conyard asks the model itself, without another agent program.
    #[serde(default)]
    pub direct: bool,
    /// Conyard's own agent does tasks with this model, instead of another agent program. A
    /// trial: it is used only for tasks that name this worker. As a reviewer it can open files,
    /// which a direct model cannot.
    #[serde(default)]
    pub own_agent: bool,
    /// For our own agent: letters of a conversation before old results of tools are left out.
    room: Option<usize>,
    /// For our own agent: the longest answer in tokens, with its thinking.
    answer_tokens: Option<u32>,
    /// How much a direct model thinks, in the provider's own word such as `low`. Without
    /// it the provider decides.
    pub thinking: Option<String>,
    /// Full path of the CLI, when it is not simply the one on PATH.
    pub program: Option<PathBuf>,
    /// For Claude Code: the folder of its settings in which the user signed in for this worker.
    /// Usually `claude` in Conyard's own folder.
    pub sign_in: Option<PathBuf>,
    /// Longest run, in seconds.
    time_limit_s: Option<u64>,
    /// Longest time without any output, in seconds.
    silence_s: Option<u64>,
}

impl Worker {
    /// An own machine is slower, and may read a long text for minutes before its first word.
    pub fn time_limit(&self) -> Duration {
        let usual = if self.local { 2400 } else { 900 };
        Duration::from_secs(self.time_limit_s.unwrap_or(usual))
    }

    /// Fits into the context of small models too. Far less could not hold the task itself.
    pub fn room(&self) -> usize {
        self.room.unwrap_or(160_000).max(10_000)
    }

    /// Enough for one large edit and its thinking.
    pub fn answer_tokens(&self) -> u32 {
        self.answer_tokens.unwrap_or(16_000).max(500)
    }

    /// For Claude Code: where the user signed in for this worker.
    pub fn sign_in_folder(&self, conyard_home: &Path) -> PathBuf {
        (self.sign_in.clone()).unwrap_or_else(|| conyard_home.join("claude"))
    }

    pub fn silence(&self) -> Duration {
        let usual = if self.local { 900 } else { 180 };
        Duration::from_secs(self.silence_s.unwrap_or(usual))
    }
}

/// `~/.conyard`, or the folder in CONYARD_HOME for a separate copy.
pub fn conyard_home(home: &Path) -> PathBuf {
    std::env::var_os("CONYARD_HOME").map_or_else(|| home.join(".conyard"), PathBuf::from)
}

/// Where the models of a provider are asked. Conyard itself knows no provider.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    /// The first part of its models' names.
    pub name: String,
    pub address: String,
    /// How its keys begin, so that `conyard key add` can suggest it.
    pub key_starts: Option<String>,
    /// The name of a header in which it wants one number for each conversation.
    pub session_header: Option<String>,
}

/// `[reviews]`: how models read pull requests. The defaults stand only here.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Reviews {
    /// The reviewers of a watch that names none, each with its share: with 4 and 1, one of five
    /// reviews goes to the second. Empty: the choice is as for a task.
    pub readers: BTreeMap<String, u32>,
    /// Letters of a change that one reading holds.
    pub part: usize,
    /// The same for a model on an own machine, and for one that is asked directly. The
    /// first is slow, and free plans allow only small requests.
    pub small_part: usize,
    /// More parts than this are left unread, and the review says so.
    pub parts: usize,
    pub findings: usize,
    /// How often our own agent may search or open a file for one part. Then it has to answer.
    pub looks: usize,
    /// Longest answer of a model that is asked directly, with its thinking.
    pub answer_tokens: u32,
    /// Longest pause for a provider that asks to slow down. Then the review gives up.
    pub wait_s: u64,
}

impl Default for Reviews {
    fn default() -> Self {
        Self {
            readers: BTreeMap::new(),
            part: 60_000,
            small_part: 14_000,
            parts: 8,
            findings: 10,
            looks: 20,
            answer_tokens: 4_000,
            wait_s: 90,
        }
    }
}

/// `[work]`: how much runs at once, and how much may wait for a person. The defaults stand only here.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Work {
    /// Checks of all tasks that run at the same moment on this computer.
    pub checks_at_once: usize,
    /// Results of one project that may wait for review. Then its other tasks hold.
    results_waiting: usize,
}

impl Work {
    /// At least one, or nothing could ever start.
    pub fn results_waiting(&self) -> usize {
        self.results_waiting.max(1)
    }
}

impl Default for Work {
    fn default() -> Self {
        // One check often keeps several processors busy by itself.
        let processors = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            checks_at_once: (processors / 4).max(1),
            // Reviewing is the slow part, so more results would only grow old.
            results_waiting: 5,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub workers: Vec<Worker>,
    #[serde(default)]
    pub providers: Vec<Provider>,
    #[serde(default)]
    pub reviews: Reviews,
    #[serde(default)]
    pub work: Work,
    #[serde(default)]
    pub repairs: Repairs,
    #[serde(default)]
    pub board: Board,
}

/// `[repairs]`: what happens when a check of a pull request fails on GitHub. The defaults stand
/// only here.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Repairs {
    /// Folders of the projects whose results go back to their worker. Empty: none.
    projects: Vec<PathBuf>,
    /// Repairs of one pull request. Then a person is asked.
    rounds: u32,
}

/// No setting allows more, because each round costs a whole attempt and a run on GitHub.
const MOST_ROUNDS: u32 = 5;

impl Default for Repairs {
    fn default() -> Self {
        Self {
            projects: Vec::new(),
            rounds: 2,
        }
    }
}

impl Repairs {
    /// How many repairs one pull request of this project may have; 0 when it is not switched on.
    pub fn rounds(&self, project: &Path) -> i64 {
        let same = |p: &PathBuf| p == project || fs::canonicalize(p).is_ok_and(|p| p == project);
        if self.projects.iter().any(same) {
            self.rounds.min(MOST_ROUNDS).into()
        } else {
            0
        }
    }
}

/// How the board can be reached besides the address on this computer.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Board {
    further_address: Option<String>,
}

impl Board {
    /// The host, with its port if it has one, of the one further address. It must be a
    /// plain `https://` address, so that the login never travels in the open.
    pub fn further_host(&self) -> Result<Option<String>, String> {
        let Some(address) = self.further_address.as_deref() else {
            return Ok(None);
        };
        let wrong = || {
            format!(
                "further_address in the settings must look like https://board.example.net, \
                 not {address:?}"
            )
        };
        let host = address.strip_prefix("https://").ok_or_else(wrong)?;
        let (name, port) = match host.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        };
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || ".-".contains(c);
        // A name with a letter after its last dot is no number, so it is never this computer.
        let named = name.rsplit_once('.').is_some_and(|(before, last)| {
            !before.is_empty() && last.starts_with(|c: char| c.is_ascii_lowercase())
        });
        let port_ok = port.is_none_or(|p| {
            // A browser leaves 443 out and never sends a zero in front.
            p.bytes().all(|b| b.is_ascii_digit())
                && !p.starts_with('0')
                && p.parse::<u16>().is_ok_and(|p| p != 443)
        });
        let parts_ok = name
            .split('.')
            .all(|part| !part.is_empty() && !part.starts_with('-') && !part.ends_with('-'));
        if !name.chars().all(plain)
            || !named
            || !parts_ok
            || name.ends_with(".localhost")
            || !port_ok
        {
            return Err(wrong());
        }
        Ok(Some(host.to_string()))
    }
}

/// `provider/model`, where the model may hold more slashes.
pub fn split_model(model: &str) -> Result<(&str, &str), String> {
    model
        .split_once('/')
        .filter(|(provider, name)| !provider.is_empty() && !name.is_empty())
        .ok_or_else(|| format!("the model {model} needs the form provider/model"))
}

impl Settings {
    /// Reads the settings, writing the defaults first if there are none.
    /// A broken file is an error, never a reason to fall back to defaults.
    pub fn load(conyard_home: &Path) -> Result<Self, String> {
        let path = conyard_home.join("settings.toml");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(conyard_home)
                    .and_then(|()| fs::write(&path, DEFAULT))
                    .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                DEFAULT.to_string()
            }
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        toml::from_str(&text).map_err(|e| format!("{} is not valid: {e}", path.display()))
    }

    /// The settings without writing anything, for those that only look. Missing or broken
    /// settings count as the defaults, which approve no worker.
    pub fn look(conyard_home: &Path) -> Self {
        fs::read_to_string(conyard_home.join("settings.toml"))
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn approved(&self, name_or_model: &str) -> Result<&Worker, String> {
        self.workers
            .iter()
            .find(|w| w.name == name_or_model || w.model == name_or_model)
            .ok_or_else(|| {
                format!("{name_or_model} is not an approved worker, so it was not called")
            })
    }

    pub fn is_approved_model(&self, model: &str) -> bool {
        self.workers.iter().any(|w| w.model == model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_own_agent_always_has_room_for_the_task() {
        let read = |more: &str| -> Worker {
            toml::from_str(&format!("name='w'\ncli='opencode'\nmodel='a/b'\n{more}")).unwrap()
        };
        let sizes = |w: Worker| (w.room(), w.answer_tokens());
        assert_eq!(sizes(read("")), (160_000, 16_000));
        assert_eq!(sizes(read("room=0\nanswer_tokens=0")), (10_000, 500));
        assert_eq!(sizes(read("room=50000\nanswer_tokens=900")), (50_000, 900));
    }

    #[test]
    fn at_least_one_check_may_run_and_the_file_can_say_how_many() {
        let usual: Settings = toml::from_str("").unwrap();
        assert!(usual.work.checks_at_once >= 1);
        let set: Settings = toml::from_str("[work]\nchecks_at_once = 3\n").unwrap();
        assert_eq!(set.work.checks_at_once, 3);
    }

    #[test]
    fn five_results_may_wait_unless_the_file_says_otherwise() {
        let read = |text: &str| -> usize {
            let settings: Settings = toml::from_str(text).unwrap();
            settings.work.results_waiting()
        };
        assert_eq!(read(""), 5);
        assert_eq!(read("[work]\nresults_waiting = 12\n"), 12);
        assert_eq!(read("[work]\nresults_waiting = 0\n"), 1);
    }

    #[test]
    fn repairs_are_off_until_a_project_is_named_and_never_more_than_five() {
        let rounds = |text: &str, project: &str| {
            let settings: Settings = toml::from_str(text).unwrap();
            settings.repairs.rounds(Path::new(project))
        };
        assert_eq!(rounds("", "/a"), 0);
        assert_eq!(rounds("[repairs]\nrounds = 3\n", "/a"), 0);
        let on = "[repairs]\nprojects = ['/a']\n";
        assert_eq!((rounds(on, "/a"), rounds(on, "/a/b")), (2, 0));
        for (set, wanted) in [(0, 0), (1, 1), (5, 5), (99, 5)] {
            assert_eq!(rounds(&format!("{on}rounds = {set}\n"), "/a"), wanted);
        }
        assert!(toml::from_str::<Settings>("[repairs]\nround = 1\n").is_err());
    }

    #[test]
    fn a_further_address_is_one_plain_https_name_or_an_error() {
        let host = |address: &str| {
            let text = format!("[board]\nfurther_address = {address:?}\n");
            toml::from_str::<Settings>(&text)
                .unwrap()
                .board
                .further_host()
        };
        assert_eq!(Settings::default().board.further_host(), Ok(None));
        let name = || Some("board.example.net".to_string());
        assert_eq!(host("https://board.example.net"), Ok(name()));
        let port = "board.example.net:8443";
        assert_eq!(host(&format!("https://{port}")), Ok(Some(port.into())));
        for wrong in [
            "",
            "board.example.net",
            "http://board.example.net",
            "https://",
            "https://board",
            "https://localhost",
            "https://board.localhost",
            "https://127.0.0.1",
            "https://127.1",
            "https://[::1]",
            "https://*.example.net",
            "https://.net",
            "https://.example.net",
            "https://board..example.net",
            "https://board-.example.net",
            "https://-board.example.net",
            "https://board.example.net/",
            "https://board.example.net/x",
            "https://me@board.example.net",
            "https://Board.example.net",
            "https://board.example.net:",
            "https://board.example.net:0",
            "https://board.example.net:443",
            "https://board.example.net:08443",
            "https://board.example.net:+443",
            "https://board.example.net:99999",
            "https://board.example.net, https://b.example.net",
        ] {
            let why = host(wrong).unwrap_err();
            assert!(why.contains("https://board.example.net"), "{wrong}: {why}");
        }
    }

    #[test]
    fn a_new_user_has_approved_nothing() {
        let home = tempfile::tempdir().unwrap();
        let settings = Settings::load(home.path()).unwrap();
        assert!(settings.workers.is_empty());
        assert!(home.path().join("settings.toml").exists());
    }

    #[test]
    fn an_own_machine_gets_more_time_unless_the_user_says_otherwise() {
        let read = |more: &str| -> Worker {
            let text = format!("name='a'\ncli='opencode'\nmodel='a/b'\n{more}");
            toml::from_str(&text).unwrap()
        };
        assert_eq!(read("").silence().as_secs(), 180);
        assert_eq!(read("local=true").silence().as_secs(), 900);
        assert!(read("local=true").time_limit() > read("").time_limit());
        assert_eq!(read("local=true\nsilence_s=5").silence().as_secs(), 5);
    }

    #[test]
    fn a_part_of_a_section_keeps_the_other_defaults() {
        let read = |text: &str| toml::from_str::<Settings>(text);
        let some = read("[reviews]\nparts = 3\n").unwrap().reviews;
        assert_eq!(
            (some.parts, some.findings),
            (3, Reviews::default().findings)
        );
        assert!(read("[reviews]\nsurprise = 1\n").is_err());
    }

    #[test]
    fn unapproved_model_is_refused() {
        let text = "[[workers]]\nname='fast'\ncli='opencode'\nmodel='one/model'\n";
        let settings: Settings = toml::from_str(text).unwrap();
        assert!(settings.approved("fast").is_ok() && settings.approved("one/model").is_ok());
        // The same model from another provider is another model.
        assert!(settings.approved("two/model").is_err());
        assert!(settings.approved("one/model-pro").is_err());
    }

    #[test]
    fn broken_settings_are_an_error() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("settings.toml"), "workers = 3").unwrap();
        assert!(Settings::load(home.path()).is_err());
    }
}
