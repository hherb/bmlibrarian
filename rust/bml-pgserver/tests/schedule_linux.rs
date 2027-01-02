//! The Linux update schedule against a fake `systemctl` and home folder. One
//! test in a file of its own, because it changes `HOME` and `PATH`.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

use bml_pgserver::schedule::{
    schedule_updates, unschedule_updates, UPDATE_SERVICE_NAME, UPDATE_TIMER_NAME,
};

/// `enable` makes its link, then fails to start the timer.
const SYSTEMCTL: &str = "#!/bin/sh
if [ \"$2\" = enable ]; then
  cd \"$HOME/.config/systemd/user\" || exit 9
  /bin/mkdir -p timers.target.wants
  /bin/ln -sf \"../$4\" \"timers.target.wants/$4\"
  echo 'no bus' >&2
  exit 1
fi
";

#[test]
fn a_failed_schedule_leaves_systemd_as_it_was() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let systemctl = bin.join("systemctl");
    fs::write(&systemctl, SYSTEMCTL).unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("HOME", home.path());
    std::env::set_var("PATH", &bin);

    let units = home.path().join(".config/systemd/user");
    let (service, timer) = (
        units.join(UPDATE_SERVICE_NAME),
        units.join(UPDATE_TIMER_NAME),
    );
    let link = units.join("timers.target.wants").join(UPDATE_TIMER_NAME);
    let linked = || link.symlink_metadata().is_ok();
    let schedule = || schedule_updates(Path::new("/opt/bml"), home.path(), 7);

    // Never scheduled: nothing stays.
    let e = schedule().unwrap_err().to_string();
    assert!(e.contains("no bus"), "{e}");
    assert!(!service.exists() && !timer.exists() && !linked());

    // A working schedule stays as it was, its link too.
    fs::write(&service, "old service").unwrap();
    fs::write(&timer, "old timer").unwrap();
    symlink(&timer, &link).unwrap();
    schedule().unwrap_err();
    assert_eq!(fs::read_to_string(&service).unwrap(), "old service");
    assert_eq!(fs::read_to_string(&timer).unwrap(), "old timer");
    assert!(linked(), "the old schedule still starts at login");

    // A link an earlier bml left without its timer: a failed schedule does
    // not keep it, and neither does `manual`.
    fs::remove_file(&timer).unwrap();
    fs::remove_file(&service).unwrap();
    schedule().unwrap_err();
    assert!(!linked());
    symlink(&timer, &link).unwrap();
    unschedule_updates().unwrap();
    assert!(!linked());
}
