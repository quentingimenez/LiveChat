//! Restarting the audio engine.
//!
//! audiodg reads a microphone's effects when it builds that microphone's
//! streams, and loads a new DLL only when it starts: restarting Audiosrv
//! (hence audiodg) applies both, as Soundpad does. The endpoint builder is
//! never restarted: that re-enumerates every audio device of the PC, and
//! virtual devices (Voicemeeter, Sonar) stayed gone until relaunched.
//! `net stop /y` also stops Audiosrv's dependents and leaves them stopped,
//! so the ones that were running are started again.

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

const ENGINE: &str = "Audiosrv";

/// Stops Audiosrv with its dependents, starts it, then the dependents that
/// were running. Returns what it did, for the log.
pub fn restart_engine(control: &mut impl Control) -> Res<Vec<String>> {
    let to_restart: Vec<String> = control
        .dependents(ENGINE)
        .into_iter()
        .filter(|s| control.running(s))
        .collect();
    let mut notes = vec![control.net(&["stop", ENGINE, "/y"])];
    // `net stop /y` fails when a dependent refuses to stop: Audiosrv still
    // runs, and starting it would restart nothing.
    let stopped = !control.running(ENGINE);
    if stopped {
        notes.push(control.net(&["start", ENGINE]));
    }
    for dependent in &to_restart {
        if !control.running(dependent) {
            notes.push(control.net(&["start", dependent]));
        }
    }
    if !stopped {
        return Err(format!("{ENGINE} did not stop ({})", notes.join("; ")));
    }
    if control.running(ENGINE) {
        Ok(notes)
    } else {
        Err(format!(
            "{ENGINE} is not running after the restart ({})",
            notes.join("; ")
        ))
    }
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
        /// Services that refuse to stop: `net stop /y` then fails, and
        /// what they depend on keeps running.
        stubborn: BTreeSet<String>,
        /// Service -> services that start with it (a trigger).
        triggers: BTreeMap<String, Vec<String>>,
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

        /// False when the service, or one that depends on it, refuses to
        /// stop: the dependents stopped before it stay stopped.
        fn stop(&mut self, service: &str) -> bool {
            for dependent in self.direct_dependents(service) {
                if !self.stop(&dependent) {
                    return false;
                }
            }
            if self.stubborn.contains(service) && self.running.contains(service) {
                return false;
            }
            self.running.remove(service);
            true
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
            for follower in self.triggers.get(service).cloned().unwrap_or_default() {
                self.running.insert(follower);
            }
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
                ["stop", service, "/y"] => {
                    let _stopped = self.stop(service);
                }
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
    fn the_engine_restarts_with_the_dependents_that_ran_and_never_the_endpoint_builder() {
        let mut manager = audio();
        let notes = restart_engine(&mut manager).unwrap();
        assert_eq!(notes, manager.log, "every action is noted");
        assert_eq!(
            manager.log,
            [
                "stop Audiosrv /y",
                "start Audiosrv",
                "start LightingService"
            ],
            "AarSvc was stopped: it stays stopped"
        );
        assert!(
            !manager
                .log
                .iter()
                .any(|l| l.contains("AudioEndpointBuilder")),
            "{:?}",
            manager.log
        );
        assert_eq!(manager.running, audio().running, "midisrv untouched");
    }

    #[test]
    fn a_dependent_already_back_is_not_started_twice() {
        let mut manager = audio();
        manager
            .triggers
            .insert("Audiosrv".to_owned(), vec!["LightingService".to_owned()]);
        restart_engine(&mut manager).unwrap();
        assert_eq!(manager.log, ["stop Audiosrv /y", "start Audiosrv"]);
        assert_eq!(manager.running, audio().running);
    }

    /// A dependent that refuses to stop keeps Audiosrv up: `net start` would
    /// then find it running and nothing would have restarted. The restart
    /// fails, and the dependents stopped on the way are started again.
    #[test]
    fn an_engine_that_does_not_stop_fails_the_restart() {
        let mut manager = audio();
        manager.running.insert("AarSvc".to_owned());
        manager.stubborn.insert("LightingService".to_owned());
        let before = manager.running.clone();
        let error = restart_engine(&mut manager).unwrap_err();
        assert!(error.starts_with("Audiosrv did not stop"), "{error}");
        assert!(error.contains("stop Audiosrv /y"), "{error}");
        assert!(
            !manager.log.iter().any(|l| l == "start Audiosrv"),
            "{:?}",
            manager.log
        );
        assert_eq!(manager.running, before, "AarSvc is started again");
    }

    #[test]
    fn an_engine_that_does_not_come_back_fails_the_restart() {
        let mut manager = audio();
        manager.broken.insert("Audiosrv".to_owned());
        let error = restart_engine(&mut manager).unwrap_err();
        assert!(error.starts_with("Audiosrv is not running"), "{error}");
        assert!(error.contains("stop Audiosrv /y"), "{error}");
    }
}
