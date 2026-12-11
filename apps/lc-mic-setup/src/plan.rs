//! The registry change on the microphone endpoint, as pure data (`FxPlan`).
//!
//! The APO goes in the endpoint's **composite mode effect** list
//! (`PKEY_CompositeFX_ModeEffectClsid`): our CLSID is appended after the
//! effects already there, so a manufacturer's effect keeps running (and
//! runs first: its noise suppression never eats the soundboard). When only
//! the legacy single-CLSID value exists, the list starts with it. The
//! default processing mode is added to the supported MFX modes, and
//! "Disable audio enhancements" is switched off when it was on.
//!
//! The values before the installation are kept in a [`Backup`]. Removal
//! puts back every value still as we wrote it, takes only our entries out
//! of a list someone else changed since, and leaves anything else alone.
//! Installing again (a repair) keeps those values, except the ones someone
//! else rewrote in between (a driver update): theirs become the originals.

use std::fmt::Write as _;

/// `REG_SZ`.
pub const REG_SZ: u32 = 1;
/// `REG_DWORD`.
pub const REG_DWORD: u32 = 4;
/// `REG_MULTI_SZ`.
pub const REG_MULTI_SZ: u32 = 7;

/// `PKEY_FX_ModeEffectClsid` (legacy MFX, `REG_SZ`), read only.
pub const MFX: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},6";
/// `PKEY_CompositeFX_ModeEffectClsid` (`REG_MULTI_SZ` of CLSIDs).
pub const COMPOSITE_MFX: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},14";
/// `PKEY_MFX_ProcessingModes_Supported_For_Streaming` (`REG_MULTI_SZ`).
pub const MFX_MODES: &str = "{d3993a3f-99c2-4402-b5ec-a92a0367664b},6";
/// `PKEY_AudioEndpoint_Disable_SysFx` in the endpoint's `Properties` key
/// (`REG_DWORD`, non-zero = enhancements off).
pub const DISABLE_SYSFX: &str = "{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},5";
/// `AUDIO_SIGNALPROCESSINGMODE_DEFAULT`.
pub const MODE_DEFAULT: &str = "{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}";

/// One registry value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value {
    pub kind: u32,
    pub data: Vec<u8>,
}

impl Value {
    pub fn dword(value: u32) -> Value {
        Value {
            kind: REG_DWORD,
            data: value.to_le_bytes().to_vec(),
        }
    }

    pub fn sz(text: &str) -> Value {
        Value {
            kind: REG_SZ,
            data: text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect(),
        }
    }

    pub fn multi_sz(items: &[String]) -> Value {
        let mut words: Vec<u16> = Vec::new();
        for item in items {
            words.extend(item.encode_utf16());
            words.push(0);
        }
        words.push(0);
        Value {
            kind: REG_MULTI_SZ,
            data: words.into_iter().flat_map(u16::to_le_bytes).collect(),
        }
    }

    /// The items of a `REG_MULTI_SZ` (empty strings dropped), or `None`.
    pub fn as_list(&self) -> Option<Vec<String>> {
        if self.kind != REG_MULTI_SZ {
            return None;
        }
        let words = utf16(&self.data)?;
        Some(
            words
                .split(|&w| w == 0)
                .filter(|item| !item.is_empty())
                .map(String::from_utf16_lossy)
                .collect(),
        )
    }

    /// The text of a `REG_SZ` (up to its first NUL), or `None`.
    pub fn as_sz(&self) -> Option<String> {
        if self.kind != REG_SZ {
            return None;
        }
        let words = utf16(&self.data)?;
        let text: Vec<u16> = words.into_iter().take_while(|&w| w != 0).collect();
        Some(String::from_utf16_lossy(&text))
    }

    /// The number of a 4-byte `REG_DWORD`, or `None`.
    pub fn as_dword(&self) -> Option<u32> {
        let bytes: [u8; 4] = self.data.as_slice().try_into().ok()?;
        (self.kind == REG_DWORD).then(|| u32::from_le_bytes(bytes))
    }
}

fn utf16(data: &[u8]) -> Option<Vec<u16>> {
    let (pairs, rest) = data.as_chunks::<2>();
    rest.is_empty()
        .then(|| pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect())
}

/// The values of one capture endpoint the plan reads or writes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Endpoint {
    /// The `FxProperties` key exists.
    pub fx_key: bool,
    /// `FxProperties` holds other values than the ones below.
    pub fx_others: bool,
    /// Legacy MFX CLSID (`MFX`): read, never written.
    pub mfx: Option<Value>,
    pub composite_mfx: Option<Value>,
    pub mfx_modes: Option<Value>,
    /// In `Properties`, not `FxProperties`.
    pub disable_sysfx: Option<Value>,
}

/// What the installation found and what it wrote, to undo it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub fx_key: bool,
    pub composite_mfx: Option<Value>,
    pub mfx_modes: Option<Value>,
    pub disable_sysfx: Option<Value>,
    /// The values as the installation left them.
    pub installed_composite_mfx: Option<Value>,
    pub installed_mfx_modes: Option<Value>,
    pub installed_disable_sysfx: Option<Value>,
}

fn same_item(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The effects that run today: the composite list when there is one, the
/// legacy CLSID otherwise.
pub fn effective_mfx(endpoint: &Endpoint) -> Vec<String> {
    if let Some(list) = endpoint.composite_mfx.as_ref().and_then(Value::as_list) {
        return list;
    }
    endpoint
        .mfx
        .as_ref()
        .and_then(Value::as_sz)
        .filter(|clsid| !clsid.is_empty())
        .into_iter()
        .collect()
}

/// True when the endpoint's composite list names `clsid`: the only value
/// the installation writes it to, so what `status` and the removal look
/// for on every capture endpoint.
pub fn carries(endpoint: &Endpoint, clsid: &str) -> bool {
    endpoint
        .composite_mfx
        .as_ref()
        .and_then(Value::as_list)
        .is_some_and(|list| list.iter().any(|x| same_item(x, clsid)))
}

/// The endpoint without `clsid` in its composite list, everything else
/// left as it is: the removal from a microphone that carries the APO
/// without a backup (left by an older helper, or its backup lost).
pub fn remove_leftover(current: &Endpoint, clsid: &str) -> Endpoint {
    let Some(list) = current.composite_mfx.as_ref().and_then(Value::as_list) else {
        return current.clone();
    };
    if !list.iter().any(|x| same_item(x, clsid)) {
        return current.clone();
    }
    let rest: Vec<String> = list.into_iter().filter(|x| !same_item(x, clsid)).collect();
    Endpoint {
        composite_mfx: (!rest.is_empty()).then(|| Value::multi_sz(&rest)),
        ..current.clone()
    }
}

fn with_item(mut list: Vec<String>, item: &str) -> Vec<String> {
    if !list.iter().any(|x| same_item(x, item)) {
        list.push(item.to_owned());
    }
    list
}

/// The value removal puts back. Without an earlier installation, the value
/// found now. With one (`earlier` = its original and what it wrote): its
/// original while the value is still as it wrote it (installing twice
/// changes nothing), else the value someone else wrote since, such as a
/// driver update that dropped our effect and called for a repair.
fn original(
    earlier: Option<(Option<&Value>, Option<&Value>)>,
    current: Option<&Value>,
) -> Option<Value> {
    match earlier {
        Some((original, installed)) if installed == current => original.cloned(),
        _ => current.cloned(),
    }
}

/// The endpoint with the APO `clsid` installed, and the backup to undo it.
/// `previous` is the backup of an earlier installation on this endpoint
/// (see `original` for what it keeps).
pub fn install(current: &Endpoint, clsid: &str, previous: Option<&Backup>) -> (Endpoint, Backup) {
    let composite = Value::multi_sz(&with_item(effective_mfx(current), clsid));
    let modes = current
        .mfx_modes
        .as_ref()
        .and_then(Value::as_list)
        .unwrap_or_default();
    let modes = Value::multi_sz(&with_item(modes, MODE_DEFAULT));
    let disable_sysfx = match current.disable_sysfx.as_ref() {
        Some(value) if value.as_dword().is_some_and(|v| v != 0) => Some(Value::dword(0)),
        other => other.cloned(),
    };
    let target = Endpoint {
        fx_key: true,
        fx_others: current.fx_others,
        mfx: current.mfx.clone(),
        composite_mfx: Some(composite),
        mfx_modes: Some(modes),
        disable_sysfx,
    };
    let backup = Backup {
        // A key the earlier installation created stays ours to delete.
        fx_key: current.fx_key && previous.is_none_or(|p| p.fx_key),
        composite_mfx: original(
            previous.map(|p| (p.composite_mfx.as_ref(), p.installed_composite_mfx.as_ref())),
            current.composite_mfx.as_ref(),
        ),
        mfx_modes: original(
            previous.map(|p| (p.mfx_modes.as_ref(), p.installed_mfx_modes.as_ref())),
            current.mfx_modes.as_ref(),
        ),
        disable_sysfx: original(
            previous.map(|p| (p.disable_sysfx.as_ref(), p.installed_disable_sysfx.as_ref())),
            current.disable_sysfx.as_ref(),
        ),
        installed_composite_mfx: target.composite_mfx.clone(),
        installed_mfx_modes: target.mfx_modes.clone(),
        installed_disable_sysfx: target.disable_sysfx.clone(),
    };
    (target, backup)
}

/// One list value on removal. The original when nobody changed the value
/// since the installation, else the current value; then our `item` taken
/// out of it when it is ours: always for the APO CLSID (a leftover CLSID
/// whose COM class is gone could break the microphone), only when the
/// original did not hold it for the default mode. A list that ends up as
/// the original list gets the original value back, byte for byte.
fn restore_list(
    current: Option<&Value>,
    original: Option<&Value>,
    installed: Option<&Value>,
    item: &str,
    always_ours: bool,
) -> Option<Value> {
    let restored = if current == installed {
        original.cloned()
    } else {
        current.cloned()
    };
    let original_list = original.and_then(Value::as_list);
    let in_original = original_list
        .as_ref()
        .is_some_and(|list| list.iter().any(|x| same_item(x, item)));
    if in_original && !always_ours {
        return restored;
    }
    let Some(list) = restored.as_ref().and_then(Value::as_list) else {
        return restored;
    };
    if !list.iter().any(|x| same_item(x, item)) {
        return restored;
    }
    let rest: Vec<String> = list.into_iter().filter(|x| !same_item(x, item)).collect();
    if original_list.as_ref() == Some(&rest) {
        original.cloned()
    } else if rest.is_empty() {
        None
    } else {
        Some(Value::multi_sz(&rest))
    }
}

/// The endpoint with the APO `clsid` removed, given its installation backup.
pub fn uninstall(current: &Endpoint, backup: &Backup, clsid: &str) -> Endpoint {
    let composite_mfx = restore_list(
        current.composite_mfx.as_ref(),
        backup.composite_mfx.as_ref(),
        backup.installed_composite_mfx.as_ref(),
        clsid,
        true,
    );
    let mfx_modes = restore_list(
        current.mfx_modes.as_ref(),
        backup.mfx_modes.as_ref(),
        backup.installed_mfx_modes.as_ref(),
        MODE_DEFAULT,
        false,
    );
    let disable_sysfx = if current.disable_sysfx == backup.installed_disable_sysfx {
        backup.disable_sysfx.clone()
    } else {
        current.disable_sysfx.clone()
    };
    let empty = composite_mfx.is_none()
        && mfx_modes.is_none()
        && current.mfx.is_none()
        && !current.fx_others;
    Endpoint {
        fx_key: current.fx_key && !(empty && !backup.fx_key),
        fx_others: current.fx_others,
        mfx: current.mfx.clone(),
        composite_mfx,
        mfx_modes,
        disable_sysfx,
    }
}

// ------------------------------------------------------------ the backup text

const BACKUP_MAGIC: &str = "lc-mic-setup backup 1";

fn hex(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().saturating_mul(2));
    for byte in data {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    // Hex digits only: `from_str_radix` alone takes a sign ("+f"). An odd
    // length fails below, on the last pair.
    if !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| {
            text.get(i..i.checked_add(2)?)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect()
}

fn value_line(name: &str, value: Option<&Value>) -> String {
    match value {
        Some(v) => format!("{name}={}:{}", v.kind, hex(&v.data)),
        None => format!("{name}=absent"),
    }
}

fn parse_value(text: &str) -> Option<Option<Value>> {
    if text == "absent" {
        return Some(None);
    }
    let (kind, data) = text.split_once(':')?;
    Some(Some(Value {
        kind: kind.parse().ok()?,
        data: unhex(data)?,
    }))
}

impl Backup {
    /// The text stored in the registry (`VALUE_BACKUP`).
    pub fn to_text(&self) -> String {
        [
            BACKUP_MAGIC.to_owned(),
            format!("fx_key={}", self.fx_key),
            value_line("composite_mfx", self.composite_mfx.as_ref()),
            value_line("mfx_modes", self.mfx_modes.as_ref()),
            value_line("disable_sysfx", self.disable_sysfx.as_ref()),
            value_line(
                "installed_composite_mfx",
                self.installed_composite_mfx.as_ref(),
            ),
            value_line("installed_mfx_modes", self.installed_mfx_modes.as_ref()),
            value_line(
                "installed_disable_sysfx",
                self.installed_disable_sysfx.as_ref(),
            ),
        ]
        .join("\n")
    }

    /// Parses `to_text`; `None` for anything else.
    pub fn from_text(text: &str) -> Option<Backup> {
        let mut lines = text.lines();
        if lines.next()? != BACKUP_MAGIC {
            return None;
        }
        let mut field = |name: &str| -> Option<String> {
            let line = lines.next()?;
            line.strip_prefix(name)?
                .strip_prefix('=')
                .map(str::to_owned)
        };
        let fx_key = match field("fx_key")?.as_str() {
            "true" => true,
            "false" => false,
            _ => return None,
        };
        let backup = Backup {
            fx_key,
            composite_mfx: parse_value(&field("composite_mfx")?)?,
            mfx_modes: parse_value(&field("mfx_modes")?)?,
            disable_sysfx: parse_value(&field("disable_sysfx")?)?,
            installed_composite_mfx: parse_value(&field("installed_composite_mfx")?)?,
            installed_mfx_modes: parse_value(&field("installed_mfx_modes")?)?,
            installed_disable_sysfx: parse_value(&field("installed_disable_sysfx")?)?,
        };
        lines.next().is_none().then_some(backup)
    }
}
