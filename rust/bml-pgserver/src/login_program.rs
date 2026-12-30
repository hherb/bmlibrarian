//! Whether a program will still be there at the next login: login entries and
//! the update schedule record its path, so one on a mounted disk image, or in
//! macOS's temporary copy of a downloaded app, stops working (#467).

use std::path::{Path, PathBuf};

use crate::error::PgServerError;

/// Where macOS mounts disk images (and other disks).
const VOLUMES_DIR: &str = "/Volumes";

/// The folder macOS runs a downloaded app from, on a temporary read-only
/// mount, until it is moved in the Finder (Gatekeeper App Translocation).
const TRANSLOCATION_DIR: &str = "AppTranslocation";

/// Refuse `exe` for a login entry when its path, or the program a symlink
/// there leads to, goes away: macOS only, as no other installer of ours is
/// run from an image.
///
/// # Errors
///
/// [`PgServerError::TemporaryProgram`], which says what to do.
pub fn check_stays(exe: &Path) -> Result<(), PgServerError> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let read_only = read_only_mounts();
    // `current_exe` does not follow a symlink on macOS. A path that cannot be
    // resolved is judged as given.
    let target = exe.canonicalize().unwrap_or_else(|_| exe.to_owned());
    if is_temporary(exe, &read_only) || is_temporary(&target, &read_only) {
        return Err(PgServerError::TemporaryProgram {
            program: exe.to_owned(),
        });
    }
    Ok(())
}

/// Where read-only volumes are mounted.
fn read_only_mounts() -> Vec<PathBuf> {
    // shortcut: a volume mounted `nobrowse` is not in this list, so it is not
    // recognised; add it if a person ever starts the app from one.
    sysinfo::Disks::new_with_refreshed_list()
        .iter()
        .filter(|disk| disk.is_read_only())
        .map(|disk| disk.mount_point().to_path_buf())
        .collect()
}

/// Whether `exe` is translocated, or on one of `read_only_mounts` under
/// [`VOLUMES_DIR`] (a disk image; an app on a writable external disk stays).
fn is_temporary(exe: &Path, read_only_mounts: &[PathBuf]) -> bool {
    exe.components().any(|c| c.as_os_str() == TRANSLOCATION_DIR)
        || read_only_mounts
            .iter()
            .any(|mount| mount.starts_with(VOLUMES_DIR) && exe.starts_with(mount))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary(exe: &str) -> bool {
        // The system volume is read-only too, and is a prefix of every path.
        let mounts = ["/", "/Volumes/BMLibrarian"].map(PathBuf::from);
        is_temporary(Path::new(exe), &mounts)
    }

    #[test]
    fn a_program_on_a_disk_image_is_temporary() {
        assert!(temporary(
            "/Volumes/BMLibrarian/BMLibrarian.app/Contents/MacOS/bml"
        ));
    }

    #[test]
    fn a_translocated_program_is_temporary() {
        assert!(temporary(
            "/private/var/folders/ab/xyz/T/AppTranslocation/1-2-3/d/BMLibrarian.app/Contents/MacOS/bml"
        ));
    }

    #[test]
    fn an_installed_program_stays() {
        for exe in [
            "/Applications/BMLibrarian.app/Contents/MacOS/bml",
            "/Users/a/Applications/BMLibrarian.app/Contents/MacOS/bml",
            // A writable external disk, also one named like the image.
            "/Volumes/External/BMLibrarian.app/Contents/MacOS/bml",
            "/Volumes/BMLibrarian 1/BMLibrarian.app/Contents/MacOS/bml",
        ] {
            assert!(!temporary(exe), "{exe}");
        }
    }

    // The mount list is what recognises a disk image; macOS's own system
    // volume is read-only, so it is always in it.
    #[cfg(target_os = "macos")]
    #[test]
    fn read_only_volumes_are_listed() {
        let mounts = read_only_mounts();
        assert!(mounts.contains(&PathBuf::from("/")), "{mounts:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_link_to_a_temporary_program_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path().join(TRANSLOCATION_DIR);
        std::fs::create_dir(&place).unwrap();
        std::fs::write(place.join("bml"), b"").unwrap();
        let link = dir.path().join("bml");
        std::os::unix::fs::symlink(place.join("bml"), &link).unwrap();
        assert!(check_stays(&link).is_err());
    }

    // That `enable` and `schedule_updates` call the check is tested in
    // `tests/temporary_program.rs`.
    #[cfg(target_os = "macos")]
    #[test]
    fn refusing_a_temporary_program_says_what_to_do() {
        let exe = Path::new("/private/var/folders/T/AppTranslocation/1/d/B.app/Contents/MacOS/bml");
        let e = check_stays(exe).unwrap_err().to_string();
        assert!(e.contains("Applications"), "{e}");
    }

    #[test]
    fn this_test_program_stays() {
        check_stays(&std::env::current_exe().unwrap()).unwrap();
    }
}
