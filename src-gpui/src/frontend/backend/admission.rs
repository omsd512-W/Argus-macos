//! What becomes of a request whose answer is already being asked for.
//!
//! A read held under an answer is asked once at a time: another read while
//! one is in flight would only bring the same answer again. The settings
//! (`Answer::Settings`) are different: every settings command answers with
//! them, so a request for them is usually a change the user made, and a
//! change is never dropped.
//!
//! - A command answered on the interface thread
//!   (`AppCommand::is_main_thread`: theme, language, hotkey) is sent at once.
//!   Its answer is read on that thread as it lands, so it is never older than
//!   an answer still on its way.
//! - Any other settings command waits until the one in flight has answered,
//!   and the waiting ones then go in the order they were made. Their answer
//!   is read on the background thread that carried them out; were two in
//!   flight at once, the earlier read could land last and show the settings
//!   from before the other change.

use super::Answer;

/// What `request` does with a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::frontend) enum Admission {
    Send,
    /// Sent once no settings command is in flight (`Desktop::settings_queue`).
    Queue,
    /// This platform has no such answer, or the read is already in flight.
    Skip,
}

/// What becomes of a request held under `cache`, given whether a request for
/// that answer is in flight and whether the command is answered on the
/// interface thread.
pub(in crate::frontend) fn admit(
    cache: Option<&Answer>,
    awaited: bool,
    on_main: bool,
) -> Admission {
    match cache {
        None => Admission::Send,
        Some(answer) if !answer.available() => Admission::Skip,
        Some(_) if !awaited => Admission::Send,
        Some(Answer::Settings) if on_main => Admission::Send,
        Some(Answer::Settings) => Admission::Queue,
        Some(_) => Admission::Skip,
    }
}

#[cfg(test)]
mod tests {
    use super::{Admission, Answer, admit};

    #[test]
    fn requests_go_at_once_when_nothing_awaits_their_answer() {
        for on_main in [false, true] {
            assert_eq!(admit(None, false, on_main), Admission::Send);
            assert_eq!(
                admit(Some(&Answer::Settings), false, on_main),
                Admission::Send
            );
            assert_eq!(
                admit(Some(&Answer::HistoryUsage), false, on_main),
                Admission::Send
            );
        }
    }

    #[test]
    fn platform_status_is_neither_requested_nor_awaited_where_unavailable() {
        use crate::frontend::held::Held;
        let mut held = Held::fresh();
        for answer in [
            Answer::Privilege,
            Answer::Taskmgr,
            Answer::Administrator,
            Answer::Debugger,
        ] {
            let absent = cfg!(target_os = "macos");
            for on_main in [true, false] {
                assert_eq!(
                    admit(Some(&answer), false, on_main),
                    if absent {
                        Admission::Skip
                    } else {
                        Admission::Send
                    }
                );
            }
            assert_eq!(held.has(&answer), absent);
            held.forget(&answer);
            assert_eq!(held.has(&answer), absent);
        }
    }

    #[test]
    fn a_settings_change_in_flight_never_drops_another() {
        // Theme, language and hotkey: answered on the interface thread.
        assert_eq!(admit(Some(&Answer::Settings), true, true), Admission::Send);
        // Toggles, tray, monitors, rules, history options: in turn.
        assert_eq!(
            admit(Some(&Answer::Settings), true, false),
            Admission::Queue
        );
    }

    #[test]
    fn a_read_in_flight_still_stands_for_the_same_read() {
        for on_main in [false, true] {
            assert_eq!(
                admit(Some(&Answer::Privilege), true, on_main),
                Admission::Skip
            );
            assert_eq!(
                admit(Some(&Answer::DiskDetails(0)), true, on_main),
                Admission::Skip
            );
        }
        // Without a held answer nothing is shared.
        assert_eq!(admit(None, true, false), Admission::Send);
    }
}
