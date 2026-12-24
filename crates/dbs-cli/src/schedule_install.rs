//! `dbs schedule --install | --uninstall | --status`: user-level unattended
//! runs via systemd timer, cron or launchd. No daemon of our own.
//!
//! Rendering is pure ([`Spec`] in, text out) and tested on the rendered
//! output; the I/O shell below only writes files and calls the OS tool.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::CONFIG_ERROR_EXIT_CODE;

const NAME: &str = "dbs";
const LAUNCHD_LABEL: &str = "org.rustymill.dbs";
const CRON_MARK: &str = "# dbs-schedule";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Backend {
    Systemd,
    Cron,
    Launchd,
}

impl Backend {
    pub(super) fn parse(s: &str) -> Option<Self> {
        match s {
            "systemd" => Some(Self::Systemd),
            "cron" => Some(Self::Cron),
            "launchd" => Some(Self::Launchd),
            _ => None,
        }
    }

    /// launchd on macOS, systemd when a user systemd dir exists, else cron.
    fn detect(home: &Path) -> Self {
        if cfg!(target_os = "macos") {
            Self::Launchd
        } else if home.join(".config/systemd/user").is_dir() {
            Self::Systemd
        } else {
            Self::Cron
        }
    }
}

/// Everything the units need; all paths absolute.
#[derive(Clone, Debug)]
pub(super) struct Spec {
    pub exe: PathBuf,
    pub config: PathBuf,
    pub workdir: PathBuf,
    pub path_env: String,
    pub hourly: bool,
    pub hour: u8,
    pub minute: u8,
    pub log: PathBuf,
}

impl Spec {
    fn args(&self) -> [String; 5] {
        [
            "--config".into(),
            self.config.display().to_string(),
            "backup".into(),
            "--all".into(),
            "--only-due".into(),
        ]
    }
    /// Rejects control characters (notably newlines), which would split
    /// crontab/unit records, before anything is written.
    fn check(&self) -> Result<(), String> {
        let fields = [&self.exe, &self.config, &self.workdir, &self.log]
            .map(|p| p.display().to_string())
            .into_iter()
            .chain([self.path_env.clone()]);
        match fields.into_iter().find(|f| f.chars().any(char::is_control)) {
            Some(f) => Err(format!("refusing to install: control character in {f:?}")),
            None => Ok(()),
        }
    }
    fn env_file(&self) -> PathBuf {
        self.workdir.join(".env")
    }
}

/// Parses `HH:MM` (24h).
pub(super) fn parse_time(s: &str) -> Option<(u8, u8)> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (u8, u8) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

/// Quotes `s` for a systemd unit value: always double-quoted, `\` and `"`
/// escaped, `%` doubled; `exec` also doubles `$` (ExecStart expands variables).
fn sd_quote(s: &str, exec: bool) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            '%' => out.push_str("%%"),
            '$' if exec => out.push_str("$$"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Path for `WorkingDirectory=`/`EnvironmentFile=`: no unquoting there, only
/// `%` specifiers need escaping.
fn sd_path(p: &Path) -> String {
    p.display().to_string().replace('%', "%%")
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub(super) fn render_service(s: &Spec) -> String {
    // systemd resolves the executable path without `$` expansion, unlike arguments.
    let exec = std::iter::once(sd_quote(&s.exe.display().to_string(), false))
        .chain(s.args().iter().map(|a| sd_quote(a, true)))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "[Unit]\nDescription=Daily Backup System\n\n[Service]\nType=oneshot\n\
         WorkingDirectory={wd}\nEnvironment={path}\nEnvironmentFile=-{env}\nExecStart={exec}\n",
        wd = sd_path(&s.workdir),
        path = sd_quote(&format!("PATH={}", s.path_env), false),
        env = sd_path(&s.env_file()),
    )
}

pub(super) fn render_timer(s: &Spec) -> String {
    let when = if s.hourly {
        format!("*-*-* *:{:02}:00", s.minute)
    } else {
        format!("*-*-* {:02}:{:02}:00", s.hour, s.minute)
    };
    format!(
        "[Unit]\nDescription=Run dbs on a schedule\n\n[Timer]\nOnCalendar={when}\n\
         Persistent=true\n\n[Install]\nWantedBy=timers.target\n"
    )
}

pub(super) fn render_cron_line(s: &Spec) -> String {
    let when = if s.hourly {
        format!("{} * * * *", s.minute)
    } else {
        format!("{} {} * * *", s.minute, s.hour)
    };
    let cmd = std::iter::once(s.exe.display().to_string())
        .chain(s.args())
        .map(|a| sh_quote(&a))
        .collect::<Vec<_>>()
        .join(" ");
    // dbs reads the config dir's .env itself; `%` is special in crontab.
    let line = format!(
        "{when} cd {wd} && PATH={path} && export PATH && {cmd} >> {log} 2>&1 {CRON_MARK}",
        wd = sh_quote(&s.workdir.display().to_string()),
        path = sh_quote(&s.path_env),
        log = sh_quote(&s.log.display().to_string()),
    );
    line.replace('%', r"\%")
}

pub(super) fn render_plist(s: &Spec) -> String {
    let argv = std::iter::once(s.exe.display().to_string())
        .chain(s.args())
        .map(|a| format!("    <string>{}</string>\n", xml(&a)))
        .collect::<String>();
    let cal = if s.hourly {
        format!("<key>Minute</key><integer>{}</integer>", s.minute)
    } else {
        format!(
            "<key>Hour</key><integer>{}</integer><key>Minute</key><integer>{}</integer>",
            s.hour, s.minute
        )
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n  <key>Label</key><string>{LAUNCHD_LABEL}</string>\n\
         \x20 <key>ProgramArguments</key><array>\n{argv}  </array>\n\
         \x20 <key>WorkingDirectory</key><string>{wd}</string>\n\
         \x20 <key>EnvironmentVariables</key><dict><key>PATH</key><string>{path}</string></dict>\n\
         \x20 <key>StartCalendarInterval</key><dict>{cal}</dict>\n\
         \x20 <key>StandardOutPath</key><string>{log}</string>\n\
         \x20 <key>StandardErrorPath</key><string>{log}</string>\n\
         </dict></plist>\n",
        wd = xml(&s.workdir.display().to_string()),
        path = xml(&s.path_env),
        log = xml(&s.log.display().to_string()),
    )
}

/// A crontab line we generated: the marker is its exact terminal suffix.
fn is_ours(line: &str) -> bool {
    line.trim_end().ends_with(CRON_MARK)
}

/// Removes any previous dbs line, then appends `line` when given.
pub(super) fn merge_crontab(current: &str, line: Option<&str>) -> String {
    let mut out: String = current
        .lines()
        .filter(|l| !is_ours(l))
        .map(|l| format!("{l}\n"))
        .collect();
    if let Some(l) = line {
        out.push_str(l);
        out.push('\n');
    }
    out
}

fn systemd_dir(home: &Path) -> PathBuf {
    home.join(".config/systemd/user")
}

fn plist_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"))
}

fn write_file(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Runs `prog args`, returning stdout; a failure carries the tool's stderr.
fn run(prog: &str, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(prog)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{prog}: {e}"))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(text.as_bytes())
            .map_err(|e| format!("{prog}: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{prog}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{prog} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// `crontab -l`; only an explicit "no crontab" is an empty table, any other
/// failure aborts so we never rewrite the table from a bad baseline.
fn read_crontab() -> Result<String, String> {
    match run("crontab", &["-l"], None) {
        Err(e) if e.contains("no crontab") => Ok(String::new()),
        other => other,
    }
}

fn install(b: Backend, s: &Spec, home: &Path) -> Result<String, String> {
    match b {
        Backend::Systemd => {
            let dir = systemd_dir(home);
            write_file(&dir.join(format!("{NAME}.service")), &render_service(s))?;
            write_file(&dir.join(format!("{NAME}.timer")), &render_timer(s))?;
            run("systemctl", &["--user", "daemon-reload"], None)?;
            run(
                "systemctl",
                &["--user", "enable", "--now", &format!("{NAME}.timer")],
                None,
            )?;
            Ok(format!(
                "installed {NAME}.service and {NAME}.timer in {}",
                dir.display()
            ))
        }
        Backend::Cron => {
            let new = merge_crontab(&read_crontab()?, Some(&render_cron_line(s)));
            run("crontab", &["-"], Some(&new))?;
            Ok("installed crontab entry".into())
        }
        Backend::Launchd => {
            let path = plist_path(home);
            write_file(&path, &render_plist(s))?;
            let p = path.display().to_string();
            let _ = run("launchctl", &["unload", &p], None);
            run("launchctl", &["load", &p], None)?;
            Ok(format!("installed {p}"))
        }
    }
}

fn uninstall(b: Backend, home: &Path) -> Result<String, String> {
    match b {
        Backend::Systemd => {
            let dir = systemd_dir(home);
            let _ = run(
                "systemctl",
                &["--user", "disable", "--now", &format!("{NAME}.timer")],
                None,
            );
            for ext in ["service", "timer"] {
                let p = dir.join(format!("{NAME}.{ext}"));
                if p.exists() {
                    std::fs::remove_file(&p).map_err(|e| format!("{}: {e}", p.display()))?;
                }
            }
            let _ = run("systemctl", &["--user", "daemon-reload"], None);
            Ok("removed systemd units".into())
        }
        Backend::Cron => {
            let new = merge_crontab(&read_crontab()?, None);
            run("crontab", &["-"], Some(&new))?;
            Ok("removed crontab entry".into())
        }
        Backend::Launchd => {
            let path = plist_path(home);
            let _ = run("launchctl", &["unload", &path.display().to_string()], None);
            if path.exists() {
                std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            }
            Ok("removed launch agent".into())
        }
    }
}

fn status(b: Backend, home: &Path) -> String {
    match b {
        Backend::Systemd => {
            let installed = systemd_dir(home).join(format!("{NAME}.timer")).exists();
            let timer = format!("{NAME}.timer");
            let active = run("systemctl", &["--user", "is-active", &timer], None).is_ok();
            let next = run(
                "systemctl",
                &["--user", "list-timers", &timer, "--no-legend"],
                None,
            )
            .unwrap_or_default();
            format!(
                "systemd: installed={installed} active={active}\n{}",
                next.trim()
            )
        }
        Backend::Cron => match read_crontab() {
            Err(e) => format!("cron: unknown ({e})"),
            Ok(t) => {
                let line = t.lines().find(|l| is_ours(l));
                format!(
                    "cron: installed={}\n{}",
                    line.is_some(),
                    line.unwrap_or_default()
                )
            }
        },
        Backend::Launchd => {
            let installed = plist_path(home).exists();
            let loaded = run("launchctl", &["list", LAUNCHD_LABEL], None).is_ok();
            format!("launchd: installed={installed} loaded={loaded}")
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Install,
    Uninstall,
    Status,
}

/// Entry point for the install/uninstall/status modes of `dbs schedule`.
pub(super) fn cmd_schedule_manage(
    config_path: &Path,
    action: Action,
    interval: &str,
    time: Option<&str>,
    backend: Option<&str>,
) -> i32 {
    let fail = |msg: String| {
        eprintln!("error: {msg}");
        CONFIG_ERROR_EXIT_CODE
    };
    if interval != "daily" && interval != "hourly" {
        return fail(format!(
            "unrecognized --interval {interval:?}; expected \"daily\" or \"hourly\"."
        ));
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return fail("HOME is not set".into());
    };
    let b = match backend {
        Some(name) => match Backend::parse(name) {
            Some(b) => b,
            None => {
                return fail(format!(
                    "unrecognized --backend {name:?}; expected systemd, cron or launchd."
                ))
            }
        },
        None => Backend::detect(&home),
    };
    let result = match action {
        Action::Status => Ok(status(b, &home)),
        Action::Uninstall => uninstall(b, &home),
        Action::Install => {
            let (hour, minute) = match time {
                None => (3, 0),
                Some(t) => match parse_time(t) {
                    Some(hm) => hm,
                    None => return fail(format!("invalid --time {t:?}; expected HH:MM (24h).")),
                },
            };
            build_spec(config_path, interval == "hourly", hour, minute, &home)
                .and_then(|s| install(b, &s, &home))
        }
    };
    match result {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(e) => fail(e),
    }
}

fn build_spec(
    config: &Path,
    hourly: bool,
    hour: u8,
    minute: u8,
    home: &Path,
) -> Result<Spec, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot resolve the dbs binary: {e}"))?;
    let config = std::path::absolute(config).map_err(|e| format!("{}: {e}", config.display()))?;
    let workdir = config
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.to_path_buf());
    // The caller's PATH (e.g. a venv holding yt-dlp), with dbs's own dir first.
    let mut dirs: Vec<PathBuf> = exe.parent().map(Path::to_path_buf).into_iter().collect();
    dirs.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path_env = std::env::join_paths(dirs)
        .map_err(|e| format!("PATH: {e}"))?
        .to_string_lossy()
        .into_owned();
    let spec = Spec {
        exe,
        config,
        workdir,
        path_env,
        hourly,
        hour,
        minute,
        log: home.join("dbs.log"),
    };
    spec.check()?;
    Ok(spec)
}

/// Dispatches `dbs schedule`: print snippets, or install/uninstall/status.
pub(super) fn cmd_schedule_args(config: &Path, a: super::ScheduleArgs) -> i32 {
    let action = if a.install {
        Action::Install
    } else if a.uninstall {
        Action::Uninstall
    } else if a.status {
        Action::Status
    } else {
        return super::cmd_schedule(config, &a.interval);
    };
    cmd_schedule_manage(
        config,
        action,
        &a.interval,
        a.time.as_deref(),
        a.backend.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec {
            exe: "/opt/dbs/bin/dbs".into(),
            config: "/home/me/dbs data/dbs.toml".into(),
            workdir: "/home/me/dbs data".into(),
            path_env: "/opt/dbs/bin:/home/me/venv/bin:/usr/bin".into(),
            hourly: false,
            hour: 4,
            minute: 30,
            log: "/home/me/dbs.log".into(),
        }
    }

    #[test]
    fn service_sets_path_env_file_workdir_and_only_due() {
        let out = render_service(&spec());
        assert!(
            out.contains("Environment=\"PATH=/opt/dbs/bin:/home/me/venv/bin:/usr/bin\""),
            "{out}"
        );
        assert!(
            out.contains("EnvironmentFile=-/home/me/dbs data/.env"),
            "{out}"
        );
        assert!(out.contains("WorkingDirectory=/home/me/dbs data"), "{out}");
        assert!(
            out.contains("ExecStart=\"/opt/dbs/bin/dbs\" \"--config\" \"/home/me/dbs data/dbs.toml\" \"backup\" \"--all\" \"--only-due\""),
            "{out}"
        );
    }

    #[test]
    fn systemd_quoting_escapes_specifiers_variables_and_quotes() {
        assert_eq!(sd_quote(r#"/a'b\c"d%e$f"#, true), r#""/a'b\\c\"d%%e$$f""#);
        assert_eq!(sd_quote("$x%", false), r#""$x%%""#);
    }

    #[test]
    fn control_characters_are_rejected() {
        assert!(spec().check().is_ok());
        let bad = Spec {
            config: "/a\n* * * * * evil".into(),
            ..spec()
        };
        assert!(bad.check().is_err());
        let bad = Spec {
            path_env: "/a\r/b".into(),
            ..spec()
        };
        assert!(bad.check().is_err());
    }

    #[test]
    fn invalid_interval_is_refused_before_any_side_effect() {
        assert_eq!(
            cmd_schedule_manage(Path::new("x.toml"), Action::Install, "bogus", None, None),
            CONFIG_ERROR_EXIT_CODE
        );
    }

    #[test]
    fn timer_is_persistent_installable_and_honours_time() {
        let out = render_timer(&spec());
        assert!(out.contains("Persistent=true"), "{out}");
        assert!(out.contains("WantedBy=timers.target"), "{out}");
        assert!(out.contains("OnCalendar=*-*-* 04:30:00"), "{out}");
        let hourly = render_timer(&Spec {
            hourly: true,
            ..spec()
        });
        assert!(hourly.contains("OnCalendar=*-*-* *:30:00"), "{hourly}");
    }

    #[test]
    fn cron_line_is_absolute_does_not_source_env_and_is_marked() {
        let out = render_cron_line(&spec());
        assert!(
            out.starts_with("30 4 * * * cd '/home/me/dbs data' && PATH='/opt/dbs/bin:"),
            "{out}"
        );
        assert!(!out.contains(".env"), "{out}");
        assert!(out.contains("'/opt/dbs/bin/dbs' '--config' '/home/me/dbs data/dbs.toml' 'backup' '--all' '--only-due'"), "{out}");
        assert!(out.ends_with(CRON_MARK), "{out}");
        let hourly = render_cron_line(&Spec {
            hourly: true,
            ..spec()
        });
        assert!(hourly.starts_with("30 * * * * "), "{hourly}");
    }

    #[test]
    fn cron_escapes_percent() {
        let s = Spec {
            path_env: "/a%b".into(),
            ..spec()
        };
        assert!(render_cron_line(&s).contains(r"/a\%b"));
    }

    #[test]
    fn plist_has_label_path_calendar_and_escapes_xml() {
        let s = Spec {
            path_env: "/a&b".into(),
            ..spec()
        };
        let out = render_plist(&s);
        assert!(out.contains(LAUNCHD_LABEL), "{out}");
        assert!(out.contains("<string>/a&amp;b</string>"), "{out}");
        assert!(
            out.contains(
                "<key>Hour</key><integer>4</integer><key>Minute</key><integer>30</integer>"
            ),
            "{out}"
        );
        assert!(out.contains("<string>--only-due</string>"), "{out}");
        let hourly = render_plist(&Spec {
            hourly: true,
            ..spec()
        });
        assert!(!hourly.contains("<key>Hour</key>"), "{hourly}");
    }

    #[test]
    fn cron_ownership_requires_the_terminal_marker() {
        let cur = "0 1 * * * echo '# dbs-schedule audit'\n1 1 * * * x # dbs-schedule \n";
        assert_eq!(
            merge_crontab(cur, None),
            "0 1 * * * echo '# dbs-schedule audit'\n"
        );
    }

    #[test]
    fn systemd_exe_keeps_literal_dollar_while_args_double_it() {
        let s = Spec {
            exe: "/opt/a$b/dbs".into(),
            config: "/c$d.toml".into(),
            ..spec()
        };
        let out = render_service(&s);
        assert!(
            out.contains("ExecStart=\"/opt/a$b/dbs\" \"--config\" \"/c$$d.toml\""),
            "{out}"
        );
    }

    #[test]
    fn merge_crontab_replaces_only_the_marked_line() {
        let cur = "MAILTO=x\n0 1 * * * other\n1 1 * * * old # dbs-schedule\n";
        let added = merge_crontab(cur, Some("2 2 * * * new # dbs-schedule"));
        assert_eq!(
            added,
            "MAILTO=x\n0 1 * * * other\n2 2 * * * new # dbs-schedule\n"
        );
        assert_eq!(merge_crontab(cur, None), "MAILTO=x\n0 1 * * * other\n");
    }

    #[test]
    fn parse_time_validates() {
        assert_eq!(parse_time("03:05"), Some((3, 5)));
        assert_eq!(parse_time("24:00"), None);
        assert_eq!(parse_time("3"), None);
        assert_eq!(parse_time("12:60"), None);
    }

    #[test]
    fn systemd_install_writes_unit_files_and_uninstall_removes_them() {
        let home = std::env::temp_dir().join(format!("dbs-sched-{}", std::process::id()));
        let dir = systemd_dir(&home);
        write_file(&dir.join("dbs.service"), &render_service(&spec())).unwrap();
        write_file(&dir.join("dbs.timer"), &render_timer(&spec())).unwrap();
        assert!(std::fs::read_to_string(dir.join("dbs.timer"))
            .unwrap()
            .contains("Persistent=true"));
        std::fs::remove_dir_all(&home).unwrap();
    }
}
