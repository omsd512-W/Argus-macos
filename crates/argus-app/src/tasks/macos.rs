//! Starts what the user asks for on macOS, as the user: an address, a file or
//! a folder, an application by its name, or a command with its arguments.
//!
//! `open`, which comes with macOS, starts the first three as the Finder does.
//! A command goes to the user's own shell as it would from a Terminal window,
//! with the paths and the quoting the user is used to. It has no window of
//! its own: what it prints is not shown.

use super::{ErrorKind, Existing, TaskError, split_command, valid};
use std::borrow::Cow;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// How long a command may take to turn out not to exist, the shell having to
/// read its files first.
const PATIENCE: Duration = Duration::from_secs(3);

pub(super) fn launch(command: &str) -> Result<(), TaskError> {
    let command = command.trim();
    if !valid(command) {
        return Err(TaskError::code("validate", 87));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let home = home.as_deref();
    if address(command) {
        return open(&["--", command], home);
    }
    let Some((file, arguments)) = program(command, home)? else {
        return named(command, &[], home).unwrap_or_else(|| shell(command, home));
    };
    let file = file.as_ref();
    if arguments.is_empty() && address(file) {
        return open(&["--", file], home);
    }
    let path = full_path(file, home);
    let existing = || {
        let program = path.to_string_lossy();
        if arguments.is_empty() {
            return open(&["--", &program], home);
        }
        if program.ends_with(".app")
            && let Some(arguments) = words(arguments, home)?
        {
            return application(&program, &arguments, home);
        }
        // A folder takes no arguments.
        if !path.is_file() {
            return Err(TaskError::code("path", 2));
        }
        // The path that was found, however it was written: the shell may make
        // something else of it.
        shell(&format!("{} {arguments}", quoted(&program)), home)
    };
    if file.contains('/') || file.starts_with('~') {
        return if path.exists() {
            existing()
        } else {
            Err(TaskError::code("path", 2))
        };
    }
    // "Music" is the application before it is the folder in the home folder.
    // A name may have spaces of its own: "Visual Studio Code".
    let whole = if arguments.is_empty() { file } else { command };
    if let Some(result) = named(whole, &[], home) {
        return result;
    }
    if !arguments.is_empty() {
        // "mail" is the application, "mail -s …" the command: what follows
        // is for the one that takes arguments.
        if is_command(file) {
            return shell(command, home);
        }
        if let Some(arguments) = words(arguments, home)?
            && let Some(result) = named(file, &arguments, home)
        {
            return result;
        }
    }
    if path.exists() {
        return existing();
    }
    shell(command, home)
}

/// The program `command` begins with and what follows it, as it was typed.
/// What there is under the text as it stands goes first, with the spaces and
/// quotes in it: "/Volumes/My Disk/tool -x", "Don't Starve". Otherwise the
/// first word is what the shell takes for it: "'/Volumes/My Disk/tool' -x",
/// "/Volumes/My\ Disk/tool -x". None where that is more than a word, as in
/// "A=b …", "(cd … && …)" and "ls|…": no name of a program to look for.
fn program<'a>(
    command: &'a str,
    home: Option<&Path>,
) -> Result<Option<(Cow<'a, str>, &'a str)>, TaskError> {
    let as_typed = split_command(command, |path| existing_at(path, home));
    if let Ok((file, arguments)) = as_typed
        && full_path(file, home).exists()
    {
        return Ok(Some((file.into(), arguments)));
    }
    if sets_variable(command) {
        return Ok(None);
    }
    match first_word(command) {
        Ok(Some((file, _))) if file.is_empty() => Err(TaskError::code("validate", 87)),
        Ok(Some((file, end))) => Ok(Some((file.into(), command[end..].trim_start()))),
        Ok(None) => Ok(None),
        // "Don't Starve", which may be the name of an application.
        Err(error) => match as_typed {
            Ok((file, arguments)) if !command.starts_with('"') => {
                Ok(Some((file.into(), arguments)))
            }
            _ => Err(error),
        },
    }
}

/// What is at the path. An application is a folder to the file system, but
/// takes arguments as a program does.
fn existing_at(path: &str, home: Option<&Path>) -> Option<Existing> {
    let full = full_path(path, home);
    let found = std::fs::metadata(&full).ok()?;
    let application = full.extension().is_some_and(|extension| extension == "app");
    Some(if found.is_file() || application {
        Existing::File
    } else {
        Existing::Other
    })
}

/// Whether it is an address rather than a path or a name: `https://…`, or
/// one without an authority the system has applications for.
fn address(text: &str) -> bool {
    text.split_once(':').is_some_and(|(scheme, rest)| {
        let known = ["mailto", "tel", "facetime", "x-apple.systempreferences"];
        (rest.starts_with("//") || known.contains(&scheme.to_lowercase().as_str()))
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Whether the user's shell has a command of this name, spelled like it.
/// Most volumes do not tell "Mail" from "mail", but a command is written in
/// small letters and an application is not.
fn is_command(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+');
    if name.is_empty() || !name.chars().all(plain) {
        return false;
    }
    let mut asked = Command::new(user_shell());
    asked.args(["-l", "-c", &format!("command -v {name}")]);
    let Ok(answer) = argus_core::mac_tools::output(&mut asked, PATIENCE) else {
        return false;
    };
    // What the user's files print comes before it.
    let said = String::from_utf8_lossy(&answer.stdout);
    let Some(found) = said.lines().last().filter(|_| answer.status.success()) else {
        return false;
    };
    match Path::new(found).parent().filter(|_| found.starts_with('/')) {
        Some(folder) => std::fs::read_dir(folder)
            .is_ok_and(|mut entries| entries.any(|e| e.is_ok_and(|e| e.file_name() == name))),
        // Built into the shell.
        None => found == name,
    }
}

fn user_shell() -> std::ffi::OsString {
    std::env::var_os("SHELL")
        .filter(|shell| Path::new(shell).is_file())
        .unwrap_or_else(|| "/bin/zsh".into())
}

/// `~` is the home folder, which a path that is not whole starts from too.
fn full_path(path: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path.into();
    };
    match path.strip_prefix('~') {
        Some("") => home.into(),
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => home.join(path),
    }
}

/// Whether `command` begins with a variable set for what follows.
fn sets_variable(command: &str) -> bool {
    let first = command.split_whitespace().next().unwrap_or_default();
    first.split_once('=').is_some_and(|(name, _)| {
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The words of `text`, told apart as the shell does but with nothing in them
/// carried out. `None` is text that is more than words (`first_word`).
fn words(text: &str, home: Option<&Path>) -> Result<Option<Vec<String>>, TaskError> {
    let mut words = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let Some((mut word, end)) = first_word(rest)? else {
            return Ok(None);
        };
        if rest.starts_with("~/") || &rest[..end] == "~" {
            word = full_path(&word, home).to_string_lossy().into_owned();
        }
        words.push(word);
        rest = rest[end..].trim_start();
    }
    Ok(Some(words))
}

/// The word `text` begins with and where in it that ends. `None` is more than
/// a word, such as a pipe or a variable: it means something to the shell
/// only. An address is a word whatever is in it, as `&` often is.
fn first_word(text: &str) -> Result<Option<(String, usize)>, TaskError> {
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    let bare = ['"', '\'']
        .into_iter()
        .find_map(|quote| text[..end].strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(&text[..end]);
    if address(bare) {
        return Ok(Some((bare.to_owned(), end)));
    }
    let mut word = String::new();
    let mut end = text.len();
    let mut quote = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (Some('\''), _) => word.push(c),
            (_, '$' | '`') => return Ok(None),
            (Some(_), '\\') => {
                let escaped = chars.next_if(|(_, c)| matches!(c, '"' | '\\' | '$' | '`'));
                word.push(escaped.map_or(c, |(_, c)| c));
            }
            (Some(_), _) => word.push(c),
            (None, '"' | '\'') => quote = Some(c),
            (None, '\\') => word.push(chars.next().map_or(c, |(_, c)| c)),
            (None, '|' | '&' | ';' | '<' | '>' | '(' | ')') => return Ok(None),
            (None, _) if c.is_whitespace() => {
                end = at;
                break;
            }
            (None, _) => word.push(c),
        }
    }
    if quote.is_some() {
        return Err(not_understood());
    }
    Ok(Some((word, end)))
}

/// `text` as one word to the shell, whatever is in it.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn open(arguments: &[&str], home: Option<&Path>) -> Result<(), TaskError> {
    let mut command = Command::new("/usr/bin/open");
    command.args(arguments).stdin(Stdio::null());
    if let Some(home) = home {
        command.current_dir(home);
    }
    outcome(&command.output().map_err(|error| failed("open", &error))?)
}

/// Starts the application of this name, as its file has it or as the Finder
/// shows it; `None` when there is none.
fn named(name: &str, arguments: &[String], home: Option<&Path>) -> Option<Result<(), TaskError>> {
    match application(name, arguments, home) {
        Err(error) if error.code == 2 => argus_core::mac_apps::shown_as(name)
            .map(|found| application(&found.to_string_lossy(), arguments, home)),
        result => Some(result),
    }
}

/// Starts the application `name`, or the one at that path, with documents and
/// addresses for it to open, or else with its arguments.
fn application(name: &str, arguments: &[String], home: Option<&Path>) -> Result<(), TaskError> {
    let mut command = vec!["-a", name];
    if let Some(first) = arguments.first() {
        // Neither is for `open` itself, not even what begins with a dash.
        let documents = first.starts_with('/') || address(first);
        command.push(if documents { "--" } else { "--args" });
        command.extend(arguments.iter().map(String::as_str));
    }
    open(&command, home)
}

/// What `open` says went wrong; it says so in English whatever the language.
fn outcome(output: &Output) -> Result<(), TaskError> {
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let code = if said.contains("Unable to find application") || said.contains("does not exist") {
        2
    } else if said.contains("No application knows how to open") {
        1155
    } else {
        output.status.code().unwrap_or_default() as u32
    };
    Err(TaskError::code("open", code))
}

/// Hands `command` to the user's shell, which goes on without Argus.
fn shell(command: &str, home: Option<&Path>) -> Result<(), TaskError> {
    let mut running = Command::new(user_shell());
    running
        .args(["-l", "-c", command])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Not ended with Argus.
        .process_group(0);
    if let Some(home) = home {
        running.current_dir(home);
    }
    let mut running = running.spawn().map_err(|error| failed("shell", &error))?;
    let until = Instant::now() + PATIENCE;
    loop {
        match running.try_wait() {
            // What shells end with for a command that is not there, or may
            // not be run. Any other number may be the command's own word for
            // how it went; only one the shell could not read never ran.
            Ok(Some(status)) => {
                return match status.code() {
                    Some(1..) if !understood(command) => Err(not_understood()),
                    Some(127) => Err(TaskError::code("shell", 2)),
                    Some(126) => Err(TaskError::code("shell", 5)),
                    _ => Ok(()),
                };
            }
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            _ => break,
        }
    }
    // An ended process stays listed until it is asked how it went.
    std::thread::spawn(move || running.wait());
    Ok(())
}

/// Whether the user's shell can read `command`, which it is only to read
/// (`-n`). It has to show first that it goes by that: to another shell the
/// same may mean something else, and the command would run once more.
fn understood(command: &str) -> bool {
    let reads = |text: &str| {
        let mut shell = Command::new(user_shell());
        argus_core::mac_tools::output(shell.args(["-n", "-c", text]), PATIENCE)
            .map_or(true, |answer| answer.status.success())
    };
    !reads("exit 7") || reads(command)
}

fn not_understood() -> TaskError {
    TaskError {
        kind: ErrorKind::Syntax,
        ..TaskError::code("syntax", 0)
    }
}

fn failed(stage: &'static str, error: &std::io::Error) -> TaskError {
    TaskError::code(stage, error.raw_os_error().unwrap_or_default() as u32)
}

#[cfg(test)]
mod tests {
    use super::{
        address, existing_at, full_path, is_command, launch, program, quoted, split_command, words,
    };
    use crate::tasks::ErrorKind;
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn addresses_are_told_from_paths_and_names() {
        for text in [
            "https://example.com/a b",
            "mailto:someone@example.com",
            "x-apple.systempreferences:com.apple.Network-Settings.extension",
        ] {
            assert!(address(text), "{text}");
        }
        for text in ["/tmp/a:b", "note: buy milk", "12:30", "://x", "Calculator"] {
            assert!(!address(text), "{text}");
        }
    }

    #[test]
    fn paths_start_from_the_home_folder() {
        let full = |path| full_path(path, Some(Path::new("/Users/me")));
        assert_eq!(full("~"), Path::new("/Users/me"));
        assert_eq!(full("~/Downloads"), Path::new("/Users/me/Downloads"));
        assert_eq!(full("Downloads"), Path::new("/Users/me/Downloads"));
        assert_eq!(full("/usr/bin/say"), Path::new("/usr/bin/say"));
        // Another account's home is the shell's to find.
        assert_eq!(full("~you/x"), Path::new("/Users/me/~you/x"));
    }

    #[test]
    fn an_application_by_its_path_keeps_its_arguments() {
        let split = |command| split_command(command, |path| existing_at(path, None));
        let safari = "/Applications/Safari.app";
        let terminal = "/System/Applications/Utilities/Terminal.app";
        assert_eq!(split(safari).unwrap(), (safari, ""));
        assert_eq!(
            split("/Applications/Safari.app https://example.com").unwrap(),
            (safari, "https://example.com")
        );
        assert_eq!(
            split("/System/Applications/Utilities/Terminal.app /tmp").unwrap(),
            (terminal, "/tmp")
        );
        // Any other folder takes none.
        assert_eq!(
            split("/Applications -x").unwrap_err().kind,
            ErrorKind::NotFound
        );
    }

    #[test]
    fn a_command_runs_with_its_arguments() {
        let file = std::env::temp_dir().join(format!("argus task {}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        launch(&format!("/usr/bin/touch '{}'", file.display())).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !file.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(file.exists());
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn an_application_is_given_the_words_themselves() {
        let told = |text: &str| words(text, Some(Path::new("/Users/me"))).unwrap();
        let search = "https://example.com/watch?v=a;b&t=10|$(x)#(1)'";
        for (text, expected) in [
            ("", vec![]),
            (search, vec![search]),
            (
                r#"-n  "a b" 'c "$d"' e\ f ""  "g\"\h" \&"#,
                vec!["-n", "a b", "c \"$d\"", "e f", "", "g\"\\h", "&"],
            ),
            (
                "~/Documents/a\\ b.txt ~ '~/c' x~ ~you",
                vec![
                    "/Users/me/Documents/a b.txt",
                    "/Users/me",
                    "~/c",
                    "x~",
                    "~you",
                ],
            ),
            (
                r#""https://example.com/?a&$b" 'mailto:a@b.c'"#,
                vec!["https://example.com/?a&$b", "mailto:a@b.c"],
            ),
        ] {
            assert_eq!(
                told(text),
                Some(expected.iter().map(|w| w.to_string()).collect())
            );
        }
        for text in ["a | b", "a;b", "a &", "a > b", "$A", "\"$A\"", "`a`", "(a)"] {
            assert_eq!(told(text), None, "{text}");
        }
        assert!(words("it's", None).is_err());
    }

    #[test]
    fn a_command_may_begin_with_what_is_the_shells() {
        for command in [
            "A=b c",
            "_a1=/b/c d",
            "(cd a; b)",
            "/bin/ls|wc",
            "$HOME/a",
            "\"$HOME/a b\" c",
            r"/a\ $b/c d",
        ] {
            assert!(program(command, None).unwrap().is_none(), "{command}");
        }
        for (command, file, arguments) in [
            ("/bin/ls | wc", "/bin/ls", "| wc"),
            ("echo a=b", "echo", "a=b"),
            ("1=2", "1=2", ""),
            ("a-b=c", "a-b=c", ""),
            ("Don't Starve", "Don't", "Starve"),
            ("[ -d a ]", "[", "-d a ]"),
        ] {
            let found = program(command, None).unwrap().unwrap();
            assert_eq!((found.0.as_ref(), found.1), (file, arguments), "{command}");
        }
    }

    #[test]
    fn a_program_is_found_however_the_shell_would_have_it_written() {
        let found = |command: &str| {
            let (file, arguments) = program(command, None).unwrap().unwrap();
            (file.into_owned(), arguments.to_owned())
        };
        for command in [
            "'/no such/it' -x 'a b'",
            "\"/no such/it\" -x 'a b'",
            r"/no\ such/it -x 'a b'",
            "/no' such/i't -x 'a b'",
            "\"/no such\"/it -x 'a b'",
        ] {
            let (file, arguments) = found(command);
            assert_eq!(
                (file.as_str(), arguments.as_str()),
                ("/no such/it", "-x 'a b'")
            );
        }
        assert_eq!(found("'Visual Studio Code'").0, "Visual Studio Code");
        assert_eq!(found(r"Visual\ Studio\ Code x").0, "Visual Studio Code");
        assert_eq!(
            found("'https://example.com/?a&b'").0,
            "https://example.com/?a&b"
        );
        for command in ["'/no such/it -x", "\"/no such/it -x", "'' x", "\"\""] {
            assert!(program(command, None).is_err(), "{command}");
        }
        assert_eq!(quoted("/it's"), r"'/it'\''s'");
    }

    #[test]
    fn a_program_runs_from_a_path_written_any_of_the_usual_ways() {
        use std::os::unix::fs::PermissionsExt;
        let folder = std::env::temp_dir().join(format!("argus it's {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir(&folder).unwrap();
        let tool = folder.join("a tool");
        std::fs::write(&tool, "#!/bin/sh\necho \"$2\" > \"$1\"\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = tool.to_str().unwrap();
        let written = [
            path.to_owned(),
            format!("\"{path}\""),
            quoted(path),
            path.replace(' ', r"\ ").replace('\'', r"\'"),
        ];
        for (number, program) in written.iter().enumerate() {
            let file = folder.join(number.to_string());
            launch(&format!(
                "{program} {} 'b  c'",
                quoted(file.to_str().unwrap())
            ))
            .unwrap();
        }
        let read = |number: usize| std::fs::read_to_string(folder.join(number.to_string())).ok();
        let found = || (0..written.len()).map(read).collect::<Vec<_>>();
        let until = Instant::now() + Duration::from_secs(5);
        while found().iter().flatten().any(String::is_empty) || found().contains(&None) {
            if Instant::now() >= until {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let found = found();
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(found, vec![Some("b  c\n".to_owned()); written.len()]);
    }

    #[test]
    fn a_command_the_shell_cannot_read_is_told_as_such() {
        let file = std::env::temp_dir().join(format!("argus-unread-{}", std::process::id()));
        let file = file.display();
        for command in [
            format!("/usr/bin/touch {file} \"a"),
            format!("/usr/bin/touch {file} |"),
            format!("echo a > {file} >"),
            format!("(touch {file}"),
            format!("'/usr/bin/touch {file}"),
        ] {
            assert_eq!(
                launch(&command).unwrap_err().kind,
                ErrorKind::Syntax,
                "{command}"
            );
        }
        assert!(!Path::new(&file.to_string()).exists());
        // What a command ends with is its own affair.
        for command in ["/usr/bin/false x", "false x", "true | false"] {
            launch(command).unwrap();
        }
    }

    #[test]
    fn what_is_for_the_shell_runs_once_and_whole() {
        let folder = std::env::temp_dir().join(format!("argus shell {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir(&folder).unwrap();
        let at = |name: &str| format!("'{}'", folder.join(name).display());
        for command in [
            format!("ARGUS=hi printenv ARGUS | tee {}", at("a")),
            format!("ARGUS=/a/b printenv ARGUS > {}", at("b")),
            format!("ARGUS=hi true; echo x >> {}; false", at("c")),
            format!("[ -d {} ] || touch {}", at(""), at("d")),
            format!("(echo x;echo y)|wc -l >> {}", at("e")),
        ] {
            launch(&command).unwrap();
        }
        let read = |name: &str| std::fs::read_to_string(folder.join(name)).ok();
        let until = Instant::now() + Duration::from_secs(5);
        while read("e").is_none_or(|text| text.is_empty()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let found = ["a", "b", "c", "d", "e"].map(read);
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(
            found.each_ref().map(|text| text.as_deref().map(str::trim)),
            [Some("hi"), Some("/a/b"), Some("x"), None, Some("2")]
        );
    }

    #[test]
    fn a_command_is_told_from_the_application_of_its_name() {
        // Both come with macOS, as an application too.
        for name in ["mail", "shortcuts", "automator", "installer"] {
            assert!(is_command(name), "{name}");
        }
        for name in [
            "Mail",
            "Shortcuts",
            "Visual Studio Code",
            "argus-no-such-thing",
            "mail;true",
            "$(true)",
            "",
        ] {
            assert!(!is_command(name), "{name}");
        }
    }

    #[test]
    fn what_is_not_there_is_told_as_such() {
        let kind = |command: &str| launch(command).unwrap_err().kind;
        assert_eq!(kind("argus-no-such-thing"), ErrorKind::NotFound);
        assert_eq!(kind("argus-no-such-thing --with that"), ErrorKind::NotFound);
        assert_eq!(kind("/argus/no/such/file"), ErrorKind::NotFound);
        assert_eq!(kind("\"/argus/no such file\" -x"), ErrorKind::NotFound);
        assert_eq!(kind("argus-no-such-thing it's"), ErrorKind::Syntax);
        assert_eq!(kind("'/argus/no such file' -x"), ErrorKind::NotFound);
        assert_eq!(kind("/Applications -x"), ErrorKind::NotFound);
        assert_eq!(kind("\"/Applications\" -x"), ErrorKind::NotFound);
        assert_eq!(kind("  "), ErrorKind::Invalid);
    }
}
