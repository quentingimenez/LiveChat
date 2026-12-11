//! Name and security descriptor of the shared section.

/// Name of the section in the global namespace. The APO (LocalService)
/// creates it and keeps its handle open for the life of audiodg: a named
/// object loses its name when its last handle closes. Creating a `Global\`
/// object from a user session needs `SeCreateGlobalPrivilege`, so a standard
/// user cannot squat the name before the APO.
/// The name carries the layout version: an APO and an overlay of two
/// layouts never meet in the same section.
pub const SECTION_NAME: &str = r"Global\LiveChat.MicRing.v2";

/// Most sub-authorities a SID can have.
const MAX_SUB_AUTHORITIES: usize = 15;
/// The identifier authority is a 48-bit number: at most 15 decimal digits.
const MAX_AUTHORITY_DIGITS: usize = 15;

/// Strict check of a SID in string form: `S-1-<authority>` followed by one
/// to fifteen `-<sub-authority>`, all ASCII decimal, each sub-authority a
/// 32-bit number. The SID is pasted into SDDL, so nothing else may pass.
pub fn is_valid_sid(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let authority = parts.next().unwrap_or_default();
    if authority.is_empty()
        || authority.len() > MAX_AUTHORITY_DIGITS
        || !authority.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let mut count = 0usize;
    for sub in parts {
        count = count.saturating_add(1);
        // `parse` refuses an empty string but takes a leading `+`: both
        // checks are needed.
        if count > MAX_SUB_AUTHORITIES
            || !sub.bytes().all(|b| b.is_ascii_digit())
            || sub.parse::<u32>().is_err()
        {
            return false;
        }
    }
    count >= 1
}

/// Security descriptor of the section: full access for SYSTEM, LocalService
/// (audiodg) and administrators, read and write for the one user whose
/// overlay feeds the ring, and a medium mandatory label that refuses reads
/// and writes from low-integrity processes. `None` for a malformed SID.
pub fn section_sddl(user_sid: &str) -> Option<String> {
    is_valid_sid(user_sid).then(|| {
        format!("D:(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)(A;;GRGW;;;{user_sid})S:(ML;;NWNR;;;ME)")
    })
}
