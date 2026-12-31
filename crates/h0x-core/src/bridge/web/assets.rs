//! The served page must work under `default-src 'self'` and never turn
//! server text into markup.

use super::{NOBLE, PAGE, SCRIPT, STYLE};

/// Every `name="value"` attribute value in `html`.
fn values<'a>(html: &'a str, name: &str) -> Vec<&'a str> {
    let key = format!(" {name}=\"");
    html.match_indices(&key).map(|(at, _)| html[at + key.len()..].split('"').next().unwrap()).collect()
}

#[test]
fn page_loads_only_its_own_assets() {
    let mut refs = values(PAGE, "src");
    refs.extend(values(PAGE, "href"));
    refs.sort_unstable();
    assert_eq!(refs, ["/app.js", "/style.css"]);
    for r in refs {
        assert!(r.starts_with('/') && !r.starts_with("//"), "{r} is not same-origin");
    }
}

#[test]
fn page_has_no_inline_script_style_or_handlers() {
    let lower = PAGE.to_ascii_lowercase();
    let scripts: Vec<_> = lower.match_indices("<script").map(|(at, _)| &lower[at..]).collect();
    assert_eq!(scripts.len(), 1);
    for s in scripts {
        let open = &s[..s.find('>').unwrap() + 1];
        assert!(open.contains(" src=\"/"), "inline script: {open}");
        assert!(s[open.len()..].starts_with("</script>"), "script with a body");
    }
    assert!(!lower.contains("<style"), "inline <style>");
    assert!(!lower.contains(" style="), "style= attribute");
    assert!(!lower.contains("javascript:"), "javascript: URL");
    // No on*= handler attributes (onclick, onload, ...).
    for (at, _) in lower.match_indices(" on") {
        let word: String = lower[at + 1..].chars().take_while(char::is_ascii_alphabetic).collect();
        assert!(!lower[at + 1 + word.len()..].starts_with('='), "handler attribute {word}");
    }
}

#[test]
fn script_never_builds_markup_or_reaches_elsewhere() {
    for banned in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "new Function",
        "setAttribute('style'",
    ] {
        assert!(!SCRIPT.contains(banned), "app.js uses {banned}");
    }
    for scheme in ["http://", "https://", "ws://", "wss://", "//cdn", "import("] {
        assert!(!SCRIPT.contains(scheme), "app.js names {scheme}");
    }
    // The WebSocket goes back to the host that served the page.
    assert!(SCRIPT.contains("${proto}//${location.host}/ws"));
}

#[test]
fn noble_bundle_is_pinned_and_never_builds_markup_or_reaches_elsewhere() {
    // The header names exact versions and the license notice for the bundle.
    for pinned in ["@noble/curves  2.4.0", "@noble/hashes  2.4.0", "@noble/ciphers 2.4.0", "esbuild@0.28.2", "sha512-"]
    {
        assert!(NOBLE.contains(pinned), "noble.js header lacks {pinned}");
    }
    assert!(NOBLE.starts_with("/* HyperOx web panel"));
    for banned in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "new Function",
        "XMLHttpRequest",
        "fetch(",
        "WebSocket",
    ] {
        assert!(!NOBLE.contains(banned), "noble.js uses {banned}");
    }
    for scheme in ["http://", "https://", "ws://", "wss://", "//cdn", "import("] {
        assert!(!NOBLE.contains(scheme), "noble.js names {scheme}");
    }
    // app.js loads these two by their own paths and nothing else that way.
    assert!(SCRIPT.contains("loadScript('/noble.js', "));
    assert!(SCRIPT.contains("loadScript('/pq.js', "));
    assert_eq!(SCRIPT.matches("loadScript(").count(), 3, "its definition and two uses");
    assert_eq!(SCRIPT.matches(".src =").count(), 1);
    assert!(NOBLE.len() < 64 * 1024, "{} bytes", NOBLE.len());
}

#[test]
fn pq_bundle_is_pinned_and_never_builds_markup_or_reaches_elsewhere() {
    let pq = include_str!("pq.js");
    for pinned in [
        "@noble/post-quantum 0.8.1",
        "@noble/curves       2.5.2",
        "@noble/hashes       2.5.1",
        "esbuild@0.28.2",
        "sha512-",
    ] {
        assert!(pq.contains(pinned), "pq.js header lacks {pinned}");
    }
    assert!(pq.starts_with("/* HyperOx web panel"));
    for banned in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "new Function",
        "XMLHttpRequest",
        "fetch(",
        "WebSocket",
    ] {
        assert!(!pq.contains(banned), "pq.js uses {banned}");
    }
    for scheme in ["http://", "https://", "ws://", "wss://", "//cdn", "import("] {
        assert!(!pq.contains(scheme), "pq.js names {scheme}");
    }
    assert!(pq.len() < 64 * 1024, "{} bytes", pq.len());
}

#[test]
fn style_loads_nothing() {
    for banned in ["url(", "@import", "expression("] {
        assert!(!STYLE.contains(banned), "style.css uses {banned}");
    }
}

#[test]
fn assets_stay_small() {
    let total = PAGE.len() + SCRIPT.len() + STYLE.len();
    assert!(total < 48 * 1024, "{total} bytes");
}

/// app.test.mjs runs app.js against a fake page with node's own test runner;
/// without node on PATH it is skipped locally, but fails on CI (the `CI` env
/// var), where a missing node would otherwise hide that the tests never ran.
#[test]
fn app_logic_passes_its_node_tests() {
    node_test("app.test.mjs");
}

/// e2e_vectors.test.mjs recomputes e2e_vectors.json with WebCrypto alone, so
/// the Rust side is checked against an independent implementation.
#[test]
fn e2e_vectors_pass_the_webcrypto_check() {
    node_test("e2e_vectors.test.mjs");
}

/// pq_vectors.test.mjs checks the bundled pq.js against the official X-Wing vectors.
#[test]
fn pq_bundle_reproduces_the_official_vectors() {
    node_test("pq_vectors.test.mjs");
}

/// e2e_v2_vectors.test.mjs recomputes e2e_v2_vectors.json without any Rust or app.js.
#[test]
fn e2e_v2_vectors_pass_the_webcrypto_and_pq_check() {
    node_test("e2e_v2_vectors.test.mjs");
}

/// e2e_client.test.mjs runs app.js's own crypto on both paths (WebCrypto and
/// noble.js) against the same vectors and against each other.
#[test]
fn e2e_client_matches_the_vectors_on_both_paths() {
    node_test("e2e_client.test.mjs");
}

/// opencode_tui.test.mjs runs the OpenCode 2 plugin against a fake window.
#[test]
fn opencode_plugin_passes_its_node_tests() {
    node_test("../../api/opencode_tui.test.mjs");
}

fn node_test(name: &str) {
    let file = format!("{}/src/bridge/web/{name}", env!("CARGO_MANIFEST_DIR"));
    let out = match std::process::Command::new("node").arg("--test").arg(&file).output() {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            assert!(std::env::var_os("CI").is_none(), "node not found on CI: {name} did not run");
            return eprintln!("node not found: {name} not run");
        }
        Err(e) => panic!("node: {e}"),
    };
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    // The summary line ("pass 16"), visible with --nocapture.
    if let Some(line) =
        text.lines().find(|l| l.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()).starts_with("pass "))
    {
        println!("{}", line.trim());
    }
    assert!(out.status.success(), "{text}");
    assert!(text.contains("fail 0"), "{text}");
}
