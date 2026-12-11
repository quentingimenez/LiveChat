//! The output of `lc-mic-setup status`: printed by the helper, read back by
//! the overlay (which runs it without elevation), and reduced to its exit
//! code by the uninstaller (`Exit::Ok` when something of ours is on the PC,
//! `Exit::NotInstalled` otherwise, so a PC without the APO sees no UAC
//! prompt when the overlay is removed).
//!
//! One `key=value` per line (`endpoint`, `unchecked`, `lost`, `refused`,
//! `refused_retry`, `silent` and `silent_again` once per microphone).
//! Unknown keys are ignored; a known key with a malformed value, or a
//! missing required key, rejects the whole text.

/// What `status` reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    /// `APO_VERSION` the helper installs.
    pub bundled_version: u32,
    /// The APO's COM class is registered.
    pub registered: bool,
    /// Our installation record, if any.
    pub installed: Option<Installed>,
    /// The capture endpoints (`{0.0.1.00000000}.{guid}`) whose effect list
    /// names the APO, read from the endpoints themselves: what really runs,
    /// with or without a record.
    pub endpoints: Vec<String>,
    /// Those of [`Status::endpoints`] the APO was never seen running on
    /// since they were equipped (unplugged during the check, equipped by an
    /// older helper…): checked again at the next installation or repair.
    pub unchecked: Vec<String>,
    /// Capture endpoints the APO was installed on (a backup is kept) that
    /// no longer carry it: Windows rewrote their effects (driver update).
    pub lost: Vec<String>,
    /// Capture endpoints Windows ran no effect on when the APO was
    /// installed on them: put back as they were, and refused while their
    /// driver stays the same.
    pub refused: Vec<String>,
    /// Capture endpoints Windows ran no effect on at their last try, refused
    /// while Windows gave no driver to tie the refusal to: it cannot last,
    /// and they are tried again when ticked.
    pub refused_retry: Vec<String>,
    /// Those of [`Status::endpoints`] opened at the check with no reader of
    /// the APO anywhere, once under their driver now: nothing proves
    /// Windows refuses them, nothing proves the APO runs. A repair tries
    /// them once more. Not in [`Status::unchecked`].
    pub silent: Vec<String>,
    /// The same, found so more than once under their driver now: a repair
    /// would only meet the same silence. Not in [`Status::unchecked`].
    pub silent_again: Vec<String>,
    /// Why the last elevated command failed, until one succeeds: the
    /// overlay cannot read the output of a helper it runs elevated.
    pub last_failure: Option<LastFailure>,
}

/// Seconds since the Unix epoch: the clock of [`LastFailure::at`], for the
/// helper that records a failure and the overlay that started the run.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// An elevated command's failure, as the helper recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastFailure {
    /// When, in seconds since the Unix epoch.
    pub at: u64,
    /// What failed, on one line.
    pub message: String,
}

impl LastFailure {
    /// The failure with `message` on one line (line breaks become spaces).
    pub fn new(at: u64, message: &str) -> LastFailure {
        LastFailure {
            at,
            message: message.replace(['\r', '\n'], " "),
        }
    }

    /// `<at> <message>`: the registry value and the `status` line.
    pub fn to_value(&self) -> String {
        format!("{} {}", self.at, self.message)
    }

    /// Reads [`LastFailure::to_value`] back; `<at>` alone is an empty
    /// message (the `status` line is trimmed).
    pub fn from_value(value: &str) -> Option<LastFailure> {
        let (at, message) = value.split_once(' ').unwrap_or((value, ""));
        Some(LastFailure::new(at.parse().ok()?, message))
    }
}

/// What an elevated command is doing, for the board that waits for it:
/// the helper leaves it in the registry, the overlay reads it meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Writing the microphones' effects and restarting the audio engine.
    Applying,
    /// Opening the microphones just equipped to see the APO run on them.
    Checking,
}

impl Phase {
    const ALL: [Phase; 2] = [Phase::Applying, Phase::Checking];

    /// The word of the registry value and of the board's event.
    pub fn name(self) -> &'static str {
        match self {
            Phase::Applying => "applying",
            Phase::Checking => "checking",
        }
    }
}

/// Key (under HKLM) of the running command's progress, its own so that
/// clearing it leaves nothing behind on a PC without the APO.
pub const PROGRESS_KEY: &str = r"SOFTWARE\LiveChat\MicApoProgress";
/// `REG_SZ` of [`PROGRESS_KEY`]: [`Progress::to_value`].
pub const VALUE_PROGRESS: &str = "Progress";

/// An elevated command's progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// When the command started, in seconds since the Unix epoch: a value
    /// older than the run the overlay started belongs to another run.
    pub at: u64,
    pub phase: Phase,
}

impl Progress {
    /// `<at> <phase>`: the registry value.
    pub fn to_value(self) -> String {
        format!("{} {}", self.at, self.phase.name())
    }

    /// Reads [`Progress::to_value`] back (`None` for anything else).
    pub fn from_value(value: &str) -> Option<Progress> {
        let (at, name) = value.split_once(' ')?;
        let phase = Phase::ALL.into_iter().find(|phase| phase.name() == name)?;
        Some(Progress {
            at: at.parse().ok()?,
            phase,
        })
    }
}

/// The installation record (`HKLM\SOFTWARE\LiveChat\MicApo`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Installed {
    /// `ApoVersion` of the installed DLL (`None` when unreadable).
    pub version: Option<u32>,
    /// Path of the installed DLL.
    pub dll: Option<String>,
    /// Kill switch on: the APO passes the microphone through.
    pub disabled: bool,
}

impl Status {
    /// True when something of ours is on this PC.
    pub fn present(&self) -> bool {
        self.registered
            || self.installed.is_some()
            || !self.endpoints.is_empty()
            || !self.lost.is_empty()
            || self.last_failure.is_some()
    }

    /// True when an installation needs `repair`: the class is not
    /// registered, the installed DLL is older than the bundled one (or of
    /// an unknown version), or Windows took the APO off a microphone.
    pub fn needs_repair(&self) -> bool {
        self.installed.as_ref().is_some_and(|installed| {
            !self.registered
                || installed.version.is_none_or(|v| v < self.bundled_version)
                || !self.lost.is_empty()
        })
    }

    /// The text the helper prints.
    pub fn to_text(&self) -> String {
        let mut lines = vec![
            format!("bundled_version={}", self.bundled_version),
            format!("registered={}", self.registered),
            format!("installed={}", self.installed.is_some()),
        ];
        if let Some(installed) = &self.installed {
            if let Some(version) = installed.version {
                lines.push(format!("version={version}"));
            }
            // A value can never carry a line break into the next key.
            if let Some(dll) = installed.dll.as_deref().filter(|v| one_line(v)) {
                lines.push(format!("dll={dll}"));
            }
            lines.push(format!("disabled={}", installed.disabled));
        }
        for (key, ids) in [
            ("endpoint", &self.endpoints),
            ("unchecked", &self.unchecked),
            ("lost", &self.lost),
            ("refused", &self.refused),
            ("refused_retry", &self.refused_retry),
            ("silent", &self.silent),
            ("silent_again", &self.silent_again),
        ] {
            for id in ids.iter().filter(|id| one_line(id)) {
                lines.push(format!("{key}={id}"));
            }
        }
        if let Some(failure) = &self.last_failure {
            // `LastFailure::new` keeps it on one line; one built by hand
            // with a break is dropped rather than split.
            let value = failure.to_value();
            if !value.contains(['\r', '\n']) {
                lines.push(format!("last_failure={value}"));
            }
        }
        let mut text = lines.join("\n");
        text.push('\n');
        text
    }

    /// Reads `to_text`'s output back (`None` if it is not one).
    pub fn parse(text: &str) -> Option<Status> {
        let mut bundled_version = None;
        let mut registered = None;
        let mut installed = None;
        let mut record = Installed::default();
        let mut endpoints = Vec::new();
        let mut unchecked = Vec::new();
        let mut lost = Vec::new();
        let mut refused = Vec::new();
        let mut refused_retry = Vec::new();
        let mut silent = Vec::new();
        let mut silent_again = Vec::new();
        let mut last_failure = None;
        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let (key, value) = line.split_once('=')?;
            match key {
                "bundled_version" => bundled_version = Some(value.parse().ok()?),
                "registered" => registered = Some(boolean(value)?),
                "installed" => installed = Some(boolean(value)?),
                "version" => record.version = Some(value.parse().ok()?),
                "dll" => record.dll = Some(value.to_owned()),
                "disabled" => record.disabled = boolean(value)?,
                "endpoint" => endpoints.push(value.to_owned()),
                "unchecked" => unchecked.push(value.to_owned()),
                "lost" => lost.push(value.to_owned()),
                "refused" => refused.push(value.to_owned()),
                "refused_retry" => refused_retry.push(value.to_owned()),
                "silent" => silent.push(value.to_owned()),
                "silent_again" => silent_again.push(value.to_owned()),
                "last_failure" => last_failure = Some(LastFailure::from_value(value)?),
                _ => {}
            }
        }
        Some(Status {
            bundled_version: bundled_version?,
            registered: registered?,
            installed: installed?.then_some(record),
            endpoints,
            unchecked,
            lost,
            refused,
            refused_retry,
            silent,
            silent_again,
            last_failure,
        })
    }
}

fn one_line(value: &str) -> bool {
    !value.contains(['\r', '\n'])
}

fn boolean(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
