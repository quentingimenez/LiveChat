//! The output of `lc-mic-setup status`: printed by the helper, read back by
//! the overlay (which runs it without elevation), and reduced to its exit
//! code by the uninstaller (`Exit::Ok` when something of ours is on the PC,
//! `Exit::NotInstalled` otherwise, so a PC without the APO sees no UAC
//! prompt when the overlay is removed).
//!
//! One `key=value` per line. Unknown keys are ignored; a known key with a
//! malformed value, or a missing required key, rejects the whole text.

/// What `status` reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    /// `APO_VERSION` the helper installs.
    pub bundled_version: u32,
    /// The APO's COM class is registered.
    pub registered: bool,
    /// Our installation record, if any.
    pub installed: Option<Installed>,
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

/// The installation record (`HKLM\SOFTWARE\LiveChat\MicApo`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Installed {
    /// `ApoVersion` of the installed DLL (`None` when unreadable).
    pub version: Option<u32>,
    /// The capture endpoint ID the APO is set on.
    pub endpoint: Option<String>,
    /// Path of the installed DLL.
    pub dll: Option<String>,
    /// Kill switch on: the APO passes the microphone through.
    pub disabled: bool,
    /// The endpoint backup parses, so uninstall can restore the endpoint.
    pub backup: bool,
}

impl Status {
    /// True when something of ours is on this PC.
    pub fn present(&self) -> bool {
        self.registered || self.installed.is_some() || self.last_failure.is_some()
    }

    /// True when an installation needs `repair`: the class is not
    /// registered, or the installed DLL is older than the bundled one (or of
    /// an unknown version).
    pub fn needs_repair(&self) -> bool {
        self.installed.as_ref().is_some_and(|installed| {
            !self.registered || installed.version.is_none_or(|v| v < self.bundled_version)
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
            for (key, value) in [("endpoint", &installed.endpoint), ("dll", &installed.dll)] {
                // A value can never carry a line break into the next key.
                if let Some(value) = value.as_deref().filter(|v| !v.contains(['\r', '\n'])) {
                    lines.push(format!("{key}={value}"));
                }
            }
            lines.push(format!("disabled={}", installed.disabled));
            lines.push(format!("backup={}", installed.backup));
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
        let mut last_failure = None;
        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let (key, value) = line.split_once('=')?;
            match key {
                "bundled_version" => bundled_version = Some(value.parse().ok()?),
                "registered" => registered = Some(boolean(value)?),
                "installed" => installed = Some(boolean(value)?),
                "version" => record.version = Some(value.parse().ok()?),
                "endpoint" => record.endpoint = Some(value.to_owned()),
                "dll" => record.dll = Some(value.to_owned()),
                "disabled" => record.disabled = boolean(value)?,
                "backup" => record.backup = boolean(value)?,
                "last_failure" => last_failure = Some(LastFailure::from_value(value)?),
                _ => {}
            }
        }
        Some(Status {
            bundled_version: bundled_version?,
            registered: registered?,
            installed: installed?.then_some(record),
            last_failure,
        })
    }
}

fn boolean(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
