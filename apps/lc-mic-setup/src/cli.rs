//! The helper's command line and exit codes: the contract with the overlay,
//! which builds the arguments with [`Command::to_args`] and reads the result
//! with [`Exit::from_code`] (an elevated run shows the overlay neither its
//! output nor its errors, only the exit code and the log; `status` runs
//! without elevation and its output is read with `status::Status::parse`).

use lc_mic_ring::is_valid_sid;

/// Flow prefix of a capture endpoint ID (`{0.0.0.…}` is a render endpoint).
const CAPTURE_PREFIX: &str = "{0.0.1.00000000}.";

/// A capture endpoint, as `IMMDevice::GetId` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointId {
    /// The whole ID, as given.
    pub id: String,
    /// The `{guid}` part, lower case: the endpoint's registry key name.
    pub guid: String,
}

/// Parses `{0.0.1.00000000}.{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`.
pub fn parse_endpoint(id: &str) -> Option<EndpointId> {
    let prefix = id.get(..CAPTURE_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(CAPTURE_PREFIX) {
        return None;
    }
    let guid = id.get(CAPTURE_PREFIX.len()..)?;
    let inner = guid.strip_prefix('{')?.strip_suffix('}')?;
    let groups: Vec<&str> = inner.split('-').collect();
    let lengths = [8, 4, 4, 4, 12];
    let well_formed = groups.len() == lengths.len()
        && groups
            .iter()
            .zip(lengths)
            .all(|(group, len)| group.len() == len && group.bytes().all(|b| b.is_ascii_hexdigit()));
    well_formed.then(|| EndpointId {
        id: id.to_owned(),
        guid: guid.to_ascii_lowercase(),
    })
}

/// What the helper is asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Copy and register the DLL, set the APO for `sid` on exactly
    /// `endpoints` (one or more): every other microphone that carries it
    /// is put back. One run, one audio restart, for the whole set.
    Install {
        endpoints: Vec<EndpointId>,
        sid: String,
    },
    /// Put every microphone that carries the APO back, unregister and
    /// delete the DLL.
    Uninstall,
    /// Install again, for the recorded user, on the microphones that carry
    /// the APO or that Windows took it from.
    Repair,
    /// Print the installation state (no administrator rights needed).
    Status,
    /// Kill switch on: the APO passes the microphone through.
    Disable,
    /// Kill switch off.
    Enable,
}

impl Command {
    /// Arguments that `parse_args` reads back as this command.
    pub fn to_args(&self) -> Vec<String> {
        match self {
            Command::Install { endpoints, sid } => {
                let mut args = vec!["install".to_owned()];
                for endpoint in endpoints {
                    args.push("--endpoint".to_owned());
                    args.push(endpoint.id.clone());
                }
                args.push("--sid".to_owned());
                args.push(sid.clone());
                args
            }
            Command::Uninstall => vec!["uninstall".into()],
            Command::Repair => vec!["repair".into()],
            Command::Status => vec!["status".into()],
            Command::Disable => vec!["disable".into()],
            Command::Enable => vec!["enable".into()],
        }
    }

    /// True when the command needs administrator rights.
    pub fn needs_admin(&self) -> bool {
        !matches!(self, Command::Status)
    }
}

/// The usage text.
pub const USAGE: &str =
    "usage: lc-mic-setup install --endpoint <capture endpoint id> [--endpoint <id>...] --sid <user SID>
       lc-mic-setup uninstall | repair | status | disable | enable";

/// Most microphones one `install` takes: the shared section has a reader
/// slot for two processing modes of each (an application in communications
/// mode beside another in default mode), so every one of them can carry the
/// soundboard at once.
pub const MAX_ENDPOINTS: usize = lc_mic_ring::MAX_READERS / 2;

/// Parses the arguments after the program name.
pub fn parse_args(args: &[String]) -> Result<Command, String> {
    let (verb, rest) = args.split_first().ok_or("no command")?;
    let simple = |command: Command| {
        if rest.is_empty() {
            Ok(command)
        } else {
            Err(format!("{verb} takes no argument"))
        }
    };
    match verb.as_str() {
        "install" => {
            let mut endpoints: Vec<EndpointId> = Vec::new();
            let mut sid = None;
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
                match flag.as_str() {
                    "--endpoint" => {
                        let endpoint = parse_endpoint(value)
                            .ok_or_else(|| format!("not a capture endpoint id: {value}"))?;
                        if endpoints.iter().any(|e| e.guid == endpoint.guid) {
                            return Err(format!("{value} given twice"));
                        }
                        if endpoints.len() == MAX_ENDPOINTS {
                            return Err(format!("at most {MAX_ENDPOINTS} microphones"));
                        }
                        endpoints.push(endpoint);
                    }
                    "--sid" => {
                        if sid.replace(value.clone()).is_some() {
                            return Err("--sid given twice".to_owned());
                        }
                    }
                    other => return Err(format!("unknown option {other}")),
                }
            }
            if endpoints.is_empty() {
                return Err("--endpoint is required".to_owned());
            }
            let sid = sid.ok_or("--sid is required")?;
            if !is_valid_sid(&sid) {
                return Err(format!("not a SID: {sid}"));
            }
            Ok(Command::Install { endpoints, sid })
        }
        "uninstall" => simple(Command::Uninstall),
        "repair" => simple(Command::Repair),
        "status" => simple(Command::Status),
        "disable" => simple(Command::Disable),
        "enable" => simple(Command::Enable),
        other => Err(format!("unknown command {other}")),
    }
}

/// Exit codes of the helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Ok,
    /// Bad command line.
    Usage,
    /// Not run as administrator.
    NotElevated,
    /// Nothing installed (repair, uninstall, disable, enable), or nothing of
    /// ours on the PC (status).
    NotInstalled,
    /// The endpoint is not a capture endpoint of this PC.
    BadEndpoint,
    /// `lc_mic_apo.dll` is not next to the helper.
    MissingDll,
    /// A registry read or write failed.
    Registry,
    /// A file could not be copied, deleted or protected.
    Files,
    /// The audio services could not be restarted.
    Services,
    /// The microphones were equipped, and no reader of the APO showed on
    /// any of them nor anywhere else in the restarted engine: nothing
    /// proves the APO loads (its DLL, its section), no witness included.
    /// They stay equipped, silent (`status`: `silent`, then
    /// `silent_again`); nothing is refused for it.
    NotLoaded,
}

const EXITS: [(Exit, i32); 10] = [
    (Exit::Ok, 0),
    (Exit::Usage, 2),
    (Exit::NotElevated, 3),
    (Exit::NotInstalled, 4),
    (Exit::BadEndpoint, 5),
    (Exit::MissingDll, 6),
    (Exit::Registry, 7),
    (Exit::Files, 8),
    (Exit::Services, 9),
    (Exit::NotLoaded, 10),
];

impl Exit {
    pub fn code(self) -> i32 {
        EXITS
            .iter()
            .find(|(exit, _)| *exit == self)
            .map_or(1, |(_, code)| *code)
    }

    /// `None` for a code the helper never returns (a crash, for instance).
    pub fn from_code(code: i32) -> Option<Exit> {
        EXITS
            .iter()
            .find(|(_, c)| *c == code)
            .map(|(exit, _)| *exit)
    }
}
