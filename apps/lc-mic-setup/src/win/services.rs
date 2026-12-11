//! Restarting the audio engine.
//!
//! audiodg reads a microphone's effects when it builds that microphone's
//! streams, and loads a new DLL only when it starts: restarting Audiosrv
//! (hence audiodg) applies both, as Soundpad does. The endpoint builder is
//! never restarted: that re-enumerates every audio device of the PC, and
//! virtual devices (Voicemeeter, Sonar) stayed gone until relaunched.
//!
//! The helper drives the service manager itself, looking at the states
//! every [`POLL`]: `net stop` and `net start` waited about two seconds and
//! a half after each change before going on, and the PC stayed silent
//! meanwhile (measured on 2026-12-11: 2.9 s of silence for 9.7 s of
//! restart). Audiosrv's dependents that ran are stopped first (the
//! manager refuses to stop a service others still need), then started
//! again after it, and only those.
#![allow(unsafe_code)]

use std::time::{Duration, Instant};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_MORE_DATA, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
    ERROR_SERVICE_NOT_ACTIVE,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, EnumDependentServicesW, OpenSCManagerW, OpenServiceW,
    QueryServiceStatus, StartServiceW, ENUM_SERVICE_STATUSW, SC_HANDLE, SC_MANAGER_CONNECT,
    SERVICE_ACTIVE, SERVICE_CONTROL_STOP, SERVICE_ENUMERATE_DEPENDENTS, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STOP,
    SERVICE_STOPPED,
};

use super::registry::Res;

/// How often the states are looked at while a service stops or starts.
pub const POLL: Duration = Duration::from_millis(25);
/// The longest a service is given to stop, or to start.
pub const WAIT: Duration = Duration::from_secs(20);

/// A service's state, as far as the restart cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Stopped,
    Running,
    /// Starting, stopping, paused or in between.
    Changing,
}

/// What a restart needs from the service manager: [`Scm`] on this PC, a
/// scripted one in the tests.
pub trait Control {
    fn state(&mut self, service: &str) -> Res<State>;
    /// The running services that depend on `service`, directly or not, in
    /// the order to stop them.
    fn running_dependents(&mut self, service: &str) -> Res<Vec<String>>;
    /// Asks `service` to stop; nothing when it is not running.
    fn stop(&mut self, service: &str) -> Res<()>;
    /// Asks `service` to start; nothing when it runs already.
    fn start(&mut self, service: &str) -> Res<()>;
    /// Waits [`POLL`].
    fn pause(&mut self);
    /// The time since the restart began, for the log.
    fn elapsed(&mut self) -> Duration;
}

const ENGINE: &str = "Audiosrv";

/// How many looks [`WAIT`] gives: the first one, then one per [`POLL`].
fn looks() -> u32 {
    let polls = WAIT.as_millis() / POLL.as_millis();
    u32::try_from(polls).unwrap_or(u32::MAX)
}

/// Waits until `service` is `wanted`, [`WAIT`] at most; the error says
/// the state it stayed in.
fn wait_for(control: &mut impl Control, service: &str, wanted: State) -> Res<()> {
    let mut last = control.state(service)?;
    for _ in 0..looks() {
        if last == wanted {
            return Ok(());
        }
        control.pause();
        last = control.state(service)?;
    }
    if last == wanted {
        Ok(())
    } else {
        Err(format!(
            "{service} still {last:?} after {} s",
            WAIT.as_secs()
        ))
    }
}

/// Stops `service` and waits for it; notes how it went.
fn stop_one(control: &mut impl Control, service: &str, notes: &mut Vec<String>) -> Res<()> {
    let stopped = control
        .stop(service)
        .and_then(|()| wait_for(control, service, State::Stopped))
        .map_err(|error| format!("{service} did not stop: {error}"));
    let at = control.elapsed().as_millis();
    match &stopped {
        Ok(()) => notes.push(format!("{service} stopped at {at} ms")),
        Err(error) => notes.push(format!("{error} ({at} ms)")),
    }
    stopped
}

/// Waits until `service` is no longer stopping or starting, [`WAIT`] at
/// most: true when it is stopped then.
fn settle(control: &mut impl Control, service: &str) -> Res<bool> {
    let mut last = control.state(service)?;
    for _ in 0..looks() {
        if last != State::Changing {
            break;
        }
        control.pause();
        last = control.state(service)?;
    }
    match last {
        State::Stopped => Ok(true),
        State::Running => Ok(false),
        State::Changing => Err(format!(
            "{service} still {last:?} after {} s",
            WAIT.as_secs()
        )),
    }
}

/// Starts `service` once it has settled, and waits for it; notes how it
/// went. True when it was stopped before.
fn start_one(control: &mut impl Control, service: &str, notes: &mut Vec<String>) -> Res<bool> {
    let started = settle(control, service).and_then(|stopped| {
        control.start(service)?;
        wait_for(control, service, State::Running)?;
        Ok(stopped)
    });
    let at = control.elapsed().as_millis();
    match &started {
        Ok(_) => notes.push(format!("{service} running at {at} ms")),
        Err(error) => notes.push(format!("{service} did not start at {at} ms: {error}")),
    }
    started
}

/// Stops the running `dependents` (in order), then Audiosrv.
fn stop_all(control: &mut impl Control, dependents: &[String], notes: &mut Vec<String>) -> Res<()> {
    for dependent in dependents {
        stop_one(control, dependent, notes)?;
    }
    stop_one(control, ENGINE, notes)
}

/// Stops Audiosrv with the dependents that run, starts it, then those
/// dependents. Audiosrv is started again whatever failed on the way, once
/// it no longer stops: it is never left stopped while it can run. Returns
/// what it did, for the log; an error says what failed, with those notes.
pub fn restart_engine(control: &mut impl Control) -> Res<Vec<String>> {
    let dependents = control
        .running_dependents(ENGINE)
        .map_err(|error| format!("{ENGINE}'s dependents unreadable: {error}"))?;
    let mut notes = vec![format!("dependents running: [{}]", dependents.join(", "))];
    let stopped = stop_all(control, &dependents, &mut notes);
    let engine = start_one(control, ENGINE, &mut notes);
    // In the order they started: the reverse of the stop order.
    for dependent in dependents.iter().rev() {
        let _noted = start_one(control, dependent, &mut notes);
    }
    let notes_text = notes.join("; ");
    match (engine, stopped) {
        (Err(error), _) => Err(format!(
            "{ENGINE} is not running after the restart: {error} ({notes_text})"
        )),
        // It stopped, in time or late, and runs again.
        (Ok(true), _) | (Ok(false), Ok(())) => Ok(notes),
        (Ok(false), Err(error)) => Err(format!("{ENGINE} did not restart: {error} ({notes_text})")),
    }
}

// ------------------------------------------------------------ this PC

/// The state the restart sees in a service's `dwCurrentState`.
fn state_from(current: SERVICE_STATUS_CURRENT_STATE) -> State {
    match current {
        SERVICE_STOPPED => State::Stopped,
        SERVICE_RUNNING => State::Running,
        _ => State::Changing,
    }
}

/// What the manager's answer to the size query of
/// `EnumDependentServicesW` means: true when there are dependents to read.
fn dependents_follow(service: &str, answer: windows::core::Result<()>) -> Res<bool> {
    match answer {
        Ok(()) => Ok(false),
        Err(error) if error.code() == ERROR_MORE_DATA.to_hresult() => Ok(true),
        Err(error) => Err(format!("dependents of {service}: {error}")),
    }
}

/// The manager's answer to a stop: a service stopped already, or
/// stopping, is no failure (the wait tells).
fn stop_answer(service: &str, answer: windows::core::Result<()>) -> Res<()> {
    match answer {
        Ok(()) => Ok(()),
        Err(error)
            if error.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult()
                || error.code() == ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult() =>
        {
            Ok(())
        }
        Err(error) => Err(format!("stop {service}: {error}")),
    }
}

/// The manager's answer to a start: a service running already is no
/// failure.
fn start_answer(service: &str, answer: windows::core::Result<()>) -> Res<()> {
    match answer {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => Ok(()),
        Err(error) => Err(format!("start {service}: {error}")),
    }
}

/// A service manager handle, closed on drop.
struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle this module opened, closed once.
        let _closed = unsafe { CloseServiceHandle(self.0) };
    }
}

/// The service manager of this PC.
pub struct Scm {
    manager: Handle,
    began: Instant,
}

impl Scm {
    pub fn open() -> Res<Scm> {
        // SAFETY: plain call; the handle is closed by `Handle`.
        let manager = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .map_err(|error| format!("service manager: {error}"))?;
        Ok(Scm {
            manager: Handle(manager),
            began: Instant::now(),
        })
    }

    fn service(&self, name: &str, access: u32) -> Res<Handle> {
        // SAFETY: a live manager handle; the handle is closed by `Handle`.
        unsafe { OpenServiceW(self.manager.0, &HSTRING::from(name), access) }
            .map(Handle)
            .map_err(|error| format!("open {name}: {error}"))
    }
}

impl Control for Scm {
    fn state(&mut self, service: &str) -> Res<State> {
        let handle = self.service(service, SERVICE_QUERY_STATUS)?;
        let mut status = SERVICE_STATUS::default();
        // SAFETY: a live service handle and a status to fill.
        unsafe { QueryServiceStatus(handle.0, &mut status) }
            .map_err(|error| format!("query {service}: {error}"))?;
        Ok(state_from(status.dwCurrentState))
    }

    fn running_dependents(&mut self, service: &str) -> Res<Vec<String>> {
        let handle = self.service(service, SERVICE_ENUMERATE_DEPENDENTS)?;
        let (mut needed, mut count) = (0u32, 0u32);
        // SAFETY: a size query, no buffer.
        let sized = unsafe {
            EnumDependentServicesW(handle.0, SERVICE_ACTIVE, None, 0, &mut needed, &mut count)
        };
        if !dependents_follow(service, sized)? {
            return Ok(Vec::new());
        }
        // Entries then their names, in a buffer aligned for the entries.
        let entry = std::mem::size_of::<ENUM_SERVICE_STATUSW>();
        let mut buffer =
            vec![ENUM_SERVICE_STATUSW::default(); (needed as usize).div_ceil(entry).max(1)];
        let size = u32::try_from(buffer.len().saturating_mul(entry)).unwrap_or(u32::MAX);
        // SAFETY: `buffer` holds `size` bytes, aligned for the entries.
        unsafe {
            EnumDependentServicesW(
                handle.0,
                SERVICE_ACTIVE,
                Some(buffer.as_mut_ptr()),
                size,
                &mut needed,
                &mut count,
            )
        }
        .map_err(|error| format!("dependents of {service}: {error}"))?;
        let mut names = Vec::new();
        for item in buffer.iter().take(count as usize) {
            // SAFETY: the name points into `buffer`, written by the call.
            if let Ok(name) = unsafe { item.lpServiceName.to_string() } {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn stop(&mut self, service: &str) -> Res<()> {
        let handle = self.service(service, SERVICE_STOP)?;
        let mut status = SERVICE_STATUS::default();
        // SAFETY: a live service handle and a status to fill.
        let answer = unsafe { ControlService(handle.0, SERVICE_CONTROL_STOP, &mut status) };
        stop_answer(service, answer)
    }

    fn start(&mut self, service: &str) -> Res<()> {
        let handle = self.service(service, SERVICE_START)?;
        // SAFETY: a live service handle, no arguments.
        let answer = unsafe { StartServiceW(handle.0, None) };
        start_answer(service, answer)
    }

    fn pause(&mut self) {
        std::thread::sleep(POLL);
    }

    fn elapsed(&mut self) -> Duration {
        self.began.elapsed()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// The real service manager, read only: nothing is started or
    /// stopped, and nothing is assumed of the PC's audio (P2-c of the
    /// review of 2026-12-11: a CI runner may well run no audio service).
    #[test]
    fn the_service_manager_of_this_pc_is_read() {
        let mut scm = Scm::open().unwrap();
        scm.state("RpcSs").unwrap();
        let missing = scm.state("LiveChat.NoSuchService").unwrap_err();
        assert!(missing.contains("LiveChat.NoSuchService"), "{missing}");
        let dependents = scm.running_dependents("AudioEndpointBuilder").unwrap();
        assert!(
            !dependents
                .iter()
                .any(|name| name.eq_ignore_ascii_case("AudioEndpointBuilder")),
            "{dependents:?}"
        );
        // The DNS client depends on the network store interface and runs on
        // every Windows: the dependents of a service with some are read, by
        // name (both can be enumerated without elevation, unlike RpcSs).
        let nsi = scm.running_dependents("nsi").unwrap();
        assert!(
            nsi.iter().any(|name| name.eq_ignore_ascii_case("Dnscache")),
            "{nsi:?}"
        );
        assert!(scm.running_dependents("LiveChat.NoSuchService").is_err());
        let before = scm.elapsed();
        scm.pause();
        assert!(scm.elapsed() >= before + POLL);
    }

    fn answer(code: windows::Win32::Foundation::WIN32_ERROR) -> windows::core::Result<()> {
        Err(windows::core::Error::from_hresult(code.to_hresult()))
    }

    /// P3.9 of the review of 2026-12-11: the states and the answers of
    /// the service manager, as the restart reads them.
    #[test]
    fn the_states_of_the_manager_read_as_the_restart_needs_them() {
        use windows::Win32::System::Services::{
            SERVICE_CONTINUE_PENDING, SERVICE_PAUSED, SERVICE_PAUSE_PENDING, SERVICE_START_PENDING,
            SERVICE_STOP_PENDING,
        };
        assert_eq!(state_from(SERVICE_STOPPED), State::Stopped);
        assert_eq!(state_from(SERVICE_RUNNING), State::Running);
        for changing in [
            SERVICE_START_PENDING,
            SERVICE_STOP_PENDING,
            SERVICE_PAUSED,
            SERVICE_PAUSE_PENDING,
            SERVICE_CONTINUE_PENDING,
        ] {
            assert_eq!(state_from(changing), State::Changing, "{changing:?}");
        }
    }

    #[test]
    fn a_stop_of_a_service_stopped_or_stopping_is_no_failure() {
        use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
        assert_eq!(stop_answer("A", Ok(())), Ok(()));
        assert_eq!(stop_answer("A", answer(ERROR_SERVICE_NOT_ACTIVE)), Ok(()));
        assert_eq!(
            stop_answer("A", answer(ERROR_SERVICE_CANNOT_ACCEPT_CTRL)),
            Ok(())
        );
        for refused in [ERROR_ACCESS_DENIED, ERROR_SERVICE_ALREADY_RUNNING] {
            let error = stop_answer("Audiosrv", answer(refused)).unwrap_err();
            assert!(error.starts_with("stop Audiosrv: "), "{error}");
        }
    }

    #[test]
    fn a_start_of_a_service_running_is_no_failure() {
        use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
        assert_eq!(start_answer("A", Ok(())), Ok(()));
        assert_eq!(
            start_answer("A", answer(ERROR_SERVICE_ALREADY_RUNNING)),
            Ok(())
        );
        for refused in [ERROR_ACCESS_DENIED, ERROR_SERVICE_NOT_ACTIVE] {
            let error = start_answer("Audiosrv", answer(refused)).unwrap_err();
            assert!(error.starts_with("start Audiosrv: "), "{error}");
        }
    }

    #[test]
    fn dependents_are_read_only_when_the_size_query_says_there_are() {
        use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
        assert_eq!(dependents_follow("A", Ok(())), Ok(false), "none");
        assert_eq!(dependents_follow("A", answer(ERROR_MORE_DATA)), Ok(true));
        let error = dependents_follow("Audiosrv", answer(ERROR_ACCESS_DENIED)).unwrap_err();
        assert!(error.starts_with("dependents of Audiosrv: "), "{error}");
    }

    /// One service of the scripted manager.
    #[derive(Debug, Clone, Default)]
    struct Service {
        running: bool,
        /// Looks left before a requested stop or start is done.
        changing: Option<u32>,
        /// Services it needs: it cannot start while one is stopped, and
        /// they cannot stop while it runs.
        needs: Vec<String>,
    }

    /// A service manager in memory, its time counted in pauses.
    #[derive(Default)]
    struct Manager {
        services: BTreeMap<String, Service>,
        /// Looks a stop takes (2 when not given); a start takes 2.
        delay: BTreeMap<String, u32>,
        /// Refuse to stop: they stay changing.
        stubborn: BTreeSet<String>,
        /// Refuse to start.
        broken: BTreeSet<String>,
        pauses: u32,
        log: Vec<String>,
    }

    impl Manager {
        fn new(running: &[&str], needs: &[(&str, &[&str])]) -> Manager {
            let mut services = BTreeMap::new();
            for (name, needed) in needs {
                services.insert(
                    (*name).to_owned(),
                    Service {
                        needs: needed.iter().map(|n| (*n).to_owned()).collect(),
                        ..Service::default()
                    },
                );
            }
            for name in running {
                services.entry((*name).to_owned()).or_default().running = true;
            }
            Manager {
                services,
                ..Manager::default()
            }
        }

        fn service(&mut self, name: &str) -> Res<&mut Service> {
            self.services
                .get_mut(name)
                .ok_or_else(|| format!("no service {name}"))
        }

        fn running(&self) -> BTreeSet<String> {
            self.services
                .iter()
                .filter(|(_, s)| s.running && s.changing.is_none())
                .map(|(name, _)| name.clone())
                .collect()
        }

        fn direct_dependents(&self, name: &str) -> Vec<String> {
            self.services
                .iter()
                .filter(|(_, s)| s.needs.iter().any(|n| n == name))
                .map(|(dependent, _)| dependent.clone())
                .collect()
        }
    }

    impl Control for Manager {
        fn state(&mut self, service: &str) -> Res<State> {
            let service = self.service(service)?;
            Ok(match (service.changing, service.running) {
                (Some(_), _) => State::Changing,
                (None, true) => State::Running,
                (None, false) => State::Stopped,
            })
        }

        fn running_dependents(&mut self, service: &str) -> Res<Vec<String>> {
            self.service(service)?;
            // Deepest first, as the manager lists them.
            let mut out: Vec<String> = Vec::new();
            let mut todo = self.direct_dependents(service);
            while let Some(next) = todo.pop() {
                if !out.contains(&next) {
                    todo.extend(self.direct_dependents(&next));
                    out.insert(0, next);
                }
            }
            Ok(out
                .into_iter()
                .filter(|name| self.services[name].running)
                .collect())
        }

        fn stop(&mut self, name: &str) -> Res<()> {
            self.log.push(format!("stop {name}"));
            let still_needed = self
                .direct_dependents(name)
                .into_iter()
                .any(|dependent| self.services[&dependent].running);
            if still_needed {
                return Err(format!("{name} has dependents running"));
            }
            let delay = self.delay.get(name).copied().unwrap_or(2);
            let stubborn = self.stubborn.contains(name);
            let service = self.service(name)?;
            if service.running && service.changing.is_none() {
                service.changing = Some(if stubborn { u32::MAX } else { delay });
            }
            Ok(())
        }

        fn start(&mut self, name: &str) -> Res<()> {
            self.log.push(format!("start {name}"));
            if self.broken.contains(name) {
                return Err(format!("{name} is broken"));
            }
            let needs = self.service(name)?.needs.clone();
            if needs.iter().any(|n| !self.running().contains(n)) {
                return Err(format!("{name} needs a stopped service"));
            }
            let service = self.service(name)?;
            match (service.running, service.changing) {
                (true, None) => {}
                (false, None) => service.changing = Some(2),
                (_, Some(_)) => return Err(format!("{name} is changing")),
            }
            Ok(())
        }

        fn pause(&mut self) {
            self.pauses += 1;
            for service in self.services.values_mut() {
                match service.changing {
                    Some(0) | Some(1) => {
                        service.changing = None;
                        service.running = !service.running;
                    }
                    Some(u32::MAX) | None => {}
                    Some(left) => service.changing = Some(left - 1),
                }
            }
        }

        fn elapsed(&mut self) -> Duration {
            POLL * self.pauses
        }
    }

    /// The audio services of the P0 PC: AarSvc was stopped before, midisrv
    /// depends on the endpoint builder only.
    fn audio() -> Manager {
        Manager::new(
            &[
                "AudioEndpointBuilder",
                "Audiosrv",
                "midisrv",
                "LightingService",
            ],
            &[
                ("AudioEndpointBuilder", &[]),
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
        assert_eq!(
            manager.log,
            [
                "stop LightingService",
                "stop Audiosrv",
                "start Audiosrv",
                "start LightingService"
            ],
            "AarSvc was stopped: it stays stopped"
        );
        assert_eq!(manager.running(), audio().running(), "midisrv untouched");
        assert_eq!(
            notes,
            [
                "dependents running: [LightingService]",
                "LightingService stopped at 50 ms",
                "Audiosrv stopped at 100 ms",
                "Audiosrv running at 150 ms",
                "LightingService running at 200 ms",
            ]
        );
    }

    /// The point of driving the manager: Audiosrv starts as soon as it is
    /// stopped, not seconds later.
    #[test]
    fn audiosrv_starts_again_on_the_first_look_that_finds_it_stopped() {
        let mut manager = audio();
        manager.delay.insert("Audiosrv".to_owned(), 7);
        let notes = restart_engine(&mut manager).unwrap();
        assert!(
            notes.contains(&"Audiosrv stopped at 225 ms".to_owned()),
            "{notes:?}"
        );
        assert!(
            notes.contains(&"Audiosrv running at 275 ms".to_owned()),
            "{notes:?}"
        );
    }

    #[test]
    fn dependents_stop_deepest_first_and_start_again_in_the_reverse_order() {
        let mut manager = audio();
        manager.services.insert(
            "Lights.Plugin".to_owned(),
            Service {
                running: true,
                changing: None,
                needs: vec!["LightingService".to_owned()],
            },
        );
        restart_engine(&mut manager).unwrap();
        assert_eq!(
            manager.log,
            [
                "stop Lights.Plugin",
                "stop LightingService",
                "stop Audiosrv",
                "start Audiosrv",
                "start LightingService",
                "start Lights.Plugin"
            ]
        );
        assert!(manager.running().contains("Lights.Plugin"));
    }

    /// A service given exactly the whole wait stops in time; one more
    /// look is too late, and the log says so.
    #[test]
    fn a_service_has_the_whole_wait_and_not_a_look_more() {
        let polls = looks();
        assert_eq!(polls, 800, "20 s looked at every 25 ms");
        let mut manager = audio();
        manager.delay.insert("Audiosrv".to_owned(), polls);
        let notes = restart_engine(&mut manager).unwrap();
        assert!(
            notes.contains(&"Audiosrv stopped at 20050 ms".to_owned()),
            "{notes:?}"
        );
        let mut late = audio();
        late.delay.insert("Audiosrv".to_owned(), polls + 1);
        let notes = restart_engine(&mut late).unwrap();
        assert!(
            notes.contains(
                &"Audiosrv did not stop: Audiosrv still Changing after 20 s (20050 ms)".to_owned()
            ),
            "{notes:?}"
        );
    }

    /// A stopped engine is never left behind: one that stops late is
    /// started as soon as it has stopped, its dependents after it.
    #[test]
    fn an_engine_that_stops_late_is_started_again_once_stopped() {
        let mut manager = audio();
        manager.delay.insert("Audiosrv".to_owned(), looks() + 5);
        restart_engine(&mut manager).unwrap();
        assert_eq!(manager.running(), audio().running());
        assert_eq!(
            manager.log,
            [
                "stop LightingService",
                "stop Audiosrv",
                "start Audiosrv",
                "start LightingService"
            ]
        );
    }

    /// One that never stops is reported, and its dependents are started
    /// again.
    #[test]
    fn an_engine_that_never_stops_fails_the_restart() {
        let mut manager = audio();
        manager.stubborn.insert("Audiosrv".to_owned());
        let error = restart_engine(&mut manager).unwrap_err();
        assert!(
            error.starts_with(
                "Audiosrv is not running after the restart: Audiosrv still Changing after 20 s"
            ),
            "{error}"
        );
        assert!(error.contains("Audiosrv did not stop"), "{error}");
        assert!(error.contains("LightingService did not start"), "{error}");
    }

    /// A dependent that refuses to stop keeps Audiosrv up: nothing would
    /// restart. The restart fails, the dependents stopped on the way start
    /// again, Audiosrv was never asked to stop.
    #[test]
    fn a_dependent_that_does_not_stop_fails_the_restart_and_the_others_come_back() {
        let mut manager = audio();
        manager
            .services
            .get_mut("AarSvc")
            .map(|s| s.running = true)
            .unwrap();
        manager.stubborn.insert("LightingService".to_owned());
        let error = restart_engine(&mut manager).unwrap_err();
        assert!(
            error.starts_with("Audiosrv did not restart: LightingService did not stop"),
            "{error}"
        );
        assert!(
            !manager.log.contains(&"stop Audiosrv".to_owned()),
            "{:?}",
            manager.log
        );
        assert!(manager.running().contains("Audiosrv"));
        assert!(
            manager.running().contains("AarSvc"),
            "AarSvc is started again"
        );
    }

    #[test]
    fn an_engine_that_does_not_come_back_fails_the_restart_with_every_step() {
        let mut manager = audio();
        manager.broken.insert("Audiosrv".to_owned());
        let error = restart_engine(&mut manager).unwrap_err();
        assert!(
            error.starts_with("Audiosrv is not running after the restart: Audiosrv is broken"),
            "{error}"
        );
        assert!(error.contains("Audiosrv stopped at"), "{error}");
        assert!(error.contains("LightingService did not start"), "{error}");
    }

    /// Audio works without a dependent: the restart succeeds, the log
    /// says which one stayed stopped.
    #[test]
    fn a_dependent_that_does_not_come_back_is_noted_without_failing() {
        let mut manager = audio();
        manager.broken.insert("LightingService".to_owned());
        let notes = restart_engine(&mut manager).unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.starts_with("LightingService did not start at")),
            "{notes:?}"
        );
        assert!(manager.running().contains("Audiosrv"));
    }

    #[test]
    fn an_unreadable_service_list_restarts_nothing() {
        let mut manager = Manager::default();
        let error = restart_engine(&mut manager).unwrap_err();
        assert!(
            error.starts_with("Audiosrv's dependents unreadable"),
            "{error}"
        );
        assert!(manager.log.is_empty());
    }
}
