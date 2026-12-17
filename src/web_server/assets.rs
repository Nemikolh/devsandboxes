//! The page, embedded: `build.rs` turns `DEVSANDBOX_WEB_DIR` (Vite's
//! `web/dist`, copied by `scripts/build-web.sh`) into [`ASSETS`], each file
//! by its URL path with its bytes and content type. A path naming a file
//! with an extension is that file, any other path is the page itself,
//! which routes it (an instance name may hold a dot, so a path with an
//! extension can be a route too); only a missing file under `/assets/` is a
//! 404. A binary built without the page answers how to build it.

use super::http::{Request, Response};

pub type Asset = (&'static str, &'static [u8], &'static str);

include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

const PAGE: &str = "/index.html";

pub fn answer(table: &[Asset], request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return Response::new(405);
    }
    let path = url_path(&request.path);
    let found = |path: &str| table.iter().find(|(p, _, _)| *p == path);
    let file = if has_extension(&path) { found(&path) } else { None };
    let served = match file {
        Some(file) => Some(file),
        None if is_asset(&path) => return Response::text(404, "not found"),
        None => found(PAGE),
    };
    let Some((_, body, content_type)) = served else {
        return Response::text(
            404,
            "This devsandbox was built without the web dashboard: run scripts/build-web.sh, then build devsandbox again.",
        );
    };
    let body = if request.method == "HEAD" { Vec::new() } else { body.to_vec() };
    Response::bytes(200, content_type, body).header("Cache-Control", "no-cache")
}

pub fn is_asset(path: &str) -> bool {
    path.starts_with("/assets/")
}

fn has_extension(path: &str) -> bool {
    path.rsplit('/').next().and_then(|name| name.rfind('.')).is_some_and(|dot| dot > 0)
}

fn url_path(raw: &str) -> String {
    let decoded = percent_decode(raw).unwrap_or_else(|| "/".into());
    let mut parts: Vec<&str> = Vec::new();
    for part in decoded.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let joined = format!("/{}", parts.join("/"));
    if decoded.ends_with('/') && joined != "/" { joined + "/" } else { joined }
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_server::http::Via;

    const TABLE: &[Asset] = &[
        ("/index.html", b"<html>page</html>", "text/html; charset=utf-8"),
        ("/assets/index-1.js", b"js", "text/javascript; charset=utf-8"),
        ("/favicon.svg", b"<svg/>", "image/svg+xml"),
    ];

    fn request(method: &str, path: &str) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            query: String::new(),
            headers: Vec::new(),
            via: Via::Tcp { peer: "127.0.0.1:1".parse().unwrap(), local: "127.0.0.1:7690".parse().unwrap() },
            websocket: false,
        }
    }

    fn status(table: &[Asset], method: &str, path: &str) -> u16 {
        answer(table, &request(method, path)).status()
    }

    #[test]
    fn a_file_is_served_with_its_type_and_any_other_path_is_the_page() {
        let js = answer(TABLE, &request("GET", "/assets/index-1.js"));
        assert_eq!((js.status(), js.body()), (200, &b"js"[..]));
        assert_eq!(js.header_value("Content-Type"), Some("text/javascript; charset=utf-8"));
        assert_eq!(js.header_value("Cache-Control"), Some("no-cache"));
        for path in ["/", "/activity", "/t/web-1/1797262784-0a1f", "/t/my.app/x", "/nope.txt", "/x/../favicon.svg/"] {
            let page = answer(TABLE, &request("GET", path));
            assert_eq!((page.status(), page.body()), (200, &b"<html>page</html>"[..]), "{path}");
            assert_eq!(page.header_value("Content-Type"), Some("text/html; charset=utf-8"));
        }
        assert_eq!(answer(TABLE, &request("GET", "/x/../favicon.svg")).body(), b"<svg/>");
        assert_eq!(answer(TABLE, &request("GET", "/%66avicon.svg")).body(), b"<svg/>");
    }

    #[test]
    fn only_a_missing_file_under_assets_is_a_404() {
        assert_eq!(status(TABLE, "GET", "/assets/gone.js"), 404);
        assert_eq!(status(TABLE, "GET", "/assets/../index.html"), 200);
    }

    #[test]
    fn only_get_and_head_are_answered_and_head_without_the_body() {
        assert_eq!(status(TABLE, "POST", "/"), 405);
        assert_eq!(status(TABLE, "DELETE", "/assets/index-1.js"), 405);
        let head = answer(TABLE, &request("HEAD", "/"));
        assert_eq!((head.status(), head.body()), (200, &b""[..]));
    }

    #[test]
    fn a_binary_built_without_the_page_says_how_to_build_it() {
        let r = answer(&[], &request("GET", "/"));
        assert_eq!(r.status(), 404);
        assert!(String::from_utf8_lossy(r.body()).contains("run scripts/build-web.sh, then build devsandbox again"));
        assert_eq!(status(&[], "GET", "/assets/x.js"), 404);
    }

    #[test]
    fn every_row_of_a_table_shaped_as_build_rs_writes_it_is_served_by_its_path() {
        const NESTED: &[Asset] = &[
            ("/assets/fonts/mono.woff2", b"font", "application/octet-stream"),
            ("/assets/index-1.css", b"css", "text/css; charset=utf-8"),
            ("/index.html", b"<html>page</html>", "text/html; charset=utf-8"),
            ("/manifest.json", b"{}", "application/json"),
        ];
        for (path, body, content_type) in NESTED {
            let r = answer(NESTED, &request("GET", path));
            assert_eq!((r.status(), r.body(), r.header_value("Content-Type")), (200, *body, Some(*content_type)), "{path}");
        }
        assert_eq!(answer(NESTED, &request("GET", "/assets/fonts/../index-1.css")).body(), b"css");
        assert_eq!(answer(NESTED, &request("GET", "/assets/fonts/gone.woff2")).status(), 404);
    }
}
