//! Files of the installation: the DLL in Program Files, the log folder in
//! ProgramData, and the setup log.
//!
//! The helper runs elevated with the user's environment, so nothing comes
//! from it: folders come from the known-folder API, system tools from the
//! system directory by absolute path. The functions below take their folder
//! as an argument (`win::Machine` resolves it), so the tests run them in a
//! temporary folder.
#![allow(unsafe_code)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use lc_mic_ring::install::{APO_VERSION, DATA_DIR, DLL_DIR, SETUP_LOG};
use sha2::{Digest, Sha256};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};
use windows_core::{GUID, HSTRING, PCWSTR};

use super::registry::Res;

/// File name of the DLL next to the helper.
pub const DLL_NAME: &str = "lc_mic_apo.dll";

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// ACL of `%ProgramData%\LiveChat`: administrators and SYSTEM own it,
/// users and LocalService read.
const PARENT_GRANTS: [&str; 4] = [
    "*S-1-5-18:(OI)(CI)F",
    "*S-1-5-32-544:(OI)(CI)F",
    "*S-1-5-32-545:(OI)(CI)RX",
    "*S-1-5-19:(OI)(CI)RX",
];

/// ACL of the log folder: LocalService (audiodg) writes its log, users
/// read both logs.
const DATA_GRANTS: [&str; 4] = [
    "*S-1-5-18:(OI)(CI)F",
    "*S-1-5-32-544:(OI)(CI)F",
    "*S-1-5-19:(OI)(CI)M",
    "*S-1-5-32-545:(OI)(CI)RX",
];

fn known_folder(id: &GUID) -> Res<PathBuf> {
    // SAFETY: returns a CoTaskMem string we free after copying it.
    let raw =
        unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }.map_err(|e| e.to_string())?;
    // SAFETY: `raw` is a NUL-terminated string from the shell.
    let path = unsafe { raw.to_string() }.map_err(|e| e.to_string());
    // SAFETY: frees the shell's allocation once.
    unsafe { CoTaskMemFree(Some(raw.0 as *const _)) };
    Ok(PathBuf::from(path?))
}

/// `C:\Windows\System32` (never from the environment).
pub fn system_dir() -> PathBuf {
    let mut buf = [0u16; 260];
    // SAFETY: `buf` is writable; the call returns the length written.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) };
    let len = usize::try_from(len).unwrap_or(0).min(buf.len());
    let dir = String::from_utf16_lossy(buf.get(..len).unwrap_or_default());
    if dir.is_empty() {
        PathBuf::from(r"C:\Windows\System32")
    } else {
        PathBuf::from(dir)
    }
}

pub fn data_dir() -> Res<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramData)?.join(DATA_DIR))
}

pub fn dll_dir() -> Res<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramFiles)?.join(DLL_DIR))
}

fn is_reparse(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

fn icacls(args: &[&str], path: &Path) -> Res<()> {
    let status = Command::new(system_dir().join("icacls.exe"))
        .arg(path)
        .args(args)
        .output()
        .map_err(|e| format!("icacls: {e}"))?;
    if status.status.success() {
        Ok(())
    } else {
        Err(format!(
            "icacls {} {}: {}",
            path.display(),
            args.join(" "),
            String::from_utf8_lossy(&status.stdout).trim()
        ))
    }
}

/// Removes a link (junction or symbolic link) planted at `path`, never
/// what it points to.
fn remove_link(path: &Path) -> Res<()> {
    if is_reparse(path) {
        fs::remove_dir(path)
            .or_else(|_| fs::remove_file(path))
            .map_err(|e| format!("remove link {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Makes `path` a real folder owned by the administrators with exactly
/// `grants`: a link planted in its place is removed first (only users can
/// create folders in ProgramData before us).
fn secure_dir(path: &Path, grants: &[&str]) -> Res<()> {
    secure_dir_for(path, "*S-1-5-32-544", grants)
}

/// [`secure_dir`] with another owner: unelevated, the tests can only give
/// the folder to the current user.
///
/// The grants are set on the folder alone; what is inside inherits them.
/// Given with `/T`, icacls would skip the `(OI)(CI)` grants on every file
/// and leave it without any: unreadable, and the next run's `/setowner`
/// would fail on it.
fn secure_dir_for(path: &Path, owner: &str, grants: &[&str]) -> Res<()> {
    remove_link(path)?;
    fs::create_dir_all(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    // No `/C`: with it icacls exits 0 even when it changed nothing.
    icacls(&["/setowner", owner, "/Q"], path)?;
    // Everything inside inherits again, so the owner gets its rights
    // back on a file an older run left without any; `/grant:r` alone
    // would keep the rights a user left on what was made before us.
    icacls(&["/reset", "/T", "/Q"], path)?;
    icacls(&["/setowner", owner, "/T", "/Q"], path)?;
    let mut args = vec!["/inheritance:r", "/grant:r"];
    args.extend_from_slice(grants);
    args.push("/Q");
    icacls(&args, path)
}

/// Creates the log folder `dir` (`data_dir`) and its parent with their ACL.
pub fn prepare_data_dir(dir: &Path) -> Res<()> {
    if let Some(parent) = dir.parent() {
        secure_dir(parent, &PARENT_GRANTS)?;
    }
    secure_dir(dir, &DATA_GRANTS)
}

/// Removes `dir` with its content, and its parent when left empty.
pub fn remove_dir_and_parent(dir: &Path) {
    drop(fs::remove_dir_all(dir));
    if let Some(parent) = dir.parent() {
        drop(fs::remove_dir(parent));
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The installed name of a DLL: version and content hash, so a new DLL
/// never overwrites one audiodg still holds.
pub fn installed_name(bytes: &[u8]) -> String {
    let hash = sha256_hex(bytes);
    format!(
        "lc_mic_apo-v{APO_VERSION}-{}.dll",
        hash.get(..12).unwrap_or(&hash)
    )
}

/// Copies the DLL `source` into `dir` (`dll_dir`) under its installed
/// name. Returns its path and whether it is new (an identical copy is
/// reused); an error says whether `source` is missing.
pub fn copy_dll(source: &Path, dir: &Path) -> Result<(PathBuf, bool), (bool, String)> {
    let bytes = fs::read(source).map_err(|e| (true, format!("read {}: {e}", source.display())))?;
    fs::create_dir_all(dir).map_err(|e| (false, format!("create {}: {e}", dir.display())))?;
    let target = dir.join(installed_name(&bytes));
    if fs::read(&target).is_ok_and(|existing| existing == bytes) {
        return Ok((target, false));
    }
    fs::write(&target, &bytes).map_err(|e| (false, format!("write {}: {e}", target.display())))?;
    Ok((target, true))
}

/// Deletes every file of `dir` (`dll_dir`) but `keep`; a DLL audiodg
/// still holds is deleted at the next reboot. Without `keep`, removes the
/// folder and its parent when left empty.
pub fn delete_dlls(dir: &Path, keep: Option<&Path>) -> Vec<String> {
    let mut notes = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if Some(path.as_path()) == keep {
            continue;
        }
        if fs::remove_file(&path).is_err() {
            // SAFETY: schedules the deletion of a path we own.
            let delayed = unsafe {
                MoveFileExW(
                    &HSTRING::from(path.as_os_str()),
                    PCWSTR::null(),
                    MOVEFILE_DELAY_UNTIL_REBOOT,
                )
            };
            notes.push(format!(
                "in use, deleted at the next reboot: {} ({delayed:?})",
                path.display()
            ));
        }
    }
    if keep.is_none() {
        drop(fs::remove_dir(dir));
        if let Some(parent) = dir.parent() {
            drop(fs::remove_dir(parent));
        }
    }
    notes
}

/// Appends a line to the setup log (when its folder exists) and stderr.
pub fn log(message: &str) {
    eprintln!("{message}");
    if let Ok(dir) = data_dir() {
        append_log(&dir, message);
    }
}

/// Appends `[unix s] message` to the setup log in `dir`, only when `dir`
/// exists: the log never creates the protected data folder.
pub fn append_log(dir: &Path, message: &str) {
    if !dir.is_dir() {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(SETUP_LOG))
    {
        drop(writeln!(file, "[{now}] {message}"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt;

    use super::*;

    #[test]
    fn the_log_appends_lines_only_in_a_folder_that_exists() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        append_log(&missing, "lost");
        assert!(!missing.exists(), "the log created its folder");

        append_log(root.path(), "first");
        append_log(root.path(), "second");
        let text = fs::read_to_string(root.path().join(SETUP_LOG)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        for (line, message) in lines.iter().zip(["first", "second"]) {
            let stamp = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(&format!("] {message}")))
                .unwrap_or_else(|| panic!("{line}"));
            assert!(stamp.parse::<u64>().unwrap() > 1_700_000_000, "{line}");
        }
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn system_tools_and_folders_come_from_windows() {
        let _real = super::super::fake::real_hklm();
        let system = system_dir();
        assert!(system.is_absolute(), "{}", system.display());
        for tool in ["icacls.exe", "sc.exe", "net.exe"] {
            assert!(
                system.join(tool).is_file(),
                "{tool} not in {}",
                system.display()
            );
        }
        let data = data_dir().unwrap();
        let dll = dll_dir().unwrap();
        assert!(
            data.ends_with(DATA_DIR) && data.is_absolute(),
            "{}",
            data.display()
        );
        assert!(
            dll.ends_with(DLL_DIR) && dll.is_absolute(),
            "{}",
            dll.display()
        );
        assert_ne!(data, dll, "the logs and the DLL live in different folders");
    }

    #[test]
    fn the_installed_name_carries_the_version_and_the_content_hash() {
        // SHA-256("abc") = ba7816bf8f01cfea…
        assert_eq!(
            installed_name(b"abc"),
            format!("lc_mic_apo-v{APO_VERSION}-ba7816bf8f01.dll")
        );
        assert_ne!(installed_name(b"abc"), installed_name(b"abd"));
    }

    #[test]
    fn the_dll_is_copied_once_under_its_installed_name() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join(DLL_NAME);
        let dir = temp.path().join("Program Files").join(DLL_DIR);
        assert!(
            matches!(copy_dll(&source, &dir), Err((true, _))),
            "a missing DLL is said so"
        );
        assert!(!dir.exists(), "nothing is created without a DLL");

        fs::write(&source, b"dll v1").unwrap();
        let (first, new) = copy_dll(&source, &dir).unwrap();
        assert!(new);
        assert_eq!(first, dir.join(installed_name(b"dll v1")));
        assert_eq!(fs::read(&first).unwrap(), b"dll v1");

        let (again, new) = copy_dll(&source, &dir).unwrap();
        assert_eq!(
            (again.as_path(), new),
            (first.as_path(), false),
            "an identical copy is reused"
        );

        fs::write(&source, b"dll v2").unwrap();
        let (second, new) = copy_dll(&source, &dir).unwrap();
        assert!(
            new && second != first,
            "a new DLL never overwrites the one audiodg holds"
        );
        assert_eq!(files_in(&dir).len(), 2);
    }

    #[test]
    fn a_damaged_copy_is_rewritten() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join(DLL_NAME);
        fs::write(&source, b"dll").unwrap();
        let dir = temp.path().join("dlls");
        let (path, _) = copy_dll(&source, &dir).unwrap();
        fs::write(&path, b"damaged").unwrap();
        assert_eq!(copy_dll(&source, &dir).unwrap(), (path.clone(), true));
        assert_eq!(fs::read(&path).unwrap(), b"dll");
    }

    #[test]
    fn a_folder_that_cannot_be_created_is_not_a_missing_dll() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join(DLL_NAME);
        fs::write(&source, b"dll").unwrap();
        let blocker = temp.path().join("file");
        fs::write(&blocker, b"").unwrap();
        assert!(matches!(
            copy_dll(&source, &blocker.join("dlls")),
            Err((false, _))
        ));
    }

    #[test]
    fn every_other_dll_goes_and_the_kept_one_stays() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("LiveChat").join("MicApo");
        fs::create_dir_all(&dir).unwrap();
        for name in ["old-1.dll", "old-2.dll", "kept.dll"] {
            fs::write(dir.join(name), name).unwrap();
        }
        let notes = delete_dlls(&dir, Some(&dir.join("kept.dll")));
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(files_in(&dir), ["kept.dll"]);

        assert!(delete_dlls(&dir, None).is_empty());
        assert!(!dir.exists(), "the folder goes with its last DLL");
        assert!(!dir.parent().unwrap().exists(), "and its empty parent");
        assert!(
            delete_dlls(&dir, None).is_empty(),
            "a missing folder is not an error"
        );
    }

    #[test]
    fn a_shared_parent_and_a_dll_in_use_stay() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("LiveChat");
        let dir = parent.join("MicApo");
        fs::create_dir_all(&dir).unwrap();
        fs::write(parent.join("other.txt"), b"").unwrap();
        let held = dir.join("held.dll");
        fs::write(&held, b"").unwrap();
        // audiodg holds its DLL without sharing deletion.
        let _open = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&held)
            .unwrap();
        let notes = delete_dlls(&dir, None);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("in use") && notes[0].contains("held.dll"),
            "{notes:?}"
        );
        assert!(held.exists() && parent.join("other.txt").exists());
    }

    #[test]
    fn the_log_folder_goes_with_its_parent_only_when_empty() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("LiveChat");
        let dir = parent.join("MicApo");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(SETUP_LOG), b"log").unwrap();
        remove_dir_and_parent(&dir);
        assert!(!parent.exists());

        fs::create_dir_all(&dir).unwrap();
        fs::write(parent.join("config.json"), b"{}").unwrap();
        remove_dir_and_parent(&dir);
        assert!(!dir.exists() && parent.join("config.json").exists());
    }

    #[test]
    fn a_planted_link_is_removed_without_touching_its_target() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep.txt"), b"keep").unwrap();
        let link = temp.path().join("MicApo");
        // A junction needs no privilege: any user can plant one.
        let made = Command::new(system_dir().join("cmd.exe"))
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert!(is_reparse(&link) && !is_reparse(&target));
        remove_link(&link).unwrap();
        assert!(!link.exists());
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep");
        remove_link(&target).unwrap();
        assert!(target.exists(), "a real folder is not a link");
        remove_link(&temp.path().join("missing")).unwrap();
    }

    /// Owner and DACL of `path`, as SDDL.
    fn sddl(path: &Path) -> String {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SDDL_REVISION_1, SE_FILE_OBJECT,
        };
        use windows::Win32::Security::{
            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        };
        use windows_core::PWSTR;

        let what = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let mut text = PWSTR::null();
        // SAFETY: both outputs are LocalAlloc blocks, freed once below.
        unsafe {
            let read = GetNamedSecurityInfoW(
                &HSTRING::from(path.as_os_str()),
                SE_FILE_OBJECT,
                what,
                None,
                None,
                None,
                None,
                &mut descriptor,
            );
            assert!(read.is_ok(), "{}: {read:?}", path.display());
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                what,
                &mut text,
                None,
            )
            .unwrap();
            let sddl = text.to_string().unwrap();
            let _ = LocalFree(Some(HLOCAL(text.0.cast())));
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            sddl
        }
    }

    /// Owner, DACL flags and ACEs (sorted) of an owner + DACL SDDL.
    fn parts(sddl: &str) -> (String, String, Vec<String>) {
        let rest = sddl.strip_prefix("O:").unwrap_or_else(|| panic!("{sddl}"));
        let (owner, dacl) = rest.split_once("D:").unwrap_or_else(|| panic!("{sddl}"));
        let (flags, aces) = dacl.split_once('(').unwrap_or((dacl, ""));
        let mut aces: Vec<String> = format!("({aces}")
            .split_inclusive(')')
            .filter(|ace| ace.len() > 2)
            .map(str::to_owned)
            .collect();
        aces.sort();
        (owner.to_owned(), flags.to_owned(), aces)
    }

    fn aces(grants: &[(&str, &str)]) -> Vec<String> {
        let mut aces: Vec<String> = grants
            .iter()
            .map(|(rights, sid)| format!("(A;OICI;{rights};;;{sid})"))
            .collect();
        aces.sort();
        aces
    }

    /// Gives the tree back to inherited rights before the temporary folder
    /// goes: an ACL left by a failed run would lock its owner out of it.
    struct ResetAcl<'a>(&'a Path);

    impl Drop for ResetAcl<'_> {
        fn drop(&mut self) {
            drop(
                Command::new(system_dir().join("icacls.exe"))
                    .arg(self.0)
                    .args(["/reset", "/T", "/C", "/Q"])
                    .output(),
            );
        }
    }

    const READ: &str = "0x1200a9";
    const MODIFY: &str = "0x1301bf";

    /// Gives Everyone modify rights on `path`, as a user who made the folder
    /// before the helper could.
    fn plant_rights(path: &Path) {
        icacls(&["/grant", "*S-1-1-0:(OI)(CI)M", "/Q"], path).unwrap();
        assert!(sddl(path).contains(";;;WD)"), "{}", sddl(path));
    }

    /// `S-1-5-21-…` of the user running the tests.
    fn current_user_sid() -> String {
        let out = Command::new(system_dir().join("whoami.exe"))
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let sid = text.trim().rsplit(',').next().unwrap().trim_matches('"');
        assert!(sid.starts_with("S-1-5-"), "{text}");
        sid.to_owned()
    }

    /// The folder and everything in it keep only the grants: rights a user
    /// left before the helper ran go, `/grant:r` alone would keep them.
    /// Runs unelevated, the folder given to the current user.
    #[test]
    fn rights_left_on_a_folder_made_before_us_are_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let _reset = ResetAcl(temp.path());
        let dir = temp.path().join("LiveChat");
        let inside = dir.join("MicApo");
        fs::create_dir_all(&inside).unwrap();
        plant_rights(&dir);
        plant_rights(&inside);
        let owner = format!("*{}", current_user_sid());
        secure_dir_for(&dir, &owner, &PARENT_GRANTS).unwrap();
        let grants = [("FA", "SY"), ("FA", "BA"), (READ, "BU"), (READ, "LS")];
        let (_, flags, granted) = parts(&sddl(&dir));
        assert!(flags.contains('P'), "inheritance cut: {flags}");
        assert_eq!(granted, aces(&grants));
        // What is inside only inherits the folder's grants.
        let (_, flags, granted) = parts(&sddl(&inside));
        assert!(!flags.contains('P'), "inheritance kept inside: {flags}");
        let inherited: Vec<String> = aces(&grants)
            .into_iter()
            .map(|ace| ace.replace(";OICI;", ";OICIID;"))
            .collect();
        assert_eq!(granted, inherited);
    }

    /// The grants of `grants` as a file inherits them from its folder.
    fn inherited(grants: &[(&str, &str)]) -> Vec<String> {
        aces(grants)
            .into_iter()
            .map(|ace| ace.replace(";OICI;", ";ID;"))
            .collect()
    }

    /// Leaves `file` with an empty, protected DACL, as the helper's
    /// `/grant:r … (OI)(CI)` used to: icacls skips such grants on a file.
    /// Set directly: `/inheritance:r` alone keeps the explicit ACEs a file
    /// may get when it is created (the CI runner's temporary folder).
    fn empty_dacl(file: &Path) {
        use windows::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows::Win32::Security::{
            InitializeAcl, ACL, ACL_REVISION, DACL_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION,
        };

        let mut acl = ACL::default();
        let size = u32::try_from(std::mem::size_of::<ACL>()).unwrap();
        // SAFETY: `acl` is a writable ACL header of `size` bytes, enough
        // for an ACL without any ACE; it lives for both calls.
        unsafe {
            InitializeAcl(&mut acl, size, ACL_REVISION).unwrap();
            SetNamedSecurityInfoW(
                &HSTRING::from(file.as_os_str()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&acl),
                None,
            )
            .ok()
            .unwrap();
        }
        let (_, flags, granted) = parts(&sddl(file));
        assert!(
            flags.contains('P') && granted.is_empty(),
            "{flags} {granted:?}"
        );
    }

    /// How SDDL writes `sid` (`LA` for the built-in administrator the CI
    /// runner uses, the full SID otherwise): read off a probe file.
    fn sddl_sid(sid: &str) -> String {
        let temp = tempfile::tempdir().unwrap();
        let probe = temp.path().join("probe");
        fs::write(&probe, b"").unwrap();
        // Emptied first: the runner's new files keep explicit ACEs.
        empty_dacl(&probe);
        let grant = format!("*{sid}:F");
        icacls(&["/grant:r", &grant, "/Q"], &probe).unwrap();
        let (_, _, granted) = parts(&sddl(&probe));
        assert_eq!(granted.len(), 1, "{granted:?}");
        let ace = granted.first().unwrap_or_else(|| panic!("{granted:?}"));
        let alias = ace.trim_end_matches(')').rsplit(';').next().unwrap();
        // Back to inherited rights, so the folder can go.
        icacls(&["/reset", "/Q"], &probe).unwrap();
        alias.to_owned()
    }

    /// Files already in the folder (a log, what an older install left)
    /// inherit the folder's grants: they stay readable, and the next run
    /// can set their owner again. Runs unelevated, the folder given to the
    /// current user.
    #[test]
    fn files_already_in_the_folder_inherit_its_grants() {
        let temp = tempfile::tempdir().unwrap();
        let _reset = ResetAcl(temp.path());
        let dir = temp.path().join("LiveChat");
        let log = dir.join("MicApo").join("setup.log");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, b"log").unwrap();
        let me = current_user_sid();
        let owner = format!("*{me}");
        // The owner keeps full control, as the administrators do for real:
        // the second run sets the owner again.
        let full = format!("{owner}:(OI)(CI)F");
        let mut grants = PARENT_GRANTS.to_vec();
        grants.push(&full);
        let alias = sddl_sid(&me);
        let expected = inherited(&[
            ("FA", "SY"),
            ("FA", "BA"),
            (READ, "BU"),
            (READ, "LS"),
            ("FA", &alias),
        ]);
        for run in ["first", "second"] {
            secure_dir_for(&dir, &owner, &grants)
                .unwrap_or_else(|error| panic!("{run} run: {error}"));
            let (_, _, granted) = parts(&sddl(&log));
            assert_eq!(granted, expected, "{run} run");
            assert_eq!(fs::read(&log).unwrap(), b"log", "{run} run");
        }
    }

    /// A file an older helper left without any grant is repaired, not a
    /// failure of every later installation.
    #[test]
    fn a_file_left_without_grants_is_repaired() {
        let temp = tempfile::tempdir().unwrap();
        let _reset = ResetAcl(temp.path());
        let dir = temp.path().join("LiveChat");
        let log = dir.join("MicApoSpike").join("apo.log");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, b"log").unwrap();
        empty_dacl(&log);
        let owner = format!("*{}", current_user_sid());
        secure_dir_for(&dir, &owner, &PARENT_GRANTS).unwrap();
        let (_, _, granted) = parts(&sddl(&log));
        assert_eq!(
            granted,
            inherited(&[("FA", "SY"), ("FA", "BA"), (READ, "BU"), (READ, "LS")])
        );
        assert_eq!(fs::read(&log).unwrap(), b"log");
    }

    /// Elevated (the CI runner), the log folder and its parent get the
    /// administrators as owner and exactly their grants, inheritance cut.
    /// Unelevated, the owner change is refused and reported, before any
    /// right is changed (`icacls /C` would exit 0 on that refusal).
    #[test]
    fn the_log_folders_get_their_owner_and_rights_or_a_reported_refusal() {
        let temp = tempfile::tempdir().unwrap();
        let _reset = ResetAcl(temp.path());
        let parent = temp.path().join("LiveChat");
        let dir = parent.join("MicApo");
        fs::create_dir_all(&parent).unwrap();
        plant_rights(&parent);
        // Left by an older install.
        let old = parent.join("old.log");
        fs::write(&old, b"old").unwrap();
        let before = sddl(&parent);
        let result = prepare_data_dir(&dir);
        if super::super::fake::elevated() {
            result.unwrap();
            let (owner, flags, granted) = parts(&sddl(&parent));
            assert_eq!(owner, "BA");
            assert!(flags.contains('P'), "inheritance cut: {flags}");
            let grants = [("FA", "SY"), ("FA", "BA"), (READ, "BU"), (READ, "LS")];
            assert_eq!(granted, aces(&grants), "before: {before}");
            let (owner, _, granted) = parts(&sddl(&old));
            assert_eq!(owner, "BA");
            assert_eq!(granted, inherited(&grants), "a file inside inherits");
            // The next run sets the owner again on it.
            prepare_data_dir(&dir).unwrap();
            let (owner, flags, granted) = parts(&sddl(&dir));
            assert_eq!(owner, "BA");
            assert!(flags.contains('P'), "inheritance cut: {flags}");
            let expected = aces(&[("FA", "SY"), ("FA", "BA"), (MODIFY, "LS"), (READ, "BU")]);
            assert_eq!(granted, expected, "before: {before}");
        } else {
            let error = result.unwrap_err();
            assert!(error.contains("/setowner"), "{error}");
            assert!(!dir.exists(), "{error}");
            assert_eq!(
                sddl(&parent),
                before,
                "rights changed after the refusal: {error}"
            );
        }
    }
}
