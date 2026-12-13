//! launchd's jobs as services: the system's daemons and this user's agents.
//!
//! A service is named by its target (`system/com.openssh.sshd`), as the same
//! label may be loaded in more than one domain, and shown by its label. A job
//! that runs when needed counts as started by hand: launchd knows no other
//! start types than that, at load, and off.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use super::{ServiceAction, ServiceInfo, StartType};
use crate::{
    actions::ActionError,
    mac_launchd::{Domain, Job, Loaded, folders, jobs, launchctl},
};

/// Some nine hundred property lists define the jobs. They are read again when
/// their folder changed, and after this long for those edited in place.
const DEFINITIONS_AGE: Duration = Duration::from_secs(60);

struct Folder {
    modified: Option<SystemTime>,
    read: Instant,
    jobs: Arc<[Job]>,
}

#[derive(Default)]
pub struct ServiceCatalog {
    folders: Mutex<HashMap<PathBuf, Folder>>,
}

impl ServiceCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// What launchd has loaded is asked every time; only the definitions are
    /// kept, and no change made here edits them.
    pub fn invalidate(&self, _name: &str) {}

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
        let mut agents = HashSet::new();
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
            let folders: Vec<_> = folders(domain)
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
                agents.extend(loaded.jobs.into_keys());
                continue;
            }
            for (label, job) in defined {
                let elsewhere = domain == gui && (job.elsewhere || agents.contains(label));
                if !elsewhere && !loaded.jobs.contains_key(label) {
                    services.push(service(domain, label, None, Some(job), &loaded));
                }
            }
        }
        services.sort_by_cached_key(|service| service.display_name.to_lowercase());
        Ok(services)
    }

    fn definition(&self, domain: Domain, label: &str) -> Option<Job> {
        folders(domain)
            .iter()
            .flat_map(|folder| self.jobs(folder).to_vec())
            .find(|job| job.label == label)
    }

    pub fn control(&self, name: &str, action: ServiceAction) -> Result<(), ActionError> {
        let (domain, label) = Domain::of_target(name).ok_or(ActionError::NotFound)?;
        let target = domain.target(label);
        match action {
            ServiceAction::Start | ServiceAction::Restart => {
                // Stopping unloads a job, so starting has to load it again.
                let loaded = Loaded::read(domain)?.jobs.contains_key(label);
                if !loaded {
                    let job = self.definition(domain, label);
                    let file = job.ok_or(ActionError::NotFound)?.file;
                    let file = file.to_str().ok_or(ActionError::Failed)?;
                    launchctl(&["bootstrap", &domain.name(), file])?;
                }
                if loaded && action == ServiceAction::Restart {
                    launchctl(&["kickstart", "-k", &target])?;
                } else {
                    launchctl(&["kickstart", &target])?;
                }
            }
            // Ending its process instead would have launchd start the next one
            // for every job it keeps running. A job no file defines, though,
            // could not be loaded again: an application registered it, or
            // submitted it as it ran.
            ServiceAction::Stop => {
                if self.definition(domain, label).is_some() {
                    launchctl(&["bootout", &target])?;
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
}
