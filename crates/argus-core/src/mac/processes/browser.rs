//! Chromium and Gecko child roles. KERN_PROCARGS2 already separated the
//! arguments, so quoted text, URLs and the environment are never tokenized.
use crate::WebViewRole as Role;

/// Accept a generic type switch only for a known browser binary or with
/// additional evidence from the browser engine. argv[0] is caller-controlled.
pub(super) fn role(name: &str, arguments: &[String]) -> Option<Role> {
    let mut kind = None;
    let mut utility = None;
    let mut extension = false;
    let mut chromium = false;
    let mut content = false;
    let mut gecko = false;
    let mut last = "";
    for arg in arguments
        .iter()
        .skip(1)
        .map(String::as_str)
        .take_while(|a| *a != "--")
    {
        last = arg;
        if let Some(value) = arg.strip_prefix("--type=") {
            if kind.replace(value).is_some_and(|old| old != value) {
                return None;
            }
        } else if let Some(value) = arg.strip_prefix("--utility-sub-type=") {
            if utility.replace(value).is_some_and(|old| old != value) {
                return None;
            }
        } else if arg == "--extension-process" {
            extension = true;
        } else if arg == "-contentproc" {
            content = true;
        } else if matches!(arg, "-parentBuildID" | "-ipcHandle" | "-childID") {
            gecko = true;
        } else if arg.starts_with("--renderer-client-id=")
            || arg.starts_with("--gpu-preferences=")
            || arg.starts_with("--mojo-platform-channel-handle=")
            || arg.starts_with("--field-trial-handle=")
            || arg.starts_with("--initial-client-data=")
        {
            chromium = true;
        }
    }
    if content {
        if kind.is_some() || !(gecko || matches!(name, "firefox" | "plugin-container")) {
            return None;
        }
        return match last {
            "tab" => Some(Role::Renderer),
            "gpu" => Some(Role::Gpu),
            "socket" => Some(Role::Network),
            "rdd" => Some(Role::Media),
            "utility" => Some(Role::Utility),
            "gmplugin" | "plugin" => Some(Role::Plugin),
            _ => None,
        };
    }
    let kind = kind?;
    let browser = name.split_once(" Helper").map_or(name, |(base, _)| base);
    if !(chromium
        || matches!(
            browser,
            "Google Chrome"
                | "Chromium"
                | "Microsoft Edge"
                | "Brave Browser"
                | "Opera"
                | "Vivaldi"
                | "Electron"
        )
        || (kind == "renderer" && extension)
        || (kind == "utility" && utility.is_some_and(|value| value.contains(".mojom."))))
    {
        return None;
    }
    Some(match kind {
        "renderer" if extension => Role::Extension,
        "renderer" => Role::Renderer,
        "gpu-process" => Role::Gpu,
        "crashpad-handler" => Role::Crashpad,
        "ppapi" | "ppapi-broker" => Role::Plugin,
        "utility" => match utility {
            Some("network.mojom.NetworkService") => Role::Network,
            Some("audio.mojom.AudioService") => Role::Audio,
            Some("storage.mojom.StorageService") => Role::Storage,
            Some(value)
                if value.starts_with("media.mojom.")
                    || value.starts_with("video_capture.mojom.") =>
            {
                Role::Media
            }
            _ => Role::Utility,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::{Role, role};

    fn parse(image: &str, flags: &[&str]) -> Option<Role> {
        let mut args = vec![String::from("Google Chrome")];
        args.extend(flags.iter().map(|s| s.to_string()));
        role(image, &args)
    }

    #[test]
    fn browser_helpers_are_classified_by_arguments_without_exposing_values() {
        assert_eq!(
            parse("Google Chrome Helper (Renderer)", &["--type=renderer"]),
            Some(Role::Renderer)
        );
        assert_eq!(
            parse(
                "Contoso Helper",
                &["--type=gpu-process", "--gpu-preferences=x"]
            ),
            Some(Role::Gpu)
        );
        assert_eq!(
            parse(
                "Contoso Helper",
                &["--extension-process", "--type=renderer"]
            ),
            Some(Role::Extension)
        );
        for (kind, expected) in [
            ("network.mojom.NetworkService", Role::Network),
            ("audio.mojom.AudioService", Role::Audio),
            ("storage.mojom.StorageService", Role::Storage),
            ("media.mojom.MediaService", Role::Media),
            ("other.mojom.Custom", Role::Utility),
        ] {
            assert_eq!(
                parse(
                    "Contoso",
                    &["--type=utility", &format!("--utility-sub-type={kind}")]
                ),
                Some(expected)
            );
        }
        assert_eq!(
            parse("plugin-container", &["-contentproc", "tab"]),
            Some(Role::Renderer)
        );
        assert_eq!(
            parse("Contoso", &["-contentproc", "-parentBuildID", "42", "rdd"]),
            Some(Role::Media)
        );
    }

    #[test]
    fn a_bare_type_spoofed_program_conflicting_switches_and_user_text_do_not_match() {
        assert_eq!(parse("export", &["--type=renderer"]), None);
        assert_eq!(
            parse(
                "export",
                &[
                    "--type=utility",
                    "--",
                    "--utility-sub-type=audio.mojom.AudioService"
                ]
            ),
            None
        );
        assert_eq!(parse("export", &["-contentproc", "tab"]), None);
        assert_eq!(
            parse("Chromium", &["--type=renderer", "--type=gpu-process"]),
            None
        );
        assert_eq!(parse("Chromium", &["--", "--type=renderer"]), None);
        assert_eq!(parse("Chromium", &["--note=example --type=renderer"]), None);
        assert_eq!(parse("Chromium", &["--type=unknown"]), None);
        assert_eq!(
            parse("Google Chrome", &["--profile-directory=Default"]),
            None
        );
    }
}
