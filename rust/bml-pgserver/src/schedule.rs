//! Running `bml library update` every few days, per user, without admin
//! rights, beside the login entry of [`crate::autostart`].
//!
//! Every scheduler starts `bml library update --if-older-than <days>` once a
//! day (at [`DAILY_RUN_HOUR`]); the command itself does nothing until the
//! last complete update is that old, so an interval survives restarts and
//! an unfinished update is carried on the next day. macOS: a LaunchAgent with
//! `StartCalendarInterval` and `RunAtLoad` (a day missed while asleep runs on
//! wake, one missed while off at the next login). Linux: a `systemd --user`
//! timer with `Persistent` (a missed run happens at the next login).
//! Windows: a per-user Scheduled Task (unverified, #397). There is one entry
//! per user; scheduling again replaces it. Like the login entry it records
//! the running `bml`, so schedule from an installed `bml`, not a `cargo run`
//! build.

use std::ffi::OsString;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::fs;
use std::path::Path;
#[cfg(any(target_os = "linux", windows))]
use std::process::Command;

#[cfg(target_os = "macos")]
use crate::autostart::{
    bootout, bootstrap, launch_agent_path, launchd_domain, read_previous, restore_launch_agent,
};
#[cfg(target_os = "linux")]
use crate::autostart::{home, read_previous, SYSTEMD_USER_DIR};
use crate::autostart::{systemd_quote, windows_quote, xml_escape, SYSTEMD_UNIT_NAME};
#[cfg(any(target_os = "linux", windows))]
use crate::control::run;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::error::file_error;
use crate::error::PgServerError;
use crate::login_program::check_stays;

/// The LaunchAgent label (macOS).
pub const UPDATE_AGENT_LABEL: &str = "org.bmlibrarian.library-update";
/// The `systemd --user` service running the update (Linux).
pub const UPDATE_SERVICE_NAME: &str = "bml-library-update.service";
/// The `systemd --user` timer starting [`UPDATE_SERVICE_NAME`] (Linux).
pub const UPDATE_TIMER_NAME: &str = "bml-library-update.timer";
/// The folder `systemctl --user enable` links [`UPDATE_TIMER_NAME`] into (the
/// timer has `WantedBy=timers.target`).
#[cfg(any(target_os = "linux", all(test, unix)))]
const TIMER_WANTS_DIR: &str = "timers.target.wants";
/// The Scheduled Task's name (Windows).
pub const UPDATE_TASK_NAME: &str = "BMLibrarian Library Update";
/// Where a scheduled update writes its output, in the configuration folder.
pub const UPDATE_LOG_NAME: &str = "bml-library-update.log";
/// The default schedule: once a week.
pub const WEEKLY_DAYS: u32 = 7;
/// The hour of the day (local time) the daily trigger fires.
pub const DAILY_RUN_HOUR: u32 = 12;

/// The scheduled command:
/// `bml --config-dir <dir> library update --if-older-than <days>`.
pub fn update_args(exe: &Path, config_dir: &Path, days: u32) -> Vec<OsString> {
    vec![
        exe.as_os_str().to_owned(),
        "--config-dir".into(),
        config_dir.as_os_str().to_owned(),
        "library".into(),
        "update".into(),
        "--if-older-than".into(),
        days.to_string().into(),
    ]
}

/// Where a scheduled update's output goes, if the scheduler keeps it (not
/// on Windows, where a Scheduled Task's output is discarded).
pub fn update_log_path(config_dir: &Path) -> Option<std::path::PathBuf> {
    (!cfg!(windows)).then(|| config_dir.join(UPDATE_LOG_NAME))
}

/// The LaunchAgent plist: every day at [`DAILY_RUN_HOUR`] and at login,
/// logging to [`UPDATE_LOG_NAME`] in `config_dir`.
pub fn render_update_agent(exe: &Path, config_dir: &Path, days: u32) -> String {
    let log = xml_escape(&config_dir.join(UPDATE_LOG_NAME).to_string_lossy());
    let args: String = update_args(exe, config_dir, days)
        .iter()
        .map(|a| {
            format!(
                "        <string>{}</string>\n",
                xml_escape(&a.to_string_lossy())
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{UPDATE_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>StartCalendarInterval</key>
    <dict>
        <key>Hour</key>
        <integer>{DAILY_RUN_HOUR}</integer>
        <key>Minute</key>
        <integer>0</integer>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// The `systemd --user` service the timer starts, appending its output to
/// [`UPDATE_LOG_NAME`] in `config_dir`; ordered after the server's login
/// entry, so a run caught up at login waits for the database.
pub fn render_update_service(exe: &Path, config_dir: &Path, days: u32) -> String {
    let line = update_args(exe, config_dir, days)
        .iter()
        .map(systemd_quote)
        .collect::<Vec<_>>()
        .join(" ");
    // A path setting is not quoted; only specifiers (`%`) need escaping.
    let log = config_dir
        .join(UPDATE_LOG_NAME)
        .to_string_lossy()
        .replace('%', "%%");
    format!(
        "[Unit]\nDescription=Update the BMLibrarian library\n\
         After={SYSTEMD_UNIT_NAME}\n\n\
         [Service]\nType=oneshot\nExecStart={line}\n\
         StandardOutput=append:{log}\nStandardError=append:{log}\n"
    )
}

/// The `systemd --user` timer: every day at [`DAILY_RUN_HOUR`], and at the
/// next login when that was missed.
pub fn render_update_timer(days: u32) -> String {
    format!(
        "[Unit]\nDescription=Update the BMLibrarian library every {days} day(s)\n\n\
         [Timer]\nOnCalendar=*-*-* {DAILY_RUN_HOUR:02}:00:00\nPersistent=true\n\n\
         [Install]\nWantedBy=timers.target\n"
    )
}

/// The command the Windows Scheduled Task runs, every argument quoted.
pub fn windows_task_command(exe: &Path, config_dir: &Path, days: u32) -> String {
    update_args(exe, config_dir, days)
        .iter()
        .map(windows_quote)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run `bml library update` every `days` days (replacing an earlier schedule).
/// On macOS replacing the entry stops a scheduled update running now (launchd
/// ends its job, at worst losing the paper in flight); the next trigger
/// carries on.
///
/// # Errors
///
/// `days` is 0, `exe` will not stay where it is ([`check_stays`]), or the
/// scheduler refused the entry; a failed re-schedule on macOS or Linux puts
/// the old entry back.
pub fn schedule_updates(exe: &Path, config_dir: &Path, days: u32) -> Result<(), PgServerError> {
    if days == 0 {
        return Err(PgServerError::Io(std::io::Error::other(
            "updates cannot be scheduled every 0 days",
        )));
    }
    check_stays(exe)?;
    #[cfg(target_os = "macos")]
    {
        let plist = launch_agent_path(UPDATE_AGENT_LABEL)?;
        let domain = launchd_domain()?;
        let previous = read_previous(&plist)?;
        bootout(&domain, UPDATE_AGENT_LABEL)?;
        let agents = plist.parent().expect("plist path has a parent");
        fs::create_dir_all(agents)
            .map_err(file_error(agents))
            .and_then(|()| {
                fs::write(&plist, render_update_agent(exe, config_dir, days))
                    .map_err(file_error(&plist))
            })
            .and_then(|()| bootstrap(&domain, &plist))
            .map_err(|error| {
                restore_launch_agent(&plist, previous, error, |old| bootstrap(&domain, old))
            })
    }
    #[cfg(target_os = "linux")]
    {
        let unit_dir = home()?.join(SYSTEMD_USER_DIR);
        fs::create_dir_all(&unit_dir).map_err(file_error(&unit_dir))?;
        let service = unit_dir.join(UPDATE_SERVICE_NAME);
        let timer = unit_dir.join(UPDATE_TIMER_NAME);
        let (old_service, old_timer) = (read_previous(&service)?, read_previous(&timer)?);
        // The writes are undone too: a failed timer write must not leave the
        // service file replaced. So is a link `enable` made before the start
        // failed; one that had a timer before stays.
        let link = unit_dir.join(TIMER_WANTS_DIR).join(UPDATE_TIMER_NAME);
        let was_enabled = old_timer.is_some() && link.symlink_metadata().is_ok();
        let mut undo = vec![(&*service, old_service), (&*timer, old_timer)];
        if !was_enabled {
            undo.push((&*link, None));
        }
        let mut reloaded = false;
        let enabled = (|| {
            fs::write(&service, render_update_service(exe, config_dir, days))
                .map_err(file_error(&service))?;
            fs::write(&timer, render_update_timer(days)).map_err(file_error(&timer))?;
            daemon_reload()?;
            reloaded = true;
            let mut enable = Command::new("systemctl");
            enable.args(["--user", "enable", "--now", UPDATE_TIMER_NAME]);
            run(enable).map(drop)
        })();
        enabled.map_err(|error| restore_update_units(&timer, undo, error, reloaded, daemon_reload))
    }
    #[cfg(windows)]
    {
        // shortcut: a day missed while the computer is off is not caught up
        // (schtasks has no "run when available" flag); the next day's run is.
        let mut schtasks = Command::new("schtasks");
        schtasks
            .args(["/Create", "/SC", "DAILY", "/ST"])
            .arg(format!("{DAILY_RUN_HOUR:02}:00"))
            .args(["/TN", UPDATE_TASK_NAME, "/TR"])
            .arg(windows_task_command(exe, config_dir, days))
            .arg("/F");
        run(schtasks).map(drop)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (exe, config_dir);
        Err(PgServerError::Io(std::io::Error::other(
            "scheduled updates are not supported on this platform",
        )))
    }
}

/// Undo a Linux schedule that failed with `error`: put each of `files` (the
/// unit files, and the link `enable` may have made) back as it was (`None`: no
/// file), then, when systemd had read the new units (`reloaded`), `reload` so
/// it reads the old ones again. Returns the error to report: `error` itself
/// when undone; a file not put back is a leftover (each one named); a failed
/// reload only is reported as not loaded again, naming `timer`, which is what
/// systemd schedules.
#[cfg(any(target_os = "linux", test))]
fn restore_update_units(
    timer: &Path,
    files: Vec<(&Path, Option<Vec<u8>>)>,
    error: PgServerError,
    reloaded: bool,
    reload: impl FnOnce() -> Result<(), PgServerError>,
) -> PgServerError {
    let mut error = error;
    let mut restored = true;
    for (path, previous) in files {
        if let Err(source) = crate::autostart::restore_file(path, previous) {
            restored = false;
            error = PgServerError::AutostartLeftover {
                error: Box::new(error),
                path: path.to_owned(),
                source,
            };
        }
    }
    if !restored || !reloaded {
        return error;
    }
    match reload() {
        Ok(()) => error,
        Err(source) => PgServerError::AutostartNotReloaded {
            error: Box::new(error),
            path: timer.to_owned(),
            source: Box::new(source),
        },
    }
}

/// Remove the file or link at `path`; whether there was one.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn remove_if_there(path: &Path) -> Result<bool, PgServerError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(file_error(path)(e)),
    }
}

/// Make `systemd --user` read the unit files again.
#[cfg(target_os = "linux")]
fn daemon_reload() -> Result<(), PgServerError> {
    let mut reload = Command::new("systemctl");
    reload.args(["--user", "daemon-reload"]);
    run(reload).map(drop)
}

/// Stop scheduled updates. An update running now is left alone, except a
/// scheduled one on macOS, which launchd ends (at worst losing the paper in
/// flight).
///
/// # Errors
///
/// The scheduler entry could not be removed.
pub fn unschedule_updates() -> Result<(), PgServerError> {
    #[cfg(target_os = "macos")]
    {
        let plist = launch_agent_path(UPDATE_AGENT_LABEL)?;
        match fs::remove_file(&plist) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(file_error(&plist)(e))
            }
            _ => {}
        }
        bootout(&launchd_domain()?, UPDATE_AGENT_LABEL)
    }
    #[cfg(target_os = "linux")]
    {
        let unit_dir = home()?.join(SYSTEMD_USER_DIR);
        let timer = unit_dir.join(UPDATE_TIMER_NAME);
        let had_timer = timer.try_exists().map_err(file_error(&timer))?;
        if had_timer {
            let mut disable = Command::new("systemctl");
            disable.args(["--user", "disable", "--now", UPDATE_TIMER_NAME]);
            run(disable)?;
            fs::remove_file(&timer).map_err(file_error(&timer))?;
        }
        // `disable` removes the link; one whose timer file is gone (an undo by
        // an earlier bml) is left to us.
        let had_link = remove_if_there(&unit_dir.join(TIMER_WANTS_DIR).join(UPDATE_TIMER_NAME))?;
        let had_service = remove_if_there(&unit_dir.join(UPDATE_SERVICE_NAME))?;
        // Without units to forget, `manual` needs no systemd at all.
        if had_timer || had_link || had_service {
            daemon_reload()
        } else {
            Ok(())
        }
    }
    #[cfg(windows)]
    {
        let present = Command::new("schtasks")
            .args(["/Query", "/TN", UPDATE_TASK_NAME])
            .output()
            .map_err(|source| PgServerError::Spawn {
                program: "schtasks".into(),
                source,
            })?
            .status
            .success();
        if present {
            let mut schtasks = Command::new("schtasks");
            schtasks.args(["/Delete", "/TN", UPDATE_TASK_NAME, "/F"]);
            run(schtasks)?;
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Err(PgServerError::Io(std::io::Error::other(
            "scheduled updates are not supported on this platform",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn exe() -> PathBuf {
        PathBuf::from("/Apps/My bml/bml")
    }

    #[test]
    fn the_agent_runs_daily_and_at_login_with_the_interval_in_the_command() {
        let plist = render_update_agent(&exe(), Path::new("/cfg & co"), WEEKLY_DAYS);
        assert!(
            plist.contains("<key>StartCalendarInterval</key>"),
            "{plist}"
        );
        assert!(plist.contains(&format!("<integer>{DAILY_RUN_HOUR}</integer>")));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains(
            "<string>update</string>\n        <string>--if-older-than</string>\n        <string>7</string>"
        ));
        assert!(plist.contains("/cfg &amp; co"), "escaped");
    }

    #[test]
    fn the_timer_fires_daily_and_catches_up() {
        let timer = render_update_timer(3);
        assert!(timer.contains("OnCalendar=*-*-* 12:00:00\n"), "{timer}");
        assert!(timer.contains("Persistent=true"));
    }

    #[test]
    fn the_service_quotes_its_arguments_and_logs_to_the_file() {
        let unit = render_update_service(&exe(), Path::new("/cfg 100%"), 3);
        assert!(unit.contains("After=bml-pgserver.service\n"), "{unit}");
        assert_ne!(UPDATE_SERVICE_NAME, SYSTEMD_UNIT_NAME);
        assert_ne!(UPDATE_AGENT_LABEL, crate::autostart::LAUNCH_AGENT_LABEL);
        assert!(
            unit.contains(
                r#"ExecStart="/Apps/My bml/bml" "--config-dir" "/cfg 100%%" "library" "update" "--if-older-than" "3""#
            ),
            "{unit}"
        );
        // Built as the renderer builds it (`\` before the name on Windows).
        let log = Path::new("/cfg 100%")
            .join(UPDATE_LOG_NAME)
            .to_string_lossy()
            .replace('%', "%%");
        assert!(
            unit.contains(&format!("StandardOutput=append:{log}\n")),
            "{unit}"
        );
        assert!(unit.contains(&format!("StandardError=append:{log}\n")));
    }

    #[test]
    fn the_task_command_quotes_every_argument() {
        assert_eq!(
            windows_task_command(Path::new(r"C:\bml.exe"), Path::new(r"D:\"), 7),
            r#""C:\bml.exe" "--config-dir" "D:\\" "library" "update" "--if-older-than" "7""#
        );
    }

    #[test]
    fn zero_days_is_refused() {
        assert!(schedule_updates(&exe(), Path::new("/cfg"), 0).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn plist_passes_plutil_lint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.plist");
        std::fs::write(&path, render_update_agent(&exe(), dir.path(), 3)).unwrap();
        let out = std::process::Command::new("plutil")
            .arg("-lint")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    fn systemctl_failed(status: i32) -> PgServerError {
        PgServerError::Command {
            program: "systemctl".to_owned(),
            status: Some(status),
            stderr: format!("attempt failed with {status}"),
        }
    }

    #[test]
    fn failed_linux_schedule_restores_both_units_and_reloads_only_if_read() {
        let dir = tempfile::tempdir().unwrap();
        let (service, timer) = (dir.path().join("s.service"), dir.path().join("t.timer"));
        let write_new = || {
            std::fs::write(&service, "new").unwrap();
            std::fs::write(&timer, "new").unwrap();
        };

        // Not read by systemd yet (no bus, a failed write): no reload, the
        // original error unchanged.
        write_new();
        let e = restore_update_units(
            &timer,
            vec![(&service, Some(b"old".to_vec())), (&timer, None)],
            systemctl_failed(1),
            false,
            || panic!("nothing to reload"),
        );
        assert!(
            matches!(
                e,
                PgServerError::Command {
                    status: Some(1),
                    ..
                }
            ),
            "{e}"
        );
        assert_eq!(std::fs::read(&service).unwrap(), b"old");
        assert!(!timer.exists());

        // Read: reloaded after the restore.
        write_new();
        let mut reloads = 0;
        let e = restore_update_units(
            &timer,
            vec![(&service, None), (&timer, None)],
            systemctl_failed(1),
            true,
            || {
                assert!(!service.exists() && !timer.exists(), "restored first");
                reloads += 1;
                Ok(())
            },
        );
        assert!(matches!(e, PgServerError::Command { .. }), "{e}");
        assert_eq!(reloads, 1);

        // A failed reload after a good restore is not a leftover to delete.
        write_new();
        let e = restore_update_units(
            &timer,
            vec![(&service, None), (&timer, None)],
            systemctl_failed(1),
            true,
            || Err(systemctl_failed(5)),
        );
        let text = e.to_string();
        assert!(
            matches!(e, PgServerError::AutostartNotReloaded { .. })
                && text.contains("attempt failed with 5")
                && !text.contains("delete"),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_timer_link_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let timer = dir.path().join(UPDATE_TIMER_NAME);
        let wants = dir.path().join(TIMER_WANTS_DIR);
        std::fs::create_dir(&wants).unwrap();
        let link = wants.join(UPDATE_TIMER_NAME);
        let enabled = || {
            std::fs::write(&timer, "new").unwrap();
            std::os::unix::fs::symlink(&timer, &link).unwrap();
        };

        // A failed schedule takes back the link `enable` made.
        enabled();
        let e = restore_update_units(
            &timer,
            vec![(&timer, None), (&link, None)],
            systemctl_failed(1),
            true,
            || Ok(()),
        );
        assert!(matches!(e, PgServerError::Command { .. }), "{e}");
        assert!(link.symlink_metadata().is_err());

        // `manual` finds one an earlier bml left behind.
        enabled();
        std::fs::remove_file(&timer).unwrap();
        assert!(remove_if_there(&link).unwrap());
        assert!(link.symlink_metadata().is_err());
        assert!(!remove_if_there(&link).unwrap());
    }

    #[test]
    fn units_not_put_back_are_each_named() {
        let dir = tempfile::tempdir().unwrap();
        let service = dir.path().join("gone/s.service");
        let timer = dir.path().join("gone/t.timer");
        let e = restore_update_units(
            &timer,
            vec![
                (&service, Some(b"old".to_vec())),
                (&timer, Some(b"old".to_vec())),
            ],
            systemctl_failed(1),
            true,
            || panic!("not restored, so not reloaded"),
        );
        let text = e.to_string();
        assert!(
            matches!(e, PgServerError::AutostartLeftover { .. }),
            "{text}"
        );
        assert!(
            text.contains("s.service")
                && text.contains("t.timer")
                && text.contains("attempt failed with 1"),
            "{text}"
        );
    }
}
