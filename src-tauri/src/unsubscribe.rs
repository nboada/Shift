//! Newsletter unsubscribe from the `List-Unsubscribe` header (RFC 2369) and its one-click form (RFC 8058).

/// How to unsubscribe, best first: `POST <https url>` for one-click, then `mailto:…`, then a web page to open.
pub fn pick(list: &str, post: &str) -> Option<String> {
    let uris: Vec<String> = list
        .split('<')
        .skip(1)
        .filter_map(|s| s.split_once('>'))
        .map(|(u, _)| u.split_whitespace().collect())
        .collect();
    let scheme = |u: &&String, s: &str| u.get(..s.len()).is_some_and(|p| p.eq_ignore_ascii_case(s));
    let https = uris.iter().find(|u| scheme(u, "https://"));
    if post
        .trim()
        .eq_ignore_ascii_case("List-Unsubscribe=One-Click")
        && let Some(u) = https
    {
        return Some(format!("POST {u}"));
    }
    uris.iter()
        .find(|u| scheme(u, "mailto:"))
        .or(https)
        .or_else(|| uris.iter().find(|u| scheme(u, "http://")))
        .cloned()
}

/// A `mailto:` link's address, subject and body.
pub fn mailto(uri: &str) -> (String, String, String) {
    let rest = uri.get("mailto:".len()..).unwrap_or_default();
    let (to, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (mut subject, mut body) = (String::new(), String::new());
    for (k, v) in query.split('&').filter_map(|p| p.split_once('=')) {
        match k.to_ascii_lowercase().as_str() {
            "subject" => subject = decode(v),
            "body" => body = decode(v),
            _ => {}
        }
    }
    (decode(to), subject, body)
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok());
        match (b[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_click_prefers_the_https_post() {
        let list = "<mailto:u@list.example?subject=unsub>, <https://e.example/u?a=1,2>";
        assert_eq!(
            pick(list, "List-Unsubscribe=One-Click").as_deref(),
            Some("POST https://e.example/u?a=1,2")
        );
    }

    #[test]
    fn without_one_click_mailto_comes_first() {
        let list = "<https://e.example/u>, <mailto:u@list.example>";
        assert_eq!(pick(list, "").as_deref(), Some("mailto:u@list.example"));
    }

    #[test]
    fn a_page_alone_is_opened() {
        assert_eq!(
            pick("<https://e.example/u>", "").as_deref(),
            Some("https://e.example/u")
        );
    }

    #[test]
    fn other_schemes_and_empty_headers_give_nothing() {
        assert_eq!(pick("<javascript:alert(1)>", ""), None);
        assert_eq!(pick("", ""), None);
    }

    #[test]
    fn mailto_is_decoded() {
        assert_eq!(
            mailto("mailto:a+b%40x.example?Subject=Un%20subscribe&body=stop"),
            ("a+b@x.example".into(), "Un subscribe".into(), "stop".into())
        );
    }
}
