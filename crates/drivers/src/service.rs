//! Starting and stopping the database services of this computer. The window only knows
//! [`ServiceControl`], so nothing here has to touch a real service to be tested.

use std::io::{Error, Result};
use std::process::Command;
use std::time::{Duration, Instant};

use dbms_core::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Stopped,
    /// Starting, stopping or paused.
    Changing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub name: String,
    pub state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Start,
    Stop,
    Restart,
}

pub trait ServiceControl: Send + Sync {
    /// Every service of the computer.
    fn list(&self) -> Result<Vec<Service>>;
    /// Asks for a start (`true`) or a stop; the service changes afterwards.
    fn request(&self, name: &str, start: bool) -> Result<()>;
}

/// The services that look like servers of `dialect`, by the names their installers give.
pub fn of_dialect(control: &dyn ServiceControl, dialect: Dialect) -> Result<Vec<Service>> {
    let prefixes: &[&str] = match dialect {
        Dialect::MySql => &["mysql", "mariadb"],
        Dialect::Postgres => &["postgresql"],
        Dialect::MsSql => &["mssql", "sqlserveragent", "sqlagent$"],
        Dialect::Oracle => &["oracleservice", "oracle"],
        Dialect::ClickHouse => &["clickhouse"],
        _ => &[],
    };
    let mut found = control.list()?;
    found.retain(|s| prefixes.iter().any(|p| s.name.to_ascii_lowercase().starts_with(p)));
    Ok(found)
}

/// Does `action` and waits until the service says it is done.
pub fn perform(control: &dyn ServiceControl, name: &str, action: Action, wait: Duration) -> Result<()> {
    let steps: &[bool] = match action {
        Action::Start => &[true],
        Action::Stop => &[false],
        Action::Restart => &[false, true],
    };
    for &start in steps {
        let wanted = if start { State::Running } else { State::Stopped };
        let state = || {
            let services = control.list()?;
            services.iter().find(|s| s.name == name).map(|s| s.state).ok_or_else(|| Error::other("no such service"))
        };
        if state()? == wanted {
            continue;
        }
        control.request(name, start)?;
        let since = Instant::now();
        while state()? != wanted {
            if since.elapsed() > wait {
                let verb = if start { "start" } else { "stop" };
                return Err(Error::other(format!("{name} did not {verb} in {} s", wait.as_secs())));
            }
            std::thread::sleep(Duration::from_millis(500).min(wait));
        }
    }
    Ok(())
}

/// Windows services through `sc.exe`. Changing one asks Windows for elevation.
pub struct Windows;

fn system(tool: &str) -> Command {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    #[allow(unused_mut)]
    let mut command = Command::new(std::path::Path::new(&root).join("System32").join(tool));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        // CREATE_NO_WINDOW
        command.creation_flags(0x0800_0000);
    }
    command
}

impl ServiceControl for Windows {
    fn list(&self) -> Result<Vec<Service>> {
        let out =
            system("sc.exe").args(["query", "type=", "service", "state=", "all", "bufsize=", "262144"]).output()?;
        if !out.status.success() {
            return Err(Error::other("cannot read the list of services"));
        }
        Ok(parse(&String::from_utf8_lossy(&out.stdout)))
    }

    fn request(&self, name: &str, start: bool) -> Result<()> {
        let script = elevated(name, start)?;
        let status = system("WindowsPowerShell\\v1.0\\powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::other("Windows did not do it: elevation was refused or the service rejected the request"))
        }
    }
}

/// The PowerShell line that runs `sc.exe start|stop` elevated.
fn elevated(name: &str, start: bool) -> Result<String> {
    // The name goes into a command line, so only what service names are made of.
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "_-.$".contains(c)) {
        return Err(Error::other("this service name cannot be used"));
    }
    let verb = if start { "start" } else { "stop" };
    Ok(format!(
        "$ErrorActionPreference = 'Stop'; $p = Start-Process -FilePath \"$env:SystemRoot\\System32\\sc.exe\" \
         -ArgumentList '{verb}','{name}' -Verb RunAs -WindowStyle Hidden -Wait -PassThru; exit $p.ExitCode"
    ))
}

/// Reads the `SERVICE_NAME` and `STATE` lines of `sc query`.
fn parse(text: &str) -> Vec<Service> {
    let mut found: Vec<Service> = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        match key.trim() {
            "SERVICE_NAME" => found.push(Service { name: value.trim().to_owned(), state: State::Changing }),
            "STATE" => {
                if let Some(service) = found.last_mut() {
                    service.state = match value.split_whitespace().next() {
                        Some("1") => State::Stopped,
                        Some("4") => State::Running,
                        _ => State::Changing,
                    };
                }
            }
            _ => {}
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Changes state as asked, unless it is stuck.
    struct Fake {
        services: Mutex<Vec<Service>>,
        asked: Mutex<Vec<(String, bool)>>,
        stuck: bool,
    }

    impl Fake {
        fn new(stuck: bool) -> Self {
            let text = "SERVICE_NAME: MySQL80\n  TYPE  : 10\n  STATE : 4  RUNNING\n\n\
                        SERVICE_NAME: postgresql-x64-18\n  STATE : 1  STOPPED\n\nSERVICE_NAME: Spooler\n  STATE : 4\n";
            Self { services: Mutex::new(parse(text)), asked: Mutex::default(), stuck }
        }
    }

    impl ServiceControl for Fake {
        fn list(&self) -> Result<Vec<Service>> {
            Ok(self.services.lock().unwrap().clone())
        }

        fn request(&self, name: &str, start: bool) -> Result<()> {
            self.asked.lock().unwrap().push((name.into(), start));
            if !self.stuck {
                for s in self.services.lock().unwrap().iter_mut().filter(|s| s.name == name) {
                    s.state = if start { State::Running } else { State::Stopped };
                }
            }
            Ok(())
        }
    }

    #[test]
    fn only_the_servers_of_the_engine_are_offered() {
        let found = of_dialect(&Fake::new(false), Dialect::MySql).unwrap();
        assert_eq!(found, [Service { name: "MySQL80".into(), state: State::Running }]);
        assert!(of_dialect(&Fake::new(false), Dialect::Sqlite).unwrap().is_empty());
    }

    #[test]
    fn restart_stops_then_starts_and_a_stuck_service_is_reported() {
        let fake = Fake::new(false);
        perform(&fake, "MySQL80", Action::Restart, Duration::ZERO).unwrap();
        assert_eq!(*fake.asked.lock().unwrap(), [("MySQL80".into(), false), ("MySQL80".into(), true)]);
        // Nothing to do, nothing asked.
        perform(&fake, "MySQL80", Action::Start, Duration::ZERO).unwrap();
        assert_eq!(fake.asked.lock().unwrap().len(), 2);
        let stuck = Fake::new(true);
        let error = perform(&stuck, "MySQL80", Action::Stop, Duration::ZERO).unwrap_err().to_string();
        assert_eq!(error, "MySQL80 did not stop in 0 s");
        assert!(perform(&fake, "nothing", Action::Start, Duration::ZERO).is_err());
    }

    #[test]
    fn a_name_cannot_add_commands() {
        assert!(elevated("MSSQL$SQLEXPRESS", true).unwrap().contains("'start','MSSQL$SQLEXPRESS'"));
        for bad in ["", "a'; calc", "a b", "a\"b"] {
            assert!(elevated(bad, false).is_err(), "{bad}");
        }
    }
}
