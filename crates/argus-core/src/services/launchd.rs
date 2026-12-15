//! launchd's jobs as services: the system's daemons and this user's agents.
//!
//! A service is named by its target (`system/com.openssh.sshd`), as the same
//! label may be loaded in more than one domain, and shown by its label. A job
//! that runs when needed counts as started by hand: launchd knows no other
//! start types than that, at load, and off.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use super::{ServiceAction, ServiceInfo, StartType};
use crate::{
    actions::ActionError,
    mac_launchd::{
        AgentSession, Domain, Job, Loaded, Standing, folders, jobs, launchctl, load, unload,
    },
};

/// Some nine hundred property lists define the jobs. They are read again when
/// their folder changed, and after this long for those edited in place.
const DEFINITIONS_AGE: Duration = Duration::from_secs(60);

struct Folder {
    modified: Option<SystemTime>,
    read: Instant,
    jobs: Arc<[Job]>,
}

pub struct ServiceCatalog {
    agents: Vec<PathBuf>,
    daemons: Vec<PathBuf>,
    folders: Mutex<HashMap<PathBuf, Folder>>,
}

impl Default for ServiceCatalog {
    fn default() -> Self {
        Self {
            agents: folders(Domain::gui()),
            daemons: folders(Domain::System),
            folders: Mutex::default(),
        }
    }
}

impl ServiceCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// What launchd has loaded is asked every time; only the definitions are
    /// kept, and no change made here edits them.
    pub fn invalidate(&self, _name: &str) {}

    fn locations(&self, domain: Domain) -> &[PathBuf] {
        match domain {
            Domain::System => &self.daemons,
            Domain::Gui(_) | Domain::User(_) => &self.agents,
        }
    }

    fn jobs(&self, folder: &Path) -> Arc<[Job]> {
        let modified = std::fs::metadata(folder)
            .and_then(|metadata| metadata.modified())
            .ok();
        let mut folders = self.folders.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(known) = folders.get(folder)
            && known.modified == modified
            && known.read.elapsed() < DEFINITIONS_AGE
        {
            return known.jobs.clone();
        }
        let jobs: Arc<[Job]> = jobs(folder).into();
        folders.insert(
            folder.to_owned(),
            Folder {
                modified,
                read: Instant::now(),
                jobs: jobs.clone(),
            },
        );
        jobs
    }

    pub fn list(&self) -> Result<Vec<ServiceInfo>, ActionError> {
        let mut services = Vec::new();
        let mut user_agents = Loaded::default();
        // The domain without a desktop first: an agent it has loaded is not
        // missing from the one with.
        let [system, gui, user] = Domain::all();
        for domain in [user, gui, system] {
            let loaded = match Loaded::read(domain) {
                Ok(loaded) => loaded,
                // A user logged on remotely has no desktop session.
                Err(_) if domain != Domain::System => Loaded::default(),
                Err(error) => return Err(error),
            };
            let folders: Vec<_> = self
                .locations(domain)
                .iter()
                .map(|folder| self.jobs(folder))
                .collect();
            let mut defined: HashMap<&str, &Job> = HashMap::new();
            for job in folders.iter().flat_map(|jobs| jobs.iter()) {
                defined.entry(&job.label).or_insert(job);
            }
            for (label, pid) in &loaded.jobs {
                if is_service(label) {
                    let job = defined.get(label.as_str()).copied();
                    services.push(service(domain, label, Some(*pid), job, &loaded));
                }
            }
            if domain == user {
                user_agents = loaded;
                continue;
            }
            for (label, job) in defined {
                if loaded.jobs.contains_key(label) {
                    continue;
                }
                // Stopping unloads a job. The next Start uses this row's
                // domain, even after Argus itself has been restarted.
                let (scope, choices) = if domain == system {
                    (system, &loaded)
                } else if user_agents.jobs.contains_key(label) {
                    continue;
                } else {
                    match job.session {
                        AgentSession::Aqua => (gui, &loaded),
                        AgentSession::Background => (user, &user_agents),
                        AgentSession::Other => continue,
                    }
                };
                services.push(service(scope, label, None, Some(job), choices));
            }
        }
        services.sort_by_cached_key(|service| service.display_name.to_lowercase());
        Ok(services)
    }

    fn definition(&self, domain: Domain, label: &str) -> Option<Job> {
        for folder in self.locations(domain) {
            let jobs = self.jobs(folder);
            let Some(known) = jobs.iter().find(|job| job.label == label) else {
                continue;
            };
            // An in-place edit leaves the directory timestamp unchanged.
            // Recheck the selected file before acting on its label or Disabled.
            let current = Job::read(&known.file);
            if current.as_ref() != Some(known) {
                self.folders
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(folder);
            }
            return current.filter(|job| job.label == label);
        }
        None
    }

    pub fn control(&self, name: &str, action: ServiceAction) -> Result<(), ActionError> {
        let (domain, label) = Domain::of_target(name).ok_or(ActionError::NotFound)?;
        let target = domain.target(label);
        match action {
            ServiceAction::Start | ServiceAction::Restart => {
                let again = action == ServiceAction::Restart;
                start(domain, label, again, || self.definition(domain, label))?;
            }
            // Ending its process instead would have launchd start the next one
            // for every job it keeps running. A job no file defines, though,
            // could not be loaded again: an application registered it, or
            // submitted it as it ran.
            ServiceAction::Stop => {
                if self.definition(domain, label).is_some() {
                    unload(domain, label)?;
                } else {
                    launchctl(&["kill", "SIGTERM", &target])?;
                }
            }
        }
        Ok(())
    }

    /// Turns a job off, or on again: when it then starts is up to its
    /// definition.
    pub fn set_start_type(&self, name: &str, start: StartType) -> Result<(), ActionError> {
        let (domain, label) = Domain::of_target(name).ok_or(ActionError::NotFound)?;
        let verb = match start {
            StartType::Disabled => "disable",
            StartType::Auto | StartType::AutoDelayed | StartType::Manual => "enable",
        };
        launchctl(&[verb, &domain.target(label)]).map(drop)
    }
}

/// Starts a job, loading it first if it is not: stopping unloads it. With
/// `again`, one that runs is ended before.
fn start(
    domain: Domain,
    label: &str,
    again: bool,
    definition: impl FnOnce() -> Option<Job>,
) -> Result<(), ActionError> {
    let target = domain.target(label);
    if Standing::settled(domain, label)? == Standing::Unloaded {
        load(domain, &definition().ok_or(ActionError::NotFound)?)?;
    } else if again {
        return launchctl(&["kickstart", "-k", &target]).map(drop);
    }
    launchctl(&["kickstart", &target]).map(drop)
}

/// Nothing is kept beyond the catalog itself.
pub fn sweep_caches() {}

/// Whether a loaded job is a service: not an application that was opened, nor
/// one of several instances of a service, named by a UUID after its label.
fn is_service(label: &str) -> bool {
    let instance = label.rsplit_once('.').is_some_and(|(_, last)| {
        last.len() == 36
            && last.bytes().enumerate().all(|(index, byte)| match index {
                8 | 13 | 18 | 23 => byte == b'-',
                _ => byte.is_ascii_hexdigit(),
            })
    });
    !instance && !label.starts_with("application.")
}

/// `pid` is that of a loaded job, 0 while it does not run.
fn service(
    domain: Domain,
    label: &str,
    pid: Option<u32>,
    job: Option<&Job>,
    loaded: &Loaded,
) -> ServiceInfo {
    let pid = pid.unwrap_or(0);
    let start_type = if loaded.enabled(label, job.is_some_and(|job| job.disabled)) {
        job.map(|job| if job.automatic { "auto" } else { "manual" })
    } else {
        Some("disabled")
    };
    ServiceInfo {
        name: domain.target(label),
        display_name: label.to_owned(),
        state: if pid > 0 { "running" } else { "stopped" },
        start_type,
        pid,
        path: job
            .filter(|job| !job.command.is_empty())
            .map(|job| job.command_line().into()),
        account: job
            .filter(|_| domain == Domain::System)
            .map(|job| job.user.as_deref().unwrap_or("root").into()),
        can_stop: pid > 0,
        ..ServiceInfo::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn applications_and_instances_are_no_services() {
        assert!(is_service("com.apple.logd"));
        assert!(is_service("eu.example.Helper-2"));
        assert!(!is_service(
            "application.com.apple.finder.1152921500311879698"
        ));
        assert!(!is_service(
            "com.apple.mdworker.shared.16000000-0200-0000-0000-000000000000"
        ));
    }

    #[test]
    fn a_job_without_a_definition_has_no_start_type() {
        let loaded = Loaded::default();
        let unknown = service(Domain::System, "a.b", Some(7), None, &loaded);
        assert_eq!((unknown.start_type, unknown.account), (None, None));
        assert_eq!((unknown.state, unknown.pid), ("running", 7));
        assert_eq!(unknown.name, "system/a.b");

        let job = Job {
            label: "a.b".into(),
            command: vec!["/usr/bin/true".into()],
            disabled: true,
            automatic: true,
            ..Job::default()
        };
        let off = service(Domain::System, "a.b", None, Some(&job), &loaded);
        assert_eq!((off.start_type, off.state), (Some("disabled"), "stopped"));
        assert_eq!(off.account.as_deref(), Some("root"));
        assert!(!off.can_stop);
    }

    #[test]
    fn this_machines_services_are_listed_with_their_processes() {
        let catalog = ServiceCatalog::new();
        let services = catalog.list().unwrap();
        let logd = services
            .iter()
            .find(|service| service.name == "system/com.apple.logd")
            .unwrap();
        assert_eq!((logd.state, logd.start_type), ("running", Some("auto")));
        assert_eq!(logd.path.as_deref(), Some("/usr/libexec/logd"));
        assert!(logd.pid > 0);
        let names: HashSet<&str> = services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.len(), services.len(), "a name stands for one service");
    }

    #[test]
    fn a_service_of_another_domain_is_not_found() {
        let catalog = ServiceCatalog::new();
        for name in ["com.apple.logd", "gui/0/com.apple.logd", "system/../x"] {
            assert!(matches!(
                catalog.control(name, ServiceAction::Stop),
                Err(ActionError::NotFound)
            ));
        }
    }

    /// A private LaunchAgents folder. The catalog still reads the actual
    /// launchd domains, but never needs to write in the user's Library.
    struct Agent {
        folder: PathBuf,
        label: String,
    }

    impl Agent {
        fn new(name: &str) -> Self {
            let label = format!("dev.argus.taskmanager.test.{name}.{}", std::process::id());
            let folder = std::env::temp_dir().join(&label);
            std::fs::create_dir(&folder).unwrap();
            Self { folder, label }
        }

        fn write(&self, label: &str, session: &str, disabled: bool) {
            let text = format!(
                r#"<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array><string>/bin/sleep</string><string>60</string></array>
<key>LimitLoadToSessionType</key><string>{session}</string>
<key>RunAtLoad</key><true/>
<key>Disabled</key><{disabled}/>
</dict></plist>"#
            );
            std::fs::write(self.folder.join("agent.plist"), text).unwrap();
        }

        fn catalog(&self) -> ServiceCatalog {
            ServiceCatalog {
                agents: vec![self.folder.clone()],
                daemons: Vec::new(),
                folders: Mutex::default(),
            }
        }

        fn row(&self, catalog: &ServiceCatalog) -> ServiceInfo {
            let mut rows = catalog
                .list()
                .unwrap()
                .into_iter()
                .filter(|row| row.display_name == self.label);
            let row = rows.next().unwrap();
            assert!(rows.next().is_none());
            row
        }
    }

    impl Drop for Agent {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.folder.join("agent.plist"));
            let _ = std::fs::remove_dir(&self.folder);
        }
    }

    #[test]
    fn an_unloaded_agent_is_listed_in_its_session() {
        let [_, gui, user] = Domain::all();
        let agent = Agent::new("sessions");
        for (session, domain) in [("Background", user), ("Aqua", gui)] {
            agent.write(&agent.label, session, false);
            let row = agent.row(&agent.catalog());
            assert_eq!(row.name, domain.target(&agent.label));
            assert_eq!(row.state, "stopped");
        }
    }

    #[test]
    fn controls_recheck_a_definition_edited_in_place() {
        let agent = Agent::new("edited");
        let catalog = agent.catalog();
        agent.write(&agent.label, "Aqua", true);
        let cached = catalog.jobs(&agent.folder);
        assert!(cached[0].disabled);
        let definition = || catalog.definition(Domain::gui(), &agent.label);
        agent.write(&agent.label, "Aqua", false);
        assert!(Arc::ptr_eq(&cached, &catalog.jobs(&agent.folder)));
        assert!(!definition().unwrap().disabled);
        assert!(!catalog.jobs(&agent.folder)[0].disabled);
        agent.write(&agent.label, "Aqua", true);
        assert!(definition().unwrap().disabled);
        agent.write("dev.argus.taskmanager.test.different", "Aqua", false);
        assert!(definition().is_none());
    }

    #[test]
    #[ignore = "loads a private background agent into this user's launchd"]
    fn a_background_agent_starts_again_from_its_refreshed_row() {
        struct Unload<'a>(Domain, &'a str);
        impl Drop for Unload<'_> {
            fn drop(&mut self) {
                let _ = unload(self.0, self.1);
            }
        }
        let [_, _, user] = Domain::all();
        let agent = Agent::new("background");
        let _cleanup = Unload(user, &agent.label);
        let catalog = agent.catalog();
        agent.write(&agent.label, "Background", true);
        let target = agent.row(&catalog).name;
        assert_eq!(target, user.target(&agent.label));
        assert_eq!(
            catalog.control(&target, ServiceAction::Start),
            Err(ActionError::ServiceDisabled)
        );
        agent.write(&agent.label, "Background", false);
        let start_from_list = |catalog: &ServiceCatalog| {
            let stopped = agent.row(catalog);
            assert_eq!(stopped.name, target);
            catalog
                .control(&stopped.name, ServiceAction::Start)
                .unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                let row = agent.row(catalog);
                assert_eq!(row.name, target);
                if row.pid > 0 {
                    return row.pid;
                }
                assert!(Instant::now() < until, "agent did not start");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let first = start_from_list(&catalog);
        catalog.control(&target, ServiceAction::Stop).unwrap();
        assert_eq!(agent.row(&catalog).state, "stopped");
        let second = start_from_list(&agent.catalog());
        assert_ne!(first, second);
        catalog.control(&target, ServiceAction::Stop).unwrap();
        agent.write(&agent.label, "Background", true);
        assert_eq!(
            catalog.control(&target, ServiceAction::Start),
            Err(ActionError::ServiceDisabled)
        );
    }

    /// A job of its own loaded into this session, and gone when this is.
    struct OwnJob(Job);

    impl OwnJob {
        fn new(name: &str, command: &str) -> Self {
            let label = format!("dev.argus.taskmanager.test.{name}.{}", std::process::id());
            let file = std::env::temp_dir().join(format!("{label}.plist"));
            let text = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array>
<string>/bin/sh</string><string>-c</string><string>{command}</string>
</array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
</dict></plist>"#
            );
            std::fs::write(&file, text).unwrap();
            Self(Job::read(&file).unwrap())
        }

        fn start(&self) -> Result<(), ActionError> {
            start(Domain::gui(), &self.0.label, false, || Some(self.0.clone()))
        }

        fn pid(&self) -> Option<u32> {
            let loaded = Loaded::read(Domain::gui()).unwrap();
            loaded.jobs.get(&self.0.label).copied()
        }
    }

    impl Drop for OwnJob {
        fn drop(&mut self) {
            let _ = unload(Domain::gui(), &self.0.label);
            let _ = std::fs::remove_file(&self.0.file);
        }
    }

    /// Stopped and started again at once, however long the job takes to end.
    #[test]
    #[ignore = "loads jobs into this session's launchd, and waits for them to end"]
    fn a_stopped_job_starts_again() {
        for (name, command) in [
            ("prompt", "exec sleep 1000"),
            (
                "slow",
                "trap 'sleep 1; exit 0' TERM; while :; do sleep 0.1; done",
            ),
            ("deaf", "trap '' TERM; while :; do sleep 1; done"),
        ] {
            let job = OwnJob::new(name, command);
            let target = Domain::gui().target(&job.0.label);
            job.start().unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let first = job.pid().filter(|pid| *pid > 0).expect(name);

            unload(Domain::gui(), &job.0.label).unwrap();
            assert_eq!(job.pid(), None, "{name} is gone once stopped");
            job.start().unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let second = job.pid().filter(|pid| *pid > 0).expect(name);
            assert_ne!(first, second, "{name}");

            // Stopped by someone else, who does not wait for it to end.
            launchctl(&["bootout", &target]).unwrap();
            job.start().unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let third = job.pid().filter(|pid| *pid > 0).expect(name);
            assert_ne!(second, third, "{name}");
        }
    }

    #[test]
    fn a_job_that_is_off_is_told_from_one_that_fails() {
        let mut job = OwnJob::new("off", "exec sleep 1000");
        job.0.disabled = true;
        assert_eq!(job.start(), Err(ActionError::ServiceDisabled));
        assert_eq!(job.pid(), None);
    }
}
