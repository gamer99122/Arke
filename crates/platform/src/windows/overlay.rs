//! Icon overlays: the small pictures File Explorer draws over a file's icon (a version control
//! program's "up to date" tick, a sync client's state).
//!
//! Programs register an `IShellIconOverlayIdentifier` under `ShellIconOverlayIdentifiers`; it says
//! whether a path is "its" (`IsMemberOf`) and which picture to draw (`GetOverlayInfo`). These are
//! third-party shell extensions, so Arke never loads them in its own process: everything here runs
//! in the overlay host (`arke.exe --overlay-host`, `crates/app/src/overlay_host.rs`).
//!
//! Like File Explorer, only the first [`LIMIT`] identifiers by registry name are used, and when
//! several claim a path the one with the lowest priority number wins (the first of equals).

use std::os::windows::fs::MetadataExt;
use std::path::Path;

use arke_core::thumbs::Thumbnail;
use arke_core::wide;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows::Win32::UI::Shell::IShellIconOverlayIdentifier;
use windows::core::{GUID, Interface, PCWSTR};

use crate::windows::fileops::Com;

/// Where the identifiers are registered; each subkey's default value is a COM class.
const KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\ShellIconOverlayIdentifiers";
/// How many identifiers Windows takes into account (the system's own use some of its 15 as well).
// shortcut: the 15 of the API's limit, not what File Explorer has left of them after its own, when
// the pictures of a PC that has more than that differ from File Explorer's, subtract the system's.
const LIMIT: usize = 15;
/// `GetOverlayInfo`'s flags: the picture is in a file, at an index.
const ICON_FILE: u32 = 0x1;
const ICON_INDEX: u32 = 0x2;
/// Width the pictures are made at; the app draws them smaller.
const PICTURE_PX: u32 = 32;

/// One registered identifier, loaded.
struct Identifier {
    name: String,
    priority: i32,
    object: IShellIconOverlayIdentifier,
    icon: Option<Thumbnail>,
}

/// The identifiers of this PC, loaded. COM objects of the thread that made them: use it there only.
pub struct Overlays {
    list: Vec<Identifier>,
    /// Keeps COM up as long as the objects are.
    _com: Com,
}

impl Overlays {
    /// Loads the registered identifiers (their DLLs, in this process). Those that fail to load or
    /// have no picture are left out. Background thread.
    pub fn load() -> Result<Self, String> {
        let com = Com::init().map_err(|e| format!("COM could not start: {e}"))?;
        let mut names = crate::windows::reg_subkeys(HKEY_LOCAL_MACHINE, KEY);
        names.sort_by_key(|name| name.to_lowercase());
        names.truncate(LIMIT);
        let list = names.into_iter().filter_map(load_one).collect();
        Ok(Self { list, _com: com })
    }

    /// How many identifiers were loaded; [`Self::of`] answers with a number below it.
    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// Whether none was loaded.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The registry name of identifier `at`, for the log: never the path asked about.
    pub fn name(&self, at: usize) -> Option<&str> {
        self.list.get(at).map(|i| i.name.as_str())
    }

    /// The picture of identifier `at`.
    pub fn icon(&self, at: usize) -> Option<&Thumbnail> {
        self.list.get(at)?.icon.as_ref()
    }

    /// The identifier that claims `path`, as an index; `None` when none does.
    pub fn of(&self, path: &Path) -> Option<usize> {
        // Some identifiers look at the attributes (a folder or not), as File Explorer passes them.
        let attributes = std::fs::symlink_metadata(path).map_or(0, |m| m.file_attributes());
        let w = wide(path.as_os_str());
        let claimed: Vec<(i32, usize)> = self
            .list
            .iter()
            .enumerate()
            .filter(|(_, id)| is_member(&id.object, &w, attributes))
            .map(|(at, id)| (id.priority, at))
            .collect();
        winner(&claimed)
    }
}

/// Loads the identifier registered under `name`.
fn load_one(name: String) -> Option<Identifier> {
    let key = format!(r"{KEY}\{name}");
    let class = crate::windows::read_reg_string(HKEY_LOCAL_MACHINE, &key, "")?;
    let clsid = clsid_of(&class)?;
    // SAFETY: COM is up on this thread (`Overlays::load`). Loads a third-party DLL, which is why this
    // only ever runs in the overlay host.
    let object: IShellIconOverlayIdentifier =
        unsafe { CoCreateInstance(&raw const clsid, None, CLSCTX_INPROC_SERVER) }.ok()?;
    // SAFETY: a COM call on the object just made.
    let priority = unsafe { object.GetPriority() }.unwrap_or(i32::MAX);
    let icon = picture_of(&object);
    icon.as_ref()?;
    Some(Identifier {
        name,
        priority,
        object,
        icon,
    })
}

/// The class a registry value names, `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`.
fn clsid_of(text: &str) -> Option<GUID> {
    let text = text.trim().trim_start_matches('{').trim_end_matches('}');
    GUID::try_from(text).ok()
}

/// What `IsMemberOf` answers for `path` (NUL-terminated): `S_OK` is a yes, `S_FALSE` and the errors
/// are a no.
fn is_member(object: &IShellIconOverlayIdentifier, path: &[u16], attributes: u32) -> bool {
    let vtable = Interface::vtable(object);
    // SAFETY: the object is live; the path is NUL-terminated and outlives the call. The raw call is
    // used because the wrapper's `Result` can't tell `S_OK` from `S_FALSE`.
    let answer = unsafe {
        (vtable.IsMemberOf)(Interface::as_raw(object), PCWSTR(path.as_ptr()), attributes)
    };
    answer.0 == 0
}

/// The picture an identifier draws, from the file and index it names.
fn picture_of(object: &IShellIconOverlayIdentifier) -> Option<Thumbnail> {
    let mut file = [0u16; 260];
    let (mut index, mut flags) = (0i32, 0u32);
    // SAFETY: a COM call on a live object; the buffer and both out values are valid for it.
    unsafe { object.GetOverlayInfo(&mut file, &raw mut index, &raw mut flags) }.ok()?;
    if flags & ICON_FILE == 0 {
        return None;
    }
    let end = file.iter().position(|&c| c == 0).unwrap_or(file.len());
    let path = crate::windows::shell_new::expand(&String::from_utf16_lossy(&file[..end]));
    let index = if flags & ICON_INDEX == 0 { 0 } else { index };
    crate::windows::icons::resource_icon(Path::new(&path), index, PICTURE_PX)
}

/// The identifier among `claimed` (priority, index) that wins: the lowest priority number, the
/// first of equals.
fn winner(claimed: &[(i32, usize)]) -> Option<usize> {
    claimed
        .iter()
        .min_by_key(|(priority, at)| (*priority, *at))
        .map(|(_, at)| *at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_class_is_read_with_or_without_braces() {
        let with = clsid_of("{0C6C4200-C589-11D0-999A-00C04FD655E1}");
        let without = clsid_of(" 0C6C4200-C589-11D0-999A-00C04FD655E1 ");
        assert!(with.is_some());
        assert_eq!(with, without);
        assert!(clsid_of("not a class").is_none());
        assert!(clsid_of("").is_none());
    }

    #[test]
    fn the_lowest_priority_number_wins_and_the_first_of_equals() {
        assert_eq!(winner(&[]), None);
        assert_eq!(winner(&[(5, 0), (1, 3), (1, 2), (9, 1)]), Some(2));
        assert_eq!(winner(&[(0, 4)]), Some(4));
    }

    /// By hand: `ARKE_OVERLAY_PROBE=<a path> cargo test -p arke-platform probe -- --ignored
    /// --nocapture` says which identifier claims it on this PC.
    #[test]
    #[ignore = "asks this PC's real extensions about a path given by hand"]
    #[expect(clippy::print_stdout, reason = "the probe's answer is the point")]
    fn probe() {
        let Some(path) = std::env::var_os("ARKE_OVERLAY_PROBE") else {
            return;
        };
        let overlays = Overlays::load().expect("COM starts");
        let names: Vec<_> = (0..overlays.len())
            .filter_map(|at| overlays.name(at))
            .collect();
        println!("loaded {}: {names:?}", overlays.len());
        let found = overlays.of(Path::new(&path));
        println!("claimed by: {:?}", found.and_then(|at| overlays.name(at)));
    }

    /// This PC's own identifiers load, and a path none of them cares about is claimed by none.
    /// Which ones there are depends on what is installed, so only what always holds is checked.
    #[test]
    fn this_pcs_identifiers_load() {
        let overlays = Overlays::load().expect("COM starts");
        assert!(overlays.len() <= LIMIT);
        for at in 0..overlays.len() {
            assert!(overlays.name(at).is_some_and(|n| !n.is_empty()));
            assert!(overlays.icon(at).is_some());
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain.txt");
        std::fs::write(&file, b"").unwrap();
        // A path nobody versions: the answer, if any, is an index that exists.
        if let Some(at) = overlays.of(&file) {
            assert!(at < overlays.len());
        }
        assert_eq!(overlays.name(overlays.len()), None);
    }
}
