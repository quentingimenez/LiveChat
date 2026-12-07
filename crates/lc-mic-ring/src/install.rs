//! What the APO, its setup helper (`lc-mic-setup`) and the overlay share
//! about the installation: the COM class, the APO version and the registry
//! key the helper writes under `HKEY_LOCAL_MACHINE`.

/// CLSID of the microphone APO, in registry form.
pub const APO_CLSID: &str = "{232603DD-4613-475D-B152-C9C892FE9FE8}";

/// The same CLSID as a number, for `GUID::from_u128`.
pub const APO_CLSID_U128: u128 = 0x2326_03dd_4613_475d_b152_c9c8_92fe_9fe8;

/// Version of the APO DLL. The overlay asks for a new installation (one
/// UAC prompt) only when the installed version differs, so bump it with
/// every change of the DLL's behaviour: `lc-mic-apo/tests/version_pin.rs`
/// fails until it is bumped and pinned.
pub const APO_VERSION: u32 = 1;

/// Key under `HKEY_LOCAL_MACHINE`, written by the helper only (admins).
pub const REGISTRY_KEY: &str = r"SOFTWARE\LiveChat\MicApo";

/// `REG_SZ`: SID of the user whose overlay may open the section.
pub const VALUE_USER_SID: &str = "UserSid";

/// `REG_DWORD`: non-zero turns the APO into a plain pass-through at the
/// next stream start (kill switch, no reinstall needed).
pub const VALUE_DISABLED: &str = "Disabled";

/// `REG_SZ`: path of the registered DLL.
pub const VALUE_DLL_PATH: &str = "DllPath";

/// `REG_DWORD`: `APO_VERSION` of the registered DLL.
pub const VALUE_APO_VERSION: &str = "ApoVersion";

/// `REG_SZ`: endpoint ID (`{0.0.1.00000000}.{guid}`) the APO is set on.
pub const VALUE_ENDPOINT: &str = "Endpoint";

/// `REG_SZ`: the endpoint's registry values before the installation.
pub const VALUE_BACKUP: &str = "Backup";

/// Folder under `%ProgramData%` for the APO's and the helper's logs; the
/// helper lets LocalService (audiodg) write there.
pub const DATA_DIR: &str = r"LiveChat\MicApo";

/// Folder under `%ProgramFiles%` for the DLL: LocalService cannot read a
/// user's profile, and only admins may write there.
pub const DLL_DIR: &str = r"LiveChat\MicApo";

/// File name of the APO log in `DATA_DIR`.
pub const APO_LOG: &str = "apo.log";

/// File name of the helper log in `DATA_DIR`.
pub const SETUP_LOG: &str = "setup.log";
