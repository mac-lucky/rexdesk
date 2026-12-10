//! The GameStream hosts' XML is flat and machine-written (`<root
//! status_code="200"><tag>value</tag>...`), so a few string searches read it.

/// Text of the first `<name>...</name>`, entities decoded.
pub fn tag(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(unescape(&xml[start..end]))
}

/// An attribute of the root element, e.g. `status_code`.
pub fn root_attr(xml: &str, name: &str) -> Option<String> {
    let root = xml.find("<root")?;
    let head_end = xml[root..].find('>')? + root;
    let head = &xml[root..head_end];
    let key = format!("{name}=\"");
    let s = head.find(&key)? + key.len();
    let e = head[s..].find('"')? + s;
    Some(unescape(&head[s..e]))
}

/// Every `<name>...</name>` block's inner text, in order.
pub fn blocks<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(s) = rest.find(&open) {
        let after = &rest[s + open.len()..];
        let Some(e) = after.find(&close) else { break };
        out.push(&after[..e]);
        rest = &after[e + close.len()..];
    }
    out
}

/// Entities decoded, and control characters dropped: this text comes from the
/// network, some of it before pairing, and is printed in the terminal.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i..];
        let Some(end) = after.find(';').filter(|&e| e <= 10) else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        let ent = &after[1..end];
        let ch = match ent {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "amp" => Some('&'),
            _ => ent
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out.retain(|c| !c.is_control());
    out
}

/// An app title without the zero-width characters Apollo prefixes for sort
/// order (U+200B, U+200C), for matching by name.
pub fn plain_title(t: &str) -> String {
    t.chars().filter(|c| !matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}')).collect::<String>().trim().to_string()
}

/// Fails unless the root says status_code 200. Hosts send errors as XML in an
/// HTTP 200, and GFE may send 0xFFFFFFFF, hence the unsigned parse.
pub fn check_status(xml: &str) -> crate::Result<()> {
    let code = root_attr(xml, "status_code").ok_or("the host's answer has no status_code")?;
    let n: u64 = code.parse().unwrap_or(0);
    if n == 200 {
        return Ok(());
    }
    let msg = root_attr(xml, "status_message").unwrap_or_default();
    Err(format!("host answered {} {msg}", n as u32 as i32).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<root status_code="200" status_message="OK"><hostname>GAMING-PC</hostname><appversion>7.1.431.-1</appversion>
<HttpsPort>47984</HttpsPort><App><AppTitle>&#8203;Desktop</AppTitle><ID>881448767</ID></App><App><AppTitle>Steam &amp; co</AppTitle><ID>2</ID></App></root>"#;

    #[test]
    fn reads_tags_attrs_and_blocks() {
        assert_eq!(tag(SAMPLE, "hostname").as_deref(), Some("GAMING-PC"));
        assert_eq!(tag(SAMPLE, "HttpsPort").as_deref(), Some("47984"));
        assert_eq!(root_attr(SAMPLE, "status_code").as_deref(), Some("200"));
        let apps = blocks(SAMPLE, "App");
        assert_eq!(apps.len(), 2);
        assert_eq!(tag(apps[1], "AppTitle").as_deref(), Some("Steam & co"));
        assert_eq!(plain_title(&tag(apps[0], "AppTitle").unwrap()), "Desktop");
        assert_eq!(unescape("a &amp b &#x41;&#66; &bogus;"), "a &amp b AB &bogus;");
        assert!(check_status(SAMPLE).is_ok());
    }

    #[test]
    fn escape_sequences_do_not_get_through() {
        assert_eq!(tag("<hostname>a\x1b]0;x\x07b&#27;[2J&#x9b;c</hostname>", "hostname").as_deref(), Some("a]0;xb[2Jc"));
        let e = check_status("<root status_code=\"401\" status_message=\"\x1b[2Jno\"/>").unwrap_err().to_string();
        assert!(!e.chars().any(char::is_control), "{e:?}");
    }

    #[test]
    fn reports_xml_errors() {
        let e =
            check_status(r#"<root status_code="401" status_message="The client is not authorized. Certificate verification failed."/>"#);
        assert!(e.unwrap_err().to_string().contains("401 The client is not authorized"));
        let e = check_status(r#"<root status_code="4294967295" status_message="x"></root>"#);
        assert!(e.unwrap_err().to_string().contains("-1"));
    }
}
