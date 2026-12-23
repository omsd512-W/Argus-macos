//! launchd, which starts every background program of macOS: the jobs defined
//! on disk, those each domain has loaded, and changes to them.
//!
//! `launchctl print` tells any user what every domain has, the system's
//! included, in a few milliseconds. Its text is not meant for programs, so
//! what does not read as expected is skipped, never guessed.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

use plist::{Dictionary, Value};

use crate::actions::ActionError;

unsafe extern "C" {
    fn getuid() -> u32;
}

/// Where jobs are loaded. A label is unique only within its domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Domain {
    /// Daemons, whoever is logged on. Only root may change them.
    System,
    /// The agents of a user's desktop session.
    Gui(u32),
    /// The agents of a user's that need no desktop.
    User(u32),
}

impl Domain {
    /// The domains whose jobs this user has running.
    pub(crate) fn all() -> [Self; 3] {
        let uid = unsafe { getuid() };
        [Self::System, Self::Gui(uid), Self::User(uid)]
    }

    pub(crate) fn gui() -> Self {
        Self::Gui(unsafe { getuid() })
    }

    /// The domain itself, as `launchctl` names it.
    pub(crate) fn name(self) -> String {
        match self {
            Self::System => "system".to_owned(),
            Self::Gui(uid) => format!("gui/{uid}"),
            Self::User(uid) => format!("user/{uid}"),
        }
    }

    /// A job in it, as `launchctl` names it.
    pub(crate) fn target(self, label: &str) -> String {
        format!("{}/{label}", self.name())
    }

    /// The domain and the label of a target, if it is in one of `all`.
    pub(crate) fn of_target(target: &str) -> Option<(Self, &str)> {
        Self::all().into_iter().find_map(|domain| {
            let label = target.strip_prefix(&domain.name())?.strip_prefix('/')?;
            valid_label(label).then_some((domain, label))
        })
    }
}

/// Whether a label may be part of a target: not one that names another.
pub(crate) fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && !label.starts_with('-')
        && !label
            .chars()
            .any(|c| c == '/' || c.is_whitespace() || c.is_control())
}

/// Where to load an agent that neither user domain has loaded. Aqua is
/// launchd's default and remains the choice when both sessions are allowed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum AgentSession {
    #[default]
    Aqua,
    Background,
    Other,
}

/// A launchd job may run both at intervals and on several calendar schedules.
/// Store only trigger kinds, even for large arrays of calendar entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Schedule {
    pub(crate) timed: bool,
    pub(crate) daily: bool,
    pub(crate) weekly: bool,
    pub(crate) monthly: bool,
}

impl Schedule {
    fn read(plist: &Dictionary) -> Self {
        let mut schedule = Self {
            timed: plist
                .get("StartInterval")
                .and_then(Value::as_unsigned_integer)
                .is_some_and(|seconds| seconds > 0),
            ..Self::default()
        };
        match plist.get("StartCalendarInterval") {
            Some(Value::Dictionary(entry)) => schedule.add_calendar(entry),
            Some(Value::Array(entries)) => {
                for entry in entries.iter().filter_map(Value::as_dictionary) {
                    schedule.add_calendar(entry);
                }
            }
            _ => {}
        }
        schedule
    }

    fn add_calendar(&mut self, entry: &Dictionary) {
        // Missing fields are wildcards. An invalid field is not a wildcard.
        let valid = entry.iter().all(|(key, value)| {
            let range = match key.as_str() {
                "Minute" => 0..=59,
                "Hour" => 0..=23,
                "Day" => 1..=31,
                "Weekday" => 0..=7,
                "Month" => 1..=12,
                _ => return false,
            };
            value
                .as_unsigned_integer()
                .is_some_and(|n| range.contains(&n))
        });
        if !valid || entry.is_empty() {
            return;
        }
        if entry.contains_key("Month") {
            // A particular month is not a monthly recurrence.
            self.timed = true;
        } else if entry.contains_key("Weekday") || entry.contains_key("Day") {
            // launchd matches either condition when both are specified.
            self.weekly |= entry.contains_key("Weekday");
            self.monthly |= entry.contains_key("Day");
        } else if entry.contains_key("Hour") {
            self.daily = true;
        } else {
            self.timed = true;
        }
    }
}

/// A job as its property list defines it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Job {
    pub(crate) label: String,
    pub(crate) file: PathBuf,
    /// The program and its arguments, the former as the first of them.
    pub(crate) command: Vec<String>,
    /// The account a daemon runs as, where not root.
    pub(crate) user: Option<String>,
    /// Started when it is loaded or kept running, rather than on demand.
    pub(crate) automatic: bool,
    pub(crate) schedule: Schedule,
    /// Off unless turned on (`Loaded::enabled`).
    pub(crate) disabled: bool,
    pub(crate) session: AgentSession,
}

impl Job {
    /// None for a property list that defines no job.
    pub(crate) fn read(file: &Path) -> Option<Self> {
        Self::of(file, Value::from_file(file).ok()?.as_dictionary()?)
    }

    fn of(file: &Path, plist: &Dictionary) -> Option<Self> {
        let text = |key: &str| plist.get(key).and_then(Value::as_string).map(str::to_owned);
        let flag = |key: &str| plist.get(key).and_then(Value::as_boolean).unwrap_or(false);
        let label = text("Label").filter(|label| valid_label(label))?;
        let mut command: Vec<String> = plist
            .get("ProgramArguments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|argument| argument.as_string().map(str::to_owned))
            .collect();
        // The program proper; the first argument is only what it is told.
        if let Some(program) = text("Program").or_else(|| text("BundleProgram")) {
            if command.is_empty() {
                command.push(program);
            } else {
                command[0] = program;
            }
        }
        let sessions: Vec<&str> = match plist.get("LimitLoadToSessionType") {
            Some(Value::Array(types)) => types.iter().filter_map(Value::as_string).collect(),
            Some(Value::String(one)) => vec![one],
            _ => Vec::new(),
        };
        // Kept running outright, or under conditions (a dictionary), which is
        // on demand but for the one that restarts it whenever it ends.
        let kept = match plist.get("KeepAlive") {
            Some(Value::Boolean(kept)) => *kept,
            Some(Value::Dictionary(conditions)) => conditions
                .get("SuccessfulExit")
                .and_then(Value::as_boolean)
                .is_some(),
            _ => false,
        };
        Some(Self {
            label,
            file: file.to_owned(),
            command,
            user: text("UserName"),
            automatic: kept || flag("RunAtLoad"),
            schedule: Schedule::read(plist),
            disabled: flag("Disabled"),
            session: if sessions.is_empty() || sessions.contains(&"Aqua") {
                AgentSession::Aqua
            } else if sessions.contains(&"Background") {
                AgentSession::Background
            } else {
                AgentSession::Other
            },
        })
    }

    /// The command as it would be typed.
    pub(crate) fn command_line(&self) -> String {
        command_line(&self.command)
    }
}

pub(crate) fn command_line(command: &[String]) -> String {
    let quoted = command.iter().map(|argument| {
        if argument.is_empty() || argument.contains([' ', '\t', '"']) {
            format!("\"{}\"", argument.replace('"', "\\\""))
        } else {
            argument.clone()
        }
    });
    quoted.collect::<Vec<_>>().join(" ")
}

/// The jobs a folder defines, by file name.
pub(crate) fn jobs(folder: &Path) -> Vec<Job> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "plist"))
        .collect();
    files.sort();
    files.iter().filter_map(|file| Job::read(file)).collect()
}

/// The folders with a domain's jobs; the two of a user's share theirs.
pub(crate) fn folders(domain: Domain) -> Vec<PathBuf> {
    if domain == Domain::System {
        return vec![
            "/System/Library/LaunchDaemons".into(),
            "/Library/LaunchDaemons".into(),
        ];
    }
    let mut folders = vec![
        "/System/Library/LaunchAgents".into(),
        "/Library/LaunchAgents".into(),
    ];
    folders.extend(user_folder());
    folders
}

/// Where the user's own agents are defined.
pub(crate) fn user_folder() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    home.is_absolute()
        .then(|| home.join("Library/LaunchAgents"))
}

/// What a domain has loaded.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Loaded {
    /// By label, the process of a running job, else 0.
    pub(crate) jobs: HashMap<String, u32>,
    /// The jobs somebody turned on or off, which outweighs their definitions.
    choices: HashMap<String, bool>,
}

impl Loaded {
    pub(crate) fn read(domain: Domain) -> Result<Self, ActionError> {
        let output = launchctl(&["print", &domain.name()])?;
        Ok(Self::of(&output))
    }

    /// The text is made of `name = {` blocks closed by a brace of the same
    /// indentation; the two of interest are directly within the outermost.
    fn of(text: &str) -> Self {
        let mut loaded = Self::default();
        let mut block = None;
        for line in text.lines() {
            match (block, line) {
                (_, "\t}") => block = None,
                (_, "\tservices = {") => block = Some(true),
                (_, "\tdisabled services = {") => block = Some(false),
                // The process, the last exit status and the label.
                (Some(true), _) => {
                    let mut fields = line.split_whitespace();
                    if let (Some(Ok(pid)), Some(_), Some(label), None) = (
                        fields.next().map(str::parse),
                        fields.next(),
                        fields.next(),
                        fields.next(),
                    ) {
                        loaded.jobs.insert(label.to_owned(), pid);
                    }
                }
                // `"label" => enabled`
                (Some(false), _) => {
                    let choice = line.trim().split_once(" => ").and_then(|(label, state)| {
                        let label = label.strip_prefix('"')?.strip_suffix('"')?;
                        let enabled = match state {
                            "enabled" | "false" => true,
                            "disabled" | "true" => false,
                            _ => return None,
                        };
                        Some((label.to_owned(), enabled))
                    });
                    loaded.choices.extend(choice);
                }
                (None, _) => {}
            }
        }
        loaded
    }

    /// Whether a job may start, given what its definition says.
    pub(crate) fn enabled(&self, label: &str, disabled: bool) -> bool {
        self.choices.get(label).copied().unwrap_or(!disabled)
    }
}

/// Where a job stands with its domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    Unloaded,
    /// Told to end and not gone yet. Its domain still lists it, with its
    /// process, but starts nothing for it and refuses to load it again.
    Ending,
    Loaded,
}

impl Standing {
    /// How long a job may take to end, as for a service of Windows. launchd
    /// kills one that ignores its signal after 5 s, unless the definition
    /// gives it longer.
    const ENDS_WITHIN: Duration = Duration::from_secs(20);

    fn read(domain: Domain, label: &str) -> Result<Self, ActionError> {
        let output = run(&["print", &domain.target(label)])?;
        match output.status.code() {
            Some(0) => Ok(Self::of(&String::from_utf8_lossy(&output.stdout))),
            // An answer here, no failure to take note of.
            Some(NO_SUCH_SERVICE) => Ok(Self::Unloaded),
            _ => Err(failed("print", &output)),
        }
    }

    fn of(text: &str) -> Self {
        // `SIGTERMed`, then `SIGKILLed`.
        if field(text, "state").is_some_and(|state| state.starts_with("SIG")) {
            Self::Ending
        } else {
            Self::Loaded
        }
    }

    /// Where a job stands once it is not about to end.
    pub(crate) fn settled(domain: Domain, label: &str) -> Result<Self, ActionError> {
        Self::wait(
            Self::ENDS_WITHIN,
            || Self::read(domain, label),
            |standing| standing != Self::Ending,
        )
    }

    /// Asks `read` until `done` with what it says, `limit` long at most.
    fn wait(
        limit: Duration,
        mut read: impl FnMut() -> Result<Self, ActionError>,
        done: impl Fn(Self) -> bool,
    ) -> Result<Self, ActionError> {
        const LONGEST: Duration = Duration::from_millis(250);
        let until = Instant::now() + limit;
        // Most jobs end at once.
        let mut pause = Duration::from_millis(10);
        loop {
            let standing = read()?;
            if done(standing) {
                return Ok(standing);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ActionError::ServiceStopTimeout);
            }
            std::thread::sleep(pause.min(left));
            pause = (pause * 2).min(LONGEST);
        }
    }
}

/// Loads a job from its definition; launchd starts it then if that says so.
pub(crate) fn load(domain: Domain, job: &Job) -> Result<(), ActionError> {
    // launchd says no more of a job that is off than of one it cannot read.
    if !Loaded::read(domain)?.enabled(&job.label, job.disabled) {
        return Err(ActionError::ServiceDisabled);
    }
    let file = job.file.to_str().ok_or(ActionError::Failed)?;
    match launchctl(&["bootstrap", &domain.name(), file]) {
        // Nor does it tell anyone but root why it loads nothing for them
        // into the system's domain.
        Err(ActionError::Launchd { code: 5 }) if domain == Domain::System => {
            Err(ActionError::AccessDenied)
        }
        outcome => outcome.map(drop),
    }
}

/// Ends a job and unloads it, and returns once it is gone: launchd itself
/// answers before that (`Standing::Ending`).
pub(crate) fn unload(domain: Domain, label: &str) -> Result<(), ActionError> {
    /// `EINPROGRESS`: it was already on its way.
    const IN_PROGRESS: i32 = 36;
    match launchctl(&["bootout", &domain.target(label)]) {
        Ok(_) | Err(ActionError::Launchd { code: IN_PROGRESS }) => Standing::wait(
            Standing::ENDS_WITHIN,
            || Standing::read(domain, label),
            |standing| standing == Standing::Unloaded,
        )
        .map(drop),
        Err(error) => Err(error),
    }
}

/// The value of a job's own line `name = value` in what is printed of it;
/// those of the blocks within are indented further.
fn field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        line.strip_prefix('\t')?
            .strip_prefix(name)?
            .strip_prefix(" = ")
    })
}

/// A job an application registered for itself, which no folder defines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Registered {
    /// The application's bundle identifier.
    pub(crate) application: String,
    /// The program, within the application.
    pub(crate) program: PathBuf,
}

impl Registered {
    /// None for a job that came about in another way.
    pub(crate) fn read(domain: Domain, label: &str) -> Option<Self> {
        Self::of(&launchctl(&["print", &domain.target(label)]).ok()?)
    }

    fn of(text: &str) -> Option<Self> {
        let field = |name| field(text, name);
        if field("managed_by")? != "com.apple.xpc.ServiceManagement" {
            return None;
        }
        // `Contents/MacOS/helper (mode: 2)`
        let program = field("program identifier")?;
        let program = program
            .rsplit_once(" (mode: ")
            .map_or(program, |(path, _)| path);
        Some(Self {
            application: field("parent bundle identifier")?.to_owned(),
            program: program.into(),
        })
    }
}

/// Runs `launchctl` and gives what it prints.
pub(crate) fn launchctl(arguments: &[&str]) -> Result<String, ActionError> {
    let output = run(arguments)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(failed(arguments[0], &output))
}

fn run(arguments: &[&str]) -> Result<Output, ActionError> {
    // `kickstart -k` waits for the job it starts again to end. Nothing else
    // asked of it takes long.
    crate::mac_tools::output(
        Command::new("/bin/launchctl")
            .args(arguments)
            .env("LC_ALL", "C"),
        Duration::from_secs(30),
    )
    .map_err(|_| ActionError::Failed)
}

/// Takes note of a failure. What was printed may name files of the user's:
/// the code says as much.
fn failed(verb: &str, output: &Output) -> ActionError {
    let code = output.status.code();
    crate::diagnostics::warn(
        "launchctl",
        format!("verb={verb}; exit={}", code.unwrap_or(-1)),
    );
    failure(code, &String::from_utf8_lossy(&output.stderr))
}

const NO_SUCH_SERVICE: i32 = 113;

/// What a failure means; `launchctl error <code>` names the codes. None is
/// that of a run that was cut short.
fn failure(code: Option<i32>, message: &str) -> ActionError {
    match code {
        // Not permitted, as such and by System Integrity Protection.
        Some(1 | 13 | 150) => ActionError::AccessDenied,
        // No such process, and no such service in the domain.
        Some(3 | NO_SUCH_SERVICE) => ActionError::NotFound,
        Some(119) => ActionError::ServiceDisabled,
        _ if message.contains("not permitted") || message.contains("not privileged") => {
            ActionError::AccessDenied
        }
        Some(code) => ActionError::Launchd { code },
        None => ActionError::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(xml: &str) -> Option<Job> {
        let text = format!("<plist version=\"1.0\"><dict>{xml}</dict></plist>");
        let value = Value::from_reader_xml(text.as_bytes()).unwrap();
        Job::of(Path::new("/x/a.plist"), value.as_dictionary().unwrap())
    }

    #[test]
    fn a_job_can_have_several_independent_schedules() {
        let schedule = |xml: &str| {
            job(&format!("<key>Label</key><string>a</string>{xml}"))
                .unwrap()
                .schedule
        };
        assert_eq!(
            schedule("<key>StartInterval</key><integer>3600</integer>"),
            Schedule {
                timed: true,
                ..Schedule::default()
            }
        );
        assert_eq!(
            schedule(
                "<key>StartCalendarInterval</key>
            <dict><key>Hour</key><integer>0</integer></dict>"
            ),
            Schedule {
                daily: true,
                ..Schedule::default()
            }
        );
        assert_eq!(
            schedule(
                "<key>StartCalendarInterval</key><array>
            <dict><key>Weekday</key><integer>7</integer><key>Day</key><integer>3</integer></dict>
            <dict><key>Day</key><integer>22</integer></dict>
            <dict><key>Month</key><integer>5</integer></dict>
            </array>"
            ),
            Schedule {
                weekly: true,
                monthly: true,
                timed: true,
                daily: false
            }
        );
        assert_eq!(
            schedule(
                "<key>StartInterval</key><integer>0</integer>
            <key>StartCalendarInterval</key><dict><key>Hour</key><integer>24</integer></dict>"
            ),
            Schedule::default()
        );
    }

    #[test]
    fn a_definition_gives_the_command_and_when_it_starts() {
        let sshd = job("<key>Label</key><string>com.openssh.sshd</string>
             <key>Disabled</key><true/>
             <key>Program</key><string>/usr/libexec/sshd-keygen-wrapper</string>
             <key>ProgramArguments</key><array><string>sshd</string><string>a b</string></array>")
        .unwrap();
        assert_eq!(
            sshd.command_line(),
            "/usr/libexec/sshd-keygen-wrapper \"a b\""
        );
        assert!(sshd.disabled && !sshd.automatic);
        assert_eq!(sshd.session, AgentSession::Aqua);

        let label = "<key>Label</key><string>a</string>";
        for (xml, automatic) in [
            ("<key>RunAtLoad</key><true/>", true),
            ("<key>KeepAlive</key><true/>", true),
            (
                "<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>",
                true,
            ),
            (
                "<key>KeepAlive</key><dict><key>Crashed</key><true/></dict>",
                false,
            ),
            ("<key>RunAtLoad</key><false/>", false),
        ] {
            assert_eq!(
                job(&format!("{label}{xml}")).unwrap().automatic,
                automatic,
                "{xml}"
            );
        }
        let session = |kind| format!("{label}<key>LimitLoadToSessionType</key>{kind}");
        for (xml, expected) in [
            ("<string>LoginWindow</string>", AgentSession::Other),
            ("<string>Background</string>", AgentSession::Background),
            (
                "<array><string>LoginWindow</string><string>Background</string></array>",
                AgentSession::Background,
            ),
            (
                "<array><string>Background</string><string>Aqua</string></array>",
                AgentSession::Aqua,
            ),
        ] {
            assert_eq!(job(&session(xml)).unwrap().session, expected, "{xml}");
        }
        // No job at all, and a label that would name another target.
        assert_eq!(job("<key>Version4</key><true/>"), None);
        assert_eq!(job("<key>Label</key><string>a/b</string>"), None);
    }

    #[test]
    fn a_domain_tells_its_jobs_and_what_was_turned_on_or_off() {
        let loaded = Loaded::of(
            "system = {
\ttype = system
\tsubdomains = {
\t\tpid/300
\t}

\tservices = {
\t\t       0      - \tcom.example.idle
\t\t     169      - \tcom.example.running
\t\t       0   (pe) \tcom.example.pending
\t\tgarbage
\t}

\tendpoints = {
\t\t   0x103    U   A com.example.port
\t}

\tdisabled services = {
\t\t\"com.example.off\" => disabled
\t\t\"com.example.on\" => enabled
\t\t\"com.example.odd\" => maybe
\t}
}",
        );
        let mut jobs: Vec<_> = loaded.jobs.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        jobs.sort_unstable();
        assert_eq!(
            jobs,
            [
                ("com.example.idle", 0),
                ("com.example.pending", 0),
                ("com.example.running", 169)
            ]
        );
        // What was chosen outweighs the definition, either way.
        assert!(loaded.enabled("com.example.on", true));
        assert!(!loaded.enabled("com.example.off", false));
        assert!(loaded.enabled("com.example.odd", false));
        assert!(!loaded.enabled("com.example.other", true));
    }

    #[test]
    fn a_job_of_an_applications_names_both() {
        let text = "system/com.example.helper = {
\tpath = (submitted by smd.94)
\tmanaged_by = com.apple.xpc.ServiceManagement
\tprogram identifier = Contents/My Helpers/helper (mode: 2)
\tparent bundle identifier = com.example.app
\tenvironment = {
\t\tmanaged_by = nobody
\t}
}";
        assert_eq!(
            Registered::of(text),
            Some(Registered {
                application: "com.example.app".into(),
                program: "Contents/My Helpers/helper".into(),
            })
        );
        assert_eq!(Registered::of("a = {\n\tpath = /Library/a.plist\n}"), None);
    }

    #[test]
    fn targets_name_a_job_of_this_users_domains_only() {
        let gui = Domain::gui();
        assert_eq!(Domain::of_target(&gui.target("a.b")), Some((gui, "a.b")));
        assert_eq!(
            Domain::of_target("system/a.b"),
            Some((Domain::System, "a.b"))
        );
        for target in [
            "a.b",
            "system/",
            "system/a/b",
            "system/a b",
            "gui/0/a",
            "system/-k",
            "pid/1/a",
        ] {
            assert_eq!(Domain::of_target(target), None, "{target}");
        }
    }

    #[test]
    fn failures_are_told_by_code_then_message() {
        for (code, message, error) in [
            (Some(150), "", ActionError::AccessDenied),
            (Some(113), "", ActionError::NotFound),
            (Some(119), "", ActionError::ServiceDisabled),
            (
                Some(125),
                "Boot-out failed: Operation not permitted",
                ActionError::AccessDenied,
            ),
            (
                Some(5),
                "Bootstrap failed: 5: Input/output error",
                ActionError::Launchd { code: 5 },
            ),
            (None, "", ActionError::Failed),
        ] {
            assert_eq!(failure(code, message), error, "{code:?}");
        }
    }

    #[test]
    fn a_job_told_to_end_is_not_taken_for_a_loaded_one() {
        let printed = |state: &str| {
            format!(
                "gui/501/a.b = {{\n\tactive count = 1\n\tstate = {state}\n\n\tendpoints = {{\n\t\tstate = SIGTERMed\n\t}}\n}}\n"
            )
        };
        for (state, standing) in [
            ("running", Standing::Loaded),
            ("not running", Standing::Loaded),
            ("spawn scheduled", Standing::Loaded),
            ("SIGTERMed", Standing::Ending),
            ("SIGKILLed", Standing::Ending),
        ] {
            assert_eq!(Standing::of(&printed(state)), standing, "{state}");
        }
    }

    #[test]
    fn a_job_is_waited_for_until_it_is_gone_or_the_time_is_up() {
        use Standing::{Ending, Loaded, Unloaded};
        let long = Duration::from_secs(60);
        let mut told = [Ending, Ending, Unloaded, Loaded].into_iter();
        let gone = Standing::wait(long, || Ok(told.next().unwrap()), |one| one == Unloaded);
        assert_eq!(gone, Ok(Unloaded));
        assert_eq!(told.next(), Some(Loaded), "asked no more than needed");

        let stuck = Standing::wait(
            Duration::from_millis(30),
            || Ok(Ending),
            |one| one != Ending,
        );
        assert_eq!(stuck, Err(ActionError::ServiceStopTimeout));
        let denied = Standing::wait(long, || Err(ActionError::AccessDenied), |_| true);
        assert_eq!(denied, Err(ActionError::AccessDenied));
    }

    #[test]
    fn this_machines_domains_are_read() {
        let system = Loaded::read(Domain::System).unwrap();
        assert!(system.jobs.len() > 50, "{} daemons", system.jobs.len());
        assert!(
            system
                .jobs
                .get("com.apple.logd")
                .is_some_and(|pid| *pid > 0)
        );
        let daemons = jobs(Path::new("/System/Library/LaunchDaemons"));
        let logd = daemons.iter().find(|job| job.label == "com.apple.logd");
        assert_eq!(logd.unwrap().command_line(), "/usr/libexec/logd");
    }
}
