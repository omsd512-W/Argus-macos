//! Which of the interface's choices this build can carry out, by the table
//! in `argus_core::features`.
//!
//! Menus are filtered where they open (`menus::tidy`) and dialogs where they
//! are asked for, so a new entry for something this system does not have
//! stays out without a check of its own.

use super::FrontendAction;
use argus_core::features::FEATURES;

impl FrontendAction {
    pub(super) fn offered(&self) -> bool {
        match self {
            Self::Invoke(command) => command.clone().into_request().0.supported(),
            Self::Dialog(kind, _) => dialog(kind),
            Self::SelectedDialog(kind) => dialog(kind),
            _ => true,
        }
    }
}

/// Whether a dialog, or the action named as one (`Desktop::open_dialog`),
/// does something here.
pub(super) fn dialog(kind: &str) -> bool {
    match kind {
        "closeConnection" => FEATURES.close_connection,
        "dump" => FEATURES.memory_dump,
        "debug" => FEATURES.debugger,
        "ioPriority" => FEATURES.io_priority,
        "memoryPriority" => FEATURES.memory_priority,
        "signOut" => FEATURES.sign_out,
        "taskDanger" => FEATURES.run_as,
        "deleteService" => FEATURES.delete_service,
        _ => true,
    }
}

/// Whether a setting changes anything here, by the name of its card
/// (`SectionCard::named`).
pub(super) fn setting(id: &str) -> bool {
    match id {
        "windowMotion" => FEATURES.window_motion,
        "hardwareAcceleration" | "graphicsAdapter" => FEATURES.graphics_choice,
        "updateCheck" | "updateRoute" | "updateProxy" | "customProxy" => FEATURES.updates,
        "updateChannel" => FEATURES.update_channels,
        "updateNotify" => FEATURES.update_notifications,
        "trayVisible" | "trayIcon" | "trayCard" | "trayMenu" => FEATURES.tray_styles,
        _ => true,
    }
}

/// Whether a step of the first start sets up something this build has.
pub(super) fn onboarding_step(step: &str) -> bool {
    match step {
        "components" => FEATURES.tray_styles,
        "update" => FEATURES.updates,
        "administrator" => FEATURES.administrator_mode,
        "privilege" | "sensors" => FEATURES.privileged_service,
        "taskManager" => FEATURES.replace_task_manager,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{dialog, onboarding_step, setting};
    use crate::app_command::{AppCommand, UiCommand};
    use crate::frontend::menus::tidy;
    use crate::frontend::{FrontendAction, MenuItem};
    use argus_core::services::StartType;
    use serde_json::json;

    const MAC: bool = cfg!(target_os = "macos");

    fn asks(kind: &str) -> MenuItem {
        MenuItem::new(kind, FrontendAction::Dialog(kind.into(), json!({})))
    }

    fn labels(items: &[MenuItem]) -> Vec<&str> {
        items
            .iter()
            .map(|item| if item.separator { "-" } else { &item.label })
            .collect()
    }

    fn start_type(start_type: StartType) -> AppCommand {
        AppCommand::SetServiceStartType {
            name: "x".into(),
            start_type,
        }
    }

    #[test]
    fn a_menu_leaves_out_what_this_system_does_not_have() {
        let close = FrontendAction::Invoke(UiCommand::CloseConnection {
            local_address: "127.0.0.1".into(),
            local_port: 1,
            remote_address: "127.0.0.1".into(),
            remote_port: 2,
        });
        let items = tidy(vec![
            asks("end"),
            MenuItem::separator(),
            MenuItem::new("close", close),
            asks("dump"),
            MenuItem::separator(),
            // Nothing is left to open here.
            MenuItem::new("I/O priority", FrontendAction::CloseOverlay)
                .submenu(vec![asks("ioPriority"), asks("ioPriority")]),
            MenuItem::new("copy", FrontendAction::CloseOverlay).submenu(vec![
                asks("note"),
                MenuItem::separator(),
                asks("signOut"),
            ]),
        ]);
        let expected: &[&str] = if MAC {
            &["end", "-", "copy"]
        } else {
            &["end", "-", "close", "dump", "-", "I/O priority", "copy"]
        };
        assert_eq!(labels(&items), expected);
        let copies: &[&str] = if MAC {
            &["note"]
        } else {
            &["note", "-", "signOut"]
        };
        assert_eq!(labels(&items.last().unwrap().children), copies);
    }

    #[test]
    fn windows_has_every_dialog_setting_and_step() {
        let steps: Vec<_> = crate::frontend::welcome::configuration()["onboardingSteps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step.as_str().unwrap())
            .collect();
        let shown: Vec<_> = steps
            .iter()
            .copied()
            .filter(|step| onboarding_step(step))
            .collect();
        if MAC {
            assert_eq!(
                shown,
                ["welcome", "display", "background", "update", "tips"]
            );
        } else {
            assert_eq!(shown, steps);
        }
        for kind in ["dump", "debug", "closeConnection", "deleteService"] {
            assert_eq!(dialog(kind), !MAC, "{kind}");
        }
        for id in [
            "graphicsAdapter",
            "updateChannel",
            "trayIcon",
            "windowMotion",
        ] {
            assert_eq!(setting(id), !MAC, "{id}");
        }
        assert!(setting("updateCheck") && setting("updateRoute"));
        // Both have what no field of the table is for.
        assert!(dialog("end") && dialog("task") && setting("theme"));
    }

    #[test]
    fn a_service_is_turned_on_and_off_without_start_types() {
        assert!(start_type(StartType::Auto).supported());
        assert!(start_type(StartType::Disabled).supported());
        assert_eq!(start_type(StartType::Manual).supported(), !MAC);
        assert_eq!(start_type(StartType::AutoDelayed).supported(), !MAC);
    }

    #[test]
    fn a_task_runs_as_the_user_everywhere() {
        use crate::tasks::{TaskIdentity, TaskOptions};
        let task = |identity, all_privileges| {
            AppCommand::RunTask(TaskOptions {
                command: "x".into(),
                identity,
                all_privileges,
                ..Default::default()
            })
            .supported()
        };
        assert!(task(TaskIdentity::Standard, false));
        assert_eq!(task(TaskIdentity::Administrator, false), !MAC);
        assert_eq!(task(TaskIdentity::Standard, true), !MAC);
    }

    /// Only here: on Windows these would act.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_host_refuses_what_the_menus_leave_out() {
        use crate::app_command::{BatchOperation, HostActionError, ProcessBatchRequest};
        use argus_core::actions::{ActionError, IoPriority, Priority};
        let dir = std::env::temp_dir().join(format!("argus-offered-{}", std::process::id()));
        let host =
            crate::native_runtime::Host::for_test("dev.argus.taskmanager.test.offered", &dir);
        let batch = |operation| {
            AppCommand::ProcessBatch(ProcessBatchRequest {
                kind: String::new(),
                operation,
                name: String::new(),
                priority: None,
                on: None,
                picked: None,
                targets: Vec::new(),
            })
        };
        for command in [
            batch(BatchOperation::SetIoPriority(IoPriority::Low)),
            AppCommand::CreateDump {
                pid: 1,
                create_time: 1,
            },
            AppCommand::DeleteService { name: "x".into() },
            start_type(StartType::Manual),
            AppCommand::OpenNativeTaskManager,
        ] {
            assert!(matches!(
                crate::commands::execute(&host, command),
                Err(HostActionError::Action(ActionError::UnsupportedPlatform))
            ));
        }
        assert!(batch(BatchOperation::SetPriority(Priority::Normal)).supported());
        let _ = std::fs::remove_dir_all(dir);
    }
}
