//! Restarting the audio services (P0 findings).
//!
//! A new DLL only needs the audio engine (Audiosrv, hence audiodg) to
//! restart. A change of the endpoint's effect keys needs the endpoint
//! builder too; stopping it also stops its dependents, and `net stop /y`
//! leaves them stopped, so the ones that were running are started again.

use std::process::Command;

use super::files::system_dir;
use super::registry::Res;

/// What a restart needs from the service manager: `Sc` on this PC, a
/// scripted one in the tests.
pub trait Control {
    fn running(&mut self, service: &str) -> bool;
    fn dependents(&mut self, service: &str) -> Vec<String>;
    /// Runs `net <args>`; returns a line for the log.
    fn net(&mut self, args: &[&str]) -> String;
}

/// The service manager of this PC, through `sc.exe` and `net.exe`.
pub struct Sc;

fn tool(name: &str) -> Command {
    Command::new(system_dir().join(name))
}

impl Control for Sc {
    fn running(&mut self, service: &str) -> bool {
        tool("sc.exe")
            .args(["query", service])
            .output()
            .is_ok_and(|o| is_running(&String::from_utf8_lossy(&o.stdout)))
    }

    fn dependents(&mut self, service: &str) -> Vec<String> {
        tool("sc.exe")
            .args(["enumdepend", service, "4096"])
            .output()
            .map(|o| parse_dependents(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    }

    fn net(&mut self, args: &[&str]) -> String {
        match tool("net.exe").args(args).output() {
            Ok(o) => format!("net {}: exit {:?}", args.join(" "), o.status.code()),
            Err(e) => format!("net {}: {e}", args.join(" ")),
        }
    }
}

/// True when `sc query` reports the service running. Field names are not
/// translated; display names are, and never reach this line.
pub fn is_running(output: &str) -> bool {
    output.lines().any(|line| {
        line.trim_start()
            .strip_prefix("STATE")
            .is_some_and(|state| state.contains("RUNNING"))
    })
}

/// The service names `sc enumdepend` lists.
pub fn parse_dependents(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("SERVICE_NAME:"))
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

/// Stops `service` with its dependents, starts `start`, then the
/// dependents that were running. Returns what it did, for the log.
fn restart(
    control: &mut impl Control,
    service: &str,
    start: &str,
    wanted: &[&str],
) -> Res<Vec<String>> {
    let to_restart: Vec<String> = control
        .dependents(service)
        .into_iter()
        .filter(|s| control.running(s))
        .collect();
    let mut notes = vec![
        control.net(&["stop", service, "/y"]),
        control.net(&["start", start]),
    ];
    for dependent in &to_restart {
        if !control.running(dependent) {
            notes.push(control.net(&["start", dependent]));
        }
    }
    let down: Vec<&&str> = wanted.iter().filter(|s| !control.running(s)).collect();
    if down.is_empty() {
        Ok(notes)
    } else {
        Err(format!(
            "not running after the restart: {down:?} ({})",
            notes.join("; ")
        ))
    }
}

/// Audiosrv only: enough for a new DLL or the kill switch.
pub fn restart_engine(control: &mut impl Control) -> Res<Vec<String>> {
    restart(control, "Audiosrv", "Audiosrv", &["Audiosrv"])
}

/// The endpoint builder and the engine: needed after an endpoint change.
pub fn restart_all(control: &mut impl Control) -> Res<Vec<String>> {
    restart(
        control,
        "AudioEndpointBuilder",
        "Audiosrv",
        &["AudioEndpointBuilder", "Audiosrv"],
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// `sc query` of a running and of a stopped service, as Windows prints
    /// them (French Windows: only display names are translated).
    const RUNNING: &str = "\r\nSERVICE_NAME: Audiosrv \r\n        TYPE               : 10  WIN32_OWN_PROCESS  \r\n        STATE              : 4  RUNNING \r\n                                (STOPPABLE, NOT_PAUSABLE, IGNORES_SHUTDOWN)\r\n        WIN32_EXIT_CODE    : 0  (0x0)\r\n";
    const STOPPED: &str = "\r\nSERVICE_NAME: Fax \r\n        TYPE               : 10  WIN32_OWN_PROCESS  \r\n        STATE              : 1  STOPPED \r\n        WIN32_EXIT_CODE    : 1077  (0x435)\r\n";
    const ENUMDEPEND: &str = "[SC] EnumDependentServices: entriesread = 3\r\n\r\nSERVICE_NAME: midisrv\r\nDISPLAY_NAME: Service MIDI de Windows (RUNNING)\r\n        STATE              : 4  RUNNING \r\n\r\nSERVICE_NAME: AarSvc_2004a5\r\nDISPLAY_NAME: Agent Activation Runtime_2004a5\r\n        STATE              : 1  STOPPED \r\n\r\nSERVICE_NAME: Audiosrv\r\nDISPLAY_NAME: Audio Windows\r\n        STATE              : 4  RUNNING \r\n";

    /// The real service manager, read only: nothing is started or stopped.
    #[test]
    fn sc_reads_the_service_manager_of_this_pc() {
        let mut sc = Sc;
        // The RPC service runs on every Windows.
        assert!(sc.running("RpcSs"));
        assert!(!sc.running("LiveChat.NoSuchService"));
        // Windows Audio depends on the endpoint builder, running or not.
        let dependents = sc.dependents("AudioEndpointBuilder");
        assert!(
            dependents
                .iter()
                .any(|name| name.eq_ignore_ascii_case("Audiosrv")),
            "{dependents:?}"
        );
        assert_eq!(
            sc.net(&["helpmsg", "2182"]),
            "net helpmsg 2182: exit Some(0)"
        );
    }

    #[test]
    fn the_state_line_says_whether_a_service_runs() {
        assert!(is_running(RUNNING));
        assert!(!is_running(STOPPED));
        assert!(!is_running(""), "sc failed: not running");
        assert!(
            !is_running(
                "DISPLAY_NAME: RUNNING man\r\n        STATE              : 1  STOPPED \r\n"
            ),
            "only the state counts"
        );
    }

    #[test]
    fn every_dependent_is_listed_by_its_service_name() {
        assert_eq!(
            parse_dependents(ENUMDEPEND),
            ["midisrv", "AarSvc_2004a5", "Audiosrv"]
        );
        assert!(parse_dependents("[SC] OpenService FAILED 1060:\r\n").is_empty());
        assert!(parse_dependents("SERVICE_NAME:   \r\n").is_empty());
    }

    /// A service manager in memory: `net stop /y` stops a service and its
    /// dependents, `net start` starts a service and what it depends on.
    #[derive(Default)]
    struct Manager {
        running: BTreeSet<String>,
        /// Service -> the services it depends on.
        needs: BTreeMap<String, Vec<String>>,
        /// Services that refuse to start.
        broken: BTreeSet<String>,
        log: Vec<String>,
    }

    impl Manager {
        fn new(running: &[&str], needs: &[(&str, &[&str])]) -> Manager {
            Manager {
                running: running.iter().map(|s| (*s).to_owned()).collect(),
                needs: needs
                    .iter()
                    .map(|(s, n)| ((*s).to_owned(), n.iter().map(|x| (*x).to_owned()).collect()))
                    .collect(),
                ..Manager::default()
            }
        }

        fn direct_dependents(&self, service: &str) -> Vec<String> {
            self.needs
                .iter()
                .filter(|(_, needs)| needs.iter().any(|n| n == service))
                .map(|(s, _)| s.clone())
                .collect()
        }

        fn stop(&mut self, service: &str) {
            for dependent in self.direct_dependents(service) {
                self.stop(&dependent);
            }
            self.running.remove(service);
        }

        /// False when the service, or one it needs, refuses to start.
        fn start(&mut self, service: &str) -> bool {
            if self.broken.contains(service) {
                return false;
            }
            for need in self.needs.get(service).cloned().unwrap_or_default() {
                if !self.start(&need) {
                    return false;
                }
            }
            self.running.insert(service.to_owned());
            true
        }
    }

    impl Control for Manager {
        fn running(&mut self, service: &str) -> bool {
            self.running.contains(service)
        }

        fn dependents(&mut self, service: &str) -> Vec<String> {
            // Direct and indirect, as `sc enumdepend` lists them.
            let mut out = Vec::new();
            let mut todo = self.direct_dependents(service);
            while let Some(next) = todo.pop() {
                if !out.contains(&next) {
                    todo.extend(self.direct_dependents(&next));
                    out.push(next);
                }
            }
            out
        }

        fn net(&mut self, args: &[&str]) -> String {
            match args {
                ["stop", service, "/y"] => self.stop(service),
                ["start", service] => {
                    let _started = self.start(service);
                }
                other => panic!("unexpected net {other:?}"),
            }
            let line = args.join(" ");
            self.log.push(line.clone());
            line
        }
    }

    /// The audio services of the P0 PC: AarSvc was stopped before.
    fn audio() -> Manager {
        Manager::new(
            &[
                "AudioEndpointBuilder",
                "Audiosrv",
                "midisrv",
                "LightingService",
            ],
            &[
                ("Audiosrv", &["AudioEndpointBuilder"]),
                ("midisrv", &["AudioEndpointBuilder"]),
                ("LightingService", &["Audiosrv"]),
                ("AarSvc", &["Audiosrv"]),
            ],
        )
    }

    #[test]
    fn an_endpoint_change_restarts_both_services_and_the_dependents_that_ran() {
        let mut manager = audio();
        let notes = restart_all(&mut manager).unwrap();
        assert_eq!(notes.len(), manager.log.len(), "every action is noted");
        assert_eq!(
            manager.log[..2],
            ["stop AudioEndpointBuilder /y", "start Audiosrv"]
        );
        let started: BTreeSet<&str> = manager.log[2..].iter().map(String::as_str).collect();
        assert_eq!(
            started,
            BTreeSet::from(["start midisrv", "start LightingService"]),
            "AarSvc was stopped: it stays stopped"
        );
        let expected: BTreeSet<String> = audio().running;
        assert_eq!(manager.running, expected);
    }

    #[test]
    fn a_dependent_already_back_is_not_started_twice() {
        // Starting Audiosrv brings the endpoint builder back by itself.
        let mut manager = audio();
        restart_all(&mut manager).unwrap();
        assert!(!manager
            .log
            .contains(&"start AudioEndpointBuilder".to_owned()));
        assert_eq!(
            manager
                .log
                .iter()
                .filter(|l| *l == "start Audiosrv")
                .count(),
            1
        );
    }

    #[test]
    fn a_new_dll_restarts_the_engine_only() {
        let mut manager = audio();
        restart_engine(&mut manager).unwrap();
        assert_eq!(
            manager.log,
            [
                "stop Audiosrv /y",
                "start Audiosrv",
                "start LightingService"
            ]
        );
        assert!(manager.running.contains("midisrv"), "untouched");
    }

    #[test]
    fn a_service_that_does_not_come_back_fails_the_restart_by_name() {
        let mut manager = audio();
        manager.broken.insert("Audiosrv".to_owned());
        let error = restart_all(&mut manager).unwrap_err();
        assert!(error.contains("\"Audiosrv\""), "{error}");
        assert!(!error.contains("\"AudioEndpointBuilder\""), "{error}");
        assert!(error.contains("stop AudioEndpointBuilder /y"), "{error}");
        let mut manager = audio();
        manager.broken.insert("Audiosrv".to_owned());
        assert!(restart_engine(&mut manager).is_err());
    }
}
