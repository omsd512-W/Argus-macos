//! What starts at logon or boot on macOS: the applications System Settings
//! lists under "Open at Login", and the agents and daemons that were installed
//! besides those of macOS itself.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use super::StartupItem;
use crate::{
    actions::ActionError,
    mac_apps,
    mac_background_items::{self, Item},
    mac_launchd::{
        AgentSession, Domain, Job, Loaded, Registered, jobs, launchctl, user_folder, valid_label,
    },
    meta::MetaStore,
};

/// An application, which only System Settings adds and removes.
const LOGIN_ITEM: &str = "loginItem";
/// The agents of this user, and those of every user.
const USER_AGENT: &str = "userAgent";
const COMMON_AGENT: &str = "commonAgent";
const DAEMON: &str = "daemon";

/// Where each kind of job is defined.
fn folders() -> Vec<(&'static str, PathBuf)> {
    let mut folders = vec![
        (COMMON_AGENT, PathBuf::from("/Library/LaunchAgents")),
        (DAEMON, PathBuf::from("/Library/LaunchDaemons")),
    ];
    folders.extend(user_folder().map(|folder| (USER_AGENT, folder)));
    folders
}

/// The domain the jobs of a location are loaded in.
fn domain(location: &str) -> Option<Domain> {
    match location {
        // Even those for every user run in each one's own session, where that
        // user may turn them off.
        USER_AGENT | COMMON_AGENT => Some(Domain::gui()),
        DAEMON => Some(Domain::System),
        _ => None,
    }
}

pub fn list(meta: &MetaStore) -> Vec<StartupItem> {
    // Only there with Full Disk Access; see `mac_background_items`.
    let background = mac_background_items::read();
    let mut items: Vec<StartupItem> = mac_apps::login_items()
        .into_iter()
        .map(|(name, file)| login_item(name, &file))
        .collect();
    // Without an answer, the definitions alone tell what is on.
    let agents = Loaded::read(Domain::gui()).unwrap_or_default();
    let daemons = Loaded::read(Domain::System).unwrap_or_default();
    let mut defined = Vec::new();
    for (location, folder) in folders() {
        defined.extend(jobs(&folder).into_iter().map(|job| (location, job)));
    }
    add_registered(&mut defined, &agents, &daemons, registered);
    for (location, job) in &defined {
        // An agent and a daemon may have one label.
        let item = background
            .iter()
            .find(|item| item.label == job.label && item.daemon == (*location == DAEMON));
        let loaded = if *location == DAEMON {
            &daemons
        } else {
            &agents
        };
        let entry = job_item(location, job, item, loaded);
        if !items.iter().any(|known| known.id == entry.id) {
            items.push(entry);
        }
    }
    for item in &mut items {
        let path = item.path.as_deref().filter(|_| item.exists);
        item.icon = path
            .and_then(|path| meta.get_or_request(path))
            .and_then(|meta| meta.icon);
    }
    items
}

/// Only a definition in the same launchd domain covers a registration.
/// Keep its actual location for the actions that act on the file.
fn add_registered(
    defined: &mut Vec<(&'static str, Job)>,
    agents: &Loaded,
    daemons: &Loaded,
    find: impl Fn(Domain, &str) -> Option<Job>,
) {
    for (location, scope, loaded) in [
        (USER_AGENT, Domain::gui(), agents),
        (DAEMON, Domain::System, daemons),
    ] {
        for label in loaded.jobs.keys().filter(|label| may_be_registered(label)) {
            let known = defined
                .iter()
                .any(|(place, job)| job.label == *label && domain(place) == Some(scope));
            if !known && let Some(job) = find(scope, label) {
                defined.push((location, job));
            }
        }
    }
}

/// Whether a job no folder here defines is worth asking about: macOS's own
/// jobs and opened applications are not.
fn may_be_registered(label: &str) -> bool {
    !label.starts_with("com.apple.") && !label.starts_with("application.") && valid_label(label)
}

/// launchd is asked about each job by itself, and says the same of it as long
/// as its application stays as it is.
const REGISTERED_AGE: Duration = Duration::from_secs(300);

type Asked = HashMap<(Domain, String), (Instant, Option<Registered>)>;

/// What launchd says of a job no folder defines, kept for a while.
fn ask_registered(domain: Domain, label: &str) -> Option<Registered> {
    static ASKED: Mutex<Option<Asked>> = Mutex::new(None);
    let key = (domain, label.to_owned());
    let recent = |asked: &mut Asked| {
        asked.retain(|_, (at, _)| at.elapsed() < REGISTERED_AGE);
        asked.get(&key).map(|(_, found)| found.clone())
    };
    let lock = || ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = lock().as_mut().and_then(recent) {
        return known;
    }
    let found = Registered::read(domain, label);
    lock()
        .get_or_insert_default()
        .insert(key, (Instant::now(), found.clone()));
    found
}

/// The job an application registered, which stays within the application.
fn registered(domain: Domain, label: &str) -> Option<Job> {
    let found = ask_registered(domain, label)?;
    let application = mac_apps::application(&found.application);
    let program = application.map_or(found.program.clone(), |path| path.join(&found.program));
    Some(Job {
        label: label.to_owned(),
        command: vec![program.to_string_lossy().into_owned()],
        ..Job::default()
    })
}

fn login_item(name: String, file: &Path) -> StartupItem {
    let path = file.to_string_lossy();
    StartupItem {
        id: format!("{LOGIN_ITEM}|{path}"),
        name,
        entry: file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        command: path.clone().into_owned(),
        path: Some(path.into_owned()),
        location: LOGIN_ITEM,
        triggers: vec!["logon"],
        enabled: true,
        blocked: Some("systemSettings"),
        exists: file.exists(),
        publisher: mac_apps::signer(file),
        ..StartupItem::default()
    }
}

fn job_item(
    location: &'static str,
    job: &Job,
    item: Option<&Item>,
    loaded: &Loaded,
) -> StartupItem {
    let program = job.command.first().map(PathBuf::from);
    let allowed = item.is_none_or(|item| item.allowed);
    StartupItem {
        id: format!("{location}|{}", job.label),
        name: job.label.clone(),
        entry: job
            .file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        command: job.command_line(),
        location,
        triggers: [
            (job.automatic && location == DAEMON, "boot"),
            (
                job.automatic && location != DAEMON && job.session == AgentSession::Aqua,
                "logon",
            ),
            (job.schedule.timed, "time"),
            (job.schedule.daily, "daily"),
            (job.schedule.weekly, "weekly"),
            (job.schedule.monthly, "monthly"),
        ]
        .into_iter()
        .filter_map(|(enabled, kind)| enabled.then_some(kind))
        .collect(),
        machine: location != USER_AGENT,
        enabled: allowed && loaded.enabled(&job.label, job.disabled),
        // Turned off in System Settings, it does not start whatever launchd
        // is told.
        blocked: (!allowed).then_some("systemSettings"),
        // A bare name is looked up where launchd looks, not here.
        exists: program
            .as_deref()
            .is_none_or(|path| path.is_relative() || path.exists()),
        publisher: item
            .and_then(|item| item.developer.clone())
            .or_else(|| mac_apps::signer(program.as_deref().filter(|path| path.is_absolute())?)),
        path: program
            .filter(|path| path.is_absolute())
            .map(|path| path.to_string_lossy().into_owned()),
        ..StartupItem::default()
    }
}

fn split(id: &str) -> Result<(&str, &str), ActionError> {
    let (location, label) = id.split_once('|').ok_or(ActionError::NotFound)?;
    if location == LOGIN_ITEM {
        return Err(ActionError::Refused);
    }
    if !valid_label(label) {
        return Err(ActionError::NotFound);
    }
    Ok((location, label))
}

/// Turns a job on or off from the next time it would start; one that runs is
/// left alone.
pub fn set_enabled(id: &str, enabled: bool) -> Result<(), ActionError> {
    let (location, label) = split(id)?;
    let domain = domain(location).ok_or(ActionError::NotFound)?;
    let verb = if enabled { "enable" } else { "disable" };
    launchctl(&[verb, &domain.target(label)]).map(drop)
}

/// Whether this user turned off the agent of this label, whatever its file
/// says.
pub fn agent_turned_off(label: &str) -> bool {
    Loaded::read(Domain::gui()).is_ok_and(|loaded| !loaded.enabled(label, false))
}

/// Moves a job's definition to the Trash. One within an application goes with
/// the application only. What already runs is left alone, as turning it off
/// does: it ends with the session.
pub fn delete(id: &str) -> Result<(), ActionError> {
    let (location, label) = split(id)?;
    let (_, folder) = folders()
        .into_iter()
        .find(|(known, _)| *known == location)
        .ok_or(ActionError::NotFound)?;
    let job = jobs(&folder).into_iter().find(|job| job.label == label);
    trash(&job.ok_or(ActionError::Refused)?.file)
}

fn trash(file: &Path) -> Result<(), ActionError> {
    use objc2::{
        class, msg_send,
        rc::{Retained, autoreleasepool},
        runtime::{AnyObject, NSObject},
    };
    // `NSFileManager` and `NSURL`.
    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    let path = mac_apps::Owned::string(file.to_str().ok_or(ActionError::Failed)?)
        .ok_or(ActionError::Failed)?;
    let code: Option<isize> = autoreleasepool(|_| unsafe {
        // A `CFString` is an `NSString`.
        let url: Retained<NSObject> =
            msg_send![class!(NSURL), fileURLWithPath: path.0.cast::<AnyObject>()];
        let manager: Retained<NSObject> = msg_send![class!(NSFileManager), defaultManager];
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let moved: bool = msg_send![
            &*manager,
            trashItemAtURL: &*url,
            resultingItemURL: std::ptr::null_mut::<*mut AnyObject>(),
            error: &raw mut error
        ];
        match (moved, error.is_null()) {
            (true, _) => None,
            (false, true) => Some(0),
            (false, false) => Some(msg_send![error, code]),
        }
    });
    match code {
        None => Ok(()),
        // NSFileNoSuchFileError and NSFileReadNoSuchFileError
        Some(4 | 260) => Err(ActionError::NotFound),
        // NSFileReadNoPermissionError and NSFileWriteNoPermissionError
        Some(257 | 513) => Err(ActionError::AccessDenied),
        Some(code) => {
            crate::diagnostics::warn("delete startup item", format!("NSError={code}"));
            Err(ActionError::Failed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> Job {
        Job {
            label: "com.example.agent".into(),
            file: "/Users/u/Library/LaunchAgents/agent.plist".into(),
            command: vec!["/nowhere/agent".into(), "--quiet".into()],
            ..Job::default()
        }
    }

    fn item() -> Item {
        Item {
            label: "com.example.agent".into(),
            developer: Some("Example Ltd".into()),
            allowed: true,
            daemon: false,
        }
    }

    #[test]
    fn triggers_depend_on_the_launch_domain_and_the_schedule() {
        let mut job = job();
        let triggers = |location, job: &Job| {
            job_item(location, job, Some(&item()), &Loaded::default()).triggers
        };
        assert!(triggers(USER_AGENT, &job).is_empty());
        job.automatic = true;
        job.schedule.daily = true;
        job.schedule.weekly = true;
        assert_eq!(triggers(COMMON_AGENT, &job), ["logon", "daily", "weekly"]);
        assert_eq!(triggers(DAEMON, &job), ["boot", "daily", "weekly"]);
        job.session = AgentSession::Other;
        assert_eq!(triggers(USER_AGENT, &job), ["daily", "weekly"]);
    }

    #[test]
    fn a_job_is_named_by_its_label_and_place() {
        let entry = job_item(USER_AGENT, &job(), Some(&item()), &Loaded::default());
        assert_eq!(entry.id, "userAgent|com.example.agent");
        assert_eq!(entry.entry, "agent.plist");
        assert_eq!(entry.command, "/nowhere/agent --quiet");
        assert_eq!(entry.publisher.as_deref(), Some("Example Ltd"));
        assert!(entry.enabled && entry.blocked.is_none() && !entry.machine);
        assert!(!entry.exists);
        // A bare name cannot be told missing, nor who signed it.
        let mut bare = job();
        bare.command[0] = "agent".into();
        let entry = job_item(DAEMON, &bare, None, &Loaded::default());
        assert!(entry.exists && entry.machine);
        assert_eq!((entry.path, entry.publisher), (None, None));
    }

    #[test]
    fn a_label_can_be_registered_in_both_domains() {
        let mut loaded = Loaded::default();
        loaded.jobs.insert(job().label, 42);
        for location in [None, Some(USER_AGENT), Some(COMMON_AGENT), Some(DAEMON)] {
            let mut definitions: Vec<_> =
                location.into_iter().map(|place| (place, job())).collect();
            add_registered(&mut definitions, &loaded, &loaded, |scope, label| {
                assert_ne!(location.and_then(domain), Some(scope));
                Some(Job {
                    label: label.into(),
                    ..Job::default()
                })
            });
            assert_eq!(definitions.len(), 2);
            let places: Vec<_> = definitions.iter().map(|(place, _)| *place).collect();
            assert!(places.contains(&DAEMON));
            assert!(
                places.contains(
                    &location
                        .filter(|place| *place == COMMON_AGENT)
                        .unwrap_or(USER_AGENT)
                )
            );
        }
    }

    #[test]
    fn the_jobs_of_macos_and_opened_applications_are_left_out() {
        assert!(may_be_registered("eu.example.Helper"));
        assert!(!may_be_registered("com.apple.logd"));
        assert!(!may_be_registered("application.com.example.app.1.2"));
    }

    #[test]
    fn what_system_settings_turned_off_is_off_and_stays_to_it() {
        let item = Item {
            allowed: false,
            ..item()
        };
        let entry = job_item(USER_AGENT, &job(), Some(&item), &Loaded::default());
        assert!(!entry.enabled);
        assert_eq!(entry.blocked, Some("systemSettings"));
    }

    #[test]
    fn identifiers_lead_to_jobs_only() {
        assert!(matches!(
            set_enabled("loginItem|com.example.app", false),
            Err(ActionError::Refused)
        ));
        for id in ["userAgent", "userAgent|a/b", "hkcuRun|a", "userAgent|"] {
            assert!(
                matches!(set_enabled(id, false), Err(ActionError::NotFound)),
                "{id}"
            );
        }
        assert!(matches!(
            delete("userAgent|com.example.argus-has-no-such-job"),
            Err(ActionError::Refused)
        ));
    }

    #[test]
    fn a_deleted_definition_goes_to_the_trash() {
        let name = format!("argus-trash-test-{}.plist", std::process::id());
        let file = std::env::temp_dir().join(&name);
        std::fs::write(&file, "").unwrap();
        trash(&file).unwrap();
        assert!(!file.exists());
        assert!(matches!(trash(&file), Err(ActionError::NotFound)));
        if let Some(home) = std::env::var_os("HOME") {
            let _ = std::fs::remove_file(Path::new(&home).join(".Trash").join(name));
        }
    }
}
