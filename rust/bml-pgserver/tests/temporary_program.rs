//! Login entries and the update schedule refuse a program on a disk image or
//! in a temporary place (#467). Alone in its file, so in its own process, as
//! it changes `HOME`.
#![cfg(target_os = "macos")]

use std::path::Path;

use bml_pgserver::autostart::enable;
use bml_pgserver::error::PgServerError;
use bml_pgserver::schedule::{schedule_updates, WEEKLY_DAYS};

#[test]
fn login_entries_refuse_a_temporary_program() {
    // Were the check missing, no real login item may be registered: with a
    // file as the home folder, reading the old entry fails before launchd is
    // asked for anything.
    let home = tempfile::NamedTempFile::new().unwrap();
    std::env::set_var("HOME", home.path());
    let exe = Path::new("/private/var/folders/T/AppTranslocation/1/d/B.app/Contents/MacOS/bml");
    let config = tempfile::tempdir().unwrap();
    for refused in [
        enable(exe, config.path()),
        schedule_updates(exe, config.path(), WEEKLY_DAYS),
    ] {
        let e = refused.unwrap_err();
        assert!(matches!(e, PgServerError::TemporaryProgram { .. }), "{e}");
    }
}
