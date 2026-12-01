//! Import des cookies de sources depuis les formats réellement collés dans la
//! console admin.
//!
//! Quatre entrées sont acceptées et ramenées à un en-tête
//! `name=value; name=value` sur une seule ligne :
//!
//! - un en-tête `Cookie` (format historique de `YOUTUBE_COOKIE`) ;
//! - le tableau copié depuis les DevTools de Chrome (« Application » →
//!   « Cookies » → sélection → copier), colonnes `Name`/`Value`/`Domain`… ;
//! - le fichier Netscape de `yt-dlp`/curl (`# Netscape HTTP Cookie File`) ;
//! - le JSON de l'extension Cookie-Editor (tableau d'objets `name`/`value`).
//!
//! # Sécurité
//!
//! La valeur brute n'est **jamais** recopiée telle quelle dans le fichier de
//! cookies Netscape de `yt-dlp` : chaque paire est décomposée puis revalidée
//! (nom au format RFC 6265, valeur sans caractère de contrôle, sans espace et
//! sans `;`) avant d'être réassemblée. Un caractère de contrôle injecté
//! (`\nInjected: b`) ne peut donc pas ajouter une ligne à `cookies.txt`, et la
//! sortie de [`import_source_cookie`] ne contient jamais de caractère de
//! contrôle.

use std::collections::HashSet;

/// Racines de domaine dont les cookies partent vers YouTube.
pub const YOUTUBE_COOKIE_DOMAINS: &[&str] = &[
    "youtube.com",
    "google.com",
    "googleusercontent.com",
    "googlevideo.com",
];

/// Racines de domaine dont les cookies partent vers TikTok.
pub const TIKTOK_COOKIE_DOMAINS: &[&str] = &["tiktok.com", "tiktokv.com"];

/// Longueur maximale d'une valeur de cookie individuelle.
pub const MAX_COOKIE_VALUE_CHARS: usize = 4096;

/// Longueur maximale de l'en-tête réassemblé (plusieurs cookies).
pub const MAX_COOKIE_HEADER_CHARS: usize = 16_384;

/// Format reconnu dans le contenu collé.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CookieFormat {
    Header,
    Devtools,
    Netscape,
    Json,
}

/// Cookie extrait avant filtrage, avec le domaine d'origine quand le format le
/// porte (les cookies d'un en-tête `Cookie` n'en ont pas).
struct Cookie {
    name: String,
    value: String,
    domain: Option<String>,
}

/// Importe un cookie de source collé dans n'importe quel format supporté.
///
/// Renvoie un en-tête `name=value; name=value` sur une seule ligne, filtré aux
/// domaines `domains` et dédoublonné par nom (première occurrence gagnante), ou
/// `None` quand le contenu ne contient aucun cookie exploitable.
#[must_use]
pub fn import_source_cookie(raw: &str, domains: &[&str]) -> Option<String> {
    let raw = raw.trim_matches('\u{feff}').trim();
    if raw.is_empty() {
        return None;
    }
    let cookies = match detect_format(raw) {
        CookieFormat::Header => parse_header(raw),
        CookieFormat::Devtools => parse_devtools(raw),
        CookieFormat::Netscape => parse_netscape(raw),
        CookieFormat::Json => parse_json(raw)?,
    };
    assemble(cookies, domains)
}

/// Reconnaît le format à partir des premières lignes significatives.
fn detect_format(raw: &str) -> CookieFormat {
    if raw.starts_with('[') || raw.starts_with('{') {
        return CookieFormat::Json;
    }
    let mut first = None;
    let mut tabular = false;
    for line in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        first.get_or_insert(line);
        let fields = split_tsv(line);
        // Name, value and domain: a `Cookie` header never holds a tab, so such
        // a row read as a header would turn its domain column into a value.
        tabular |= fields.len() >= 3;
        // Un tableau DevTools a douze colonnes, un fichier Netscape sept.
        if fields.len() >= 10 {
            return CookieFormat::Devtools;
        }
        if fields.len() >= 6 && is_bool_field(fields.get(1).map(String::as_str).unwrap_or_default())
        {
            return CookieFormat::Netscape;
        }
    }
    match first {
        Some(line) if line.to_ascii_lowercase().starts_with("name\t") => CookieFormat::Devtools,
        Some(line) if line.to_ascii_lowercase().starts_with("# netscape") => CookieFormat::Netscape,
        _ if tabular => CookieFormat::Devtools,
        _ => CookieFormat::Header,
    }
}

/// `TRUE`/`FALSE` en deuxième colonne : signature du fichier Netscape.
fn is_bool_field(field: &str) -> bool {
    field.eq_ignore_ascii_case("true") || field.eq_ignore_ascii_case("false")
}

/// Découpe une ligne tabulée en respectant les champs entre guillemets
/// (copier-coller depuis un tableur).
fn split_tsv(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted => {
                if chars.as_str().starts_with('"') {
                    current.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            }
            '"' => quoted = true,
            '\t' if !quoted => fields.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    fields.push(current);
    fields
}

/// En-tête `Cookie` : paires séparées par `;`, ramenées sur une ligne.
fn parse_header(raw: &str) -> Vec<Cookie> {
    // Un en-tête recopié sur plusieurs lignes reste un en-tête : les sauts de
    // ligne deviennent des espaces, la valeur finale sera revalidée.
    let flat = raw.replace(['\r', '\n'], " ");
    flat.split(';')
        .filter_map(|part| {
            let (name, value) = part.split_once('=')?;
            Some(Cookie {
                name: name.trim().to_owned(),
                value: value.trim().to_owned(),
                domain: None,
            })
        })
        .collect()
}

/// Tableau DevTools de Chrome, avec ou sans ligne d'en-tête.
fn parse_devtools(raw: &str) -> Vec<Cookie> {
    let mut lines = raw.lines().filter(|line| !line.trim().is_empty());
    let Some(first_line) = lines.next() else {
        return Vec::new();
    };
    let first = split_tsv(first_line);
    let index_of = |target: &str| {
        first
            .iter()
            .position(|field| field.trim().eq_ignore_ascii_case(target))
    };
    // The first row is only a header when it names the Name and Value columns:
    // a data row whose cookie happens to be called "name" must not be skipped.
    let has_header = first
        .first()
        .is_some_and(|field| field.trim().eq_ignore_ascii_case("name"))
        && index_of("name").is_some()
        && index_of("value").is_some();
    let (name_index, value_index, domain_index) = if has_header {
        (
            index_of("name").unwrap_or(0),
            index_of("value").unwrap_or(1),
            index_of("domain"),
        )
    } else {
        (0, 1, Some(2))
    };

    let rows: Vec<&str> = if has_header {
        lines.collect()
    } else {
        std::iter::once(first_line).chain(lines).collect()
    };

    rows.into_iter()
        .filter_map(|line| {
            let fields = split_tsv(line);
            // A row without its domain could belong to any site: dropped, so
            // that every cookie imported from a table went through the filter.
            let domain = domain_index
                .and_then(|index| fields.get(index))
                .map(|domain| domain.trim().trim_start_matches('#').to_owned())
                .filter(|domain| !domain.is_empty())?;
            Some(Cookie {
                name: fields.get(name_index)?.trim().to_owned(),
                value: fields.get(value_index)?.trim().to_owned(),
                domain: Some(domain),
            })
        })
        .collect()
}

/// Fichier Netscape (`# Netscape HTTP Cookie File`, `#HttpOnly_…`).
fn parse_netscape(raw: &str) -> Vec<Cookie> {
    raw.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            if line.trim().is_empty() {
                return None;
            }
            let line = line
                .strip_prefix("#HttpOnly_")
                .or_else(|| line.strip_prefix("#httponly_"))
                .unwrap_or(line);
            if line.starts_with('#') {
                return None;
            }
            let fields = split_tsv(line);
            if fields.len() < 6 {
                return None;
            }
            let value = if fields.len() > 6 {
                fields[6..].join("\t")
            } else {
                String::new()
            };
            Some(Cookie {
                name: fields[5].trim().to_owned(),
                value: value.trim().to_owned(),
                domain: Some(fields[0].trim().to_owned()),
            })
        })
        .collect()
}

/// JSON de Cookie-Editor : tableau d'objets, ou objet `{"cookies": […]}`.
///
/// Un JSON illisible renvoie `None` : mieux vaut refuser le collage que
/// l'interpréter comme un en-tête `Cookie` incompréhensible.
fn parse_json(raw: &str) -> Option<Vec<Cookie>> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let array = match &value {
        serde_json::Value::Array(array) => array,
        serde_json::Value::Object(object) => object.get("cookies")?.as_array()?,
        _ => return None,
    };
    Some(
        array
            .iter()
            .filter_map(|item| {
                let object = item.as_object()?;
                let name = object.get("name")?.as_str()?.trim();
                let value = object
                    .get("value")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let domain = object
                    .get("domain")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|domain| !domain.is_empty());
                Some(Cookie {
                    name: name.to_owned(),
                    value: value.to_owned(),
                    domain: domain.map(str::to_owned),
                })
            })
            .collect(),
    )
}

/// Valide, filtre et réassemble les cookies en un en-tête d'une ligne.
fn assemble(cookies: Vec<Cookie>, domains: &[&str]) -> Option<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut parts: Vec<String> = Vec::new();
    let mut total = 0usize;
    for cookie in &cookies {
        let name = cookie.name.trim();
        if !is_cookie_name(name) {
            continue;
        }
        if let Some(domain) = cookie.domain.as_deref() {
            if !domain_allowed(domain, domains) {
                continue;
            }
        }
        let value = cookie.value.trim();
        if !is_cookie_value(value) {
            continue;
        }
        if seen.contains(name) {
            continue;
        }
        let part = format!("{name}={value}");
        let added = part.chars().count() + if parts.is_empty() { 0 } else { 2 };
        if total + added > MAX_COOKIE_HEADER_CHARS {
            break;
        }
        total += added;
        seen.insert(name);
        parts.push(part);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("; "))
}

/// Nom de cookie au format RFC 6265 (`token`).
fn is_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '!' | '#'
                        | '$'
                        | '%'
                        | '&'
                        | '\''
                        | '*'
                        | '+'
                        | '-'
                        | '.'
                        | '^'
                        | '_'
                        | '`'
                        | '|'
                        | '~'
                )
        })
}

/// Valeur écrite telle quelle dans l'en-tête : ni contrôle, ni espace, ni `;`.
fn is_cookie_value(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_COOKIE_VALUE_CHARS
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == ';')
}

/// Domaine `.youtube.com` (ou `www.youtube.com`) rattaché à une racine.
fn domain_allowed(domain: &str, roots: &[&str]) -> bool {
    let domain = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    roots
        .iter()
        .any(|root| domain == *root || domain.ends_with(&format!(".{root}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const YOUTUBE_ROWS: &[(&str, &str, &str)] = &[
        ("SAPISID", "sapisid-value", ".youtube.com"),
        ("HSID", "hsid-value", ".youtube.com"),
        ("SID", "sid-value", ".youtube.com"),
    ];

    fn devtools_table() -> String {
        let mut table = String::from(
            "Name\tValue\tDomain\tPath\tExpires / Max-Age\tSize\tHttpOnly\tSecure\tSameSite\tPriority\tPartition Key\tCross-Site",
        );
        for (name, value, domain) in YOUTUBE_ROWS {
            table.push_str(&format!(
                "\r\n{name}\t{value}\t{domain}\t/\t2027-01-01T00:00:00.000Z\t42\t✓\t✓\tNone\tMedium\t\t✓"
            ));
        }
        table.push_str("\r\nNID\tnid-value\t.google.com\t/\t2027-01-01T00:00:00.000Z\t42\t✓\t✓\tNone\tMedium\t\t✓");
        table.push_str("\r\nsessionid\ttiktok-value\t.tiktok.com\t/\t2027-01-01T00:00:00.000Z\t42\t✓\t✓\tNone\tMedium\t\t✓");
        table
    }

    #[test]
    fn devtools_table_imports_the_source_domain_cookies() {
        let header = import_source_cookie(&devtools_table(), YOUTUBE_COOKIE_DOMAINS);
        assert_eq!(
            header.as_deref(),
            Some("SAPISID=sapisid-value; HSID=hsid-value; SID=sid-value; NID=nid-value")
        );
    }

    #[test]
    fn devtools_rows_without_header_are_imported() {
        let rows = "SAPISID\tvalue-a\t.youtube.com\t/\t0\t1\tTRUE\tTRUE\tNone\tMedium\t\tTRUE";
        assert_eq!(
            import_source_cookie(rows, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("SAPISID=value-a")
        );
    }

    #[test]
    fn headerless_row_with_an_equals_value_keeps_its_domain() {
        // Read as a `Cookie` header, this row would become `A=.tiktok.com`: the
        // domain column turned into a value, imported for YouTube.
        let foreign = "A\t=\t.tiktok.com";
        assert_eq!(import_source_cookie(foreign, YOUTUBE_COOKIE_DOMAINS), None);
        let own = "SAPISID\t=value\t.youtube.com";
        assert_eq!(
            import_source_cookie(own, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("SAPISID==value")
        );
    }

    #[test]
    fn table_rows_without_a_domain_are_dropped() {
        // A table always carries the cookie's domain: a row that lost it could
        // come from any site, so it is never imported.
        for raw in [
            "Name\tValue\nSAPISID\tvalue-a",
            "SAPISID\tvalue-a\t\t/",
            "SAPISID\tvalue-a\t\nHSID\tvalue-b",
        ] {
            assert_eq!(
                import_source_cookie(raw, YOUTUBE_COOKIE_DOMAINS),
                None,
                "content accepted: {raw:?}"
            );
        }
        let mixed = "Name\tValue\tDomain\nSAPISID\tvalue-a\nHSID\tvalue-b\t.youtube.com";
        assert_eq!(
            import_source_cookie(mixed, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("HSID=value-b")
        );
    }

    #[test]
    fn devtools_quoted_cells_keep_their_value() {
        let table = "Name\tValue\tDomain\n\"SAPISID\"\t\"value,quoted\"\t.youtube.com";
        assert_eq!(
            import_source_cookie(table, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("SAPISID=value,quoted")
        );
    }

    #[test]
    fn netscape_file_imports_the_source_domain_cookies() {
        let file = "# Netscape HTTP Cookie File\n\
                    # commentaire ignoré\n\
                    #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tsapisid-value\n\
                    .youtube.com\tTRUE\t/\tTRUE\t2147483647\tHSID\thsid-value\n\
                    .tiktok.com\tTRUE\t/\tTRUE\t2147483647\tsessionid\ttiktok-value\n";
        assert_eq!(
            import_source_cookie(file, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("SAPISID=sapisid-value; HSID=hsid-value")
        );
    }

    #[test]
    fn json_export_imports_the_source_domain_cookies() {
        let json = r#"[
            {"domain": ".youtube.com", "expirationDate": 1798761600, "hostOnly": false,
             "httpOnly": true, "name": "SAPISID", "path": "/", "sameSite": "no_restriction",
             "secure": true, "session": false, "storeId": "0", "value": "sapisid-value"},
            {"domain": ".youtube.com", "name": "EMPTY", "value": null},
            {"domain": ".tiktok.com", "name": "sessionid", "value": "tiktok-value"}
        ]"#;
        assert_eq!(
            import_source_cookie(json, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("SAPISID=sapisid-value")
        );
        let wrapped = r#"{"cookies": [{"name": "SAPISID", "value": "wrapped"}]}"#;
        assert_eq!(
            import_source_cookie(wrapped, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("SAPISID=wrapped")
        );
    }

    #[test]
    fn header_string_is_imported_and_idempotent() {
        let header = "SAPISID=value-a; HSID=value-b";
        assert_eq!(
            import_source_cookie(header, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some(header)
        );
        let again = import_source_cookie(header, YOUTUBE_COOKIE_DOMAINS);
        assert_eq!(
            import_source_cookie(again.as_deref().unwrap_or_default(), YOUTUBE_COOKIE_DOMAINS),
            again
        );
    }

    #[test]
    fn junk_without_an_equals_sign_is_ignored() {
        assert_eq!(
            import_source_cookie("sessionid=kept; b; c=d", TIKTOK_COOKIE_DOMAINS).as_deref(),
            Some("sessionid=kept; c=d")
        );
    }

    #[test]
    fn other_domains_are_filtered_out() {
        let tiktok_table = "Name\tValue\tDomain\nsessionid\ttiktok-value\t.tiktok.com";
        assert!(import_source_cookie(tiktok_table, YOUTUBE_COOKIE_DOMAINS).is_none());
        assert_eq!(
            import_source_cookie(tiktok_table, TIKTOK_COOKIE_DOMAINS).as_deref(),
            Some("sessionid=tiktok-value")
        );
    }

    #[test]
    fn control_characters_never_survive() {
        for raw in [
            "sessionid=a\nb",
            "sessionid=a\tb",
            "sessionid=a\u{0}b",
            "cookie: sessionid=a\r\nInjected: b",
            "SAPISID=runtime\ninjected=1",
            "sessionid=a b",
        ] {
            assert!(
                import_source_cookie(raw, TIKTOK_COOKIE_DOMAINS).is_none(),
                "contenu accepté : {raw:?}"
            );
        }
        let table = "Name\tValue\tDomain\nSAPISID\tvalue\nwith-break\t.youtube.com";
        let imported = import_source_cookie(table, YOUTUBE_COOKIE_DOMAINS);
        assert!(
            imported
                .as_deref()
                .is_none_or(|header| !header.chars().any(char::is_control)),
            "un caractère de contrôle a survécu : {imported:?}"
        );
    }

    #[test]
    fn duplicate_names_keep_the_first_value() {
        let header = "SAPISID=first; SAPISID=second; HSID=other";
        assert_eq!(
            import_source_cookie(header, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("SAPISID=first; HSID=other")
        );
    }

    #[test]
    fn empty_values_are_dropped() {
        assert!(import_source_cookie("SAPISID=", YOUTUBE_COOKIE_DOMAINS).is_none());
        assert_eq!(
            import_source_cookie("SAPISID=; HSID=kept", YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("HSID=kept")
        );
    }

    #[test]
    fn oversized_values_are_skipped_but_the_rest_survives() {
        let huge = format!(
            "HUGE={}; SAPISID=kept",
            "a".repeat(MAX_COOKIE_VALUE_CHARS + 1)
        );
        assert_eq!(
            import_source_cookie(&huge, YOUTUBE_COOKIE_DOMAINS).as_deref(),
            Some("SAPISID=kept")
        );
    }

    #[test]
    fn realistic_table_larger_than_the_legacy_limit_is_accepted() {
        // Une vraie table Chrome dépasse l'ancienne limite de 4096 caractères :
        // c'est exactement le collage qui échouait silencieusement.
        let mut table = String::from("Name\tValue\tDomain");
        for index in 0..40 {
            table.push_str(&format!(
                "\r\nCOOKIE_{index}\t{}\t.youtube.com",
                "v".repeat(100)
            ));
        }
        let header = import_source_cookie(&table, YOUTUBE_COOKIE_DOMAINS);
        let header = header.as_deref().unwrap_or_default();
        assert!(header.chars().count() > 4096, "en-tête trop court");
        assert!(header.starts_with("COOKIE_0="));
        assert!(header.contains("COOKIE_39="), "le dernier cookie est perdu");
        assert_eq!(header.matches("COOKIE_").count(), 40);
    }

    #[test]
    fn unusable_content_is_rejected() {
        for raw in [
            "",
            "   ",
            "hello",
            "video",
            "not a cookie table",
            "Name\tValue\tDomain\n\t\t.youtube.com",
        ] {
            assert!(
                import_source_cookie(raw, YOUTUBE_COOKIE_DOMAINS).is_none(),
                "contenu accepté : {raw:?}"
            );
        }
    }
}
