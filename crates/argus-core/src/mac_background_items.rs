//! What the user allowed to run in the background in System Settings, from the
//! database macOS keeps of it (macOS 13 and later).
//!
//! Only a program with Full Disk Access may read it, so it adds to what the
//! startup list knows without. Nothing documents it: a keyed archive whose
//! items name their kind and state by bits. Anything unexpected leaves out the
//! item, or the list.

use std::{
    ffi::{c_int, c_uchar},
    path::PathBuf,
};

use plist::{Dictionary, Value};

const FOLDER: &str = "/private/var/db/com.apple.backgroundtaskmanagement";

/// The uid of the items for every user, the daemons.
const EVERYONE: u32 = u32::MAX - 1;

/// One of launchd's jobs, as System Settings lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Item {
    pub(crate) label: String,
    /// Who signed it, as shown there.
    pub(crate) developer: Option<String>,
    /// Not turned off there.
    pub(crate) allowed: bool,
    /// For the whole Mac, rather than for each user's session.
    pub(crate) daemon: bool,
}

unsafe extern "C" {
    fn getuid() -> u32;
    fn mbr_uid_to_uuid(uid: u32, uuid: *mut c_uchar) -> c_int;
}

/// The jobs of this user and those for everyone.
pub(crate) fn read() -> Vec<Item> {
    [unsafe { getuid() }, EVERYONE]
        .into_iter()
        .filter_map(database)
        .filter_map(|file| Value::from_file(file).ok())
        .flat_map(|archive| items(&archive).unwrap_or_default())
        .collect()
}

/// The newest version's file with a user's items.
fn database(uid: u32) -> Option<PathBuf> {
    let mut uuid = [0u8; 16];
    if unsafe { mbr_uid_to_uuid(uid, uuid.as_mut_ptr()) } != 0 {
        return None;
    }
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02X}")).collect::<String>();
    let owner = [
        hex(&uuid[..4]),
        hex(&uuid[4..6]),
        hex(&uuid[6..8]),
        hex(&uuid[8..10]),
        hex(&uuid[10..]),
    ]
    .join("-");
    std::fs::read_dir(FOLDER)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let version = name
                .strip_prefix("BackgroundItems-v")?
                .strip_suffix(&format!("-{owner}.btm"))?;
            Some((version.parse::<u32>().ok()?, entry.path()))
        })
        .max()
        .map(|(_, path)| path)
}

fn items(archive: &Value) -> Option<Vec<Item>> {
    let objects = archive.as_dictionary()?.get("$objects")?.as_array()?;
    let found = objects
        .iter()
        .filter_map(Value::as_dictionary)
        .filter_map(|object| item(objects, object))
        .collect();
    Some(found)
}

fn item(objects: &[Value], object: &Dictionary) -> Option<Item> {
    const AGENT: u64 = 8;
    const DAEMON: u64 = 16;
    const ALLOWED: u64 = 2;
    // The archive keeps a field's value apart from the object.
    let field = |name: &str| match object.get(name)? {
        Value::Uid(uid) => objects.get(usize::try_from(uid.get()).ok()?),
        value => Some(value),
    };
    let text = |name: &str| {
        field(name)?
            .as_string()
            .filter(|text| !text.is_empty() && *text != "$null")
    };
    // The upper half tells how the job was registered.
    let kind = field("type")?.as_unsigned_integer()? & 0xffff;
    if !matches!(kind, AGENT | DAEMON) {
        return None;
    }
    Some(Item {
        // `8.com.example.agent`, the number being the kind again.
        label: text("identifier")?
            .strip_prefix(&format!("{kind}."))?
            .to_owned(),
        developer: text("developerName").map(str::to_owned),
        allowed: field("disposition")?.as_unsigned_integer()? & ALLOWED != 0,
        daemon: kind == DAEMON,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::Uid;

    /// An archive with every text apart from its item, as macOS writes them.
    fn archive(items: &[(u64, u64, &str, &str)]) -> Value {
        let mut objects = vec![Value::String("$null".into())];
        let mut entries = Vec::new();
        for (kind, disposition, identifier, developer) in items {
            let mut object = Dictionary::new();
            object.insert("type".into(), (*kind).into());
            object.insert("disposition".into(), (*disposition).into());
            for (key, text) in [("identifier", identifier), ("developerName", developer)] {
                objects.push(Value::String((*text).into()));
                let uid = Uid::new(objects.len() as u64 - 1);
                object.insert(key.into(), Value::Uid(uid));
            }
            entries.push(Value::Dictionary(object));
        }
        objects.extend(entries);
        let mut archive = Dictionary::new();
        archive.insert("$objects".into(), Value::Array(objects));
        Value::Dictionary(archive)
    }

    #[test]
    fn jobs_tell_their_developer_and_whether_they_may_run() {
        let found = items(&archive(&[
            (65552, 11, "16.com.example.daemon", "Example Ltd"),
            (8, 9, "8.com.example.agent", "$null"),
            // An application, a developer that groups items, and a kind that
            // does not match.
            (2, 11, "2.com.example.app", "Example Ltd"),
            (32, 2, "Unknown Developer", "$null"),
            (8, 11, "16.com.example.odd", "$null"),
        ]));
        let item = |label: &str, developer: Option<&str>, allowed| Item {
            label: label.into(),
            developer: developer.map(str::to_owned),
            allowed,
            daemon: label.ends_with("daemon"),
        };
        assert_eq!(
            found.unwrap(),
            [
                item("com.example.daemon", Some("Example Ltd"), true),
                item("com.example.agent", None, false)
            ]
        );
    }

    #[test]
    fn another_format_gives_no_items() {
        assert_eq!(items(&Value::Dictionary(Dictionary::new())), None);
        assert_eq!(items(&archive(&[])), Some(Vec::new()));
    }
}
