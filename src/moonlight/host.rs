//! What a GameStream host says about itself (`/serverinfo`) and its apps.

use super::xml;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServerInfo {
    pub hostname: String,
    pub app_version: String,
    pub gfe_version: Option<String>,
    pub https_port: u16,
    pub codec_support: i32,
    /// The running app, when the host is busy streaming it.
    pub current_game: u32,
    /// Apollo, over HTTPS only.
    pub permission: Option<u32>,
}

/// Apollo permission bits (src/crypto.h): launch apps, mouse, keyboard.
pub const PERM_LAUNCH: u32 = 0x0400_0000;
pub const PERM_MOUSE: u32 = 0x0000_0800;
pub const PERM_KEYBOARD: u32 = 0x0000_1000;

pub fn parse_serverinfo(x: &str) -> ServerInfo {
    let busy = xml::tag(x, "state").is_some_and(|s| s.ends_with("_SERVER_BUSY"));
    ServerInfo {
        hostname: xml::tag(x, "hostname").unwrap_or_default(),
        app_version: xml::tag(x, "appversion").unwrap_or_default(),
        gfe_version: xml::tag(x, "GfeVersion").filter(|v| !v.is_empty()),
        https_port: xml::tag(x, "HttpsPort").and_then(|p| p.parse().ok()).unwrap_or(47984),
        codec_support: xml::tag(x, "ServerCodecModeSupport").and_then(|c| c.parse().ok()).filter(|&c: &i32| c != 0).unwrap_or(1),
        current_game: if busy { xml::tag(x, "currentgame").and_then(|g| g.parse().ok()).unwrap_or(0) } else { 0 },
        permission: xml::tag(x, "Permission").and_then(|p| p.parse().ok()),
    }
}

/// What this client may not do on an Apollo host, as a sentence, or None.
pub fn missing_permissions(p: Option<u32>) -> Option<String> {
    let p = p?;
    let missing: Vec<&str> = [(PERM_LAUNCH, "launch"), (PERM_MOUSE, "mouse"), (PERM_KEYBOARD, "keyboard")]
        .into_iter()
        .filter(|(bit, _)| p & bit == 0)
        .map(|(_, n)| n)
        .collect();
    (!missing.is_empty()).then(|| format!("Apollo does not let this client {}: grant it in Apollo's web UI (Clients)", missing.join(", ")))
}

/// The id of the app titled `title` (case-insensitive, Apollo's sort
/// characters ignored).
pub fn find_app(applist: &str, title: &str) -> Option<u32> {
    xml::blocks(applist, "App").into_iter().find_map(|a| {
        let t = xml::plain_title(&xml::tag(a, "AppTitle")?);
        if t.eq_ignore_ascii_case(title) { xml::tag(a, "ID")?.parse().ok() } else { None }
    })
}

pub fn app_titles(applist: &str) -> Vec<String> {
    xml::blocks(applist, "App").into_iter().filter_map(|a| xml::tag(a, "AppTitle")).map(|t| xml::plain_title(&t)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_serverinfo() {
        let x = r#"<root status_code="200"><hostname>GAMING-PC</hostname><appversion>7.1.431.-1</appversion><GfeVersion>3.23.0.74</GfeVersion>
<HttpsPort>47984</HttpsPort><ServerCodecModeSupport>259</ServerCodecModeSupport><currentgame>881448767</currentgame>
<state>SUNSHINE_SERVER_BUSY</state><Permission>117446656</Permission></root>"#;
        let si = parse_serverinfo(x);
        assert_eq!(si.hostname, "GAMING-PC");
        assert_eq!(si.codec_support, 259);
        assert_eq!(si.current_game, 881448767);
        assert_eq!(si.permission, Some(0x0700_1800));
        assert_eq!(missing_permissions(si.permission), None);
        let free = parse_serverinfo(&x.replace("SUNSHINE_SERVER_BUSY", "SUNSHINE_SERVER_FREE"));
        assert_eq!(free.current_game, 0);
    }

    #[test]
    fn names_missing_permissions() {
        // Apollo's default for a second client: view | list.
        let m = missing_permissions(Some(0x0300_0000)).unwrap();
        assert!(m.contains("launch, mouse, keyboard"), "{m}");
        assert_eq!(missing_permissions(None), None);
    }

    #[test]
    fn finds_apps_by_title() {
        let list = "<root status_code=\"200\"><App><AppTitle>\u{200B}Desktop</AppTitle><ID>7</ID></App><App><AppTitle>Steam Big Picture</AppTitle><ID>9</ID></App></root>";
        assert_eq!(find_app(list, "desktop"), Some(7));
        assert_eq!(find_app(list, "Steam Big Picture"), Some(9));
        assert_eq!(find_app(list, "nope"), None);
        assert_eq!(app_titles(list), vec!["Desktop", "Steam Big Picture"]);
    }
}
